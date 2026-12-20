#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn adapter(input: Vec<u8>) -> Output {
    let runtime = PathBuf::from(format!(
        "/tmp/lr-agent-protocol-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_latchrun"))
        .arg("--runtime-dir")
        .arg(&runtime)
        .args(["agent", "serve"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // Drain both result streams while writing requests, including an oversized one.
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap();
    fs::remove_dir_all(runtime).unwrap();
    output
}

fn frame(request: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(request).unwrap();
    bytes.push(b'\n');
    bytes
}

fn responses(output: &Output) -> Vec<Value> {
    output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

#[test]
fn rejected_oversized_frame_cannot_process_a_valid_request_suffix() {
    let mut input = frame(&json!({"jsonrpc":"2.0","id":1,"method":"initialize"}));
    // The newline only appears AFTER the apparent ping: this is one invalid frame.
    input.extend(vec![b'x'; 1_048_577]);
    input.extend(frame(&json!({"jsonrpc":"2.0","id":2,"method":"ping"})));
    input.extend(frame(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"latchrun_stop","arguments":{"session":"not-authorized"}}})));
    let output = adapter(input);
    assert!(!output.status.success());
    let replies = responses(&output);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(replies[1]["error"]["code"], -32700);
    assert!(replies[1]["id"].is_null());
}

#[test]
fn malformed_json_closes_the_adapter_without_echoing_input() {
    let mut input = b"{sensitive-malformed-input}\n".to_vec();
    input.extend(frame(&json!({"jsonrpc":"2.0","id":2,"method":"ping"})));
    let output = adapter(input);
    assert!(!output.status.success());
    let replies = responses(&output);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("sensitive-malformed-input"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("sensitive-malformed-input"));
}

#[test]
fn invalid_ids_are_rejected_without_echoing_embedded_data() {
    let mut input = Vec::new();
    for id in [
        json!({"private":"sensitive-invalid-id"}),
        json!(["sensitive-invalid-id"]),
        json!(true),
        Value::Null,
        json!(1.5),
    ] {
        input.extend(frame(&json!({"jsonrpc":"2.0","id":id,"method":"ping"})));
    }
    input.extend(frame(&json!(["sensitive-invalid-envelope"])));
    input.extend(frame(
        &json!({"jsonrpc":"2.0","id":"valid-id","method":"ping"}),
    ));
    input.extend(frame(&json!({"jsonrpc":"2.0","id":17,"method":"ping"})));
    let output = adapter(input);
    assert!(output.status.success());
    let replies = responses(&output);
    assert_eq!(replies.len(), 8);
    for reply in &replies[..6] {
        assert_eq!(reply["error"]["code"], -32600);
        assert!(reply["id"].is_null());
    }
    assert_eq!(replies[6]["id"], "valid-id");
    assert_eq!(replies[7]["id"], 17);
    assert_eq!(replies[7]["result"], json!({}));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("sensitive-invalid"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("sensitive-invalid"));
}

fn tool_calls(calls: &[Value]) -> Vec<u8> {
    let mut input = frame(&json!({"jsonrpc":"2.0","id":0,"method":"initialize"}));
    input.extend(frame(
        &json!({"jsonrpc":"2.0","id":"list","method":"tools/list"}),
    ));
    for (index, call) in calls.iter().enumerate() {
        input.extend(frame(
            &json!({"jsonrpc":"2.0","id":index + 1,"method":"tools/call","params":call}),
        ));
    }
    input
}

fn advertised(replies: &[Value], name: &str) -> Value {
    replies[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("tool {name} is not advertised"))
}

#[test]
fn cache_and_lifetime_tools_are_advertised_with_bounded_schemas() {
    let output = adapter(tool_calls(&[]));
    assert!(output.status.success());
    let replies = responses(&output);
    let status = advertised(&replies, "latchrun_cache_status");
    assert_eq!(status["annotations"]["readOnlyHint"], true);
    assert!(status["inputSchema"].get("required").is_none());
    let extend_cache = advertised(&replies, "latchrun_cache_extend");
    assert_eq!(extend_cache["annotations"]["readOnlyHint"], false);
    assert_eq!(
        extend_cache["inputSchema"]["required"],
        json!(["ttl_seconds"])
    );
    let ttl = &extend_cache["inputSchema"]["properties"]["ttl_seconds"];
    assert_eq!(ttl["minimum"], 1);
    assert_eq!(ttl["maximum"], 2_592_000);
    let extend = advertised(&replies, "latchrun_extend");
    assert_eq!(
        extend["inputSchema"]["required"],
        json!(["session", "ttl_seconds"])
    );
    assert_eq!(
        extend["inputSchema"]["properties"]["ttl_seconds"]["maximum"],
        2_592_000
    );
    let run = advertised(&replies, "latchrun_run");
    assert_eq!(
        run["inputSchema"]["properties"]["working_dir"]["type"],
        "string"
    );
    assert!(
        !run["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("working_dir"))
    );
    assert!(
        run["description"]
            .as_str()
            .unwrap()
            .contains("bare name resolved on the session PATH")
    );
    let refresh = advertised(&replies, "latchrun_refresh");
    let description = refresh["description"].as_str().unwrap();
    assert!(description.contains("shared daemon cache"));
    assert!(description.contains("inherited"));
}

#[test]
fn cache_and_lifetime_tools_reject_invalid_arguments_before_contacting_the_service() {
    let calls = [
        (
            json!({"name":"latchrun_cache_extend","arguments":{"ttl_seconds":0}}),
            "invalid_duration",
        ),
        (
            json!({"name":"latchrun_cache_extend","arguments":{"ttl_seconds":2_592_001}}),
            "invalid_duration",
        ),
        (
            json!({"name":"latchrun_cache_extend","arguments":{"ttl_seconds":"604800"}}),
            "invalid_duration",
        ),
        (
            json!({"name":"latchrun_cache_extend","arguments":{}}),
            "invalid_duration",
        ),
        (
            json!({"name":"latchrun_extend","arguments":{"session":"work","ttl_seconds":-1}}),
            "invalid_duration",
        ),
        (
            json!({"name":"latchrun_extend","arguments":{"ttl_seconds":60}}),
            "invalid_tool",
        ),
        (
            json!({"name":"latchrun_extend","arguments":{"session":"work","ttl_seconds":60,"extra":true}}),
            "invalid_tool",
        ),
        (
            json!({"name":"latchrun_cache_status","arguments":{"session":"work"}}),
            "invalid_tool",
        ),
        (
            json!({"name":"latchrun_run","arguments":{"session":"work","operation":"op-1","argv":["true"],"working_dir":"relative/path"}}),
            "invalid_working_dir",
        ),
        (
            json!({"name":"latchrun_run","arguments":{"session":"work","operation":"op-2","argv":["true"],"working_dir":7}}),
            "invalid_working_dir",
        ),
    ];
    let requests: Vec<Value> = calls.iter().map(|(call, _)| call.clone()).collect();
    let output = adapter(tool_calls(&requests));
    assert!(output.status.success());
    let replies = responses(&output);
    assert_eq!(replies.len(), calls.len() + 2);
    for ((_, code), reply) in calls.iter().zip(&replies[2..]) {
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with(&format!("{code}:")),
            "unexpected error {text}"
        );
    }
}

