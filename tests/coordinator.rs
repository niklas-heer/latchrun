//! Status-only runs and caller-selected worktrees, driven over the private
//! socket as a client such as an agent coordinator would.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

static NEXT: AtomicUsize = AtomicUsize::new(0);
const SECRET: &str = "latchrun-fake-status-probe";

/// A service, a repository with one linked worktree below an allowed root, and
/// an unrelated repository.
struct Fixture {
    base: PathBuf,
    runtime: PathBuf,
    project: PathBuf,
    roots: PathBuf,
    worktree: PathBuf,
    service: Child,
}

fn git(directory: &Path, args: &[&str]) {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@invalid",
        ])
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repository(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "--quiet", "--initial-branch=main"]);
    fs::write(path.join("tracked"), "tracked content").unwrap();
    git(path, &["add", "tracked"]);
    git(path, &["commit", "--quiet", "-m", "initial"]);
}

fn add_worktree(project: &Path, path: &Path) {
    let branch = path.file_name().unwrap().to_str().unwrap();
    git(
        project,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            branch,
            path.to_str().unwrap(),
        ],
    );
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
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
        repository(&project);
        let roots = base.join("worktrees");
        fs::create_dir(&roots).unwrap();
        let worktree = roots.join("attempt-1");
        add_worktree(&project, &worktree);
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
            roots,
            worktree,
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

    /// A profile approving one shell script, with the worktree root allowed.
    fn profile(&self, script: &str) -> Value {
        json!({
            "project": self.project, "purpose": "worktree fixture", "provider": "fake",
            "credentials": {"TOKEN": "fake://status-probe"},
            "commands": [{"executable": "/bin/sh", "args": ["-c", script]}],
            "timeout_seconds": 20, "allowed_worktree_roots": [self.roots],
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

#[test]
fn a_selected_worktree_is_the_working_directory() {
    let fixture = Fixture::new();
    let script = "pwd -P; git rev-parse --abbrev-ref HEAD";
    fixture.started("work", &fixture.profile(script));
    let nested = fixture.worktree.join("nested");
    fs::create_dir(&nested).unwrap();
    // A link that stays inside the root resolves to the worktree itself.
    let alias = fixture.roots.join("alias");
    symlink(&fixture.worktree, &alias).unwrap();

    for (operation, selected, expected, input) in [
        ("root", &fixture.worktree, &fixture.worktree, "null"),
        ("nested", &nested, &nested, "null"),
        ("alias", &alias, &fixture.worktree, "null"),
        ("terminal", &fixture.worktree, &fixture.worktree, "tty"),
    ] {
        let extra = json!({"working_dir": selected, "input": input});
        let frames = fixture.run("work", operation, script, &extra);
        assert_eq!(exit_code(&frames), 0, "{operation}: {frames:?}");
        let printed = output(&frames).replace('\r', "");
        assert_eq!(
            printed,
            format!("{}\nattempt-1\n", text(expected)),
            "{operation}"
        );
    }

    let frames = fixture.run("work", "project", script, &json!({}));
    assert_eq!(
        output(&frames),
        format!("{}\nmain\n", text(&fixture.project))
    );

    // Both additions together, which is how a coordinator submits.
    let extra = json!({"working_dir": fixture.worktree, "status_only": true});
    assert_status_only(&fixture.run("work", "both", script, &extra), "both", 0);
}

#[test]
fn worktrees_with_relative_links_and_the_main_checkout_are_admitted() {
    let fixture = Fixture::new();
    let script = "pwd -P";
    let mut profile = fixture.profile(script);
    profile["allowed_worktree_roots"] = json!([fixture.roots, fixture.base]);
    fixture.started("work", &profile);
    // The form `git worktree add --relative-paths` records.
    fs::write(
        fixture.project.join(".git/worktrees/attempt-1/gitdir"),
        "../../../../worktrees/attempt-1/.git\n",
    )
    .unwrap();
    for (operation, selected) in [("linked", &fixture.worktree), ("main", &fixture.project)] {
        let extra = json!({"working_dir": selected});
        let frames = fixture.run("work", operation, script, &extra);
        assert_eq!(output(&frames), format!("{}\n", text(selected)));
    }
}

/// Directories under an allowed root that imitate a worktree of the project.
fn impostors(fixture: &Fixture) -> Vec<(&'static str, PathBuf)> {
    let common = fixture.project.join(".git");
    let make = |name: &str| {
        let path = fixture.roots.join(name);
        fs::create_dir(&path).unwrap();
        path
    };
    let pointer = make("pointer");
    fs::write(pointer.join(".git"), format!("gitdir: {}\n", text(&common))).unwrap();
    let borrowed = make("borrowed");
    fs::copy(fixture.worktree.join(".git"), borrowed.join(".git")).unwrap();
    let linked = make("linked");
    symlink(fixture.worktree.join(".git"), linked.join(".git")).unwrap();
    // Private metadata that merely names the project as its common directory.
    let forged = make("forged");
    let metadata = make("forged-metadata");
    fs::write(metadata.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(metadata.join("commondir"), format!("{}\n", text(&common))).unwrap();
    fs::write(
        metadata.join("gitdir"),
        format!("{}\n", text(&forged.join(".git"))),
    )
    .unwrap();
    fs::write(
        forged.join(".git"),
        format!("gitdir: {}\n", text(&metadata)),
    )
    .unwrap();
    vec![
        ("pointer to the common directory", pointer),
        ("copy of a worktree link", borrowed),
        ("symlink to a worktree link", linked),
        ("forged metadata", forged),
    ]
}

#[test]
fn other_directories_are_refused_without_running_or_using_the_operation_id() {
    let fixture = Fixture::new();
    let marker = fixture.base.join("ran");
    let script = format!("echo ran >> '{}'", text(&marker));
    fixture.started("work", &fixture.profile(&script));

    let outside = fixture.base.join("outside");
    add_worktree(&fixture.project, &outside);
    symlink(&outside, fixture.roots.join("escape")).unwrap();
    let plain = fixture.roots.join("plain");
    fs::create_dir(&plain).unwrap();
    let other = fixture.base.join("other");
    repository(&other);
    let foreign = fixture.roots.join("foreign");
    add_worktree(&other, &foreign);
    let separate = fixture.roots.join("separate");
    repository(&separate);
    let file = fixture.worktree.join("tracked");

    let mut refused = vec![
        ("outside the root", outside),
        ("symlink escape", fixture.roots.join("escape")),
        ("dot-dot escape", fixture.worktree.join("../../outside")),
        ("the root itself", fixture.roots.clone()),
        ("relative", PathBuf::from("worktrees/attempt-1")),
        ("empty", PathBuf::new()),
        ("missing", fixture.roots.join("missing")),
        ("a file", file),
        ("not a repository", plain),
        ("worktree of another repository", foreign),
        ("another repository", separate),
        ("repository metadata", fixture.project.join(".git")),
    ];
    refused.extend(impostors(&fixture));

    for (case, selected) in &refused {
        let extra = json!({"working_dir": selected, "status_only": true});
        let frames = fixture.run("work", "retry", &script, &extra);
        assert_eq!(frames.len(), 1, "{case}: {frames:?}");
        assert_eq!(frames[0]["code"], "policy_denied", "{case}: {frames:?}");
        let message = frames[0]["message"].as_str().unwrap();
        assert!(!message.contains(text(&fixture.base)), "{case}: {message}");
    }
    assert!(!marker.exists());
    let ping = fixture.request(&json!({"type": "ping"}));
    assert_eq!(ping["data"]["statistics"]["denied"], refused.len());
    assert_eq!(ping["data"]["statistics"]["accepted"], 0);

    // Refusals reserved nothing.
    let extra = json!({"working_dir": fixture.worktree});
    assert_eq!(exit_code(&fixture.run("work", "retry", &script, &extra)), 0);
    let again = fixture.run("work", "retry", &script, &extra);
    assert_eq!(again[0]["code"], "duplicate_operation", "{again:?}");
}

#[test]
fn a_plain_directory_cannot_borrow_an_enclosing_repository() {
    let fixture = Fixture::new();
    let script = "pwd -P";
    let inner = fixture.project.join("scratch");
    fs::create_dir_all(inner.join("plain")).unwrap();
    let mut profile = fixture.profile(script);
    profile["allowed_worktree_roots"] = json!([inner]);
    fixture.started("work", &profile);
    let extra = json!({"working_dir": inner.join("plain")});
    let frames = fixture.run("work", "plain", script, &extra);
    assert_eq!(frames[0]["code"], "policy_denied", "{frames:?}");
}

#[test]
fn worktree_selection_needs_allowed_roots() {
    let fixture = Fixture::new();
    let script = "pwd -P";
    let mut profile = fixture.profile(script);
    profile
        .as_object_mut()
        .unwrap()
        .remove("allowed_worktree_roots");
    fixture.started("work", &profile);
    let extra = json!({"working_dir": fixture.worktree});
    let frames = fixture.run("work", "denied", script, &extra);
    assert_eq!(frames[0]["code"], "policy_denied", "{frames:?}");
    assert_eq!(
        exit_code(&fixture.run("work", "project", script, &json!({}))),
        0
    );

    for (number, root) in [
        json!("worktrees"),
        json!("/"),
        json!(fixture.base.join("missing")),
        json!(fixture.project.join("tracked")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut profile = fixture.profile(script);
        profile["allowed_worktree_roots"] = json!([root]);
        let response = fixture.start(&format!("invalid-{number}"), &profile);
        assert_eq!(response["code"], "invalid_profile", "{root}: {response}");
    }
}

#[test]
fn an_unrelated_project_and_a_retargeted_root_are_refused() {
    let fixture = Fixture::new();
    let script = "pwd -P";
    let mut profile = fixture.profile(script);
    let plain = fixture.base.join("plain-project");
    fs::create_dir(&plain).unwrap();
    profile["project"] = json!(plain);
    fixture.started("plain", &profile);
    let extra = json!({"working_dir": fixture.worktree});
    let frames = fixture.run("plain", "plain", script, &extra);
    assert_eq!(frames[0]["code"], "policy_denied", "{frames:?}");

    // The root granted at session start is a place, not a name that may move.
    let granted = fixture.base.join("granted");
    fs::create_dir(&granted).unwrap();
    let mut profile = fixture.profile(script);
    profile["allowed_worktree_roots"] = json!([granted]);
    fixture.started("moved", &profile);
    fs::remove_dir(&granted).unwrap();
    symlink(&fixture.roots, &granted).unwrap();
    for selected in [granted.join("attempt-1"), fixture.worktree.clone()] {
        let extra = json!({"working_dir": selected});
        let frames = fixture.run("moved", "moved", script, &extra);
        assert_eq!(frames[0]["code"], "policy_denied", "{frames:?}");
    }
}

#[test]
fn a_worktree_that_changes_during_credential_lookup_does_not_run() {
    let fixture = Fixture::new();
    let marker = fixture.base.join("ran");
    let script = format!("echo ran > '{}'", text(&marker));
    // The provider runs after admission and before the command.
    let provider = fixture.base.join("fake-op");
    let link = fixture.project.join(".git/worktrees/attempt-1/gitdir");
    fs::write(
        &provider,
        format!(
            "#!/bin/sh\necho /nowhere/.git > '{}'\nprintf value\n",
            text(&link)
        ),
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let mut profile = fixture.profile(&script);
    profile["provider"] = json!("one_password");
    profile["op_path"] = json!(provider);
    profile["credentials"] = json!({"TOKEN": "op://fixture/item/field"});
    fixture.started("work", &profile);

    let extra = json!({"working_dir": fixture.worktree, "status_only": true});
    let frames = fixture.run("work", "moved", &script, &extra);
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0]["type"], "accepted");
    assert_eq!(frames[1]["code"], "policy_denied", "{frames:?}");
    assert!(!marker.exists());
}

// Opt-in only for hosts which cannot provide the backend, as in `sandbox.rs`.
fn sandbox_unavailable() -> bool {
    std::env::var_os("LATCHRUN_TEST_SANDBOX_UNAVAILABLE").is_some()
}

#[test]
fn a_sandboxed_worktree_is_readable_and_inherits_protected_paths() {
    if sandbox_unavailable() {
        return;
    }
    let fixture = Fixture::new();
    for checkout in [&fixture.project, &fixture.worktree] {
        fs::write(checkout.join(".env"), "protected-value").unwrap();
    }
    let sibling = fixture.roots.join("attempt-2");
    add_worktree(&fixture.project, &sibling);
    let script = format!(
        "pwd -P; cat tracked; echo; cat '{}/tracked'; echo; \
         cat .env 2>/dev/null; cat '{}/.env' 2>/dev/null; \
         cat '{}/tracked' 2>/dev/null && echo sibling-visible; \
         if (echo x > written) 2>/dev/null; then echo writable; else echo read-only; fi",
        text(&fixture.project),
        text(&fixture.project),
        text(&sibling),
    );
    let mut profile = fixture.profile(&script);
    profile["sandbox"] =
        json!({"enabled": true, "protected_paths": [fixture.project.join(".env")]});
    fixture.started("work", &profile);

    for (operation, input) in [("pipes", "null"), ("terminal", "tty")] {
        let extra = json!({"working_dir": fixture.worktree, "input": input});
        let frames = fixture.run("work", operation, &script, &extra);
        assert_eq!(exit_code(&frames), 0, "{frames:?}");
        assert_eq!(
            output(&frames).replace('\r', ""),
            format!(
                "{}\ntracked content\ntracked content\nread-only\n",
                text(&fixture.worktree)
            ),
            "{operation}"
        );
    }
    assert!(!fixture.worktree.join("written").exists());

    // Without a selection the sandbox is unchanged: the worktree stays hidden.
    let frames = fixture.run("work", "project", &script, &json!({}));
    assert!(!output(&frames).contains("sibling-visible"), "{frames:?}");
    assert!(output(&frames).starts_with(text(&fixture.project)));
}

#[test]
fn write_grants_apply_to_a_sandboxed_worktree() {
    if sandbox_unavailable() {
        return;
    }
    let fixture = Fixture::new();
    let script = "echo x > written && cat written";
    let mut profile = fixture.profile(script);
    profile["sandbox"] = json!({"enabled": true, "write_paths": [fixture.roots]});
    fixture.started("work", &profile);
    let extra = json!({"working_dir": fixture.worktree});
    let frames = fixture.run("work", "write", script, &extra);
    assert_eq!(output(&frames), "x\n", "{frames:?}");
    assert!(fixture.worktree.join("written").exists());
}

/// Apple's `/usr/bin/git` is a launcher that needs more than Seatbelt grants,
/// so Git inside the sandbox is exercised on Linux.
#[cfg(target_os = "linux")]
#[test]
fn git_works_in_a_sandboxed_worktree_and_commits_with_a_write_grant() {
    if sandbox_unavailable() {
        return;
    }
    let fixture = Fixture::new();
    let read = "git status --porcelain && git log --format=%s";
    let commit = "git -c user.name=t -c user.email=t@invalid commit --quiet --allow-empty -m next \
        && git log -1 --format=%s";
    let common = fixture.project.join(".git");
    for (name, script, writable, expected) in [
        ("read", read, json!([]), "initial\n"),
        ("denied", commit, json!([fixture.roots]), ""),
        ("commit", commit, json!([fixture.roots, common]), "next\n"),
    ] {
        let mut profile = fixture.profile(script);
        profile["sandbox"] = json!({"enabled": true, "write_paths": writable});
        fixture.started(name, &profile);
        let extra = json!({"working_dir": fixture.worktree});
        let frames = fixture.run(name, name, script, &extra);
        assert_eq!(exit_code(&frames) == 0, !expected.is_empty(), "{frames:?}");
        if !expected.is_empty() {
            assert_eq!(output(&frames), expected, "{name}");
        }
    }
}
