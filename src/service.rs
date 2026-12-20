//! Durable secret-free metadata and in-memory credential sessions. A connection never owns an operation's lifetime.
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::BufReader,
    os::unix::{
        fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    analytics::{ActivityRecord, Analytics, OperationRecord},
    clock::Moment,
    execution::{self, Invocation},
    image::Installed,
    protocol::{
        CommandScope, CredentialSelection, Failure, MAX_LIFETIME_SECONDS, Origin, Profile,
        Provider, Request, Response, SessionGrant, random_id, read_frame, validate_id, write_frame,
    },
    providers::{Credentials, INHERITED_SECRET_LIMIT, ResolvedEntry},
    worktree::{self, Workspace},
};

const MAX_SESSIONS: usize = 128;
const MAX_OPERATIONS: usize = 1024;
const MAX_RUNNING: usize = 32;
const MAX_CLIENTS: usize = 64;
const MAX_EVENTS: usize = 512;
const MAX_CACHED_SECRETS: usize = 256;
const MAX_CACHED_BYTES: usize = INHERITED_SECRET_LIMIT;
type Control = Arc<Mutex<Option<ChildStdin>>>;
type Shared = Arc<Mutex<State>>;
type InFlightSlot = Arc<(Mutex<bool>, Condvar)>;

struct Session {
    id: String,
    name: String,
    profile: Profile,
    profile_revision: u64,
    started: Moment,
    created_at: u64,
    status: &'static str,
}

struct CachedSecret {
    value: Vec<u8>,
    env_name: String,
    original_fetched_at: u64,
    renewed: Moment,
    ttl_seconds: u64,
    expires_at: u64,
}

impl CachedSecret {
    const fn remaining(&self, now: Moment) -> Duration {
        Duration::from_secs(self.ttl_seconds).saturating_sub(now.since(self.renewed))
    }

    const fn extend_at_least(&mut self, now: Moment, wall: u64, requested_ttl: u64) {
        let remaining = self.remaining(now).as_secs();
        if requested_ttl > remaining {
            self.renewed = now;
            self.ttl_seconds = requested_ttl;
            self.expires_at = wall.saturating_add(requested_ttl);
        }
    }
}

struct ResolutionStamp {
    provider: Provider,
    cache_ttl_seconds: u64,
    profile_revision: u64,
    global_generation: u64,
    key_generations: BTreeMap<String, u64>,
}

#[derive(Default)]
struct CacheInsertOutcome {
    skipped_full: bool,
    skipped_invalidated: bool,
}

struct InFlightGuard {
    state: Shared,
    keys: Vec<(Provider, String)>,
}

impl InFlightGuard {
    fn release_key(&mut self, provider: Provider, reference: &str) {
        let Some(index) = self
            .keys
            .iter()
            .position(|(p, r)| *p == provider && r == reference)
        else {
            return;
        };
        let key = self.keys.swap_remove(index);
        let slot = lock(&self.state).in_flight.remove(&key);
        if let Some(slot) = slot {
            let (done, condvar) = &*slot;
            *lock(done) = true;
            condvar.notify_all();
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let slots: Vec<InFlightSlot> = {
            let mut state = lock(&self.state);
            self.keys
                .drain(..)
                .filter_map(|key| state.in_flight.remove(&key))
                .collect()
        };
        for slot in slots {
            let (done, condvar) = &*slot;
            *lock(done) = true;
            condvar.notify_all();
        }
    }
}

struct Operation {
    session: String,
    status: &'static str,
    started_at: u64,
    started: Instant,
    duration_ms: Option<u64>,
    finished_at: Option<u64>,
    exit_code: Option<i32>,
    control: Control,
    cache: String,
    provider: String,
    origin: String,
}

impl Operation {
    fn active(&self) -> bool {
        matches!(self.status, "reserved" | "running")
    }

    fn view(&self, id: &str) -> Value {
        json!({"id":id,"session":self.session,"status":self.status,
            "started_at":self.started_at,"finished_at":self.finished_at,"exit_code":self.exit_code,
            "duration_ms":self.duration_ms.unwrap_or_else(||milliseconds(self.started.elapsed()))})
    }
}

#[derive(Default)]
struct State {
    sessions: BTreeMap<String, Session>,
    operations: BTreeMap<String, Operation>,
    secret_cache: BTreeMap<(Provider, String), CachedSecret>,
    global_cache_generation: u64,
    key_generations: BTreeMap<(Provider, String), u64>,
    in_flight: BTreeMap<(Provider, String), InFlightSlot>,
    events: VecDeque<Value>,
    sequence: u64,
    denied: u64,
    stopping: bool,
    used_operations: BTreeSet<String>,
    journal_path: Option<PathBuf>,
    journal_failed: bool,
    analytics: Option<Analytics>,
    analytics_path: Option<PathBuf>,
    installed: Option<Installed>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Retain access to controls after a panic so shutdown can still kill children.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn milliseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl State {
    fn record(&mut self, kind: &str, session: Option<&str>, operation: Option<&str>) {
        self.sequence = self.sequence.saturating_add(1);
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
        }
        self.events
            .push_back(json!({"sequence":self.sequence,"timestamp":timestamp(),
            "kind":kind,"session":session,"operation":operation}));
    }

    fn session_id(&self, name: &str) -> Result<String, Failure> {
        validate_id(name)?;
        self.sessions.values().find(|s| s.id == name || s.name == name)
            .map(|s| s.id.clone())
            .ok_or_else(|| Failure::new("unknown_session", "Session history is unavailable; operations must not be automatically replayed."))
    }

    fn session_view(&self, id: &str) -> Value {
        self.sessions.get(id).map_or(Value::Null, |session| {
            let operations: Vec<Value> = self
                .operations
                .iter()
                .filter(|(_, operation)| operation.session == id)
                .map(|(id, operation)| operation.view(id))
                .collect();
            json!({
                "id": session.id,
                "name": session.name,
                "status": session.status,
                "created_at": session.created_at,
                "expires_at": session.created_at.saturating_add(session.profile.ttl_seconds),
                "command_scope": session.profile.effective_command_scope(),
                "inherit_cache": session.profile.inherit_cache,
                "cache_ttl_seconds": session.profile.cache_ttl_seconds,
                "operations": operations,
            })
        })
    }

    fn stop_session(&mut self, id: &str, status: &'static str) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        if session.status != "active" {
            return;
        }
        session.status = status;
        for operation in self
            .operations
            .values()
            .filter(|op| op.session == id && op.active())
        {
            lock(&operation.control).take();
        }
        self.record(status, Some(id), None);
    }

    fn expire(&mut self, now: Moment) {
        self.secret_cache
            .retain(|_, secret| !secret.remaining(now).is_zero());
        // Lifetimes count time asleep. An unattended session also honors the
        // wall-clock deadline it reported when granted.
        let wall_clock = timestamp();
        let expired: Vec<String> = self
            .sessions
            .values()
            .filter(|s| {
                s.status == "active"
                    && (now.since(s.started) >= Duration::from_secs(s.profile.ttl_seconds)
                        || (s.profile.grant.unattended
                            && wall_clock >= s.created_at.saturating_add(s.profile.ttl_seconds)))
            })
            .map(|s| s.id.clone())
            .collect();
        for id in expired {
            self.stop_session(&id, "expired");
        }
    }

    fn shutdown(&mut self) {
        self.stopping = true;
        self.secret_cache.clear();
        self.global_cache_generation = self.global_cache_generation.saturating_add(1);
        let sessions: Vec<String> = self.sessions.keys().cloned().collect();
        for id in sessions {
            self.stop_session(&id, "stopped");
        }
    }

