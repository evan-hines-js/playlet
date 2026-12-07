//! Quantities that cross module and process boundaries carry their unit in the type.
use serde::{Deserialize, Serialize};
use std::fmt;

/// A byte count. Limits are declared once and errors describe them from the same value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Bytes(usize);

impl Bytes {
    pub const fn new(count: usize) -> Self {
        Self(count)
    }
    pub const fn kib(count: usize) -> Self {
        Self(count << 10)
    }
    pub const fn mib(count: usize) -> Self {
        Self(count << 20)
    }
    pub const fn get(self) -> usize {
        self.0
    }
}

impl fmt::Display for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            0 => write!(f, "0 bytes"),
            n if n.trailing_zeros() >= 20 => write!(f, "{} MiB", n >> 20),
            n if n.trailing_zeros() >= 10 => write!(f, "{} KiB", n >> 10),
            n => write!(f, "{n} bytes"),
        }
    }
}

/// Seconds since the Unix epoch, the unit of every admission and exception expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UnixSeconds(i64);

impl UnixSeconds {
    pub const fn new(seconds: i64) -> Self {
        Self(seconds)
    }
    pub const fn get(self) -> i64 {
        self.0
    }

    #[cfg(feature = "executor")]
    pub(crate) fn now() -> anyhow::Result<Self> {
        let elapsed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        Ok(Self(elapsed.as_secs().try_into()?))
    }

    /// The instant as a duration after the epoch. Instants before it clamp to the epoch.
    #[cfg(feature = "executor")]
    pub(crate) fn since_epoch(self) -> std::time::Duration {
        std::time::Duration::from_secs(self.0.try_into().unwrap_or(0))
    }
}

impl fmt::Display for UnixSeconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_describe_themselves_in_the_largest_exact_unit() {
        for (size, text) in [
            (Bytes::new(0), "0 bytes"),
            (Bytes::new(1536), "1536 bytes"),
            (Bytes::kib(64), "64 KiB"),
            (Bytes::kib(384), "384 KiB"),
            (Bytes::mib(36), "36 MiB"),
            (Bytes::kib(1024), "1 MiB"),
        ] {
            assert_eq!(size.to_string(), text);
        }
    }

    #[cfg(feature = "executor")]
    #[test]
    fn instants_before_the_epoch_clamp_to_it() {
        assert_eq!(
            UnixSeconds::new(-5).since_epoch(),
            std::time::Duration::ZERO
        );
        assert_eq!(UnixSeconds::new(3).since_epoch().as_secs(), 3);
    }
}
