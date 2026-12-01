//! Static placement of a session onto a configured node.
//!
//! The configured list is the whole candidate set. A head walks it in order
//! and asks each node to admit the start: the node is the final admitter, so a
//! cap or an unknown route the head knows nothing about still decides the
//! placement. A refusal moves on to the next node, and the last refusal is
//! what the caller sees when none admits. No node is tried twice and nothing
//! is placed on a node that was not configured.

use std::fmt;

use crate::config::schema::FleetConfig;
use crate::log::{LogValue, Logger, fields};
use crate::node::protocol::{FRAME_VERSION, Frame, Limits, RejectReason, Spec};

/// One configured node a head may try, with what it advertises.
///
/// The address and key name the link the dial opens. The limits are the
/// node's own account of its admission bounds, kept here so a later cap check
/// can read them before a node answers. The key is never put in a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredNode {
    /// The node's configured name, reported with a refusal.
    pub name: String,
    /// Where the head reaches the node.
    pub address: String,
    /// The key authenticating this node to the head.
    pub key: String,
    /// The admission bounds the node advertises.
    pub limits: Limits,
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
/// Only the first answer to a `Start` is needed here; the session stays open
/// with the placed session so the rest of the conversation can continue on
/// it. This keeps the head's view of a link independent of the transport.
pub trait SessionLink: Send {
    /// Sends the head's identity and the start request on this link.
    ///
    /// # Errors
    ///
    /// Returns the reason a frame could not be written.
    fn start(&mut self, thread: &str, spec: &Spec) -> Result<(), String>;

    /// Reads the node's first answer to the start request.
    ///
    /// # Errors
    ///
    /// Returns the reason no frame could be read.
    fn reply(&mut self) -> Result<Frame, String>;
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
    dial: D,
    log: Logger,
}

impl<D: Dial> Placer<D> {
    /// Builds a placer from a fleet section and an injected dial.
    #[must_use]
    pub fn new(fleet: Option<&FleetConfig>, dial: D, log: Logger) -> Self {
        let nodes = fleet
            .into_iter()
            .flat_map(|fleet| fleet.nodes.iter())
            .map(|node| ConfiguredNode {
                name: node.name.clone(),
                address: node.address.clone(),
                key: node.key.clone(),
                limits: Limits {
                    max_concurrent_turns: node.limits.max_concurrent_turns,
                    max_live_sessions: node.limits.max_live_sessions,
                    max_queue_length: node.limits.max_queue_length,
                },
            })
            .collect();
        Self { nodes, dial, log }
    }

    /// The configured nodes, in the order they are tried.
    #[must_use]
    pub fn nodes(&self) -> &[ConfiguredNode] {
        &self.nodes
    }

    /// Places one session on the first node that admits it.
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
            let mut session =
                self.dial
                    .dial(node)
                    .map_err(|detail| PlacementFailure::LinkFailed {
                        node: node.name.clone(),
                        detail,
                    })?;
            session
                .start(thread, spec)
                .map_err(|detail| PlacementFailure::LinkFailed {
                    node: node.name.clone(),
                    detail,
                })?;
            match session.reply() {
                Ok(Frame::Rejected {
                    reason,
                    thread_id,
                    version,
                }) => {
                    if version != FRAME_VERSION || thread_id != thread {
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
                    });
                }
                Err(detail) => {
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
