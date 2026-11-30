//! Tests for the demand governor.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{BudgetClass, Decision, Governor, Pending};
use crate::config::schema::RequestBudgetConfig;

struct FakeClock {
    micros: Arc<AtomicU64>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            micros: Arc::new(AtomicU64::new(0)),
        }
    }

    fn advance(&self, by: Duration) {
        self.micros.fetch_add(
            by.as_micros().try_into().expect("a test duration"),
            Ordering::SeqCst,
        );
    }
}

fn governor(rate: f64, burst: f64, clock: &FakeClock) -> Governor {
    let micros = Arc::clone(&clock.micros);
    let start = std::time::Instant::now();
    let config = RequestBudgetConfig {
        rate,
        burst,
        start_rate: 5.0,
    };
    let now = Box::new(move || {
        let elapsed = micros.load(Ordering::SeqCst);
        start + Duration::from_micros(elapsed)
    });
    Governor::new(&config, now)
}

fn send(governor: &Governor, thread: &str, class: BudgetClass) -> Decision {
    governor
        .submit(Pending {
            thread: thread.to_owned(),
            class,
        })
        .1
}

fn queue(governor: &Governor, thread: &str, class: BudgetClass) -> u64 {
    governor
        .submit(Pending {
            thread: thread.to_owned(),
            class,
        })
        .0
}

fn drain(governor: &Governor) -> Vec<BudgetClass> {
    let mut seen = Vec::new();
    loop {
        let completed = {
            let mut batch = Vec::new();
            while let Some(class) = governor.complete() {
                batch.push(class);
            }
            batch
        };
        if completed.is_empty() {
            break;
        }
        seen.extend(completed);
        if governor.release() != Decision::Ready {
            break;
        }
    }
    seen
}

#[test]
fn classes_drain_in_priority_order() {
    let clock = FakeClock::new();
    let budget = governor(1.0, 8.0, &clock);

    assert_eq!(send(&budget, "a", BudgetClass::Typing), Decision::Ready);
    assert_eq!(
        send(&budget, "b", BudgetClass::ActivityEdit),
        Decision::Ready
    );
    assert_eq!(send(&budget, "c", BudgetClass::Reaction), Decision::Ready);
    assert_eq!(send(&budget, "d", BudgetClass::Post), Decision::Ready);

    assert_eq!(
        drain(&budget),
        [
            BudgetClass::Post,
            BudgetClass::Reaction,
            BudgetClass::ActivityEdit,
            BudgetClass::Typing,
        ]
    );
}

#[test]
fn two_tasks_from_one_thread_keep_their_order_across_classes() {
    let clock = FakeClock::new();
    let budget = governor(1.0, 8.0, &clock);

    assert_eq!(
        send(&budget, "same", BudgetClass::ActivityEdit),
        Decision::Ready
    );
    assert_eq!(send(&budget, "same", BudgetClass::Typing), Decision::Ready);
    assert_eq!(
        send(&budget, "other", BudgetClass::Reaction),
        Decision::Ready
    );
    assert_eq!(
        send(&budget, "same", BudgetClass::Reaction),
        Decision::Ready
    );

    assert_eq!(budget.complete(), Some(BudgetClass::Reaction));
    assert_eq!(budget.complete(), Some(BudgetClass::ActivityEdit));

    assert_eq!(budget.release(), Decision::Ready);
    assert_eq!(budget.complete(), Some(BudgetClass::Typing));

    assert_eq!(budget.release(), Decision::Ready);
    assert_eq!(budget.complete(), Some(BudgetClass::Reaction));
    assert_eq!(budget.complete(), None);
}

#[test]
fn among_heads_the_more_urgent_class_goes_first() {
    let clock = FakeClock::new();
    let budget = governor(1.0, 8.0, &clock);

    send(&budget, "first", BudgetClass::Typing);
    send(&budget, "second", BudgetClass::Reaction);
    send(&budget, "third", BudgetClass::Post);

    assert_eq!(
        drain(&budget),
        [
            BudgetClass::Post,
            BudgetClass::Reaction,
            BudgetClass::Typing,
        ]
    );
}