    fn start(&mut self, name: String, mut profile: Profile) -> Result<Value, Failure> {
        validate_id(&name)?;
        self.protect_runtime(&mut profile)?;
        profile.validate()?;
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(Failure::new(
                "capacity",
                "Session capacity reached; review and prune completed history before creating sessions.",
            ));
        }
        if self
            .sessions
            .values()
            .any(|s| s.name == name || s.id == name)
        {
            return Err(Failure::new(
                "session_exists",
                "Session name is already in use.",
            ));
        }
        let id = random_id()?;
        let widened = profile.grant != SessionGrant::default()
            || profile.effective_command_scope() != CommandScope::Exact
            || profile.inherit_cache;
        let session = Session {
            id: id.clone(),
            name,
            profile,
            profile_revision: 1,
            started: Moment::now(),
            created_at: timestamp(),
            status: "active",
        };
        self.sessions.insert(id.clone(), session);
        self.record("started", Some(&id), None);
        if widened {
            self.record("access_widened", Some(&id), None);
        }
        Ok(self.session_view(&id))
    }

    /// Whether a new operation may run `argv` now, without reserving anything.
    fn admissible(
        &self,
        session: &str,
        operation: &str,
        argv: &[String],
    ) -> Result<(String, &Session), Failure> {
        validate_id(operation)?;
        let id = self.session_id(session)?;
        if self.used_operations.contains(operation) {
            return Err(Failure::new(
                "duplicate_operation",
                "Operation ID was already used; inspect its status and do not replay it.",
            ));
        }
        let profile = self
            .sessions
            .get(&id)
            .ok_or_else(|| Failure::new("unknown_session", "Session history is unavailable."))?;
        if profile.status != "active" || self.stopping {
            return Err(Failure::new(
                "session_inactive",
                "Session is stopped or expired.",
            ));
        }
        profile.profile.authorize(argv)?;
        Ok((id, profile))
    }

    fn reserve(
        &mut self,
        session: &str,
        operation: &str,
        argv: &[String],
        origin: Origin,
    ) -> Result<String, Failure> {
        let (id, profile) = self.admissible(session, operation, argv)?;
        if self.used_operations.len() >= 65_536
            || self.operations.len() >= MAX_OPERATIONS
            || self.operations.values().filter(|op| op.active()).count() >= MAX_RUNNING
        {
            return Err(Failure::new(
                "capacity",
                "Operation capacity reached; existing IDs remain reserved.",
            ));
        }
        let provider = profile.profile.provider.as_str().to_owned();
        self.used_operations.insert(operation.to_owned());
        self.operations.insert(
            operation.to_owned(),
            Operation {
                session: id.clone(),
                status: "reserved",
                started_at: timestamp(),
                started: Instant::now(),
                duration_ms: None,
                finished_at: None,
                exit_code: None,
                control: Arc::new(Mutex::new(None)),
                cache: "unknown".into(),
                provider,
                origin: origin.as_str().into(),
            },
        );
        self.record("accepted", Some(&id), Some(operation));
        self.persist()?;
        Ok(id)
    }

    fn finish(&mut self, operation: &str, status: &'static str, exit_code: Option<i32>) {
        if let Some(op) = self.operations.get_mut(operation) {
            op.status = status;
            op.exit_code = exit_code;
            op.finished_at = Some(timestamp());
            op.duration_ms = Some(milliseconds(op.started.elapsed()));
            lock(&op.control).take();
            let session = op.session.clone();
            self.record(status, Some(&session), Some(operation));
        }
        if self.persist().is_err() {
            self.journal_failed = true;
            self.shutdown();
        }
    }

    fn deny(&mut self, session: &str, operation: &str) {
        self.denied = self.denied.saturating_add(1);
        let id = self.session_id(session).ok();
        let operation = validate_id(operation).is_ok().then_some(operation);
        self.record("denied", id.as_deref(), operation);
        if self
            .analytics
            .as_ref()
            .is_some_and(|db| db.record_denial(timestamp(), id.as_deref()).is_err())
        {
            self.journal_failed = true;
            self.shutdown();
        }
        let _ = self.persist();
    }
}

