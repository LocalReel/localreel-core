//! Injectable wall-clock time for host timestamps.

use std::time::{SystemTime, UNIX_EPOCH};

/// Source of wall-clock time used by the host for event timestamps.
///
/// The runtime never reads the system clock directly except through
/// [`SystemClock`]. Hosts and tests can inject a deterministic implementation;
/// the host only calls [`Clock::now_unix_secs`] when stamping events.
pub trait Clock: Send + Sync {
    /// Current wall-clock time as seconds since the Unix epoch.
    fn now_unix_secs(&self) -> i64;

    /// Current wall-clock time as milliseconds since the Unix epoch.
    fn now_millis(&self) -> i64;
}

/// Clock backed by the operating system wall clock.
///
/// This is the only place in `localreel-runtime` that reads system time.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl SystemClock {
    /// Create a system clock.
    pub fn new() -> Self {
        Self
    }
}

impl Clock for SystemClock {
    fn now_unix_secs(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0)
    }

    fn now_millis(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0)
    }
}
