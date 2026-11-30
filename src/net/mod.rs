//! Shared network decisions that more than one caller has to make the same
//! way.
//!
//! The egress broker and the attachment fetch both take a name from a party
//! they do not fully trust. Each has to find out where the name points before
//! connecting, and connect to the address it found rather than asking the
//! resolver a second time. That rule lives here so the two paths cannot drift.

/// The judgement of whether a resolved address may be connected to, and the
/// address a connection is pinned to.
pub mod public_address;
