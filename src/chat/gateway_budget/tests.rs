//! Tests for the session start budget reading.

use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;

use serde_json::json;
use serenity::model::gateway::BotGateway;

use super::{Budget, GatewayFetch, Refusal, check};
use crate::log::{LogFields, LogLevel, Logger};

type Lines = Arc<Mutex<Vec<(LogLevel, String)>>>;

/// Builds a gateway answer from the wire shape the service sends.
fn bot_gateway(remaining: u64, reset_after: u64, total: u64, max_concurrency: u64) -> BotGateway {
    serde_json::from_value(json!({
        "url": "wss://gateway.example",
        "shards": 1,
        "session_start_limit": {
            "remaining": remaining,
            "reset_after": reset_after,
            "total": total,
            "max_concurrency": max_concurrency,
        },
    }))
    .expect("a bot gateway answer")
}

/// A fetch with a fixed answer and a count of how often it was asked.
struct FixedGateway {
    answer: Result<BotGateway, &'static str>,
    calls: Arc<Mutex<usize>>,
}

impl FixedGateway {
    fn ok(remaining: u64, reset_after: u64, total: u64, max_concurrency: u64) -> Self {
        Self {
            answer: Ok(bot_gateway(remaining, reset_after, total, max_concurrency)),
            calls: Arc::new(Mutex::new(0)),
        }
    }

    fn failed(reason: &'static str) -> Self {
        Self {
            answer: Err(reason),
            calls: Arc::new(Mutex::new(0)),
        }
    }
}

impl GatewayFetch for FixedGateway {
    fn fetch(&self) -> impl Future<Output = Result<BotGateway, serenity::Error>> + Send {
        *self.calls.lock().expect("the fetch count lock") += 1;
        std::future::ready(self.answer.clone().map_err(serenity::Error::Other))
    }
}

/// A logger that keeps its lines for the test to read.
fn recording_log(lines: &Lines) -> Logger {
    let sink_lines = Arc::clone(lines);
    let sink: crate::log::Sink = Arc::new(move |level: LogLevel, line: &str| {
        sink_lines
            .lock()
            .expect("the lines lock")
            .push((level, line.to_owned()));
    });
    Logger::new(LogFields::new(), sink)
}

/// The answer is reduced to the budget the service reported and logged once.
#[tokio::test]
async fn the_budget_is_read_and_logged_once() {
    let fetch = FixedGateway::ok(7, 45_000, 100, 1);
    let calls = Arc::clone(&fetch.calls);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let log = recording_log(&lines);

    let refusal = check(&fetch, 5, &log).await;

    assert_eq!(refusal, None, "a healthy budget is not a refusal");
    let taken = lines.lock().expect("the lines lock");
    assert_eq!(
        taken
            .iter()
            .filter(|(level, _)| *level == LogLevel::Info)
            .count(),
        1,
        "the budget is logged once"
    );
    let line = taken
        .iter()
        .find(|(level, _)| *level == LogLevel::Info)
        .map(|(_, line)| line.as_str())
        .expect("an info line");
    assert!(line.contains("session start budget"), "{line}");
    assert!(line.contains("remaining=7"), "{line}");
    assert!(line.contains("resetAfterMs=45000"), "{line}");
    assert!(!line.contains("total="), "{line}");
    assert!(!line.contains("maxConcurrency="), "{line}");
    drop(taken);
    assert_eq!(*calls.lock().expect("the fetch count lock"), 1);
}

/// A failed reading is a warning that carries on, with no budget to act on.
#[tokio::test]
async fn a_failed_reading_warns_and_carries_on() {
    let fetch = FixedGateway::failed("the service did not answer");
    let lines = Arc::new(Mutex::new(Vec::new()));
    let log = recording_log(&lines);

    let refusal = check(&fetch, 5, &log).await;

    assert_eq!(refusal, None, "an unknown budget is not an empty one");
    let taken = lines.lock().expect("the lines lock");
    assert_eq!(
        taken.iter().map(|(level, _)| *level).collect::<Vec<_>>(),
        vec![LogLevel::Warn],
        "one warning and no budget line"
    );
    assert!(taken[0].1.contains("[warn]"), "{}", taken[0].1);
    assert!(
        taken[0].1.contains("the service did not answer"),
        "{}",
        taken[0].1
    );
}

