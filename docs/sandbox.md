# OS sandbox profiles

An enabled sandbox confines the approved command and its descendants. Provider lookup and the service run outside this boundary so credentials can be resolved before delivery. Exact command authorization still happens before execution. A backend failure denies execution; Latchrun never silently runs the command without its requested sandbox.

Add this object to a profile, substituting existing absolute paths:

```json
{
  "sandbox": {
    "enabled": true,
    "network": "deny",
    "read_paths": ["/absolute/shared-input"],
    "write_paths": ["/absolute/project/build"],
    "protected_paths": ["/absolute/project/.env"]
  }
}
```

The project is readable by default, with no project writes unless explicitly granted. `write_paths` also grant reads. OS executable/library roots are readable; other user data is inaccessible by default. Grant additional toolchain installations explicitly, for example `/opt/homebrew` on macOS. A sandbox does not automatically grant read access to an executable outside the default runtime roots: include its installation in `read_paths`. The service adds its runtime directory and file-provider credential files to the protected paths before starting the child, preventing a broad parent-directory grant from exposing its control socket or stored metadata.

The limits are 64 readable paths, 32 writable paths, and 128 protected paths, including automatically added entries. Paths must exist when the profile is validated; symlinks are canonicalized, `/` cannot be granted, and a protected path cannot contain the project root. Consequently a sandboxed project inside the service's runtime directory is rejected. Nonexistent output files should be created beneath an existing granted directory. A disabled sandbox cannot carry path grants or protected paths, preventing a profile from suggesting protection that is not enforced.

`network` defaults to `deny`. Denial includes host loopback TCP and filesystem Unix sockets, including sockets within granted directories. An SSH agent socket requires `network: "allow"`. That setting grants general network access, not host or port filtering. Remote authorization remains the responsibility of the credential and remote service. Do not grant directories containing privileged Unix sockets casually when allowing network access.

## Worktrees

