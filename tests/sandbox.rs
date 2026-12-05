#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::{
    fs,
    net::{TcpListener, TcpStream},
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: PathBuf,
    runtime: PathBuf,
    project: PathBuf,
    service: Child,
}

impl Fixture {
    fn new() -> Self {
        let root = PathBuf::from(format!(
            "/tmp/lrs-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).expect("create isolated fixture");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let root = root.canonicalize().unwrap();
        let runtime = root.join("runtime");
        let project = root.join("project");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(&project).unwrap();
        let service = Command::new(env!("CARGO_BIN_EXE_latchrun"))
            .arg("--runtime-dir")
            .arg(&runtime)
            .args(["service", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let this = Self {
            root,
            runtime,
            project,
            service,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !this.run(&["service", "status"]).status.success() {
            assert!(Instant::now() < deadline, "service startup timed out");
            thread::sleep(Duration::from_millis(10));
        }
        this
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_latchrun"))
            .arg("--runtime-dir")
            .arg(&self.runtime)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn start(&self, name: &str, executable: &Path, args: &[&str], sandbox: &Value) -> Output {
        let profile = json!({
            "project": self.project, "purpose":"sandbox fixture", "provider":"fake",
            "credentials":{"TEST_SECRET":"fake://network-probe"},
            "commands":[{"executable":executable,"args":args}],
            "timeout_seconds":5, "sandbox":sandbox,
        });
        let path = self.root.join(format!("{name}.json"));
        fs::write(&path, serde_json::to_vec(&profile).unwrap()).unwrap();
        self.run(&[
            "session",
            "start",
            name,
            "--profile",
            path.to_str().unwrap(),
        ])
    }

    fn execute(&self, name: &str, executable: &Path, args: &[&str]) -> Output {
        let mut command = vec!["run", name, "--", executable.to_str().unwrap()];
        command.extend_from_slice(args);
        self.run(&command)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.run(&["service", "stop"]);
        let _ = self.service.kill();
        let _ = self.service.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "status: {}; stdout: {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

// This is deliberately opt-in only for hosts which actually cannot provide the
// backend. Full CI must run the normal enforcement tests without this variable.
fn unavailable_is_expected(output: &Output) -> bool {
    if std::env::var_os("LATCHRUN_TEST_SANDBOX_UNAVAILABLE").is_none() {
        return false;
    }
    assert!(
        !output.status.success(),
        "backend unexpectedly available: run full enforcement checks"
    );
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostics.contains("sandbox_unavailable") || diagnostics.contains("bwrap:"),
        "unexpected failure: {diagnostics}"
    );
    true
}

#[test]
fn sandbox_confines_filesystem_and_descendants_with_symlink_escape_attempts() {
    let fixture = Fixture::new();
    let readable = fixture.root.join("readable\"\\policy");
    let writable = fixture.root.join("writable");
    let outside = fixture.root.join("outside");
    for path in [&readable, &writable, &outside] {
        fs::create_dir(path).unwrap();
    }
    fs::write(readable.join("input"), "read-allowed").unwrap();
    fs::write(outside.join("private"), "outside-data").unwrap();
    let protected = writable.join("protected");
    fs::create_dir(&protected).unwrap();
    fs::write(protected.join("private"), "protected-data").unwrap();
    let protected_file = writable.join("protected-file");
    fs::write(&protected_file, "protected-file-data").unwrap();
    symlink(&outside, writable.join("escape")).unwrap();
    symlink(&protected, writable.join("protected-link")).unwrap();
    fs::write(fixture.project.join("source"), "project-read").unwrap();
    let script = format!(
        "set -eu; cat {read}/input; cat source; printf allowed > {write}/output; \
        if (printf no > source) 2>/dev/null; then exit 31; fi; \
        if cat {out}/private 2>/dev/null; then exit 32; fi; \
        if cat {write}/escape/private 2>/dev/null; then exit 33; fi; \
        if cat {write}/protected-link/private 2>/dev/null; then exit 34; fi; \
        if (printf no > {write}/protected/new) 2>/dev/null; then exit 35; fi; \
        if (printf no > {file}) 2>/dev/null; then exit 36; fi; \
        if cat {file} 2>/dev/null | grep -q protected-file-data; then exit 37; fi; \
        /bin/sh -c 'if cat {out}/private 2>/dev/null; then exit 38; fi'; \
        if (printf no > {out}/new) 2>/dev/null; then exit 39; fi; printf sandbox-ok",
        read = quote(&readable),
        write = quote(&writable),
        out = quote(&outside),
        file = quote(&protected_file),
    );
    success(&fixture.start("files", Path::new("/bin/sh"), &["-c", &script], &json!({
        "enabled":true, "read_paths":[readable], "write_paths":[writable], "protected_paths":[protected,protected_file]
    })));
    let output = fixture.execute("files", Path::new("/bin/sh"), &["-c", &script]);
    if unavailable_is_expected(&output) {
        assert!(!writable.join("output").exists());
        return;
    }
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("sandbox-ok"));
    assert_eq!(
        fs::read_to_string(writable.join("output")).unwrap(),
        "allowed"
    );
    assert_eq!(
        fs::read_to_string(fixture.project.join("source")).unwrap(),
        "project-read"
    );
    assert_eq!(
        fs::read_to_string(&protected_file).unwrap(),
        "protected-file-data"
    );
    assert_eq!(
        fs::read_to_string(protected.join("private")).unwrap(),
        "protected-data"
    );
    assert!(!outside.join("new").exists());
}

#[test]
fn sandbox_network_denies_tcp_and_unix_sockets_and_allows_explicit_network() {
    let fixture = Fixture::new();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let socket = fixture.project.join("listener.sock");
    let _unix = UnixListener::bind(&socket).unwrap();
    let executable = std::env::current_exe().unwrap().canonicalize().unwrap();
    let args = ["--exact", "sandbox_probe_child", "--nocapture"];
    for mode in ["deny", "allow"] {
        fs::write(
            fixture.project.join("probe.json"),
            serde_json::to_vec(&json!({
                "tcp":tcp.local_addr().unwrap().to_string(), "unix":socket, "allow":mode=="allow",
                "protected_socket":fixture.runtime.join("service.sock")
            }))
            .unwrap(),
        )
        .unwrap();
        success(&fixture.start(
            mode,
            &executable,
            &args,
            &json!({"enabled":true,"network":mode,"read_paths":[executable],"write_paths":[fixture.root]}),
        ));
        let output = fixture.execute(mode, &executable, &args);
        if unavailable_is_expected(&output) {
            return;
        }
        success(&output);
        assert!(String::from_utf8_lossy(&output.stdout).contains("network-probe-ok"));
    }
}

// Looks up an absent item, so no secret is read and no prompt appears. Without
// the grant, the Security framework cannot reach securityd and reports errSecParam.
#[cfg(target_os = "macos")]
#[test]
fn sandbox_keychain_grant_restores_keychain_access() {
    let fixture = Fixture::new();
    let security = Path::new("/usr/bin/security");
    let args = [
        "find-generic-password",
        "-s",
        "latchrun-test-absent-keychain-item",
    ];
    for keychain in [false, true] {
        let name = format!("keychain-{keychain}");
        success(&fixture.start(
            &name,
            security,
            &args,
            &json!({"enabled":true,"keychain":keychain}),
        ));
        let output = fixture.execute(&name, security, &args);
        if unavailable_is_expected(&output) {
            return;
        }
        let diagnostics = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(44), "{diagnostics}");
        assert_eq!(
            diagnostics.contains("not valid"),
            !keychain,
            "keychain {keychain}: {diagnostics}"
        );
    }
}

// Offline trust evaluation of a system root: allowed network must also allow
// the certificate checks HTTPS clients depend on.
#[cfg(target_os = "macos")]
#[test]
fn sandbox_allowed_network_can_verify_system_certificates() {
    let fixture = Fixture::new();
    let security = Path::new("/usr/bin/security");
    let args = [
        "verify-cert",
        "-L",
        "-l",
        "-N",
        "-q",
        "-c",
        "/private/etc/ssl/cert.pem",
    ];
    for network in ["deny", "allow"] {
        success(&fixture.start(
            network,
            security,
            &args,
            &json!({"enabled":true,"network":network}),
        ));
        let output = fixture.execute(network, security, &args);
        if unavailable_is_expected(&output) {
            return;
        }
        assert_eq!(
            output.status.success(),
            network == "allow",
            "network {network}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

// Tools such as `ssh` refuse to run for a user ID without an account entry.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_provides_only_the_current_account() {
    use nix::unistd::{User, getgid, getuid};

    let fixture = Fixture::new();
    let user = User::from_uid(getuid()).unwrap().unwrap();
    let mut script =
        String::from("set -eu; id -un; echo \"$HOME\"; cat /etc/passwd; echo --; cat /etc/group; ");
    if Path::new("/usr/bin/ssh").exists() {
        script.push_str("/usr/bin/ssh -G latchrun.invalid >/dev/null; ");
    }
    script.push_str("echo account-ok");
    let shell = Path::new("/bin/sh");
    for network in ["deny", "allow"] {
        success(&fixture.start(
            network,
            shell,
            &["-c", &script],
            &json!({"enabled":true,"network":network}),
        ));
        let output = fixture.execute(network, shell, &["-c", &script]);
        if unavailable_is_expected(&output) {
            return;
        }
        success(&output);
        let text = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = text.lines().collect();
        let home = user.dir.to_str().unwrap();
        assert_eq!(lines[0], user.name);
        assert_eq!(lines[1], home);
        assert_eq!(
            lines[2],
            format!("{}:x:{}:{}::{home}:/bin/sh", user.name, getuid(), getgid())
        );
        assert_eq!(lines[3], "--", "only one account: {text}");
        assert!(lines[4].ends_with(&format!(":x:{}:", getgid())));
        assert_eq!(lines[5], "account-ok");
    }
}

// Certificate stores and the resolver configuration are often links into
// directories that differ between distributions.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_allowed_network_reads_host_certificates_and_resolver() {
    use std::fmt::Write as _;

    let fixture = Fixture::new();
    let readable: Vec<&str> = [
        "/etc/ssl/cert.pem",
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/resolv.conf",
    ]
    .into_iter()
    .filter(|path| fs::read(path).is_ok_and(|bytes| !bytes.is_empty()))
    .collect();
    assert!(!readable.is_empty(), "host has no certificate bundle");
    let mut script = String::from("set -eu; ");
    for path in &readable {
        write!(
            script,
            "test -s {path} || {{ echo {path} >&2; exit 41; }}; "
        )
        .unwrap();
    }
    if let Some(bundle) = readable
        .iter()
        .find(|path| path.contains("/certs/") || path.ends_with("cert.pem"))
        && Path::new("/usr/bin/openssl").exists()
    {
        // Offline: the bundle's first root must be trusted by the default store.
        write!(script, "/usr/bin/openssl verify {bundle} >/dev/null; ").unwrap();
    }
    for private in ["/etc/ssl/private", "/etc/pki/tls/private"] {
        if Path::new(private).is_dir() {
            write!(script, "test -z \"$(ls -A {private})\"; ").unwrap();
        }
    }
    script.push_str("echo trust-ok");
    let shell = Path::new("/bin/sh");
    success(&fixture.start(
        "trust",
        shell,
        &["-c", &script],
        &json!({"enabled":true,"network":"allow"}),
    ));
    let output = fixture.execute("trust", shell, &["-c", &script]);
    if unavailable_is_expected(&output) {
        return;
    }
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("trust-ok"));
}

#[test]
fn sandbox_probe_child() {
    if std::env::var("TEST_SECRET").as_deref() != Ok("latchrun-fake-network-probe") {
        return;
    }
    let probe: Value = serde_json::from_slice(&fs::read("probe.json").unwrap()).unwrap();
    let allow = probe["allow"].as_bool().unwrap();
    let tcp = TcpStream::connect_timeout(
        &probe["tcp"].as_str().unwrap().parse().unwrap(),
        Duration::from_secs(1),
    );
    assert_eq!(tcp.is_ok(), allow, "TCP policy mismatch");
    let unix = UnixStream::connect(probe["unix"].as_str().unwrap());
    assert_eq!(unix.is_ok(), allow, "Unix socket policy mismatch");
    assert!(
        UnixStream::connect(probe["protected_socket"].as_str().unwrap()).is_err(),
        "sandbox must not connect back to its service socket"
    );
    #[cfg(target_os = "linux")]
    {
        let status = Command::new("/usr/bin/unshare")
            .args(["--user", "--map-root-user", "/bin/true"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(
            !status.success(),
            "nested user namespaces must remain disabled"
        );
    }
    println!("network-probe-ok");
}

#[test]
fn sandbox_rejects_implicit_protection_and_missing_or_relative_roots() {
    let fixture = Fixture::new();
    for policy in [
        json!({"protected_paths":[fixture.project]}),
        json!({"enabled":true,"read_paths":["relative"]}),
        json!({"enabled":true,"write_paths":[fixture.root.join("missing")]}),
        json!({"enabled":true,"read_paths":["/"]}),
        json!({"enabled":true,"protected_paths":[fixture.project]}),
        json!({"keychain":true}),
        #[cfg(not(target_os = "macos"))]
        json!({"enabled":true,"keychain":true}),
    ] {
        let output = fixture.start(
            "invalid",
            Path::new("/bin/echo"),
            &["should-never-run"],
            &policy,
        );
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("invalid_sandbox"));
    }
    let path = fixture.root.join("runtime-project.json");
    fs::write(
        &path,
        serde_json::to_vec(&json!({
            "project": fixture.runtime, "purpose":"reject runtime as project", "provider":"fake",
            "commands":[{"executable":"/bin/echo","args":["should-never-run"]}],
            "sandbox":{"enabled":true}
        }))
        .unwrap(),
    )
    .unwrap();
    let output = fixture.run(&[
        "session",
        "start",
        "runtime-project",
        "--profile",
        path.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid_sandbox"));
}
