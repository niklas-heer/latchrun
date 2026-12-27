# Changelog

Generated from [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/).
See [the release policy](docs/releasing.md) for versioning and compatibility.

## [0.5.1](https://github.com/niklas-heer/latchrun/releases/tag/v0.5.1) - 2026-12-27

This release makes the prebuilt Linux binaries run on older systems. Commands and profiles work the same as in 0.5.0. After upgrading, run `latchrun service start`, or `latchrun service restart` to replace a service that still holds active sessions. Restarting ends those sessions.

### Fixes

- **release:** Support Linux systems from glibc 2.28, for example Debian 10, Ubuntu 20.04 or RHEL 8. The binaries needed glibc 2.39 before. ([b51ac03](https://github.com/niklas-heer/latchrun/commit/b51ac03))

## [0.5.0](https://github.com/niklas-heer/latchrun/releases/tag/v0.5.0) - 2026-12-20

This release turns Latchrun's credential cache into a shared in-memory secrets cache across sessions with lifetimes up to 30 days, adds idempotent session and cache commands, and exposes shared-cache controls in MCP and the dashboard. Existing profiles and CLI commands remain compatible. After upgrading, run `latchrun service start` (or `latchrun service restart` when ready to replace a daemon that still holds active sessions).

### Features

- **cache:** Share cached secrets in daemon memory by `(provider, reference)` for up to 30 days (`s`, `m`, `h`, `d`, `w` duration units), lifting the 15-minute attended cache cap. New sessions and topics reuse already-cached secrets and query providers only for missing or expired ones. ([b532679](https://github.com/niklas-heer/latchrun/commit/b532679))
- **cli:** Add idempotent `session up`, `session extend`, `session reload`, `session ready`, `session list`, `cache status|list|extend|clear`, and `profile check FILE [-- CMD]`. Support `--cwd` and `--status-only` on `run`, bare executable lookup on the session `PATH`, and `systemd-run --user --unit=latchrun` startup for the default Linux runtime. ([b532679](https://github.com/niklas-heer/latchrun/commit/b532679), [3f3035f](https://github.com/niklas-heer/latchrun/commit/3f3035f))
- **profiles:** Allow profile defaults (`command_scope`, `warm_on_start`, `inherit_cache`, `extra_path`, `provider_timeout_seconds`), per-rule `args_prefix`, `any_args`, and on-demand `credentials` subsets, and specific `invalid_profile` validation messages. Raise default provider timeout from 30s to 120s with a distinct `provider_timeout` error code and separate provider resolution from command execution timeouts. ([b532679](https://github.com/niklas-heer/latchrun/commit/b532679), [3f3035f](https://github.com/niklas-heer/latchrun/commit/3f3035f))
- **concurrency:** Coordinate concurrent cold provider lookups with daemon-wide singleflight deduplication, per-entry streaming, per-key invalidation, profile revisions, and non-shortening renewals (`warm`, `session extend`, and `cache extend`). ([3f3035f](https://github.com/niklas-heer/latchrun/commit/3f3035f), [7f7bf40](https://github.com/niklas-heer/latchrun/commit/7f7bf40))
- **mcp & dashboard:** Add `latchrun_cache_status`, `latchrun_cache_extend`, `latchrun_extend`, and optional `working_dir` on `latchrun_run` in MCP, plus a Shared Secrets Cache panel and `/api/cache`, `/api/cache/extend`, `/api/cache/clear`, and `/api/session/extend` routes in the local dashboard. ([3f3035f](https://github.com/niklas-heer/latchrun/commit/3f3035f))
- **upgrades:** Keep an active daemon alive on `service start` (including pre-0.5 daemons) until explicit `service restart`. ([b532679](https://github.com/niklas-heer/latchrun/commit/b532679), [3f3035f](https://github.com/niklas-heer/latchrun/commit/3f3035f))

### Tests

- **cache:** Cover singleflight wake-up, targeted in-flight clears, mid-warm cache invalidation, ad-hoc warming, non-shortening extensions, legacy daemon upgrade safety, MCP cache tools, and dashboard cache routes. ([b532679](https://github.com/niklas-heer/latchrun/commit/b532679), [3f3035f](https://github.com/niklas-heer/latchrun/commit/3f3035f), [7f7bf40](https://github.com/niklas-heer/latchrun/commit/7f7bf40), [05d2cdd](https://github.com/niklas-heer/latchrun/commit/05d2cdd))

## [0.4.5](https://github.com/niklas-heer/latchrun/releases/tag/v0.4.5) - 2026-12-17

This release changes a setting of the project website. The `latchrun` program works the same as in 0.4.4, so you can skip this upgrade. If you do upgrade, run `latchrun service start` to replace the old service. Restarting it ends its active sessions.

### Maintenance

- **website:** Allow [nheer.io](https://nheer.io), the author's site, to show the Latchrun website inside a frame for its project previews. Other sites still cannot embed it. ([4e2a1cf](https://github.com/niklas-heer/latchrun/commit/4e2a1cf))

## [0.4.4](https://github.com/niklas-heer/latchrun/releases/tag/v0.4.4) - 2026-12-16

This release adds an interactive demo to the project website. The `latchrun` program works the same as in 0.4.3, so you can skip this upgrade. If you do upgrade, run `latchrun service start` to replace the old service. Restarting it ends its active sessions.

### Features

- **website:** Add a [demo session](https://latchrun.nheer.io/#demo) that runs entirely in the browser with a made-up credential. It shows which commands a profile approves or rejects, and the README now links to it. ([bde947d](https://github.com/niklas-heer/latchrun/commit/bde947d))

## [0.4.3](https://github.com/niklas-heer/latchrun/releases/tag/v0.4.3) - 2026-12-16

This release updates one dependency to fix security advisories. Existing CLI commands, MCP tools, and profile files remain compatible. After upgrading, run `latchrun service start` to replace the old service. Restarting it ends its active sessions.

### Fixes

- **deps:** Update serde_json to 1.0.157. Older versions could skip JSON validation when deserializing a `RawValue` from a `Map` (RUSTSEC-2026-0649), overflow the stack while parsing crafted input into a `Value` (RUSTSEC-2026-0650), and produce an error message that is not valid UTF-8 for a boolean map key (RUSTSEC-2026-0659). ([afd4ec6](https://github.com/niklas-heer/latchrun/commit/afd4ec6))

### Build and delivery

- **nix:** Update the pinned nixpkgs to a December 2026 revision. The Nix package keeps using the bundled SQLite. ([27040f4](https://github.com/niklas-heer/latchrun/commit/27040f4))
- **release:** Install Fish from its official release when building for Intel macOS, because Homebrew no longer provides Intel packages. ([460bdf9](https://github.com/niklas-heer/latchrun/commit/460bdf9))

## 0.4.2 - 2026-12-16

Tagged but never published, because its Intel macOS build timed out. Use 0.4.3, which contains the same changes.

## [0.4.1](https://github.com/niklas-heer/latchrun/releases/tag/v0.4.1) - 2026-12-06

This release updates two dependencies to fix security advisories. Existing CLI commands, MCP tools, and profile files remain compatible. After upgrading, run `latchrun service start` to replace the old service. Restarting it ends its active sessions.

### Fixes

- **deps:** Update rusqlite to 0.41.1, which bundles SQLite 3.54.1. Older bundled SQLite could disclose uninitialized page-cache memory through a crafted WAL file (GHSA-72w2-rjgg-q729). Update rustix to 1.1.6, which no longer marks unwritten bytes as initialized when its xattr functions get a zero-length buffer (GHSA-jh2m-fhpj-3vr7, RUSTSEC-2026-0486). ([acbe72c](https://github.com/niklas-heer/latchrun/commit/acbe72c))

## [0.4.0](https://github.com/niklas-heer/latchrun/releases/tag/v0.4.0) - 2026-12-06

This release adds two socket-level execution options for orchestrators and multi-worktree runners. Existing CLI commands, MCP tools, and profile files remain compatible. After upgrading, run `latchrun service start` to replace the old service. Restarting it ends its active sessions.

### Features

- **run:** Add an optional `status_only` flag on `Request::Run`. When set to `true`, Latchrun drains and discards child stdout and stderr inside its own worker and sends only `accepted` and `finished` (or `error`) frames over the Unix socket so secret values never enter the caller's process memory. ([6db9528](https://github.com/niklas-heer/latchrun/commit/6db9528))
- **run:** Add an optional `working_dir` field on `Request::Run` and `allowed_worktree_roots` on session profiles. Latchrun verifies that `working_dir` and its Git worktree top level stay strictly inside an allowed root, share the project's Git common directory, and are registered by that repository before executing the command there (and masks protected paths inside the worktree under Linux sandboxing). ([9dd12d0](https://github.com/niklas-heer/latchrun/commit/9dd12d0))

## [0.3.2](https://github.com/niklas-heer/latchrun/releases/tag/v0.3.2) - 2026-12-05

This release fixes session lifetimes on machines that sleep, two problems in the Linux sandbox, and two smaller issues with upgrades and configuration. After upgrading, run `latchrun service start` to replace the old service. Restarting it ends its sessions.

### Fixes

- **session:** Time asleep now counts toward session and credential cache lifetimes. Before, a sleeping laptop could keep a session or cached credential alive past its reported `expires_at`. A command still running in a session that expired during sleep is cancelled on wake. Command timeouts still count only time awake. ([72511fb](https://github.com/niklas-heer/latchrun/commit/72511fb))
- **sandbox:** HTTPS clients in a Linux sandbox with network access can now verify servers on Arch and other distributions. Latchrun now mounts the system certificate and TLS policy directories and the file that `/etc/resolv.conf` points to. Private key directories stay hidden unless a profile grants them. ([9fe509b](https://github.com/niklas-heer/latchrun/commit/9fe509b))
- **sandbox:** `ssh` now works inside the Linux sandbox. Latchrun generates `/etc/passwd` and `/etc/group` with only the current user and group, and never mounts the host files. ([faa047e](https://github.com/niklas-heer/latchrun/commit/faa047e))
- **service:** On Linux, a running service keeps running commands after a package upgrade replaces its executable. `service status` then reports `binary_replaced`, and `service start` restarts the service. ([8331025](https://github.com/niklas-heer/latchrun/commit/8331025))
- **cli:** An empty `XDG_CONFIG_HOME` is now treated as unset. Help and version output no longer look up the data directory. ([0722f5a](https://github.com/niklas-heer/latchrun/commit/0722f5a))

### Documentation

- Added install instructions for Arch Linux and Omarchy through the signed `[nheer]` pacman repository (`x86_64`). ([256f7dc](https://github.com/niklas-heer/latchrun/commit/256f7dc))

## [0.3.1](https://github.com/niklas-heer/latchrun/releases/tag/v0.3.1) — 2026-11-09

The v0.3.0 tag was never released because its packaging check failed; this is the first release with these changes.

### Features

- **session:** Grant unattended access through explicit options ([34a0a4d](https://github.com/niklas-heer/latchrun/commit/34a0a4db52c9119b72e061bd7013c4feff0625c5))

## [0.2.0](https://github.com/niklas-heer/latchrun/releases/tag/v0.2.0) - 2026-11-09

### Features

- **sandbox:** Opt in to macOS Keychain access with `sandbox.keychain`, so tools that keep their login in the Keychain, such as `gog` and `gws`, work inside the sandbox ([9539309](https://github.com/niklas-heer/latchrun/commit/9539309bc86a07ef3cb83abd9edd932e88435c0e)).
- **sandbox:** With `network: "allow"` on macOS, permit certificate trust evaluation and the system CA files so Go and LibreSSL HTTPS clients can verify servers ([9539309](https://github.com/niklas-heer/latchrun/commit/9539309bc86a07ef3cb83abd9edd932e88435c0e)).

### Fixes

- List `USER` and `LOGNAME` as fixed variables in `inspect` ([63d2c4a](https://github.com/niklas-heer/latchrun/commit/63d2c4a)).

### Maintenance

- Add tasks that clean up build output ([4664992](https://github.com/niklas-heer/latchrun/commit/4664992)).

## [0.1.3](https://github.com/niklas-heer/latchrun/releases/tag/v0.1.3) - 2026-09-24

### Fixes

- Provide the OS account identity to approved commands for keyring compatibility.
- Reserve fixed `USER` and `LOGNAME` environment variables from profile overrides.

## [0.1.2](https://github.com/niklas-heer/latchrun/releases/tag/v0.1.2) — 2026-09-24

### Documentation

- Describe fixed child home ([7c986ec](https://github.com/niklas-heer/latchrun/commit/7c986ec08abe263976756c3498ace423ac142bc9))

### Fixes

- Provide home to approved commands ([9f09688](https://github.com/niklas-heer/latchrun/commit/9f09688d0e2b02788492f1b035aa2a6f9d088a64))
- Restart stale latchrun services ([3c034c4](https://github.com/niklas-heer/latchrun/commit/3c034c4a36dbfb315a656e98b86f35e6acbbcb3c))
## [0.1.1](https://github.com/niklas-heer/latchrun/releases/tag/v0.1.1) — 2026-09-23

### Fixes

- Provide the OS account's HOME to approved commands ([3615151](https://github.com/niklas-heer/latchrun/commit/361515184ade867f3083b9a370c6a31562a71540))

### Maintenance

- **decisions:** Migrate decision records to the vrdx format ([7370233](https://github.com/niklas-heer/latchrun/commit/737023346efafcd5e495843733c4ec2694b01e4f))
- Format home environment setup ([2230ecb](https://github.com/niklas-heer/latchrun/commit/2230ecbbcb9c11c81d8e225ec01698c7404b1691))
- Format home regression test ([631cb60](https://github.com/niklas-heer/latchrun/commit/631cb6059be91b086fe84fcc9a65096fdb75e5f2))

### Verification

- Cover approved command home ([e87a6c8](https://github.com/niklas-heer/latchrun/commit/e87a6c8a879d0b62f45165678b6e8f60ad844611))
- Derive home from the OS user ([b9cc6ad](https://github.com/niklas-heer/latchrun/commit/b9cc6ad9f6243af453b6230b826fbf9ca7df9272))
## [0.1.0](https://github.com/niklas-heer/latchrun/releases/tag/v0.1.0) — 2026-09-19

### Build and delivery

- Add native release packaging and Homebrew distribution ([4f062e6](https://github.com/niklas-heer/latchrun/commit/4f062e6f8dbd10f1d8908157caeefc7f28e15fb6))

### Documentation

- License Latchrun under MIT and record publication review ([fff6f47](https://github.com/niklas-heer/latchrun/commit/fff6f477cb12a322c1aa8679d37ed99871f54096))

### Features

- Implement scoped credential sessions and supervised execution ([1776c32](https://github.com/niklas-heer/latchrun/commit/1776c329b9fbf84d474f231b74e3b09162aea4b2))
- Complete protected sessions and local agent interfaces ([cc65dd8](https://github.com/niklas-heer/latchrun/commit/cc65dd84781b4e51be46bd778952a95df073b7ca))
- Add durable SQLite analytics and dashboard trends ([128c77a](https://github.com/niklas-heer/latchrun/commit/128c77a3bcf6a63e3cf6e698976d73a563f493ab))

### Maintenance

- Scaffold Latchrun and document build plan ([c4bc21f](https://github.com/niklas-heer/latchrun/commit/c4bc21f55f998ee5f48d745a2b211a5599f41ced))

### Verification

- Verify shell compatibility and measure CLI latency ([d264b4e](https://github.com/niklas-heer/latchrun/commit/d264b4e41b342b4cc4b17a5473342088950df781))
- Cover Intel Homebrew shell libraries and macOS CI ([3a19089](https://github.com/niklas-heer/latchrun/commit/3a19089aff8ac616684e4fa12063f4e8571b7862))
