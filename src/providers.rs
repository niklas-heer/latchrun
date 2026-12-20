//! Providers return bounded in-memory values and never relay provider diagnostics.
use crate::{
    execution::{Supervisor, read_provider},
    protocol::{Failure, Profile, Provider},
};
use nix::unistd::getuid;
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};

pub const SECRET_LIMIT: usize = 65_536;
/// Matches the daemon's shared cache byte cap and fits safely inside the 1 MiB IPC frame
/// even after JSON byte-array encoding.
pub const INHERITED_SECRET_LIMIT: usize = 196_608;
pub type Credentials = BTreeMap<String, Vec<u8>>;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ResolvedEntry {
    pub env_name: String,
    pub reference: String,
    pub value: Vec<u8>,
}

pub fn failure() -> Failure {
    Failure::new(
        "provider_unavailable",
        "Credential resolution failed. Check the configured provider, unlock its store and sign in, then try again.",
    )
}

pub fn timeout_failure() -> Failure {
    Failure::new(
        "provider_timeout",
        "Credential provider timed out waiting for authorization. Unlock or approve the prompt and try again.",
    )
}

pub fn validate_values(credentials: &Credentials, limit: usize) -> Result<(), Failure> {
    let total = credentials
        .values()
        .fold(0_usize, |total, value| total.saturating_add(value.len()));
    if total > limit
        || credentials
            .values()
            .any(|value| value.is_empty() || value.len() > SECRET_LIMIT || value.contains(&0))
    {
        return Err(failure());
    }
    Ok(())
}

pub fn resolve_partial<F>(
    profile: &Profile,
    supervisor: &Supervisor,
    cached: Option<Credentials>,
    missing: &BTreeMap<String, String>,
    mut on_resolved: F,
) -> Result<Credentials, Failure>
where
    F: FnMut(&ResolvedEntry) -> Result<(), Failure>,
{
    let mut credentials = cached.unwrap_or_default();
    let limit = if profile.inherit_cache {
        INHERITED_SECRET_LIMIT
    } else {
        SECRET_LIMIT
    };
    validate_values(&credentials, limit)?;
    let mut by_reference: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    let mut resolved_total = 0_usize;
    let timeout = Duration::from_secs(profile.provider_timeout_secs());
    for (name, reference) in missing {
        if supervisor.cancelled() {
            return Err(Failure::new(
                "cancelled",
                "Command execution was cancelled.",
            ));
        }
        let (value, freshly_fetched) = if let Some(existing) = by_reference.get(reference.as_str())
        {
            (existing.clone(), false)
        } else {
            let value = match profile.provider {
                Provider::Fake => reference
                    .strip_prefix("fake://")
                    .map(|name| format!("latchrun-fake-{name}").into_bytes())
                    .ok_or_else(failure)?,
                Provider::OnePassword => read_provider(
                    profile.op_path.as_deref().ok_or_else(failure)?,
                    &["read", "--no-newline", reference],
                    supervisor,
                    timeout,
                )?,
                Provider::File => read_file(reference)?,
                Provider::PasswordStore => {
                    let entry = pass_entry(reference)?;
                    let value = read_provider(
                        profile.provider_path.as_deref().ok_or_else(failure)?,
                        &["show", entry],
                        supervisor,
                        timeout,
                    )?;
                    value
                        .split(|byte| *byte == b'\n')
                        .next()
                        .unwrap_or_default()
                        .to_vec()
                }
            };
            resolved_total = resolved_total.saturating_add(value.len());
            if value.is_empty() || value.contains(&0) || resolved_total > SECRET_LIMIT {
                return Err(failure());
            }
            by_reference.insert(reference.as_str(), value.clone());
            (value, true)
        };
        if freshly_fetched {
            let entry = ResolvedEntry {
                env_name: name.clone(),
                reference: reference.clone(),
                value: value.clone(),
            };
            on_resolved(&entry)?;
        }
        credentials.insert(name.clone(), value);
    }
    validate_values(&credentials, limit)?;
    Ok(credentials)
}

fn pass_entry(reference: &str) -> Result<&str, Failure> {
    let entry = reference.strip_prefix("pass://").ok_or_else(failure)?;
    if entry.is_empty()
        || entry.starts_with('-')
        || entry.contains(['\0', '\n', '\r'])
        || entry.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(failure());
    }
    Ok(entry)
}

fn read_file(reference: &str) -> Result<Vec<u8>, Failure> {
    let path = Path::new(reference.strip_prefix("file://").ok_or_else(failure)?);
    if !path.is_absolute() {
        return Err(failure());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| failure())?;
    let metadata = file.metadata().map_err(|_| failure())?;
    if !metadata.is_file()
        || metadata.uid() != getuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || metadata.len() > 65_536
    {
        return Err(failure());
    }
    let mut value = Vec::new();
    file.take(65_537)
        .read_to_end(&mut value)
        .map_err(|_| failure())?;
    if value.len() > SECRET_LIMIT {
        return Err(failure());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::pass_entry;
    #[test]
    fn password_store_rejects_options_and_traversal() {
        for reference in [
            "pass://",
            "pass://-option",
            "pass://../secret",
            "pass:///absolute",
            "pass://folder/../secret",
            "pass://folder//secret",
        ] {
            assert!(pass_entry(reference).is_err());
        }
        assert_eq!(
            pass_entry("pass://work/github.com").ok(),
            Some("work/github.com")
        );
    }
}
