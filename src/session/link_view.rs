//! A session view that puts events on a queue instead of sending them.
//!
//! A node delivers a session's events over a link shared by every session on
//! the host. If the session had to wait for that link, a slow or blocked
//! writer would stall the turn that produced the events. This view only copies
//! an event into a bounded queue and returns. A writer task, which arrives in
//! later work, owns the link and drains the queues.
//!
//! The sequenced log remains the durable record, and the recorder still runs
//! synchronously in the fan-out's existing delivery, so nothing here changes
//! when an event is logged or written to the transcript. Event classes come
//! from the link protocol: under overflow a live display event is dropped and
//! counted, while a durable event closes the queue and is reported so replay
//! can recover it. The queue holds at most a named number of events and a
//! named number of bytes, so neither a busy turn nor a large upload can pin
//! unbounded memory on the node.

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
        | SessionEvent::Close { .. } => 0,
    };
    EVENT_OVERHEAD.saturating_add(payload)
}

/// A queue of events waiting for the node-level writer.
///
/// The sending half is cheap and clonable so a session can attach one view
/// per link. The receiving half is handed to the writer, where `recv` waits
/// without holding up a session. Both halves are `Send`, so a view can be
/// attached to a fan-out driven from any task.
#[derive(Debug, Clone)]
pub struct LinkQueue {
    state: Arc<Mutex<QueueState>>,
    arriving: Arc<Notify>,
    wake: Arc<Notify>,
}

/// What the two halves of a queue share.
#[derive(Debug)]
struct QueueState {
    pending: VecDeque<(SessionEvent, usize)>,
    limit: usize,
    byte_limit: usize,
    queued_bytes: usize,
    overflow: usize,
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
                closed: false,
            })),
            arriving: Arc::new(Notify::new()),
            wake: Arc::new(Notify::new()),
        }
    }

    /// Creates a queue that holds at most `limit` events, with a generous
    /// byte bound so the event bound is the one that decides.
    ///
    /// A limit of zero would drop every event, so it reads as one.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self::with_limits(limit, usize::MAX)
    }

    /// Creates a queue with the default bounds.
    #[must_use]
    pub fn with_default_limit() -> Self {
        Self::with_limits(DEFAULT_QUEUE_LIMIT, DEFAULT_QUEUE_BYTES)
    }

    /// Takes the sending half used by a view.
    #[must_use]
    pub fn sender(&self) -> LinkSender {
        LinkSender {
            state: Arc::clone(&self.state),
            arriving: Arc::clone(&self.arriving),
            wake: Arc::clone(&self.wake),
        }
    }

    /// Takes one event, waiting until one is queued.
    ///
    /// Returns `None` when `close` has been called, which tells a writer that
    /// no more sessions will send through this queue.
    pub async fn recv(&mut self) -> Option<SessionEvent> {
        loop {
            let notified = self.arriving.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.state.lock().expect("the link queue lock");
                if state.closed {
                    return None;
                }
                if let Some((event, bytes)) = state.pending.pop_front() {
                    state.queued_bytes -= bytes;
                    return Some(event);
                }
            }
            notified.await;
        }
    }

    /// Takes every event waiting now, leaving later ones for the next call.
    ///
    /// This is the seam a writer uses to drain a queue it has already been
    /// woken for, without waiting for another event.
    #[must_use]
    pub fn drain(&self) -> Vec<SessionEvent> {
        let mut state = self.state.lock().expect("the link queue lock");
        state.queued_bytes = 0;
        std::mem::take(&mut state.pending)
            .into_iter()
            .map(|(event, _)| event)
            .collect()
    }

    /// Takes at most `limit` events waiting now, leaving the rest queued.
    ///
    /// A writer that serves several sessions uses a bounded batch so one
    /// session with a full queue cannot hold the others behind its backlog.
    #[must_use]
    pub fn drain_up_to(&self, limit: usize) -> Vec<SessionEvent> {
        let mut state = self.state.lock().expect("the link queue lock");
        let count = limit.min(state.pending.len());
        let drained = state.pending.drain(..count).collect::<Vec<_>>();
        for (_, bytes) in &drained {
            state.queued_bytes -= bytes;
        }
        drained.into_iter().map(|(event, _)| event).collect()
    }

    /// How many events are waiting.
    #[must_use]
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .expect("the link queue lock")
            .pending
            .len()
    }

    /// Whether no events are waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many events were refused because a bound was reached.
    ///
    /// An overflow is counted once, whether it was a live event that was
    /// dropped or a durable event that closed the link.
    #[must_use]
    pub fn overflow_count(&self) -> usize {
        self.state.lock().expect("the link queue lock").overflow
    }

    /// Whether the next event waiting is an attachment.
    ///
    /// The writer uses this to keep an upload and the attachment kept from it
    /// adjacent on the link, without sending anything else in between.
    #[must_use]
    pub fn front_is_attachment(&self) -> bool {
        matches!(
            self.state
                .lock()
                .expect("the link queue lock")
                .pending
                .front(),
            Some((SessionEvent::Attachment { .. }, _))
        )
    }

    /// Whether the queue is closed to further events.
    ///
    /// A durable overflow closes the queue so the writer stops sending and
    /// the head relies on replay instead.
    #[must_use]
    pub fn closed(&self) -> bool {
        self.state.lock().expect("the link queue lock").closed
    }

    /// Whether the queue is closed to further events.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed()
    }

    /// Waits until an event is queued or the queue is closed.
    ///
    /// The writer waits on several of these at once. The two-step wait and
    /// recheck closes the window between looking at the queue and registering
    /// as a waiter, so an event arriving in that window is never missed.
    pub async fn ready(&self) {
        loop {
            let notified = self.wake.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.state.lock().expect("the link queue lock");
                if !state.pending.is_empty() || state.closed {
                    return;
                }
            }
            notified.await;
        }
    }
}

