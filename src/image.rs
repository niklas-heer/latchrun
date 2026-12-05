//! The running executable, which a package upgrade may replace on disk while a
//! service or guardian is still using it.
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// What to execute to start another process from this same executable. Linux
/// resolves `/proc/self/exe` to the running file even after it was replaced or
/// removed, when `current_exe` names a `... (deleted)` path that cannot run.
pub fn helper_executable() -> io::Result<PathBuf> {
    if cfg!(target_os = "linux") {
        Ok(PathBuf::from("/proc/self/exe"))
    } else {
        std::env::current_exe()
    }
}

/// Where this executable was installed, and which file was there when captured.
pub struct Installed {
    path: PathBuf,
    identity: Option<(u64, u64)>,
}

impl Installed {
    pub fn capture() -> io::Result<Self> {
        let path = std::env::current_exe()?;
        // Linux can identify the running file itself, closing the gap between
        // process start and this capture.
        let running = if cfg!(target_os = "linux") {
            Path::new("/proc/self/exe")
        } else {
            &path
        };
        let identity = identity(running);
        Ok(Self { path, identity })
    }

    /// The installed path while it still holds the running executable.
    pub fn path(&self) -> Option<&Path> {
        (!self.replaced()).then_some(&self.path)
    }

    pub fn replaced(&self) -> bool {
        self.identity.is_none() || identity(&self.path) != self.identity
    }
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

/// Executing `/proc/self/exe` names the process `exe`; restore the usual name so
/// process listings stay recognisable.
#[cfg(target_os = "linux")]
pub fn name_process() {
    let _ = nix::sys::prctl::set_name(c"latchrun");
}

#[cfg(not(target_os = "linux"))]
pub const fn name_process() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_or_removing_the_installed_file_is_detected() -> io::Result<()> {
        let directory = std::env::temp_dir().join(format!("latchrun-image-{}", std::process::id()));
        fs::create_dir(&directory)?;
        let path = directory.join("latchrun");
        fs::write(&path, "old")?;
        let installed = Installed {
            identity: identity(&path),
            path: path.clone(),
        };
        let unchanged = installed.replaced();
        let new = directory.join("new");
        fs::write(&new, "new")?;
        fs::rename(&new, &path)?;
        let replaced = installed.replaced();
        fs::remove_file(&path)?;
        let removed = installed.replaced();
        fs::remove_dir(&directory)?;
        assert!(!unchanged);
        assert!(replaced && removed);
        Ok(())
    }
}
