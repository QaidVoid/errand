//! Static placement of a session onto a configured node.
//!
//! The configured list is the whole candidate set. A head walks it in order
//! and asks each node to admit the start: the node is the final admitter, so a
//! cap or an unknown route the head knows nothing about still decides the
//! placement. A refusal moves on to the next node, and the last refusal is
//! what the caller sees when none admits. No node is tried twice and nothing
//! is placed on a node that was not configured.
//!
//! Before a node is dialled, the head checks the node's own advertised caps
//! and the fleet's summed cap. A node with no room is skipped as if it had
//! refused, so no link is opened for a start that cannot be admitted. The
//! slots are held until the session's reservation is released.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

use crate::config::schema::FleetConfig;
use crate::log::{LogValue, Logger, fields};
use crate::node::protocol::{EndCause, FRAME_VERSION, Frame, Limits, Message, RejectReason, Spec};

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

/// Opens one framed link to a configured node.
///
/// The production adapter wraps the node's ssh runner and announces the
/// head's identity before the start is sent. A test returns fake sessions
/// driven by a scripted first frame, so placement needs no real `ssh` process.
pub trait Dial: Send + Sync {
    /// Opens and identifies a link to the named node.
    ///
    /// # Errors
    ///
    /// Returns the reason the link could not be opened or identified.
    fn dial(&self, node: &ConfiguredNode) -> Result<Box<dyn SessionLink>, String>;
}

impl<D: Dial + ?Sized> Dial for &D {
    fn dial(&self, node: &ConfiguredNode) -> Result<Box<dyn SessionLink>, String> {
        (**self).dial(node)
    }
}

/// The send and receive half of one open node link.
///
/// A placed session keeps its link so the head can carry on the
/// conversation. The first answer to `Start` decides placement; after that
/// the link carries deliveries, ends and events.
pub trait SessionLink: Send {
    /// Sends the head's applied sequences and the start request on this link.
    ///
    /// # Errors
    ///
    /// Returns the reason a frame could not be written.
    fn start(&mut self, thread: &str, spec: &Spec) -> Result<(), String>;

    /// Reads the node's first answer to the start request.
    ///
    /// Skips the node's own `Hello` so placement sees the admission answer.
    ///
    /// # Errors
    ///
    /// Returns the reason no frame could be read.
    fn reply(&mut self) -> Result<Frame, String>;

    /// Delivers a message to the placed session.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be written.
    fn deliver(&mut self, thread: &str, message: &Message) -> Result<(), String>;

    /// Ends the placed session.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be written.
    fn end(&mut self, thread: &str, cause: EndCause) -> Result<(), String>;

    /// Takes back a message that was already delivered.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be written.
    fn withdraw(&mut self, thread: &str, message_id: &str) -> Result<(), String>;

    /// Tells the node the link is closing.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be written.
    fn shutdown(&mut self) -> Result<(), String>;

    /// Takes the read half so a reader can wait for events while writes stay possible.
    fn take_reader(&mut self) -> Option<Box<dyn FrameReader>>;
}

/// The read half of a node link, owned by the task that shows its events.
pub trait FrameReader: Send {
    /// Reads one frame from the node.
    ///
    /// # Errors
    ///
    /// Returns the reason no frame could be read.
    fn read(&mut self) -> Result<Frame, String>;
}

/// A session handed to a node that admitted it.
///
/// The returned link stays open on the admitting node so the head can carry
/// on the conversation from the frame the node first answered with.
#[must_use]
pub struct Placed {
    /// The configured node that admitted the start.
    pub node: String,
    /// The open link to the admitted session.
    pub session: Box<dyn SessionLink>,
    /// The capacity held by this session until it ends.
    pub reservation: Reservation,
}

/// Why no node took a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacementFailure {
    /// No nodes are configured, so there is nothing to try.
    NoNodes,
    /// Every configured node refused the start.
    ///
    /// The reason and name are the last node's, the most recent account of
    /// why the session could not be placed.
    AllRejected {
        /// The name of the last node that refused.
        node: String,
        /// Why the last node refused.
        reason: RejectReason,
    },
    /// A node's link could not be opened or used.
    LinkFailed {
        /// The name of the node whose link failed.
        node: String,
        /// What the link reported.
        detail: String,
    },
}

impl fmt::Display for PlacementFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoNodes => write!(f, "no nodes are configured for placement"),
            Self::AllRejected { node, reason } => {
                write!(
                    f,
                    "every node refused the session; last from {node}: {reason:?}"
                )
            }
            Self::LinkFailed { node, detail } => write!(f, "the link to {node} failed: {detail}"),
        }
    }
}

impl std::error::Error for PlacementFailure {}

