//! One absolute cutoff for provisioning, remote execution and the host waiter.
use anyhow::{Result, ensure};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

#[derive(Clone, Copy)]
pub(crate) struct Deadline {
    pub unix_ms: u64,
    pub host: Instant,
    pub seconds: u32,
}

impl Deadline {
    pub fn new(timeout: std::num::NonZeroU32, expires_at: Option<i64>) -> Result<Self> {
        let monotonic = Instant::now();
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        Self::at(now, monotonic, timeout, expires_at)
    }

    pub(crate) fn limit(self, timeout: std::num::NonZeroU32) -> Result<Self> {
        let requested = Self::new(timeout, None)?;
        let now = Instant::now();
        let host = self.host.min(requested.host);
        let remaining = host.saturating_duration_since(now);
        ensure!(!remaining.is_zero(), "sandbox lifetime expired");
        Ok(Self {
            unix_ms: self.unix_ms.min(requested.unix_ms),
            host,
            seconds: remaining.as_secs_f64().ceil() as u32,
        })
    }

    fn at(
        now: Duration,
        monotonic: Instant,
        timeout: std::num::NonZeroU32,
        expires_at: Option<i64>,
    ) -> Result<Self> {
        let end = now + Duration::from_secs(timeout.get().into());
        let end = expires_at.map_or(end, |expiry| {
            end.min(Duration::from_secs(expiry.try_into().unwrap_or(0)))
        });
        let unix_ms = u64::try_from(end.as_millis())?;
        let window = Duration::from_millis(unix_ms).saturating_sub(now);
        ensure!(!window.is_zero(), "admission expired");
        Ok(Self {
            unix_ms,
            host: monotonic + window,
            seconds: window.as_secs_f64().ceil() as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expiry_and_timeout_bound_host_and_workload_on_the_same_clock_sample() {
        for ms in [999, 1000, 1001, 2999, 3000] {
            for expiry in [None, Some(-1), Some(1), Some(3), Some(10)] {
                check_cutoff(ms, expiry);
            }
        }
    }

    fn check_cutoff(ms: u64, expiry: Option<i64>) {
        let start = Instant::now();
        let timeout = std::num::NonZeroU32::new(2).unwrap();
        let now = Duration::from_millis(ms);
        let actual = Deadline::at(now, start, timeout, expiry);
        let end = expiry.map_or(ms + 2000, |s| (s.max(0) as u64 * 1000).min(ms + 2000));
        assert_eq!(actual.is_ok(), end > ms);
        if let Ok(deadline) = actual {
            assert_eq!(deadline.unix_ms, end);
            assert_eq!(deadline.host - start, Duration::from_millis(end - ms));
            assert_eq!(u64::from(deadline.seconds), (end - ms).div_ceil(1000));
        }
    }
}
