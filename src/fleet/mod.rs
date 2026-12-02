//! The head's view of the nodes it can place sessions on.
//!
//! A head answers questions about the fleet from a local registry rather than
//! from the nodes themselves. The registry keeps what each node last reported
//! and the identity of this deployment, so a fleet report still answers when
//! every node is down.

#[allow(
    dead_code,
    reason = "the head that reads the registry arrives in later work"
)]
/// The head's session dispatch over the node links it places.
pub mod head;

/// The durable registry of node heartbeats, counters and deployment identity.
pub mod registry;

#[allow(
    dead_code,
    reason = "the head that places sessions arrives in later work"
)]
/// Static placement of sessions on the configured nodes.
pub mod placement;
