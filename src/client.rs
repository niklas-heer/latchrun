use std::{
    collections::BTreeMap,
    env,
    fs::File,
    io::{self, BufReader, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::protocol::{
    CommandScope, CredentialSelection, Failure, InputMode, MAX_FRAME, MAX_LIFETIME_SECONDS,
    MAX_TIMEOUT_SECONDS, Origin, Profile, Provider, Request, Response, SessionGrant,
    prepare_runtime, random_id, read_frame, validate_id, write_frame,
};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM, SIGWINCH},
    iterator::Signals,
};

pub fn main_cli() -> Result<i32, Failure> {
    let mut args: Vec<String> = env::args_os()
        .skip(1)
        .map(|arg| arg.into_string().map_err(|_| usage()))
        .collect::<Result<_, _>>()?;
    let mut runtime = env::var_os("LATCHRUN_RUNTIME_DIR").map(PathBuf::from);
    let mut data = env::var_os("LATCHRUN_DATA_DIR").map(PathBuf::from);
    while args
        .first()
        .is_some_and(|arg| matches!(arg.as_str(), "--runtime-dir" | "--data-dir"))
    {
        if args.len() < 2 {
            return Err(usage());
        }
        let flag = args.remove(0);
        let path = PathBuf::from(args.remove(0));
        if flag == "--runtime-dir" {
            runtime = Some(path);
        } else {
            data = Some(path);
        }
    }
    // Help and version must work whatever the environment says about storage.
    if matches!(
        args.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        [] | ["--help" | "-h" | "--version" | "-V"]
    ) {
        return Ok(print_about(&args));
    }
    let data = data.map_or_else(|| runtime.clone().map_or_else(default_data_dir, Ok), Ok)?;
    if !data.is_absolute() {
        return Err(usage());
    }
    let default_runtime = runtime.is_none();
    let runtime = runtime
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/latchrun-{}", nix::unistd::getuid())));
    dispatch_cli(&runtime, &data, default_runtime, &args)
}

fn default_data_dir() -> Result<PathBuf, Failure> {
    // The XDG base directory specification treats an empty value as unset.
    if let Some(path) = env::var_os("XDG_CONFIG_HOME").filter(|path| !path.is_empty()) {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(usage());
        }
        return Ok(path.join("latchrun"));
    }
    let user = nix::unistd::User::from_uid(nix::unistd::getuid())
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    Ok(user.dir.join(".config/latchrun"))
}

fn print_about(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("latchrun {}", env!("CARGO_PKG_VERSION"));
    } else {
        print_help();
    }
    0
}

fn dispatch_cli(
    runtime: &Path,
    data: &Path,
    default_runtime: bool,
    args: &[String],
) -> Result<i32, Failure> {
    if let Some(result) = statistics_cli(runtime, data, args) {
        return result;
    }
    if let Some(result) = cache_and_profile_cli(runtime, args) {
        return result;
    }
    if let Some(result) = session_cli(runtime, data, default_runtime, args) {
        return result;
    }
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["service", "serve"] => {
            prepare_runtime(runtime)?;
            crate::service::serve(runtime, data)?;
            Ok(0)
        }
        ["service", "start"] => {
            start_service(runtime, data, default_runtime, false)?;
            Ok(0)
        }
        ["service", "start", "--restart"] | ["service", "restart"] => {
            start_service(runtime, data, default_runtime, true)?;
            Ok(0)
        }
        ["service", "status"] => show(runtime, &Request::Ping {}),
        ["service", "stop"] => show(runtime, &Request::Shutdown {}),
        ["dashboard", "serve"] => {
            crate::dashboard::serve(runtime, 0)?;
            Ok(0)
        }
        ["dashboard", "serve", "--port", port] => {
            crate::dashboard::serve(runtime, port.parse().map_err(|_| usage())?)?;
            Ok(0)
        }
        ["agent", "serve"] => {
            crate::agent::serve(runtime)?;
            Ok(0)
        }
        ["events"] => show(runtime, &Request::Events { session: None }),
        ["events", session] => {
            validate_id(session)?;
            show(
                runtime,
                &Request::Events {
                    session: Some((*session).into()),
                },
            )
        }
        ["inspect", session] => {
            validate_id(session)?;
            show(
                runtime,
                &Request::Inspect {
                    session: (*session).into(),
                },
            )
        }
        ["run", session, rest @ ..] => run(runtime, session, rest),
        _ => Err(usage()),
    }
}

