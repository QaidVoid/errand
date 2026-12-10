//! The versioned frames a head and a node exchange over the link.
//!
//! A frame says what should happen to a session or reports what happened in
//! one. It carries names, identifiers, counts and event data, and nothing
//! else. A chat token, a provider credential, an address, a header and an
//! egress setting all stay on the side that owns them: the head keeps chat,
//! the node keeps provider routes, and neither sends them across the link.
//! That boundary is structural, so a frame has no field to put any of them
//! in, rather than a rule a sender has to remember.
//!
//! Every frame carries a version. A reader can refuse a frame it does not
//! understand instead of treating new bytes as an older message.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::memory::handle::{MemoryAnswer, MemoryAsk};
use crate::provider::discover::ProviderRefresh;
use crate::session::event::{Answer, SessionEvent};

/// The version written into every new frame.
pub const FRAME_VERSION: u8 = 1;

/// One attached file, as metadata the node fetches itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    /// The chat service's own id for the file.
    pub id: String,
    /// The name the sender's file had.
    pub name: String,
    /// Where to fetch it from, which the service signs and expires.
    pub url: String,
    /// How large the service says it is, in bytes.
    pub size: u64,
    /// What the service believes it is, when it says.
    pub content_type: Option<String>,
}

/// One message to deliver to an existing session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    /// The message's own id, as the head names it.
    pub id: String,
    /// Who sent it.
    pub author_id: String,
    /// Their display name, when the head had one.
    pub author_name: Option<String>,
    /// What was said.
    pub content: String,
    /// Files the message carried, as metadata the node fetches.
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

/// Why a session was ended from the head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EndCause {
    /// Somebody stopped the session.
    Stopped,
    /// The thread it belonged to was archived or deleted.
    ThreadArchived,
    /// The head is shutting down.
    Shutdown,
}

/// What a session is started with, as the node needs to see it.
///
/// The provider here is a name the node looks up in its own routes. It is not
/// a credential, an address or a header: those never leave the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Spec {
    /// The model the session starts on, served by `provider`.
    ///
    /// Empty means the node's own default. A model named in the opening
    /// message wins over this, as it does in a combined daemon.
    pub model: String,
    /// The name of the provider the node must use.
    pub provider: String,
    /// The first thing said to the session.
    pub initial_prompt: String,
    /// Who asked for the session.
    #[serde(default)]
    pub author_id: String,
    /// Their display name, when the head had one.
    #[serde(default)]
    pub author_name: Option<String>,
    /// Files the opening message carried, as metadata the node fetches.
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

/// The capacity a node says it can carry, as plain counts.
///
/// Only the three admission bounds cross the link. A node judges egress and
/// routes from its own configuration, so neither appears here.
#[expect(
    clippy::struct_field_names,
    reason = "the names carry the admission keys they stand for"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    /// Turns the node may run at once.
    pub max_concurrent_turns: u32,
    /// Sessions the node may hold at once.
    pub max_live_sessions: u32,
    /// Prompts the node may queue at once.
    pub max_queue_length: u32,
}

/// How many of a session's logged events the head has not been sent yet.
///
/// The log numbers its records from one, so a head that has applied one
/// sequence is behind by every record after it. A head that is ahead of the
/// node, which a resumed session can make, is never behind.
#[must_use]
pub fn events_behind(last_seq: u64, applied_seq: u64) -> u64 {
    last_seq.saturating_sub(applied_seq)
}

/// Why a start was refused, without naming anything the node must keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RejectReason {
    /// The node has no route under the name the start gave.
    UnknownProvider,
    /// The session cannot run under the node's own egress rules.
    NonProxyEgress,
    /// The node has no room for another session.
    AtCapacity,
    /// The thread has no live or resumable session.
    NoSession,
    /// The session runtime refused for a reason of its own.
    Refused,
}

impl fmt::Display for RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnknownProvider => "it does not serve the session's provider",
            Self::NonProxyEgress => "its sandbox does not send traffic through the egress proxy",
            Self::AtCapacity => "it has no room for another session",
            Self::NoSession => "the thread has no session there",
            Self::Refused => "its session manager refused",
        })
    }
}

/// A refused start or delivery, with the node's own words when it has them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Why, as a reason the head can act on.
    pub reason: RejectReason,
    /// What the node would tell the person, such as a model it does not serve.
    pub detail: Option<String>,
}

impl From<RejectReason> for Refusal {
    fn from(reason: RejectReason) -> Self {
        Self {
            reason,
            detail: None,
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.detail {
            Some(detail) => f.write_str(detail),
            None => self.reason.fmt(f),
        }
    }
}

/// Why a range of a session's events cannot be replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GapReason {
    /// The node's log does not hold the events. It dropped them to stay
    /// under its cap, lost them in a restart, or could not write them; the
    /// node's own log says which.
    NotHeld,
}