struct Service {
    runtime: PathBuf,
    child: Child,
}

impl Service {
    fn start() -> Self {
        let runtime = PathBuf::from(format!(
            "/tmp/lr-agent-cache-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let child = Self::command(&runtime)
            .args(["service", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let service = Self { runtime, child };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !service.cli(&["service", "status"]).status.success() {
            assert!(Instant::now() < deadline, "service readiness timed out");
            thread::sleep(Duration::from_millis(10));
        }
        service
    }

    fn command(runtime: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_latchrun"));
        command.env_clear().arg("--runtime-dir").arg(runtime);
        command
    }

    fn cli(&self, args: &[&str]) -> Output {
        Self::command(&self.runtime).args(args).output().unwrap()
    }

    fn adapter(&self, calls: &[Value]) -> Vec<Value> {
        let mut child = Self::command(&self.runtime)
            .args(["agent", "serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&tool_calls(calls)).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(!text.contains("latchrun-fake-agent-cache"));
        assert!(!text.contains("fake://agent-cache"));
        responses(&output).split_off(2)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.cli(&["service", "stop"]);
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.runtime);
    }
}

fn structured(reply: &Value) -> &Value {
    assert_eq!(reply["result"]["isError"], false, "tool call failed");
    &reply["result"]["structuredContent"]
}

#[test]
fn mcp_inspects_extends_and_runs_against_the_shared_cache_without_values() {
    let service = Service::start();
    let profile = service.runtime.join("cached.json");
    fs::write(&profile, json!({"project":service.runtime,"purpose":"agent cache fixture","provider":"fake","ttl_seconds":3600,"cache_ttl_seconds":3600,"credentials":{"TOKEN":"fake://agent-cache"},"commands":[{"executable":"/usr/bin/printenv","args":["TOKEN"]}]}).to_string()).unwrap();
    let started = service.cli(&[
        "session",
        "start",
        "work",
        "--profile",
        profile.to_str().unwrap(),
    ]);
    assert!(started.status.success());
    let replies = service.adapter(&[
        json!({"name":"latchrun_cache_status","arguments":{}}),
        json!({"name":"latchrun_run","arguments":{"session":"work","operation":"cache-op","argv":["/usr/bin/printenv","TOKEN"]}}),
        json!({"name":"latchrun_cache_status","arguments":{}}),
        json!({"name":"latchrun_cache_extend","arguments":{"ttl_seconds":604_800}}),
        json!({"name":"latchrun_extend","arguments":{"session":"work","ttl_seconds":604_800}}),
        json!({"name":"latchrun_extend","arguments":{"session":"missing","ttl_seconds":60}}),
    ]);
    assert_eq!(replies.len(), 6);
    assert_eq!(structured(&replies[0])["count"], 0);
    assert_eq!(structured(&replies[1])["exit_code"], 0);
    let cached = structured(&replies[2]);
    assert_eq!(cached["count"], 1);
    assert_eq!(cached["secrets"][0]["env_name"], "TOKEN");
    assert!(cached["secrets"][0].get("value").is_none());
    assert!(cached["secrets"][0].get("reference").is_none());
    let extended = structured(&replies[3]);
    assert_eq!(extended["status"], "extended");
    assert_eq!(extended["count"], 1);
    assert_eq!(extended["ttl_seconds"], 604_800);
    structured(&replies[4]);
    assert_eq!(replies[5]["result"]["isError"], true);
    let status = service.cli(&["cache", "status"]);
    assert!(status.status.success());
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(status["secrets"][0]["remaining_seconds"].as_u64().unwrap() > 3600);
}