fn session_cli(
    runtime: &Path,
    data: &Path,
    default_runtime: bool,
    args: &[String],
) -> Option<Result<i32, Failure>> {
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    Some(match args.as_slice() {
        ["session", "start", name, "--profile", path, options @ ..] => {
            open_session(runtime, name, path, options, SessionAction::Start)
        }
        [
            "session",
            "resume",
            session,
            "--profile",
            path,
            options @ ..,
        ] => open_session(runtime, session, path, options, SessionAction::Resume),
        [
            "session",
            "reload",
            session,
            "--profile",
            path,
            options @ ..,
        ] => open_session(runtime, session, path, options, SessionAction::Reload),
        ["session", "up", name, options @ ..] => {
            session_up(runtime, data, default_runtime, name, options)
        }
        ["session", "extend", session, "--for", duration] => validate_id(session)
            .and_then(|()| parse_duration(duration))
            .and_then(|ttl_seconds| {
                show(
                    runtime,
                    &Request::Extend {
                        session: (*session).into(),
                        ttl_seconds,
                    },
                )
            }),
        ["session", "ready", session] => validate_id(session).and_then(|()| {
            show(
                runtime,
                &Request::Ready {
                    session: (*session).into(),
                },
            )
        }),
        ["session", "refresh", session] => show(
            runtime,
            &Request::Refresh {
                session: (*session).into(),
            },
        ),
        ["session", "status" | "list"] => show(runtime, &Request::Status { session: None }),
        ["session", "status" | "reconnect", session] => validate_id(session).and_then(|()| {
            show(
                runtime,
                &Request::Status {
                    session: Some((*session).into()),
                },
            )
        }),
        ["session", "stop", session] => validate_id(session).and_then(|()| {
            show(
                runtime,
                &Request::Stop {
                    session: (*session).into(),
                },
            )
        }),
        _ => return None,
    })
}

fn cache_and_profile_cli(runtime: &Path, args: &[String]) -> Option<Result<i32, Failure>> {
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    Some(match args.as_slice() {
        ["profile", "check", path] => check_profile(Path::new(path), None),
        ["profile", "check", path, "--", command @ ..] if !command.is_empty() => {
            check_profile(Path::new(path), Some(command))
        }
        ["cache", "status" | "list"] => show(runtime, &Request::CacheStatus {}),
        ["cache", "extend", "--for", duration] => parse_duration(duration)
            .and_then(|ttl_seconds| show(runtime, &Request::CacheExtend { ttl_seconds })),
        ["cache", "clear"] => show(runtime, &Request::CacheClear { target: None }),
        ["cache", "clear", target] => show(
            runtime,
            &Request::CacheClear {
                target: Some((*target).into()),
            },
        ),
        _ => return None,
    })
}

fn statistics_cli(runtime: &Path, data: &Path, args: &[String]) -> Option<Result<i32, Failure>> {
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    Some(match args.as_slice() {
        ["history", "prune", "--keep", keep] => keep
            .parse()
            .map_err(|_| usage())
            .and_then(|keep| show(runtime, &Request::Prune { keep })),
        ["stats"] => show(runtime, &Request::Analytics { days: 7 }),
        ["stats", "--days", days] => days
            .parse()
            .map_err(|_| usage())
            .and_then(|days| show(runtime, &Request::Analytics { days })),
        ["data", "path"] => {
            println!(
                "{}",
                serde_json::json!({"directory":data,"database":data.join("analytics.sqlite3")})
            );
            Ok(0)
        }
        [
            "activity",
            "record",
            "--id",
            id,
            "--agent",
            agent,
            "--tool",
            tool,
            "--duration-ms",
            duration,
            "--outcome",
            outcome,
        ] => duration
            .parse()
            .map_err(|_| usage())
            .and_then(|duration_ms| {
                let success = match *outcome {
                    "success" => true,
                    "error" => false,
                    _ => return Err(usage()),
                };
                show(
                    runtime,
                    &Request::Activity {
                        id: (*id).into(),
                        agent: (*agent).into(),
                        tool: (*tool).into(),
                        duration_ms,
                        success,
                        source: "external".into(),
                    },
                )
            }),
        _ => return None,
    })
}

#[derive(Clone, Copy)]
enum SessionAction {
    Start,
    Resume,
    Reload,
}

#[derive(Default)]
struct SessionOptions {
    profile_path: Option<PathBuf>,
    project: Option<PathBuf>,
    for_seconds: Option<u64>,
    unattended_seconds: Option<u64>,
    timeout_seconds: Option<u64>,
    command_scope: Option<CommandScope>,
    warm: bool,
    inherit_cache: Option<bool>,
    secrets: BTreeMap<String, String>,
    extra_path: Vec<PathBuf>,
    op_path: Option<PathBuf>,
    provider_path: Option<PathBuf>,
}