/// Why a node is no longer on the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LostReason {
    /// The link went away while the node was running.
    Disconnected,
    /// The node stopped on purpose.
    Shutdown,
}

/// How the link treats one session event.
///
/// The sequenced log keeps every event whatever its class, so a live display
/// event that has to be dropped under link pressure can still be recovered by
/// replay. The class decides what may be dropped on the link, not what the
/// log records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionViewClass {
    /// The event changes the conversation or its durable state, so the link
    /// must carry it and a gap has to be reported if it cannot.
    Durable,
    /// The event is a presentation of current state, so the link may drop it
    /// under overflow and let replay bring it back later.
    Live,
}

/// The class of one event, decided by what the event means.
///
/// A conversation, its result and its recorded state are durable. Progress
/// lines, turn markers and the current busy, waiting and agent counts are
/// display state: they describe a moment rather than add to the history.
#[must_use]
pub fn class_of(event: &SessionEvent) -> SessionViewClass {
    match event {
        SessionEvent::Thinking { .. }
        | SessionEvent::Activity { .. }
        | SessionEvent::Waiting { .. }
        | SessionEvent::Busy { .. }
        | SessionEvent::BackgroundAgents { .. } => SessionViewClass::Live,
        SessionEvent::Post { .. }
        | SessionEvent::Prompt { .. }
        | SessionEvent::Aside { .. }
        | SessionEvent::Notice { .. }
        | SessionEvent::Question { .. }
        | SessionEvent::Reply { .. }
        | SessionEvent::ToolResult { .. }
        | SessionEvent::Delegation { .. }
        | SessionEvent::Diff { .. }
        | SessionEvent::Attachment { .. }
        | SessionEvent::Upload { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::Reaction { .. }
        | SessionEvent::BeginTurn { .. }
        | SessionEvent::Hush
        | SessionEvent::Close { .. } => SessionViewClass::Durable,
    }
}

/// One model a node serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServedModel {
    /// The provider that serves it.
    pub provider: String,
    /// The model id, as a session names it.
    pub id: String,
}

/// One provider's usage window, as a node last read it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    /// The provider the window belongs to.
    pub provider: String,
    /// How much of the window is spent, 0 to 100, or none when the provider
    /// has not answered.
    pub percentage: Option<f64>,
    /// When the window rolls over, in epoch milliseconds, where known.
    pub resets_at: Option<i64>,
}

/// What a node's catalog rebuild came to, carried once on the heartbeat
/// after the rebuild finished.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsRefresh {
    /// The ask the head sent, echoed so its answer can be matched.
    pub nonce: u64,
    /// One entry per provider the node asked.
    pub providers: Vec<ProviderRefresh>,
}

/// What a node made of a command the head relayed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Relayed {
    /// Words, or a card, for the head to post.
    Said(Answer),
    /// A file to post, such as a picture drawn or a text read aloud.
    File {
        /// The file name, with the extension the bytes declare.
        name: String,
        /// The bytes to post.
        bytes: Vec<u8>,
        /// What the file is posted with.
        caption: String,
    },
}