/// Places sessions on the nodes of one fleet, in configured order.
///
/// [`Placer::place`] dials each node, sends the start, and reads the first
/// frame. A `Rejected` frame records that node's reason and moves on. The
/// first other frame admits the session; the session is returned still open
/// on that node. When every node refuses, the last reason is reported.
pub struct Placer<D: Dial> {
    nodes: Vec<ConfiguredNode>,
    capacity: Capacity,
    dial: D,
    log: Logger,
}

impl<D: Dial> Placer<D> {
    /// Builds a placer from a fleet section and an injected dial.
    #[must_use]
    pub fn new(fleet: Option<&FleetConfig>, dial: D, log: Logger) -> Self {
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
        Self {
            nodes,
            capacity,
            dial,
            log,
        }
    }

    /// The configured nodes, in the order they are tried.
    #[must_use]
    pub fn nodes(&self) -> &[ConfiguredNode] {
        &self.nodes
    }

    /// The capacity tracker for this fleet.
    #[must_use]
    pub fn capacity(&self) -> &Capacity {
        &self.capacity
    }

    /// Advertises new bounds for a node, reflected on the next Start.
    ///
    /// The node's own cap changes at once and the next placement sees it.
    /// The fleet cap stays the sum made at enrolment. Returns false when no
    /// enrolled node has that name.
    pub fn advertise(&mut self, node: &str, limits: Limits) -> bool {
        let known = self.capacity.set_limits(node, limits);
        if known && let Some(entry) = self.nodes.iter_mut().find(|entry| entry.name == node) {
            entry.limits = limits;
        }
        known
    }

    /// Returns the capacity a placed session holds, once it ends.
    pub fn release(&self, reservation: &Reservation) {
        self.capacity.release(reservation);
    }

    /// Places one session on the first node that admits it.
    ///
    /// A node with no room, by its own advertised bounds or by the fleet's
    /// summed bounds, is skipped before a link is opened and recorded as a
    /// refusal with `AtCapacity`. The first node that admits the start holds
    /// a reservation until the caller releases it; a node that refuses or
    /// fails gives its reservation back at once.
    ///
    /// The node's first frame is the decision: a `Rejected` frame moves to
    /// the next node, anything else means the session was admitted. A link
    /// that cannot be opened or read is not a refusal, so it is reported as a
    /// link failure with that node named.
    ///
    /// # Errors
    ///
    /// Returns why no node admitted the session: no nodes, every node
    /// refusing with the last reason, or a failing link.
    pub fn place(&self, spec: &Spec, thread: &str) -> Result<Placed, PlacementFailure> {
        if self.nodes.is_empty() {
            self.log
                .warn("no nodes are configured for placement", &fields([]));
            return Err(PlacementFailure::NoNodes);
        }
        let mut last = None;
        for node in &self.nodes {
            let reservation = match self.capacity.try_reserve(&node.name, thread) {
                Ok(reservation) => reservation,
                Err(reason) => {
                    self.log.debug(
                        "a node has no capacity for a start",
                        &fields([("node", LogValue::from(node.name.as_str()))]),
                    );
                    last = Some((node.name.clone(), reason));
                    continue;
                }
            };
            let mut session = match self.dial.dial(node) {
                Ok(session) => session,
                Err(detail) => {
                    self.capacity.release(&reservation);
                    return Err(PlacementFailure::LinkFailed {
                        node: node.name.clone(),
                        detail,
                    });
                }
            };
            if let Err(detail) = session.start(thread, spec) {
                self.capacity.release(&reservation);
                return Err(PlacementFailure::LinkFailed {
                    node: node.name.clone(),
                    detail,
                });
            }
            match session.reply() {
                Ok(Frame::Rejected {
                    reason,
                    thread_id,
                    version,
                }) => {
                    if version != FRAME_VERSION || thread_id != thread {
                        self.capacity.release(&reservation);
                        return Err(PlacementFailure::LinkFailed {
                            node: node.name.clone(),
                            detail: "the node answered for another frame or thread".to_owned(),
                        });
                    }
                    self.log.debug(
                        "a node refused a start",
                        &fields([
                            ("node", LogValue::from(node.name.as_str())),
                            ("reason", LogValue::from(format!("{reason:?}"))),
                        ]),
                    );
                    self.capacity.release(&reservation);
                    last = Some((node.name.clone(), reason));
                }
                Ok(_) => {
                    self.log.debug(
                        "a node admitted a start",
                        &fields([("node", LogValue::from(node.name.as_str()))]),
                    );
                    return Ok(Placed {
                        node: node.name.clone(),
                        session,
                        reservation,
                    });
                }
                Err(detail) => {
                    self.capacity.release(&reservation);
                    return Err(PlacementFailure::LinkFailed {
                        node: node.name.clone(),
                        detail,
                    });
                }
            }
        }
        let (node, reason) =
            last.expect("a non-empty node list that all refused has a last reason");
        Err(PlacementFailure::AllRejected { node, reason })
    }
}

#[cfg(test)]
mod tests;