impl SessionOptions {
    fn parse(mut arguments: &[&str], allow_up_flags: bool) -> Result<Self, Failure> {
        let mut options = Self::default();
        loop {
            arguments = match arguments {
                [] => {
                    if options.profile_path.is_some() && options.project.is_some() {
                        return Err(Failure::new(
                            "usage",
                            "Cannot combine --project with --profile; project comes from the profile file.",
                        ));
                    }
                    return Ok(options);
                }
                ["--profile", path, rest @ ..]
                    if allow_up_flags && options.profile_path.is_none() =>
                {
                    options.profile_path = Some(PathBuf::from(path));
                    rest
                }
                ["--project", dir, rest @ ..] if allow_up_flags && options.project.is_none() => {
                    options.project = Some(PathBuf::from(dir));
                    rest
                }
                ["--for", duration, rest @ ..]
                    if options.for_seconds.is_none() && options.unattended_seconds.is_none() =>
                {
                    options.for_seconds = Some(parse_duration(duration)?);
                    rest
                }
                ["--unattended", duration, rest @ ..]
                    if options.unattended_seconds.is_none() && options.for_seconds.is_none() =>
                {
                    options.unattended_seconds = Some(parse_duration(duration)?);
                    rest
                }
                ["--timeout", duration, rest @ ..]
                    if allow_up_flags && options.timeout_seconds.is_none() =>
                {
                    let secs = parse_duration(duration)?;
                    if secs > MAX_TIMEOUT_SECONDS {
                        return Err(Failure::new(
                            "usage",
                            "Command --timeout exceeds the 24-hour (86400s) maximum.",
                        ));
                    }
                    options.timeout_seconds = Some(secs);
                    rest
                }
                ["--allow", scope, rest @ ..] if options.command_scope.is_none() => {
                    options.command_scope = Some(match *scope {
                        "exact" => CommandScope::Exact,
                        "any-args" => CommandScope::AnyArgs,
                        "any-command" => CommandScope::AnyCommand,
                        _ => return Err(usage()),
                    });
                    rest
                }
                ["--warm", rest @ ..] if !options.warm => {
                    options.warm = true;
                    rest
                }
                ["--inherit-cache", rest @ ..] if options.inherit_cache.is_none() => {
                    options.inherit_cache = Some(true);
                    rest
                }
                ["--no-inherit-cache", rest @ ..]
                    if allow_up_flags && options.inherit_cache.is_none() =>
                {
                    options.inherit_cache = Some(false);
                    rest
                }
                ["--secret", spec, rest @ ..] if allow_up_flags => {
                    let (name, reference) = spec.split_once('=').ok_or_else(usage)?;
                    if name.is_empty() || reference.is_empty() {
                        return Err(usage());
                    }
                    options
                        .secrets
                        .insert(name.to_owned(), reference.to_owned());
                    rest
                }
                ["--extra-path", dir, rest @ ..] if allow_up_flags => {
                    options.extra_path.push(PathBuf::from(dir));
                    rest
                }
                ["--op-path", path, rest @ ..] if allow_up_flags && options.op_path.is_none() => {
                    options.op_path = Some(PathBuf::from(path));
                    rest
                }
                ["--provider-path", path, rest @ ..]
                    if allow_up_flags && options.provider_path.is_none() =>
                {
                    options.provider_path = Some(PathBuf::from(path));
                    rest
                }
                _ => return Err(usage()),
            };
        }
    }
}

/// Accepts one whole number with a unit: `s`, `m`, `h`, `d`, or `w`, up to 30 days.
fn parse_duration(value: &str) -> Result<u64, Failure> {
    let (digits, unit_seconds) = value
        .strip_suffix('s')
        .map(|digits| (digits, 1))
        .or_else(|| value.strip_suffix('m').map(|digits| (digits, 60)))
        .or_else(|| value.strip_suffix('h').map(|digits| (digits, 3600)))
        .or_else(|| value.strip_suffix('d').map(|digits| (digits, 86_400)))
        .or_else(|| value.strip_suffix('w').map(|digits| (digits, 7 * 86_400)))
        .ok_or_else(usage)?;
    let seconds = digits
        .parse::<u64>()
        .ok()
        .and_then(|count| count.checked_mul(unit_seconds))
        .ok_or_else(usage)?;
    if seconds == 0 {
        return Err(usage());
    }
    if seconds > MAX_LIFETIME_SECONDS {
        return Err(Failure::new(
            "usage",
            "Duration exceeds the 30-day (30d) maximum.",
        ));
    }
    Ok(seconds)
}

