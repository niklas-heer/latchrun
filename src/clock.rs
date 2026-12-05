//! Elapsed time for session and cache lifetimes. Unlike `std::time::Instant`,
//! it keeps counting while the machine sleeps.
use std::time::Duration;

use nix::time::{ClockId, clock_gettime};

#[cfg(any(target_os = "linux", target_os = "android"))]
const SUSPEND_AWARE: ClockId = ClockId::CLOCK_BOOTTIME;
/// Darwin's monotonic clock, unlike its uptime clock, advances during sleep.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SUSPEND_AWARE: ClockId = ClockId::CLOCK_MONOTONIC;

#[derive(Clone, Copy)]
pub struct Moment(Option<Duration>);

impl Moment {
    pub fn now() -> Self {
        Self(clock_gettime(SUSPEND_AWARE).ok().map(Duration::from))
    }

    /// An unreadable clock counts as unlimited elapsed time, so lifetimes end
    /// rather than extend.
    pub const fn since(self, earlier: Self) -> Duration {
        match (self.0, earlier.0) {
            (Some(now), Some(then)) => now.saturating_sub(then),
            _ => Duration::MAX,
        }
    }

    #[cfg(test)]
    pub fn after(self, duration: Duration) -> Self {
        Self(self.0.map(|at| at.saturating_add(duration)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_clock_fails_closed() {
        assert_eq!(Moment(None).since(Moment::now()), Duration::MAX);
        assert_eq!(Moment::now().since(Moment(None)), Duration::MAX);
    }

    /// A time namespace shifts only the boot-time clock, which is what suspend
    /// does: the machine's monotonic clock stands still while boot time moves on.
    #[cfg(target_os = "linux")]
    #[test]
    fn lifetimes_count_time_asleep() {
        use std::process::Command;

        const PROBE: &str = "LATCHRUN_TEST_CLOCK_PROBE";
        const ASLEEP: u64 = 1_000_000;
        if std::env::var_os(PROBE).is_some() {
            println!("moment={}", Moment::now().0.map_or(0, |at| at.as_secs()));
            return;
        }
        let before = Moment::now();
        let Ok(executable) = std::env::current_exe() else {
            return;
        };
        let Ok(output) = Command::new("/usr/bin/unshare")
            .args(["--user", "--map-root-user", "--time"])
            .arg(format!("--boottime={ASLEEP}"))
            .arg(executable)
            .args([
                "--exact",
                "clock::tests::lifetimes_count_time_asleep",
                "--nocapture",
            ])
            .env(PROBE, "1")
            .output()
        else {
            eprintln!("skipped: unshare is unavailable");
            return;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let Some(shifted) = stdout
            .lines()
            .find_map(|line| line.split_once("moment=")?.1.parse::<u64>().ok())
        else {
            eprintln!("skipped: this host does not permit time namespaces");
            return;
        };
        let elapsed = Moment(Some(Duration::from_secs(shifted))).since(before);
        assert!(
            elapsed >= Duration::from_secs(ASLEEP - 1),
            "clock ignored time asleep: {elapsed:?}"
        );
    }
}
