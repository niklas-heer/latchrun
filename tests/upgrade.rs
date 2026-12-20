//! A package upgrade replaces the executable while the service keeps running.
#![cfg(target_os = "linux")]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use serde_json::{Value, json};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const BINARY: &str = env!("CARGO_BIN_EXE_latchrun");
const GIT: &str = "/usr/bin/git";

struct Installation {
    runtime: PathBuf,
    directory: PathBuf,
    original: Child,
}

impl Installation {
    fn new() -> Self {
        let name = format!("lr-upgrade-{}", std::process::id());
        let runtime = PathBuf::from("/tmp").join(&name);
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        fs::create_dir_all(&directory).unwrap();
        let installed = directory.join("latchrun");
        fs::copy(BINARY, &installed).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let original = loop {
            match Command::new(&installed)
                .arg("--runtime-dir")
                .arg(&runtime)
                .args(["service", "serve"])
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => break child,
                // Another test thread's fork may briefly hold the copy open.
                Err(error) if error.kind() == ErrorKind::ExecutableFileBusy => {
                    assert!(Instant::now() < deadline, "installed copy stayed busy");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("start installed service: {error}"),
            }
        };
        let this = Self {
            runtime,
            directory,
            original,
        };
        while !this.command(&["service", "status"]).status.success() {
            assert!(Instant::now() < deadline, "service startup timed out");
            thread::sleep(Duration::from_millis(10));
        }
        this
    }

    fn installed(&self) -> PathBuf {
        self.directory.join("latchrun")
    }

    /// Puts a different file at the installed path, as package managers do.
    fn upgrade(&self) {
        fs::remove_file(self.installed()).unwrap();
        fs::hard_link(BINARY, self.installed()).unwrap();
    }

    fn client(&self) -> Command {
        let mut command = Command::new(BINARY);
        command.env_clear().arg("--runtime-dir").arg(&self.runtime);
        command
    }

    fn command(&self, args: &[&str]) -> Output {
        self.client().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        let output = self.command(args);
        assert!(output.status.success(), "{args:?}: {}", describe(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn session(&self, name: &str, executable: &str, args: &[&str], extra: &Value) {
        let mut profile = json!({
            "project":self.directory.join("project"), "purpose":"upgrade fixture", "provider":"fake",
            "credentials":{"TOKEN":"fake://test"},
            "commands":[{"executable":executable,"args":args}], "timeout_seconds":10,
        });
        for (key, value) in extra.as_object().unwrap() {
            profile[key] = value.clone();
        }
        fs::create_dir_all(self.directory.join("project")).unwrap();
        let path = self.directory.join(format!("{name}.json"));
        fs::write(&path, profile.to_string()).unwrap();
        self.ok(&[
            "session",
            "start",
            name,
            "--profile",
            path.to_str().unwrap(),
        ]);
    }

    fn terminal(&self, session: &str, argv: &[&str]) -> String {
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut command = CommandBuilder::new(BINARY);
        command.env_clear();
        command.arg("--runtime-dir");
        command.arg(&self.runtime);
        command.args(["run", session, "--tty", "--"]);
        command.args(argv);
        let mut child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let reading = thread::spawn(move || {
            let mut output = Vec::new();
            let mut buffer = [0; 4096];
            while let Ok(count @ 1..) = reader.read(&mut buffer) {
                output.extend_from_slice(&buffer[..count]);
            }
            output
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("terminal run timed out");
            }
            thread::sleep(Duration::from_millis(10));
        };
        drop(pair.master);
        let output = String::from_utf8_lossy(&reading.join().unwrap()).into_owned();
        assert!(status.success(), "{output}");
        output
    }

    fn credential_fill(&self, session: &str) -> Output {
        let mut child = self
            .client()
            .args(["run", session, "--stdin", "--", GIT, "credential", "fill"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            child.stdin.take().unwrap(),
            "protocol=https\nhost=git.example.invalid\n"
        )
        .unwrap();
        child.wait_with_output().unwrap()
    }
}

impl Drop for Installation {
    fn drop(&mut self) {
        let _ = self.command(&["service", "stop"]);
        let deadline = Instant::now() + Duration::from_secs(6);
        while self.runtime.join("service.sock").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.original.kill();
        let _ = self.original.wait();
        let _ = fs::remove_dir_all(&self.runtime);
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn describe(output: &Output) -> String {
    format!(
        "{}; stdout: {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn sandbox_available() -> bool {
    std::env::var_os("LATCHRUN_TEST_SANDBOX_UNAVAILABLE").is_none()
        && Path::new("/usr/bin/bwrap").is_file()
}

#[test]
fn replaced_executable_keeps_serving_until_service_start_restarts_it() {
    let mut installation = Installation::new();
    let script = "printf '%s ' \"$TOKEN\"; cat /proc/$PPID/comm";
    installation.session("plain", "/bin/sh", &["-c", script], &json!({}));
    let git = json!({"git_https":{"host":"git.example.invalid","username":"operator","token_env":"TOKEN"}});
    installation.session("git", GIT, &["credential", "fill"], &git);
    let mut boxed = git;
    boxed["sandbox"] = json!({"enabled":true});
    installation.session("boxed", GIT, &["credential", "fill"], &boxed);
    assert_eq!(
        installation.ok(&["service", "status"])["binary_replaced"],
        false
    );

    installation.upgrade();
    assert_eq!(
        installation.ok(&["service", "status"])["binary_replaced"],
        true
    );
    // The guardian keeps its usual process name although it runs /proc/self/exe.
    let output = installation.command(&["run", "plain", "--", "/bin/sh", "-c", script]);
    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(output.stdout, b"[REDACTED] latchrun\n");
    let text = installation.terminal("plain", &["/bin/sh", "-c", script]);
    assert!(text.contains("[REDACTED] latchrun"), "{text}");
    // Sessions opened after the upgrade work too, including sandboxed helpers.
    installation.session("later", GIT, &["credential", "fill"], &boxed);
    let mut sessions = vec!["git"];
    if sandbox_available() {
        sessions.extend(["boxed", "later"]);
    }
    for session in sessions {
        let output = installation.credential_fill(session);
        assert!(output.status.success(), "{session}: {}", describe(&output));
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("password=[REDACTED]"),
            "{session}: {}",
            describe(&output)
        );
    }

    // `service start` keeps a replaced daemon alive while sessions are active.
    let kept = Command::new(installation.installed())
        .env_clear()
        .arg("--runtime-dir")
        .arg(&installation.runtime)
        .args(["service", "start"])
        .output()
        .unwrap();
    assert!(kept.status.success(), "{}", describe(&kept));
    let kept_status: Value = serde_json::from_slice(&kept.stdout).unwrap();
    assert_eq!(kept_status["binary_replaced"], true);
    assert!(
        String::from_utf8_lossy(&kept.stderr).contains("service restart"),
        "{}",
        describe(&kept)
    );
    assert!(installation.original.try_wait().unwrap().is_none());

    // `service restart` cuts over to the upgraded binary explicitly.
    let output = Command::new(installation.installed())
        .env_clear()
        .arg("--runtime-dir")
        .arg(&installation.runtime)
        .args(["service", "restart"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", describe(&output));
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["binary_replaced"], false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while installation.original.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "replaced service kept running");
        thread::sleep(Duration::from_millis(10));
    }
    // An unchanged service is left alone.
    let again = installation.ok(&["service", "start"]);
    assert_eq!(again["binary_replaced"], false);
}