fn find_executable(name: &str) -> Option<PathBuf> {
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for dir in [
        "/usr/bin",
        "/bin",
        "/usr/local/bin",
        "/opt/homebrew/bin",
        "/run/current-system/sw/bin",
    ] {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn infer_provider(secrets: &BTreeMap<String, String>) -> Result<Provider, Failure> {
    let mut detected: Option<Provider> = None;
    for reference in secrets.values() {
        let provider = if reference.starts_with("op://") {
            Provider::OnePassword
        } else if reference.starts_with("pass://") {
            Provider::PasswordStore
        } else if reference.starts_with("file://") {
            Provider::File
        } else if reference.starts_with("fake://") {
            Provider::Fake
        } else {
            return Err(Failure::new(
                "invalid_profile",
                "Secret references must start with op://, pass://, file://, or fake://.",
            ));
        };
        if let Some(existing) = detected
            && existing != provider
        {
            return Err(Failure::new(
                "invalid_profile",
                "All --secret references in one session must use the same provider.",
            ));
        }
        detected = Some(provider);
    }
    Ok(detected.unwrap_or(Provider::Fake))
}

fn apply_session_options(profile: &mut Profile, options: &SessionOptions) -> Result<(), Failure> {
    if let Some(seconds) = options.unattended_seconds {
        profile.ttl_seconds = seconds;
        profile.cache_ttl_seconds = seconds;
        profile.grant.unattended = true;
    } else if let Some(seconds) = options.for_seconds {
        profile.ttl_seconds = seconds;
        profile.cache_ttl_seconds = seconds;
    }
    if let Some(seconds) = options.timeout_seconds {
        profile.timeout_seconds = seconds;
    }
    if let Some(scope) = options.command_scope {
        profile.command_scope = scope;
        profile.grant.command_scope = scope;
    } else {
        profile.grant.command_scope = profile.effective_command_scope();
    }
    if let Some(inherit) = options.inherit_cache {
        profile.inherit_cache = inherit;
    }
    if options.warm {
        profile.warm_on_start = true;
        if profile.cache_ttl_seconds == 0 && !profile.credentials.is_empty() {
            profile.cache_ttl_seconds = profile.ttl_seconds;
        }
    }
    for (name, reference) in &options.secrets {
        profile.credentials.insert(name.clone(), reference.clone());
    }
    for dir in &options.extra_path {
        if !profile.extra_path.contains(dir) {
            profile.extra_path.push(dir.clone());
        }
    }
    if let Some(path) = &options.op_path {
        profile.op_path = Some(path.clone());
    }
    if let Some(path) = &options.provider_path {
        profile.provider_path = Some(path.clone());
    }
    profile.validate()?;
    Ok(())
}

fn load_session_profile(path: &Path, options: &SessionOptions) -> Result<Profile, Failure> {
    let mut profile = parse_profile_unvalidated(path)?;
    apply_session_options(&mut profile, options)?;
    Ok(profile)
}

fn build_adhoc_profile(options: &SessionOptions) -> Result<Profile, Failure> {
    let project = match &options.project {
        Some(dir) => dir.clone(),
        None => env::current_dir()?,
    };
    let provider = infer_provider(&options.secrets)?;
    let ttl = options
        .unattended_seconds
        .or(options.for_seconds)
        .unwrap_or(7 * 86_400);
    let op_path = if provider == Provider::OnePassword && !options.secrets.is_empty() {
        options.op_path.clone().or_else(|| find_executable("op"))
    } else {
        options.op_path.clone()
    };
    let provider_path = if provider == Provider::PasswordStore {
        options
            .provider_path
            .clone()
            .or_else(|| find_executable("pass"))
    } else {
        options.provider_path.clone()
    };
    let mut profile = Profile {
        project,
        purpose: "Shared secrets session".into(),
        ttl_seconds: ttl,
        cache_ttl_seconds: ttl,
        timeout_seconds: options.timeout_seconds.unwrap_or(300),
        provider,
        credentials: options.secrets.clone(),
        op_path,
        provider_path,
        command_scope: options.command_scope.unwrap_or(CommandScope::AnyCommand),
        inherit_cache: options.inherit_cache.unwrap_or(true),
        warm_on_start: options.warm || options.unattended_seconds.is_some(),
        extra_path: options.extra_path.clone(),
        ..Profile::default()
    };
    apply_session_options(&mut profile, options)?;
    Ok(profile)
}

fn check_profile(path: &Path, command: Option<&[&str]>) -> Result<i32, Failure> {
    let profile = load_profile(path)?;
    let mut summary = serde_json::json!({
        "valid": true,
        "project": profile.project,
        "ttl_seconds": profile.ttl_seconds,
        "cache_ttl_seconds": profile.cache_ttl_seconds,
        "timeout_seconds": profile.timeout_seconds,
        "provider_timeout_seconds": profile.provider_timeout_secs(),
        "provider": profile.provider,
        "command_scope": profile.effective_command_scope(),
        "inherit_cache": profile.inherit_cache,
        "warm_on_start": profile.warm_on_start,
        "credentials_count": profile.credentials.len(),
        "commands_count": profile.commands.len(),
        "extra_path": profile.extra_path,
        "child_path": profile.child_path(),
    });
    if let Some(argv) = command {
        let first = argv.first().ok_or_else(usage)?;
        let resolved_exe = profile.resolve_executable(first)?;
        let mut resolved_argv: Vec<String> = argv.iter().map(|arg| (*arg).to_owned()).collect();
        resolved_exe
            .to_str()
            .ok_or_else(usage)?
            .clone_into(&mut resolved_argv[0]);
        let allowed = profile.authorize(&resolved_argv).is_ok();
        let matched_rule = profile
            .matching_rule(&resolved_argv)
            .map(|(index, _)| index);
        let (credential_mode, credentials) = match profile.credential_selection(&resolved_argv) {
            CredentialSelection::Subset(map) => ("subset", map.keys().cloned().collect::<Vec<_>>()),
            CredentialSelection::All(map) => (
                if profile.inherit_cache {
                    "all_plus_inherited"
                } else {
                    "all"
                },
                map.keys().cloned().collect::<Vec<_>>(),
            ),
        };
        summary["command_check"] = serde_json::json!({
            "resolved_executable": resolved_exe,
            "allowed": allowed,
            "matched_rule_index": matched_rule,
            "credential_mode": credential_mode,
            "credentials": credentials,
        });
    }
    serde_json::to_writer(io::stdout().lock(), &summary)
        .map_err(|_| Failure::new("io", "Could not write metadata."))?;
    println!();
    Ok(0)
}

fn open_session(
    runtime: &Path,
    name: &str,
    path: &str,
    options: &[&str],
    action: SessionAction,
) -> Result<i32, Failure> {
    validate_id(name)?;
    let options = SessionOptions::parse(options, false)?;
    let profile = load_session_profile(Path::new(path), &options)?;
    let should_warm = options.unattended_seconds.is_some() || options.warm || profile.warm_on_start;
    let fail_closed = options.unattended_seconds.is_some();
    let query = match action {
        SessionAction::Start => Request::Start {
            name: name.into(),
            profile,
        },
        SessionAction::Resume => Request::Resume {
            session: name.into(),
            profile,
        },
        SessionAction::Reload => Request::Reload {
            session: name.into(),
            profile,
        },
    };
    establish_session(runtime, name, &query, should_warm, fail_closed)
}

fn session_up(
    runtime: &Path,
    data: &Path,
    default_runtime: bool,
    name: &str,
    raw_options: &[&str],
) -> Result<i32, Failure> {
    validate_id(name)?;
    let options = SessionOptions::parse(raw_options, true)?;
    let replace_profile = options.profile_path.is_some();
    let profile = if let Some(path) = &options.profile_path {
        load_session_profile(path, &options)?
    } else {
        build_adhoc_profile(&options)?
    };
    if !matches!(request(runtime, &Request::Ping {}), Ok(Response::Ok { .. })) {
        start_service_quiet(runtime, data, default_runtime, false)?;
    }
    let query = Request::Up {
        name: name.into(),
        profile: profile.clone(),
        replace_profile,
        ttl_override: options.unattended_seconds.or(options.for_seconds),
        scope_override: options.command_scope,
        inherit_override: options.inherit_cache,
        warm_override: options.warm.then_some(true),
        unattended: options.unattended_seconds.is_some(),
        extra_secrets: options.secrets.clone(),
    };
    let action = match request(runtime, &query)? {
        Response::Ok { data } => data
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("started")
            .to_owned(),
        Response::Error { code, .. } if code == "invalid_request" => {
            return Err(Failure::new(
                "daemon_outdated",
                "The running Latchrun daemon predates 'session up'; run 'latchrun service restart' when ready to upgrade.",
            ));
        }
        Response::Error { code, message } => return Err(Failure { code, message }),
        _ => return Err(Failure::new("protocol", "Unexpected service response.")),
    };
    let should_warm =
        (options.unattended_seconds.is_some() || options.warm || profile.warm_on_start)
            && !profile.credentials.is_empty();
    let created_or_resumed = matches!(action.as_str(), "started" | "resumed");
    let fail_closed = options.unattended_seconds.is_some() && created_or_resumed;
    if should_warm && let Err(error) = warm_credentials(runtime, name) {
        if fail_closed {
            let _ = request(
                runtime,
                &Request::Stop {
                    session: name.into(),
                },
            );
        }
        return Err(error);
    }
    match request(
        runtime,
        &Request::Inspect {
            session: name.into(),
        },
    )? {
        Response::Ok { mut data } => {
            if let Some(object) = data.as_object_mut() {
                object.insert("action".into(), serde_json::json!(action));
            }
            serde_json::to_writer(io::stdout().lock(), &data)
                .map_err(|_| Failure::new("io", "Could not write metadata."))?;
            println!();
            Ok(0)
        }
        Response::Error { code, message } => Err(Failure { code, message }),
        _ => Err(Failure::new("protocol", "Unexpected service response.")),
    }
}

/// Resolves missing credentials upfront when warming or starting unattended.
/// Already-cached secrets in the daemon are reused without prompting.
fn establish_session(
    runtime: &Path,
    session: &str,
    query: &Request,
    should_warm: bool,
    fail_closed: bool,
) -> Result<i32, Failure> {
    if !should_warm {
        return show(runtime, query);
    }
    match request(runtime, query)? {
        Response::Ok { .. } => (),
        Response::Error { code, message } => return Err(Failure { code, message }),
        _ => return Err(Failure::new("protocol", "Unexpected service response.")),
    }
    if let Err(error) = warm_credentials(runtime, session) {
        if fail_closed {
            let _ = request(
                runtime,
                &Request::Stop {
                    session: session.into(),
                },
            );
        }
        return Err(error);
    }
    show(
        runtime,
        &Request::Inspect {
            session: session.into(),
        },
    )
}

fn warm_credentials(runtime: &Path, session: &str) -> Result<(), Failure> {
    let mut stream = connect(runtime)?;
    write_frame(
        &mut stream,
        &Request::Warm {
            session: session.into(),
        },
    )?;
    // The guardian's operation deadline bounds this wait, including a person answering a prompt.
    stream.set_read_timeout(None)?;
    match read_frame(&mut BufReader::new(stream))? {
        Response::Ok { .. } => Ok(()),
        Response::Error { code, message } => Err(Failure { code, message }),
        _ => Err(Failure::new("protocol", "Unexpected service response.")),
    }
}

fn parse_profile_unvalidated(path: &Path) -> Result<Profile, Failure> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_FRAME + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FRAME {
        return Err(Failure::new(
            "invalid_profile",
            "Profile exceeds the size limit.",
        ));
    }
    let profile: Profile = serde_json::from_slice(&bytes).map_err(|error| {
        Failure::new(
            "invalid_profile",
            &format!("Profile must be valid JSON with supported fields ({error})."),
        )
    })?;
    if profile.grant != SessionGrant::default() {
        return Err(Failure::new(
            "invalid_profile",
            "Do not set internal 'grant' in a profile; use command_scope, ttl_seconds, cache_ttl_seconds, or warm_on_start.",
        ));
    }
    Ok(profile)
}

fn load_profile(path: &Path) -> Result<Profile, Failure> {
    let mut profile = parse_profile_unvalidated(path)?;
    profile.validate()?;
    Ok(profile)
}

fn usage() -> Failure {
    Failure::new("usage", "Invalid arguments. Use latchrun --help.")
}

pub fn connect(runtime: &Path) -> Result<UnixStream, Failure> {
    prepare_runtime(runtime)?;
    let socket = runtime.join("service.sock");
    let metadata = socket.symlink_metadata().map_err(|_| unavailable())?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != nix::unistd::getuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(Failure::new(
            "unsafe_socket",
            "Service socket must be private and owned by this user.",
        ));
    }
    let stream = UnixStream::connect(socket).map_err(|_| unavailable())?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    Ok(stream)
}

