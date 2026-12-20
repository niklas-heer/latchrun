<p align="center">
  <img src="docs/assets/latchrun-icon.svg" alt="Latchrun icon: a latch framing a play arrow" width="104" height="104">
</p>

<h1 align="center">Latchrun</h1>
<p align="center"><strong>Scoped credentials. Persistent sessions. Controlled execution.</strong></p>
<p align="center">
  <a href="https://latchrun.nheer.io/#demo">Try the interactive demo</a> ·
  <a href="#install">Install</a> ·
  <a href="#try-it-without-a-vault">Quick start</a> ·
  <a href="docs/dashboard.md">Dashboard</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

Give an approved command the credentials it needs, then see what happened. Latchrun is a local Rust service for people and agents working on macOS and Linux. Create a scoped session, run exact approved commands, and reconnect without accidentally repeating an operation.

- **Keep credentials scoped.** Resolve from 1Password, password-store or an existing private file; optionally reuse them in a short-lived memory cache.
- **Work in your terminal.** Use Bash, Zsh or Fish, stream stdin, or allocate an interactive terminal. Git SSH and HTTPS workflows are supported.
- **Inspect the work.** Use the local dashboard, CLI or MCP adapter for session state, outcomes, latency, cache reuse and reported agent activity.
- **Recover deliberately.** Durable operation IDs prevent replay after connection loss or restart. Optional OS sandboxing restricts filesystem and network access.

**v0.1.0 is an early release.** The current [build brief](BUILD_BRIEF.md) is implemented and tested; the CLI, profile and integration APIs may change before 1.0. See the [changelog](CHANGELOG.md) and [release policy](docs/releasing.md).

## Install

```sh
brew install niklas-heer/tap/latchrun
latchrun --version
```

