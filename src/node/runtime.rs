//! The session manager behind a node's control link.
//!
//! A node owns one session manager and one queue per thread. The manager
//! starts, resumes, delivers to and ends sessions; the queue carries each
//! session's live events to the node's link writer. The head's thread id is
//! the key for both, so a frame names the same thread the manager does.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::log::{LogValue, Logger, fields};
use crate::node::daemon::{BoxFuture, SessionOps};
use crate::node::protocol::{Attachment, EndCause, Message, Refusal, RejectReason, Spec};
use crate::session::attachments::RawAttachment;
use crate::session::event::EndReason;
use crate::session::event_log::EventRecord;
use crate::session::link_view::{LinkQueue, LinkView};
use crate::session::manager::{
    CreatedThread, FoundView, MadeThread, SessionManager, StartOutcome, ThreadFactory,
};
use crate::session::session::IncomingMessage;
use crate::session::views::SessionView;

/// The queues a node's sessions send through, keyed by the head's thread id.
pub struct NodeThreads {
    queues: Mutex<BTreeMap<String, LinkQueue>>,
}

impl NodeThreads {
    /// Builds an empty set of node queues.
    #[must_use]
    pub fn new() -> Self {
        Self {
            queues: Mutex::new(BTreeMap::new()),
        }
    }

    /// The queue for a thread, creating it the first time it is asked for.
    #[must_use]
    pub fn queue_for(&self, thread_id: &str) -> LinkQueue {
        self.queues
            .lock()
            .expect("the node queue lock")
            .entry(thread_id.to_owned())
            .or_insert_with(LinkQueue::with_default_limit)
            .clone()
    }

    /// The queue for a thread, when it already exists.
    #[must_use]
    pub fn queue(&self, thread_id: &str) -> Option<LinkQueue> {
        self.queues
            .lock()
            .expect("the node queue lock")
            .get(thread_id)
            .cloned()
    }

    /// Drops a thread's queue and wakes a writer waiting on it.
    fn release_queue(&self, thread_id: &str) {
        if let Some(queue) = self
            .queues
            .lock()
            .expect("the node queue lock")
            .remove(thread_id)
        {
            queue.sender().close();
        }
    }
}

impl Default for NodeThreads {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadFactory for NodeThreads {
    fn create(self: Arc<Self>, message: IncomingMessage, _name: String) -> MadeThread {
        let thread_id = message.id;
        let queue = self.queue_for(&thread_id);
        Box::pin(async move {
            Ok(CreatedThread {
                id: thread_id,
                view: Arc::new(LinkView::new(&queue)) as Arc<dyn SessionView>,
            })
        })
    }

    fn open(self: Arc<Self>, _name: String, _opener: String) -> MadeThread {
        Box::pin(async { Err("a node has no chat thread to open".to_owned()) })
    }

    fn port_for(self: Arc<Self>, thread_id: String) -> FoundView {
        let queue = self.queue_for(&thread_id);
        Box::pin(async move { Some(Arc::new(LinkView::new(&queue)) as Arc<dyn SessionView>) })
    }

    fn release(&self, thread_id: &str) {
        self.release_queue(thread_id);
    }
}

/// A node's session operations, backed by its session manager.
pub struct SessionManagerOps {
    sessions: Arc<SessionManager>,
    threads: Arc<NodeThreads>,
    log: Logger,
}

impl SessionManagerOps {
    /// Builds the operations over one manager and its thread queues.
    #[must_use]
    pub fn new(sessions: Arc<SessionManager>, threads: Arc<NodeThreads>, log: Logger) -> Self {
        Self {
            sessions,
            threads,
            log,
        }
    }

    fn message(
        id: String,
        author_id: String,
        author_name: Option<String>,
        content: String,
        attachments: Vec<Attachment>,
    ) -> IncomingMessage {
        IncomingMessage {
            id,
            author_id,
            channel_id: String::new(),
            author_name,
            content,
            attachments: attachments.into_iter().map(raw).collect(),
            from_interface: false,
        }
    }

    fn refused(&self, thread_id: &str, reason: String) -> Refusal {
        self.log.warn(
            "the session manager refused a node request",
            &fields([
                ("thread", LogValue::from(thread_id)),
                ("detail", LogValue::from(reason.as_str())),
            ]),
        );
        Refusal {
            reason: RejectReason::Refused,
            detail: Some(reason),
        }
    }
}

impl SessionOps for SessionManagerOps {
    fn start<'a>(
        &'a self,
        thread_id: &'a str,
        spec: &'a Spec,
    ) -> BoxFuture<'a, Result<LinkQueue, Refusal>> {
        Box::pin(async move {
            let message = Self::message(
                thread_id.to_owned(),
                spec.author_id.clone(),
                spec.author_name.clone(),
                spec.initial_prompt.clone(),
                spec.attachments.clone(),
            );
            let model = Some(spec.model.as_str())
                .filter(|model| !model.is_empty())
                .map(|model| format!("{}/{model}", spec.provider));
            match self.sessions.start_on(message, model).await {
                StartOutcome::Started { .. } => Ok(self.threads.queue_for(thread_id)),
                StartOutcome::Refused { reason } => Err(self.refused(thread_id, reason)),
            }
        })
    }

    fn deliver<'a>(
        &'a self,
        thread_id: &'a str,
        message: &'a Message,
    ) -> BoxFuture<'a, Result<Option<LinkQueue>, Refusal>> {
        Box::pin(async move {
            let incoming = Self::message(
                message.id.clone(),
                message.author_id.clone(),
                message.author_name.clone(),
                message.content.clone(),
                message.attachments.clone(),
            );
            if self.sessions.deliver(thread_id, incoming.clone()).await {
                return Ok(None);
            }
            if !self.sessions.can_resume(thread_id) {
                return Err(RejectReason::NoSession.into());
            }
            match self.sessions.resume(thread_id, incoming).await {
                StartOutcome::Started { .. } => Ok(Some(self.threads.queue_for(thread_id))),
                StartOutcome::Refused { reason } => Err(self.refused(thread_id, reason)),
            }
        })
    }

    fn end<'a>(&'a self, thread_id: &'a str, cause: EndCause) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.sessions.end_thread(thread_id, end_reason(cause)).await;
        })
    }

    fn withdraw<'a>(&'a self, thread_id: &'a str, message_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.sessions.withdraw(message_id, thread_id).await;
        })
    }

    fn records_from(&self, thread_id: &str, from_seq: u64) -> Vec<EventRecord> {
        self.sessions.records_from(thread_id, from_seq)
    }

    fn last_seq(&self, thread_id: &str) -> u64 {
        self.sessions.last_seq(thread_id)
    }

    fn sessions(&self) -> Vec<String> {
        self.sessions
            .sessions()
            .into_iter()
            .filter_map(|session| self.sessions.thread_id_for(session.id()))
            .collect()
    }

    fn queue(&self, thread_id: &str) -> Option<LinkQueue> {
        self.threads.queue(thread_id)
    }
}

/// The session end reason a head's cause names.
fn end_reason(cause: EndCause) -> EndReason {
    match cause {
        EndCause::Stopped => EndReason::Stopped,
        EndCause::ThreadArchived => EndReason::ThreadArchived,
        EndCause::Shutdown => EndReason::Shutdown,
    }
}

/// The metadata a message carries, as the session fetches it.
fn raw(attachment: Attachment) -> RawAttachment {
    RawAttachment {
        id: attachment.id,
        name: attachment.name,
        url: attachment.url,
        size: attachment.size,
        content_type: attachment.content_type,
    }
}
