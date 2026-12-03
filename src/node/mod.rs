//! The node half of a deployment: the process that runs sessions without chat.
//!
//! A node holds provider routes and the session runtime. It never holds a chat
//! token, and the head never holds a provider credential. Everything the two
//! sides exchange goes through the framed messages in [`protocol`], which
//! carry event data and names but no routing or secret material.

/// The persistent session runtime a node keeps across link changes.
pub mod daemon;

/// The node-level writer that drains session queues onto the link.
pub mod link;

/// The versioned message stream a head and a node exchange.
pub mod protocol;

/// The session manager and queues behind a node's control link.
pub mod runtime;

/// The unix socket a node listens on and the byte relay that reaches it.
pub mod socket;

/// The node's control link over its unix socket.
pub mod server;

/// The framed line stream a node speaks over standard input and output.
pub mod stdio;

/// The pinned `ssh` channel a head opens to one node.
pub mod ssh;
