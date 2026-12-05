mod agent;
mod analytics;
mod client;
mod clock;
mod dashboard;
mod execution;
mod git_credentials;
mod image;
mod journal;
mod protocol;
mod providers;
mod sandbox;
mod service;
mod terminal;
mod worktree;

use std::{env, process::ExitCode};

fn main() -> ExitCode {
    let helper = env::args_os().nth(1);
    let result = match helper.as_ref().and_then(|arg| arg.to_str()) {
        Some("__worker") => {
            image::name_process();
            execution::worker_main().map(|()| 0)
        }
        Some("__ptyexec") => {
            image::name_process();
            execution::pty_exec_main().map(|()| 0)
        }
        Some("__git_credential") => {
            image::name_process();
            git_credentials::helper().map(|()| 0)
        }
        _ => client::main_cli(),
    };
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("latchrun: {error}");
            ExitCode::from(if error.code == "usage" { 2 } else { 1 })
        }
    }
}
