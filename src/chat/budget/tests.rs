//! Tests for the demand governor.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use super::{BudgetClass, BudgetSleep, Decision, Governor, Pending, StartGate, StartPacer};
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

fn config(rate: f64, burst: f64, start_rate: f64) -> RequestBudgetConfig {
    RequestBudgetConfig {
        rate,
        burst,
        start_rate,
    }
}

fn now_from(clock: &FakeClock) -> (Instant, Box<dyn Fn() -> Instant + Send + Sync>) {
    let micros = Arc::clone(&clock.micros);
    let start = Instant::now();
    let now = Box::new(move || {
        let elapsed = micros.load(Ordering::SeqCst);
        start + Duration::from_micros(elapsed)
    });
    (start, now)
}

fn governor(rate: f64, burst: f64, clock: &FakeClock) -> Governor {
    let (_, now) = now_from(clock);
    Governor::new(&config(rate, burst, 5.0), now)
}

/// A pending fake sleep: the clock value it waits for and the tasks to wake.
type SleepWaiter = (u64, Vec<Waker>);

/// A start gate whose timer completes only when the fake clock reaches the
/// deadline, so pacing is observed on the fake clock rather than real time.
struct GateHarness {
    gate: Arc<StartGate>,
    micros: Arc<AtomicU64>,
    deadline: Arc<Mutex<Option<SleepWaiter>>>,
}

impl GateHarness {
    fn new(start_rate: f64, clock: &FakeClock) -> Self {
        let (_, now) = now_from(clock);
        let micros = Arc::clone(&clock.micros);
        let deadline = Arc::new(Mutex::new(None));
        let recorded_deadline = Arc::clone(&deadline);
        let recorded_micros = Arc::clone(&micros);
        let sleep: Arc<BudgetSleep> = Arc::new(move |delay| {
            let at =
                recorded_micros.load(Ordering::SeqCst) + u64::try_from(delay.as_micros()).unwrap();
            let deadline = Arc::clone(&recorded_deadline);
            let micros = Arc::clone(&recorded_micros);
            Box::pin(async move {
                std::future::poll_fn(move |context| {
                    let mut deadline = deadline.lock().unwrap();
                    if micros.load(Ordering::SeqCst) >= at {
                        return Poll::Ready(());
                    }
                    let (_, wakers): &mut SleepWaiter =
                        deadline.get_or_insert_with(|| (at, Vec::new()));
                    if !wakers.iter().any(|waker| waker.will_wake(context.waker())) {
                        wakers.push(context.waker().clone());
                    }
                    Poll::Pending
                })
                .await;
            })
        });
        let gate = Arc::new(StartGate::new(&config(1.0, 1.0, start_rate), now, sleep));
        Self {
            gate,
            micros,
            deadline,
        }
    }

    fn advance(&self, by: Duration) {
        self.micros
            .fetch_add(u64::try_from(by.as_micros()).unwrap(), Ordering::SeqCst);
        if let Some((_, wakers)) = self.deadline.lock().unwrap().as_mut() {
            for waker in wakers.drain(..) {
                waker.wake();
            }
        }
    }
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

#[test]
fn a_burst_of_starts_is_claimed_at_the_configured_start_rate() {
    let clock = FakeClock::new();
    let interval = Duration::from_millis(250);
    let harness = GateHarness::new(4.0, &clock);
    let base = harness.gate.now();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a test runtime");
    let claims = runtime.block_on(async {
        let mut claims = Vec::new();
        for n in 0..5 {
            let mut pacing = Box::pin(harness.gate.pace());
            if n > 0 {
                std::future::poll_fn(|context| {
                    assert!(pacing.as_mut().poll(context).is_pending());
                    Poll::Ready(())
                })
                .await;
                harness.advance(interval);
                std::future::poll_fn(|context| pacing.as_mut().poll(context)).await;
            } else {
                std::future::poll_fn(|context| pacing.as_mut().poll(context)).await;
            }
            claims.push(harness.gate.now() - base);
        }
        claims
    });

    assert_eq!(
        claims,
        [
            Duration::ZERO,
            interval,
            interval * 2,
            interval * 3,
            interval * 4,
        ]
    );
}
