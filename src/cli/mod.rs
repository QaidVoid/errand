//! The command line: what an operator runs.

/// The `fleet` subcommand, over the head's local view of its nodes.
pub mod fleet;
/// The `node` subcommand, over the sandboxes a node owns.
pub mod node;
/// The `threads` subcommand, over what sessions left on disk.
pub mod threads;
/// The `-v` flags, which say how much the log shows.
pub mod verbosity;
