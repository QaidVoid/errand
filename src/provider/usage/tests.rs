//! Tests for the usage window, ported from `usage_test.ts` and the usage
//! halves of `zai_test.ts`.

use std::future::Future;

use tokio::sync::mpsc;

use super::{
    Provider429Counter, QUOTA_TTL_MS, Quota, QuotaGate, STATUS_LIMIT, SpentAccounts, Window,
    is_spent, spent_message, usage_status,
};

/// A provider 429 starts at zero and every handle sees the same count.
#[test]
fn provider_429_counter_is_shared_and_starts_empty() {
    let counter = Provider429Counter::default();
    let other = counter.clone();
    assert_eq!(counter.get(), 0);
    counter.increment();
    other.increment();
    counter.increment();
    assert_eq!(counter.get(), 3);
    assert_eq!(other.get(), 3);
}

/// A spent account holds its message, and a clone sees the same record.
#[test]
fn a_spent_account_holds_its_message_for_every_handle() {
    let accounts = SpentAccounts::default();
    let other = accounts.clone();
    assert_eq!(accounts.is_spent("anthropic"), None);

    accounts.mark("anthropic", "anthropic has spent its budget".to_owned());
    assert_eq!(
        other.is_spent("anthropic"),
        Some("anthropic has spent its budget".to_owned())
    );
    assert_eq!(accounts.is_spent("meta"), None);
}

/// The provider name is the account identity, so one name does not spend
/// another, and a later message replaces the earlier one.
#[test]
fn each_provider_is_spent_on_its_own_and_the_latest_message_wins() {
    let accounts = SpentAccounts::default();
    accounts.mark("anthropic", "first".to_owned());
    accounts.mark("meta", "meta is spent".to_owned());
    accounts.mark("anthropic", "second".to_owned());

    assert_eq!(accounts.is_spent("anthropic"), Some("second".to_owned()));
    assert_eq!(accounts.is_spent("meta"), Some("meta is spent".to_owned()));
}

/// A spent provider is tried again once the hold has passed, so an account
/// whose billing was fixed does not wait for a restart.
#[tokio::test(start_paused = true)]
async fn a_spent_account_is_tried_again_after_the_hold() {
    let accounts = SpentAccounts::default();
    accounts.mark("anthropic", "spent".to_owned());

    tokio::time::advance(super::SPENT_HOLD.saturating_sub(std::time::Duration::from_secs(1))).await;
    assert_eq!(accounts.is_spent("anthropic"), Some("spent".to_owned()));
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    assert_eq!(accounts.is_spent("anthropic"), None);
}

fn window(provider: &str, percentage: f64, relative: Option<&str>) -> Window {
    Window {
        provider: provider.to_owned(),
        quota: Quota {
            percentage,
            resets_at: None,
        },
        relative: relative.map(str::to_owned),
    }
}

fn quota(percentage: f64, resets_at: Option<i64>) -> Quota {
    Quota {
        percentage,
        resets_at,
    }
}

/// One provider reads as a sentence: there is room, and naming it says nothing.
#[test]
fn a_single_provider_is_not_named() {
    assert_eq!(
        usage_status(&[window("zai-coding-cn", 12.0, Some("in 2h"))]),
        Some("88% usage left, resets in 2h".to_owned())
    );
    assert_eq!(
        usage_status(&[window("zai-coding-cn", 12.0, None)]),
        Some("88% usage left".to_owned())
    );
    assert_eq!(
        usage_status(&[window("zai-coding-cn", 100.0, Some("in 30m"))]),
        Some("usage spent, back in 30m".to_owned())
    );
}

/// Several are named, because which one has room is then the whole question.
#[test]
fn several_providers_are_named_and_cut_to_what_is_left() {
    assert_eq!(
        usage_status(&[
            window("zai-coding-cn", 12.0, Some("in 2h")),
            window("acme", 0.0, Some("in 5h")),
        ]),
        Some("zai-coding-cn 88% | acme 100%".to_owned())
    );
    // A spent one says when it is back, which is all that is left to know.
    assert_eq!(
        usage_status(&[
            window("zai", 100.0, Some("in 30m")),
            window("meta", 40.0, None)
        ]),
        Some("zai spent, back in 30m | meta 60%".to_owned())
    );
}

/// A host asking two must not lose the answer it has because the other failed.
#[test]
fn a_provider_that_did_not_answer_is_simply_absent() {
    assert_eq!(
        usage_status(&[window("meta", 25.0, None)]),
        Some("75% usage left".to_owned())
    );
    assert_eq!(usage_status(&[]), None);
}

/// The service refuses a long status silently, so it is trimmed here.
#[test]
fn the_status_is_kept_inside_what_the_service_accepts() {
    let many: Vec<Window> = (0..12)
        .map(|index| {
            window(
                &format!("provider-with-a-long-name-{index}"),
                f64::from(index),
                Some("in 3h"),
            )
        })
        .collect();
    let status = usage_status(&many).expect("some windows fit");

    assert!(status.len() <= STATUS_LIMIT, "status was {}", status.len());
    // Dropped whole rather than truncated: half a name reads as another provider.
    assert!(!status.ends_with('|'));
    assert!(status.contains("provider-with-a-long-name-0"));
}