A run can [select a worktree](../README.md#status-only-runs-and-worktrees) of the project's repository as its working directory. The sandbox then also makes that worktree and the repository's shared Git directory readable. The project stays readable. Other worktrees stay hidden unless something else grants them.

Selecting a worktree grants no writes. Only `write_paths` do, and they do not carry over from the project to the worktree. To let a command write to its worktree, list a directory that contains it, such as the worktree root. That grant covers every worktree below it. Git commands that change the repository, such as `git commit`, also need the shared Git directory (usually `<project>/.git`) in `write_paths`. A writable Git directory lets the command change hooks and configuration that later run outside the sandbox.

Protected paths inside the project's checkout also protect the same relative path in the selected worktree. For example, protecting `<project>/.env` also masks `<worktree>/.env` if it exists when the command starts. The shared Git directory contains metadata for every worktree, so files a tool keeps there are readable from any of them.

## macOS

Latchrun invokes the system `/usr/bin/sandbox-exec` with a generated Seatbelt profile. It starts from deny-default, grants process/runtime bootstrap operations and selected OS runtime reads, then adds project/path grants. Protected paths explicitly deny reading, writing, executable mapping, and outgoing Unix-socket connections, including through symlinks. Filesystem metadata outside readable roots can be inspected; file contents cannot. Network operations remain denied unless enabled.

The profile imports Apple's installed `dyld-support.sb` for OS-version-specific dynamic-loader bootstrap. It does not import `system.sb`, which would additionally grant system-agent IPC. Path strings are escaped as SBPL data; user paths cannot inject policy expressions. No profile contains secret values.

With `network: "allow"`, the profile also permits certificate trust evaluation through Apple's `trustd` service and reading the system CA files under `/etc/ssl`, matching the resolver and CA files the Linux backend mounts. Without them, HTTPS clients built on the Security framework, such as Go programs, and on LibreSSL, such as `/usr/bin/curl`, cannot verify servers.

### Keychain access

Tools such as `gws` and `gog` keep their login in the user's Keychain. The sandbox denies it by default, so these tools fail with a Keychain error such as `One or more parameters passed to a function were not valid. (-50)`. Opt in per profile:

```json
{
  "sandbox": {
    "enabled": true,
    "network": "allow",
    "keychain": true,
    "read_paths": ["/opt/homebrew/Cellar/gogcli", "/Users/example/Library/Application Support/gogcli"]
  }
}
```

`keychain` permits the Security framework's `com.apple.SecurityServer` and `com.apple.securityd.xpc` services and reads and writes under `~/Library/Keychains` of the current OS account. A granted command can then use any Keychain item that the Keychain's own access control lets it use outside Latchrun, and can add or change items, as the same tool can in your shell. Keychain prompts and access control remain the protection for individual items; Latchrun does not narrow them. Grant the tool's configuration directory as well, and make it writable when the tool refreshes stored tokens there. `inspect` reports the grant as `sandbox_keychain`. It requires an enabled sandbox on macOS; other platforms reject it rather than silently running without it.

Apple's installed `sandbox-exec(1)` manual marks the command **deprecated**. The installed Apple SBPL files also identify themselves as private interfaces subject to change. This backend is tested on the current host, but future macOS releases can remove or change it. Missing or rejected policies fail closed. Apple's supported sandbox model for packaged apps is [App Sandbox](https://developer.apple.com/documentation/xcode/configuring-the-macos-app-sandbox); it is not a drop-in mechanism for launching arbitrary CLI programs with per-session profiles.

## Linux

Install `bubblewrap` so `/usr/bin/bwrap` exists. The kernel and host policy must permit user, mount, PID, IPC, UTS, and network namespaces. Nested containers often disable the required namespace/mount operations. The backend supports Linux x86-64 and AArch64; network-denied execution on another architecture fails closed.

Latchrun builds a fresh mount namespace with read-only OS runtime roots, a private `/tmp`, a new `/proc` and `/dev`, and the explicit project/read/write mounts. `/etc/passwd` and `/etc/group` are generated with a single entry each for the current user and group, so tools such as `ssh` can look up their account; the host files are not mounted. The entry names the same home directory as `HOME` and `/bin/sh` as the shell. A `git_https` profile also receives a read-only copy of the running Latchrun executable at `/.latchrun/git-helper`. It drops capabilities, disables further user namespaces, and ties sandbox lifetime to its parent. Pipes use a new session; terminal commands retain their separately created synthetic controlling terminal. This uses the isolation primitives described by [bubblewrap's maintainers](https://github.com/containers/bubblewrap#sandboxing). Programs requiring their own nested user namespaces are intentionally incompatible. Older bubblewrap releases missing required flags fail closed.

Protected directories become empty, read-only mounts. Protected files become empty, read-only regular files. Consequently reads may see an empty object instead of returning permission denied; the original contents are unavailable and writes cannot alter the original. The masks are mounted after grants and cannot be removed by a child. A path excluded by the fresh filesystem is absent rather than permission denied.

Network denial combines a separate network namespace with a small seccomp filter denying `socket`, `socketpair`, and `io_uring_setup`. The filter validates the syscall architecture, rejects x32 syscall numbers, and survives descendant execution. This prevents filesystem Unix sockets from bypassing network namespace isolation. Filters are delivered through anonymous descriptors; no secret or temporary policy file is involved. See the [Linux kernel's seccomp documentation](https://docs.kernel.org/userspace-api/seccomp_filter.html) for inheritance and architecture checks. Other syscalls are not generally filtered; this is not a minimal-syscall sandbox.

Network-allowed execution shares the host network and includes `/etc/hosts`, `/etc/nsswitch.conf`, the file `/etc/resolv.conf` resolves to, and the certificate and TLS policy directories that exist among `/etc/ssl`, `/etc/ca-certificates`, `/etc/pki` and `/etc/crypto-policies`. `/etc/ssl/private` and `/etc/pki/tls/private` are replaced with empty directories unless a profile grants them. An explicitly selected SSH socket is mounted into the child. No other home or runtime directory is automatically mounted. The macOS `keychain` grant has no Linux equivalent; a profile setting it is rejected on Linux.

## Boundaries and tests

These are path-based policies, not data classification. Existing hardlink aliases or copies in readable locations remain readable. Do not place another copy of a protected secret in an allowed root. Same-user processes outside the sandbox are trusted and can modify profile inputs or race filesystem changes before launch; sandboxing an approved child does not isolate Latchrun from its own user. Avoid granting writable toolchain/runtime roots or broad trees that contain sensitive configuration.

Delivered credentials remain available to the command. A child can encode them into its output or allowed files; `network: "allow"` also permits exfiltration. Output redaction is a separate, exact-value safeguard. There is no domain allowlist, remote credential revocation, protection against kernel vulnerabilities, or whole-machine confinement of the calling AI agent.

`tests/sandbox.rs` exercises the public CLI with isolated fake files and local listeners. It verifies readable and writable roots, read-only project behavior, protected files/directories, symlink escape attempts, inherited restrictions, and TCP/Unix network allow and deny. It also verifies that granting a writable parent of the service runtime does not permit a connection back to the service socket. Normal tests require functioning enforcement. For a deliberate unavailable-backend check only, `LATCHRUN_TEST_SANDBOX_UNAVAILABLE=1` verifies refusal and no command side effect; required CI does not set it.

The Dagger Linux check installs bubblewrap and grants root capabilities only to the check execution so nested namespace tests can run. This capability is a property of the CI container, not the Latchrun service's normal requirements. Run this pipeline only with trusted checkout contents in a disposable container engine/VM: privileged container execution is not a security boundary against the engine host. Native macOS checks exercise Seatbelt directly. Routine validation uses no live vault or remote infrastructure.