fn unavailable() -> Failure {
    Failure::new(
        "service_unavailable",
        "Start the local service with latchrun service start. After a crash, previous operation outcomes are unknown; do not automatically replay them.",
    )
}

pub fn request(runtime: &Path, request: &Request) -> Result<Response, Failure> {
    let mut stream = connect(runtime)?;
    write_frame(&mut stream, request)?;
    read_frame(&mut BufReader::new(stream))
}

fn show(runtime: &Path, query: &Request) -> Result<i32, Failure> {
    match request(runtime, query)? {
        Response::Ok { data } => {
            serde_json::to_writer(io::stdout().lock(), &data)
                .map_err(|_| Failure::new("io", "Could not write metadata."))?;
            println!();
            Ok(0)
        }
        Response::Error { code, message } => Err(Failure { code, message }),
        _ => Err(Failure::new("protocol", "Unexpected service response.")),
    }
}

fn start_service(
    runtime: &Path,
    data: &Path,
    default_runtime: bool,
    force_restart: bool,
) -> Result<(), Failure> {
    start_service_quiet(runtime, data, default_runtime, force_restart)?;
    show(runtime, &Request::Ping {})?;
    Ok(())
}

fn count_running_activity(runtime: &Path, status: &serde_json::Value) -> (u64, u64, bool) {
    if let Some(active) = status
        .get("active_sessions")
        .and_then(serde_json::Value::as_u64)
    {
        let cached = status
            .get("cached_secrets")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        return (active, cached, true);
    }
    // Older daemons (e.g. v0.4.5) omit active_sessions/cached_secrets from Ping;
    // inspect legacy session status before deciding whether to restart.
    match request(runtime, &Request::Status { session: None }) {
        Ok(Response::Ok { data }) => {
            let active = data
                .get("sessions")
                .and_then(serde_json::Value::as_array)
                .map_or(0, |sessions| {
                    sessions
                        .iter()
                        .filter(|s| {
                            s.get("status").and_then(serde_json::Value::as_str) == Some("active")
                        })
                        .count() as u64
                });
            (active, 0, true)
        }
        _ => (0, 0, false),
    }
}

