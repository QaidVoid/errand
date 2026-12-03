//! The node-level writer that carries queued session events onto the link.
//!
//! A session only enqueues its events ([`crate::session::link_view::LinkView`]).
//! One writer owns the link and drains every session's queue, so a slow link
//! delays frames but never a turn. The writer walks sessions in round-robin
//! order and sends at most one batch from each, so a busy session cannot keep
//! another session's events behind its own.
//!
//! Every event carries the sequence the session's log gave it, whether it
//! comes from the live queue or from the log. The writer remembers the last
//! sequence it sent for each session and skips anything at or below it, so
//! history read from the log and the same events still in the queue reach the
//! link once. A session's unsent history goes out before its queued events,
//! which keeps each session in log order.
//!
//! The sink is a trait so a test can collect frames in memory, or sleep to
//! stand in for a socket, without either touching the network.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::node::protocol::FRAME_VERSION;
use crate::node::protocol::{Frame, GapReason};
use crate::session::event::SessionEvent;
use crate::session::event_log::{EventRecord, Recorded};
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

/// Where a writer reads a session's recorded history.
///
/// The sequenced log owns the records and their sequence numbers. A test
/// supplies a source built from a fixture, so replay needs no log on disk.
pub trait ReplaySource: Send + Sync {
    /// Returns the records at or after `from_seq`, in sequence order.
    fn records_from(&self, thread_id: &str, from_seq: u64) -> Vec<EventRecord>;
}

impl<F> ReplaySource for F
where
    F: Fn(&str, u64) -> Vec<EventRecord> + Send + Sync,
{
    fn records_from(&self, thread_id: &str, from_seq: u64) -> Vec<EventRecord> {
        self(thread_id, from_seq)
    }
}

/// One node's fair writer over its sessions' queues.
///
/// The writer holds a queue per thread id. `run_with` repeatedly wakes for
/// any queue that has work, then visits the ready sessions in sorted order,
/// sending one batch each before returning to a session it already served.
/// A session that still has history to send spends its turn on that history,
/// so its live events never overtake its older records.
pub struct LinkWriter {
    queues: BTreeMap<String, LinkQueue>,
    joined: Arc<Notify>,
    sent: BTreeMap<String, u64>,
    replay_source: Option<Arc<dyn ReplaySource>>,
    pending_replay: BTreeMap<String, VecDeque<EventRecord>>,
    batch: usize,
}

impl LinkWriter {
    /// How many frames one session sends per turn by default.
    ///
    /// One frame per turn keeps the round robin even when one session has a
    /// full queue. A caller can raise it with [`Self::with_batch`] when the
    /// link is cheap and throughput matters more than evenness.
    pub const DEFAULT_BATCH: usize = 1;

    /// Creates a writer with no sessions.
    #[must_use]
    pub fn new() -> Self {
        Self::with_batch(Self::DEFAULT_BATCH)
    }

    /// Creates a writer that sends at most `batch` frames per session turn.
    ///
    /// A batch of zero reads as one so a writer always makes progress.
    #[must_use]
    pub fn with_batch(batch: usize) -> Self {
        Self {
            queues: BTreeMap::new(),
            joined: Arc::new(Notify::new()),
            sent: BTreeMap::new(),
            replay_source: None,
            pending_replay: BTreeMap::new(),
            batch: batch.max(1),
        }
    }

    /// Attaches the source this writer reads replayed records from.
    #[must_use]
    pub fn with_replay(mut self, source: impl ReplaySource + 'static) -> Self {
        self.replay_source = Some(Arc::new(source));
        self
    }

    /// Records the last sequence the head applied for a session.
    ///
    /// Nothing at or below it is sent again. A sequence below one already
    /// sent on this link is ignored, so the cursor never moves backwards.
    pub fn set_applied_seq(&mut self, thread_id: impl Into<String>, seq: u64) {
        let sent = self.sent.entry(thread_id.into()).or_insert(0);
        *sent = (*sent).max(seq);
    }

    /// Registers a session's queue under `thread_id`.
    ///
    /// The session's history after the last sequence sent is read from the
    /// log and goes out first. Registering a queue for a thread that already
    /// had one replaces it; the sequence cursor carries over, so nothing the
    /// old queue sent is sent again.
    pub fn add(&mut self, thread_id: impl Into<String>, queue: LinkQueue) {
        let thread_id = thread_id.into();
        self.load_replay(&thread_id);
        self.queues.insert(thread_id, queue);
        self.joined.notify_waiters();
    }