/// One message on the link between a head and a node.
///
/// The tag names the message and every variant carries its own format
/// version. Descriptions of why something failed are enumerated rather than
/// written as free text, so nothing the node owns can ride along in one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Frame {
    /// Asks a node to start a session under the given spec.
    Start {
        /// The format version of this frame.
        version: u8,
        /// The thread the session belongs to.
        thread_id: String,
        /// What the session starts with.
        spec: Spec,
    },
    /// Delivers a message to an existing thread.
    Deliver {
        /// The format version of this frame.
        version: u8,
        /// The thread the message belongs to.
        thread_id: String,
        /// What to deliver.
        message: Message,
    },
    /// Ends a thread's session.
    End {
        /// The format version of this frame.
        version: u8,
        /// The thread whose session ends.
        thread_id: String,
        /// Why it ended.
        reason: EndCause,
    },
    /// Accepts a start: the thread's session is running on the node.
    ///
    /// This and [`Frame::Rejected`] are the only answers to a start, and both
    /// name the thread, so a head with several starts in flight on one link
    /// knows which one was answered.
    Started {
        /// The format version of this frame.
        version: u8,
        /// The thread whose session is running.
        thread_id: String,
    },
    /// Refuses a start or a delivery, with the reason the node found.
    Rejected {
        /// The format version of this frame.
        version: u8,
        /// The thread whose start was refused.
        thread_id: String,
        /// Why the start was refused.
        reason: RejectReason,
        /// What the node would tell the person. Absent from older nodes,
        /// which a head reads as no words beyond the reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Announces what the head has applied, when a link attaches.
    ///
    /// The map is keyed by thread id and holds the last sequence the head
    /// applied for that session. A node uses it to send only the events a new
    /// link still needs, so reconnecting does not repeat history the head has
    /// already shown. Sessions missing from the map have applied nothing.
    Hello {
        /// The format version of this frame.
        version: u8,
        /// The last sequence applied for each thread, keyed by thread id.
        applied_seq: BTreeMap<String, u64>,
        /// The name the head configured the node under, so a session can say
        /// where it runs. A node's own `Hello` leaves it empty, and so does a
        /// head built before it was carried.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        node: String,
    },
    /// Reports how much work and history a node is carrying.
    Heartbeat {
        /// The format version of this frame.
        version: u8,
        /// The configured name this node reports itself under.
        node: String,
        /// Sessions currently running on the node.
        sessions: u32,
        /// Prompts waiting for a turn.
        queue: u32,
        /// Logged events the node has not yet sent the head.
        events_behind: u64,
        /// Provider rate-limit responses counted on the node.
        provider_429: u64,
        /// The node's own admission bounds.
        limits: Limits,
        /// The models the node serves, for `!model` asked on the head.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        models: Vec<ServedModel>,
        /// The short names the node's catalog expands, so the head can show
        /// them beside the models they stand for.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        aliases: BTreeMap<String, String>,
        /// Each provider's usage window as the node last read it, for
        /// `!usage` asked on the head.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        usage: Vec<UsageWindow>,
        /// The catalog rebuild a refresh ask produced, sent once on the
        /// heartbeat after it finished.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refresh: Option<ModelsRefresh>,
    },
    /// Reports a range of sequences that can no longer be replayed.
    Gap {
        /// The format version of this frame.
        version: u8,
        /// The thread whose stream has a hole.
        thread_id: String,
        /// The first sequence that is gone.
        from_seq: u64,
        /// The last sequence that is gone.
        to_seq: u64,
        /// Why the range is gone.
        reason: GapReason,
    },
    /// Takes back a message that was sent to a thread.
    Withdraw {
        /// The format version of this frame.
        version: u8,
        /// The thread the message belonged to.
        thread_id: String,
        /// The id the chat service gave the message.
        message_id: String,
    },
    /// Asks a node to ask its providers for their models again.
    ///
    /// The node's catalog is replaced when the asks come back, and the next
    /// heartbeat carries what they listed, so the head learns the answer the
    /// way it learns every other thing a node reports.
    RefreshModels {
        /// The format version of this frame.
        version: u8,
        /// Names this ask, so the report the node sends back can be matched
        /// to it when several are in flight.
        #[serde(default)]
        nonce: u64,
    },
    /// Carries one sequenced event from a session.
    Event {
        /// The format version of this frame.
        version: u8,
        /// The thread the event belongs to.
        thread_id: String,
        /// The event's place in the session's stream.
        seq: u64,
        /// What the session reported.
        event: SessionEvent,
    },
    /// Asks the head to read or write the fleet's memory.
    ///
    /// The fleet keeps one store, on the head, so a fact one node learns is
    /// known to every other. Facts are what people told the agent about
    /// themselves and their projects, which is session data like an event's.
    Recall {
        /// The format version of this frame.
        version: u8,
        /// Names this ask, so the answer can be matched to it.
        nonce: u64,
        /// What to read or write.
        ask: MemoryAsk,
    },
    /// Answers a node's [`Frame::Recall`].
    Recalled {
        /// The format version of this frame.
        version: u8,
        /// The nonce of the ask this answers.
        nonce: u64,
        /// What the store said.
        answer: MemoryAnswer,
    },
    /// Asks a node to run a command that acts on the node itself.
    ///
    /// The head has already decided the person may: a node keeps no chat
    /// configuration, so it has no list of operators to check against.
    Command {
        /// The format version of this frame.
        version: u8,
        /// Names this ask, so the answer can be matched to it.
        nonce: u64,
        /// The command, as it was typed but for the node's name.
        message: Message,
    },
    /// Answers a [`Frame::Command`].
    Answered {
        /// The format version of this frame.
        version: u8,
        /// The nonce of the command this answers.
        nonce: u64,
        /// What the node said or made.
        answer: Relayed,
    },
    /// Tells the other side that the link is closing.
    Shutdown {
        /// The format version of this frame.
        version: u8,
    },
    /// Reports that a node is no longer reachable.
    NodeLost {
        /// The format version of this frame.
        version: u8,
        /// How the node was lost.
        reason: LostReason,
    },
}

#[cfg(test)]
mod tests;
