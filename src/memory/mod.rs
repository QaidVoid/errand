//! Durable memory: facts about people and projects, carried between
//! conversations.

/// Memory as a session reaches it, here or across the link to a head.
pub mod handle;
/// The facts on disk, and the budget for recalling them.
pub mod store;
