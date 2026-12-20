//! OS confinement for approved commands. Providers remain outside this boundary.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
use std::fmt::Write as _;

use crate::{
    protocol::{Failure, Profile},
    worktree::Workspace,
};

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicy {
    #[default]
    Deny,
    Allow,
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub network: NetworkPolicy,
    #[serde(default)]
    pub read_paths: Vec<PathBuf>,
    #[serde(default)]
    pub write_paths: Vec<PathBuf>,
    #[serde(default)]
    pub protected_paths: Vec<PathBuf>,
    /// macOS only: reach the user's Keychain so tools keep their existing logins.
    #[serde(default)]
    pub keychain: bool,
}

/// Where the Linux sandbox places this executable for Git's credential helper.
#[cfg(target_os = "linux")]
pub const GIT_HELPER: &str = "/.latchrun/git-helper";

/// Keep this object alive until spawning: the Linux sandbox descriptors are owned here.
pub struct PreparedCommand {
    pub command: Command,
    #[cfg(target_os = "linux")]
    _files: Vec<std::os::fd::OwnedFd>,
}

pub fn validate(policy: &mut SandboxPolicy, project: &Path) -> Result<(), Failure> {
    if policy.keychain && (!policy.enabled || !cfg!(target_os = "macos")) {
        return Err(Failure::new(
            "invalid_sandbox",
            "The keychain grant requires an enabled sandbox on macOS.",
        ));
    }
    if !policy.enabled {
        if !policy.read_paths.is_empty()
            || !policy.write_paths.is_empty()
            || !policy.protected_paths.is_empty()
        {
            return Err(invalid());
        }
        return Ok(());
    }
    for (paths, limit) in [
        (&mut policy.read_paths, 64),
        (&mut policy.write_paths, 32),
        (&mut policy.protected_paths, 128),
    ] {
        if paths.len() > limit {
            return Err(invalid());
        }
        for path in paths.iter_mut() {
            if !path.is_absolute()
                || path
                    .to_str()
                    .is_none_or(|s| s.len() > 4096 || s.chars().any(char::is_control))
            {
                return Err(invalid());
            }
            *path = fs::canonicalize(&*path).map_err(|_| invalid())?;
            if path == Path::new("/") {
                return Err(invalid());
            }
        }
        paths.sort();
        paths.dedup();
    }
    if policy
        .protected_paths
        .iter()
        .any(|path| project.starts_with(path))
    {
        return Err(invalid());
    }
    let mut protected = Vec::<PathBuf>::new();
    for path in &policy.protected_paths {
        if !protected.iter().any(|parent| path.starts_with(parent)) {
            protected.push(path.clone());
        }
    }
    policy.protected_paths = protected;
    Ok(())
}

fn invalid() -> Failure {
    Failure::new(
        "invalid_sandbox",
        "Sandbox paths must be existing absolute paths; protected paths require an enabled sandbox and cannot contain the project root.",
    )
}

fn unavailable() -> Failure {
    Failure::new(
        "sandbox_unavailable",
        "The required OS sandbox is unavailable. Install bubblewrap on Linux or use a macOS version providing sandbox-exec; execution was denied.",
    )
}

/// The command runs in the profile's project directory unless an admitted
/// workspace is given. The caller sets the working directory of the process.
pub fn prepare(
    profile: &Profile,
    argv: &[String],
    workspace: Option<&Workspace>,
) -> Result<PreparedCommand, Failure> {
    prepare_command(profile, argv, workspace, false)
}

/// The caller must already own an isolated synthetic controlling terminal.
pub fn prepare_terminal(
    profile: &Profile,
    argv: &[String],
    workspace: Option<&Workspace>,
) -> Result<PreparedCommand, Failure> {
    prepare_command(profile, argv, workspace, true)
}

