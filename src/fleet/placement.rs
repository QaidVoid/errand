//! The fleet's nodes, their capacity, and the channel a head opens to one.
//!
//! The configured list is the whole candidate set. A head walks it in order
//! and asks each node to admit a start: the node is the final admitter, so a
//! cap or an unknown route the head knows nothing about still decides the
//! placement. No node is tried twice and nothing is placed on a node that was
//! not configured.
//!
//! Before a node is asked, the head checks the node's own advertised caps
//! and the fleet's summed cap. A node with no room is skipped as if it had
//! refused, so no link is opened for a start that cannot be admitted. The
//! slots are held until the session's reservation is released.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

use crate::config::schema::FleetConfig;
use crate::node::protocol::{Frame, Limits, Refusal, RejectReason};

/// One configured node a head may try, with what it advertises.
///
/// The address and identity file name the link the dial opens. The limits are
/// the node's own account of its admission bounds, kept here so a later cap
/// check can read them before a node answers. The identity file is never put
/// in a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredNode {
    /// The node's configured name, reported with a refusal.
    pub name: String,
    /// Where the head reaches the node.
    pub address: String,
    /// The head's private key for this node, used by `ssh -i`.
    pub identity_file: String,
    /// The admission bounds the node advertises.
    pub limits: Limits,
}

/// The counts one start holds on a node and on the fleet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    sessions: u32,
    turns: u32,
    queue: u32,
}

impl Counts {
    /// One more start's worth of work.
    fn plus_one(self) -> Self {
        Self {
            sessions: self.sessions.saturating_add(1),
            turns: self.turns.saturating_add(1),
            queue: self.queue.saturating_add(1),
        }
    }

    /// One start's worth of work returned.
    fn minus_one(self) -> Self {
        Self {
            sessions: self.sessions.saturating_sub(1),
            turns: self.turns.saturating_sub(1),
            queue: self.queue.saturating_sub(1),
        }
    }
}

/// Whether one set of counts fits inside a set of admission bounds.
fn within(counts: Counts, limits: Limits) -> bool {
    counts.sessions <= limits.max_live_sessions
        && counts.turns <= limits.max_concurrent_turns
        && counts.queue <= limits.max_queue_length
}

/// One admitted start's hold on a node's capacity.
///
/// A reservation keeps a live session, a turn and a queue slot busy on its
/// node. It stays held until [`Capacity::release`] takes it, so an admitted
/// session keeps its place for as long as it runs. A reservation is not
/// returned by being dropped: pass it to [`Capacity::release`] explicitly.
#[must_use = "a reservation holds capacity until it is passed to Capacity::release"]
pub struct Reservation {
    node: String,
    thread: String,
}

impl Reservation {
    /// The node whose capacity this reservation holds.
    #[must_use]
    pub fn node(&self) -> &str {
        &self.node
    }

    /// The thread this reservation was taken for.
    #[must_use]
    pub fn thread(&self) -> &str {
        &self.thread
    }
}

/// What one node currently holds, and the bounds it advertises.
struct NodeCapacity {
    limits: Limits,
    used: Counts,
}

/// The mutable state behind [`Capacity`].
struct CapacityState {
    nodes: BTreeMap<String, NodeCapacity>,
    fleet_cap: Limits,
    fleet_used: Counts,
}

/// Tracks the admission capacity of a fleet of nodes.
///
/// Each node has its own advertised bounds and its own usage. The fleet bound
/// is the sum of the advertised bounds at enrolment, kept fixed so a node that
/// later advertises more cannot take the whole fleet past the size the
/// operator enrolled. Every reservation is checked against both its node and
/// the fleet, so a full fleet is refused on each Start rather than only when
/// the nodes were enrolled.
pub struct Capacity {
    state: Mutex<CapacityState>,
}

impl Capacity {
    /// Builds a tracker from the enrolled nodes and their advertised bounds.
    ///
    /// The fleet bound is summed once here from the limits the nodes
    /// advertise at enrolment. Later changes to a node's own limits do not
    /// change that sum.
    #[must_use]
    pub fn new(nodes: &[ConfiguredNode]) -> Self {
        let mut state = CapacityState {
            nodes: BTreeMap::new(),
            fleet_cap: Limits {
                max_concurrent_turns: 0,
                max_live_sessions: 0,
                max_queue_length: 0,
            },
            fleet_used: Counts::default(),
        };
        for node in nodes {
            state.nodes.insert(
                node.name.clone(),
                NodeCapacity {
                    limits: node.limits,
                    used: Counts::default(),
                },
            );
            state.fleet_cap.max_concurrent_turns = state
                .fleet_cap
                .max_concurrent_turns
                .saturating_add(node.limits.max_concurrent_turns);
            state.fleet_cap.max_live_sessions = state
                .fleet_cap
                .max_live_sessions
                .saturating_add(node.limits.max_live_sessions);
            state.fleet_cap.max_queue_length = state
                .fleet_cap
                .max_queue_length
                .saturating_add(node.limits.max_queue_length);
        }
        Self {
            state: Mutex::new(state),
        }
    }

    /// Changes the bounds a node advertises, by its configured name.
    ///
    /// The fleet bound stays the sum made at enrolment. Returns false when
    /// no enrolled node has that name.
    pub fn set_limits(&self, node: &str, limits: Limits) -> bool {
        let mut state = self.state.lock().expect("the capacity lock");
        match state.nodes.get_mut(node) {
            Some(entry) => {
                entry.limits = limits;
                true
            }
            None => false,
        }
    }

