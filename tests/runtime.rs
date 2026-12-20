#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixStream,
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Service {
    root: PathBuf,
    project: PathBuf,
    daemon: Child,
}
impl Service {
    fn start() -> Self {
        let root = PathBuf::from(format!(
            "/tmp/lr-runtime-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let project = root.with_extension("project");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let daemon = Command::new(env!("CARGO_BIN_EXE_latchrun"))
            .env_clear()
            .arg("--runtime-dir")
            .arg(&root)
            .args(["service", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let service = Self {
            root,
            project,
            daemon,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !service
            .cli(&["service", "status"])
            .status()
            .unwrap()
            .success()
        {
            assert!(Instant::now() < deadline, "service startup");
            thread::sleep(Duration::from_millis(10));
        }
        service
    }
    fn cli(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_latchrun"));
        command
            .env_clear()
            .arg("--runtime-dir")
            .arg(&self.root)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }
    fn socket(&self) -> UnixStream {
        let socket = UnixStream::connect(self.root.join("service.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
    }
    fn request(&self, request: &Value) -> Value {
        let mut socket = self.socket();
        writeln!(socket, "{request}").unwrap();
        read(&mut BufReader::new(socket))
    }
    fn profile(&self, script: &str) -> Value {
        json!({"project":self.project,"purpose":"runtime test","provider":"fake","credentials":{},"commands":[{"executable":"/bin/sh","args":["-c",script]}],"timeout_seconds":5})
    }
    fn start_session(&self, profile: &Value) {
        let response = self.request(&json!({"type":"start","name":"work","profile":profile}));
        assert_eq!(response["type"], "ok", "{response}");
    }
    fn run(&self, id: &str, script: &str, input: &str) -> BufReader<UnixStream> {
        let mut socket = self.socket();
        writeln!(socket,"{}",json!({"type":"run","session":"work","operation":id,"argv":["/bin/sh","-c",script],"input":input})).unwrap();
        let mut reader = BufReader::new(socket);
        let response = read(&mut reader);
        assert_eq!(response["type"], "accepted", "{response}");
        reader
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        if let Ok(mut socket) = UnixStream::connect(self.root.join("service.sock")) {
            let _ = socket.set_read_timeout(Some(Duration::from_secs(1)));
            let _ = writeln!(socket, "{{\"type\":\"shutdown\"}}");
            let mut response = String::new();
            let _ = BufReader::new(socket).read_line(&mut response);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.daemon.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.root);
        let _ = fs::remove_dir_all(&self.project);
    }
}
fn read(reader: &mut impl BufRead) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|_| panic!("expected JSON response"))
}
fn finish(mut reader: BufReader<UnixStream>) -> (Vec<u8>, Value) {
    let mut output = Vec::new();
    loop {
        let frame = read(&mut reader);
        if frame["type"] == "output" {
            output.extend(
                frame["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|byte| u8::try_from(byte.as_u64().unwrap()).unwrap()),
            );
        } else {
            return (output, frame);
        }
    }
}

#[test]
fn pipe_input_and_eof_are_independent_of_guardian_control() {
    let service = Service::start();
    let script = "cat; printf finished";
    service.start_session(&service.profile(script));
    let reader = service.run("pipe", script, "pipe");
    let response=service.request(&json!({"type":"input","session":"work","operation":"pipe","data":b"hello\n".to_vec(),"eof":true}));
    assert_eq!(response["type"], "ok", "{response}");
    let (output, finished) = finish(reader);
    assert_eq!(output, b"hello\nfinished");
    assert_eq!(finished["exit_code"], 0);
}

#[test]
fn tty_allocates_controlling_terminal_accepts_input_and_resizes() {
    let service = Service::start();
    let script =
        "test -t 0 && test -t 1 || exit 9; read answer; stty size; printf 'answer:%s' \"$answer\"";
    service.start_session(&service.profile(script));
    let reader = service.run("tty", script, "tty");
    let resize = service
        .request(&json!({"type":"resize","session":"work","operation":"tty","rows":37,"cols":101}));
    assert_eq!(resize["type"], "ok", "{resize}");
    let response=service.request(&json!({"type":"input","session":"work","operation":"tty","data":b"hello\n".to_vec(),"eof":false}));
    assert_eq!(response["type"], "ok", "{response}");
    let (output, finished) = finish(reader);
    assert_eq!(finished["exit_code"], 0, "{finished}");
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("37 101"), "{output}");
    assert!(output.contains("answer:hello"), "{output}");
}

#[test]
fn private_file_provider_redacts_and_rejects_symlinks_and_public_files() {
    for mode in ["private", "public", "symlink"] {
        let service = Service::start();
        let source = service.root.join("secret");
        fs::write(&source, "fixture-file-secret").unwrap();
        fs::set_permissions(
            &source,
            fs::Permissions::from_mode(if mode == "public" { 0o644 } else { 0o600 }),
        )
        .unwrap();
        let path = if mode == "symlink" {
            let path = service.root.join("link");
            symlink(&source, &path).unwrap();
            path
        } else {
            source
        };
        let script = "printf '%s' \"$TOKEN\"";
        let mut profile = service.profile(script);
        profile["provider"] = json!("file");
        profile["credentials"] = json!({"TOKEN":format!("file://{}",path.display())});
        service.start_session(&profile);
        let (output, response) = finish(service.run("file", script, "null"));
        assert!(!String::from_utf8_lossy(&output).contains("fixture-file-secret"));
        if mode == "private" {
            assert_eq!(output, b"[REDACTED]");
            assert_eq!(response["exit_code"], 0);
        } else {
            assert_eq!(response["type"], "error");
        }
    }
}

#[test]
fn password_store_uses_first_line_and_suppresses_notes() {
    let service = Service::start();
    let executable = service.root.join("fake-pass");
    fs::write(&executable,"#!/bin/sh\n[ \"$1\" = show ] && [ \"$2\" = work/test ] || exit 9\nprintf 'fixture-pass-secret\\nprivate notes\\n'\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let script = "printf '%s' \"$TOKEN\"";
    let mut profile = service.profile(script);
    profile["provider"] = json!("password_store");
    profile["provider_path"] = json!(executable);
    profile["credentials"] = json!({"TOKEN":"pass://work/test"});
    service.start_session(&profile);
    let (output, response) = finish(service.run("pass", script, "null"));
    assert_eq!(output, b"[REDACTED]");
    assert_eq!(response["exit_code"], 0);
}

#[test]
fn cache_is_opt_in_and_refreshes_after_expiry() {
    let service = Service::start();
    let source = service.root.join("secret");
    fs::write(&source, "old-fixture").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    let script =
        "case \"$TOKEN\" in old-fixture) printf old;; new-fixture) printf new;; *) exit 9;; esac";
    let mut profile = service.profile(script);
    profile["provider"] = json!("file");
    profile["credentials"] = json!({"TOKEN":format!("file://{}",source.display())});
    profile["cache_ttl_seconds"] = json!(1);
    service.start_session(&profile);
    assert_eq!(finish(service.run("cache-first", script, "null")).0, b"old");
    fs::write(&source, "new-fixture").unwrap();
    thread::sleep(Duration::from_millis(600));
    assert_eq!(
        finish(service.run("cache-second", script, "null")).0,
        b"old"
    );
    thread::sleep(Duration::from_millis(600));
    assert_eq!(finish(service.run("cache-third", script, "null")).0, b"new");
}

#[test]
fn stopping_a_tty_also_terminates_background_job_groups() {
    let service = Service::start();
    let marker = service.root.join("background-pid");
    let script = format!("set -m; sleep 30 & echo $! > {}; wait", marker.display());
    service.start_session(&service.profile(&script));
    let reader = service.run("tty-stop", &script, "tty");
    let deadline = Instant::now() + Duration::from_secs(3);
    let pid = loop {
        if let Ok(contents) = fs::read_to_string(&marker)
            && let Ok(pid) = contents.trim().parse::<i32>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "background job did not start");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(pid > 0);
    let response = service.request(&json!({"type":"stop","session":"work"}));
    assert_eq!(response["type"], "ok", "{response}");
    let (_, finished) = finish(reader);
    assert_eq!(finished["type"], "finished", "{finished}");
    let deadline = Instant::now() + Duration::from_secs(3);
    while process_running(pid) {
        assert!(
            Instant::now() < deadline,
            "TTY background job survived stop"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn process_running(pid: i32) -> bool {
    if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err() {
        return false;
    }
    #[cfg(target_os = "linux")]
    if fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| stat.contains(") Z ")) {
        return false;
    }
    true
}

#[test]
fn tty_redacts_multiline_credentials_after_terminal_newline_conversion() {
    let service = Service::start();
    let source = service.root.join("multiline-secret");
    fs::write(&source, "first-private-line\nsecond-private-line").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    let script = "printf '%s' \"$TOKEN\"";
    let mut profile = service.profile(script);
    profile["provider"] = json!("file");
    profile["credentials"] = json!({"TOKEN":format!("file://{}",source.display())});
    service.start_session(&profile);
    let (output, response) = finish(service.run("multiline", script, "tty"));
    assert_eq!(output, b"[REDACTED]");
    assert_eq!(response["exit_code"], 0);
}

#[test]
fn large_output_is_delivered_completely_over_local_transport() {
    let service = Service::start();
    let script = "head -c 1048576 /dev/zero";
    service.start_session(&service.profile(script));
    let (output, response) = finish(service.run("large", script, "null"));
    assert_eq!(response["exit_code"], 0, "{response}");
    assert_eq!(output.len(), 1_048_576);
    assert!(output.iter().all(|byte| *byte == 0));
}

#[test]
fn cli_stdin_flag_forwards_bytes_and_closes_only_command_input() {
    let service = Service::start();
    let script = "cat; printf done";
    service.start_session(&service.profile(script));
    let mut client = Command::new(env!("CARGO_BIN_EXE_latchrun"))
        .env_clear()
        .arg("--runtime-dir")
        .arg(&service.root)
        .args([
            "run",
            "work",
            "--stdin",
            "--operation",
            "cli-input",
            "--",
            "/bin/sh",
            "-c",
            script,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    client
        .stdin
        .take()
        .unwrap()
        .write_all(b"stdin-data\n")
        .unwrap();
    let output = client.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"stdin-data\ndone");
}

#[test]
fn sandboxed_tty_preserves_its_controlling_terminal_and_input() {
    let service = Service::start();
    let script = "test -t 0 && stty </dev/tty >/dev/null || exit 9; read answer; printf 'sandbox-tty:%s' \"$answer\"";
    let mut profile = service.profile(script);
    profile["sandbox"] = json!({"enabled":true});
    service.start_session(&profile);
    let reader = service.run("sandbox-tty", script, "tty");
    let _ = service.request(&json!({"type":"input","session":"work","operation":"sandbox-tty","data":b"hello\n".to_vec(),"eof":false}));
    let (output, response) = finish(reader);
    if std::env::var_os("LATCHRUN_TEST_SANDBOX_UNAVAILABLE").is_some() {
        assert_ne!(response["exit_code"], 0);
        assert!(
            String::from_utf8_lossy(&output).contains("bwrap:")
                || response["code"] == "sandbox_unavailable"
        );
    } else {
        assert_eq!(
            response["exit_code"],
            0,
            "{response}: {}",
            String::from_utf8_lossy(&output)
        );
        assert!(String::from_utf8_lossy(&output).contains("sandbox-tty:hello"));
    }
}

fn write_profile(service: &Service, name: &str, profile: &Value) -> String {
    let path = service.project.join(name);
    fs::write(&path, profile.to_string()).unwrap();
    path.to_str().unwrap().to_owned()
}

fn captured(service: &Service, args: &[&str]) -> std::process::Output {
    service
        .cli(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

fn file_credential_profile(service: &Service, script: &str) -> (PathBuf, Value) {
    let source = service.root.join("secret");
    fs::write(&source, "old-fixture").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    let mut profile = service.profile(script);
    profile["provider"] = json!("file");
    profile["credentials"] = json!({"TOKEN":format!("file://{}",source.display())});
    (source, profile)
}

const FIXTURE_SCRIPT: &str =
    "case \"$TOKEN\" in old-fixture) printf old;; new-fixture) printf new;; *) exit 9;; esac";

#[test]
fn unattended_session_resolves_at_start_and_caches_past_the_attended_limit() {
    let service = Service::start();
    let (source, profile) = file_credential_profile(&service, FIXTURE_SCRIPT);
    let path = write_profile(&service, "night.json", &profile);

    let started = captured(
        &service,
        &[
            "session",
            "start",
            "work",
            "--profile",
            &path,
            "--unattended",
            "2h",
        ],
    );
    assert!(started.status.success(), "{started:?}");
    let view: Value = serde_json::from_slice(&started.stdout).unwrap();
    assert_eq!(view["unattended"], true);
    assert_eq!(view["command_scope"], "exact");
    assert_eq!(view["cache_ttl_seconds"], 7200);
    assert!(view["cache_expires_at"].is_number(), "{view}");

    // The value was fetched during start: a later change must not reach the first command.
    fs::write(&source, "new-fixture").unwrap();
    let (output, response) = finish(service.run("first-command", FIXTURE_SCRIPT, "null"));
    assert_eq!(output, b"old");
    assert_eq!(response["exit_code"], 0);

    let events = service.request(&json!({"type":"events","session":"work"}));
    assert!(
        events.to_string().contains("access_widened"),
        "the widened grant must be auditable: {events}"
    );
}

#[test]
fn unattended_start_fails_closed_when_credentials_cannot_be_resolved() {
    let service = Service::start();
    let (source, profile) = file_credential_profile(&service, FIXTURE_SCRIPT);
    let path = write_profile(&service, "night.json", &profile);
    fs::remove_file(&source).unwrap();

    let started = captured(
        &service,
        &[
            "session",
            "start",
            "work",
            "--profile",
            &path,
            "--unattended",
            "1h",
        ],
    );
    assert!(!started.status.success());
    assert!(
        String::from_utf8_lossy(&started.stderr).contains("provider_unavailable"),
        "{started:?}"
    );
    let status = service.request(&json!({"type":"status","session":"work"}));
    assert_eq!(status["data"]["status"], "stopped", "{status}");

    // Fixing the provider and resuming with the same options recovers the session.
    fs::write(&source, "old-fixture").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    let resumed = captured(
        &service,
        &[
            "session",
            "resume",
            "work",
            "--profile",
            &path,
            "--unattended",
            "1h",
        ],
    );
    assert!(resumed.status.success(), "{resumed:?}");
    let view: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert!(view["cache_expires_at"].is_number(), "{view}");
}

#[test]
fn allow_scopes_widen_commands_only_as_far_as_requested() {
    let run = |service: &Service, operation: &str, argv: &[&str]| {
        let mut args = vec!["run", "work", "--operation", operation, "--"];
        args.extend_from_slice(argv);
        captured(service, &args)
    };
    let extra_args = ["/bin/sh", "-c", "exit 0"];
    let other_command = ["/bin/echo", "hello"];

    let exact = Service::start();
    let path = write_profile(&exact, "exact.json", &exact.profile("true"));
    assert!(
        captured(&exact, &["session", "start", "work", "--profile", &path])
            .status
            .success()
    );
    assert!(!run(&exact, "exact-args", &extra_args).status.success());
    assert!(!run(&exact, "exact-other", &other_command).status.success());

    let any_args = Service::start();
    let path = write_profile(&any_args, "args.json", &any_args.profile("true"));
    let options = [
        "session",
        "start",
        "work",
        "--profile",
        &path,
        "--allow",
        "any-args",
    ];
    assert!(captured(&any_args, &options).status.success());
    assert!(run(&any_args, "args-args", &extra_args).status.success());
    let denied = run(&any_args, "args-other", &other_command);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("policy_denied"));

    let any_command = Service::start();
    let path = write_profile(&any_command, "any.json", &any_command.profile("true"));
    let options = [
        "session",
        "start",
        "work",
        "--profile",
        &path,
        "--allow",
        "any-command",
    ];
    assert!(captured(&any_command, &options).status.success());
    let allowed = run(&any_command, "any-other", &other_command);
    assert!(allowed.status.success(), "{allowed:?}");
    assert_eq!(allowed.stdout, b"hello\n");
}

#[test]
fn relaxations_stay_bounded_and_allow_up_to_30_days() {
    let service = Service::start();

    // A profile file cannot carry the internal grant struct directly.
    let mut smuggled = service.profile("true");
    smuggled["grant"] = json!({"command_scope":"any_command"});
    let path = write_profile(&service, "smuggled.json", &smuggled);
    let result = captured(&service, &["session", "start", "a", "--profile", &path]);
    assert!(String::from_utf8_lossy(&result.stderr).contains("invalid_profile"));

    // Cache TTL can match session TTL up to 30 days, but never exceed ttl_seconds.
    let mut week_cache = service.profile("true");
    week_cache["ttl_seconds"] = json!(7 * 86_400);
    week_cache["cache_ttl_seconds"] = json!(7 * 86_400);
    let path = write_profile(&service, "week.json", &week_cache);
    assert!(
        captured(&service, &["session", "start", "week", "--profile", &path])
            .status
            .success()
    );

    let mut over_ttl = service.profile("true");
    over_ttl["ttl_seconds"] = json!(3600);
    over_ttl["cache_ttl_seconds"] = json!(3601);
    let path = write_profile(&service, "over.json", &over_ttl);
    let result = captured(&service, &["session", "start", "b", "--profile", &path]);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("invalid_profile"), "{stderr}");
    assert!(stderr.contains("cache_ttl_seconds"), "{stderr}");

    let path = write_profile(&service, "plain.json", &service.profile("true"));
    for options in [
        &["--unattended", "31d"][..],
        &["--unattended", "5w"],
        &["--for", "31d"],
        &["--unattended", "0h"],
        &["--unattended", "9"],
        &["--unattended", "soon"],
        &["--unattended"],
        &["--allow", "everything"],
        &["--allow", "any-args", "--allow", "any-command"],
        &["--unattended", "1h", "--unattended", "2h"],
        &["--for", "1w", "--unattended", "1h"],
    ] {
        let mut args = vec!["session", "start", "c", "--profile", &path];
        args.extend_from_slice(options);
        let result = captured(&service, &args);
        assert!(!result.status.success(), "{options:?} must be rejected");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("usage"),
            "{options:?}: {result:?}"
        );
    }
}

fn counting_pass_provider(service: &Service) -> (PathBuf, PathBuf) {
    let log = service.root.join("pass-calls.log");
    let script = service.root.join("counting-pass");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n[ \"$1\" = show ] || exit 9\nprintf '%s\\n' \"$2\" >> \"{}\"\nprintf 'val-%s\\n' \"$2\"\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    (script, log)
}

#[test]
fn shared_daemon_cache_reuses_secrets_and_queries_only_new_ones() {
    let service = Service::start();
    let (pass_bin, call_log) = counting_pass_provider(&service);

    // Topic A resolves alpha and beta and caches them for 1w.
    let first_script = "test \"$ALPHA\" = val-alpha && test \"$BETA\" = val-beta && printf ab-ok";
    let mut profile_a = service.profile(first_script);
    profile_a["provider"] = json!("password_store");
    profile_a["provider_path"] = json!(&pass_bin);
    profile_a["credentials"] = json!({"ALPHA": "pass://alpha", "BETA": "pass://beta"});
    let path_a = write_profile(&service, "topic-a.json", &profile_a);
    let started_a = captured(
        &service,
        &[
            "session",
            "start",
            "topic-a",
            "--profile",
            &path_a,
            "--for",
            "1w",
            "--warm",
        ],
    );
    assert!(started_a.status.success(), "{started_a:?}");
    let calls: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(calls, vec!["alpha", "beta"]);

    // Topic B declares alpha (already cached!) and gamma (new). Only gamma hits the provider.
    let second_script =
        "test \"$ALPHA\" = val-alpha && test \"$GAMMA\" = val-gamma && printf ag-ok";
    let mut profile_b = service.profile(second_script);
    profile_b["provider"] = json!("password_store");
    profile_b["provider_path"] = json!(&pass_bin);
    profile_b["credentials"] = json!({"ALPHA": "pass://alpha", "GAMMA": "pass://gamma"});
    let path_b = write_profile(&service, "topic-b.json", &profile_b);
    let started_b = captured(
        &service,
        &[
            "session",
            "start",
            "topic-b",
            "--profile",
            &path_b,
            "--for",
            "7d",
            "--warm",
        ],
    );
    assert!(started_b.status.success(), "{started_b:?}");
    let calls: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(calls, vec!["alpha", "beta", "gamma"]);

    let run_b = captured(
        &service,
        &[
            "run",
            "topic-b",
            "--operation",
            "run-b",
            "--",
            "/bin/sh",
            "-c",
            second_script,
        ],
    );
    assert!(run_b.status.success(), "{run_b:?}");
    assert_eq!(run_b.stdout, b"ag-ok");

    // Topic C is an ad-hoc session (no profile): inherits all cached secrets with 0 provider calls.
    let up_c = captured(
        &service,
        &[
            "session",
            "up",
            "topic-c",
            "--project",
            service.project.to_str().unwrap(),
            "--for",
            "1w",
        ],
    );
    assert!(up_c.status.success(), "{up_c:?}");
    let check_all = "test \"$ALPHA\" = val-alpha && test \"$BETA\" = val-beta && test \"$GAMMA\" = val-gamma && printf all-ok";
    let run_c = captured(
        &service,
        &[
            "run",
            "topic-c",
            "--operation",
            "run-c",
            "--",
            "/bin/sh",
            "-c",
            check_all,
        ],
    );
    assert!(run_c.status.success(), "{run_c:?}");
    assert_eq!(run_c.stdout, b"all-ok");
    // Still only 3 total provider calls across all three topics.
    assert_eq!(fs::read_to_string(&call_log).unwrap().lines().count(), 3);
}

#[test]
fn cache_commands_extend_reload_and_clear_without_reprompting() {
    let service = Service::start();
    let (pass_bin, call_log) = counting_pass_provider(&service);

    let first_script = "test \"$ALPHA\" = val-alpha && printf first";
    let mut profile = service.profile(first_script);
    profile["provider"] = json!("password_store");
    profile["provider_path"] = json!(&pass_bin);
    profile["credentials"] = json!({"ALPHA": "pass://alpha", "BETA": "pass://beta"});
    let path = write_profile(&service, "cache-ops.json", &profile);
    assert!(
        captured(
            &service,
            &[
                "session",
                "start",
                "work",
                "--profile",
                &path,
                "--for",
                "1w",
                "--warm",
            ],
        )
        .status
        .success()
    );
    assert_eq!(fs::read_to_string(&call_log).unwrap().lines().count(), 2);

    // Cache status shows metadata, never secret values.
    let cache_status = captured(&service, &["cache", "status"]);
    assert!(cache_status.status.success(), "{cache_status:?}");
    let status_text = String::from_utf8(cache_status.stdout).unwrap();
    assert!(!status_text.contains("val-alpha"), "{status_text}");
    let status_json: Value = serde_json::from_str(&status_text).unwrap();
    assert_eq!(status_json["count"], 2);

    // Extending cache and session works without re-querying the provider.
    assert!(
        captured(&service, &["cache", "extend", "--for", "2w"])
            .status
            .success()
    );
    assert!(
        captured(&service, &["session", "extend", "work", "--for", "2w"])
            .status
            .success()
    );

    // Reloading with an added command keeps the cache warm.
    let second_script = "test \"$ALPHA\" = val-alpha && printf reloaded";
    profile["commands"] = json!([
        {"executable": "/bin/sh", "args": ["-c", first_script]},
        {"executable": "/bin/sh", "args": ["-c", second_script]}
    ]);
    let path2 = write_profile(&service, "cache-ops-2.json", &profile);
    assert!(
        captured(
            &service,
            &[
                "session",
                "reload",
                "work",
                "--profile",
                &path2,
                "--for",
                "1w",
            ],
        )
        .status
        .success()
    );
    let run_reloaded = captured(
        &service,
        &[
            "run",
            "work",
            "--operation",
            "run-reloaded",
            "--",
            "/bin/sh",
            "-c",
            second_script,
        ],
    );
    assert!(run_reloaded.status.success(), "{run_reloaded:?}");
    assert_eq!(run_reloaded.stdout, b"reloaded");
    assert_eq!(fs::read_to_string(&call_log).unwrap().lines().count(), 2);

    // Clearing one secret removes only that entry.
    let cleared = captured(&service, &["cache", "clear", "BETA"]);
    assert!(cleared.status.success(), "{cleared:?}");
    let cleared_json: Value = serde_json::from_slice(&cleared.stdout).unwrap();
    assert_eq!(cleared_json["removed"], 1);
    assert_eq!(cleared_json["remaining"], 1);
}

#[test]
fn on_demand_per_command_credentials_resolve_only_needed_secrets() {
    let service = Service::start();
    let (pass_bin, call_log) = counting_pass_provider(&service);

    let cmd_a = "test \"$ALPHA\" = val-alpha && test -z \"$BETA\" && printf only-a";
    let cmd_b = "test \"$BETA\" = val-beta && test -z \"$ALPHA\" && printf only-b";
    let profile = json!({
        "project": service.project,
        "purpose": "on-demand credentials",
        "ttl_seconds": 3600,
        "cache_ttl_seconds": 3600,
        "timeout_seconds": 10,
        "provider": "password_store",
        "provider_path": pass_bin,
        "credentials": {
            "ALPHA": "pass://alpha",
            "BETA": "pass://beta"
        },
        "commands": [
            {"executable": "/bin/sh", "args": ["-c", cmd_a], "credentials": ["ALPHA"]},
            {"executable": "/bin/sh", "args": ["-c", cmd_b], "credentials": ["BETA"]}
        ]
    });
    let path = write_profile(&service, "ondemand.json", &profile);
    assert!(
        captured(&service, &["session", "start", "od", "--profile", &path])
            .status
            .success()
    );
    // Starting lazily made zero provider calls.
    assert!(!call_log.exists());

    // First command only resolves ALPHA.
    let out_a = captured(
        &service,
        &[
            "run",
            "od",
            "--operation",
            "op-a",
            "--",
            "/bin/sh",
            "-c",
            cmd_a,
        ],
    );
    assert!(out_a.status.success(), "{out_a:?}");
    assert_eq!(out_a.stdout, b"only-a");
    assert_eq!(fs::read_to_string(&call_log).unwrap().trim(), "alpha");

    // Second command resolves BETA on demand.
    let out_b = captured(
        &service,
        &[
            "run",
            "od",
            "--operation",
            "op-b",
            "--",
            "/bin/sh",
            "-c",
            cmd_b,
        ],
    );
    assert!(out_b.status.success(), "{out_b:?}");
    assert_eq!(out_b.stdout, b"only-b");
    let calls: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(calls, vec!["alpha", "beta"]);
}

#[test]
fn profile_rules_support_prefix_any_args_extra_path_check_and_specific_errors() {
    let service = Service::start();
    let extra_bin = service.project.join("extra-bin");
    fs::create_dir(&extra_bin).unwrap();
    let custom_tool = extra_bin.join("my-custom-tool");
    fs::write(&custom_tool, "#!/bin/sh\nprintf 'tool:%s' \"$1\"\n").unwrap();
    fs::set_permissions(&custom_tool, fs::Permissions::from_mode(0o700)).unwrap();

    let profile = json!({
        "project": service.project,
        "purpose": "rule features",
        "ttl_seconds": 604_800,
        "cache_ttl_seconds": 604_800,
        "timeout_seconds": 10,
        "provider": "fake",
        "credentials": {},
        "extra_path": [extra_bin],
        "commands": [
            {"executable": "/bin/echo", "args_prefix": ["hello"]},
            {"executable": "/bin/sh", "any_args": true}
        ]
    });
    let path = write_profile(&service, "rules.json", &profile);

    // profile check validates cleanly without needing a session.
    let checked = captured(&service, &["profile", "check", &path]);
    assert!(checked.status.success(), "{checked:?}");
    let checked_json: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(checked_json["valid"], true);
    assert_eq!(checked_json["ttl_seconds"], 604_800);

    assert!(
        captured(&service, &["session", "start", "rules", "--profile", &path])
            .status
            .success()
    );
    // args_prefix matches matching prefix and rejects non-matching prefix.
    let ok_prefix = captured(
        &service,
        &[
            "run",
            "rules",
            "--operation",
            "p1",
            "--",
            "/bin/echo",
            "hello",
            "world",
        ],
    );
    assert!(ok_prefix.status.success(), "{ok_prefix:?}");
    assert_eq!(ok_prefix.stdout, b"hello world\n");
    let bad_prefix = captured(
        &service,
        &[
            "run",
            "rules",
            "--operation",
            "p2",
            "--",
            "/bin/echo",
            "bye",
        ],
    );
    assert!(!bad_prefix.status.success());

    // any_args + extra_path finds my-custom-tool on PATH!
    let ok_path = captured(
        &service,
        &[
            "run",
            "rules",
            "--operation",
            "p3",
            "--",
            "/bin/sh",
            "-c",
            "my-custom-tool ok",
        ],
    );
    assert!(ok_path.status.success(), "{ok_path:?}");
    assert_eq!(ok_path.stdout, b"tool:ok");

    // Specific invalid_profile error names the reserved variable.
    let mut bad_env = service.profile("true");
    bad_env["environment"] = json!({"HOME": "/tmp"});
    let bad_path = write_profile(&service, "bad-env.json", &bad_env);
    let err = captured(&service, &["profile", "check", &bad_path]);
    assert!(!err.status.success());
    let stderr = String::from_utf8_lossy(&err.stderr);
    assert!(stderr.contains("invalid_profile"), "{stderr}");
    assert!(stderr.contains("HOME"), "{stderr}");
}

#[test]
fn provider_timeout_returns_distinct_error_code() {
    let service = Service::start();
    let slow_pass = service.root.join("slow-pass");
    fs::write(&slow_pass, "#!/bin/sh\nsleep 5\nprintf 'late\\n'\n").unwrap();
    fs::set_permissions(&slow_pass, fs::Permissions::from_mode(0o700)).unwrap();

    let mut profile = service.profile("printf '%s' \"$TOKEN\"");
    profile["provider"] = json!("password_store");
    profile["provider_path"] = json!(&slow_pass);
    profile["provider_timeout_seconds"] = json!(1);
    profile["timeout_seconds"] = json!(10);
    profile["credentials"] = json!({"TOKEN": "pass://slow"});
    let path = write_profile(&service, "slow.json", &profile);

    assert!(
        captured(&service, &["session", "start", "slow", "--profile", &path])
            .status
            .success()
    );
    let res = captured(
        &service,
        &[
            "run",
            "slow",
            "--operation",
            "slow-op",
            "--",
            "/bin/sh",
            "-c",
            "printf '%s' \"$TOKEN\"",
        ],
    );
    assert!(!res.status.success());
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(stderr.contains("provider_timeout"), "{stderr}");
}

#[test]
fn session_up_auto_starts_service_and_is_idempotent() {
    let root = PathBuf::from(format!(
        "/tmp/lr-up-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let project = root.with_extension("project");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

    let run_cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_latchrun"))
            .env_clear()
            .arg("--runtime-dir")
            .arg(&root)
            .args(args)
            .output()
            .unwrap()
    };

    // session up starts the service automatically and creates an ad-hoc 1w session.
    let up1 = run_cli(&[
        "session",
        "up",
        "my-topic",
        "--project",
        project.to_str().unwrap(),
        "--for",
        "1w",
        "--secret",
        "TOKEN=fake://demo",
        "--warm",
    ]);
    assert!(up1.status.success(), "{up1:?}");
    let view1: Value = serde_json::from_slice(&up1.stdout).unwrap();
    assert_eq!(view1["command_scope"], "any_command");
    assert_eq!(view1["inherit_cache"], true);
    assert_eq!(view1["cache_ttl_seconds"], 604_800);

    // Calling session up again on an active session is a no-op that preserves declared credentials.
    let up2 = run_cli(&["session", "up", "my-topic"]);
    assert!(up2.status.success(), "{up2:?}");
    let view2: Value = serde_json::from_slice(&up2.stdout).unwrap();
    assert_eq!(view2["action"], "unchanged");
    assert!(
        view2["environment"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "TOKEN" && item["declared"] == true),
        "repeated session up must preserve declared credentials: {view2}"
    );

    // session ready reports readiness without fetching secrets.
    let ready = run_cli(&["session", "ready", "my-topic"]);
    assert!(ready.status.success(), "{ready:?}");
    let ready_json: Value = serde_json::from_slice(&ready.stdout).unwrap();
    assert_eq!(ready_json["ready"], true);
    assert_eq!(ready_json["declared"], json!(["TOKEN"]));

    // session list works as an alias for session status.
    let listed = run_cli(&["session", "list"]);
    assert!(listed.status.success(), "{listed:?}");
    assert!(String::from_utf8_lossy(&listed.stdout).contains("my-topic"));

    // Stopping and calling session up resumes cleanly (and preserves daemon cache).
    assert!(run_cli(&["session", "stop", "my-topic"]).status.success());
    let up3 = run_cli(&[
        "session",
        "up",
        "my-topic",
        "--project",
        project.to_str().unwrap(),
        "--for",
        "1w",
    ]);
    assert!(up3.status.success(), "{up3:?}");
    let view3: Value = serde_json::from_slice(&up3.stdout).unwrap();
    assert_eq!(view3["action"], "resumed");

    let _ = run_cli(&["service", "stop"]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while root.join("service.sock").exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&project);
}

#[test]
fn concurrent_agents_deduplicate_cold_provider_resolution() {
    let service = Service::start();
    let log = service.root.join("singleflight.log");
    let slow_pass = service.root.join("slow-counting-pass");
    fs::write(
        &slow_pass,
        format!(
            "#!/bin/sh\nsleep 0.4\nprintf '%s\\n' \"$2\" >> \"{}\"\nprintf 'shared-%s\\n' \"$2\"\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&slow_pass, fs::Permissions::from_mode(0o700)).unwrap();

    let script = "test \"$SHARED\" = shared-one && printf ok";
    let mut profile = service.profile(script);
    profile["provider"] = json!("password_store");
    profile["provider_path"] = json!(&slow_pass);
    profile["credentials"] = json!({"SHARED": "pass://one"});
    let path = write_profile(&service, "sf.json", &profile);
    for name in ["a1", "a2", "a3"] {
        assert!(
            captured(
                &service,
                &["session", "start", name, "--profile", &path, "--for", "1w"]
            )
            .status
            .success()
        );
    }

    let root = service.root.clone();
    let handles: Vec<_> = ["a1", "a2", "a3"]
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            let root = root.clone();
            thread::spawn(move || {
                Command::new(env!("CARGO_BIN_EXE_latchrun"))
                    .env_clear()
                    .arg("--runtime-dir")
                    .arg(&root)
                    .args([
                        "run",
                        name,
                        "--operation",
                        &format!("sf-{index}"),
                        "--",
                        "/bin/sh",
                        "-c",
                        script,
                    ])
                    .output()
                    .unwrap()
            })
        })
        .collect();
    for handle in handles {
        let output = handle.join().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"ok");
    }
    let calls: Vec<String> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(calls, vec!["one"], "expected one shared provider call");
}

#[test]
fn extend_and_warm_never_shorten_deadlines_and_respect_provider_budget() {
    let service = Service::start();
    let log = service.root.join("budget.log");
    let pass_bin = service.root.join("delay-pass");
    fs::write(
        &pass_bin,
        format!(
            "#!/bin/sh\nsleep 1.2\nprintf '%s\\n' \"$2\" >> \"{}\"\nprintf 'val-%s\\n' \"$2\"\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&pass_bin, fs::Permissions::from_mode(0o700)).unwrap();

    // Command timeout_seconds (1s) must not cut off a 1.2s provider lookup (provider_timeout_seconds: 5).
    let script = "test \"$KEY\" = val-k && printf done";
    let mut profile = service.profile(script);
    profile["provider"] = json!("password_store");
    profile["provider_path"] = json!(&pass_bin);
    profile["timeout_seconds"] = json!(1);
    profile["provider_timeout_seconds"] = json!(5);
    profile["ttl_seconds"] = json!(60);
    profile["cache_ttl_seconds"] = json!(60);
    profile["credentials"] = json!({"KEY": "pass://k"});
    let path = write_profile(&service, "budget.json", &profile);

    assert!(
        captured(&service, &["session", "start", "short", "--profile", &path])
            .status
            .success()
    );
    let ran = captured(
        &service,
        &[
            "run",
            "short",
            "--operation",
            "b1",
            "--",
            "/bin/sh",
            "-c",
            script,
        ],
    );
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(ran.stdout, b"done");

    let initial_cache: Value =
        serde_json::from_slice(&captured(&service, &["cache", "status"]).stdout).unwrap();
    let initial_exp = initial_cache["secrets"][0]["expires_at"].as_u64().unwrap();

    // A 1w session warming on the same reference extends the cached deadline without re-querying.
    assert!(
        captured(
            &service,
            &[
                "session",
                "start",
                "long",
                "--profile",
                &path,
                "--for",
                "1w",
                "--warm"
            ],
        )
        .status
        .success()
    );
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
    let extended_cache: Value =
        serde_json::from_slice(&captured(&service, &["cache", "status"]).stdout).unwrap();
    let week_exp = extended_cache["secrets"][0]["expires_at"].as_u64().unwrap();
    assert!(
        week_exp > initial_exp + 300_000,
        "warm should extend deadline: {initial_exp} -> {week_exp}"
    );

    // Extending the short session for 1h must NOT shorten the 1w cached secret.
    assert!(
        captured(&service, &["session", "extend", "short", "--for", "1h"])
            .status
            .success()
    );
    assert!(
        captured(&service, &["cache", "extend", "--for", "1h"])
            .status
            .success()
    );
    let after_short: Value =
        serde_json::from_slice(&captured(&service, &["cache", "status"]).stdout).unwrap();
    let after_exp = after_short["secrets"][0]["expires_at"].as_u64().unwrap();
    assert!(
        after_exp >= week_exp,
        "extend shortened an existing deadline: {week_exp} -> {after_exp}"
    );
}

#[test]
fn bare_executables_rule_subsets_with_inherit_cache_and_profile_check_cmd() {
    let service = Service::start();
    // Seed a cached secret in daemon RAM via session 1.
    let mut seeder = service.profile("true");
    seeder["credentials"] = json!({"CACHED_ONE": "fake://cached", "KEEP_ENV": "fake://clash"});
    let seed_path = write_profile(&service, "seed.json", &seeder);
    assert!(
        captured(
            &service,
            &[
                "session",
                "start",
                "seed",
                "--profile",
                &seed_path,
                "--for",
                "1w",
                "--warm"
            ]
        )
        .status
        .success()
    );

    // Session 2 has inherit_cache: true, an explicit env var KEEP_ENV, and a rule with credentials: [].
    let no_secret_cmd = "test -z \"$CACHED_ONE\" && test \"$KEEP_ENV\" = explicit && printf clean";
    let inherited_cmd = "test \"$CACHED_ONE\" = latchrun-fake-cached && test \"$KEEP_ENV\" = explicit && printf inh";
    let profile = json!({
        "project": service.project,
        "purpose": "precedence and bare executables",
        "ttl_seconds": 3600,
        "cache_ttl_seconds": 3600,
        "timeout_seconds": 10,
        "provider": "fake",
        "inherit_cache": true,
        "environment": {"KEEP_ENV": "explicit"},
        "credentials": {},
        "commands": [
            {"executable": "/bin/sh", "args": ["-c", no_secret_cmd], "credentials": []},
            {"executable": "/bin/sh", "args": ["-c", inherited_cmd]}
        ]
    });
    let path = write_profile(&service, "prec.json", &profile);

    // `profile check FILE -- sh -c ...` resolves bare executable and reports rule + credentials.
    let checked = captured(
        &service,
        &["profile", "check", &path, "--", "sh", "-c", no_secret_cmd],
    );
    assert!(checked.status.success(), "{checked:?}");
    let checked_json: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(checked_json["command_check"]["allowed"], true);
    assert_eq!(checked_json["command_check"]["matched_rule_index"], 0);
    assert_eq!(checked_json["command_check"]["credential_mode"], "subset");

    assert!(
        captured(&service, &["session", "start", "prec", "--profile", &path])
            .status
            .success()
    );
    // Run using bare executable name `sh`!
    let out_clean = captured(
        &service,
        &[
            "run",
            "prec",
            "--operation",
            "bare-1",
            "--",
            "sh",
            "-c",
            no_secret_cmd,
        ],
    );
    assert!(out_clean.status.success(), "{out_clean:?}");
    assert_eq!(out_clean.stdout, b"clean");

    let out_inh = captured(
        &service,
        &[
            "run",
            "prec",
            "--operation",
            "bare-2",
            "--",
            "sh",
            "-c",
            inherited_cmd,
        ],
    );
    assert!(out_inh.status.success(), "{out_inh:?}");
    assert_eq!(out_inh.stdout, b"inh");
}

#[test]
fn warm_on_start_without_cache_and_conflicting_up_flags_are_rejected() {
    let service = Service::start();
    let mut bad_warm = service.profile("true");
    bad_warm["credentials"] = json!({"A": "fake://a"});
    bad_warm["warm_on_start"] = json!(true);
    let bad_warm_path = write_profile(&service, "bad-warm.json", &bad_warm);
    let err = captured(&service, &["profile", "check", &bad_warm_path]);
    assert!(!err.status.success());
    assert!(String::from_utf8_lossy(&err.stderr).contains("warm_on_start"));

    let ok_path = write_profile(&service, "ok.json", &service.profile("true"));
    let conflict = captured(
        &service,
        &[
            "session",
            "up",
            "conflict",
            "--profile",
            &ok_path,
            "--project",
            service.project.to_str().unwrap(),
        ],
    );
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("usage"));
}

#[test]
fn service_start_preserves_legacy_daemon_with_active_session() {
    use std::os::unix::net::UnixListener;

    let root = PathBuf::from(format!(
        "/tmp/lr-legacy-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.join("service.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();

    let server = thread::spawn(move || {
        // Expect Ping (legacy response without active_sessions), Status (1 active), and final Ping.
        // Must NOT receive Shutdown!
        let mut saw_shutdown = false;
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let resp = match req["type"].as_str() {
                Some("ping") => json!({
                    "type": "ok",
                    "data": {"status": "running", "version": "0.4.5", "binary_replaced": true}
                }),
                Some("status") => json!({
                    "type": "ok",
                    "data": {"sessions": [{"id": "s1", "name": "work", "status": "active"}]}
                }),
                Some("shutdown") => {
                    saw_shutdown = true;
                    json!({"type": "ok", "data": {"status": "stopping"}})
                }
                _ => json!({"type": "error", "code": "invalid_request", "message": "unexpected"}),
            };
            writeln!(stream, "{resp}").unwrap();
        }
        saw_shutdown
    });

    let output = Command::new(env!("CARGO_BIN_EXE_latchrun"))
        .env_clear()
        .arg("--runtime-dir")
        .arg(&root)
        .args(["service", "start"])
        .output()
        .unwrap();
    let saw_shutdown = server.join().unwrap();
    let _ = fs::remove_dir_all(&root);
    assert!(
        !saw_shutdown,
        "service start must not shut down a legacy daemon with active sessions"
    );
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("service restart"),
        "{output:?}"
    );
}

#[test]
fn singleflight_wakes_waiters_before_silent_command_finishes() {
    let service = Service::start();
    let log = service.root.join("silent-sf.log");
    let pass_bin = service.root.join("fast-pass");
    fs::write(
        &pass_bin,
        format!(
            "#!/bin/sh\nsleep 0.25\nprintf '%s\\n' \"$2\" >> \"{}\"\nprintf 'val-%s\\n' \"$2\"\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&pass_bin, fs::Permissions::from_mode(0o700)).unwrap();

    let slow_silent = "sleep 3; test \"$S\" = val-s";
    let fast_cmd = "test \"$S\" = val-s && printf fast";
    let profile = json!({
        "project": service.project,
        "purpose": "silent singleflight test",
        "ttl_seconds": 3600,
        "cache_ttl_seconds": 3600,
        "timeout_seconds": 10,
        "provider": "password_store",
        "provider_path": pass_bin,
        "credentials": {"S": "pass://s"},
        "commands": [
            {"executable": "/bin/sh", "args": ["-c", slow_silent]},
            {"executable": "/bin/sh", "args": ["-c", fast_cmd]}
        ]
    });
    let path = write_profile(&service, "silent-sf.json", &profile);
    assert!(
        captured(&service, &["session", "start", "sf", "--profile", &path])
            .status
            .success()
    );

    let root = service.root.clone();
    let leader = thread::spawn(move || {
        Command::new(env!("CARGO_BIN_EXE_latchrun"))
            .env_clear()
            .arg("--runtime-dir")
            .arg(&root)
            .args([
                "run",
                "sf",
                "--operation",
                "sf-slow",
                "--",
                "/bin/sh",
                "-c",
                slow_silent,
            ])
            .output()
            .unwrap()
    });
    thread::sleep(Duration::from_millis(80));
    let started = Instant::now();
    let waiter = captured(
        &service,
        &[
            "run",
            "sf",
            "--operation",
            "sf-fast",
            "--",
            "/bin/sh",
            "-c",
            fast_cmd,
        ],
    );
    let waiter_elapsed = started.elapsed();
    assert!(waiter.status.success(), "{waiter:?}");
    assert_eq!(waiter.stdout, b"fast");
    assert!(
        waiter_elapsed < Duration::from_millis(1800),
        "waiter stalled behind silent command: {waiter_elapsed:?}"
    );
    assert!(leader.join().unwrap().status.success());
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
}

#[test]
fn targeted_clear_during_in_flight_lookup_and_adhoc_warm_and_non_shortening_session_extend() {
    let service = Service::start();
    let slow_pass = service.root.join("clear-inflight-pass");
    fs::write(&slow_pass, "#!/bin/sh\nsleep 0.6\nprintf 'late\\n'\n").unwrap();
    fs::set_permissions(&slow_pass, fs::Permissions::from_mode(0o700)).unwrap();

    let mut profile = service.profile("true");
    profile["provider"] = json!("password_store");
    profile["provider_path"] = json!(&slow_pass);
    profile["credentials"] = json!({"SLOW": "pass://slow"});
    let path = write_profile(&service, "inflight.json", &profile);
    assert!(
        captured(
            &service,
            &["session", "start", "ci", "--profile", &path, "--for", "1w"]
        )
        .status
        .success()
    );

    // Trigger warm in background, then clear SLOW while the initial lookup is in flight.
    let root = service.root.clone();
    let warming = thread::spawn(move || {
        Command::new(env!("CARGO_BIN_EXE_latchrun"))
            .env_clear()
            .arg("--runtime-dir")
            .arg(&root)
            .args(["session", "up", "ci", "--warm"])
            .output()
            .unwrap()
    });
    thread::sleep(Duration::from_millis(150));
    assert!(
        captured(&service, &["cache", "clear", "SLOW"])
            .status
            .success()
    );
    let warm_out = warming.join().unwrap();
    assert!(!warm_out.status.success(), "{warm_out:?}");
    assert!(
        String::from_utf8_lossy(&warm_out.stderr).contains("cache_invalidated"),
        "{warm_out:?}"
    );
    let status: Value =
        serde_json::from_slice(&captured(&service, &["cache", "status"]).stdout).unwrap();
    assert_eq!(status["count"], 0);

    // Ad-hoc `session up NAME --warm` warms preserved credentials of an active session,
    // and `session extend` never shortens a 30-day session when asked for 7d.
    let mut lazy = service.profile("true");
    lazy["credentials"] = json!({"TOK": "fake://tok"});
    let lazy_path = write_profile(&service, "lazy.json", &lazy);
    let started = captured(
        &service,
        &[
            "session",
            "start",
            "long30",
            "--profile",
            &lazy_path,
            "--for",
            "30d",
        ],
    );
    assert!(started.status.success(), "{started:?}");
    let exp30 = serde_json::from_slice::<Value>(&started.stdout).unwrap()["expires_at"]
        .as_u64()
        .unwrap();

    let warmed = captured(&service, &["session", "up", "long30", "--warm"]);
    assert!(warmed.status.success(), "{warmed:?}");
    let cache_after: Value =
        serde_json::from_slice(&captured(&service, &["cache", "status"]).stdout).unwrap();
    assert_eq!(cache_after["count"], 1);

    let extended = captured(&service, &["session", "extend", "long30", "--for", "7d"]);
    assert!(extended.status.success(), "{extended:?}");
    let exp_after =
        serde_json::from_slice::<Value>(&extended.stdout).unwrap()["session"]["expires_at"]
            .as_u64()
            .unwrap();
    assert!(
        exp_after >= exp30,
        "session extend shortened 30d session: {exp30} -> {exp_after}"
    );
}

#[test]
fn warm_reports_cache_invalidated_when_an_already_cached_entry_is_cleared_mid_warm() {
    let service = Service::start();
    let pass_bin = service.root.join("staged-pass");
    fs::write(
        &pass_bin,
        "#!/bin/sh\nif [ \"$2\" = second ]; then sleep 0.6; fi\nprintf 'v-%s\\n' \"$2\"\n",
    )
    .unwrap();
    fs::set_permissions(&pass_bin, fs::Permissions::from_mode(0o700)).unwrap();

    // Pre-cache `first` through session 1.
    let mut seed = service.profile("true");
    seed["provider"] = json!("password_store");
    seed["provider_path"] = json!(&pass_bin);
    seed["credentials"] = json!({"FIRST": "pass://first"});
    let seed_path = write_profile(&service, "seed-first.json", &seed);
    assert!(
        captured(
            &service,
            &[
                "session",
                "start",
                "s1",
                "--profile",
                &seed_path,
                "--for",
                "1w",
                "--warm"
            ]
        )
        .status
        .success()
    );

    // Session 2 declares `first` (already cached) and `second` (slow). Clear `first` while `second` resolves.
    let mut both = service.profile("true");
    both["provider"] = json!("password_store");
    both["provider_path"] = json!(&pass_bin);
    both["credentials"] = json!({"FIRST": "pass://first", "SECOND": "pass://second"});
    let both_path = write_profile(&service, "both.json", &both);
    assert!(
        captured(
            &service,
            &[
                "session",
                "start",
                "s2",
                "--profile",
                &both_path,
                "--for",
                "1w"
            ]
        )
        .status
        .success()
    );

    let root = service.root.clone();
    let warming = thread::spawn(move || {
        Command::new(env!("CARGO_BIN_EXE_latchrun"))
            .env_clear()
            .arg("--runtime-dir")
            .arg(&root)
            .args(["session", "up", "s2", "--warm"])
            .output()
            .unwrap()
    });
    thread::sleep(Duration::from_millis(150));
    assert!(
        captured(&service, &["cache", "clear", "FIRST"])
            .status
            .success()
    );
    let out = warming.join().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cache_invalidated"),
        "{out:?}"
    );
}