Homebrew installs a prebuilt binary for macOS 15+ (Apple Silicon or Intel) and Linux with glibc 2.39+ (ARM64 or x86_64); no Rust toolchain is needed. You can also download archives and checksums from [GitHub Releases](https://github.com/niklas-heer/latchrun/releases). See [release platform requirements](docs/releasing.md#build-and-publish) for details.

On Arch Linux or [Omarchy](https://omarchy.org), set up the signed `[nheer]` pacman repository once. The script asks for `sudo`:

```sh
curl -fsSL https://raw.githubusercontent.com/niklas-heer/arch-repo/main/scripts/install-repo.sh | bash
```

Then install the package:

```sh
omarchy pkg add latchrun    # Omarchy
sudo pacman -S latchrun     # Arch Linux
```

The packages and the repository database are GPG-signed (`x86_64`). See [niklas-heer/arch-repo](https://github.com/niklas-heer/arch-repo) for manual setup and key fingerprint verification.

With [Nix](https://nixos.org) flakes on Linux or Apple Silicon macOS, build and install the latest `main` from source:

```sh
nix profile add github:niklas-heer/latchrun
```

For a source build, clone this repository and follow [Development and CI](#development-and-ci). Credential providers and sandbox backends are optional dependencies: install the tools for the workflows you enable. Latchrun does not start a service at login.

## Try it without a vault

Download the public fake profile, then start a session:

```sh
curl --fail --location --output latchrun-demo.json \
  https://raw.githubusercontent.com/niklas-heer/latchrun/v0.1.0/examples/fake.json
latchrun service start
latchrun session start demo --profile latchrun-demo.json
latchrun run demo --operation demo-1 -- /usr/bin/printenv TEST_SECRET
latchrun session reconnect demo
latchrun inspect demo
latchrun dashboard serve
```

The command receives the public fake credential `latchrun-fake-demo`; its output is `[REDACTED]`. Open the private URL printed by `dashboard serve` to explore sessions and analytics. That command runs in the foreground; press Ctrl-C to close the dashboard, then clean up:

```sh
latchrun session stop demo
latchrun service stop
```

From a source checkout, use `examples/fake.json` directly and replace `latchrun` with `./target/release/latchrun` if it is not on PATH. Address sessions by name or their returned random ID. Every deliberate execution needs a new operation ID: reusing `demo-1` is rejected, including after service restart. Omitting `--operation` generates an ID and prints it on stderr before submission.

## Compatibility and measured latency

Bash, Zsh and Fish are tested as both caller shells and explicitly configured child shells, including stdin, exit status, PTYs and sandboxed execution:

| Platform tested | Bash | Zsh | Fish |
| --- | --- | --- | --- |
| macOS arm64 | 3.2.57 | 5.9 | 4.9.3 |
| Linux arm64, Dagger | 5.2.37 | 5.9 | 4.0.2 |

These are verified versions, not a certification of every shell or startup configuration. See [shell compatibility](docs/shells.md) for the required CI matrix and limits.

On an Apple M4 Mac, the release benchmark measured **53.5 ms median added latency** for a warm service running a command without credentials, with normal journal and analytics persistence. That is one host and 100 paired measurements, not a universal latency promise. Provider lookup, unlocking, sandboxing and workload can add time. See the [full baseline and reproducible benchmark](docs/latency.md).

## Safety and scope

The OS user and profile authors remain trusted. Exact command matching controls which command may run; an approved program, shell, hook or configuration can still perform arbitrary behavior. A command receiving a credential can disclose it. Optional sandboxing restricts its filesystem and network access, and exact-value output redaction is a safeguard with documented limits.

Latchrun does not confine every process or agent running as your user, revoke remote credentials, or automatically observe unrelated tools. See the [sandbox guide](docs/sandbox.md), [implementation contract](docs/decisions/2026-09-19_192325581_full-runtime-and-integrations.md) and [analytics scope](docs/analytics.md).

## Service and local storage

`service start` starts a background service (using a transient `systemd-run --user` unit on Linux when using the default runtime so it survives shell exits); `service serve` runs it in the foreground. `service status` reports health, active sessions, cached secrets, and counts. When the binary was replaced on disk (`binary_replaced: true`), `service start` keeps an active daemon alive if it has active sessions or cached secrets so upgrades do not wipe cached credentials; run `service restart` (or `service start --restart`) when ready to cut over. The default runtime is `/tmp/latchrun-<uid>`; select another with `--runtime-dir PATH` before the command, or `LATCHRUN_RUNTIME_DIR`. Use an absolute path no longer than 80 bytes whose parent exists. An existing runtime directory must be owned by you, mode `0700`, and not a symlink. The socket and metadata journal are owner-only. The runtime contains the lock, socket, `history.json`, and transient journal files during atomic writes. Durable usage analytics live separately in `analytics.sqlite3`; see [data paths and retention](docs/analytics.md#storage-and-lifecycle). Keep the runtime between restarts to retain operation-ID protection; `/tmp` can be cleared by the OS.

## Profiles and command policy

Profiles are JSON snapshots loaded at session creation, resume, reload, or `session up`. Validate a profile locally with `latchrun profile check FILE`. Editing the file does not alter an active session until you run `session reload` or `session up`. Unknown fields are rejected with specific validation errors. [examples/fake.json](examples/fake.json) is immediately runnable:

```json
{
  "project": "/tmp",
  "purpose": "Check credential delivery with a fake value",
  "ttl_seconds": 3600,
  "timeout_seconds": 300,
  "provider": "fake",
  "credentials": {"TEST_SECRET": "fake://demo"},
  "commands": [{"executable": "/usr/bin/printenv", "args": ["TEST_SECRET"]}]
}
```

An executable must be an existing absolute executable. By default, each rule matches its canonical executable and exact `args`; a rule can instead set `"args_prefix": [...]` or `"any_args": true`, and can optionally set `"credentials": ["VAR"]` to resolve only a subset of session credentials on demand for that command. A profile can also set top-level defaults: `"command_scope": "exact" | "any_args" | "any_command"` (`commands` may be empty when `any_command`), `"warm_on_start": true`, `"inherit_cache": true`, `"provider_timeout_seconds": 120` (1–600), and `"extra_path": ["/path/to/shims"]` (prepended before `/usr/bin:/bin`). The working directory is the canonical project directory, unless a socket client [selects an admitted worktree](#status-only-runs-and-worktrees). Executable contents, scripts, hooks and configuration are not pinned; approve their behavior as well as their names.

Children receive `HOME`, `USER` and `LOGNAME` from the current OS account, `PATH` (`extra_path` followed by `/usr/bin:/bin`), `LANG=C`, the profile's explicit non-secret `environment`, resolved credentials, and an optional approved `ssh_auth_sock`. The account values come from the account database, never from the caller's environment; they are fixed by Latchrun, cannot be declared by a profile, and are absent when the account has no entry. `inspect` lists them as fixed variables. The home path does not grant additional filesystem access under the optional sandbox. `expose_environment` selects only declared non-secret values to show in inspection and the dashboard; it cannot expose credential values. Environment names use uppercase ASCII letters, digits and underscores. Loader, shell-control and internal control names are reserved, and secret/non-secret declarations cannot overlap. Do not put real secrets in profiles, arguments, names, paths or operation IDs.

Session TTL defaults to 3600 seconds and accepts **1 second to 30 days** (`2592000` seconds, or `1w`, `7d`, `30d` in CLI flags); operation timeout defaults to 300 seconds (1–86400). Stop and expiry deny new execution and terminate active commands, while keeping unexpired secrets in the daemon's shared cache until their cache TTL expires or you clear them. `session extend NAME --for 1w` extends an active session and its cached secrets without re-prompting. `session reload NAME --profile FILE` updates an active session in place while preserving cached secrets. `session refresh NAME` removes that session's declared credential references from the shared daemon cache. Other sessions that use the same references fetch them again on their next command too; entries the session only inherited stay cached.

## Providers and shared secret cache

Each profile chooses one provider for its declared credentials:

| Provider | Reference and configuration | Behavior |
| --- | --- | --- |
| `fake` | `fake://demo` | Returns the public test value `latchrun-fake-demo`. |
| `one_password` | `op://vault/item/field`, explicit absolute `op_path` | Uses official `op read --no-newline`; unlock/sign in through the official CLI/app. |
| `file` | `file:///absolute/path` | Reads an existing same-user regular file, with no symlink or group/other permissions; preserves all bytes, including a trailing newline. |
| `password_store` | `pass://entry`, explicit absolute `provider_path` to `pass` | Runs `pass show entry`; uses only the first line and discards notes. Traversal, absolute entries and option-like entries are rejected. |

The 1Password adapter follows the official [read command](https://www.1password.dev/cli/reference/commands/read). External providers receive a minimal environment with HOME from the OS account; ambient `OP_*` tokens and parent-shell configuration are not inherited. Provider stdout is private and bounded, stderr is discarded, and failures return `provider_timeout` or `provider_unavailable`. Each external reference defaults to a **120-second** timeout (configurable via `provider_timeout_seconds`, 1–600). Empty values, NUL bytes and total credentials above 64 KiB per resolution are rejected. The file provider reads operator-managed files; Latchrun does not create a credential store.

`cache_ttl_seconds` defaults to **0** in raw profile JSON, meaning a fresh lookup for every operation. Set `1` up to `ttl_seconds` (up to **30 days**) — or pass `--for 1w` / `--unattended 1w` — to store resolved secrets in the **daemon-wide in-memory cache**, keyed by `(provider, reference)`:

- **Partial on-demand resolution:** When any session warms or runs a command, Latchrun reuses every secret already cached in the daemon and queries the provider **only for missing or expired references**.
- **New topics & shared cache:** Set `"inherit_cache": true` (or `--inherit-cache`, the default for ad-hoc `session up` without a profile) to provide all currently cached daemon secrets to a new topic while querying providers only for newly added secrets.
- **Inspect & extend:** Use `latchrun cache status` (or `cache list`) to inspect cached references and expiry without revealing values, `latchrun cache extend --for 1w` to keep them warm without re-authenticating, and `latchrun cache clear [REFERENCE_OR_ENV]` to evict one or all secrets.
- **RAM only:** Cached values live strictly in daemon memory across sleep/wake cycles. They are never journaled or returned by inspection, and a service stop or OS reboot clears them. Core dumps are disabled for the service, guardians and their children; memory zeroization and protection from OS swap are not promised.

Latchrun does not keep provider authorization alive or detect password-manager lock for cached/already delivered values. Provider lock and rotation affect fresh lookups according to provider policy. Stopping a child does not revoke its credential at the remote service.

## Frictionless sessions and unattended work

Use `session up` to ensure a session is running in one idempotent command (it auto-starts the service, starts/resumes/reloads the session, and preserves already-cached secrets):

```sh
# With a project profile (kept for a week, warmed once):
latchrun session up leitstand --profile .latchrun/local.json --for 1w --warm

# Ad-hoc topic session (inherits all cached secrets, queries only NEW_KEY on demand):
latchrun session up new-topic --for 1w --secret NEW_KEY=op://Private/Item/field

# Extend later without re-authenticating:
latchrun session extend leitstand --for 1w
latchrun cache extend --for 1w
```

`session start`, `session resume`, `session reload`, and `session up` accept these options (durations support `s`, `m`, `h`, `d`, `w` up to `30d`):

| Option | Effect |
| --- | --- |
| `--for DURATION` | Sets the session and its cache lifetime to `DURATION` (`90m`, `9h`, `7d`, `1w`, up to `30d`) with lazy resolution on demand. |
| `--unattended DURATION` | Sets lifetime and resolves missing credentials immediately before returning (failing closed if resolution fails). |
| `--warm` | Resolves any missing credentials now, reusing already-cached secrets. |
| `--allow SCOPE` | Sets command scope: `exact`, `any-args`, or `any-command`. |
| `--inherit-cache` | Injects all secrets already cached in the daemon (default for ad-hoc `session up` without `--profile`). |
| `--secret NAME=REF` | Adds a credential (`op://`, `pass://`, `file://`, `fake://`) in `session up`. |

`latchrun session list` aliases `session status`. `latchrun session stop NAME` ends a session at any time, and `latchrun cache clear` wipes cached secrets immediately.

Understand the tradeoff: resolved credentials stay in daemon memory for the configured duration across sleep/wake, and locking your password manager does not remove them until expiry, `cache clear`, `session refresh`, or a service restart/reboot. `--allow any-command` makes an agent's judgment and the credentials' remote scope the only limits unless an OS sandbox is enabled.

Keep in mind:

- Time asleep counts toward session and cache lifetimes (`CLOCK_BOOTTIME` / `CLOCK_MONOTONIC`), so a `1w` or `30d` lifetime lets you sleep and wake up without re-authenticating.
- SSH signatures through `ssh_auth_sock` are not cached and follow the SSH agent's own approval policy.
- `timeout_seconds` still limits each command, so raise it in the profile for long builds.
- `session refresh` (including the `latchrun_refresh` agent tool and the dashboard's Refresh access button) removes that session's declared references from the shared cache, so every session that shares them fetches again; entries it only inherited stay cached. `cache clear` clears one or all cached secrets.
- A full OS reboot or `service restart` clears daemon memory.

## Interactive input and shells

Default stdin is null. `--stdin` streams input through a bounded pipe; `--tty` allocates a terminal, forwards resize events, and restores the caller's terminal settings on exit. TTY execution merges stdout/stderr and requires a client terminal. Normal runs stream them separately. Exit codes and `128 + signal` propagate; INT, TERM and HUP are forwarded. Cancellation escalates from TERM to KILL after a short grace period.

A profile can configure `shell: {"executable":"/bin/sh","args":["-c"]}`. `--shell SCRIPT` appends SCRIPT as one argument and applies the same exact command rules. Configuring a shell does not authorize arbitrary scripts.

The runnable [interactive example](examples/fake-interactive.json) demonstrates a 60-second fake cache, an exposed non-secret variable, pipe input and an explicitly approved shell:

```sh
latchrun session start interactive --profile examples/fake-interactive.json
printf 'hello\n' | latchrun run interactive --stdin -- /bin/cat
latchrun run interactive --shell 'printf "%s\n" "$APP_MODE" "$TEST_SECRET"'
latchrun run interactive --tty --shell 'printf "Name: "; read name; printf "hello %s\n" "$name"'
latchrun session refresh interactive
latchrun session stop interactive
```

Bash, Zsh and Fish are covered as caller shells and configured child shells, including pipe input, exit status, PTY and sandbox execution. See [shell compatibility and the required CI matrix](docs/shells.md) for tested versions and limits.

Exact known secret values are redacted across read boundaries, including terminal newline conversion. Encoded or partial secrets, values split between stdout and stderr, and other credentials discovered by a child are outside that safeguard. No command output is retained in history.

## Status-only runs and worktrees

Tools that coordinate agents can talk to the service socket directly. A `run` request accepts two optional fields. The CLI and the MCP adapter do not set them.

```json
{"type": "run", "session": "work", "operation": "op-1",
 "argv": ["/usr/bin/make", "test"], "input": "null", "origin": "mcp",
 "status_only": true,
 "working_dir": "/home/example/worktrees/attempt-1"}
```

**`status_only`** discards the command's output inside Latchrun. The service replies with `accepted` and then `finished` with the exit code, or with `error`. It never sends an `output` frame, so the caller never receives anything the command printed, including a secret in a transformed form that redaction would miss. Latchrun still reads the pipes to the end, so the command behaves as in any other run.

**`working_dir`** runs the command in another worktree of the project's Git repository. The operator must first list the directories that may contain such worktrees in the profile:

```json
{"allowed_worktree_roots": ["/home/example/worktrees"]}
```

Roots must exist when the session starts, and must keep existing while it runs. A profile can list up to 16, and `/` is not allowed. Latchrun admits a `working_dir` only if all of these hold:

- The profile lists at least one root.
- The path is absolute and names an existing directory. After resolving symlinks, it is strictly inside a root.
- The worktree that contains it also starts strictly inside that root.
- `git rev-parse --git-common-dir` gives the same directory there as in the profile's `project`.
- The repository itself records the worktree, as `git worktree add` does. A hand-written `.git` file is not enough.

A refused request fails with `policy_denied`, runs nothing and does not use up the operation ID. Latchrun checks again just before it starts the command, after any credential prompt. Command rules, credentials and timeouts are those of the session. The worktree's files are whatever its owner put there, so approving a command such as `make` means trusting every admitted worktree. This needs Git 2.31 or newer in `/usr/bin`, `/bin`, `/usr/local/bin`, `/opt/homebrew/bin` or `/run/current-system/sw/bin`. For how the sandbox treats a worktree, see [the sandbox guide](docs/sandbox.md#worktrees).

A service older than these fields rejects a request that uses them with `invalid_request` and runs nothing.

## Sandbox and workflow recipes

Set `sandbox.enabled` to opt into OS enforcement. The project is readable by default; declare writable directories, additional readable installations and protected paths. Network defaults to deny, including host loopback and filesystem Unix sockets. `network: "allow"` grants general network access, not a host allowlist. A missing or incompatible backend fails closed.

macOS uses Apple's deprecated `/usr/bin/sandbox-exec`; Linux uses `/usr/bin/bwrap`, namespaces and a network-denial seccomp filter. Platform behavior and host requirements differ. Read [the sandbox guide](docs/sandbox.md) before adapting [examples/fake-sandbox.json](examples/fake-sandbox.json). Runtime control files, the analytics data directory and file-provider credential files are automatically protected. Providers run outside the command sandbox. Same-user processes outside it, readable hardlink aliases/copies, and remote credential authority remain outside its protection.

- **Git SSH:** adapt [examples/git-ssh.json](examples/git-ssh.json) with the project, executable, repository and existing [1Password SSH-agent socket](https://www.1password.dev/ssh/agent). Latchrun supplies the socket without extracting private keys. The child can use the identities that agent permits; this is not a per-key capability. A sandboxed SSH workflow needs network allow.
- **Git HTTPS:** adapt [examples/git-https.json](examples/git-https.json). `git_https` selects an exact HTTPS host, username and declared `token_env`. A built-in helper supplies the token over Git's private credential pipe; it resets inherited helpers, disables interactive Git prompts, and performs no credential-store writes. Matching is host-scoped, not repository-scoped. The token must be a nonempty UTF-8 single line. `GIT_*` profile variables are disallowed with this integration. Git hooks/configuration remain trusted.
- **Existing CLI logins:** tools you already signed in to, such as the [Google Workspace CLI](https://github.com/googleworkspace/cli) (`gws`) or [gogcli](https://github.com/openclaw/gogcli) (`gog`), keep using their own stored login. Without the sandbox they find their configuration through `HOME` and their Keychain items through `USER`, exactly as in your shell; `gws`, for example, names its Keychain entry after `USER` and would otherwise create a new key and lose its saved credentials. Approve the tool's native binary, not a script launcher: the npm `gws` launcher needs `node`, which the fixed `PATH` does not provide. Under the macOS sandbox, set `sandbox.keychain` and `network: "allow"`, and grant the tool's installation and configuration directories; see [Keychain access](docs/sandbox.md#keychain-access).
- **Object storage:** adapt [examples/homelab-s3.json](examples/homelab-s3.json) for a read-only S3-compatible account and an absolute AWS CLI executable. The approved command reads only its declared access-key variables. Apply remote bucket permissions independently of local command policy.

Except for the fake examples, these are templates with fictional references and paths. Install optional tools yourself and adapt paths to verified installations. Automated tests use fake credentials and executable fixtures; real provider or network checks require separately authorized targets.

## Recovery, history and inspection

A client disconnect does not stop an accepted operation. Execution continues under its deadlines, and output is discarded after the connection fails. `session reconnect SESSION` inspects status and outcomes; it never replays output or a command. Treat a lost response as uncertain, then inspect status and reconcile any remote effect before choosing a new operation ID.

Operation IDs are durably reserved before launch. The owner-only journal stores bounded session/operation metadata and used-ID tombstones, never profiles, provider references, credentials, caches, environment values, argv or output. Unsafe, corrupt or inconsistent journals and persistence failures fail closed. After service restart, previously active sessions are `interrupted`, and unfinished operations are `unknown`. Completed outcomes and all reserved IDs remain known. Reactivation requires an explicit profile:

```sh
latchrun session resume demo --profile examples/fake.json
latchrun session reconnect demo
latchrun history prune --keep 100
```

Resume applies a new validated profile and TTL to an inactive session, preserves its identity/history, and executes nothing. Shared cache entries that are still valid stay in place, so a resumed session reuses them without prompting; use `session refresh` or `cache clear` when you want fresh lookups. Pruning removes older finalized operation details and empty inactive sessions but preserves used-ID tombstones. A retained session name cannot be reused until its old session is pruned. Deleting the journal/runtime loses deduplication protection; never use deletion as an automatic recovery or retry procedure.

Limits are 128 retained sessions, 1024 operation details, 65536 reserved operation IDs, 512 events, 32 active operations and 64 connected service clients. Capacity exhaustion denies new work. Prune completed details when needed; ID tombstones remain bounded and are never silently evicted.

Independent guardians observe service control-pipe closure and clean up ordinary descendants, including terminal job groups. Killing a guardian itself can orphan its command and remove deadline enforcement. A hostile unsandboxed child can escape process groups/sessions; process cleanup is not a sandbox. Such uncertain outcomes require explicit reconciliation and possibly OS cleanup.

`inspect` reports environment declarations, provenance, expiry and explicitly exposed non-secret values without fetching credentials. Status/events omit project paths, purpose, commands, arguments, references and output. Names and IDs are visible metadata. Durable analytics cover mediated commands, automatically observed MCP calls and explicitly reported external tool activity. They do not automatically observe all tools on the machine.

## Durable analytics

`latchrun stats [--days 1|7|30|90]` reports command outcomes, latency percentiles, cache hit rates, time buckets and agent/tool usage. The default window is seven days. Analytics survive service restart and `history prune` in a private SQLite database; no command arguments, output, credentials or references are recorded. `latchrun data path` shows its location.

The default data directory is `$XDG_CONFIG_HOME/latchrun` or the OS account's `~/.config/latchrun`. Use `--data-dir PATH` or `LATCHRUN_DATA_DIR` to override it. An explicit runtime also becomes the data directory unless overridden, keeping test/custom runtimes isolated. Rows are retained indefinitely; historical activity absent from the journal cannot be reconstructed. Each data directory permits one active daemon; concurrent services need separate data directories. After an upgrade, `service start` replaces an older daemon only when it has no active sessions or cached secrets; otherwise it keeps that daemon running so cached credentials survive. Run `service restart` when you are ready to cut over. See [upgrade and recovery details](docs/analytics.md#upgrading-a-running-service).

The MCP adapter records advertised tool calls automatically. Other integrations can report non-sensitive metadata through `activity record --id ID --agent NAME --tool NAME --duration-ms N --outcome success|error`. Identical reports deduplicate; changed payloads under an existing ID fail. External reports are self-reported, not independently observed behavior. See [analytics definitions, storage and reporting](docs/analytics.md).

## Dashboard and agent integration

Run `latchrun dashboard serve` and open the private startup URL. The loopback-only dashboard shows historical outcome charts, latency percentiles, cache reuse and reported agent activity alongside live sessions, events, environment provenance and the shared secrets cache (names, providers, references and expiry, never values). Authenticated controls stop, refresh or extend a session and extend or clear the shared cache. Its ephemeral URL capability authorizes those controls; do not share it or expose the listener through a proxy. See [dashboard usage and browser authorization](docs/dashboard.md).

Run `latchrun agent serve` as a stdio MCP server for an agent. It implements MCP 2025-11-25 tools for status, events, inspection, analytics, stop, refresh, session and cache extension, cache status, and exact execution (optionally in an admitted worktree) in operator-created sessions. It does not create profiles/sessions, expose credentials, or support interactive input. See [agent setup and retry rules](docs/agent-integration.md).

The private socket and dashboard capability protect against other ordinary users or unauthorized browser origins. Neither isolates hostile processes running as the service user. There is no remote service, automatic command replay, automatic startup at login, or whole-machine confinement of the calling agent.

## Development and CI

Install [mise](https://mise.jdx.dev/getting-started.html), then:

```sh
mise trust
mise install
mise run check
mise run build
./target/release/latchrun --help
```

Stable Rust 1.97.1, rustfmt, Clippy, Rust Analyzer and rust-src are pinned; Cargo.lock is tracked. Production code forbids unsafe Rust. Serde handles typed bounded IPC, nix handles safe Unix interfaces, signal-hook forwards signals, portable-pty/terminal_size support terminals, and rusqlite with bundled SQLite stores durable usage metadata. Use `mise run fmt` to format and `mise run test` for fake-only CLI, lifecycle, recovery, provider, terminal, dashboard, agent and sandbox tests. Native sandbox tests need a functioning OS backend; install bubblewrap on Linux.

`mise run bench` measures release-build CLI overhead against direct execution with fake providers, caching, persistence and the native sandbox. See [latency methodology and measured baseline](docs/latency.md). Dashboard command durations are not a measurement of added CLI overhead.

`mise run ci` runs Linux checks through Dagger 0.21.9 and its Dang SDK. Start a compatible container engine first; Colima with Docker is supported on macOS. The Linux check installs bubblewrap and enables container root capabilities for nested sandbox tests: use a trusted checkout and disposable engine/VM. This CI capability is not required by the normal service. See [sandbox test requirements](docs/sandbox.md#boundaries-and-tests).

GitHub Actions retains native macOS and Linux Dagger coverage for formatting, compilation, Clippy, tests, release build and help output. CI needs no vault credentials or Dagger Cloud token. Actions are pinned to commits. Keep Rust pins aligned in Cargo.toml, rust-toolchain.toml and mise.toml; keep Dagger aligned in mise.toml, dagger.json and the workflow. Extend the explicit Dagger build-context allowlist when adding compile-time inputs.

Read [AGENTS.md](AGENTS.md). Never put real secrets in fixtures, output or tracked files. Disposable experiments belong in ignored `scratch/`.

## Releases and contributions

Releases use Semantic Versioning and a [maintained changelog](CHANGELOG.md). During the `0.x` series, minor releases may change public interfaces; review the notes before upgrading. Commit messages follow Conventional Commits, such as `feat: add a provider` or `fix: preserve terminal exit status`. See [release and compatibility policy](docs/releasing.md) for the tagging and publication process.

## License

[MIT](LICENSE). Binary archives also include [dependency license notices](THIRD_PARTY_LICENSES.txt). See the initial [publication review](docs/publication-review.md) and [publication decision](docs/decisions/2026-09-19_192325569_public-repository-and-mit-license.md).
