//! When the next forge poll happens.
//!
//! The configured interval is a floor: a forge asking for more time is
//! honoured, up to a cap that keeps the poll alive even when a server asks
//! for an enormous wait. A small random offset spreads daemons that started
//! together across different seconds, so one forge is not asked by every
//! daemon at once. The clock and the random source are injected, which lets
//! a test pin both.

use std::time::Duration;

use crate::log::now_ms;

/// The forge poll interval the daemon asks for when the server says nothing.
pub const BASE_SECS: u64 = 60;

/// The longest wait between two polls, whatever the server asks for.
pub const CAP_SECS: u64 = 300;

/// Maximum deviation from the interval, in thousandths of it.
const JITTER_FRACTION_MILLI: u64 = 100;

/// Where the current time comes from.
pub trait Clock: Send + Sync + 'static {
    /// Milliseconds since the epoch.
    fn now_ms(&self) -> i64;
}

/// The clock the daemon runs on.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        now_ms()
    }
}

/// Where each poll's random offset comes from.
pub trait RandomSource: Send + Sync + 'static {
    /// Eight bytes of randomness, as an unsigned integer.
    fn next_u64(&self) -> u64;
}

/// The random source the daemon runs on.
pub struct SystemRandom;

impl RandomSource for SystemRandom {
    fn next_u64(&self) -> u64 {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes).expect("the system random source answers");
        u64::from_ne_bytes(bytes)
    }
}

/// How long to wait before the next poll, and when that poll will happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delay {
    /// The time to sleep, after jitter.
    pub wait: Duration,
    /// The expected start of the next poll, as milliseconds since the epoch.
    pub at_ms: i64,
}

/// Turns a server's polling hints into the wait before the next poll.
///
/// `base` is the configured interval and `server` the larger of
/// `X-Poll-Interval` and `Retry-After`, when the forge sent either. The wait
/// is the larger of base and server, shifted by up to ten percent, and is
/// never more than the cap after jitter. A distinct random draw shifts
/// distinct daemons apart.
pub fn next_delay(base: u64, server: Option<u64>, now: i64, random: u64) -> Delay {
    let seconds = server.unwrap_or(0).max(base).clamp(1, CAP_SECS);
    let roughly = i128::from(seconds) * i128::from(JITTER_FRACTION_MILLI);
    let spread = i128::from(random) * roughly * 2 / i128::from(u64::MAX) - roughly;
    let millis = i128::from(seconds) * 1_000 + spread;
    let cap_millis = i128::from(CAP_SECS) * 1_000;
    let millis = i64::try_from(millis.max(0).min(cap_millis)).expect("the interval is bounded");
    Delay {
        wait: Duration::from_millis(millis.cast_unsigned()),
        at_ms: now.saturating_add(millis),
    }
}

#[cfg(test)]
mod tests;
