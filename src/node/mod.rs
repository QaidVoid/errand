//! The node half of a deployment: the process that runs sessions without chat.
//!
//! A node holds provider routes and the session runtime. It never holds a chat
//! token, and the head never holds a provider credential. Everything the two
//! sides exchange goes through the framed messages in [`protocol`], which
//! carry event data and names but no routing or secret material.

/// The persistent session runtime a node keeps across link changes.
pub mod daemon;

/// The node-level writer that drains session queues onto the link.
#[expect(
    dead_code,
    reason = "the node that owns this writer is wired in later work"
)]
pub mod link;

/// The versioned message stream a head and a node exchange.
#[expect(
    dead_code,
    reason = "the transport that sends and receives frames arrives in later work"
)]
pub mod protocol;

/// The framed line stream a node speaks over standard input and output.
pub mod stdio;

/// The pinned `ssh` channel a head opens to one node.
pub mod ssh;
