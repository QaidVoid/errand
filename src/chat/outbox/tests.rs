//! Outbox tests, ported from `outbox_test.ts`.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

use super::{DEFAULT_MAX_BUFFERED, Outbox, OutboxTask, TaskError};
use crate::log::{LogFields, LogLevel, Logger};

type Lines = Arc<Mutex<Vec<(LogLevel, String)>>>;

fn logger(lines: &Lines) -> Logger {
    let sink = Arc::clone(lines);
    Logger::new(
        LogFields::new(),
        Arc::new(move |level, line| {
            sink.lock().unwrap().push((level, line.to_owned()));
        }),
    )
}

type Gaps = Arc<Mutex<Vec<usize>>>;

/// What the outbox said to the thread about work dropped for good.
type FailedNotes = Arc<Mutex<Vec<String>>>;

fn outbox(max_buffered: usize) -> (Outbox, Gaps, FailedNotes, Lines) {
    let lines: Lines = Arc::new(Mutex::new(Vec::new()));
    let gaps: Gaps = Arc::new(Mutex::new(Vec::new()));
    let notes: FailedNotes = Arc::new(Mutex::new(Vec::new()));
    let gaps_for_announce = Arc::clone(&gaps);
    let announce: super::AnnounceDrops = Arc::new(move |count| {
        let gaps = Arc::clone(&gaps_for_announce);
        Box::pin(async move {
            gaps.lock().unwrap().push(count);
            Ok(())
        })
    });
    let notes_for_announce = Arc::clone(&notes);
    let announce_failure: super::AnnounceFailed = Arc::new(move |detail| {
        let notes = Arc::clone(&notes_for_announce);
        Box::pin(async move {
            notes.lock().unwrap().push(detail);
            Ok(())
        })
    });
    let logged = Arc::clone(&lines);
    let box_ = Outbox::new(logger(&logged), announce, announce_failure, max_buffered);
    (box_, gaps, notes, lines)
}

/// Builds a task from a factory, because a task that fails is run again in
/// place, so it has to be able to build its future more than once.
fn task<F, Fut>(run: F) -> OutboxTask
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), TaskError>> + Send + 'static,
{
    Box::new(move || Box::pin(run()) as Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send>>)
}

/// Lets the spawned drain and follow tasks run.
async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

fn failed(why: &str) -> Result<(), TaskError> {
    Err(Box::new(std::io::Error::other(why)) as TaskError)
}

/// A task that records it ran.
fn recording(ran: &Arc<Mutex<Vec<String>>>, word: &str) -> OutboxTask {
    let ran = Arc::clone(ran);
    let word = word.to_owned();
    task(move || {
        let ran = Arc::clone(&ran);
        let word = word.clone();
        async move {
            ran.lock().unwrap().push(word);
            Ok(())
        }
    })
}

/// A task that records it ran, once a release has been signalled.
fn recording_slow(ran: &Arc<Mutex<Vec<String>>>, release: &Arc<Notify>) -> OutboxTask {
    let ran = Arc::clone(ran);
    let release = Arc::clone(release);
    task(move || {
        let ran = Arc::clone(&ran);
        let release = Arc::clone(&release);
        async move {
            release.notified().await;
            ran.lock().unwrap().push("slow".to_owned());
            Ok(())
        }
    })
}

#[tokio::test]
async fn what_is_queued_runs_in_the_order_it_was_queued() {
    let (box_, _gaps, _notes, _lines) = outbox(DEFAULT_MAX_BUFFERED);
    let ran = Arc::new(Mutex::new(Vec::new()));

    for index in 1..=3 {
        let ran = Arc::clone(&ran);
        box_.enqueue(task(move || {
            let ran = Arc::clone(&ran);
            async move {
                ran.lock().unwrap().push(index);
                Ok(())
            }
        }));
    }
    box_.flush().await;

    assert_eq!(*ran.lock().unwrap(), [1, 2, 3]);
    assert_eq!(box_.pending(), 0);
}