    /// Tries to hold one start's worth of capacity on a node.
    ///
    /// The check and the reservation happen under one lock, so two callers
    /// cannot both take the last slot. A node outside the fleet, a node with
    /// no room of its own, or a fleet with no room left is refused with
    /// [`RejectReason::AtCapacity`].
    ///
    /// # Errors
    ///
    /// Returns [`RejectReason::AtCapacity`] when either the node or the fleet
    /// has no room for another start.
    pub fn try_reserve(&self, node: &str, thread: &str) -> Result<Reservation, RejectReason> {
        let mut state = self.state.lock().expect("the capacity lock");
        let fleet_next = state.fleet_used.plus_one();
        if !within(fleet_next, state.fleet_cap) {
            return Err(RejectReason::AtCapacity);
        }
        let Some(entry) = state.nodes.get_mut(node) else {
            return Err(RejectReason::AtCapacity);
        };
        let next = entry.used.plus_one();
        if !within(next, entry.limits) {
            return Err(RejectReason::AtCapacity);
        }
        entry.used = next;
        state.fleet_used = fleet_next;
        Ok(Reservation {
            node: node.to_owned(),
            thread: thread.to_owned(),
        })
    }

    /// Returns a reservation's slots to its node and to the fleet.
    pub fn release(&self, reservation: &Reservation) {
        let mut state = self.state.lock().expect("the capacity lock");
        if let Some(entry) = state.nodes.get_mut(&reservation.node) {
            entry.used = entry.used.minus_one();
        }
        state.fleet_used = state.fleet_used.minus_one();
    }
}

/// Opens one framed channel to a configured node.
///
/// The production adapter starts the node's ssh relay. A test returns an
/// in-memory channel, so the head needs no real `ssh` process. The head says
/// `Hello` itself once the channel is open.
pub trait Dial: Send + Sync {
    /// Opens a channel to the named node.
    ///
    /// # Errors
    ///
    /// Returns the reason the channel could not be opened.
    fn dial(&self, node: &ConfiguredNode) -> Result<Channel, String>;
}

/// The two halves of one open channel to a node.
pub struct Channel {
    /// Where the head writes frames.
    pub writer: Box<dyn FrameWriter>,
    /// Where the head reads the node's frames.
    pub reader: Box<dyn FrameReader>,
    /// Ends the channel, so a read or write blocked on it returns.
    pub stop: crate::node::ssh::Stop,
}

/// The write half of a node channel.
pub trait FrameWriter: Send {
    /// Writes one frame to the node.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be written.
    fn write(&mut self, frame: &Frame) -> Result<(), String>;
}

/// The read half of a node channel, owned by the task that reads it.
pub trait FrameReader: Send {
    /// Reads one frame from the node.
    ///
    /// # Errors
    ///
    /// Returns the reason no frame could be read.
    fn read(&mut self) -> Result<Frame, String>;
}

/// Why no node took a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacementFailure {
    /// No nodes are configured, so there is nothing to try.
    NoNodes,
    /// Every node that was tried refused, and this was the last refusal.
    Rejected {
        /// The name of the last node that refused.
        node: String,
        /// Why it refused.
        refusal: Refusal,
    },
    /// The last node tried could not be reached.
    LinkFailed {
        /// The name of the node whose link failed.
        node: String,
        /// What the link reported.
        detail: String,
    },
    /// The last node tried did not answer the start in time.
    NoAnswer {
        /// The name of the node that stayed silent.
        node: String,
    },
}

impl fmt::Display for PlacementFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoNodes => write!(f, "no nodes are configured for placement"),
            Self::Rejected { node, refusal } => {
                write!(
                    f,
                    "no node took the session; the last, {node}, refused: {refusal}"
                )
            }
            Self::LinkFailed { node, detail } => write!(
                f,
                "no node took the session; the last, {node}, could not be reached: {detail}"
            ),
            Self::NoAnswer { node } => write!(
                f,
                "no node took the session; the last, {node}, did not answer in time"
            ),
        }
    }
}

impl std::error::Error for PlacementFailure {}

/// The nodes of one fleet, in the order a start tries them, and their capacity.
///
/// The configured list is the whole candidate set. The head walks it in order
/// and asks each node with room to admit the start.
pub struct Placer {
    nodes: Vec<ConfiguredNode>,
    capacity: Capacity,
}

impl Placer {
    /// Builds a placer from a fleet section.
    #[must_use]
    pub fn new(fleet: Option<&FleetConfig>) -> Self {
        let nodes: Vec<ConfiguredNode> = fleet
            .into_iter()
            .flat_map(|fleet| fleet.nodes.iter())
            .map(|node| ConfiguredNode {
                name: node.name.clone(),
                address: node.address.clone(),
                identity_file: node.identity_file.clone(),
                limits: Limits {
                    max_concurrent_turns: node.limits.max_concurrent_turns,
                    max_live_sessions: node.limits.max_live_sessions,
                    max_queue_length: node.limits.max_queue_length,
                },
            })
            .collect();
        let capacity = Capacity::new(&nodes);
        Self { nodes, capacity }
    }

    /// The configured nodes, in the order they are tried.
    #[must_use]
    pub fn nodes(&self) -> &[ConfiguredNode] {
        &self.nodes
    }

    /// The configured node with this name.
    #[must_use]
    pub fn node(&self, name: &str) -> Option<&ConfiguredNode> {
        self.nodes.iter().find(|node| node.name == name)
    }

    /// The capacity tracker for this fleet.
    #[must_use]
    pub fn capacity(&self) -> &Capacity {
        &self.capacity
    }
}

#[cfg(test)]
mod tests;
