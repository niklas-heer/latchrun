use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, DirBuilder, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const MAX_FRAME: usize = 1_048_576;
pub const MAX_LIFETIME_SECONDS: u64 = 30 * 86_400;
pub const MAX_TIMEOUT_SECONDS: u64 = 86_400;
pub const DEFAULT_PROVIDER_TIMEOUT_SECONDS: u64 = 120;
pub const MAX_PROVIDER_TIMEOUT_SECONDS: u64 = 600;

#[derive(Debug)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

impl Failure {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Failure {}

impl From<std::io::Error> for Failure {
    fn from(_: std::io::Error) -> Self {
        Self::new(
            "io",
            "Local I/O failed; check service status and permissions.",
        )
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    Fake,
    OnePassword,
    File,
    PasswordStore,
}

impl Provider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fake => "fake",
            Self::OnePassword => "one_password",
            Self::File => "file",
            Self::PasswordStore => "password_store",
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputMode {
    #[default]
    Null,
    Pipe,
    Tty,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    #[default]
    Cli,
    Mcp,
}

impl Origin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Mcp => "mcp",
        }
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellConfig {
    pub executable: PathBuf,
    pub args: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GitHttps {
    pub host: String,
    pub username: String,
    pub token_env: String,
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CommandRule {
    pub executable: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    /// Match any arguments passed to this executable.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub any_args: bool,
    /// Match arguments that start with this prefix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args_prefix: Vec<String>,
    /// Optional subset of declared session credentials to resolve on demand for this rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<Vec<String>>,
}

impl CommandRule {
    #[must_use]
    pub fn matches(&self, path: &Path, arguments: &[String]) -> bool {
        if self.executable != path {
            return false;
        }
        if self.any_args {
            true
        } else if !self.args_prefix.is_empty() {
            arguments.starts_with(&self.args_prefix)
        } else {
            self.args == arguments
        }
    }
}

/// How far a session may depart from the profile's exact command rules.
#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandScope {
    #[default]
    Exact,
    AnyArgs,
    AnyCommand,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if requires &T
const fn is_exact_scope(scope: &CommandScope) -> bool {
    matches!(scope, CommandScope::Exact)
}

/// Per-session relaxations chosen on the command line or profile defaults.
#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SessionGrant {
    #[serde(default)]
    pub unattended: bool,
    #[serde(default)]
    pub command_scope: CommandScope,
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub project: PathBuf,
    pub purpose: String,
    #[serde(default = "default_ttl")]
    pub ttl_seconds: u64,
    pub provider: Provider,
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
    #[serde(default)]
    pub commands: Vec<CommandRule>,
    #[serde(default)]
    pub op_path: Option<PathBuf>,
    #[serde(default)]
    pub ssh_auth_sock: Option<PathBuf>,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub cache_ttl_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_timeout_seconds: Option<u64>,
    #[serde(default)]
    pub provider_path: Option<PathBuf>,
    #[serde(default)]
    pub shell: Option<ShellConfig>,
    #[serde(default)]
    pub sandbox: crate::sandbox::SandboxPolicy,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub expose_environment: Vec<String>,
    #[serde(default)]
    pub git_https: Option<GitHttps>,
    #[serde(default)]
    pub grant: SessionGrant,
    /// Profile-level default command scope; CLI `--allow` overrides it.
    #[serde(default, skip_serializing_if = "is_exact_scope")]
    pub command_scope: CommandScope,
    /// Resolve missing credentials when the session starts or reloads.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warm_on_start: bool,
    /// Inject all currently cached daemon secrets into commands in this session;
    /// explicit session credentials override on env-name conflict.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inherit_cache: bool,
    /// Additional directories prepended to child `PATH` before `/usr/bin:/bin`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_path: Vec<PathBuf>,
    /// Directories below which a run may select a worktree of the project's
    /// repository as its working directory. Empty allows none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_worktree_roots: Vec<PathBuf>,
}

const MAX_WORKTREE_ROOTS: usize = 16;
const MAX_EXTRA_PATH: usize = 32;

const fn default_ttl() -> u64 {
    3600
}
const fn default_timeout() -> u64 {
    300
}

/// How credentials should be resolved and delivered for one invocation.
pub enum CredentialSelection {
    /// A matching rule declared an explicit subset: controls both resolution and delivery
    /// (inherited cache entries are not injected into this command).
    Subset(BTreeMap<String, String>),
    /// No per-rule restriction: resolve all declared session credentials (and inject
    /// inherited cache entries if `inherit_cache` is enabled).
    All(BTreeMap<String, String>),
}

impl Profile {
    #[must_use]
    pub const fn effective_command_scope(&self) -> CommandScope {
        match self.grant.command_scope {
            CommandScope::Exact => self.command_scope,
            scope => scope,
        }
    }

    #[must_use]
    pub const fn provider_timeout_secs(&self) -> u64 {
        match self.provider_timeout_seconds {
            Some(seconds) => seconds,
            None => DEFAULT_PROVIDER_TIMEOUT_SECONDS,
        }
    }

    #[must_use]
    pub fn child_path(&self) -> String {
        if self.extra_path.is_empty() {
            return "/usr/bin:/bin".into();
        }
        let mut parts: Vec<String> = self
            .extra_path
            .iter()
            .filter_map(|dir| dir.to_str().map(str::to_owned))
            .collect();
        parts.push("/usr/bin".into());
        parts.push("/bin".into());
        parts.join(":")
    }

    /// Resolves `argv[0]` to a canonical executable path. Bare command names
    /// (containing no `/`) are searched along `self.child_path()`; relative paths
    /// containing `/` are rejected.
    pub fn resolve_executable(&self, raw: &str) -> Result<PathBuf, Failure> {
        let path = Path::new(raw);
        if path.is_absolute() {
            return executable_path(path).map_err(|_| {
                Failure::new(
                    "executable_not_found",
                    "Executable does not exist or is not executable.",
                )
            });
        }
        if raw.is_empty() || raw.contains('/') || raw.contains('\0') {
            return Err(Failure::new(
                "executable_not_absolute",
                "Executable must be an absolute path or a bare command name on the session PATH.",
            ));
        }
        for dir in self.child_path().split(':') {
            let candidate = Path::new(dir).join(raw);
            if let Ok(resolved) = executable_path(&candidate) {
                return Ok(resolved);
            }
        }
        Err(Failure::new(
            "executable_not_found",
            "Command was not found on the session PATH (use an absolute path or configure extra_path).",
        ))
    }

    /// Returns the first command rule matching `argv`, if any.
    #[must_use]
    pub fn matching_rule(&self, argv: &[String]) -> Option<(usize, &CommandRule)> {
        let (executable, arguments) = argv.split_first()?;
        let path = executable_path(Path::new(executable)).ok()?;
        self.commands
            .iter()
            .enumerate()
            .find(|(_, rule)| rule.matches(&path, arguments))
    }

    /// Returns how credentials should be resolved and delivered for `argv`.
    #[must_use]
    pub fn credential_selection(&self, argv: &[String]) -> CredentialSelection {
        let Some((_, rule)) = self.matching_rule(argv) else {
            return CredentialSelection::All(self.credentials.clone());
        };
        let Some(names) = rule.credentials.as_ref() else {
            return CredentialSelection::All(self.credentials.clone());
        };
        let subset = names
            .iter()
            .filter_map(|name| {
                self.credentials
                    .get(name)
                    .map(|reference| (name.clone(), reference.clone()))
            })
            .collect();
        CredentialSelection::Subset(subset)
    }

    pub fn validate(&mut self) -> Result<(), Failure> {
        self.validate_limits()?;
        self.project = canonical_absolute_for(&self.project, "project")?;
        if !self.project.is_dir() {
            return Err(invalid_profile_reason(
                "project must be an existing directory.",
            ));
        }
        self.validate_commands()?;
        self.validate_credentials()?;
        self.validate_providers()?;
        if let Some(shell) = &mut self.shell {
            shell.executable = executable_path_for(&shell.executable, "shell.executable")?;
            validate_args_for(&shell.args, "shell.args")?;
        }
        self.validate_environment()?;
        self.validate_extra_path()?;
        self.validate_worktree_roots()?;
        if let Some(path) = &mut self.ssh_auth_sock {
            *path = canonical_absolute_for(path, "ssh_auth_sock")?;
            if !fs::metadata(path)?.file_type().is_socket() {
                return Err(invalid_profile_reason(
                    "ssh_auth_sock must be an existing Unix domain socket.",
                ));
            }
        }
        crate::sandbox::validate(&mut self.sandbox, &self.project)?;
        Ok(())
    }

    fn validate_limits(&self) -> Result<(), Failure> {
        if !(1..=MAX_LIFETIME_SECONDS).contains(&self.ttl_seconds) {
            return Err(invalid_profile_reason(&format!(
                "ttl_seconds ({}) must be between 1 and {MAX_LIFETIME_SECONDS} (30 days).",
                self.ttl_seconds
            )));
        }
        if !(1..=MAX_TIMEOUT_SECONDS).contains(&self.timeout_seconds) {
            return Err(invalid_profile_reason(&format!(
                "timeout_seconds ({}) must be between 1 and {MAX_TIMEOUT_SECONDS}.",
                self.timeout_seconds
            )));
        }
        if let Some(seconds) = self.provider_timeout_seconds
            && !(1..=MAX_PROVIDER_TIMEOUT_SECONDS).contains(&seconds)
        {
            return Err(invalid_profile_reason(&format!(
                "provider_timeout_seconds ({seconds}) must be between 1 and {MAX_PROVIDER_TIMEOUT_SECONDS}."
            )));
        }
        if self.cache_ttl_seconds > self.ttl_seconds {
            return Err(invalid_profile_reason(&format!(
                "cache_ttl_seconds ({}) cannot exceed ttl_seconds ({}).",
                self.cache_ttl_seconds, self.ttl_seconds
            )));
        }
        if self.warm_on_start && self.cache_ttl_seconds == 0 && !self.credentials.is_empty() {
            return Err(invalid_profile_reason(
                "warm_on_start requires cache_ttl_seconds > 0 when credentials are declared.",
            ));
        }
        if self.purpose.is_empty() || self.purpose.len() > 256 {
            return Err(invalid_profile_reason(
                "purpose must be 1 to 256 bytes long.",
            ));
        }
        if self.credentials.len() > 32 {
            return Err(invalid_profile_reason(
                "credentials cannot declare more than 32 entries.",
            ));
        }
        if self.commands.is_empty() && self.effective_command_scope() != CommandScope::AnyCommand {
            return Err(invalid_profile_reason(
                "commands must contain at least one rule unless command_scope is any_command.",
            ));
        }
        if self.commands.len() > 64 {
            return Err(invalid_profile_reason(
                "commands cannot declare more than 64 rules.",
            ));
        }
        Ok(())
    }

    fn validate_commands(&mut self) -> Result<(), Failure> {
        for (index, rule) in self.commands.iter_mut().enumerate() {
            rule.executable =
                executable_path_for(&rule.executable, &format!("commands[{index}].executable"))?;
            validate_args_for(&rule.args, &format!("commands[{index}].args"))?;
            validate_args_for(&rule.args_prefix, &format!("commands[{index}].args_prefix"))?;
            if rule.any_args && (!rule.args.is_empty() || !rule.args_prefix.is_empty()) {
                return Err(invalid_profile_reason(&format!(
                    "commands[{index}] cannot combine any_args with args or args_prefix."
                )));
            }
            if !rule.args.is_empty() && !rule.args_prefix.is_empty() {
                return Err(invalid_profile_reason(&format!(
                    "commands[{index}] cannot combine args and args_prefix."
                )));
            }
            if let Some(names) = &rule.credentials {
                for name in names {
                    if !self.credentials.contains_key(name) {
                        return Err(invalid_profile_reason(&format!(
                            "commands[{index}].credentials references undeclared credential '{name}'."
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_credentials(&self) -> Result<(), Failure> {
        for (name, reference) in &self.credentials {
            if name == "TERM" || !valid_env(name) {
                return Err(invalid_profile_reason(&format!(
                    "credential environment name '{name}' is reserved or invalid."
                )));
            }
            if reference.len() > 2048 || reference.contains(['\0', '\n', '\r']) {
                return Err(invalid_profile_reason(&format!(
                    "credential '{name}' has a malformed reference."
                )));
            }
            match self.provider {
                Provider::Fake => {
                    validate_id(reference.strip_prefix("fake://").ok_or_else(|| {
                        invalid_profile_reason(&format!(
                            "credential '{name}' must use a fake:// reference for provider fake."
                        ))
                    })?)?;
                }
                Provider::OnePassword => {
                    if !reference.starts_with("op://") || reference.len() <= 5 {
                        return Err(invalid_profile_reason(&format!(
                            "credential '{name}' must use an op:// reference for provider one_password."
                        )));
                    }
                }
                Provider::File => {
                    let path = reference.strip_prefix("file://").ok_or_else(|| {
                        invalid_profile_reason(&format!(
                            "credential '{name}' must use a file:// reference for provider file."
                        ))
                    })?;
                    if !Path::new(path).is_absolute() {
                        return Err(invalid_profile_reason(&format!(
                            "credential '{name}' file:// path must be absolute."
                        )));
                    }
                }
                Provider::PasswordStore => {
                    let entry = reference.strip_prefix("pass://").ok_or_else(|| {
                        invalid_profile_reason(&format!(
                            "credential '{name}' must use a pass:// reference for provider password_store."
                        ))
                    })?;
                    if entry.is_empty()
                        || entry.starts_with(['-', '/'])
                        || entry.split('/').any(|part| part == ".." || part.is_empty())
                    {
                        return Err(invalid_profile_reason(&format!(
                            "credential '{name}' has an invalid pass:// entry."
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_providers(&mut self) -> Result<(), Failure> {
        if matches!(self.provider, Provider::OnePassword) && !self.credentials.is_empty() {
            let op_path = self.op_path.as_ref().ok_or_else(|| {
                invalid_profile_reason(
                    "op_path is required when provider is one_password with credentials.",
                )
            })?;
            self.op_path = Some(executable_path_for(op_path, "op_path")?);
        } else if self.op_path.is_some() {
            return Err(invalid_profile_reason(
                "op_path is only allowed when provider is one_password with credentials.",
            ));
        }
        if matches!(self.provider, Provider::PasswordStore) {
            let provider_path = self.provider_path.as_ref().ok_or_else(|| {
                invalid_profile_reason("provider_path is required when provider is password_store.")
            })?;
            self.provider_path = Some(executable_path_for(provider_path, "provider_path")?);
        } else if self.provider_path.is_some() {
            return Err(invalid_profile_reason(
                "provider_path is only allowed when provider is password_store.",
            ));
        }
        Ok(())
    }

    fn validate_extra_path(&self) -> Result<(), Failure> {
        if self.extra_path.len() > MAX_EXTRA_PATH {
            return Err(invalid_profile_reason(&format!(
                "extra_path cannot declare more than {MAX_EXTRA_PATH} directories."
            )));
        }
        for (index, dir) in self.extra_path.iter().enumerate() {
            let Some(text) = dir.to_str() else {
                return Err(invalid_profile_reason(&format!(
                    "extra_path[{index}] must be valid UTF-8."
                )));
            };
            if !dir.is_absolute()
                || text.len() > 4096
                || text.contains(':')
                || text.chars().any(char::is_control)
            {
                return Err(invalid_profile_reason(&format!(
                    "extra_path[{index}] must be an absolute path without colons or control characters."
                )));
            }
        }
        Ok(())
    }

    fn validate_worktree_roots(&mut self) -> Result<(), Failure> {
        if self.allowed_worktree_roots.len() > MAX_WORKTREE_ROOTS {
            return Err(invalid_profile_reason(&format!(
                "allowed_worktree_roots cannot declare more than {MAX_WORKTREE_ROOTS} roots."
            )));
        }
        for (index, root) in self.allowed_worktree_roots.iter_mut().enumerate() {
            *root = canonical_absolute_for(root, &format!("allowed_worktree_roots[{index}]"))?;
            if !root.is_dir() || *root == Path::new("/") {
                return Err(invalid_profile_reason(&format!(
                    "allowed_worktree_roots[{index}] must be an existing non-root directory."
                )));
            }
        }
        self.allowed_worktree_roots.sort();
        self.allowed_worktree_roots.dedup();
        Ok(())
    }

    fn validate_environment(&self) -> Result<(), Failure> {
        if self.environment.len() > 64 || self.expose_environment.len() > 64 {
            return Err(invalid_profile_reason(
                "environment and expose_environment cannot exceed 64 entries.",
            ));
        }
        for (name, value) in &self.environment {
            if !valid_env(name) {
                return Err(invalid_profile_reason(&format!(
                    "environment variable '{name}' is reserved or invalid (use extra_path for PATH; HOME/USER/LOGNAME are fixed)."
                )));
            }
            if self.credentials.contains_key(name) {
                return Err(invalid_profile_reason(&format!(
                    "environment variable '{name}' cannot also be declared in credentials."
                )));
            }
            if value.len() > 4096 || value.contains('\0') {
                return Err(invalid_profile_reason(&format!(
                    "environment variable '{name}' exceeds 4096 bytes or contains NUL."
                )));
            }
        }
        if let Some(missing) = self
            .expose_environment
            .iter()
            .find(|name| !self.environment.contains_key(*name))
        {
            return Err(invalid_profile_reason(&format!(
                "expose_environment references undeclared environment variable '{missing}'."
            )));
        }
        if let Some(git) = &self.git_https {
            if git.host.is_empty()
                || git.host.len() > 253
                || !git
                    .host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
            {
                return Err(invalid_profile_reason("git_https.host is invalid."));
            }
            if git.username.is_empty()
                || git.username.len() > 256
                || git.username.contains(['\n', '\r', '\0'])
            {
                return Err(invalid_profile_reason("git_https.username is invalid."));
            }
            if !self.credentials.contains_key(&git.token_env) {
                return Err(invalid_profile_reason(&format!(
                    "git_https.token_env '{}' must be declared in credentials.",
                    git.token_env
                )));
            }
            if let Some(bad) = self
                .environment
                .keys()
                .chain(self.credentials.keys())
                .find(|name| name.starts_with("GIT_"))
            {
                return Err(invalid_profile_reason(&format!(
                    "GIT_* variable '{bad}' is disallowed when git_https is enabled."
                )));
            }
        }
        Ok(())
    }

    pub fn shell_command(&self, script: &str) -> Result<Vec<String>, Failure> {
        let shell = self.shell.as_ref().ok_or_else(|| {
            Failure::new("shell_disabled", "No shell is configured for this session.")
        })?;
        let mut argv = vec![
            shell
                .executable
                .to_str()
                .ok_or_else(|| invalid_profile_reason("shell.executable must be valid UTF-8."))?
                .to_owned(),
        ];
        argv.extend(shell.args.clone());
        argv.push(script.to_owned());
        self.authorize(&argv)?;
        Ok(argv)
    }

    pub fn authorize(&self, argv: &[String]) -> Result<(), Failure> {
        let denied = || {
            Failure::new(
                "policy_denied",
                "Executable and arguments are not allowed by this session's command policy.",
            )
        };
        let (executable, arguments) = argv.split_first().ok_or_else(denied)?;
        let path = executable_path(Path::new(executable)).map_err(|_| denied())?;
        let allowed = match self.effective_command_scope() {
            CommandScope::AnyCommand => true,
            CommandScope::AnyArgs => self.commands.iter().any(|rule| rule.executable == path),
            CommandScope::Exact => self
                .commands
                .iter()
                .any(|rule| rule.matches(&path, arguments)),
        };
        if allowed { Ok(()) } else { Err(denied()) }
    }
}

fn invalid_profile_reason(detail: &str) -> Failure {
    Failure::new("invalid_profile", detail)
}

fn canonical_absolute_for(path: &Path, field: &str) -> Result<PathBuf, Failure> {
    if !path.is_absolute() {
        return Err(invalid_profile_reason(&format!(
            "{field} must be an absolute path."
        )));
    }
    fs::canonicalize(path).map_err(|_| {
        invalid_profile_reason(&format!("{field} does not exist or cannot be resolved."))
    })
}

fn executable_path(path: &Path) -> Result<PathBuf, Failure> {
    executable_path_for(path, "executable")
}

fn executable_path_for(path: &Path, field: &str) -> Result<PathBuf, Failure> {
    let path = canonical_absolute_for(path, field)?;
    let metadata = fs::metadata(&path).map_err(|_| {
        invalid_profile_reason(&format!("{field} does not exist or cannot be inspected."))
    })?;
    if !metadata.is_file() || metadata.mode() & 0o111 == 0 {
        return Err(invalid_profile_reason(&format!(
            "{field} must be an existing executable file."
        )));
    }
    Ok(path)
}

fn validate_args_for(args: &[String], field: &str) -> Result<(), Failure> {
    if args.len() > 256 || args.iter().any(|s| s.len() > 16_384 || s.contains('\0')) {
        return Err(invalid_profile_reason(&format!(
            "{field} exceeds argument limits or contains NUL."
        )));
    }
    Ok(())
}

fn valid_env(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 128
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && ![
            "PATH",
            "HOME",
            "USER",
            "LOGNAME",
            "ENV",
            "BASH_ENV",
            "IFS",
            "SHELLOPTS",
            "BASHOPTS",
            "CDPATH",
            "GLOBIGNORE",
            "SSH_AUTH_SOCK",
            "LANG",
        ]
        .contains(&name)
        && !["LD_", "DYLD_", "OP_", "LATCHRUN_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Ping {},
    Shutdown {},
    Start {
        name: String,
        profile: Profile,
    },
    Status {
        session: Option<String>,
    },
    Stop {
        session: String,
    },
    Run {
        session: String,
        operation: String,
        argv: Vec<String>,
        #[serde(default)]
        input: InputMode,
        #[serde(default)]
        origin: Origin,
        /// Discard the command's output inside Latchrun; reply with its status only.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        status_only: bool,
        /// Run in this worktree of the project's repository instead of the
        /// project directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<PathBuf>,
    },
    Shell {
        session: String,
        operation: String,
        script: String,
        #[serde(default)]
        input: InputMode,
    },
    Input {
        session: String,
        operation: String,
        data: Vec<u8>,
        eof: bool,
    },
    Resize {
        session: String,
        operation: String,
        rows: u16,
        cols: u16,
    },
    Refresh {
        session: String,
    },
    Warm {
        session: String,
    },
    Resume {
        session: String,
        profile: Profile,
    },
    Reload {
        session: String,
        profile: Profile,
    },
    Up {
        name: String,
        profile: Profile,
        #[serde(default)]
        replace_profile: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_override: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_override: Option<CommandScope>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inherit_override: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warm_override: Option<bool>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unattended: bool,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        extra_secrets: BTreeMap<String, String>,
    },
    Ready {
        session: String,
    },
    Extend {
        session: String,
        ttl_seconds: u64,
    },
    CacheStatus {},
    CacheExtend {
        ttl_seconds: u64,
    },
    CacheClear {
        #[serde(default)]
        target: Option<String>,
    },
    Prune {
        keep: usize,
    },
    Analytics {
        days: u16,
    },
    Activity {
        id: String,
        agent: String,
        tool: String,
        duration_ms: u64,
        success: bool,
        source: String,
    },
    Signal {
        session: String,
        operation: String,
        signal: i32,
    },
    Events {
        session: Option<String>,
    },
    Inspect {
        session: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Ok { data: serde_json::Value },
    Error { code: String, message: String },
    Accepted { operation: String },
    Output { stream: String, data: Vec<u8> },
    Finished { exit_code: i32 },
}

pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T, Failure> {
    let mut bytes = Vec::new();
    let mut byte = [0];
    loop {
        if reader.read(&mut byte)? == 0 {
            return Err(Failure::new(
                "disconnected",
                "Connection ended; inspect operation status before deciding whether to retry.",
            ));
        }
        if byte[0] == b'\n' {
            break;
        }
        if bytes.len() >= MAX_FRAME {
            return Err(Failure::new(
                "invalid_frame",
                "IPC frame exceeds the size limit.",
            ));
        }
        bytes.push(byte[0]);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| Failure::new("invalid_frame", "Malformed IPC message."))
}

pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<(), Failure> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| Failure::new("encoding", "Message encoding failed."))?;
    if bytes.len() > MAX_FRAME {
        return Err(Failure::new(
            "invalid_frame",
            "IPC frame exceeds the size limit.",
        ));
    }
    writer.write_all(&bytes)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

pub fn validate_id(value: &str) -> Result<(), Failure> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(Failure::new(
            "invalid_id",
            "Identifiers must be 1–64 ASCII letters, digits, underscores or hyphens.",
        ));
    }
    Ok(())
}

pub fn random_id() -> Result<String, Failure> {
    use fmt::Write as _;
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut result = String::with_capacity(32);
    for byte in bytes {
        write!(result, "{byte:02x}")
            .map_err(|_| Failure::new("random", "Could not create an identifier."))?;
    }
    Ok(result)
}

pub fn prepare_runtime(path: &Path) -> Result<(), Failure> {
    let fail = || {
        Failure::new(
            "unsafe_runtime",
            "Runtime directory must be an absolute, private directory owned by this user (mode 0700), and must not itself be a symlink.",
        )
    };
    if !path.is_absolute() || path.as_os_str().len() > 80 {
        return Err(fail());
    }
    if !path.exists() {
        match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(_) => return Err(fail()),
        }
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| fail())?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != nix::unistd::getuid().as_raw()
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(fail());
    }
    // /tmp and /var are platform symlinks on macOS; validate the final directory
    // and resolve parents before socket operations. Same-uid processes are trusted.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> Result<Profile, Failure> {
        Ok(Profile {
            project: std::env::current_dir()?,
            purpose: "test".into(),
            ttl_seconds: 60,
            timeout_seconds: 30,
            provider: Provider::Fake,
            credentials: BTreeMap::from([("TOKEN".into(), "fake://test".into())]),
            commands: vec![CommandRule {
                executable: "/bin/echo".into(),
                args: vec!["approved".into()],
                ..CommandRule::default()
            }],
            op_path: None,
            ssh_auth_sock: None,
            ..Profile::default()
        })
    }

    #[test]
    fn policy_rejects_prefixes_extra_arguments_and_relative_executables() -> Result<(), Failure> {
        let mut profile = profile()?;
        profile.validate()?;
        profile.authorize(&["/bin/echo".into(), "approved".into()])?;
        for argv in [
            vec!["/bin/echo"],
            vec!["/bin/echo", "approved", "extra"],
            vec!["echo", "approved"],
            vec!["/bin/echo", "sensitive-denied-argument"],
        ] {
            let result =
                profile.authorize(&argv.into_iter().map(str::to_owned).collect::<Vec<_>>());
            assert!(
                matches!(result, Err(error) if error.code == "policy_denied" && !error.message.contains("sensitive-denied-argument"))
            );
        }
        Ok(())
    }

    #[test]
    fn dangerous_environment_names_and_cross_provider_references_fail_closed() -> Result<(), Failure>
    {
        for name in [
            "PATH",
            "HOME",
            "USER",
            "LOGNAME",
            "BASH_ENV",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "OP_SERVICE_ACCOUNT_TOKEN",
            "SSH_AUTH_SOCK",
            "LATCHRUN_RUNTIME_DIR",
            "BAD=NAME",
        ] {
            let mut profile = profile()?;
            profile.credentials = BTreeMap::from([(name.into(), "fake://test".into())]);
            assert!(profile.validate().is_err());
        }
        let mut profile = profile()?;
        profile
            .credentials
            .insert("TOKEN".into(), "op://vault/item/field".into());
        assert!(profile.validate().is_err());
        Ok(())
    }

    #[test]
    fn malformed_and_oversized_frames_never_echo_payload() {
        for payload in [
            b"sensitive-malformed-input\n".to_vec(),
            vec![b'x'; MAX_FRAME + 1],
            b"{\"type\":\"ping\",\"unknown\":\"sensitive-malformed-input\"}\n".to_vec(),
        ] {
            let result = read_frame::<_, Request>(&mut payload.as_slice());
            assert!(
                matches!(result, Err(error) if !error.message.contains("sensitive-malformed-input"))
            );
        }
        assert!(read_frame::<_, Request>(&mut b"{\"type\":\"ping\"}".as_slice()).is_err());
    }

    #[test]
    fn framing_preserves_following_messages() -> Result<(), Failure> {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, &Request::Ping {})?;
        write_frame(&mut buffer, &Request::Shutdown {})?;
        let mut input = buffer.as_slice();
        assert!(matches!(
            read_frame::<_, Request>(&mut input)?,
            Request::Ping {}
        ));
        assert!(matches!(
            read_frame::<_, Request>(&mut input)?,
            Request::Shutdown {}
        ));
        assert!(input.is_empty());
        Ok(())
    }

    #[test]
    fn newer_run_fields_are_optional_and_omitted_by_default() -> Result<(), Failure> {
        // A service from before these fields rejects unknown ones, so a client
        // must not send them unless it uses them. Older frames must still parse.
        let older = br#"{"type":"run","session":"work","operation":"op","argv":["/bin/echo"]}"#;
        let request = read_frame::<_, Request>(&mut [&older[..], b"\n"].concat().as_slice())?;
        assert!(matches!(
            &request,
            Request::Run {
                status_only: false,
                working_dir: None,
                ..
            }
        ));
        let mut frame = Vec::new();
        write_frame(&mut frame, &request)?;
        let mut profile = profile()?;
        profile.validate()?;
        write_frame(&mut frame, &profile)?;
        let text = String::from_utf8_lossy(&frame);
        for name in ["status_only", "working_dir", "allowed_worktree_roots"] {
            assert!(!text.contains(name), "{name}");
        }
        Ok(())
    }
}