/// Discarding drops what is waiting and leaves the running task to finish,
/// and a wait for delivery does not wait on what was dropped.
#[tokio::test]
async fn discarding_drops_the_queue_but_not_the_running_task() {
    let (box_, _gaps, _notes, _lines) = outbox(DEFAULT_MAX_BUFFERED);
    let ran = Arc::new(Mutex::new(Vec::new()));
    let release = Arc::new(Notify::new());

    box_.enqueue(recording_slow(&ran, &release));
    box_.enqueue(recording(&ran, "one"));
    box_.enqueue(recording(&ran, "two"));
    settle().await;
    let delivered = box_.settled();

    assert_eq!(box_.discard(), 2);
    box_.enqueue(recording(&ran, "after"));
    release.notify_one();
    box_.flush().await;
    tokio::time::timeout(Duration::from_secs(5), delivered)
        .await
        .expect("what was dropped counts as over");
    assert_eq!(
        *ran.lock().unwrap(),
        ["slow".to_owned(), "after".to_owned()]
    );
}

/// Two overlapping actions on one thread would otherwise interleave.
#[tokio::test]
async fn a_slow_task_holds_the_ones_behind_it_until_it_finishes() {
    let (box_, _gaps, _notes, _lines) = outbox(DEFAULT_MAX_BUFFERED);
    let ran = Arc::new(Mutex::new(Vec::new()));
    let release = Arc::new(Notify::new());

    box_.enqueue(recording_slow(&ran, &release));
    box_.enqueue(recording(&ran, "fast"));

    assert_eq!(*ran.lock().unwrap(), Vec::<String>::new());
    release.notify_one();
    box_.flush().await;
    assert_eq!(*ran.lock().unwrap(), ["slow".to_owned(), "fast".to_owned()]);
}

/// Output posted into a closed connection is lost, so it waits instead.
#[tokio::test]
async fn nothing_is_attempted_while_the_connection_is_down() {
    let (box_, _gaps, _notes, _lines) = outbox(DEFAULT_MAX_BUFFERED);
    let ran = Arc::new(Mutex::new(Vec::new()));

    box_.set_connected(false);
    box_.enqueue(recording(&ran, "held"));
    box_.flush().await;
    assert_eq!(*ran.lock().unwrap(), Vec::<String>::new());

    box_.set_connected(true);
    box_.flush().await;
    assert_eq!(*ran.lock().unwrap(), ["held".to_owned()]);
}

/// A task that fails is tried again in place after a wait, with no reconnect
/// needed: a request that timed out with the gateway up must not leave the
/// thread silent, and the task behind it must not overtake it.
#[tokio::test(start_paused = true)]
async fn a_failed_task_is_tried_again_in_place_after_a_growing_wait() {
    let (box_, _gaps, _notes, lines) = outbox(DEFAULT_MAX_BUFFERED);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let failures = Arc::new(Mutex::new(3_usize));

    let first_attempts = Arc::clone(&attempts);
    box_.enqueue(task(move || {
        let attempts = Arc::clone(&first_attempts);
        let failures = Arc::clone(&failures);
        async move {
            attempts.lock().unwrap().push("first".to_owned());
            let mut left = failures.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return failed("the request timed out");
            }
            Ok(())
        }
    }));
    box_.enqueue(recording(&attempts, "second"));
    let started = tokio::time::Instant::now();
    box_.flush().await;

    assert_eq!(
        *attempts.lock().unwrap(),
        ["first", "first", "first", "first", "second"].map(str::to_owned)
    );
    assert_eq!(started.elapsed(), Duration::from_secs(1 + 2 + 4));
    let retries = lines
        .lock()
        .unwrap()
        .iter()
        .filter(|(level, line)| *level == LogLevel::Warn && line.contains("tried again"))
        .count();
    assert_eq!(retries, 3, "every retry is logged");

    // A success starts the wait over.
    let again = Arc::new(Mutex::new(true));
    box_.enqueue(task(move || {
        let again = Arc::clone(&again);
        async move {
            if std::mem::replace(&mut *again.lock().unwrap(), false) {
                return failed("the request timed out");
            }
            Ok(())
        }
    }));
    let restarted = tokio::time::Instant::now();
    box_.flush().await;
    assert_eq!(restarted.elapsed(), Duration::from_secs(1));
}

