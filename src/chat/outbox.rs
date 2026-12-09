//! Per-thread ordered work queue that survives a disconnect.
//!
//! Acting straight from an event handler loses ordering the moment two
//! actions overlap, and loses output entirely across a reconnect. Everything
//! a session does to its thread goes through one of these instead: a single
//! chain per thread, buffered while the connection is down, and bounded so a
//! disconnected daemon cannot grow without limit.
//!
//! The queue holds tasks rather than strings because a thread both sends new
//! messages and edits the one it is building up, and those must stay in order
//! with respect to each other.
//!
//! Rate limiting is left to the chat library, which already queues and
//! respects the retry interval. This exists for ordering, for surviving a
//! disconnect, and for bounding memory.
//!
//! A task that fails for a reason other than the service refusing it stays
//! at the head of the queue and is tried again after a growing wait. Each
//! attempt runs knowing which task it is, so a message it sends can carry a
//! key that is the same on every attempt, and the service can tell a retry
//! of a message it already took from a new one. Only
//! the gateway going down pauses the queue: a failed request with the
//! gateway up says nothing about when the gateway will next change, so
//! waiting for that change could hold a thread silent for good.

use std::cell::Cell;
use std::collections::VecDeque;
use std::future::Future;
use std::hash::{BuildHasher, Hash, RandomState};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::{Mutex as AsyncMutex, Notify, watch};

use crate::log::{LogValue, Logger, fields};

/// Why a task gave up, in words worth a log line.
pub type TaskError = Box<dyn std::error::Error + Send + Sync>;

/// A task failure that running the task again cannot fix, carrying what
/// happened for the log and the thread's notice.
///
/// The chat service answers some requests with a decision rather than an
/// outage: a message that is gone stays gone, and text it refuses stays
/// refused. The outbox drops a task that failed this way with a notice
/// instead of waiting out a reconnect that cannot help.
#[derive(Debug)]
pub struct PermanentFailure(pub String);

impl std::fmt::Display for PermanentFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PermanentFailure {}

/// One unit of work against a thread. A task that fails is kept so it can be
/// run again in place, so the closure is one that can be called many times,
/// unless it fails with a [`PermanentFailure`], in which
/// case it is dropped and the tasks behind it go on.
pub type OutboxTask =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send>> + Send>;

/// How many tasks a disconnected outbox holds before it starts dropping.
pub const DEFAULT_MAX_BUFFERED: usize = 500;

/// The first wait before a failed task is tried again. Each failure in a row
/// doubles it, up to [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(1);

/// The longest wait between two tries of a failed task.
const RETRY_MAX: Duration = Duration::from_secs(60);

/// Numbers every task any outbox in this process queues.
static NEXT_TASK: AtomicU64 = AtomicU64::new(1);

tokio::task_local! {
    /// The queued task an attempt belongs to, and how many messages this
    /// attempt has asked a key for.
    static ATTEMPT: (u64, Cell<u64>);
}

/// A key for the next message the running outbox task sends, or nothing
/// outside one.
///
/// The key is the same on every attempt of that task for the message at the
/// same place with the same `content`, and differs otherwise. A task's ids
/// restart with the process, so the key is also salted per process, and a
/// key from before a restart cannot match one after it.
pub fn message_key(content: &impl Hash) -> Option<u64> {
    static SALT: OnceLock<RandomState> = OnceLock::new();
    ATTEMPT
        .try_with(|(task, sent)| {
            let place = sent.get();
            sent.set(place + 1);
            SALT.get_or_init(RandomState::new)
                .hash_one((*task, place, content))
        })
        .ok()
}

/// Runs one attempt of task `id`, so what it sends can ask for its keys.
async fn attempt<F: Future>(id: u64, run: F) -> F::Output {
    ATTEMPT.scope((id, Cell::new(0)), run).await
}

fn next_task() -> u64 {
    NEXT_TASK.fetch_add(1, Ordering::Relaxed)
}

/// Announces a gap to the thread, so a truncated conversation is never passed
/// off as a complete one.
pub type AnnounceDrops =
    Arc<dyn Fn(usize) -> Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send>> + Send + Sync>;

/// Says, in the thread, that a piece of output was dropped for good, so the
/// silence is not read as there having been nothing to say.
///
/// Best effort: a notice that cannot be delivered is logged, not retried,
/// since the work it named is already gone and holding the queue open for
/// it would hold back everything behind it.
pub type AnnounceFailed = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send>> + Send + Sync,
>;

struct Inner {
    buffer: VecDeque<(u64, OutboxTask)>,
    connected: bool,
    dropped: usize,
    announced: usize,
    closed: bool,
    /// Tasks ever queued, which a wait for delivery counts up to.
    enqueued: u64,
    /// The task number the gap being announced runs under, kept across its
    /// retries.
    gap_task: Option<u64>,
}

