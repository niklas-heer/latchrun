use std::{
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
    CommandScope, Failure, InputMode, MAX_FRAME, Origin, Profile, Request, Response, SessionGrant,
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
    let runtime = runtime
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/latchrun-{}", nix::unistd::getuid())));
    dispatch_cli(&runtime, &data, &args)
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

fn dispatch_cli(runtime: &Path, data: &Path, args: &[String]) -> Result<i32, Failure> {
    if let Some(result) = statistics_cli(runtime, data, args) {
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
            start_service(runtime, data)?;
            Ok(0)
        }
        ["service", "status"] => show(runtime, &Request::Ping {}),
        ["service", "stop"] => show(runtime, &Request::Shutdown {}),
        ["session", "start", name, "--profile", path, options @ ..] => {
            open_session(runtime, name, path, options, false)
        }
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
        ["session", "refresh", session] => show(
            runtime,
            &Request::Refresh {
                session: (*session).into(),
            },
        ),
        [
            "session",
            "resume",
            session,
            "--profile",
            path,
            options @ ..,
        ] => open_session(runtime, session, path, options, true),
        ["session", "status"] => show(runtime, &Request::Status { session: None }),
        ["session", "status" | "reconnect", session] => {
            validate_id(session)?;
            show(
                runtime,
                &Request::Status {
                    session: Some((*session).into()),
                },
            )
        }
        ["session", "stop", session] => {
            validate_id(session)?;
            show(
                runtime,
                &Request::Stop {
                    session: (*session).into(),
                },
            )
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

#[derive(Default)]
struct SessionOptions {
    unattended_seconds: Option<u64>,
    command_scope: CommandScope,
}

impl SessionOptions {
    fn parse(mut arguments: &[&str]) -> Result<Self, Failure> {
        let mut options = Self::default();
        loop {
            arguments = match arguments {
                [] => return Ok(options),
                ["--unattended", duration, rest @ ..] if options.unattended_seconds.is_none() => {
                    options.unattended_seconds = Some(parse_duration(duration)?);
                    rest
                }
                ["--allow", scope, rest @ ..] if options.command_scope == CommandScope::Exact => {
                    options.command_scope = match *scope {
                        "any-args" => CommandScope::AnyArgs,
                        "any-command" => CommandScope::AnyCommand,
                        _ => return Err(usage()),
                    };
                    rest
                }
                _ => return Err(usage()),
            };
        }
    }
}

/// Accepts one whole number with a unit, such as `90m` or `9h`, up to the 24-hour session limit.
fn parse_duration(value: &str) -> Result<u64, Failure> {
    let (digits, unit_seconds) = value
        .strip_suffix('s')
        .map(|digits| (digits, 1))
        .or_else(|| value.strip_suffix('m').map(|digits| (digits, 60)))
        .or_else(|| value.strip_suffix('h').map(|digits| (digits, 3600)))
        .ok_or_else(usage)?;
    digits
        .parse::<u64>()
        .ok()
        .and_then(|count| count.checked_mul(unit_seconds))
        .filter(|seconds| (1..=86400).contains(seconds))
        .ok_or_else(usage)
}

fn load_session_profile(path: &Path, options: &SessionOptions) -> Result<Profile, Failure> {
    let mut profile = load_profile(path)?;
    profile.grant = SessionGrant {
        unattended: options.unattended_seconds.is_some(),
        command_scope: options.command_scope,
    };
    if let Some(seconds) = options.unattended_seconds {
        profile.ttl_seconds = seconds;
        profile.cache_ttl_seconds = seconds;
    }
    profile.validate()?;
    Ok(profile)
}

fn open_session(
    runtime: &Path,
    name: &str,
    path: &str,
    options: &[&str],
    resume: bool,
) -> Result<i32, Failure> {
    validate_id(name)?;
    let options = SessionOptions::parse(options)?;
    let profile = load_session_profile(Path::new(path), &options)?;
    let query = if resume {
        Request::Resume {
            session: name.into(),
            profile,
        }
    } else {
        Request::Start {
            name: name.into(),
            profile,
        }
    };
    establish_session(runtime, name, &query, &options)
}

/// An unattended session resolves its credentials now, so any password-manager
/// prompt appears while the operator is present, and fails closed if that fails.
fn establish_session(
    runtime: &Path,
    session: &str,
    query: &Request,
    options: &SessionOptions,
) -> Result<i32, Failure> {
    if options.unattended_seconds.is_none() {
        return show(runtime, query);
    }
    match request(runtime, query)? {
        Response::Ok { .. } => (),
        Response::Error { code, message } => return Err(Failure { code, message }),
        _ => return Err(Failure::new("protocol", "Unexpected service response.")),
    }
    if let Err(error) = warm_credentials(runtime, session) {
        let _ = request(
            runtime,
            &Request::Stop {
                session: session.into(),
            },
        );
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

fn load_profile(path: &Path) -> Result<Profile, Failure> {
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
    let mut profile: Profile = serde_json::from_slice(&bytes).map_err(|_| {
        Failure::new(
            "invalid_profile",
            "Profile must be valid JSON with supported fields.",
        )
    })?;
    if profile.grant != SessionGrant::default() {
        return Err(Failure::new(
            "invalid_profile",
            "Unattended access and wider command scopes are set with session options, not in a profile.",
        ));
    }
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

fn start_service(runtime: &Path, data: &Path) -> Result<(), Failure> {
    prepare_runtime(runtime)?;
    if let Ok(Response::Ok { data: status }) = request(runtime, &Request::Ping {}) {
        // A service whose executable was upgraded in place keeps running the
        // old code, even when the version string did not change.
        if status.get("version").and_then(serde_json::Value::as_str)
            == Some(env!("CARGO_PKG_VERSION"))
            && status.get("binary_replaced") != Some(&serde_json::Value::Bool(true))
        {
            show(runtime, &Request::Ping {})?;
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
    let mut child = Command::new(env::current_exe()?)
        .args([
            "--runtime-dir",
            runtime.to_str().ok_or_else(usage)?,
            "--data-dir",
            data.to_str().ok_or_else(usage)?,
            "service",
            "serve",
        ])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if matches!(request(runtime, &Request::Ping {}), Ok(Response::Ok { .. })) {
            show(runtime, &Request::Ping {})?;
            return Ok(());
        }
        if child.try_wait()?.is_some() {
            return Err(Failure::new(
                "service_start",
                "Service failed to start; run service serve to inspect safe diagnostics.",
            ));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Failure::new("service_start", "Service startup timed out."));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn run(runtime: &Path, session: &str, arguments: &[&str]) -> Result<i32, Failure> {
    validate_id(session)?;
    let mut operation = None;
    let mut input = InputMode::Null;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index] {
            "--operation" => {
                index += 1;
                let id = arguments.get(index).ok_or_else(usage)?;
                validate_id(id)?;
                operation = Some((*id).to_owned());
            }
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
            status_only: false,
            working_dir: None,
        },
        Some(["--shell", script]) => Request::Shell {
            session: session.into(),
            operation: operation.clone(),
            script: (*script).into(),
            input,
        },
        _ => return Err(usage()),
    };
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
        "Latchrun — scoped credentials and persistent local work sessions.\n\n\
Usage: latchrun [--runtime-dir PATH] [--data-dir PATH] COMMAND\n\n\
  service start | serve | status | stop\n\
  session start NAME --profile FILE [SESSION OPTIONS]\n\
  session status [SESSION] | reconnect SESSION | stop SESSION\n\
  run SESSION [--operation ID] [--stdin | --tty] -- /absolute/executable [ARG ...]\n\
  run SESSION [--operation ID] [--stdin | --tty] --shell SCRIPT\n\
  session refresh SESSION | resume SESSION --profile FILE [SESSION OPTIONS]\n\
  dashboard serve [--port PORT]\n\
  agent serve\n\
  history prune --keep COUNT\n\
  stats [--days 1|7|30|90] | data path\n\
  activity record --id ID --agent NAME --tool NAME --duration-ms N --outcome success|error\n\
  inspect SESSION\n\
  events [SESSION]\n\
  --help | --version\n\n\
Session options for start and resume, for leaving agents to work without you:\n\
\x20\x20--unattended DURATION  Keep the session and credential cache for DURATION (90m, 9h, at most 24h)\n\
\x20                        and resolve credentials now, so any provider prompt appears immediately.\n\
\x20\x20--allow any-args       Allow any arguments to the profile's listed executables.\n\
\x20\x20--allow any-command    Allow any absolute executable, and give it the session's credentials.\n\n\
Profiles are JSON. Commands and arguments require an exact allowlist match.\n\
Runs default to null stdin; --stdin streams input and --tty allocates a terminal.\n\
Reconnect inspects status; it never replays commands or retained output.\n\
Sessions expire after 1 hour by default. Credential caching is explicit and bounded.\n\
Enable an OS sandbox explicitly in a profile to enforce filesystem/network policy.\n\
See README.md for profiles, recovery and the 1Password/SSH workflows."
    );
}
