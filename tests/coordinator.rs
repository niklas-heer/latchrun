//! Status-only runs, driven over the private socket as a client such as an
//! agent coordinator would.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

static NEXT: AtomicUsize = AtomicUsize::new(0);
const SECRET: &str = "latchrun-fake-status-probe";

/// A service and a project directory.
struct Fixture {
    base: PathBuf,
    runtime: PathBuf,
    project: PathBuf,
    service: Child,
}

impl Fixture {
    fn new() -> Self {
        let base = PathBuf::from(format!(
            "/tmp/lrw-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let runtime = base.join("runtime");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let project = base.join("project");
        fs::create_dir(&project).unwrap();
        let service = Command::new(env!("CARGO_BIN_EXE_latchrun"))
            .env_clear()
            .arg("--runtime-dir")
            .arg(&runtime)
            .args(["service", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let fixture = Self {
            base,
            runtime,
            project,
            service,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(fixture.runtime.join("service.sock")).is_err() {
            assert!(Instant::now() < deadline, "service startup timed out");
            thread::sleep(Duration::from_millis(10));
        }
        fixture
    }

    fn send(&self, request: &Value) -> BufReader<UnixStream> {
        let mut socket = UnixStream::connect(self.runtime.join("service.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        writeln!(socket, "{request}").unwrap();
        BufReader::new(socket)
    }

    fn request(&self, request: &Value) -> Value {
        frames(self.send(request)).remove(0)
    }

    /// A profile approving one shell script.
    fn profile(&self, script: &str) -> Value {
        json!({
            "project": self.project, "purpose": "status fixture", "provider": "fake",
            "credentials": {"TOKEN": "fake://status-probe"},
            "commands": [{"executable": "/bin/sh", "args": ["-c", script]}],
            "timeout_seconds": 20,
        })
    }

    fn start(&self, name: &str, profile: &Value) -> Value {
        self.request(&json!({"type": "start", "name": name, "profile": profile}))
    }

    fn started(&self, name: &str, profile: &Value) {
        let response = self.start(name, profile);
        assert_eq!(response["type"], "ok", "{response}");
    }

    /// Every frame the service sends for a run, up to the closed connection.
    fn run(&self, session: &str, operation: &str, script: &str, extra: &Value) -> Vec<Value> {
        let mut request = json!({
            "type": "run", "session": session, "operation": operation,
            "argv": ["/bin/sh", "-c", script], "input": "null", "origin": "mcp",
        });
        for (key, value) in extra.as_object().unwrap() {
            request[key] = value.clone();
        }
        frames(self.send(&request))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(mut socket) = UnixStream::connect(self.runtime.join("service.sock")) {
            let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = writeln!(socket, "{{\"type\":\"shutdown\"}}");
            let _ = BufReader::new(socket).read_line(&mut String::new());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.service.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.service.kill();
        let _ = self.service.wait();
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn frames(reader: BufReader<UnixStream>) -> Vec<Value> {
    reader
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).expect("JSON frame"))
        .collect()
}

fn output(frames: &[Value]) -> String {
    let bytes: Vec<u8> = frames
        .iter()
        .filter(|frame| frame["type"] == "output")
        .flat_map(|frame| frame["data"].as_array().unwrap())
        .map(|byte| u8::try_from(byte.as_u64().unwrap()).unwrap())
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn exit_code(frames: &[Value]) -> i64 {
    let last = frames.last().unwrap();
    assert_eq!(last["type"], "finished", "{frames:?}");
    last["exit_code"].as_i64().unwrap()
}

fn assert_status_only(frames: &[Value], operation: &str, exit_code: i32) {
    assert_eq!(
        frames,
        [
            json!({"type": "accepted", "operation": operation}),
            json!({"type": "finished", "exit_code": exit_code}),
        ]
    );
}

#[test]
fn status_only_runs_send_no_output_and_keep_the_exit_code() {
    let fixture = Fixture::new();
    // Far more than a pipe buffer on both streams, so an undrained pipe would hang.
    let script = "printf '%s' \"$TOKEN\"; printf '%s' \"$TOKEN\" >&2; \
        head -c 1048576 /dev/zero; head -c 1048576 /dev/zero >&2; exit 7";
    fixture.started("work", &fixture.profile(script));

    for (operation, extra) in [
        ("null-input", json!({"status_only": true})),
        ("terminal", json!({"status_only": true, "input": "tty"})),
    ] {
        let frames = fixture.run("work", operation, script, &extra);
        assert_status_only(&frames, operation, 7);
    }

    // Without the flag, the same command still streams its redacted output.
    let streamed = fixture.run("work", "streamed", script, &json!({}));
    assert_eq!(exit_code(&streamed), 7);
    assert_eq!(output(&streamed).matches("[REDACTED]").count(), 2);
    assert!(!output(&streamed).contains(SECRET));

    let status = fixture.request(&json!({"type": "status", "session": "work"}));
    let operations = status["data"]["operations"].as_array().unwrap();
    assert!(
        operations
            .iter()
            .all(|op| op["status"] == "failed" && op["exit_code"] == 7),
        "{status}"
    );
}

#[test]
fn status_only_reports_signals_and_successful_exits() {
    let fixture = Fixture::new();
    for (name, script, code) in [
        ("success", "echo out; echo err >&2", 0),
        ("signal", "echo out; kill -TERM $$", 143),
    ] {
        fixture.started(name, &fixture.profile(script));
        let frames = fixture.run(name, name, script, &json!({"status_only": true}));
        assert_status_only(&frames, name, code);
    }
}
