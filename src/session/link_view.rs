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
//! from the link protocol: under overflow a live display event is dropped,
//! while a durable event is reported so replay can recover it.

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
    pending: VecDeque<SessionEvent>,
    limit: usize,
    overflow: usize,
    closed: bool,
}

impl LinkQueue {
    /// Creates a queue that holds at most `limit` events.
    ///
    /// A limit of zero would drop every event, so it reads as one.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        let limit = limit.max(1);
        Self {
            state: Arc::new(Mutex::new(QueueState {
                pending: VecDeque::with_capacity(limit),
                limit,
                overflow: 0,
                closed: false,
            })),
            arriving: Arc::new(Notify::new()),
            wake: Arc::new(Notify::new()),
        }
    }

    /// Creates a queue with the default bound.
    #[must_use]
    pub fn with_default_limit() -> Self {
        Self::new(DEFAULT_QUEUE_LIMIT)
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
                if let Some(event) = state.pending.pop_front() {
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
        std::mem::take(&mut self.state.lock().expect("the link queue lock").pending).into()
    }

    /// Takes at most `limit` events waiting now, leaving the rest queued.
    ///
    /// A writer that serves several sessions uses a bounded batch so one
    /// session with a full queue cannot hold the others behind its backlog.
    #[must_use]
    pub fn drain_up_to(&self, limit: usize) -> Vec<SessionEvent> {
        let mut state = self.state.lock().expect("the link queue lock");
        let count = limit.min(state.pending.len());
        state.pending.drain(..count).collect()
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

    /// How many events were refused because the queue was full.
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
            Some(SessionEvent::Attachment { .. })
        )
    }

    /// Whether `close` has been called on the shared queue.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.state.lock().expect("the link queue lock").closed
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
    /// Returns false when the queue is full. The caller decides what the
    /// class of a refused event requires: a durable event must be reported
    /// so replay can recover it, while a live display event may be dropped.
    #[must_use]
    pub fn try_send(&self, event: SessionEvent) -> bool {
        let mut state = self.state.lock().expect("the link queue lock");
        if state.pending.len() >= state.limit {
            state.overflow += 1;
            return false;
        }
        state.pending.push_back(event);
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

    /// Creates a view and the queue its writer drains, with a named bound.
    #[must_use]
    pub fn paired(limit: usize) -> (Self, LinkQueue) {
        let queue = LinkQueue::new(limit);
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
            Err(Box::new(std::io::Error::other(
                "the link queue is full and the event must be replayed",
            )) as ViewError)
        };
        Box::pin(std::future::ready(result))
    }
}

#[cfg(test)]
mod tests;