fn error_response(error: Failure) -> Response {
    Response::Error {
        code: error.code,
        message: error.message,
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u32,
    sessions: Vec<SavedSession>,
    operations: BTreeMap<String, SavedOperation>,
    used_operations: BTreeSet<String>,
    events: VecDeque<Value>,
    sequence: u64,
    denied: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedSession {
    id: String,
    name: String,
    created_at: u64,
    ttl_seconds: u64,
    status: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedOperation {
    session: String,
    status: String,
    started_at: u64,
    duration_ms: Option<u64>,
    finished_at: Option<u64>,
    exit_code: Option<i32>,
    #[serde(default = "unknown_metadata")]
    cache: String,
    #[serde(default = "unknown_metadata")]
    provider: String,
    #[serde(default = "unknown_metadata")]
    origin: String,
}

fn unknown_metadata() -> String {
    "unknown".into()
}

impl State {
    fn protect_runtime(&self, profile: &mut Profile) -> Result<(), Failure> {
        if profile.sandbox.enabled {
            if let Some(path) = self.analytics_path.as_ref().and_then(|p| p.parent()) {
                let path = fs::canonicalize(path)?;
                if !profile.sandbox.protected_paths.contains(&path) {
                    profile.sandbox.protected_paths.push(path);
                }
            }
            if let Some(path) = self.journal_path.as_ref().and_then(|path| path.parent()) {
                profile
                    .sandbox
                    .protected_paths
                    .push(fs::canonicalize(path)?);
            }
            if matches!(profile.provider, crate::protocol::Provider::File) {
                for reference in profile.credentials.values() {
                    if let Some(path) = reference.strip_prefix("file://") {
                        profile
                            .sandbox
                            .protected_paths
                            .push(fs::canonicalize(path)?);
                    }
                }
            }
            // The Linux backend supplies the credential helper itself.
            if profile.git_https.is_some() && !cfg!(target_os = "linux") {
                profile.sandbox.read_paths.push(std::env::current_exe()?);
            }
        }
        Ok(())
    }
    fn persist(&mut self) -> Result<(), Failure> {
        let Some(path) = &self.journal_path else {
            return Ok(());
        };
        let snapshot = Snapshot {
            version: 1,
            sessions: self
                .sessions
                .values()
                .map(|s| SavedSession {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    created_at: s.created_at,
                    ttl_seconds: s.profile.ttl_seconds,
                    status: s.status.into(),
                })
                .collect(),
            operations: self
                .operations
                .iter()
                .map(|(id, op)| {
                    (
                        id.clone(),
                        SavedOperation {
                            session: op.session.clone(),
                            status: op.status.into(),
                            started_at: op.started_at,
                            duration_ms: op.duration_ms,
                            finished_at: op.finished_at,
                            exit_code: op.exit_code,
                            cache: op.cache.clone(),
                            provider: op.provider.clone(),
                            origin: op.origin.clone(),
                        },
                    )
                })
                .collect(),
            used_operations: self.used_operations.clone(),
            events: self.events.clone(),
            sequence: self.sequence,
            denied: self.denied,
        };
        let result = crate::journal::save(path, &snapshot).and_then(|()| {
            if let Some(db) = &self.analytics {
                let records = self
                    .operations
                    .iter()
                    .map(|(id, op)| OperationRecord {
                        session: op.session.clone(),
                        operation: id.clone(),
                        started_at: op.started_at,
                        status: op.status.into(),
                        duration_ms: op.duration_ms,
                        finished_at: op.finished_at,
                        cache: op.cache.clone(),
                        provider: op.provider.clone(),
                        origin: op.origin.clone(),
                    })
                    .collect::<Vec<_>>();
                db.record_operations(&records)?;
            }
            Ok(())
        });
        if result.is_err() {
            self.journal_failed = true;
            self.shutdown();
        }
        result
    }

    fn recover(runtime: &Path, data: &Path) -> Result<Self, Failure> {
        let path = runtime.join("history.json");
        let database = data.join("analytics.sqlite3");
        let mut state = Self {
            analytics: Some(Analytics::open(&database)?),
            analytics_path: Some(database),
            journal_path: Some(path.clone()),
            ..Self::default()
        };
        let Some(saved) = crate::journal::load::<Snapshot>(&path)? else {
            return Ok(state);
        };
        if saved.version != 1
            || saved.sessions.len() > MAX_SESSIONS
            || saved.operations.len() > MAX_OPERATIONS
            || saved.used_operations.len() > 65_536
            || saved.events.len() > MAX_EVENTS
        {
            return Err(Failure::new(
                "journal_invalid",
                "Unsupported or oversized history; do not discard operation records without reconciling effects.",
            ));
        }
        state.used_operations = saved.used_operations;
        for id in &state.used_operations {
            validate_id(id)?;
        }
        for session in saved.sessions {
            validate_id(&session.id)?;
            validate_id(&session.name)?;
            state.sessions.insert(
                session.id.clone(),
                Session {
                    id: session.id,
                    name: session.name,
                    profile: Profile {
                        ttl_seconds: session.ttl_seconds,
                        ..Profile::default()
                    },
                    profile_revision: 0,
                    started: Moment::now(),
                    created_at: session.created_at,
                    status: match session.status.as_str() {
                        "stopped" => "stopped",
                        "expired" => "expired",
                        _ => "interrupted",
                    },
                },
            );
        }
        for (id, op) in saved.operations {
            validate_id(&id)?;
            if !state.sessions.contains_key(&op.session) || !state.used_operations.contains(&id) {
                return Err(Failure::new(
                    "journal_invalid",
                    "Operation history is inconsistent.",
                ));
            }
            state.operations.insert(
                id,
                Operation {
                    session: op.session,
                    status: match op.status.as_str() {
                        "succeeded" => "succeeded",
                        "failed" => "failed",
                        _ => "unknown",
                    },
                    started_at: op.started_at,
                    started: Instant::now(),
                    duration_ms: op.duration_ms,
                    finished_at: op.finished_at,
                    exit_code: op.exit_code,
                    control: Arc::new(Mutex::new(None)),
                    cache: op.cache,
                    provider: op.provider,
                    origin: op.origin,
                },
            );
        }
        state.events = saved.events;
        state.sequence = saved.sequence;
        state.denied = saved.denied;
        state.record("recovered", None, None);
        state.persist()?;
        Ok(state)
    }

    fn resume(&mut self, session: &str, mut profile: Profile) -> Result<Value, Failure> {
        let id = self.session_id(session)?;
        self.protect_runtime(&mut profile)?;
        profile.validate()?;
        let entry = self
            .sessions
            .get_mut(&id)
            .ok_or_else(|| Failure::new("unknown_session", "Session not found."))?;
        if entry.status == "active"
            || self
                .operations
                .values()
                .any(|op| op.session == id && op.active())
        {
            return Err(Failure::new(
                "session_active",
                "Stop the current session before replacing its profile, or use session reload.",
            ));
        }
        let widened = profile.grant != SessionGrant::default()
            || profile.effective_command_scope() != CommandScope::Exact
            || profile.inherit_cache;
        entry.profile = profile;
        entry.profile_revision = entry.profile_revision.saturating_add(1);
        entry.status = "active";
        entry.started = Moment::now();
        entry.created_at = timestamp();
        self.record("resumed", Some(&id), None);
        if widened {
            self.record("access_widened", Some(&id), None);
        }
        Ok(self.session_view(&id))
    }

    fn reload(&mut self, session: &str, mut profile: Profile) -> Result<Value, Failure> {
        let id = self.session_id(session)?;
        self.protect_runtime(&mut profile)?;
        profile.validate()?;
        let entry = self
            .sessions
            .get_mut(&id)
            .ok_or_else(|| Failure::new("unknown_session", "Session not found."))?;
        if entry.status != "active" {
            return Err(Failure::new(
                "session_inactive",
                "Session is stopped or expired; use session resume or session up.",
            ));
        }
        let widened = profile.grant != SessionGrant::default()
            || profile.effective_command_scope() != CommandScope::Exact
            || profile.inherit_cache;
        entry.profile = profile;
        entry.profile_revision = entry.profile_revision.saturating_add(1);
        entry.started = Moment::now();
        entry.created_at = timestamp();
        self.record("reloaded", Some(&id), None);
        if widened {
            self.record("access_widened", Some(&id), None);
        }
        Ok(self.session_view(&id))
    }

    #[allow(clippy::too_many_arguments)]
    fn up(
        &mut self,
        name: String,
        mut profile: Profile,
        replace_profile: bool,
        ttl_override: Option<u64>,
        scope_override: Option<CommandScope>,
        inherit_override: Option<bool>,
        warm_override: Option<bool>,
        unattended: bool,
        extra_secrets: BTreeMap<String, String>,
    ) -> Result<Value, Failure> {
        validate_id(&name)?;
        let existing_id = self.session_id(&name).ok();
        let Some(id) = existing_id else {
            let view = self.start(name, profile)?;
            return Ok(json!({"action": "started", "session": view}));
        };
        let status = self.sessions.get(&id).map(|entry| entry.status);
        if status != Some("active") {
            let view = self.resume(&id, profile)?;
            return Ok(json!({"action": "resumed", "session": view}));
        }
        if replace_profile {
            self.protect_runtime(&mut profile)?;
            profile.validate()?;
            let unchanged = self
                .sessions
                .get(&id)
                .is_some_and(|entry| entry.profile == profile);
            if unchanged {
                return Ok(json!({"action": "unchanged", "session": self.session_view(&id)}));
            }
            let view = self.reload(&id, profile)?;
            return Ok(json!({"action": "reloaded", "session": view}));
        }
        let mut candidate = self
            .sessions
            .get(&id)
            .ok_or_else(|| Failure::new("unknown_session", "Session not found."))?
            .profile
            .clone();
        if let Some(seconds) = ttl_override {
            candidate.ttl_seconds = seconds;
            candidate.cache_ttl_seconds = seconds;
        }
        if let Some(scope) = scope_override {
            candidate.command_scope = scope;
            candidate.grant.command_scope = scope;
        }
        if let Some(inherit) = inherit_override {
            candidate.inherit_cache = inherit;
        }
        if let Some(warm) = warm_override {
            candidate.warm_on_start = warm;
        }
        if unattended {
            candidate.grant.unattended = true;
        }
        if !extra_secrets.is_empty() {
            if candidate.credentials.is_empty() {
                candidate.provider = profile.provider;
                candidate.op_path = profile.op_path;
                candidate.provider_path = profile.provider_path;
            }
            for (key, reference) in extra_secrets {
                candidate.credentials.insert(key, reference);
            }
        }
        self.protect_runtime(&mut candidate)?;
        candidate.validate()?;
        let unchanged = self
            .sessions
            .get(&id)
            .is_some_and(|entry| entry.profile == candidate)
            && ttl_override.is_none();
        if unchanged {
            return Ok(json!({"action": "unchanged", "session": self.session_view(&id)}));
        }
        let view = self.reload(&id, candidate)?;
        if let Some(seconds) = ttl_override {
            self.extend_session_cached_secrets(&id, seconds);
        }
        Ok(json!({"action": "updated", "session": view}))
    }

    fn extend_session_cached_secrets(&mut self, id: &str, ttl_seconds: u64) {
        let Some((provider, cache_enabled, references)) = self.sessions.get(id).map(|entry| {
            (
                entry.profile.provider,
                entry.profile.cache_ttl_seconds > 0,
                entry
                    .profile
                    .credentials
                    .values()
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        }) else {
            return;
        };
        if !cache_enabled {
            return;
        }
        let now = Moment::now();
        let wall = timestamp();
        for reference in references {
            if let Some(secret) = self.secret_cache.get_mut(&(provider, reference)) {
                secret.extend_at_least(now, wall, ttl_seconds);
            }
        }
    }

    fn extend(&mut self, session: &str, ttl_seconds: u64) -> Result<Value, Failure> {
        if !(1..=MAX_LIFETIME_SECONDS).contains(&ttl_seconds) {
            return Err(Failure::new(
                "invalid_duration",
                "Duration must be between 1 second and 30 days.",
            ));
        }
        let id = self.session_id(session)?;
        let now = Moment::now();
        let wall = timestamp();
        {
            let entry = self
                .sessions
                .get_mut(&id)
                .ok_or_else(|| Failure::new("unknown_session", "Session not found."))?;
            if entry.status != "active" {
                return Err(Failure::new(
                    "session_inactive",
                    "Session is stopped or expired.",
                ));
            }
            let remaining = Duration::from_secs(entry.profile.ttl_seconds)
                .saturating_sub(now.since(entry.started))
                .as_secs();
            if ttl_seconds > remaining {
                entry.started = now;
                entry.created_at = wall;
                entry.profile.ttl_seconds = ttl_seconds;
                if entry.profile.cache_ttl_seconds > 0 {
                    entry.profile.cache_ttl_seconds =
                        entry.profile.cache_ttl_seconds.max(ttl_seconds);
                }
            }
        }
        self.extend_session_cached_secrets(&id, ttl_seconds);
        self.record("extended", Some(&id), None);
        self.inspect(&id)
    }

    fn refresh(&mut self, session: &str) -> Result<Value, Failure> {
        let id = self.session_id(session)?;
        let keys: Vec<(Provider, String)> = self
            .sessions
            .get(&id)
            .map(|entry| {
                entry
                    .profile
                    .credentials
                    .values()
                    .map(|reference| (entry.profile.provider, reference.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for key in keys {
            self.secret_cache.remove(&key);
            let generation = self.key_generations.entry(key).or_insert(0);
            *generation = generation.saturating_add(1);
        }
        self.record("cache_cleared", Some(&id), None);
        Ok(json!({"status":"cleared","session":id}))
    }

    fn cache_status(&self) -> Value {
        let now = Moment::now();
        let secrets: Vec<Value> = self
            .secret_cache
            .iter()
            .map(|((provider, reference), secret)| {
                json!({
                    "provider": provider,
                    "reference": reference,
                    "env_name": secret.env_name,
                    "fetched_at": secret.original_fetched_at,
                    "expires_at": secret.expires_at,
                    "ttl_seconds": secret.ttl_seconds,
                    "remaining_seconds": secret.remaining(now).as_secs(),
                })
            })
            .collect();
        let used_bytes: usize = self.secret_cache.values().map(|s| s.value.len()).sum();
        json!({
            "count": secrets.len(),
            "max_count": MAX_CACHED_SECRETS,
            "used_bytes": used_bytes,
            "max_bytes": MAX_CACHED_BYTES,
            "secrets": secrets,
        })
    }

    fn cache_extend(&mut self, ttl_seconds: u64) -> Result<Value, Failure> {
        if !(1..=MAX_LIFETIME_SECONDS).contains(&ttl_seconds) {
            return Err(Failure::new(
                "invalid_duration",
                "Duration must be between 1 second and 30 days.",
            ));
        }
        let now = Moment::now();
        let wall = timestamp();
        let mut earliest: Option<u64> = None;
        for secret in self.secret_cache.values_mut() {
            secret.extend_at_least(now, wall, ttl_seconds);
            earliest = Some(earliest.map_or(secret.expires_at, |cur| cur.min(secret.expires_at)));
        }
        let count = self.secret_cache.len();
        self.record("cache_extended", None, None);
        Ok(json!({
            "status": "extended",
            "count": count,
            "ttl_seconds": ttl_seconds,
            "expires_at": earliest.unwrap_or_else(|| wall.saturating_add(ttl_seconds)),
        }))
    }

    fn cache_clear(&mut self, target: Option<&str>) -> Value {
        let before = self.secret_cache.len();
        if let Some(query) = target {
            let mut matching: BTreeSet<(Provider, String)> = self
                .secret_cache
                .iter()
                .filter(|((_, reference), secret)| reference == query || secret.env_name == query)
                .map(|(key, _)| key.clone())
                .collect();
            for key in self.in_flight.keys() {
                if key.1 == query {
                    matching.insert(key.clone());
                }
            }
            for session in self.sessions.values() {
                for (name, reference) in &session.profile.credentials {
                    if reference == query || name == query {
                        matching.insert((session.profile.provider, reference.clone()));
                    }
                }
            }
            for key in matching {
                self.secret_cache.remove(&key);
                let generation = self.key_generations.entry(key).or_insert(0);
                *generation = generation.saturating_add(1);
            }
        } else {
            self.secret_cache.clear();
            self.global_cache_generation = self.global_cache_generation.saturating_add(1);
        }
        let removed = before.saturating_sub(self.secret_cache.len());
        self.record("cache_cleared", None, None);
        json!({"status": "cleared", "removed": removed, "remaining": self.secret_cache.len()})
    }

    fn inherited_cache_entries<'a>(
        &'a self,
        profile: &Profile,
    ) -> BTreeMap<&'a str, &'a CachedSecret> {
        if !profile.inherit_cache {
            return BTreeMap::new();
        }
        let mut entries: Vec<(&(Provider, String), &CachedSecret)> =
            self.secret_cache.iter().collect();
        entries.sort_by(|(k1, a), (k2, b)| {
            a.original_fetched_at
                .cmp(&b.original_fetched_at)
                .then_with(|| k1.cmp(k2))
        });
        let mut by_name: BTreeMap<&'a str, &'a CachedSecret> = BTreeMap::new();
        for (_, secret) in entries {
            let name = secret.env_name.as_str();
            if profile.environment.contains_key(name)
                || profile.credentials.contains_key(name)
                || (profile.git_https.is_some() && name.starts_with("GIT_"))
            {
                continue;
            }
            by_name.insert(name, secret);
        }
        by_name
    }

    fn prepare_credentials(
        &self,
        profile: &Profile,
        selection: &CredentialSelection,
    ) -> (Credentials, BTreeMap<String, String>) {
        let mut cached = Credentials::new();
        let required = match selection {
            CredentialSelection::Subset(subset) => subset,
            CredentialSelection::All(declared) => {
                for (name, secret) in self.inherited_cache_entries(profile) {
                    cached.insert(name.to_owned(), secret.value.clone());
                }
                declared
            }
        };
        let mut missing = BTreeMap::new();
        for (name, reference) in required {
            if profile.cache_ttl_seconds > 0
                && let Some(entry) = self
                    .secret_cache
                    .get(&(profile.provider, reference.clone()))
            {
                cached.insert(name.clone(), entry.value.clone());
            } else {
                cached.remove(name);
                missing.insert(name.clone(), reference.clone());
            }
        }
        (cached, missing)
    }

    fn resolution_stamp(
        &self,
        profile: &Profile,
        profile_revision: u64,
        missing: &BTreeMap<String, String>,
    ) -> ResolutionStamp {
        let key_generations = missing
            .values()
            .map(|reference| {
                let generation = self
                    .key_generations
                    .get(&(profile.provider, reference.clone()))
                    .copied()
                    .unwrap_or(0);
                (reference.clone(), generation)
            })
            .collect();
        ResolutionStamp {
            provider: profile.provider,
            cache_ttl_seconds: profile.cache_ttl_seconds,
            profile_revision,
            global_generation: self.global_cache_generation,
            key_generations,
        }
    }

    fn ready(&self, session: &str) -> Result<Value, Failure> {
        let id = self.session_id(session)?;
        let Some(entry) = self.sessions.get(&id) else {
            return Err(Failure::new("unknown_session", "Session not found."));
        };
        let now = Moment::now();
        let remaining_seconds = if entry.status == "active" {
            Duration::from_secs(entry.profile.ttl_seconds)
                .saturating_sub(now.since(entry.started))
                .as_secs()
        } else {
            0
        };
        let mut declared = Vec::new();
        let mut cached_names = Vec::new();
        let mut missing_names = Vec::new();
        let mut earliest_expiry: Option<u64> = None;
        let mut min_remaining: Option<u64> = None;
        for (name, reference) in &entry.profile.credentials {
            declared.push(name.clone());
            if entry.profile.cache_ttl_seconds > 0
                && let Some(secret) = self
                    .secret_cache
                    .get(&(entry.profile.provider, reference.clone()))
            {
                cached_names.push(name.clone());
                earliest_expiry =
                    Some(earliest_expiry.map_or(secret.expires_at, |c| c.min(secret.expires_at)));
                let rem = secret.remaining(now).as_secs();
                min_remaining = Some(min_remaining.map_or(rem, |c| c.min(rem)));
            } else {
                missing_names.push(name.clone());
            }
        }
        let mut inherited_names = Vec::new();
        for (name, secret) in self.inherited_cache_entries(&entry.profile) {
            inherited_names.push(name.to_owned());
            earliest_expiry =
                Some(earliest_expiry.map_or(secret.expires_at, |c| c.min(secret.expires_at)));
            let rem = secret.remaining(now).as_secs();
            min_remaining = Some(min_remaining.map_or(rem, |c| c.min(rem)));
        }
        Ok(json!({
            "session": id,
            "name": entry.name,
            "status": entry.status,
            "ready": entry.status == "active" && missing_names.is_empty(),
            "remaining_seconds": remaining_seconds,
            "expires_at": entry.created_at.saturating_add(entry.profile.ttl_seconds),
            "command_scope": entry.profile.effective_command_scope(),
            "inherit_cache": entry.profile.inherit_cache,
            "declared": declared,
            "cached": cached_names,
            "inherited": inherited_names,
            "missing": missing_names,
            "earliest_cache_expires_at": earliest_expiry,
            "cache_remaining_seconds": min_remaining,
        }))
    }

    fn prune(&mut self, keep: usize) -> Result<Value, Failure> {
        if keep > MAX_OPERATIONS {
            return Err(Failure::new(
                "retention",
                "Retention exceeds the operation limit.",
            ));
        }
        let mut finished: Vec<_> = self
            .operations
            .iter()
            .filter(|(_, op)| !op.active())
            .map(|(id, op)| (op.finished_at.unwrap_or(op.started_at), id.clone()))
            .collect();
        finished.sort();
        let remove = finished.len().saturating_sub(keep);
        for (_, id) in finished.into_iter().take(remove) {
            self.operations.remove(&id);
        }
        self.sessions.retain(|id, s| {
            s.status == "active" || self.operations.values().any(|op| op.session == *id)
        });
        self.events.clear();
        self.record("history_pruned", None, None);
        Ok(
            json!({"removed":remove,"retained":self.operations.len(),"reserved_ids":self.used_operations.len()}),
        )
    }

    fn inspect(&self, session: &str) -> Result<Value, Failure> {
        let id = self.session_id(session)?;
        let Some(entry) = self.sessions.get(&id) else {
            return Err(Failure::new("unknown_session", "Session not found."));
        };
        let mut environment = vec![
            json!({"name":"PATH","source":"fixed","presence":true,"precedence":0,"value":entry.profile.child_path()}),
            json!({"name":"LANG","source":"fixed","presence":true,"precedence":0,"value":"C"}),
        ];
        let account = execution::account_environment();
        for name in ["HOME", "USER", "LOGNAME"] {
            let value = account
                .iter()
                .find(|(fixed, _)| *fixed == name)
                .map(|(_, value)| value.to_string_lossy().into_owned());
            environment.push(
                json!({"name":name,"source":"fixed","presence":value.is_some(),"precedence":0,"value":value}),
            );
        }
        for (name, value) in &entry.profile.environment {
            let mut item = json!({"name":name,"source":"profile","presence":true,"precedence":1});
            if entry.profile.expose_environment.contains(name) {
                item["value"] = json!(value);
            }
            environment.push(item);
        }
        let mut earliest_expiry: Option<u64> = None;
        for (name, reference) in &entry.profile.credentials {
            let cached_expiry = (entry.profile.cache_ttl_seconds > 0)
                .then(|| {
                    self.secret_cache
                        .get(&(entry.profile.provider, reference.clone()))
                })
                .flatten()
                .map(|secret| secret.expires_at);
            if let Some(exp) = cached_expiry {
                earliest_expiry = Some(earliest_expiry.map_or(exp, |cur| cur.min(exp)));
            }
            environment.push(json!({
                "name": name,
                "source": entry.profile.provider,
                "declared": true,
                "presence": if cached_expiry.is_some() { "cached" } else { "resolved_per_operation" },
                "precedence": 2,
                "expires_at": cached_expiry,
            }));
        }
        for (name, secret) in self.inherited_cache_entries(&entry.profile) {
            earliest_expiry =
                Some(earliest_expiry.map_or(secret.expires_at, |cur| cur.min(secret.expires_at)));
            environment.push(json!({
                "name": name,
                "source": "shared_cache",
                "declared": false,
                "presence": "cached",
                "precedence": 2,
                "expires_at": secret.expires_at,
            }));
        }
        if entry.profile.ssh_auth_sock.is_some() {
            environment.push(
                json!({"name":"SSH_AUTH_SOCK","source":"ssh_agent","presence":true,"precedence":2}),
            );
        }
        Ok(json!({
            "session": self.session_view(&id),
            "environment": environment,
            "credential_cache": if entry.profile.cache_ttl_seconds == 0 && !entry.profile.inherit_cache { "none" } else { "memory" },
            "cache_ttl_seconds": entry.profile.cache_ttl_seconds,
            "cache_expires_at": earliest_expiry,
            "unattended": entry.profile.grant.unattended,
            "command_scope": entry.profile.effective_command_scope(),
            "inherit_cache": entry.profile.inherit_cache,
            "warm_on_start": entry.profile.warm_on_start,
            "provider_timeout_seconds": entry.profile.provider_timeout_secs(),
            "values_available": false,
            "profile_loaded": entry.status == "active",
            "sandbox_enabled": entry.profile.sandbox.enabled,
            "sandbox_keychain": entry.profile.sandbox.keychain,
        }))
    }

    fn cache_resolved_entries(
        &mut self,
        session: &str,
        stamp: &ResolutionStamp,
        entries: Vec<ResolvedEntry>,
    ) -> CacheInsertOutcome {
        self.expire(Moment::now());
        let mut outcome = CacheInsertOutcome::default();
        if self.global_cache_generation != stamp.global_generation {
            outcome.skipped_invalidated = true;
            return outcome;
        }
        let still_matches = self.sessions.get(session).is_some_and(|entry| {
            entry.status == "active"
                && entry.profile_revision == stamp.profile_revision
                && stamp.cache_ttl_seconds > 0
        });
        if !still_matches {
            outcome.skipped_invalidated = true;
            return outcome;
        }
        let now = Moment::now();
        let wall = timestamp();
        let expires_at = wall.saturating_add(stamp.cache_ttl_seconds);
        let mut stored = false;
        for item in entries {
            if item.value.is_empty() || item.value.len() > crate::providers::SECRET_LIMIT {
                continue;
            }
            let key = (stamp.provider, item.reference.clone());
            let expected_gen = stamp
                .key_generations
                .get(&item.reference)
                .copied()
                .unwrap_or(0);
            let current_gen = self.key_generations.get(&key).copied().unwrap_or(0);
            if current_gen != expected_gen {
                outcome.skipped_invalidated = true;
                continue;
            }
            let existing_len = self.secret_cache.get(&key).map_or(0, |old| old.value.len());
            let current_bytes: usize = self.secret_cache.values().map(|old| old.value.len()).sum();
            let projected_bytes = current_bytes
                .saturating_sub(existing_len)
                .saturating_add(item.value.len());
            let adding_new = !self.secret_cache.contains_key(&key);
            if (adding_new && self.secret_cache.len() >= MAX_CACHED_SECRETS)
                || projected_bytes > MAX_CACHED_BYTES
            {
                outcome.skipped_full = true;
                continue;
            }
            self.secret_cache.insert(
                key,
                CachedSecret {
                    value: item.value,
                    env_name: item.env_name,
                    original_fetched_at: wall,
                    renewed: now,
                    ttl_seconds: stamp.cache_ttl_seconds,
                    expires_at,
                },
            );
            stored = true;
        }
        if stored {
            self.record("credentials_cached", Some(session), None);
        }
        outcome
    }
}

fn dispatch(state: &mut State, request: Request) -> Result<Value, Failure> {
    state.expire(Moment::now());
    if state.stopping {
        return Err(Failure::new("service_stopping", "The service is stopping."));
    }
    match request {
        Request::Analytics { days } => state.analytics.as_ref().ok_or_else(|| Failure::new("analytics_unavailable", "Analytics storage is unavailable."))?.query(days),
        Request::Activity { id, agent, tool, duration_ms, success, source } => {
            state.analytics.as_ref().ok_or_else(|| Failure::new("analytics_unavailable", "Analytics storage is unavailable."))?
                .record_activity(&ActivityRecord { id, agent, tool, duration_ms, success, source, at: timestamp() })?;
            Ok(json!({"status":"recorded"}))
        }
        Request::Ping {} => Ok(json!({"status":"running","version":env!("CARGO_PKG_VERSION"),
            "binary_replaced":state.installed.as_ref().is_some_and(Installed::replaced),
            "active_sessions":state.sessions.values().filter(|s|s.status == "active").count(),
            "cached_secrets":state.secret_cache.len(),
            "statistics":{"accepted":state.used_operations.len(),"denied":state.denied,
                "running":state.operations.values().filter(|op|op.active()).count(),
                "succeeded":state.operations.values().filter(|op|op.status == "succeeded").count(),
                "failed":state.operations.values().filter(|op|op.status == "failed").count(),
                "unknown":state.operations.values().filter(|op|op.status == "unknown").count()}})),
        Request::Shutdown {} => { state.shutdown(); Ok(json!({"status":"stopping"})) }
        Request::Start { name, profile } => state.start(name, profile),
        Request::Status { session } => session.map_or_else(
            || Ok(json!({"sessions":state.sessions.keys().map(|id|state.session_view(id)).collect::<Vec<_>>()})),
            |name| state.session_id(&name).map(|id|state.session_view(&id))),
        Request::Stop { session } => {
            let id = state.session_id(&session)?;
            state.stop_session(&id, "stopped");
            Ok(state.session_view(&id))
        }
        Request::Events { session } => {
            let id = session.as_deref().map(|s|state.session_id(s)).transpose()?;
            let events: Vec<&Value> = state.events.iter().filter(|event| id.as_ref().is_none_or(|id| event.get("session").and_then(Value::as_str) == Some(id.as_str()))).collect();
            Ok(json!({"events":events}))
        }
        Request::Inspect { session } => state.inspect(&session),
        Request::Refresh { session } => state.refresh(&session),
        Request::Resume { session, profile } => state.resume(&session, profile),
        Request::Reload { session, profile } => state.reload(&session, profile),
        Request::Up {
            name,
            profile,
            replace_profile,
            ttl_override,
            scope_override,
            inherit_override,
            warm_override,
            unattended,
            extra_secrets,
        } => state.up(
            name,
            profile,
            replace_profile,
            ttl_override,
            scope_override,
            inherit_override,
            warm_override,
            unattended,
            extra_secrets,
        ),
        Request::Ready { session } => state.ready(&session),
        Request::Extend {
            session,
            ttl_seconds,
        } => state.extend(&session, ttl_seconds),
        Request::CacheStatus {} => Ok(state.cache_status()),
        Request::CacheExtend { ttl_seconds } => state.cache_extend(ttl_seconds),
        Request::CacheClear { target } => Ok(state.cache_clear(target.as_deref())),
        Request::Prune { keep } => state.prune(keep),
        Request::Input { session, operation, data, eof } => {
            if data.len() > 8192 { return Err(Failure::new("input_limit", "Input frame is too large.")); }
            control(state,&session,&operation,&execution::WorkerControl::Input{data,eof})
        }
        Request::Resize { session, operation, rows, cols } => {
            if rows == 0 || cols == 0 || rows > 1000 || cols > 1000 { return Err(Failure::new("terminal_size", "Invalid terminal size.")); }
            control(state,&session,&operation,&execution::WorkerControl::Resize{rows,cols})
        }
        Request::Signal { session, operation, signal } => {
            if !matches!(signal, 1 | 2 | 3 | 15) {
                return Err(Failure::new("invalid_signal", "Only HUP, INT, QUIT, and TERM can be forwarded."));
            }
            control(state,&session,&operation,&execution::WorkerControl::Signal{signal})
        }
        Request::Run { .. } | Request::Shell { .. } | Request::Warm { .. } => Err(Failure::new("invalid_request", "Invalid request.")),
    }
}

fn control(
    state: &mut State,
    session: &str,
    operation: &str,
    message: &execution::WorkerControl,
) -> Result<Value, Failure> {
    let id = state.session_id(session)?;
    let op = state
        .operations
        .get(operation)
        .filter(|op| op.session == id && op.active())
        .ok_or_else(|| Failure::new("operation_inactive", "Operation is no longer running."))?;
    let mut control = lock(&op.control);
    let pipe = control
        .as_mut()
        .ok_or_else(|| Failure::new("operation_inactive", "Operation is not ready."))?;
    write_frame(pipe, message)?;
    drop(control);
    if matches!(message, execution::WorkerControl::Signal { .. }) {
        state.record("signaled", Some(&id), Some(operation));
    }
    Ok(json!({"status":"delivered"}))
}

fn send(stream: &mut Option<UnixStream>, response: &Response) {
    if let Some(connection) = stream.as_mut()
        && write_frame(connection, response).is_err()
    {
        *stream = None;
    }
}

/// Admits a requested working directory. Git runs outside the state lock.
fn admit_workspace(
    state: &Shared,
    session: &str,
    operation: &str,
    argv: &[String],
    requested: &Path,
) -> Result<(Profile, Workspace), Failure> {
    let profile = {
        let mut state = lock(state);
        state.expire(Moment::now());
        state
            .admissible(session, operation, argv)?
            .1
            .profile
            .clone()
    };
    let workspace = worktree::admit(&profile, requested)?;
    Ok((profile, workspace))
}

/// Checks a run and reserves its operation ID. Nothing is reserved on refusal.
fn admit_run(
    state: &Shared,
    session: &str,
    operation: &str,
    invocation: &mut Invocation,
    working_dir: Option<&Path>,
    origin: Origin,
) -> Result<String, Failure> {
    let profile_for_resolve = {
        let mut state = lock(state);
        state.expire(Moment::now());
        validate_id(operation)?;
        let id = state.session_id(session)?;
        if state.used_operations.contains(operation) {
            return Err(Failure::new(
                "duplicate_operation",
                "Operation ID was already used; inspect its status and do not replay it.",
            ));
        }
        let entry = state
            .sessions
            .get(&id)
            .ok_or_else(|| Failure::new("unknown_session", "Session history is unavailable."))?;
        if entry.status != "active" || state.stopping {
            return Err(Failure::new(
                "session_inactive",
                "Session is stopped or expired.",
            ));
        }
        let cloned = entry.profile.clone();
        drop(state);
        cloned
    };
    let first = invocation
        .argv
        .first_mut()
        .ok_or_else(|| Failure::new("policy_denied", "Command argv cannot be empty."))?;
    let resolved = profile_for_resolve.resolve_executable(first)?;
    resolved
        .to_str()
        .ok_or_else(|| Failure::new("policy_denied", "Executable path is not valid UTF-8."))?
        .clone_into(first);
    let argv = &invocation.argv;
    let admitted = working_dir
        .map(|requested| admit_workspace(state, session, operation, argv, requested))
        .transpose()?;
    let mut state = lock(state);
    state.expire(Moment::now());
    if let Some((checked, _)) = &admitted {
        // The session may have been resumed with another profile meanwhile.
        let current = &state.admissible(session, operation, argv)?.1.profile;
        if current.project != checked.project
            || current.allowed_worktree_roots != checked.allowed_worktree_roots
        {
            return Err(Failure::new(
                "policy_denied",
                "The session profile changed while the working directory was checked.",
            ));
        }
    }
    let id = state.reserve(session, operation, argv, origin)?;
    drop(state);
    invocation.workspace = admitted.map(|(_, workspace)| workspace);
    Ok(id)
}

fn wait_for_in_flight(slots: &[InFlightSlot], timeout: Duration) {
    let deadline = Instant::now() + timeout;
    for slot in slots {
        let (done, condvar) = &**slot;
        let mut guard = lock(done);
        while !*guard {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                drop(guard);
                return;
            };
            if remaining.is_zero() {
                drop(guard);
                return;
            }
            let (next, wait_res) = condvar
                .wait_timeout(guard, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next;
            if wait_res.timed_out() {
                drop(guard);
                return;
            }
        }
        drop(guard);
    }
}

struct ClaimedResolution {
    profile: Profile,
    cached: Credentials,
    missing: BTreeMap<String, String>,
    stamp: ResolutionStamp,
    guard: Option<InFlightGuard>,
}

fn claim_in_flight(
    state: &Shared,
    session_id: &str,
    selection_argv: Option<&[String]>,
    extend_cached_to_profile_ttl: bool,
) -> Result<ClaimedResolution, Failure> {
    let inactive = || Failure::new("session_inactive", "Session is stopped or expired.");
    loop {
        let wait_action: Result<ClaimedResolution, (Vec<InFlightSlot>, Duration)> = {
            let mut st = lock(state);
            st.expire(Moment::now());
            let (profile, profile_revision) = st
                .sessions
                .get(session_id)
                .filter(|s| s.status == "active" && !st.stopping)
                .map(|s| (s.profile.clone(), s.profile_revision))
                .ok_or_else(inactive)?;
            let selection = selection_argv.map_or_else(
                || CredentialSelection::All(profile.credentials.clone()),
                |argv| profile.credential_selection(argv),
            );
            if extend_cached_to_profile_ttl && profile.cache_ttl_seconds > 0 {
                st.extend_session_cached_secrets(session_id, profile.cache_ttl_seconds);
            }
            let (cached, missing) = st.prepare_credentials(&profile, &selection);
            if profile.cache_ttl_seconds == 0 || missing.is_empty() {
                let stamp = st.resolution_stamp(&profile, profile_revision, &missing);
                drop(st);
                Ok(ClaimedResolution {
                    profile,
                    cached,
                    missing,
                    stamp,
                    guard: None,
                })
            } else {
                let waiting: Vec<InFlightSlot> = missing
                    .values()
                    .filter_map(|reference| {
                        st.in_flight
                            .get(&(profile.provider, reference.clone()))
                            .cloned()
                    })
                    .collect();
                if waiting.is_empty() {
                    let mut claimed = Vec::new();
                    for reference in missing.values() {
                        let key = (profile.provider, reference.clone());
                        if !st.in_flight.contains_key(&key) {
                            st.in_flight
                                .insert(key.clone(), Arc::new((Mutex::new(false), Condvar::new())));
                            claimed.push(key);
                        }
                    }
                    let stamp = st.resolution_stamp(&profile, profile_revision, &missing);
                    drop(st);
                    Ok(ClaimedResolution {
                        profile,
                        cached,
                        missing,
                        stamp,
                        guard: Some(InFlightGuard {
                            state: Arc::clone(state),
                            keys: claimed,
                        }),
                    })
                } else {
                    drop(st);
                    let wait_budget =
                        Duration::from_secs(profile.provider_timeout_secs().saturating_add(5));
                    Err((waiting, wait_budget))
                }
            }
        };
        match wait_action {
            Ok(ready) => return Ok(ready),
            Err((slots, budget)) => wait_for_in_flight(&slots, budget),
        }
    }
}

fn launch(
    state: &Shared,
    session: &str,
    operation: &str,
    invocation: &Invocation,
) -> Result<(Child, ChildStdout, ResolutionStamp, Option<InFlightGuard>), Failure> {
    let ClaimedResolution {
        profile,
        cached: cached_creds,
        missing: missing_creds,
        stamp,
        guard,
    } = claim_in_flight(state, session, Some(&invocation.argv), false)?;
    let mut state = lock(state);
    state.expire(Moment::now());
    if !state
        .sessions
        .get(session)
        .is_some_and(|s| s.status == "active" && !state.stopping)
    {
        return Err(Failure::new(
            "session_inactive",
            "Session is stopped or expired.",
        ));
    }
    let cache = if cached_creds.is_empty() && missing_creds.is_empty() {
        "none"
    } else if profile.cache_ttl_seconds == 0 && !profile.inherit_cache {
        "disabled"
    } else if missing_creds.is_empty() {
        "hit"
    } else {
        "miss"
    };
    if let Some(op) = state.operations.get_mut(operation) {
        op.cache = cache.into();
    }
    state.persist()?;
    let cached_arg = (!cached_creds.is_empty()).then_some(cached_creds);
    let worker = execution::spawn(&profile, invocation, cached_arg, missing_creds)?;
    if let Some(op) = state.operations.get_mut(operation) {
        op.status = "running";
        *lock(&op.control) = Some(worker.control);
    }
    drop(state);
    Ok((worker.child, worker.output, stamp, guard))
}

fn run_operation(
    state: &Shared,
    mut stream: Option<UnixStream>,
    session: &str,
    operation: &str,
    invocation: &Invocation,
) {
    let worker = launch(state, session, operation, invocation);
    let (mut child, output, stamp, mut in_flight_guard) = match worker {
        Ok(worker) => worker,
        Err(error) => {
            lock(state).finish(operation, "failed", None);
            send(&mut stream, &error_response(error));
            return;
        }
    };
    // Acknowledgement also promises that a signal can reach the guardian.
    send(
        &mut stream,
        &Response::Accepted {
            operation: operation.to_owned(),
        },
    );
    let mut output = BufReader::new(output);
    loop {
        let frame = read_frame::<_, execution::WorkerFrame>(&mut output);
        if let Ok(execution::WorkerFrame::Resolved { entries }) = frame {
            let resolved_refs: Vec<String> = entries
                .iter()
                .map(|entry| entry.reference.clone())
                .collect();
            lock(state).cache_resolved_entries(session, &stamp, entries);
            if let Some(guard) = in_flight_guard.as_mut() {
                for reference in &resolved_refs {
                    guard.release_key(stamp.provider, reference);
                }
            }
            continue;
        }
        drop(in_flight_guard.take());
        match frame.map(|frame| match frame {
            execution::WorkerFrame::Output { response } => response,
            execution::WorkerFrame::Resolved { .. } => Response::Error {
                code: "worker_protocol".into(),
                message: "Invalid worker frame.".into(),
            },
        }) {
            // The guardian discards output itself; this holds even if it did not.
            Ok(Response::Output { .. }) if invocation.status_only => {}
            Ok(response @ Response::Output { .. }) => send(&mut stream, &response),
            Ok(Response::Finished { exit_code }) => {
                lock(state).finish(
                    operation,
                    if exit_code == 0 {
                        "succeeded"
                    } else {
                        "failed"
                    },
                    Some(exit_code),
                );
                if lock(state).journal_failed {
                    send(
                        &mut stream,
                        &error_response(Failure::new(
                            "outcome_unknown",
                            "History could not be committed; inspect operation status.",
                        )),
                    );
                } else {
                    send(&mut stream, &Response::Finished { exit_code });
                }
                break;
            }
            Ok(response @ Response::Error { .. }) => {
                lock(state).finish(operation, "failed", None);
                send(&mut stream, &response);
                break;
            }
            _ => {
                lock(state).finish(operation, "unknown", None);
                send(
                    &mut stream,
                    &error_response(Failure::new(
                        "outcome_unknown",
                        "Worker connection was lost; inspect status and do not replay the operation.",
                    )),
                );
                break;
            }
        }
    }
    let _ = child.wait();
}

/// Fills any missing credentials for a session without running a command.
/// Already-cached secrets are reused (and extended to at least this session's
/// cache TTL); concurrent callers share a single provider resolution.
fn warm_credentials(state: &Shared, session: &str) -> Result<Value, Failure> {
    let inactive = || Failure::new("session_inactive", "Session is stopped or expired.");
    let id = {
        let mut st = lock(state);
        st.expire(Moment::now());
        let id = st.session_id(session)?;
        let (is_empty, cache_ttl) = st
            .sessions
            .get(&id)
            .filter(|entry| entry.status == "active" && !st.stopping)
            .map(|entry| {
                (
                    entry.profile.credentials.is_empty(),
                    entry.profile.cache_ttl_seconds,
                )
            })
            .ok_or_else(inactive)?;
        drop(st);
        if is_empty {
            return Ok(json!({"status":"ready","session":id,"cached":0,"resolved":0}));
        }
        if cache_ttl == 0 {
            return Err(Failure::new(
                "cache_disabled",
                "This session does not cache credentials.",
            ));
        }
        id
    };
    let ClaimedResolution {
        profile,
        missing: missing_creds,
        stamp,
        mut guard,
        ..
    } = claim_in_flight(state, &id, None, true)?;
    let to_resolve = missing_creds.len();
    let already_cached = profile.credentials.len().saturating_sub(to_resolve);
    if missing_creds.is_empty() {
        return Ok(json!({
            "status": "ready",
            "session": id,
            "cached": already_cached,
            "resolved": 0,
        }));
    }
    let execution::Worker {
        mut child,
        control,
        output,
    } = execution::spawn_resolver(&profile, missing_creds)?;
    let (outcome, insert_outcome) =
        collect_resolver_output(state, &id, &stamp, output, guard.as_mut());
    drop(control);
    let _ = child.wait();
    drop(guard);
    outcome?;
    let mut st = lock(state);
    st.expire(Moment::now());
    let Some(entry) = st
        .sessions
        .get(&id)
        .filter(|entry| entry.status == "active")
    else {
        return Err(inactive());
    };
    let all_present = entry.profile.credentials.values().all(|reference| {
        st.secret_cache
            .contains_key(&(entry.profile.provider, reference.clone()))
    });
    if insert_outcome.skipped_full {
        return Err(Failure::new(
            "cache_full",
            "Daemon secret cache capacity reached; run 'latchrun cache clear' to free space.",
        ));
    }
    if insert_outcome.skipped_invalidated || !all_present {
        return Err(Failure::new(
            "cache_invalidated",
            "Cache was cleared, expired, or session profile changed while credentials were resolving; retry warm.",
        ));
    }
    st.persist()?;
    drop(st);
    Ok(json!({
        "status": "ready",
        "session": id,
        "cached": already_cached,
        "resolved": to_resolve,
    }))
}

fn collect_resolver_output(
    state: &Shared,
    session_id: &str,
    stamp: &ResolutionStamp,
    output: ChildStdout,
    mut guard: Option<&mut InFlightGuard>,
) -> (Result<(), Failure>, CacheInsertOutcome) {
    let mut output = BufReader::new(output);
    let mut insert_outcome = CacheInsertOutcome::default();
    let outcome = loop {
        match read_frame::<_, execution::WorkerFrame>(&mut output) {
            Ok(execution::WorkerFrame::Resolved { entries }) => {
                let resolved_refs: Vec<String> = entries
                    .iter()
                    .map(|entry| entry.reference.clone())
                    .collect();
                let res = lock(state).cache_resolved_entries(session_id, stamp, entries);
                insert_outcome.skipped_full |= res.skipped_full;
                insert_outcome.skipped_invalidated |= res.skipped_invalidated;
                if let Some(in_flight) = guard.as_deref_mut() {
                    for reference in &resolved_refs {
                        in_flight.release_key(stamp.provider, reference);
                    }
                }
            }
            Ok(execution::WorkerFrame::Output {
                response: Response::Finished { exit_code: 0 },
            }) => break Ok(()),
            Ok(execution::WorkerFrame::Output {
                response: Response::Error { code, message },
            }) => break Err(Failure { code, message }),
            _ => break Err(crate::providers::failure()),
        }
    };
    (outcome, insert_outcome)
}

fn handle(state: &Shared, mut stream: UnixStream) {
    let Ok(request) = read_frame::<_, Request>(&mut BufReader::new(&mut stream)) else {
        let _ = write_frame(
            &mut stream,
            &error_response(Failure::new("invalid_request", "Invalid request.")),
        );
        return;
    };
    if let Request::Warm { session } = &request {
        let response = warm_credentials(state, session)
            .map_or_else(error_response, |data| Response::Ok { data });
        let _ = write_frame(&mut stream, &response);
        return;
    }
    let request = match request {
        Request::Shell {
            session,
            operation,
            script,
            input,
        } => {
            let result = {
                let state = lock(state);
                state.session_id(&session).and_then(|id| {
                    state
                        .sessions
                        .get(&id)
                        .ok_or_else(|| Failure::new("unknown_session", "Session not found."))
                        .and_then(|s| s.profile.shell_command(&script))
                })
            };
            match result {
                Ok(argv) => Request::Run {
                    session,
                    operation,
                    argv,
                    input,
                    origin: Origin::Cli,
                    status_only: false,
                    working_dir: None,
                },
                Err(error) => {
                    let mut state = lock(state);
                    state.deny(&session, &operation);
                    drop(state);
                    let _ = write_frame(&mut stream, &error_response(error));
                    return;
                }
            }
        }
        request => request,
    };
    if let Request::Run {
        session,
        operation,
        argv,
        input,
        origin,
        status_only,
        working_dir,
    } = request
    {
        let mut invocation = Invocation {
            argv,
            input,
            status_only,
            workspace: None,
        };
        let reserved = admit_run(
            state,
            &session,
            &operation,
            &mut invocation,
            working_dir.as_deref(),
            origin,
        );
        match reserved {
            Ok(id) => run_operation(state, Some(stream), &id, &operation, &invocation),
            Err(error) => {
                let mut state = lock(state);
                state.deny(&session, &operation);
                drop(state);
                let _ = write_frame(&mut stream, &error_response(error));
            }
        }
    } else {
        let result = {
            let mut state = lock(state);
            let before = state.sequence;
            let result = dispatch(&mut state, request);
            if before == state.sequence {
                result
            } else {
                state.persist().and(result)
            }
        };
        let response = result.map_or_else(error_response, |data| Response::Ok { data });
        let _ = write_frame(&mut stream, &response);
    }
}

struct SocketGuard(PathBuf);
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn listener(runtime: &Path) -> Result<(UnixListener, Flock<File>, SocketGuard), Failure> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(runtime.join("service.lock"))
        .map_err(|_| Failure::new("runtime_error", "Cannot open service lock."))?;
    if !file
        .metadata()
        .map_err(|_| Failure::new("runtime_error", "Cannot inspect service lock."))?
        .is_file()
    {
        return Err(Failure::new(
            "runtime_error",
            "Service lock is not a regular file.",
        ));
    }
    let lock = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|_| {
        Failure::new(
            "service_running",
            "Another service owns this runtime directory.",
        )
    })?;
    let socket = runtime.join("service.sock");
    match fs::symlink_metadata(&socket) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(Failure::new(
                    "runtime_error",
                    "Socket path is not a socket.",
                ));
            }
            match UnixStream::connect(&socket) {
                Ok(_) => {
                    return Err(Failure::new(
                        "service_running",
                        "A service is already listening.",
                    ));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    fs::remove_file(&socket).map_err(|_| {
                        Failure::new("runtime_error", "Cannot remove stale socket.")
                    })?;
                }
                Err(_) => return Err(Failure::new("runtime_error", "Cannot verify stale socket.")),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(Failure::new("runtime_error", "Cannot inspect socket path.")),
    }
    let listener = UnixListener::bind(&socket)
        .map_err(|_| Failure::new("runtime_error", "Cannot bind service socket."))?;
    let guard = SocketGuard(socket.clone());
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .map_err(|_| Failure::new("runtime_error", "Cannot secure service socket."))?;
    listener
        .set_nonblocking(true)
        .map_err(|_| Failure::new("runtime_error", "Cannot configure service socket."))?;
    Ok((listener, lock, guard))
}

struct ClientGuard(Arc<AtomicUsize>);
impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn serve(runtime: &Path, data: &Path) -> Result<(), Failure> {
    nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0)
        .map_err(|_| Failure::new("service_error", "Cannot disable core dumps."))?;
    let installed = Installed::capture()?;
    let (listener, _lock, _socket) = listener(runtime)?;
    let state = Arc::new(Mutex::new(State {
        installed: Some(installed),
        ..State::recover(runtime, data)?
    }));
    let stopping = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&stopping))
            .map_err(|_| Failure::new("service_error", "Cannot register service signals."))?;
    }
    let clients = Arc::new(AtomicUsize::new(0));
    loop {
        {
            let mut state = lock(&state);
            let sequence = state.sequence;
            state.expire(Moment::now());
            if stopping.load(Ordering::Relaxed) {
                state.shutdown();
            }
            if state.sequence != sequence && state.persist().is_err() {
                state.shutdown();
            }
            if state.stopping {
                break;
            }
        }
        match listener.accept() {
            Ok((stream, _)) => {
                // macOS inherits a listener's nonblocking flag on accepted sockets.
                // Framed writes must complete under the per-connection deadlines.
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                if clients.load(Ordering::Relaxed) >= MAX_CLIENTS {
                    drop(stream);
                    continue;
                }
                if stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .is_err()
                    || stream
                        .set_write_timeout(Some(Duration::from_millis(250)))
                        .is_err()
                {
                    continue;
                }
                clients.fetch_add(1, Ordering::Relaxed);
                let guard = ClientGuard(Arc::clone(&clients));
                let state = Arc::clone(&state);
                let _ = thread::Builder::new()
                    .name("client".to_owned())
                    .spawn(move || {
                        let _guard = guard;
                        handle(&state, stream);
                    });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                lock(&state).shutdown();
                break;
            }
        }
    }
    // Guardians observe control EOF even if a client disconnected long ago.
    let deadline = Instant::now() + Duration::from_secs(5);
    while (clients.load(Ordering::Relaxed) > 0
        || lock(&state).operations.values().any(Operation::active))
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{CommandRule, Provider};

    fn fixture(started: Moment) -> Result<(State, Vec<String>), Failure> {
        let executable = fs::canonicalize("/bin/echo")?;
        let argv = vec![executable.to_string_lossy().into_owned()];
        let profile = Profile {
            project: std::env::temp_dir(),
            purpose: "private-purpose".into(),
            ttl_seconds: 10,
            timeout_seconds: 5,
            provider: Provider::Fake,
            credentials: BTreeMap::from([("TOKEN".into(), "fake://private-reference".into())]),
            commands: vec![CommandRule {
                executable,
                args: Vec::new(),
                ..CommandRule::default()
            }],
            op_path: None,
            ssh_auth_sock: None,
            ..Profile::default()
        };
        let mut state = State::default();
        state.sessions.insert(
            "session".into(),
            Session {
                id: "session".into(),
                name: "work".into(),
                profile,
                profile_revision: 1,
                started,
                created_at: 1,
                status: "active",
            },
        );
        Ok((state, argv))
    }

    #[test]
    fn reserved_ids_survive_outcomes_and_expiry() -> Result<(), Failure> {
        let now = Moment::now();
        let (mut state, argv) = fixture(now)?;
        state.reserve("work", "operation", &argv, Origin::Cli)?;
        state.finish("operation", "unknown", None);
        assert!(
            matches!(state.reserve("work", "operation", &argv, Origin::Cli), Err(error) if error.code == "duplicate_operation")
        );
        state.expire(now.after(Duration::from_secs(9)));
        assert_eq!(state.session_view("session")["status"], "active");
        state.expire(now.after(Duration::from_secs(10)));
        assert_eq!(state.session_view("session")["status"], "expired");
        assert!(
            matches!(state.reserve("work", "new-operation", &argv, Origin::Cli), Err(error) if error.code == "session_inactive")
        );
        assert!(
            matches!(state.reserve("work", "operation", &argv, Origin::Cli), Err(error) if error.code == "duplicate_operation")
        );
        assert!(State::default().session_id("work").is_err());
        Ok(())
    }

    #[test]
    fn cached_credentials_expire_on_the_access_after_their_lifetime() -> Result<(), Failure> {
        let now = Moment::now();
        let (mut state, _) = fixture(now)?;
        state.secret_cache.insert(
            (Provider::Fake, "fake://private-reference".into()),
            CachedSecret {
                value: b"fake".to_vec(),
                env_name: "TOKEN".into(),
                original_fetched_at: 1,
                renewed: now,
                ttl_seconds: 5,
                expires_at: 6,
            },
        );
        let cached = |state: &State| {
            state
                .secret_cache
                .contains_key(&(Provider::Fake, "fake://private-reference".into()))
        };
        state.expire(now.after(Duration::from_secs(4)));
        assert!(cached(&state));
        // One access after a long sleep is enough; nothing has to tick meanwhile.
        state.expire(now.after(Duration::from_secs(5)));
        assert!(!cached(&state));
        Ok(())
    }

    #[test]
    fn unattended_sessions_also_expire_by_wall_clock() -> Result<(), Failure> {
        // The wall-clock deadline applies even if no elapsed time was observed.
        let now = Moment::now();
        let (mut attended, _) = fixture(now)?;
        attended.expire(now);
        assert_eq!(attended.session_view("session")["status"], "active");

        let (mut unattended, _) = fixture(now)?;
        if let Some(session) = unattended.sessions.get_mut("session") {
            session.profile.grant.unattended = true;
        }
        unattended.expire(now);
        assert_eq!(unattended.session_view("session")["status"], "expired");
        Ok(())
    }

    #[test]
    fn stop_between_acceptance_and_spawn_denies_execution() -> Result<(), Failure> {
        let (mut state, argv) = fixture(Moment::now())?;
        state.reserve("work", "operation", &argv, Origin::Cli)?;
        state.stop_session("session", "stopped");
        let state = Arc::new(Mutex::new(state));
        assert!(
            matches!(launch(&state, "session", "operation", &Invocation { argv, ..Invocation::default() }), Err(error) if error.code == "session_inactive")
        );
        Ok(())
    }

    #[test]
    fn full_operation_ledger_fits_ipc_and_never_evicts_ids() -> Result<(), Failure> {
        let (mut state, argv) = fixture(Moment::now())?;
        for number in 0..MAX_OPERATIONS {
            let operation = format!("{number:064}");
            state.reserve("work", &operation, &argv, Origin::Cli)?;
            state.finish(&operation, "succeeded", Some(0));
        }
        assert!(
            matches!(state.reserve("work", "overflow", &argv, Origin::Cli), Err(error) if error.code == "capacity")
        );
        assert!(
            matches!(state.reserve("work", &format!("{:064}", 0), &argv, Origin::Cli), Err(error) if error.code == "duplicate_operation")
        );
        let response = Response::Ok {
            data: dispatch(&mut state, Request::Status { session: None })?,
        };
        let mut frame = Vec::new();
        write_frame(&mut frame, &response)?;
        // Leave room for every session header and full-length generated session IDs.
        assert!(
            frame.len() + MAX_OPERATIONS * 64 + MAX_SESSIONS * 1024 < crate::protocol::MAX_FRAME
        );
        assert_eq!(state.events.len(), MAX_EVENTS);
        Ok(())
    }

    #[test]
    fn seeded_lifecycle_sequences_preserve_operation_identity() -> Result<(), Failure> {
        // Exercise production transitions with deterministic time and fault outcomes.
        for seed in [1_u64, 7, 42, 2026] {
            let now = Moment::now();
            let (mut state, argv) = fixture(now)?;
            let mut rng = seed;
            let mut expired = false;
            for step in 0..1024_u64 {
                rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let operation = format!("op{}", rng % 32);
                let known = state.operations.contains_key(&operation);
                match rng % 7 {
                    0 => state.finish(&operation, "unknown", None),
                    1 => state.finish(&operation, "succeeded", Some(0)),
                    2 if step > 100 => {
                        state.expire(now.after(Duration::from_secs(10)));
                        expired = true;
                    }
                    _ => {
                        let result = state.reserve("work", &operation, &argv, Origin::Cli);
                        if known {
                            assert!(
                                matches!(result, Err(error) if error.code == "duplicate_operation")
                            );
                        } else if expired {
                            assert!(
                                matches!(result, Err(error) if error.code == "session_inactive")
                            );
                        } else {
                            result?;
                        }
                    }
                }
                assert!(state.events.len() <= MAX_EVENTS);
                assert!(state.operations.len() <= 32);
                let view = state.session_view("session").to_string();
                assert!(!view.contains("private-purpose"));
                assert!(!view.contains("private-reference"));
                assert!(!view.contains("/bin/echo"));
            }
        }
        Ok(())
    }
}