    /// How many sessions are registered.
    #[cfg(test)]
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.queues.len()
    }

    /// Drains ready queues in round-robin order until all are closed.
    ///
    /// # Errors
    ///
    /// Returns the reason a frame could not be written.
    #[cfg(test)]
    pub async fn run(&mut self, sink: &mut dyn FrameSink) -> Result<(), String> {
        self.run_with(sink, None).await
    }

    /// Drains ready queues and also accepts sessions added while it runs.
    ///
    /// A node link starts with the sessions already running and gains one
    /// each time the head starts another. The receiver carries those queues
    /// to the same writer, so no second task ever writes a frame. A closed
    /// queue with nothing left to send leaves the rotation. A sink failure is
    /// returned so the caller can report the link instead of losing frames.
    ///
    /// # Errors
    ///
    /// Returns the reason a frame could not be written.
    pub async fn run_with(
        &mut self,
        sink: &mut dyn FrameSink,
        commands: Option<&mut UnboundedReceiver<(String, LinkQueue)>>,
    ) -> Result<(), String> {
        let mut commands = commands;
        loop {
            if let Some(receiver) = commands.as_deref_mut() {
                while let Ok((thread_id, queue)) = receiver.try_recv() {
                    self.add(thread_id, queue);
                }
            }
            let ids: Vec<String> = self.queues.keys().cloned().collect();
            let mut sent_any = false;
            for thread_id in ids {
                sent_any |= self.serve(&thread_id, sink)?;
            }
            if self.queues.is_empty() {
                let Some(receiver) = commands.as_deref_mut() else {
                    return Ok(());
                };
                match receiver.recv().await {
                    Some((thread_id, queue)) => self.add(thread_id, queue),
                    None => return Ok(()),
                }
                continue;
            }
            if sent_any {
                tokio::task::yield_now().await;
            } else if let Some(receiver) = commands.as_deref_mut() {
                let wake = {
                    let waiting = self.wait_for_work();
                    tokio::pin!(waiting);
                    tokio::select! {
                        () = &mut waiting => None,
                        command = receiver.recv() => command,
                    }
                };
                if let Some((thread_id, queue)) = wake {
                    self.add(thread_id, queue);
                }
            } else {
                self.wait_for_work().await;
            }
        }
    }

    /// Gives one session its turn, and reports whether anything was sent.
    fn serve(&mut self, thread_id: &str, sink: &mut dyn FrameSink) -> Result<bool, String> {
        let Some(queue) = self.queues.get(thread_id).cloned() else {
            return Ok(false);
        };
        if queue.take_behind() {
            let _ = queue.drain();
            self.load_replay(thread_id);
        }
        if self.pending_replay.contains_key(thread_id) {
            return self.send_replay(thread_id, sink);
        }
        let mut sent_any = false;
        for (seq, event) in queue.drain_up_to(self.batch) {
            sent_any |= self.send_event(thread_id, seq, event, sink)?;
        }
        if queue.is_closed() && queue.is_empty() {
            self.queues.remove(thread_id);
        }
        Ok(sent_any)
    }

    /// Sends one batch of a session's history, in log order.
    ///
    /// A record past the next sequence the head expects means the log no
    /// longer holds what lies between, so that range goes out as a gap first.
    /// The head then knows the hole is real rather than waiting for it.
    fn send_replay(&mut self, thread_id: &str, sink: &mut dyn FrameSink) -> Result<bool, String> {
        let mut due = Vec::new();
        if let Some(pending) = self.pending_replay.get_mut(thread_id) {
            let count = self.batch.min(pending.len());
            due.extend(pending.drain(..count));
            if pending.is_empty() {
                self.pending_replay.remove(thread_id);
            }
        }
        let mut sent_any = false;
        for record in &due {
            let expected = self.last_sent(thread_id) + 1;
            if record.seq > expected {
                sink.send(Frame::Gap {
                    version: FRAME_VERSION,
                    thread_id: thread_id.to_owned(),
                    from_seq: expected,
                    to_seq: record.seq - 1,
                    reason: GapReason::NotHeld,
                })?;
                sent_any = true;
            }
            sent_any |= self.send_record(thread_id, record, sink)?;
        }
        Ok(sent_any || !due.is_empty())
    }

    /// The last sequence sent for a session on this link.
    fn last_sent(&self, thread_id: &str) -> u64 {
        self.sent.get(thread_id).copied().unwrap_or(0)
    }

    /// Sends one live event unless its sequence already went out.
    fn send_event(
        &mut self,
        thread_id: &str,
        seq: u64,
        event: SessionEvent,
        sink: &mut dyn FrameSink,
    ) -> Result<bool, String> {
        if seq <= self.last_sent(thread_id) {
            return Ok(false);
        }
        sink.send(Frame::Event {
            version: FRAME_VERSION,
            thread_id: thread_id.to_owned(),
            seq,
            event,
        })?;
        self.sent.insert(thread_id.to_owned(), seq);
        Ok(true)
    }

    /// Reads a session's history after the last sequence sent.
    fn load_replay(&mut self, thread_id: &str) {
        let Some(source) = self.replay_source.as_ref() else {
            return;
        };
        let records = source.records_from(thread_id, self.last_sent(thread_id) + 1);
        if records.is_empty() {
            self.pending_replay.remove(thread_id);
        } else {
            self.pending_replay
                .insert(thread_id.to_owned(), records.into());
        }
    }

    /// Sends one record with the sequence the log gave it.
    ///
    /// A withdrawal has no event to carry, so it goes out as its own frame
    /// and the head blanks the matching line.
    fn send_record(
        &mut self,
        thread_id: &str,
        record: &EventRecord,
        sink: &mut dyn FrameSink,
    ) -> Result<bool, String> {
        if record.seq <= self.last_sent(thread_id) {
            return Ok(false);
        }
        let frame = match &record.entry {
            Recorded::Event { event } => Frame::Event {
                version: FRAME_VERSION,
                thread_id: thread_id.to_owned(),
                seq: record.seq,
                event: event.clone(),
            },
            Recorded::Withdraw { message_id } => Frame::Withdraw {
                version: FRAME_VERSION,
                thread_id: thread_id.to_owned(),
                message_id: message_id.clone(),
            },
        };
        sink.send(frame)?;
        self.sent.insert(thread_id.to_owned(), record.seq);
        Ok(true)
    }

    /// Waits for work on any queue, or for a new session to join.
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