/// The profile's protected paths, plus the counterpart in the workspace of every
/// protected path inside the project's checkout. Sorted, without nested entries.
fn protected_paths(
    profile: &Profile,
    workspace: Option<&Workspace>,
) -> Result<Vec<PathBuf>, Failure> {
    let mut paths = profile.sandbox.protected_paths.clone();
    if let Some(workspace) = workspace
        && let Some(project_root) = &workspace.project_root
    {
        for path in &profile.sandbox.protected_paths {
            if let Ok(relative) = path.strip_prefix(project_root)
                && !relative.as_os_str().is_empty()
                && let Ok(counterpart) = fs::canonicalize(workspace.root.join(relative))
            {
                paths.push(counterpart);
            }
        }
    }
    if let Some(workspace) = workspace
        && paths
            .iter()
            .any(|path| workspace.directory.starts_with(path))
    {
        return Err(Failure::new(
            "invalid_sandbox",
            "Protected paths cannot contain the working directory.",
        ));
    }
    paths.sort();
    paths.dedup();
    let mut outermost = Vec::<PathBuf>::new();
    for path in paths {
        if !outermost.iter().any(|parent| path.starts_with(parent)) {
            outermost.push(path);
        }
    }
    Ok(outermost)
}

fn prepare_command(
    profile: &Profile,
    argv: &[String],
    workspace: Option<&Workspace>,
    terminal: bool,
) -> Result<PreparedCommand, Failure> {
    let (program, arguments) = argv.split_first().ok_or_else(invalid)?;
    if !profile.sandbox.enabled {
        let mut command = Command::new(program);
        command.args(arguments);
        return Ok(PreparedCommand {
            command,
            #[cfg(target_os = "linux")]
            _files: Vec::new(),
        });
    }
    if profile.sandbox.network == NetworkPolicy::Deny && profile.ssh_auth_sock.is_some() {
        return Err(Failure::new(
            "invalid_sandbox",
            "An SSH agent socket requires sandbox network policy allow.",
        ));
    }
    platform_prepare(profile, argv, workspace, terminal)
}

#[cfg(target_os = "macos")]
fn platform_prepare(
    profile: &Profile,
    argv: &[String],
    workspace: Option<&Workspace>,
    terminal: bool,
) -> Result<PreparedCommand, Failure> {
    if !Path::new("/usr/bin/sandbox-exec").is_file() {
        return Err(unavailable());
    }
    // dyld-support supplies Apple's current runtime bootstrap permissions, but
    // unlike system.sb does not grant access to preferences, XPC agents or syslog.
    let mut rules = String::from(
        "(version 1)\n(deny default)\n(import \"dyld-support.sb\")\n(allow syscall*)\n(allow mach-bootstrap)\n(allow process-fork process-exec)\n(allow signal (target same-sandbox))\n(allow sysctl-read)\n(allow file-read-metadata)\n",
    );
    for path in [
        "/bin",
        "/sbin",
        "/usr/bin",
        "/usr/sbin",
        "/usr/lib",
        "/usr/libexec",
        "/usr/share",
        "/System/Library",
        "/System/Cryptexes",
        "/System/Volumes/Preboot",
        "/Library/Apple",
    ] {
        allow_path(
            &mut rules,
            "file-read* file-map-executable",
            Path::new(path),
        )?;
    }
    rules.push_str("(allow file-read* (literal \"/private/var/select/sh\") (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/random\") (literal \"/dev/urandom\"))\n(allow file-read-data file-write-data (subpath \"/dev/fd\"))\n(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\"))\n");
    if terminal {
        rules.push_str("(allow file-read* file-write-data file-ioctl (literal \"/dev/tty\"))\n");
    }
    allow_path(
        &mut rules,
        "file-read* file-map-executable",
        &profile.project,
    )?;
    if let Some(workspace) = workspace {
        for path in [&workspace.root, &workspace.common_dir] {
            allow_path(&mut rules, "file-read* file-map-executable", path)?;
        }
    }
    for path in &profile.sandbox.read_paths {
        allow_path(&mut rules, "file-read* file-map-executable", path)?;
    }
    for path in &profile.sandbox.write_paths {
        allow_path(
            &mut rules,
            "file-read* file-write* file-map-executable",
            path,
        )?;
    }
    if profile.sandbox.network == NetworkPolicy::Allow {
        // Certificate trust, matching the CA files the Linux backend mounts: the
        // Security framework asks trustd, OpenSSL-based tools read /etc/ssl.
        rules.push_str("(allow network*)\n(allow mach-lookup (global-name \"com.apple.trustd\") (global-name \"com.apple.trustd.agent\"))\n");
        allow_path(&mut rules, "file-read*", Path::new("/private/etc/ssl"))?;
        if let Some(socket) = &profile.ssh_auth_sock {
            allow_path(&mut rules, "file-read* file-write*", socket)?;
        }
    }
    if profile.sandbox.keychain {
        // Legacy file keychains are opened in-process; securityd and the data
        // protection keychain are reached over these Mach services.
        let home = crate::execution::user_home().ok_or_else(unavailable)?;
        rules.push_str("(allow mach-lookup (global-name \"com.apple.SecurityServer\") (global-name \"com.apple.securityd.xpc\"))\n");
        allow_path(
            &mut rules,
            "file-read* file-write*",
            &home.join("Library/Keychains"),
        )?;
    }
    for path in &protected_paths(profile, workspace)? {
        writeln!(
            rules,
            "(deny file-read* file-write* file-map-executable (subpath {quoted}))\n(deny network-outbound (subpath {quoted}))",
            quoted = sbpl_string(path)?
        )
        .map_err(|_| invalid())?;
    }
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command.args(["-p", &rules]).args(argv);
    Ok(PreparedCommand { command })
}