#[tokio::test]
async fn an_unspent_window_is_reused_briefly_then_asked_about_again() {
    let (signals, mut seen) = mpsc::unbounded_channel::<()>();
    let now = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(1_000));
    let clock = std::sync::Arc::clone(&now);
    let mut gate = QuotaGate::new(
        move || {
            let signals = signals.clone();
            async move {
                let _ = signals.send(());
                Some(quota(20.0, Some(9_999_999)))
            }
        },
        move || clock.load(std::sync::atomic::Ordering::Relaxed),
    );

    let _ = gate.current().await;
    let _ = gate.current().await;
    assert_eq!(seen.recv().await, Some(()));
    assert!(seen.try_recv().is_err());

    now.fetch_add(QUOTA_TTL_MS + 1, std::sync::atomic::Ordering::Relaxed);
    let _ = gate.current().await;
    assert_eq!(seen.recv().await, Some(()));
}

/// Nothing can change before it rolls over, so there is nothing to ask.
#[tokio::test]
async fn a_spent_window_is_not_asked_about_again_until_it_resets() {
    let (signals, mut seen) = mpsc::unbounded_channel::<()>();
    let now = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(1_000));
    let clock = std::sync::Arc::clone(&now);
    let mut gate = QuotaGate::new(
        move || {
            let signals = signals.clone();
            async move {
                let _ = signals.send(());
                Some(quota(100.0, Some(500_000)))
            }
        },
        move || clock.load(std::sync::atomic::Ordering::Relaxed),
    );

    let _ = gate.current().await;
    now.fetch_add(400_000, std::sync::atomic::Ordering::Relaxed);
    let _ = gate.current().await;
    assert_eq!(seen.recv().await, Some(()));
    assert!(seen.try_recv().is_err());

    now.store(500_001, std::sync::atomic::Ordering::Relaxed);
    let _ = gate.current().await;
    assert_eq!(seen.recv().await, Some(()));
}

#[tokio::test]
async fn an_answer_that_could_not_be_had_is_not_held_on_to() {
    let asked = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = std::rc::Rc::clone(&asked);
    let mut gate = QuotaGate::new(
        move || {
            let counter = std::rc::Rc::clone(&counter);
            async move {
                counter.set(counter.get() + 1);
                None::<Quota>
            }
        },
        || 1_000,
    );

    assert_eq!(gate.current().await, None);
    assert_eq!(gate.current().await, None);
    assert_eq!(asked.get(), 2);
}

#[tokio::test]
async fn forgetting_makes_the_next_question_reach_the_provider() {
    let (signals, mut seen) = mpsc::unbounded_channel::<()>();
    let mut gate = QuotaGate::new(
        move || {
            let signals = signals.clone();
            async move {
                let _ = signals.send(());
                Some(quota(20.0, Some(9_999_999)))
            }
        },
        || 1_000,
    );

    let _ = gate.current().await;
    gate.forget();
    let _ = gate.current().await;

    assert_eq!(seen.recv().await, Some(()));
}

/// A spent window is held until it rolls over, so a provider that resets or
/// tops it up early would otherwise go unread until the daemon restarted.
#[tokio::test]
async fn a_spent_window_is_asked_about_again_after_it_is_forgotten() {
    let (signals, mut seen) = mpsc::unbounded_channel::<()>();
    let answers = std::rc::Rc::new(std::cell::Cell::new(100.0));
    let reads = std::rc::Rc::clone(&answers);
    let now = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(1_000));
    let clock = std::sync::Arc::clone(&now);
    let mut gate = QuotaGate::new(
        move || {
            let (signals, reads) = (signals.clone(), std::rc::Rc::clone(&reads));
            async move {
                let _ = signals.send(());
                Some(quota(reads.get(), Some(500_000)))
            }
        },
        move || clock.load(std::sync::atomic::Ordering::Relaxed),
    );

    // First reading says the window is spent, with three minutes left on it.
    let first = gate.current().await.expect("a reading");
    assert!(is_spent(&first));

    // Long before the reset, and with nothing else having asked, it is still
    // the answer already held.
    now.fetch_add(120_000, std::sync::atomic::Ordering::Relaxed);
    let _ = gate.current().await;
    assert!(seen.try_recv().is_ok(), "the provider was asked");
    assert!(seen.try_recv().is_err(), "and asked again while held");

    // The provider topped the window up in the meantime, which the daemon
    // cannot know without asking.
    answers.set(12.0);
    gate.forget();
    let after = gate.current().await.expect("a reading");
    assert_eq!(seen.recv().await, Some(()));
    // Spent before, not spent after, so what came back is the provider's
    // answer rather than the one that was held.
    assert!(!is_spent(&after), "the held window was not read again");
}

#[test]
fn a_refusal_says_when_to_come_back() {
    assert!(spent_message("the provider", Some("in 3 hours")).contains("resets in 3 hours"));
}

#[test]
fn a_window_is_spent_only_once_it_is_all_the_way_spent() {
    assert!(!is_spent(&Quota {
        percentage: 99.9,
        resets_at: Some(0),
    }));
    assert!(is_spent(&Quota {
        percentage: 100.0,
        resets_at: Some(0),
    }));
    assert!(is_spent(&Quota {
        percentage: 140.0,
        resets_at: Some(0),
    }));
}

/// A reading the gate never asks about; kept so the future shapes stay honest.
#[allow(dead_code)]
fn _pending_read() -> impl Future<Output = Option<Quota>> {
    std::future::pending()
}
