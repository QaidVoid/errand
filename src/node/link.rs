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
//!
//! A session can also have history the head has not applied yet. The writer
//! reads that history through a [`ReplaySource`] and sends it before the
//! session's queued events. A replayed event keeps the sequence the log gave
//! it, so a gap in the log stays a gap on the link. The writer's counter
//! numbers live events and follows the last sequence replayed, so a live
//! event never reuses one. One writer therefore owns the order in which a
//! session's recorded and live events reach the link.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::node::protocol::FRAME_VERSION;
use crate::node::protocol::Frame;
use crate::session::event::SessionEvent;
use crate::session::event_log::{EventRecord, Recorded, ReplayQueue};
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
/// The sequenced log owns the records and their sequence numbers. The writer
/// takes a snapshot from a sequence and sends those records before the
/// session's live events. A test supplies a source built from a fixture, so
/// replay needs no log on disk.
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
/// The writer holds a queue per thread id. `run` repeatedly wakes for any
/// queue that has work, then visits the ready sessions in sorted order,
/// sending one batch each and moving to the next before returning to a
/// session it already served. Sessions joined while the writer runs take
/// their turn in the same walk.
///
/// A session's recorded history is read when it joins and sent before its
/// live events. A [`ReplayQueue`] holds records left after that first
/// delivery so later batches of live events release them without letting a
/// long history crowd out new events. Replayed records carry the log's own
/// sequences; the writer's counter numbers live events from the last one.
pub struct LinkWriter {
    queues: BTreeMap<String, LinkQueue>,
    joined: Arc<Notify>,
    next_seq: BTreeMap<String, u64>,
    applied_seq: BTreeMap<String, u64>,
    replay_source: Option<Arc<dyn ReplaySource>>,
    pending_replay: BTreeMap<String, VecDeque<EventRecord>>,
    replay: BTreeMap<String, ReplayQueue>,
    batch: usize,
}

impl LinkWriter {
    /// How many events one session sends per turn by default.
    ///
    /// One event per turn keeps the round robin even when one session has a
    /// full queue. A caller can raise it with [`Self::with_batch`] when the
    /// link is cheap and throughput matters more than evenness.
    pub const DEFAULT_BATCH: usize = 1;

    /// How many live events release one replayed record after the first walk.
    ///
    /// This is the budget of [`ReplayQueue`]. It keeps a long history from
    /// crowding out new events once live traffic arrives.
    pub const REPLAY_BUDGET: u32 = 4;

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
            applied_seq: BTreeMap::new(),
            replay_source: None,
            pending_replay: BTreeMap::new(),
            replay: BTreeMap::new(),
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
    /// Replay starts after this sequence, and the first live event takes the
    /// sequence after it. The call is ignored once a session has sent a
    /// frame, so an applied sequence cannot move the counter backwards.
    pub fn set_applied_seq(&mut self, thread_id: impl Into<String>, seq: u64) {
        let thread_id = thread_id.into();
        if self.next_seq.contains_key(&thread_id) {
            return;
        }
        self.next_seq
            .insert(thread_id.clone(), seq.saturating_add(1));
        self.applied_seq.insert(thread_id, seq);
    }

    /// Moves the live counter past a sequence the replay just sent.
    ///
    /// Replayed records keep the log's sequence. The counter only numbers
    /// live events, so it must start after the highest sequence replayed or
    /// the next live event would reuse one.
    fn observe_replay(&mut self, thread_id: &str, seq: u64) {
        let next = self.next_seq.entry(thread_id.to_owned()).or_insert(1);
        *next = (*next).max(seq.saturating_add(1));
    }