/// An ordered, buffered work queue for one thread.
pub struct Outbox {
    state: Arc<Mutex<Inner>>,
    /// Woken when the outbox closes, so a follower stops watching with it.
    closed_signal: Arc<Notify>,
    /// Tasks that are over: run, given up on, or discarded. Never more than
    /// were queued.
    finished: Arc<watch::Sender<u64>>,
    // Held while a drain runs, so a flush waits for one already in flight
    // rather than starting a second.
    draining: Arc<AsyncMutex<()>>,
    log: Logger,
    announce_drops: AnnounceDrops,
    announce_failed: AnnounceFailed,
    max_buffered: usize,
}

impl Clone for Outbox {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            closed_signal: Arc::clone(&self.closed_signal),
            finished: Arc::clone(&self.finished),
            draining: Arc::clone(&self.draining),
            log: self.log.clone(),
            announce_drops: Arc::clone(&self.announce_drops),
            announce_failed: Arc::clone(&self.announce_failed),
            max_buffered: self.max_buffered,
        }
    }
}

impl Outbox {
    /// An outbox for one thread.
    pub fn new(
        log: Logger,
        announce_drops: AnnounceDrops,
        announce_failed: AnnounceFailed,
        max_buffered: usize,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(Inner {
                buffer: VecDeque::new(),
                connected: true,
                dropped: 0,
                announced: 0,
                closed: false,
                enqueued: 0,
                gap_task: None,
            })),
            closed_signal: Arc::new(Notify::new()),
            finished: Arc::new(watch::channel(0).0),
            draining: Arc::new(AsyncMutex::new(())),
            log,
            announce_drops,
            announce_failed,
            max_buffered,
        }
    }

    /// Tasks waiting to run.
    #[allow(
        dead_code,
        reason = "read by this module's tests, which assert on state the daemon never asks for"
    )]
    pub fn pending(&self) -> usize {
        self.state.lock().expect("the outbox lock").buffer.len()
    }

    /// True once closed, after which nothing more will ever be sent.
    pub fn is_closed(&self) -> bool {
        self.state.lock().expect("the outbox lock").closed
    }

    /// Tasks discarded because the buffer was full.
    #[allow(
        dead_code,
        reason = "read by this module's tests, which assert on state the daemon never asks for"
    )]
    pub fn dropped_count(&self) -> usize {
        self.state.lock().expect("the outbox lock").dropped
    }

    /// Queues a task. Order is preserved against every other queued task.
    pub fn enqueue(&self, task: OutboxTask) {
        let mut state = self.state.lock().expect("the outbox lock");
        if state.closed {
            return;
        }

        // Drop oldest: the newest output is the part a reader still cares
        // about. The count is kept outside the buffer so announcing a gap can
        // never itself push the buffer over its bound.
        while state.buffer.len() >= self.max_buffered {
            state.buffer.pop_front();
            state.dropped += 1;
            self.finish();
        }

        state.enqueued += 1;
        state.buffer.push_back((next_task(), task));
        drop(state);
        self.drain_soon();
    }

    /// Marks the gateway up or down. While down, tasks buffer instead of
    /// being attempted, and the order they were queued in is preserved for
    /// the flush.
    pub fn set_connected(&self, connected: bool) {
        let was_connected = {
            let mut state = self.state.lock().expect("the outbox lock");
            std::mem::replace(&mut state.connected, connected)
        };
        if connected && !was_connected {
            self.drain_soon();
        }
    }

    /// Follows a connection, buffering while it is down and draining when it
    /// comes back.
    ///
    /// The watch is the fan-out: no register of live threads has to be kept,
    /// and the follower ends with the outbox rather than outliving it.
    pub fn follow(&self, mut connection: watch::Receiver<bool>) {
        let this = self.clone();
        let closed = Arc::clone(&self.closed_signal);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = closed.notified() => return,
                    changed = connection.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                }
                if this.is_closed() {
                    return;
                }
                let connected = *connection.borrow();
                this.set_connected(connected);
            }
        });
    }

    /// Waits for everything queued so far to run.
    ///
    /// Waits for a drain already in progress rather than starting over it, so
    /// a caller cannot observe an empty-looking outbox while a drain is
    /// mid-flight.
    pub async fn flush(&self) {
        let _guard = self.draining.lock().await;
        self.drain().await;
    }

    /// A wait for every task queued before this call to be over: run, given
    /// up on, or discarded.
    ///
    /// The tasks are counted when this is called, not when the wait is first
    /// polled, so work queued afterwards is not waited for. A task that keeps
    /// failing for a passing reason is not over, so neither is the wait.
    pub fn settled(&self) -> impl Future<Output = ()> + Send + 'static {
        let target = self.state.lock().expect("the outbox lock").enqueued;
        let mut finished = self.finished.subscribe();
        async move {
            let _ = finished.wait_for(|count| *count >= target).await;
        }
    }

    /// Stops accepting work and discards anything still queued.
    pub fn close(&self) {
        {
            let mut state = self.state.lock().expect("the outbox lock");
            state.closed = true;
            state.buffer.clear();
            self.finished.send_replace(state.enqueued);
        }
        self.closed_signal.notify_waiters();
    }

    /// Drops every task still queued, counting each as over, and returns
    /// how many. A task already running is left to finish.
    pub fn discard(&self) -> usize {
        let mut state = self.state.lock().expect("the outbox lock");
        let dropped = state.buffer.len();
        state.buffer.clear();
        self.finished
            .send_modify(|count| *count += u64::try_from(dropped).unwrap_or(u64::MAX));
        dropped
    }

    /// Counts one task as over.
    fn finish(&self) {
        self.finished.send_modify(|count| *count += 1);
    }

    /// Starts a drain in the background, if one is not already running.
    fn drain_soon(&self) {
        if !self.state.lock().expect("the outbox lock").connected {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let _guard = this.draining.lock().await;
            this.drain().await;
        });
    }

    /// Runs queued tasks until the buffer empties, the connection drops, or
    /// the queue is closed.
    ///
    /// A failed announcement or task is tried again in place after a wait
    /// that grows with each failure in a row, so the order holds and a
    /// request that timed out does not leave the thread silent.
    async fn drain(&self) {
        let mut wait = RETRY_FIRST;
        loop {
            let gap = {
                let mut state = self.state.lock().expect("the outbox lock");
                if state.closed || !state.connected {
                    return;
                }
                if state.dropped > state.announced {
                    let id = *state.gap_task.get_or_insert_with(next_task);
                    Some((id, state.dropped - state.announced))
                } else {
                    None
                }
            };

            if let Some((id, gap)) = gap {
                match attempt(id, (self.announce_drops)(gap)).await {
                    Ok(()) => {
                        let mut state = self.state.lock().expect("the outbox lock");
                        state.announced = state.dropped;
                        state.gap_task = None;
                        wait = RETRY_FIRST;
                    }
                    Err(error) => {
                        if error.is::<PermanentFailure>() {
                            // Saying it will keep failing the same way, so
                            // the gap is given up on rather than attempted
                            // again on every drain.
                            self.log.warn(
                                "reporting dropped messages cannot succeed; the report is given up on",
                                &fields([("detail", LogValue::from(error.to_string()))]),
                            );
                            let mut state = self.state.lock().expect("the outbox lock");
                            state.announced = state.dropped;
                            state.gap_task = None;
                        } else {
                            self.log.warn(
                                "reporting dropped messages failed; it is tried again",
                                &fields([
                                    ("detail", LogValue::from(error.to_string())),
                                    ("waitMs", LogValue::from(millis(wait))),
                                ]),
                            );
                            wait = self.back_off(wait).await;
                        }
                    }
                }
                continue;
            }

            let head = self
                .state
                .lock()
                .expect("the outbox lock")
                .buffer
                .pop_front();
            let Some((id, task)) = head else { return };
            if let Err(error) = attempt(id, task()).await {
                if error.is::<PermanentFailure>() {
                    // Running it again would fail the same way, so it is
                    // dropped rather than left to hold up every task behind
                    // it, and the thread is told what went missing.
                    self.log.warn(
                        "a thread action cannot succeed, so it is dropped and the rest go on",
                        &fields([("detail", LogValue::from(error.to_string()))]),
                    );
                    self.finish();
                    if let Err(notice) = (self.announce_failed)(error.to_string()).await {
                        self.log.warn(
                            "saying the dropped action failed could not be posted",
                            &fields([("detail", LogValue::from(notice.to_string()))]),
                        );
                    }
                    continue;
                }
                // Left at the head so ordering holds across the wait.
                self.log.warn(
                    "a thread action failed; it is tried again",
                    &fields([
                        ("detail", LogValue::from(error.to_string())),
                        ("waitMs", LogValue::from(millis(wait))),
                    ]),
                );
                self.state
                    .lock()
                    .expect("the outbox lock")
                    .buffer
                    .push_front((id, task));
                wait = self.back_off(wait).await;
                continue;
            }
            self.finish();
            wait = RETRY_FIRST;
        }
    }

    /// Waits before a retry and returns the wait for the next failure in a
    /// row.
    async fn back_off(&self, wait: Duration) -> Duration {
        tokio::time::sleep(wait).await;
        (wait * 2).min(RETRY_MAX)
    }
}

fn millis(wait: Duration) -> u64 {
    u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
