//! Tests for retiring a sandbox by name.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use super::{Confirm, ListOrphans, LiveSessionOf, Outcome, RemoveOrphans, Retire, retire};
use crate::sandbox::backend::{Orphan, SandboxLaunchError};

const DEPLOYMENT: &str = "11111111-2222-3333-4444-555555555555";

/// A log of strings seen by a seam.
type Log = Arc<Mutex<Vec<String>>>;

/// The request and the logs the seams recorded.
type Fixture = (Retire, Log, Log);

/// Retiring a named sandbox is a real command, named in the usage text and
/// matched by dispatch, not an unknown command.
#[test]
fn dispatches_retire() {
    let args = vec![
        "node".to_owned(),
        "retire".to_owned(),
        "errand-s-1".to_owned(),
    ];
    assert!(crate::is_node_retire(&args));
    assert!(!crate::is_node_retire(&["node".to_owned()]));
    assert!(!crate::is_node_retire(&[
        "threads".to_owned(),
        "retire".to_owned()
    ]));
    let usage_line = crate::usage(&BTreeMap::new())
        .lines()
        .find(|line| line.contains("node retire"))
        .expect("the usage text names retire")
        .to_owned();
    assert!(usage_line.is_ascii(), "{usage_line}");
}

/// Builds a request over a fixed orphan list, recording the names removed and
/// the confirmation prompt shown.
fn request(
    orphans: Vec<Orphan>,
    deployment: &str,
    answer: bool,
    live: Option<(String, String)>,
) -> Fixture {
    let removed = Arc::new(Mutex::new(Vec::new()));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let list_removed = Arc::clone(&removed);
    let list_prompts = Arc::clone(&prompts);
    let list: ListOrphans = Arc::new(move || {
        let orphans = orphans.clone();
        Box::pin(async move { Ok(orphans) })
    });
    let remove: RemoveOrphans = Arc::new(move |names: Vec<String>| {
        let removed = Arc::clone(&list_removed);
        Box::pin(async move {
            removed.lock().expect("the removal log").extend(names);
            1
        })
    });
    let confirm: Confirm = Arc::new(move |prompt: &str| {
        list_prompts
            .lock()
            .expect("the prompt log")
            .push(prompt.to_owned());
        answer
    });
    let live_session: LiveSessionOf = Arc::new(move |name: &str| {
        live.as_ref()
            .and_then(|(sandbox, session)| (sandbox == name).then(|| session.clone()))
    });
    (
        Retire {
            name: "errand-s-1".to_owned(),
            deployment: deployment.to_owned(),
            list,
            remove,
            confirm,
            live_session,
        },
        removed,
        prompts,
    )
}

fn orphan(name: &str, deployment: Option<&str>) -> Orphan {
    Orphan {
        name: name.to_owned(),
        deployment: deployment.map(str::to_owned),
    }
}

/// An owned sandbox with an exact name match is removed once confirmed.
#[tokio::test]
async fn an_owned_sandbox_is_retired_after_confirmation() {
    let (request, removed, prompts) = request(
        vec![
            orphan("errand-s-other", Some(DEPLOYMENT)),
            orphan("errand-s-1", Some(DEPLOYMENT)),
        ],
        DEPLOYMENT,
        true,
        None,
    );

    assert_eq!(retire(&request).await, Outcome::Removed);
    assert_eq!(
        *removed.lock().expect("the removal log"),
        vec!["errand-s-1".to_owned()]
    );
    let prompts = prompts.lock().expect("the prompt log");
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("errand-s-1"), "{}", prompts[0]);
}

/// A sandbox labelled by another deployment is left alone.
#[tokio::test]
async fn a_foreign_sandbox_is_refused() {
    let (request, removed, prompts) = request(
        vec![orphan("errand-s-1", Some("another-deployment"))],
        DEPLOYMENT,
        true,
        None,
    );

    assert_eq!(retire(&request).await, Outcome::Foreign);
    assert!(removed.lock().expect("the removal log").is_empty());
    assert!(prompts.lock().expect("the prompt log").is_empty());
}

/// A sandbox that still has a live session is not removed, and the session is
/// named in the outcome.
#[tokio::test]
async fn a_live_session_refuses_retirement_and_is_named() {
    let (request, removed, prompts) = request(
        vec![orphan("errand-s-1", Some(DEPLOYMENT))],
        DEPLOYMENT,
        true,
        Some(("errand-s-1".to_owned(), "s-1".to_owned())),
    );

    assert_eq!(
        retire(&request).await,
        Outcome::Live {
            session: "s-1".to_owned()
        }
    );
    assert!(removed.lock().expect("the removal log").is_empty());
    assert!(prompts.lock().expect("the prompt log").is_empty());
}

/// A declined confirmation removes nothing.
#[tokio::test]
async fn a_declined_confirmation_removes_nothing() {
    let (request, removed, prompts) = request(
        vec![orphan("errand-s-1", Some(DEPLOYMENT))],
        DEPLOYMENT,
        false,
        None,
    );

    assert_eq!(retire(&request).await, Outcome::Declined);
    assert!(removed.lock().expect("the removal log").is_empty());
    assert_eq!(prompts.lock().expect("the prompt log").len(), 1);
}

/// A name that matches no sandbox removes nothing.
#[tokio::test]
async fn an_unknown_name_is_not_found() {
    let (request, removed, prompts) = request(
        vec![orphan("errand-s-2", Some(DEPLOYMENT))],
        DEPLOYMENT,
        true,
        None,
    );

    assert_eq!(retire(&request).await, Outcome::NotFound);
    assert!(removed.lock().expect("the removal log").is_empty());
    assert!(prompts.lock().expect("the prompt log").is_empty());
}

/// A failed listing is reported rather than read as an empty set.
#[tokio::test]
async fn a_failed_listing_is_reported() {
    let removed = Arc::new(Mutex::new(Vec::new()));
    let list: ListOrphans = Arc::new(|| {
        Box::pin(async {
            Err(SandboxLaunchError(
                "the sandbox tool did not answer".to_owned(),
            ))
        })
    });
    let remove: RemoveOrphans = Arc::new(move |names: Vec<String>| {
        let removed = Arc::clone(&removed);
        Box::pin(async move {
            removed.lock().expect("the removal log").extend(names);
            1
        })
    });
    let request = Retire {
        name: "errand-s-1".to_owned(),
        deployment: DEPLOYMENT.to_owned(),
        list,
        remove,
        confirm: Arc::new(|_| true),
        live_session: Arc::new(|_| None),
    };

    assert_eq!(
        retire(&request).await,
        Outcome::ListFailed {
            reason: "the sandbox tool did not answer".to_owned()
        }
    );
}