    /// Registers a session's queue under `thread_id`.
    ///
    /// Registering a queue for a thread that already had one starts a new
    /// session under the same name: its sequence continues from the last one
    /// sent, while the old queue's remaining events are dropped.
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
    /// A closed queue with no events left is removed from the rotation. A
    /// sink failure is returned to the caller so the head can report the
    /// link instead of silently losing frames. A session's recorded history
    /// is sent before its queued events, both through one sequence counter.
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
    /// to the same writer, so no second task ever writes a frame.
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
                sent_any |= self.drain_replay(&thread_id, sink)?;
                let Some(queue) = self.queues.get(&thread_id).cloned() else {
                    continue;
                };
                if queue.is_empty() {
                    if queue.is_closed() {
                        self.finish_session(&thread_id);
                    }
                    continue;
                }
                sent_any = true;
                for event in queue.drain_up_to(self.batch) {
                    let was_upload = matches!(event, SessionEvent::Upload { .. });
                    self.send_event(&thread_id, event, sink)?;
                    self.observe_live(&thread_id);
                    if was_upload {
                        self.send_attachment_pair(&thread_id, &queue, sink)?;
                    }
                }
                if queue.is_closed() && queue.is_empty() {
                    self.finish_session(&thread_id);
                }
            }
            if self.queues.is_empty() {
                if let Some(receiver) = commands.as_deref_mut() {
                    match receiver.recv().await {
                        Some((thread_id, queue)) => {
                            self.add(thread_id, queue);
                            continue;
                        }
                        None => return Ok(()),
                    }
                }
                return Ok(());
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

    /// Loads a session's unapplied records from the source when it joins.
    fn load_replay(&mut self, thread_id: &str) {
        let Some(source) = self.replay_source.as_ref() else {
            return;
        };
        let applied = self.applied_seq.get(thread_id).copied().unwrap_or(0);
        let from = applied.saturating_add(1).max(1);
        let records = source.records_from(thread_id, from);
        self.pending_replay
            .insert(thread_id.to_owned(), records.into());
    }

    /// Sends replay due for `thread_id` before or alongside live events.
    ///
    /// On the first walk the pending snapshot is sent in front of the queue.
    /// After that, the [`ReplayQueue`] releases one record per full batch of
    /// live events. Both paths use [`Self::send_record`], so the sequence
    /// counter stays shared and ordered.
    fn drain_replay(&mut self, thread_id: &str, sink: &mut dyn FrameSink) -> Result<bool, String> {
        if self.pending_replay.contains_key(thread_id) {
            return self.drain_initial_replay(thread_id, sink);
        }
        let Some(replay) = self.replay.get_mut(thread_id) else {
            return Ok(false);
        };
        let due = {
            let mut due = Vec::new();
            while let Some(record) = replay.next_replay() {
                due.push(record);
            }
            due
        };
        let sent = !due.is_empty();
        for record in &due {
            self.send_record(thread_id, record, sink)?;
        }
        Ok(sent)
    }

    /// Sends the initial snapshot and moves the rest into the fairness queue.
    fn drain_initial_replay(
        &mut self,
        thread_id: &str,
        sink: &mut dyn FrameSink,
    ) -> Result<bool, String> {
        let Some(records) = self.pending_replay.remove(thread_id) else {
            return Ok(false);
        };
        let mut replay = ReplayQueue::new(Self::REPLAY_BUDGET);
        replay.push_back(records);
        let initial = replay.drain();
        self.replay.insert(thread_id.to_owned(), replay);
        for record in &initial {
            self.send_record(thread_id, record, sink)?;
        }
        Ok(true)
    }

    /// Accounts for one live event against a session's replay fairness.
    fn observe_live(&mut self, thread_id: &str) {
        if let Some(replay) = self.replay.get_mut(thread_id) {
            replay.observe_live();
        }
    }

    /// Sends one record with the sequence the log gave it.
    ///
    /// A withdrawal has no event to carry, so it goes out as its own frame
    /// and the head blanks the matching line. An event frame carries
    /// `record.seq`, letting the head's applied cursor point into the log
    /// even when records carry gaps. The live counter moves past each
    /// replayed sequence so a later live event cannot reuse one.
    fn send_record(
        &mut self,
        thread_id: &str,
        record: &EventRecord,
        sink: &mut dyn FrameSink,
    ) -> Result<(), String> {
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
        self.observe_replay(thread_id, record.seq);
        sink.send(frame)
    }

    /// Removes a session from the rotation once its history and queue are done.
    ///
    /// The sequence state is per session, so a thread id reused later must
    /// start from one again rather than inheriting the old session's cursor.
    fn finish_session(&mut self, thread_id: &str) {
        let drained = self.replay.get(thread_id).is_none_or(ReplayQueue::is_empty);
        if drained {
            self.replay.remove(thread_id);
            self.pending_replay.remove(thread_id);
            self.queues.remove(thread_id);
            self.next_seq.remove(thread_id);
            self.applied_seq.remove(thread_id);
        }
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