/// A remaining count below the floor carries the service's own numbers back,
/// so the caller can name them in its refusal.
#[tokio::test]
async fn a_budget_below_the_floor_refuses_with_the_remaining_and_reset() {
    let fetch = FixedGateway::ok(2, 45_000, 100, 1);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let log = recording_log(&lines);

    let outcome = check(&fetch, 5, &log).await;

    assert_eq!(
        outcome,
        Some(Refusal {
            remaining: 2,
            reset_after: 45_000,
        })
    );
    let taken = lines.lock().expect("the lines lock");
    assert_eq!(
        taken
            .iter()
            .filter(|(level, _)| *level == LogLevel::Info)
            .count(),
        1,
        "the budget is still logged once"
    );
}

/// A remaining count equal to the floor is enough, since only going under it
/// is a refusal.
#[tokio::test]
async fn a_budget_at_the_floor_is_allowed() {
    let fetch = FixedGateway::ok(5, 12_000, 100, 1);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let log = recording_log(&lines);

    let outcome = check(&fetch, 5, &log).await;

    assert_eq!(outcome, None, "at the floor the daemon still starts");
}

/// A zero floor reads and logs the budget but never refuses, even when the
/// service reports nothing left.
#[tokio::test]
async fn a_zero_floor_disables_the_refusal() {
    let fetch = FixedGateway::ok(0, 9_000, 100, 1);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let log = recording_log(&lines);

    let outcome = check(&fetch, 0, &log).await;

    assert_eq!(outcome, None, "a zero floor carries on");
    let taken = lines.lock().expect("the lines lock");
    assert_eq!(
        taken
            .iter()
            .filter(|(level, _)| *level == LogLevel::Info)
            .count(),
        1,
        "the budget is logged even when the floor is off"
    );
}

/// The two fields a restart decision reads are taken from the session start
/// limit rather than from the gateway's other fields.
#[test]
fn the_budget_comes_from_the_session_start_limit() {
    let budget = Budget::from(&bot_gateway(3, 12_000, 50, 2));
    assert_eq!(budget.remaining, 3);
    assert_eq!(budget.reset_after, 12_000);
    assert_eq!(budget.total, 50);
    assert_eq!(budget.max_concurrency, 2);
}

/// Builds a gateway without a connection, so the Ready step can be driven in
/// a test without a live shard.
fn counting_gateway(lines: &Lines) -> Arc<crate::chat::gateway::Gateway> {
    crate::chat::gateway::Gateway::new(
        crate::config::schema::ChatConfig {
            token: "bot-token".to_owned(),
            channel_id: "served-channel".to_owned(),
            allowed_user_ids: Vec::new(),
            blocked_user_ids: Vec::new(),
            operator_user_ids: Vec::new(),
            start_on_mention: false,
            request_budget: crate::config::schema::RequestBudgetConfig::default(),
            identify_floor: crate::config::schema::defaults::IDENTIFY_FLOOR,
        },
        crate::chat::gateway::GatewayHandlers {
            on_message: Arc::new(|_, _| {}),
            on_command: Arc::new(|_, _| {}),
            on_thread_closed: Arc::new(|_| {}),
            on_withdrawn: Arc::new(|_, _| {}),
            on_connected: Arc::new(|| {}),
            on_disconnected: Arc::new(|| {}),
            on_gave_up: Arc::new(|| {}),
        },
        recording_log(lines),
        Arc::new(crate::chat::pager::Pager::new(|| 0)),
    )
}

/// One count is kept per Ready event the gateway handles, and the count is
/// written once at shutdown.
///
/// The library dispatches a separate resumed event instead of `ready`, so the
/// gateway's Ready step is what records a fresh identify. Driving that step
/// twice proves one count per Ready without needing a live connection, and
/// the shutdown log proves the count reaches the operator.
#[test]
fn one_identify_is_counted_per_ready() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let gateway = counting_gateway(&lines);
    let ready = |id: &str| gateway.record_ready(id.to_owned(), None);

    assert_eq!(
        gateway.identify_count(),
        0,
        "a fresh gateway counts nothing"
    );
    ready("first-bot");
    assert_eq!(
        gateway.identify_count(),
        1,
        "the first Ready is one identify"
    );
    ready("second-bot");
    assert_eq!(gateway.identify_count(), 2, "the second Ready is another");

    gateway.log_identify_count();
    let taken = lines.lock().expect("the lines lock");
    assert_eq!(taken.len(), 1, "the count is logged once at shutdown");
    assert!(taken[0].1.contains("identifies=2"), "{}", taken[0].1);
}