/// A failed task waiting for its retry is not tried while the gateway is
/// down, and runs once it is back.
#[tokio::test(start_paused = true)]
async fn a_failed_task_waits_out_a_disconnect() {
    let (box_, _gaps, _notes, _lines) = outbox(DEFAULT_MAX_BUFFERED);
    let attempts = Arc::new(Mutex::new(0_usize));
    let counted = Arc::clone(&attempts);
    box_.enqueue(task(move || {
        let attempts = Arc::clone(&counted);
        async move {
            let mut count = attempts.lock().unwrap();
            *count += 1;
            if *count == 1 {
                return failed("the gateway went away");
            }
            Ok(())
        }
    }));
    settle().await;
    assert_eq!(*attempts.lock().unwrap(), 1);

    box_.set_connected(false);
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(*attempts.lock().unwrap(), 1, "nothing is tried while down");
    assert_eq!(box_.pending(), 1, "the failed task is kept");

    box_.set_connected(true);
    box_.flush().await;
    assert_eq!(*attempts.lock().unwrap(), 2);
    assert_eq!(box_.pending(), 0);
}

/// A task the service has refused for good is dropped, not left to hold up
/// every task behind it: an edit to a message that is gone stays impossible
/// however long the connection waits.
#[tokio::test]
async fn a_permanent_failure_is_dropped_and_the_rest_go_on() {
    let (box_, _gaps, notes, lines) = outbox(DEFAULT_MAX_BUFFERED);
    let attempts = Arc::new(Mutex::new(Vec::new()));

    let first_attempts = Arc::clone(&attempts);
    box_.enqueue(task(move || {
        let attempts = Arc::clone(&first_attempts);
        async move {
            attempts.lock().unwrap().push("first".to_owned());
            Err(Box::new(super::PermanentFailure(
                "404: the message is gone".to_owned(),
            )) as TaskError)
        }
    }));
    box_.enqueue(recording(&attempts, "second"));
    box_.flush().await;

    assert_eq!(
        *attempts.lock().unwrap(),
        ["first".to_owned(), "second".to_owned()],
        "the task behind the dead one still ran"
    );
    assert_eq!(
        *notes.lock().unwrap(),
        ["404: the message is gone".to_owned()]
    );
    let said = lines
        .lock()
        .unwrap()
        .iter()
        .map(|(_, line)| line.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(said.contains("cannot succeed"));
    assert!(said.contains("404: the message is gone"));

    // The outbox is not paused: work enqueued now runs without a reconnect.
    box_.enqueue(recording(&attempts, "third"));
    box_.flush().await;
    assert_eq!(
        *attempts.lock().unwrap(),
        ["first".to_owned(), "second".to_owned(), "third".to_owned()]
    );
}

/// A permanent failure in announcing a gap is given up on rather than
/// attempted again on every drain after it, and the tasks behind the failed
/// announcement still run: giving up is not the outbox pausing.
#[tokio::test]
async fn a_gap_that_cannot_be_announced_is_not_retried_forever() {
    let lines: Lines = Arc::new(Mutex::new(Vec::new()));
    let logged = Arc::clone(&lines);
    let announce: super::AnnounceDrops = Arc::new(|_count| {
        Box::pin(async {
            Err(Box::new(super::PermanentFailure(
                "the thread is gone for good".to_owned(),
            )) as TaskError)
        })
    });
    let reporter: super::AnnounceFailed = Arc::new(|_detail| Box::pin(async { Ok(()) }));
    let box_ = Outbox::new(logger(&logged), announce, reporter, 1);
    let ran = Arc::new(Mutex::new(Vec::new()));

    box_.set_connected(false);
    // The buffer bound drops the first; the second is what must still run.
    box_.enqueue(recording(&ran, "first"));
    box_.enqueue(recording(&ran, "second"));
    box_.set_connected(true);
    box_.flush().await;
    box_.flush().await;

    assert_eq!(
        *ran.lock().unwrap(),
        ["second".to_owned()],
        "the task behind the failed announcement ran"
    );
    let said = lines
        .lock()
        .unwrap()
        .iter()
        .filter(|(level, line)| {
            *level == LogLevel::Warn && line.contains("reporting dropped messages")
        })
        .count();
    assert_eq!(said, 1, "the failed announcement is not attempted again");
}

/// A disconnected daemon must not grow without limit.
#[tokio::test]
async fn a_full_buffer_drops_the_oldest_and_keeps_the_newest() {
    let (box_, gaps, _notes, _lines) = outbox(3);
    let ran = Arc::new(Mutex::new(Vec::new()));

    box_.set_connected(false);
    for index in 1..=5 {
        let ran = Arc::clone(&ran);
        box_.enqueue(task(move || {
            let ran = Arc::clone(&ran);
            async move {
                ran.lock().unwrap().push(index);
                Ok(())
            }
        }));
    }
    assert_eq!(box_.pending(), 3);
    assert_eq!(box_.dropped_count(), 2);

    box_.set_connected(true);
    box_.flush().await;

    assert_eq!(*ran.lock().unwrap(), [3, 4, 5]);
    // A truncated conversation is never passed off as a complete one.
    assert_eq!(*gaps.lock().unwrap(), [2]);
}

#[tokio::test]
async fn a_gap_is_announced_once_not_on_every_drain_after_it() {
    let (box_, gaps, _notes, _lines) = outbox(1);

    box_.set_connected(false);
    for _ in 0..3 {
        box_.enqueue(task(|| async { Ok(()) }));
    }
    box_.set_connected(true);
    box_.flush().await;
    box_.flush().await;
    box_.enqueue(task(|| async { Ok(()) }));
    box_.flush().await;

    assert_eq!(*gaps.lock().unwrap(), [2]);
}

#[tokio::test]
async fn closing_discards_what_is_queued_and_takes_nothing_more() {
    let (box_, _gaps, _notes, _lines) = outbox(DEFAULT_MAX_BUFFERED);
    let ran = Arc::new(Mutex::new(Vec::new()));

    box_.set_connected(false);
    box_.enqueue(recording(&ran, "queued"));
    box_.close();
    box_.enqueue(recording(&ran, "after"));

    box_.set_connected(true);
    box_.flush().await;

    assert_eq!(*ran.lock().unwrap(), Vec::<String>::new());
    assert!(box_.is_closed());
    assert_eq!(box_.pending(), 0);
}

/// A caller must not see an empty-looking outbox while a drain is in flight.
#[tokio::test]
async fn flushing_waits_for_a_drain_already_running() {
    let (box_, _gaps, _notes, _lines) = outbox(DEFAULT_MAX_BUFFERED);
    let ran = Arc::new(Mutex::new(Vec::new()));
    let release = Arc::new(Notify::new());

    box_.enqueue(recording_slow(&ran, &release));
    let flushing = box_.flush();
    release.notify_one();
    flushing.await;

    assert_eq!(*ran.lock().unwrap(), ["slow".to_owned()]);
}

#[tokio::test(start_paused = true)]
async fn a_failure_to_announce_a_gap_is_reported_and_not_lost() {
    let lines: Lines = Arc::new(Mutex::new(Vec::new()));
    let logged = Arc::clone(&lines);
    let gaps: Gaps = Arc::new(Mutex::new(Vec::new()));
    let announced = Arc::clone(&gaps);
    let failing = Arc::new(Mutex::new(true));
    let announce: super::AnnounceDrops = Arc::new(move |count| {
        let gaps = Arc::clone(&announced);
        let failing = Arc::clone(&failing);
        Box::pin(async move {
            if std::mem::replace(&mut *failing.lock().unwrap(), false) {
                return failed("the request timed out");
            }
            gaps.lock().unwrap().push(count);
            Ok(())
        })
    });
    let reporter: super::AnnounceFailed = Arc::new(|_detail| Box::pin(async { Ok(()) }));
    let box_ = Outbox::new(logger(&logged), announce, reporter, 1);

    box_.set_connected(false);
    box_.enqueue(task(|| async { Ok(()) }));
    box_.enqueue(task(|| async { Ok(()) }));
    box_.set_connected(true);
    box_.flush().await;

    let said = lines
        .lock()
        .unwrap()
        .iter()
        .map(|(_, line)| line.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(said.contains("reporting dropped messages failed; it is tried again"));
    assert_eq!(
        *gaps.lock().unwrap(),
        [1],
        "the gap is announced once it can be"
    );
    assert_eq!(box_.pending(), 0);
}

#[tokio::test]
async fn a_followed_outbox_picks_back_up_when_the_connection_returns() {
    let (connection, watching) = tokio::sync::watch::channel(true);
    let (box_, _gaps, _notes, _lines) = outbox(8);
    box_.follow(watching);
    let ran = Arc::new(Mutex::new(Vec::new()));

    let _ = connection.send(false);
    settle().await;
    box_.enqueue(recording(&ran, "held"));
    settle().await;
    assert!(ran.lock().unwrap().is_empty(), "nothing runs while down");
    assert_eq!(box_.pending(), 1);

    let _ = connection.send(true);
    settle().await;

    assert_eq!(*ran.lock().unwrap(), ["held".to_owned()]);
    assert_eq!(
        box_.pending(),
        0,
        "the buffer drains when the gateway is back"
    );
}

/// A wait for delivery covers what was queued before it and nothing after,
/// and ends once that work is over, including work given up on for good.
#[tokio::test]
async fn settling_waits_for_what_was_queued_before_it() {
    let (box_, _gaps, _notes, _lines) = outbox(DEFAULT_MAX_BUFFERED);
    let ran = Arc::new(Mutex::new(Vec::new()));
    let release = Arc::new(Notify::new());
    box_.enqueue(recording_slow(&ran, &release));
    box_.enqueue(task(|| async {
        Err(Box::new(super::PermanentFailure("refused".to_owned())) as TaskError)
    }));
    let settled = tokio::spawn(box_.settled());
    let later = release.clone();
    box_.enqueue(task(move || {
        let later = Arc::clone(&later);
        async move {
            later.notified().await;
            Ok(())
        }
    }));
    settle().await;
    assert!(!settled.is_finished(), "the slow task is not over yet");

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), settled)
        .await
        .expect("the wait ends without the task queued after it")
        .expect("the wait does not panic");
    assert_eq!(*ran.lock().unwrap(), ["slow".to_owned()]);
}