#[test]
fn a_thread_head_wins_over_a_thread_waiting_behind_its_own_head() {
    let clock = FakeClock::new();
    let budget = governor(1.0, 8.0, &clock);

    send(&budget, "blocked", BudgetClass::ActivityEdit);
    send(&budget, "blocked", BudgetClass::Typing);
    send(&budget, "free", BudgetClass::Typing);

    assert_eq!(
        drain(&budget),
        [
            BudgetClass::ActivityEdit,
            BudgetClass::Typing,
            BudgetClass::Typing,
        ]
    );
}

#[test]
fn a_burst_of_one_reserves_a_token_on_the_first_submit_only() {
    let clock = FakeClock::new();
    let budget = governor(1.0, 1.0, &clock);

    assert_eq!(send(&budget, "a", BudgetClass::Post), Decision::Ready);
    assert_eq!(
        send(&budget, "b", BudgetClass::Post),
        Decision::Wait(Duration::from_secs(1))
    );
    assert_eq!(budget.available().to_bits(), 0.0_f64.to_bits());

    assert_eq!(budget.complete(), Some(BudgetClass::Post));
    assert_eq!(budget.complete(), None);
    assert_eq!(budget.available().to_bits(), 0.0_f64.to_bits());

    assert_eq!(budget.release(), Decision::Wait(Duration::from_secs(1)));

    clock.advance(Duration::from_secs(1));
    assert_eq!(budget.release(), Decision::Ready);
    assert_eq!(budget.complete(), Some(BudgetClass::Post));
}

#[test]
fn release_reserves_a_token_without_a_second_complete_spending_it() {
    let clock = FakeClock::new();
    let budget = governor(1.0, 2.0, &clock);

    assert_eq!(send(&budget, "a", BudgetClass::Post), Decision::Ready);
    assert_eq!(send(&budget, "b", BudgetClass::Reaction), Decision::Ready);
    assert_eq!(budget.available().to_bits(), 0.0_f64.to_bits());

    assert_eq!(budget.complete(), Some(BudgetClass::Post));
    assert_eq!(budget.complete(), Some(BudgetClass::Reaction));
    assert_eq!(
        send(&budget, "c", BudgetClass::Post),
        Decision::Wait(Duration::from_secs(1))
    );

    clock.advance(Duration::from_secs(1));
    assert_eq!(budget.release(), Decision::Ready);
    assert_eq!(budget.available().to_bits(), 0.0_f64.to_bits());
    assert_eq!(budget.complete(), Some(BudgetClass::Post));
    assert_eq!(budget.complete(), None);
}

#[test]
fn a_depleted_bucket_refuses_until_enough_time_passes() {
    let clock = FakeClock::new();
    let budget = governor(2.0, 1.0, &clock);

    assert_eq!(send(&budget, "a", BudgetClass::Post), Decision::Ready);
    assert_eq!(budget.complete(), Some(BudgetClass::Post));

    assert_eq!(
        send(&budget, "b", BudgetClass::Post),
        Decision::Wait(Duration::from_millis(500))
    );
    assert_eq!(budget.next_wait(), Some(Duration::from_millis(500)));

    clock.advance(Duration::from_millis(499));
    assert_eq!(
        budget.release(),
        Decision::Wait(Duration::from_micros(1_000))
    );

    clock.advance(Duration::from_millis(1));
    assert_eq!(budget.release(), Decision::Ready);
    assert_eq!(budget.complete(), Some(BudgetClass::Post));
}

