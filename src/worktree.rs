//! Admission of a caller-selected working directory: a worktree of the session
//! project's repository, below a root the profile allows.
use std::{
    ffi::OsString,
    fs,
    io::Read,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::protocol::{Failure, Profile};

/// Fixed locations only: the service never searches an ambient `PATH`.
const GIT: [&str; 5] = [
    "/usr/bin/git",
    "/bin/git",
    "/usr/local/bin/git",
    "/opt/homebrew/bin/git",
    "/run/current-system/sw/bin/git",
];
/// Callers wait only a few seconds for acceptance, so a stuck Git must not.
const GIT_TIMEOUT: Duration = Duration::from_secs(4);
const GIT_OUTPUT_LIMIT: u64 = 16_384;

/// An admitted working directory. Every path is canonical.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    /// Where the command runs.
    pub directory: PathBuf,
    /// Top level of the worktree containing `directory`.
    pub root: PathBuf,
    /// Git directory the worktree shares with the session project.
    pub common_dir: PathBuf,
    /// Top level of the project's own checkout; `None` for a bare repository.
    pub project_root: Option<PathBuf>,
}

fn denied(message: &str) -> Failure {
    Failure::new("policy_denied", message)
}

fn not_a_worktree() -> Failure {
    denied("Working directory is not a registered worktree of the session project's repository.")
}

/// Check a requested working directory against the profile. Only Git metadata
/// is read; nothing in the directory is executed.
pub fn admit(profile: &Profile, requested: &Path) -> Result<Workspace, Failure> {
    if profile.allowed_worktree_roots.is_empty() {
        return Err(denied(
            "This session's profile allows no worktree roots, so a working directory cannot be selected.",
        ));
    }
    let directory = canonical_directory(requested).ok_or_else(|| {
        denied("Working directory must be an existing directory given as an absolute path.")
    })?;
    // The profile's roots were canonicalized when the session began. They are not
    // resolved again, so replacing a root with a symlink cannot move the grant.
    let allowed = profile
        .allowed_worktree_roots
        .iter()
        .find(|root| below(&directory, root))
        .ok_or_else(|| denied("Working directory is not inside an allowed worktree root."))?;
    let git = git_executable()?;
    let [project_common] = rev_parse(git, &profile.project, ["--git-common-dir"])
        .ok_or_else(|| denied("The session project is not a Git repository."))?;
    let [common_dir, git_dir, root] = rev_parse(
        git,
        &directory,
        ["--git-common-dir", "--absolute-git-dir", "--show-toplevel"],
    )
    .ok_or_else(not_a_worktree)?;
    let project_common = canonical_directory(&project_common).ok_or_else(not_a_worktree)?;
    let common_dir = canonical_directory(&common_dir).ok_or_else(not_a_worktree)?;
    let git_dir = canonical_directory(&git_dir).ok_or_else(not_a_worktree)?;
    let root = canonical_directory(&root).ok_or_else(not_a_worktree)?;
    // A plain directory below a root can belong to a repository further up.
    if common_dir != project_common
        || !directory.starts_with(&root)
        || !below(&root, allowed)
        || !registered(&root, &git_dir, &common_dir)
    {
        return Err(not_a_worktree());
    }
    let project_root = rev_parse(git, &profile.project, ["--show-toplevel"])
        .and_then(|[path]| canonical_directory(&path));
    Ok(Workspace {
        directory,
        root,
        common_dir,
        project_root,
    })
}

impl Workspace {
    /// Repeat admission just before execution, which may follow a long wait for
    /// a credential provider.
    pub fn verify(&self, profile: &Profile) -> Result<(), Failure> {
        if admit(profile, &self.directory)? == *self {
            Ok(())
        } else {
            Err(denied("Working directory changed after it was admitted."))
        }
    }
}

/// Whether `path` is strictly inside `root`.
fn below(path: &Path, root: &Path) -> bool {
    path != root && path.starts_with(root)
}

fn canonical_directory(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let path = fs::canonicalize(path).ok()?;
    path.is_dir().then_some(path)
}

/// The repository must know this worktree. Anyone able to create a directory can
/// write a `.git` file naming another repository; only the repository's own
/// metadata can name the directory in return.
fn registered(root: &Path, git_dir: &Path, common_dir: &Path) -> bool {
    let dot_git = root.join(".git");
    let Ok(metadata) = fs::symlink_metadata(&dot_git) else {
        return false;
    };
    if git_dir == common_dir {
        // The repository's main checkout.
        return metadata.is_dir() && fs::canonicalize(dot_git).is_ok_and(|path| path == common_dir);
    }
    if !metadata.is_file() || git_dir.parent() != Some(common_dir.join("worktrees").as_path()) {
        return false;
    }
    let mut bytes = Vec::new();
    let read = fs::File::open(git_dir.join("gitdir"))
        .and_then(|file| file.take(GIT_OUTPUT_LIMIT).read_to_end(&mut bytes));
    if read.is_err() {
        return false;
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    // Git may record the link relative to the metadata directory.
    let link = git_dir.join(PathBuf::from(OsString::from_vec(bytes)));
    link.file_name() == Some(".git".as_ref())
        && link
            .parent()
            .and_then(|parent| fs::canonicalize(parent).ok())
            .is_some_and(|parent| parent == root)
}

fn git_executable() -> Result<&'static Path, Failure> {
    GIT.iter()
        .map(Path::new)
        .find(|path| path.is_file())
        .ok_or_else(|| denied("Git is unavailable, so the working directory cannot be verified."))
}

/// One absolute path per query, or `None` if Git fails, stalls or answers in
/// any other shape.
fn rev_parse<const N: usize>(
    git: &Path,
    directory: &Path,
    queries: [&str; N],
) -> Option<[PathBuf; N]> {
    let mut child = Command::new(git)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(directory)
        .args(["rev-parse", "--path-format=absolute"])
        .args(queries)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + GIT_TIMEOUT;
    // A few paths fit the pipe buffer, so Git can exit before they are read.
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
            _ => break None,
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    if !status.success() {
        return None;
    }
    let mut bytes = Vec::new();
    child
        .stdout
        .take()?
        .take(GIT_OUTPUT_LIMIT)
        .read_to_end(&mut bytes)
        .ok()?;
    let lines = bytes.strip_suffix(b"\n")?;
    let paths: Vec<PathBuf> = lines
        .split(|byte| *byte == b'\n')
        .map(|line| PathBuf::from(std::ffi::OsStr::from_bytes(line)))
        .collect();
    paths.try_into().ok()
}