/// A task that keeps failing for a passing reason is not delivered, so a
/// wait on it does not end.
#[tokio::test(start_paused = true)]
async fn settling_does_not_count_a_task_still_being_retried() {
    let (box_, _gaps, _notes, _lines) = outbox(DEFAULT_MAX_BUFFERED);
    box_.enqueue(task(|| async { failed("the request timed out") }));
    let settled = tokio::spawn(box_.settled());
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(!settled.is_finished());

    box_.close();
    settled.await.expect("a closed outbox ends the wait");
}

/// Work dropped because the buffer was full is over, so a wait on it ends.
#[tokio::test]
async fn settling_counts_work_dropped_from_a_full_buffer() {
    let (box_, _gaps, _notes, _lines) = outbox(1);
    box_.set_connected(false);
    box_.enqueue(task(|| async { Ok(()) }));
    let settled = tokio::spawn(box_.settled());
    box_.enqueue(task(|| async { Ok(()) }));
    tokio::time::timeout(Duration::from_secs(1), settled)
        .await
        .expect("the dropped task is over")
        .expect("the wait does not panic");
}

/// A message keeps its key across retries of its task, so the service can
/// tell a repeat from a new message, and two different messages never share
/// one.
#[tokio::test(start_paused = true)]
async fn a_retried_task_asks_for_the_same_keys_again() {
    let (box_, _gaps, _notes, _lines) = outbox(DEFAULT_MAX_BUFFERED);
    let keys = Arc::new(Mutex::new(Vec::new()));
    let tries = Arc::new(Mutex::new(0_usize));

    let first_keys = Arc::clone(&keys);
    box_.enqueue(task(move || {
        let keys = Arc::clone(&first_keys);
        let tries = Arc::clone(&tries);
        async move {
            let pair = (super::message_key(&"part"), super::message_key(&"part"));
            keys.lock().unwrap().push(pair);
            let mut count = tries.lock().unwrap();
            *count += 1;
            if *count == 1 {
                return failed("the answer was lost");
            }
            Ok(())
        }
    }));
    let other_keys = Arc::clone(&keys);
    box_.enqueue(task(move || {
        let keys = Arc::clone(&other_keys);
        async move {
            keys.lock()
                .unwrap()
                .push((super::message_key(&"part"), None));
            Ok(())
        }
    }));
    box_.flush().await;

    let keys = keys.lock().unwrap().clone();
    let [(first, second), (retried_first, retried_second), (other, _)] = keys[..] else {
        panic!("three attempts ran: {keys:?}");
    };
    assert!(first.is_some());
    assert_eq!((first, second), (retried_first, retried_second));
    assert_ne!(first, second, "two messages of one task differ");
    assert_ne!(first, other, "the same words from another task differ");
    assert_eq!(super::message_key(&"part"), None, "no key outside a task");
}

#[tokio::test]
async fn a_closed_outbox_stops_following() {
    let (connection, watching) = tokio::sync::watch::channel(true);
    let (box_, _gaps, _notes, _lines) = outbox(8);
    box_.follow(watching);
    box_.close();
    settle().await;

    let _ = connection.send(false);
    settle().await;

    assert!(box_.is_closed());
    assert_eq!(connection.receiver_count(), 0, "the follower let go");
}
