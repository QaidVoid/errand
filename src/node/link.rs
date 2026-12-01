//! The node-level writer that carries queued session events onto the link.
//!
//! A session only enqueues its events ([`crate::session::link_view::LinkView`]).
//! One writer owns the link and drains every session's queue, so a slow link
//! delays frames but never a turn. The writer walks sessions in round-robin
//! order and sends at most one batch from each, so a busy session cannot keep
//! another session's events behind its own.
//!
//! Consecutive [`crate::session::event::SessionEvent::Upload`] and
//! [`crate::session::event::SessionEvent::Attachment`] events are kept
//! together. The session fan-out delivers an upload and the attachment kept
//! from it as two events in that order. When the writer sends an upload it
//! follows with that attachment before it visits the next session, so no
//! other session's frame lands between them.
//!
//! The sink is a trait so a test can collect frames in memory, or sleep to
//! stand in for a socket, without either touching the network.

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::Notify;

use crate::node::protocol::FRAME_VERSION;
use crate::node::protocol::Frame;
use crate::session::event::SessionEvent;
use crate::session::link_view::LinkQueue;

/// Where a writer sends the frames it drains.
///
/// The link bridge implements this with a framed socket. A test supplies a
/// sink that records frames or sleeps, so neither case needs a real channel.
pub trait FrameSink: Send {
    /// Sends one frame, or reports why it could not be sent.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be written.
    fn send(&mut self, frame: Frame) -> Result<(), String>;
}

impl FrameSink for Box<dyn FnMut(Frame) -> Result<(), String> + Send> {
    fn send(&mut self, frame: Frame) -> Result<(), String> {
        self(frame)
    }
}

/// One node's fair writer over its sessions' queues.
///
/// The writer holds a queue per thread id. `run` repeatedly wakes for any
/// queue that has work, then visits the ready sessions in sorted order,
/// sending one batch each and moving to the next before returning to a
/// session it already served. Sessions joined while the writer runs take
/// their turn in the same walk.
pub struct LinkWriter {
    queues: BTreeMap<String, LinkQueue>,
    joined: Arc<Notify>,
    next_seq: BTreeMap<String, u64>,
    batch: usize,
}

impl LinkWriter {
    /// How many events one session sends per turn by default.
    ///
    /// One event per turn keeps the round robin even when one session has a
    /// full queue. A caller can raise it with [`Self::with_batch`] when the
    /// link is cheap and throughput matters more than evenness.
    pub const DEFAULT_BATCH: usize = 1;

    /// Creates a writer with no sessions.
    #[must_use]
    pub fn new() -> Self {
        Self::with_batch(Self::DEFAULT_BATCH)
    }

    /// Creates a writer that sends at most `batch` events per session turn.
    ///
    /// A batch of zero reads as one so a writer always makes progress.
    #[must_use]
    pub fn with_batch(batch: usize) -> Self {
        Self {
            queues: BTreeMap::new(),
            joined: Arc::new(Notify::new()),
            next_seq: BTreeMap::new(),
            batch: batch.max(1),
        }
    }

    /// Registers a session's queue under `thread_id`.
    ///
    /// Registering a queue for a thread that already had one starts a new
    /// session under the same name: its sequence continues from the last one
    /// sent, while the old queue's remaining events are dropped.
    pub fn add(&mut self, thread_id: impl Into<String>, queue: LinkQueue) {
        let thread_id = thread_id.into();
        self.queues.insert(thread_id, queue);
        self.joined.notify_waiters();
    }

    /// How many sessions are registered.
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.queues.len()
    }

    /// Drains ready queues in round-robin order until all are closed.
    ///
    /// A closed queue with no events left is removed from the rotation. A
    /// sink failure is returned to the caller so the head can report the
    /// link instead of silently losing frames.
    ///
    /// # Errors
    ///
    /// Returns the reason a frame could not be written.
    pub async fn run(&mut self, sink: &mut dyn FrameSink) -> Result<(), String> {
        loop {
            let ids: Vec<String> = self.queues.keys().cloned().collect();
            let mut sent_any = false;
            for thread_id in ids {
                let Some(queue) = self.queues.get(&thread_id).cloned() else {
                    continue;
                };
                if queue.is_empty() {
                    if queue.is_closed() {
                        self.queues.remove(&thread_id);
                    }
                    continue;
                }
                sent_any = true;
                for event in queue.drain_up_to(self.batch) {
                    let was_upload = matches!(event, SessionEvent::Upload { .. });
                    self.send_event(&thread_id, event, sink)?;
                    if was_upload {
                        self.send_attachment_pair(&thread_id, &queue, sink)?;
                    }
                }
                if queue.is_closed() && queue.is_empty() {
                    self.queues.remove(&thread_id);
                }
            }
            if self.queues.is_empty() {
                return Ok(());
            }
            if sent_any {
                tokio::task::yield_now().await;
            } else {
                self.wait_for_work().await;
            }
        }
    }

    /// Sends one event as a sequenced frame for `thread_id`.
    fn send_event(
        &mut self,
        thread_id: &str,
        event: SessionEvent,
        sink: &mut dyn FrameSink,
    ) -> Result<(), String> {
        let seq = self.next_seq.entry(thread_id.to_owned()).or_insert(1);
        let frame = Frame::Event {
            version: FRAME_VERSION,
            thread_id: thread_id.to_owned(),
            seq: *seq,
            event,
        };
        *seq += 1;
        sink.send(frame)
    }

    /// Sends the attachment that follows an upload before any other session.
    ///
    /// The fan-out emits an upload and the attachment kept from it as two
    /// events in that order. A round robin that returned to the other queues
    /// between them would put a frame where a reader expects the pair.
    fn send_attachment_pair(
        &mut self,
        thread_id: &str,
        queue: &LinkQueue,
        sink: &mut dyn FrameSink,
    ) -> Result<(), String> {
        if queue.front_is_attachment() {
            let event = queue
                .drain_up_to(1)
                .pop()
                .expect("the front event is an attachment");
            self.send_event(thread_id, event, sink)?;
        }
        Ok(())
    }

    /// Waits for an event on any queue, or for a new session to join.
    ///
    /// The writer parks here with no lock held, so a session that enqueues
    /// while it waits wakes it without ever waiting on the link itself.
    async fn wait_for_work(&self) {
        let joined = self.joined.notified();
        let mut joined = std::pin::pin!(joined);
        joined.as_mut().enable();
        let ready: Vec<_> = self
            .queues
            .values()
            .map(|queue| Box::pin(queue.ready()) as futures_util::future::BoxFuture<'_, ()>)
            .collect();
        let joining: futures_util::future::BoxFuture<'_, ()> = Box::pin(joined);
        let waiting: futures_util::future::BoxFuture<'_, ()> = Box::pin(async {
            if ready.is_empty() {
                std::future::pending::<()>().await;
            } else {
                futures_util::future::select_all(ready).await;
            }
        });
        futures_util::future::select(joining, waiting).await;
    }
}

impl Default for LinkWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
