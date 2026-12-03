//! Tests for the poll interval's floor, cap and jitter.

use super::{CAP_SECS, Delay, next_delay};

/// A fixed instant shared by the scheduling tests.
const NOW: i64 = 1_800_000_000_000;

#[test]
fn a_server_interval_above_the_base_is_honoured() {
    let delay = next_delay(60, Some(120), NOW, 0);
    assert!(delay.wait.as_secs() >= 108 && delay.wait.as_secs() <= 132);
    assert_eq!(
        delay.at_ms - NOW,
        i64::try_from(delay.wait.as_millis()).expect("a bounded wait")
    );
}

#[test]
fn a_server_interval_below_the_base_is_ignored() {
    let delay = next_delay(60, Some(5), NOW, 0);
    assert!(delay.wait.as_secs() >= 54 && delay.wait.as_secs() <= 66);
}

#[test]
fn no_server_interval_uses_the_base() {
    let delay = next_delay(60, None, NOW, 0);
    assert!(delay.wait.as_secs() >= 54 && delay.wait.as_secs() <= 66);
}

#[test]
fn a_server_interval_above_the_cap_is_capped() {
    let delay = next_delay(60, Some(60_000), NOW, 0);
    assert!(
        delay.wait.as_secs() >= CAP_SECS * 9 / 10 && delay.wait.as_secs() <= CAP_SECS * 11 / 10,
        "{:?}",
        delay.wait
    );
}

#[test]
fn a_capped_server_interval_stays_capped_after_positive_jitter() {
    let delay = next_delay(60, Some(CAP_SECS), NOW, u64::MAX);
    assert_eq!(delay.wait, std::time::Duration::from_secs(CAP_SECS));
    assert_eq!(
        delay.at_ms,
        NOW + i64::try_from(CAP_SECS * 1_000).expect("a bounded wait")
    );
}

#[test]
fn jitter_stays_within_ten_percent() {
    for seed in [0, 1, u64::MAX / 2, u64::MAX] {
        let delay = next_delay(60, Some(60), NOW, seed);
        assert!(delay.wait.as_millis() >= 54_000, "{seed}: {:?}", delay.wait);
        assert!(delay.wait.as_millis() <= 66_000, "{seed}: {:?}", delay.wait);
    }
    assert_eq!(
        next_delay(60, Some(60), NOW, 0),
        Delay {
            wait: std::time::Duration::from_secs(54),
            at_ms: NOW + 54_000,
        }
    );
    assert_eq!(
        next_delay(60, Some(60), NOW, u64::MAX).wait,
        std::time::Duration::from_secs(66)
    );
}

#[test]
fn two_seeds_in_the_same_minute_poll_in_different_seconds() {
    let first = next_delay(60, Some(60), NOW, 0x1111_1111_1111_1111);
    let second = next_delay(60, Some(60), NOW, 0x8888_8888_8888_8888);
    assert_ne!(first.at_ms / 1_000, second.at_ms / 1_000);
}