#[cfg(target_os = "macos")]
fn allow_path(rules: &mut String, operations: &str, path: &Path) -> Result<(), Failure> {
    writeln!(
        rules,
        "(allow {operations} (subpath {}))",
        sbpl_string(path)?
    )
    .map_err(|_| invalid())?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn sbpl_string(path: &Path) -> Result<String, Failure> {
    let value = path.to_str().ok_or_else(invalid)?;
    if value.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

#[cfg(target_os = "linux")]
fn platform_prepare(
    profile: &Profile,
    argv: &[String],
    workspace: Option<&Workspace>,
    terminal: bool,
) -> Result<PreparedCommand, Failure> {
    use std::os::fd::AsRawFd;
    if !Path::new("/usr/bin/bwrap").is_file() {
        return Err(unavailable());
    }
    let mut command = Command::new("/usr/bin/bwrap");
    command.args([
        "--unshare-all",
        "--unshare-user",
        "--disable-userns",
        "--assert-userns-disabled",
        "--die-with-parent",
        "--cap-drop",
        "ALL",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]);
    if !terminal {
        command.arg("--new-session");
    }
    let mut files = runtime_mounts(&mut command, profile)?;
    command
        .arg("--ro-bind")
        .arg(&profile.project)
        .arg(&profile.project);
    // A workspace is readable like the project. It precedes the explicit grants,
    // so write paths that cover it or the shared Git directory still apply.
    if let Some(workspace) = workspace {
        for path in [&workspace.root, &workspace.common_dir] {
            command.arg("--ro-bind").arg(path).arg(path);
        }
    }
    for path in &profile.sandbox.read_paths {
        command.arg("--ro-bind").arg(path).arg(path);
    }
    for path in &profile.sandbox.write_paths {
        command.arg("--bind").arg(path).arg(path);
    }
    if profile.sandbox.network == NetworkPolicy::Allow {
        command.arg("--share-net");
        for path in ["/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf"] {
            // systemd-resolved and others link resolv.conf into /run, which the
            // sandbox does not have: mount the file the link points at.
            if let Ok(source) = fs::canonicalize(path) {
                command.arg("--ro-bind").arg(source).arg(path);
            }
        }
        if let Some(socket) = &profile.ssh_auth_sock {
            command.arg("--ro-bind").arg(socket).arg(socket);
        }
    } else {
        let fd = network_filter()?;
        command.args(["--seccomp", &fd.as_raw_fd().to_string()]);
        files.push(fd);
    }
    // Masks follow all grants. Mountpoints cannot be removed or renamed by the
    // child, and directory masks are read-only to prevent replacement contents.
    for path in &protected_paths(profile, workspace)? {
        if path.is_dir() {
            command
                .arg("--tmpfs")
                .arg(path)
                .arg("--remount-ro")
                .arg(path);
        } else {
            let empty: std::os::fd::OwnedFd = fs::File::open("/dev/null")
                .map_err(|_| unavailable())?
                .into();
            inherit(&empty)?;
            command
                .arg("--ro-bind-data")
                .arg(empty.as_raw_fd().to_string())
                .arg(path);
            files.push(empty);
        }
    }
    command
        .arg("--chdir")
        .arg(workspace.map_or(&profile.project, |workspace| &workspace.directory))
        .arg("--")
        .args(argv);
    Ok(PreparedCommand {
        command,
        _files: files,
    })
}

/// What every sandbox contains before the profile's own grants, which therefore
/// take precedence: OS runtime roots, the account, certificates and helpers.
#[cfg(target_os = "linux")]
fn runtime_mounts(
    command: &mut Command,
    profile: &Profile,
) -> Result<Vec<std::os::fd::OwnedFd>, Failure> {
    for path in [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/etc/ld.so.cache",
        "/etc/ld.so.conf",
        "/etc/ld.so.conf.d",
    ] {
        if Path::new(path).exists() {
            command.args(["--ro-bind", path, path]);
        }
    }
    let mut files = Vec::new();
    // These precede explicit grants, so a profile that grants them wins.
    for (path, contents) in account_files() {
        let data = data_pipe(contents.as_bytes())?;
        bind_data(command, &data, "0444", path);
        files.push(data);
    }
    if profile.sandbox.network == NetworkPolicy::Allow {
        trust_stores(command);
    }
    if profile.git_https.is_some() {
        // A copy of the running file works even after it was replaced on disk,
        // which a bind mount of a removed file cannot.
        let image: std::os::fd::OwnedFd = fs::File::open("/proc/self/exe")
            .map_err(|_| unavailable())?
            .into();
        inherit(&image)?;
        bind_data(command, &image, "0500", GIT_HELPER);
        files.push(image);
    }
    Ok(files)
}

/// Public certificate authorities and TLS policy, wherever the distribution
/// keeps them. `/etc/ssl/certs` often only links into the other directories.
#[cfg(target_os = "linux")]
fn trust_stores(command: &mut Command) {
    for path in [
        "/etc/ssl",
        "/etc/ca-certificates",
        "/etc/pki",
        "/etc/crypto-policies",
    ] {
        command.args(["--ro-bind-try", path, path]);
    }
    // Private keys live beside the public stores and stay hidden.
    for path in ["/etc/ssl/private", "/etc/pki/tls/private"] {
        if Path::new(path).is_dir() {
            command.args(["--tmpfs", path, "--remount-ro", path]);
        }
    }
}

/// A one-user account database for the current IDs, so that tools such as `ssh`
/// can look themselves up. The host's account files are never exposed.
#[cfg(target_os = "linux")]
fn account_files() -> [(&'static str, String); 2] {
    use nix::unistd::{Group, User, getgid, getuid};

    let (uid, gid) = (getuid(), getgid());
    let field = |value: &str| !value.is_empty() && !value.contains([':', '\n', '\0']);
    let user = User::from_uid(uid).ok().flatten();
    let name = user
        .as_ref()
        .map(|user| user.name.clone())
        .filter(|name| field(name))
        .unwrap_or_else(|| format!("user{uid}"));
    // The same directory the command receives as HOME.
    let home = user
        .and_then(|user| user.dir.into_os_string().into_string().ok())
        .filter(|home| field(home))
        .unwrap_or_else(|| "/tmp".into());
    let group = Group::from_gid(gid)
        .ok()
        .flatten()
        .map(|group| group.name)
        .filter(|name| field(name))
        .unwrap_or_else(|| format!("group{gid}"));
    [
        (
            "/etc/passwd",
            format!("{name}:x:{uid}:{gid}::{home}:/bin/sh\n"),
        ),
        ("/etc/group", format!("{group}:x:{gid}:\n")),
    ]
}

#[cfg(target_os = "linux")]
fn bind_data(command: &mut Command, data: &std::os::fd::OwnedFd, mode: &str, path: &str) {
    use std::os::fd::AsRawFd;
    command
        .args(["--perms", mode, "--ro-bind-data"])
        .arg(data.as_raw_fd().to_string())
        .arg(path);
}

#[cfg(target_os = "linux")]
fn inherit(descriptor: &std::os::fd::OwnedFd) -> Result<(), Failure> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    fcntl(descriptor, FcntlArg::F_SETFD(FdFlag::empty())).map_err(|_| unavailable())?;
    Ok(())
}

/// An inheritable descriptor yielding `bytes`, which must fit a pipe's buffer.
#[cfg(target_os = "linux")]
fn data_pipe(bytes: &[u8]) -> Result<std::os::fd::OwnedFd, Failure> {
    use nix::unistd::{pipe, write};
    let (read, writer) = pipe().map_err(|_| unavailable())?;
    let count = write(&writer, bytes).map_err(|_| unavailable())?;
    if count != bytes.len() {
        return Err(unavailable());
    }
    drop(writer);
    inherit(&read)?;
    Ok(read)
}

#[cfg(target_os = "linux")]
fn network_filter() -> Result<std::os::fd::OwnedFd, Failure> {
    // Classic BPF over seccomp_data: reject foreign syscall architectures and
    // the x32 ABI, then deny socket/socketpair with EPERM. No application FFI.
    #[cfg(target_arch = "x86_64")]
    let architecture = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    let architecture = 0xc000_00b7;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    return Err(unavailable());
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let socket = u32::try_from(nix::libc::SYS_socket).map_err(|_| unavailable())?;
        let socketpair = u32::try_from(nix::libc::SYS_socketpair).map_err(|_| unavailable())?;
        let io_uring_setup =
            u32::try_from(nix::libc::SYS_io_uring_setup).map_err(|_| unavailable())?;
        let instructions: [(u16, u8, u8, u32); 11] = [
            (0x20, 0, 0, 4),
            (0x15, 1, 0, architecture),
            (0x06, 0, 0, 0x8000_0000),
            (0x20, 0, 0, 0),
            (0x45, 0, 1, 0x4000_0000),
            (0x06, 0, 0, 0x8000_0000),
            (0x15, 3, 0, socket),
            (0x15, 2, 0, socketpair),
            (0x15, 1, 0, io_uring_setup),
            (0x06, 0, 0, 0x7fff_0000),
            (0x06, 0, 0, 0x0005_0001),
        ];
        let mut bytes = Vec::with_capacity(instructions.len() * 8);
        for (code, yes, no, value) in instructions {
            bytes.extend_from_slice(&code.to_ne_bytes());
            bytes.extend_from_slice(&[yes, no]);
            bytes.extend_from_slice(&value.to_ne_bytes());
        }
        data_pipe(&bytes)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_prepare(
    _: &Profile,
    _: &[String],
    _: Option<&Workspace>,
    _: bool,
) -> Result<PreparedCommand, Failure> {
    Err(unavailable())
}
