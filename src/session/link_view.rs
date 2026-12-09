//! A session view that puts events on a queue instead of sending them.
//!
//! A node delivers a session's events over a link shared by every session on
//! the host. If the session had to wait for that link, a slow or blocked
//! writer would stall the turn that produced the events. This view only copies
//! an event into a bounded queue and returns. The node's link writer drains
//! the queues.
//!
//! Each event is queued with the sequence the session's log gave it, at the
//! moment the log gives it, so the link and a replay from the log number every
//! event the same way. Event classes come from the link protocol: under
//! overflow a live display event is dropped and counted, while a durable event
//! marks the queue as behind so the writer recovers it from the log. The queue
//! holds at most a named number of events and a named number of bytes, so
//! neither a busy turn nor a large upload can pin unbounded memory on the
//! node.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use crate::node::protocol::{SessionViewClass, class_of};
use crate::session::event::SessionEvent;
use crate::session::views::{SessionView, ViewError};

/// Events held for one session before the writer drains them.
pub const DEFAULT_QUEUE_LIMIT: usize = 256;

/// Bytes held for one session before the writer drains them.
///
/// Four MiB bounds the memory a session can pin while the node-level writer
/// is behind, including the bytes of an upload it has not sent yet.
pub const DEFAULT_QUEUE_BYTES: usize = 4 * 1024 * 1024;

/// Charge for the fields of an event that do not grow with its payload.
const EVENT_OVERHEAD: usize = 64;

/// Estimates the memory an event holds while it waits in a queue.
///
/// A large upload dominates the bound, and long posts are next. Measuring the
/// lengths of the fields avoids serializing an event, which would allocate a
/// second copy of an upload on the session's path.
fn queued_bytes(event: &SessionEvent) -> usize {
    let payload = match event {
        SessionEvent::Post { text, card } => {
            text.len()
                + card.as_ref().map_or(0, |card| {
                    card.title.len()
                        + card.description.len()
                        + card
                            .fields
                            .iter()
                            .map(|field| field.name.len() + field.value.len())
                            .sum::<usize>()
                        + card.footer.as_ref().map_or(0, String::len)
                        + card
                            .pages
                            .iter()
                            .map(|page| page.label.len() + page.description.len())
                            .sum::<usize>()
                })
        }
        SessionEvent::Prompt { text, .. }
        | SessionEvent::Aside { text, .. }
        | SessionEvent::Notice { text, .. }
        | SessionEvent::Thinking { text }
        | SessionEvent::Activity { line: text, .. } => text.len(),
        SessionEvent::Question { text, title, .. } => text.len() + title.len(),
        SessionEvent::Reply { text, command, .. } => text.len() + command.len(),
        SessionEvent::ToolResult { result } => result.output.len() + result.name.len(),
        SessionEvent::Delegation { delegated } => delegated.question.len(),
        SessionEvent::Diff { body, .. } => body.len(),
        SessionEvent::Attachment { name, .. } => name.len(),
        SessionEvent::Upload { bytes, .. } => bytes.len(),
        SessionEvent::Waiting { text } => text.as_ref().map_or(0, String::len),
        SessionEvent::Reaction { message_id, .. } => message_id.len(),
        SessionEvent::Usage { .. }
        | SessionEvent::Busy { .. }
        | SessionEvent::BackgroundAgents { .. }
        | SessionEvent::BeginTurn { .. }
        | SessionEvent::Hush
        | SessionEvent::Close { .. } => 0,
    };
    EVENT_OVERHEAD.saturating_add(payload)
}

/// A queue of sequenced events waiting for the node-level writer.
///
/// The sending half is cheap and clonable. The queue itself is handed to the
/// writer, which drains it without holding up a session. Both halves are
/// `Send`, so a view can be attached to a fan-out driven from any task.
#[derive(Debug, Clone)]
pub struct LinkQueue {
    state: Arc<Mutex<QueueState>>,
    wake: Arc<Notify>,
}

/// What the two halves of a queue share.
#[derive(Debug)]
struct QueueState {
    pending: VecDeque<(u64, SessionEvent, usize)>,
    limit: usize,
    byte_limit: usize,
    queued_bytes: usize,
    overflow: usize,
    behind: bool,
    closed: bool,
}

impl LinkQueue {
    /// Creates a queue with explicit event and byte bounds.
    ///
    /// Zero bounds would drop every event, so each reads as one.
    #[must_use]
    pub fn with_limits(limit: usize, byte_limit: usize) -> Self {
        let limit = limit.max(1);
        let byte_limit = byte_limit.max(1);
        let capacity = limit.min(DEFAULT_QUEUE_LIMIT);
        Self {
            state: Arc::new(Mutex::new(QueueState {
                pending: VecDeque::with_capacity(capacity),
                limit,
                byte_limit,
                queued_bytes: 0,
                overflow: 0,
                behind: false,
                closed: false,
            })),
            wake: Arc::new(Notify::new()),
        }
    }