/// The sending half of a [`LinkQueue`], held by a [`LinkView`].
#[derive(Debug, Clone)]
pub struct LinkSender {
    state: Arc<Mutex<QueueState>>,
    arriving: Arc<Notify>,
    wake: Arc<Notify>,
}

impl LinkSender {
    /// Copies an event into the queue and returns without waiting for the
    /// writer.
    ///
    /// Returns false when either bound is reached or the queue is closed. A
    /// refused event is counted once. The caller decides what its class
    /// requires: a durable event must be reported so replay can recover it,
    /// while a live display event may be dropped.
    #[must_use]
    pub fn try_send(&self, event: SessionEvent) -> bool {
        let bytes = queued_bytes(&event);
        let mut state = self.state.lock().expect("the link queue lock");
        if state.closed
            || state.pending.len() >= state.limit
            || bytes > state.byte_limit.saturating_sub(state.queued_bytes)
        {
            state.overflow += 1;
            return false;
        }
        state.queued_bytes += bytes;
        state.pending.push_back((event, bytes));
        drop(state);
        self.arriving.notify_one();
        self.wake.notify_waiters();
        true
    }

    /// Stops the queue shared with a writer, waking a waiting `recv` or `ready`.
    pub fn close(&self) {
        let mut state = self.state.lock().expect("the link queue lock");
        state.closed = true;
        drop(state);
        self.arriving.notify_waiters();
        self.wake.notify_waiters();
    }
}

/// A view that enqueues events for the node-level writer.
///
/// Cloning the event here is the only work `observe` does. The recorder is
/// not part of this view: it stays in the fan-out's existing synchronous
/// delivery, so the log and transcript see every event before the link does.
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

    /// Creates a view and the queue its writer drains, with named bounds.
    #[must_use]
    pub fn paired(limit: usize, byte_limit: usize) -> (Self, LinkQueue) {
        let queue = LinkQueue::with_limits(limit, byte_limit);
        (Self::new(&queue), queue)
    }
}

impl SessionView for LinkView {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        let accepted = self.sender.try_send(event.clone());
        let result = if accepted || class_of(event) == SessionViewClass::Live {
            Ok(())
        } else {
            self.sender.close();
            Err(Box::new(LinkOverflow) as ViewError)
        };
        Box::pin(std::future::ready(result))
    }
}

/// The reason the link stopped carrying a session's events.
///
/// A durable event could not be queued, so the head must replay it from the
/// sequenced log rather than expect it on the live link.
#[derive(Debug)]
struct LinkOverflow;

impl std::fmt::Display for LinkOverflow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the link queue overflowed and the event must be replayed")
    }
}

impl std::error::Error for LinkOverflow {}

#[cfg(test)]
mod tests;
