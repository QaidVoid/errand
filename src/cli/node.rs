//! Retiring a sandbox this deployment owns, from the terminal.
//!
//! A sandbox is removed only when an operator says so by name and then
//! confirms it. The command reads the deployment id from the state directory
//! so it can tell its own sandboxes from another deployment's, and it refuses
//! to remove a sandbox that still carries a live session. Every outside
//! effect goes through a seam, so the decision can be tested without a
//! backend, a terminal or a filesystem.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::sandbox::backend::{Orphan, SandboxLaunchError};

/// Names the sandboxes a backend left behind, with their deployment labels.
pub type ListOrphans =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<Vec<Orphan>, SandboxLaunchError>> + Send>>>;

/// Removes the named sandboxes, returning how many went.
pub type RemoveOrphans = Arc<dyn Fn(Vec<String>) -> Pin<Box<dyn Future<Output = usize> + Send>>>;

/// Asks the operator to confirm a retirement, answering `true` for yes.
pub type Confirm = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Names the live session in a sandbox, or `None` when it has none.
pub type LiveSessionOf = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// What the command was asked to do and the seams it needs to do it.
pub struct Retire {
    /// The sandbox name the operator gave.
    pub name: String,
    /// This deployment's id, read from the state directory.
    pub deployment: String,
    /// Names the sandboxes a previous run left behind.
    pub list: ListOrphans,
    /// Removes sandboxes by name.
    pub remove: RemoveOrphans,
    /// Asks the operator to confirm.
    pub confirm: Confirm,
    /// Names a live session in a sandbox, if there is one.
    pub live_session: LiveSessionOf,
}

/// What a retirement attempt did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The named sandbox was removed.
    Removed,
    /// No sandbox with that name belongs here.
    NotFound,
    /// The sandbox belongs to another deployment.
    Foreign,
    /// A live session still uses the sandbox.
    Live { session: String },
    /// The operator declined to confirm.
    Declined,
    /// The sandbox list could not be read.
    ListFailed { reason: String },
}

/// Whether `label` names a sandbox this deployment owns.
///
/// A sandbox with no label was made before labels existed and belongs to this
/// deployment. A labelled one belongs here only when this deployment has an
/// id and the two match, so an empty local id leaves every labelled sandbox
/// foreign.
fn owned(label: Option<&str>, deployment: &str) -> bool {
    label.is_none_or(|label| label.is_empty() || (!deployment.is_empty() && label == deployment))
}

/// Retires one sandbox after finding it, checking its owner and its sessions,
/// and getting the operator's confirmation.
///
/// The exact name has to match. A foreign sandbox is never removed, and a
/// sandbox with a live session is named with that session instead. Nothing is
/// removed until the confirmation answers yes.
pub async fn retire(request: &Retire) -> Outcome {
    let orphans = match (request.list)().await {
        Ok(orphans) => orphans,
        Err(error) => {
            return Outcome::ListFailed {
                reason: error.to_string(),
            };
        }
    };
    let Some(found) = orphans.iter().find(|orphan| orphan.name == request.name) else {
        return Outcome::NotFound;
    };
    if !owned(found.deployment.as_deref(), &request.deployment) {
        return Outcome::Foreign;
    }
    if let Some(session) = (request.live_session)(&found.name) {
        return Outcome::Live { session };
    }
    let prompt = format!(
        "remove sandbox {}? this cannot be undone; type yes to go ahead",
        found.name
    );
    if !(request.confirm)(&prompt) {
        return Outcome::Declined;
    }
    let removed = (request.remove)(vec![found.name.clone()]).await;
    if removed == 0 {
        return Outcome::NotFound;
    }
    Outcome::Removed
}

#[cfg(test)]
mod tests;