    /// Creates a queue bounded by event count only.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self::with_limits(limit, usize::MAX)
    }

    /// Creates a queue with the default bounds.
    #[must_use]
    pub fn with_default_limit() -> Self {
        Self::with_limits(DEFAULT_QUEUE_LIMIT, DEFAULT_QUEUE_BYTES)
    }

    /// The sending half, for the view a session reports through.
    #[must_use]
    pub fn sender(&self) -> LinkSender {
        LinkSender {
            state: Arc::clone(&self.state),
            wake: Arc::clone(&self.wake),
        }
    }

    /// Takes every queued event, oldest first, with its log sequence.
    #[must_use]
    pub fn drain(&self) -> Vec<(u64, SessionEvent)> {
        self.drain_up_to(usize::MAX)
    }

    /// Takes at most `limit` queued events, oldest first.
    #[must_use]
    pub fn drain_up_to(&self, limit: usize) -> Vec<(u64, SessionEvent)> {
        let mut state = self.state.lock().expect("the link queue lock");
        let count = limit.min(state.pending.len());
        let drained = state.pending.drain(..count).collect::<Vec<_>>();
        for (_, _, bytes) in &drained {
            state.queued_bytes -= bytes;
        }
        drained
            .into_iter()
            .map(|(seq, event, _)| (seq, event))
            .collect()
    }

    /// How many events are queued.
    #[must_use]
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .expect("the link queue lock")
            .pending
            .len()
    }

    /// Whether no event is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many events the queue has refused since it was made.
    #[must_use]
    pub fn overflow_count(&self) -> usize {
        self.state.lock().expect("the link queue lock").overflow
    }

    /// Whether a durable event was refused since the last call, clearing it.
    ///
    /// The writer reads the session's log again when this is true, since the
    /// refused event is in the log but not in the queue.
    #[must_use]
    pub fn take_behind(&self) -> bool {
        std::mem::take(&mut self.state.lock().expect("the link queue lock").behind)
    }

    /// Whether the session behind the queue has gone.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.state.lock().expect("the link queue lock").closed
    }

    /// Waits until the queue has an event, is behind, or is closed.
    pub async fn ready(&self) {
        loop {
            let notified = self.wake.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.state.lock().expect("the link queue lock");
                if !state.pending.is_empty() || state.behind || state.closed {
                    return;
                }
            }
            notified.await;
        }
    }
}

/// The half of a queue a session sends into.
#[derive(Debug, Clone)]
pub struct LinkSender {
    state: Arc<Mutex<QueueState>>,
    wake: Arc<Notify>,
}

impl LinkSender {
    /// Queues one event under its log sequence, or refuses it when full.
    ///
    /// A refused durable event marks the queue as behind, so the writer
    /// recovers it from the log. A refused live event is only counted.
    pub fn try_send(&self, seq: u64, event: SessionEvent) -> bool {
        let bytes = queued_bytes(&event);
        let mut state = self.state.lock().expect("the link queue lock");
        if state.closed {
            return false;
        }
        if state.pending.len() >= state.limit
            || bytes > state.byte_limit.saturating_sub(state.queued_bytes)
        {
            state.overflow += 1;
            if class_of(&event) == SessionViewClass::Durable {
                state.behind = true;
                drop(state);
                self.wake.notify_waiters();
            }
            return false;
        }
        state.queued_bytes += bytes;
        state.pending.push_back((seq, event, bytes));
        drop(state);
        self.wake.notify_waiters();
        true
    }

    /// Closes the queue once its session is gone, waking the writer.
    pub fn close(&self) {
        self.state.lock().expect("the link queue lock").closed = true;
        self.wake.notify_waiters();
    }
}

/// A view that enqueues events for the node-level writer.
///
/// It takes events from [`SessionView::logged`], which the fan-out calls under
/// its lock as the log numbers each one, so the queue holds events in log
/// order with the log's own sequences. Cloning the event is the only work
/// done there. What the fan-out shows through `observe`, including a replay
/// to a newly attached view, is ignored: the writer reads history from the
/// log instead.
pub struct LinkView {
    sender: LinkSender,
}

impl LinkView {
    /// Creates a view that sends into `queue`.
    #[must_use]
    pub fn new(queue: &LinkQueue) -> Self {
        Self {
            sender: queue.sender(),
        }
    }
}

impl SessionView for LinkView {
    fn observe<'a>(
        &'a self,
        _event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn logged(&self, seq: u64, event: &SessionEvent) {
        let _ = self.sender.try_send(seq, event.clone());
    }
}

#[cfg(test)]
mod tests;