#[test]
fn refill_matches_the_configured_rate_and_stops_at_the_burst() {
    let clock = FakeClock::new();
    let budget = governor(4.0, 2.0, &clock);

    assert_eq!(budget.available().to_bits(), 2.0_f64.to_bits());
    clock.advance(Duration::from_millis(250));
    assert_eq!(budget.available().to_bits(), 2.0_f64.to_bits());

    assert_eq!(send(&budget, "a", BudgetClass::Post), Decision::Ready);
    assert_eq!(send(&budget, "b", BudgetClass::Post), Decision::Ready);
    assert_eq!(budget.complete(), Some(BudgetClass::Post));
    assert_eq!(budget.complete(), Some(BudgetClass::Post));

    assert_eq!(budget.available().to_bits(), 0.0_f64.to_bits());
    clock.advance(Duration::from_millis(250));
    assert_eq!(budget.available().to_bits(), 1.0_f64.to_bits());
    clock.advance(Duration::from_millis(250));
    assert_eq!(budget.available().to_bits(), 2.0_f64.to_bits());
}

#[test]
fn a_waiting_post_takes_the_token_before_a_waiting_typing_hint() {
    let clock = FakeClock::new();
    let budget = governor(1.0, 1.0, &clock);

    assert_eq!(send(&budget, "spent", BudgetClass::Post), Decision::Ready);
    assert_eq!(budget.complete(), Some(BudgetClass::Post));

    let typing = queue(&budget, "low", BudgetClass::Typing);
    let post = queue(&budget, "high", BudgetClass::Post);
    assert_eq!(budget.pending(), 2);

    clock.advance(Duration::from_secs(1));
    assert_eq!(budget.release(), Decision::Ready);
    assert!(budget.reserved(post));
    assert!(!budget.reserved(typing));

    assert_eq!(budget.complete_sequence(post), Some(BudgetClass::Post));
    assert_eq!(budget.pending(), 1);
}

#[test]
fn cancelling_a_waiting_send_removes_it_without_spending_a_token() {
    let clock = FakeClock::new();
    let budget = governor(1.0, 1.0, &clock);

    assert_eq!(send(&budget, "spent", BudgetClass::Post), Decision::Ready);
    assert_eq!(budget.complete(), Some(BudgetClass::Post));

    let dead = queue(&budget, "gone", BudgetClass::Typing);
    assert!(budget.cancel(dead));
    assert_eq!(budget.pending(), 0);
    assert_eq!(budget.available().to_bits(), 0.0_f64.to_bits());

    clock.advance(Duration::from_secs(1));
    let live = queue(&budget, "live", BudgetClass::Post);
    assert!(budget.reserved(live));
    assert_eq!(budget.complete_sequence(live), Some(BudgetClass::Post));
    assert_eq!(budget.pending(), 0);
}

#[test]
fn cancelling_an_in_flight_send_is_not_allowed() {
    let clock = FakeClock::new();
    let budget = governor(1.0, 1.0, &clock);

    let live = queue(&budget, "live", BudgetClass::Post);
    assert!(budget.reserved(live));
    assert!(!budget.cancel(live));
    assert_eq!(budget.pending(), 1);
    assert_eq!(budget.complete_sequence(live), Some(BudgetClass::Post));
}

#[test]
fn cancelling_a_thread_head_promotes_the_next_send_of_that_thread() {
    let clock = FakeClock::new();
    let budget = governor(1.0, 1.0, &clock);

    assert_eq!(send(&budget, "spent", BudgetClass::Post), Decision::Ready);
    assert_eq!(budget.complete(), Some(BudgetClass::Post));

    let first = queue(&budget, "same", BudgetClass::Reaction);
    let second = queue(&budget, "same", BudgetClass::Typing);
    assert!(budget.cancel(first));
    assert_eq!(budget.pending(), 1);

    clock.advance(Duration::from_secs(1));
    assert_eq!(budget.release(), Decision::Ready);
    assert!(budget.reserved(second));
    assert_eq!(budget.complete_sequence(second), Some(BudgetClass::Typing));
}