fn start_service_quiet(
    runtime: &Path,
    data: &Path,
    default_runtime: bool,
    force_restart: bool,
) -> Result<(), Failure> {
    prepare_runtime(runtime)?;
    if let Ok(Response::Ok { data: status }) = request(runtime, &Request::Ping {}) {
        let same_binary = status.get("version").and_then(serde_json::Value::as_str)
            == Some(env!("CARGO_PKG_VERSION"))
            && status.get("binary_replaced") != Some(&serde_json::Value::Bool(true));
        if same_binary && !force_restart {
            return Ok(());
        }
        let (active_sessions, cached_secrets, known) = count_running_activity(runtime, &status);
        if !force_restart && (!known || active_sessions > 0 || cached_secrets > 0) {
            eprintln!(
                "latchrun: keeping running service alive ({active_sessions} active session(s), {cached_secrets} cached secret(s)); run 'latchrun service restart' to cut over to the upgraded binary."
            );
            return Ok(());
        }

        let _ = request(runtime, &Request::Shutdown {});
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if request(runtime, &Request::Ping {}).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    let exe = env::current_exe()?;
    let runtime_str = runtime.to_str().ok_or_else(usage)?;
    let data_str = data.to_str().ok_or_else(usage)?;
    let used_systemd = try_start_systemd(&exe, runtime_str, data_str, default_runtime);
    let mut direct_child = if used_systemd {
        None
    } else {
        Some(
            Command::new(&exe)
                .args([
                    "--runtime-dir",
                    runtime_str,
                    "--data-dir",
                    data_str,
                    "service",
                    "serve",
                ])
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()?,
        )
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if matches!(request(runtime, &Request::Ping {}), Ok(Response::Ok { .. })) {
            return Ok(());
        }
        if let Some(child) = direct_child.as_mut()
            && child.try_wait()?.is_some()
        {
            return Err(Failure::new(
                "service_start",
                "Service failed to start; run service serve to inspect safe diagnostics.",
            ));
        }
        if Instant::now() >= deadline {
            if let Some(child) = direct_child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let message = if used_systemd {
                "Service startup timed out; inspect 'journalctl --user -u latchrun'."
            } else {
                "Service startup timed out."
            };
            return Err(Failure::new("service_start", message));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn try_start_systemd(exe: &Path, runtime: &str, data: &str, default_runtime: bool) -> bool {
    if !default_runtime || env::var_os("LATCHRUN_NO_SYSTEMD").is_some() {
        return false;
    }
    let systemd_run = Path::new("/usr/bin/systemd-run");
    let user_bus = PathBuf::from(format!(
        "/run/user/{}/systemd/private",
        nix::unistd::getuid()
    ));
    if !systemd_run.is_file() || !user_bus.exists() {
        return false;
    }
    let _ = Command::new("/usr/bin/systemctl")
        .args(["--user", "reset-failed", "latchrun.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Command::new(systemd_run)
        .args([
            "--user",
            "--collect",
            "--unit=latchrun",
            "--description=Latchrun local secrets cache",
            "--",
            "/usr/bin/env",
            "-i",
        ])
        .arg(exe)
        .args([
            "--runtime-dir",
            runtime,
            "--data-dir",
            data,
            "service",
            "serve",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(target_os = "linux"))]
const fn try_start_systemd(
    _exe: &Path,
    _runtime: &str,
    _data: &str,
    _default_runtime: bool,
) -> bool {
    false
}

fn parse_run_query(
    session: &str,
    arguments: &[&str],
) -> Result<(String, InputMode, Request), Failure> {
    let mut operation = None;
    let mut input = InputMode::Null;
    let mut status_only = false;
    let mut working_dir = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index] {
            "--operation" => {
                index += 1;
                let id = arguments.get(index).ok_or_else(usage)?;
                validate_id(id)?;
                operation = Some((*id).to_owned());
            }
            "--cwd" if working_dir.is_none() => {
                index += 1;
                let dir = arguments.get(index).ok_or_else(usage)?;
                working_dir = Some(PathBuf::from(dir));
            }
            "--status-only" if !status_only => status_only = true,
            "--stdin" if input == InputMode::Null => input = InputMode::Pipe,
            "--tty" if input == InputMode::Null => input = InputMode::Tty,
            "--" | "--shell" => break,
            _ => return Err(usage()),
        }
        index += 1;
    }
    let operation = if let Some(id) = operation {
        id
    } else {
        let id = random_id()?;
        eprintln!("latchrun: operation {id}");
        id
    };
    let query = match arguments.get(index..) {
        Some(["--", argv @ ..]) if !argv.is_empty() => Request::Run {
            session: session.into(),
            operation: operation.clone(),
            argv: argv.iter().map(|s| (*s).into()).collect(),
            input,
            origin: Origin::Cli,
            status_only,
            working_dir,
        },
        Some(["--shell", script]) if !status_only && working_dir.is_none() => Request::Shell {
            session: session.into(),
            operation: operation.clone(),
            script: (*script).into(),
            input,
        },
        _ => return Err(usage()),
    };
    Ok((operation, input, query))
}

fn run(runtime: &Path, session: &str, arguments: &[&str]) -> Result<i32, Failure> {
    validate_id(session)?;
    let (operation, input, query) = parse_run_query(session, arguments)?;
    let _terminal = if input == InputMode::Tty {
        Some(crate::terminal::RawMode::enable()?)
    } else {
        None
    };
    let mut stream = connect(runtime)?;
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP, SIGWINCH])?;
    let signal_handle = signals.handle();
    write_frame(&mut stream, &query)?;
    stream.set_read_timeout(None)?;
    let mut reader = BufReader::new(stream);
    let result = (|| {
        match read_frame(&mut reader)? {
            Response::Accepted {
                operation: accepted,
            } if accepted == operation => (),
            Response::Error { code, message } => return Err(Failure { code, message }),
            _ => return Err(Failure::new("protocol", "Unexpected service response.")),
        }
        if input != InputMode::Null {
            forward_input(runtime, session, &operation);
        }
        if input == InputMode::Tty {
            resize(runtime, session, &operation);
        }
        let signal_runtime = runtime.to_owned();
        let signal_session = session.to_owned();
        let signal_operation = operation.clone();
        let signal_thread = thread::spawn(move || {
            for signal in signals.forever() {
                if signal == SIGWINCH {
                    resize(&signal_runtime, &signal_session, &signal_operation);
                    continue;
                }
                let _ = request(
                    &signal_runtime,
                    &Request::Signal {
                        session: signal_session.clone(),
                        operation: signal_operation.clone(),
                        signal,
                    },
                );
            }
        });
        let result = receive_output(&mut reader);
        signal_handle.close();
        let _ = signal_thread.join();
        result
    })();
    signal_handle.close();
    result.map_err(|error| {
        if matches!(error.code.as_str(), "disconnected" | "io") {
            Failure::new("outcome_unknown", "Response lost. Reconnect to the session and inspect the operation ID; never automatically replay a command.")
        } else { error }
    })
}

fn resize(runtime: &Path, session: &str, operation: &str) {
    let (rows, cols) = crate::terminal::size();
    let _ = request(
        runtime,
        &Request::Resize {
            session: session.into(),
            operation: operation.into(),
            rows,
            cols,
        },
    );
}
fn forward_input(runtime: &Path, session: &str, operation: &str) {
    let runtime = runtime.to_owned();
    let session = session.to_owned();
    let operation = operation.to_owned();
    thread::spawn(move || {
        let mut input = io::stdin();
        let mut buffer = [0u8; 8192];
        while let Ok(size) = input.read(&mut buffer) {
            let result = request(
                &runtime,
                &Request::Input {
                    session: session.clone(),
                    operation: operation.clone(),
                    data: buffer[..size].to_vec(),
                    eof: size == 0,
                },
            );
            if size == 0 || !matches!(result, Ok(Response::Ok { .. })) {
                break;
            }
        }
    });
}

fn receive_output(reader: &mut BufReader<UnixStream>) -> Result<i32, Failure> {
    loop {
        match read_frame(reader)? {
            Response::Output { stream, data } => match stream.as_str() {
                "stdout" => {
                    let mut out = io::stdout().lock();
                    out.write_all(&data)?;
                    out.flush()?;
                }
                "stderr" => {
                    let mut out = io::stderr().lock();
                    out.write_all(&data)?;
                    out.flush()?;
                }
                _ => return Err(Failure::new("protocol", "Invalid output stream.")),
            },
            Response::Finished { exit_code } if (0..=255).contains(&exit_code) => {
                return Ok(exit_code);
            }
            Response::Error { code, message } => return Err(Failure { code, message }),
            _ => return Err(Failure::new("protocol", "Unexpected execution response.")),
        }
    }
}

fn print_help() {
    println!(
        "Latchrun — shared in-memory secrets cache and scoped sessions for people and agents.\n\n\
Usage: latchrun [--runtime-dir PATH] [--data-dir PATH] COMMAND\n\n\
  service start [--restart] | restart | serve | status | stop\n\
  session up NAME [--profile FILE] [--project DIR] [SESSION OPTIONS]\n\
  session start NAME --profile FILE [SESSION OPTIONS]\n\
  session resume NAME --profile FILE [SESSION OPTIONS]\n\
  session reload NAME --profile FILE [SESSION OPTIONS]\n\
  session extend NAME --for DURATION\n\
  session ready NAME\n\
  session list | status [SESSION] | reconnect SESSION | refresh SESSION | stop SESSION\n\
  cache status | list | extend --for DURATION | clear [REFERENCE_OR_ENV]\n\
  profile check FILE [-- COMMAND [ARG ...]]\n\
  run SESSION [--operation ID] [--cwd DIR] [--status-only] [--stdin | --tty] -- EXECUTABLE [ARG ...]\n\
  run SESSION [--operation ID] [--stdin | --tty] --shell SCRIPT\n\
  dashboard serve [--port PORT]\n\
  agent serve\n\
  history prune --keep COUNT\n\
  stats [--days 1|7|30|90] | data path\n\
  activity record --id ID --agent NAME --tool NAME --duration-ms N --outcome success|error\n\
  inspect SESSION\n\
  events [SESSION]\n\
  --help | --version\n\n\
Session options (durations accept s, m, h, d, w up to 30d; e.g. 90m, 9h, 7d, 1w):\n\
\x20\x20--for DURATION         Set session and cache lifetime (lazy resolution on demand).\n\
\x20\x20--unattended DURATION  Set lifetime and resolve missing credentials immediately.\n\
\x20\x20--warm                 Resolve missing credentials now (reusing already-cached ones).\n\
\x20\x20--allow SCOPE          Command scope: exact, any-args, or any-command.\n\
\x20\x20--inherit-cache        Provide all secrets already cached in the daemon (default for ad-hoc up).\n\
\x20\x20--no-inherit-cache     Disable inherited daemon secrets in ad-hoc session up.\n\
\x20\x20--secret NAME=REF      Declare a credential in session up (op://, pass://, file://, fake://).\n\n\
Cached secrets live only in daemon memory and are shared across sessions by reference.\n\
New topics reuse already-cached secrets and query providers only for missing ones.\n\
See README.md for profiles, shared caching, recovery and the 1Password/SSH workflows."
    );
}
