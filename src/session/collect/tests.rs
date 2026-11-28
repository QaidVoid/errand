use std::path::Path;
use std::sync::Arc;

use super::{Cold, Sweep, cold_sessions, collect, owns_project, remove_path};
use crate::session::registry::ThreadRecord;
use crate::storage::testing::{FakeProbe, stat};
use crate::storage::{Pair, Plan};

const DAY: i64 = 24 * 60 * 60 * 1_000;
const NOW: i64 = 100 * DAY;

struct Roots {
    _root: tempfile::TempDir,
    state: String,
    projects: String,
}

fn roots() -> Roots {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let projects = root.path().join("projects");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&projects).unwrap();
    Roots {
        state: state.display().to_string(),
        projects: projects.display().to_string(),
        _root: root,
    }
}

fn pair(roots: &Roots, primary: bool) -> Pair {
    Pair {
        project_root: roots.projects.clone(),
        state_dir: roots.state.clone(),
        primary,
    }
}

fn plan_for(roots: &Roots) -> Plan {
    plan_with(roots, None)
}

/// A plan with no storage section, as a single-root host configures it.
fn single_root_plan(roots: &Roots) -> Plan {
    let raw = serde_json::json!({
        "chat": {
            "token": "a.token.value",
            "channelId": "111222333444555666",
            "allowedUserIds": ["777888999000111222"],
        },
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": {
                    "credentialName": "ANTHROPIC_API_KEY",
                    "credential": "secret-value",
                },
            },
        },
        "projectRoot": roots.projects,
        "stateDir": roots.state,
    });
    let config =
        crate::config::validate::validate_config(&raw).expect("the test configuration is accepted");
    Plan::new(&config, Arc::new(FakeProbe::new()))
}

fn plan_with(primary: &Roots, extra: Option<(&Roots, bool)>) -> Plan {
    let mut probe = FakeProbe::new()
        .with(&primary.state, stat(1, 1_000_000))
        .with(&primary.projects, stat(1, 1_000_000));
    let mut extras = Vec::new();
    if let Some((extra, available)) = extra {
        if available {
            probe = probe
                .with(&extra.state, stat(2, 1_000_000))
                .with(&extra.projects, stat(2, 1_000_000))
                .with("/", stat(1, 1_000_000));
        }
        extras.push(pair(extra, false));
    }
    Plan::from_pairs(pair(primary, true), extras, Arc::new(probe))
}

/// A session as a launch leaves it: its state, its record, and its project.
fn session(roots: &Roots, session_id: &str, project: &str) {
    for directory in [
        Path::new(&roots.state).join(session_id),
        Path::new(&roots.state).join(format!("{session_id}.record")),
        Path::new(&roots.projects).join(project),
    ] {
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("held"), "x".repeat(10)).unwrap();
    }
}

fn record(roots: &Roots, session_id: &str, project: &str, updated_at: i64) -> ThreadRecord {
    ThreadRecord {
        thread_id: format!("thread-{session_id}"),
        session_id: session_id.to_owned(),
        state_dir: Path::new(&roots.state)
            .join(session_id)
            .display()
            .to_string(),
        project_name: project.to_owned(),
        project_path: Path::new(&roots.projects)
            .join(project)
            .display()
            .to_string(),
        owner_id: "u".to_owned(),
        guests: Vec::new(),
        provider: None,
        model: None,
        subagent: None,
        stopped: false,
        updated_at,
    }
}

fn sweep<'a>(plan: &'a Plan, is_live: &'a dyn Fn(&str) -> bool) -> Sweep<'a> {
    Sweep {
        plan,
        now_ms: NOW,
        older_than_ms: 30 * DAY,
        is_live,
    }
}

/// An unnamed project that is a link to another session's project is not its
/// own, so collecting it leaves the other session's directory alone.
#[test]
fn an_unnamed_project_linked_to_another_sessions_project_is_not_its_own() {
    let roots = roots();
    let other = Path::new(&roots.projects).join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::os::unix::fs::symlink(&other, Path::new(&roots.projects).join("s-1")).unwrap();

    let unnamed = record(&roots, "s-1", "s-1", NOW);
    let mut named = record(&roots, "s-2", "named", NOW);
    named.project_path = other.display().to_string();

    assert!(!owns_project(&unnamed, &[unnamed.clone(), named]));
}

fn ids(cold: &[Cold]) -> Vec<&str> {
    cold.iter().map(|cold| cold.session_id.as_str()).collect()
}

/// Only what has gone unused past the window is cold, and a live session is
/// not, whatever the index says of it.
#[test]
fn only_a_session_unused_past_the_window_and_not_live_is_cold() {
    let roots = roots();
    for id in ["old", "fresh", "running"] {
        session(&roots, id, id);
    }
    let records = [
        record(&roots, "old", "old", NOW - 40 * DAY),
        record(&roots, "fresh", "fresh", NOW - DAY),
        record(&roots, "running", "running", NOW - 40 * DAY),
    ];
    let live = |id: &str| id == "running";
    let plan = plan_for(&roots);

    let cold = cold_sessions(&sweep(&plan, &live), &records, false).cold;

    assert_eq!(ids(&cold), ["old"]);
    assert_eq!(cold[0].thread_id.as_deref(), Some("thread-old"));
    assert_eq!(cold[0].paths().len(), 3);
    assert_eq!(cold[0].bytes, 30);
}

/// An unnamed session's project goes with it. A named project stays, though
/// the session that worked in it is collected.
#[test]
fn an_unnamed_project_goes_and_a_named_one_stays() {
    let roots = roots();
    session(&roots, "abc123", "abc123");
    session(&roots, "demo-def456", "demo");
    let records = [
        record(&roots, "abc123", "abc123", 0),
        record(&roots, "demo-def456", "demo", 0),
    ];
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let sweep = sweep(&plan, &live);

    for cold in cold_sessions(&sweep, &records, false).cold {
        collect(&sweep, &cold).expect("collected");
    }

    assert!(!Path::new(&roots.projects).join("abc123").exists());
    assert!(Path::new(&roots.projects).join("demo").exists());
    for gone in [
        "abc123",
        "abc123.record",
        "demo-def456",
        "demo-def456.record",
    ] {
        assert!(!Path::new(&roots.state).join(gone).exists(), "{gone}");
    }
}

/// A state directory the index no longer names is taken only when asked for,
/// since an index that would not load reads as empty, and then by its own
/// age. What the daemon keeps in the state root is never taken for a session.
#[test]
fn an_unindexed_state_directory_is_taken_only_when_asked_and_by_its_age() {
    let roots = roots();
    session(&roots, "orphan", "orphan");
    std::fs::create_dir_all(Path::new(&roots.state).join("probe")).unwrap();
    std::fs::write(Path::new(&roots.state).join("memory.db"), "").unwrap();
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let mut judged = sweep(&plan, &live);
    judged.now_ms = crate::log::now_ms() + 40 * DAY;

    assert!(
        cold_sessions(&judged, &[], false).cold.is_empty(),
        "not asked for"
    );
    let cold = cold_sessions(&judged, &[], true).cold;
    assert_eq!(ids(&cold), ["orphan"]);
    collect(&judged, &cold[0]).expect("collected");
    assert!(!Path::new(&roots.state).join("orphan").exists());

    session(&roots, "fresh", "fresh");
    judged.now_ms = crate::log::now_ms();
    assert!(
        cold_sessions(&judged, &[], true).cold.is_empty(),
        "a fresh one is kept"
    );

    session(&roots, "running", "running");
    judged.now_ms = crate::log::now_ms() + 40 * DAY;
    let live = |id: &str| id != "nothing";
    judged.is_live = &live;
    assert!(
        cold_sessions(&judged, &[], true).cold.is_empty(),
        "a live one is kept"
    );
}

/// A broker directory is not a session, even when no record names it, so an
/// unindexed sweep leaves it alone.
#[test]
fn a_broker_directory_is_not_a_session() {
    let roots = roots();
    std::fs::create_dir_all(Path::new(&roots.state).join("abc123.broker")).unwrap();
    std::fs::create_dir_all(Path::new(&roots.state).join("probe")).unwrap();
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let mut judged = sweep(&plan, &live);
    judged.now_ms = crate::log::now_ms() + 40 * DAY;

    let cold = cold_sessions(&judged, &[], true).cold;

    assert!(cold.is_empty(), "{cold:?}");
    assert!(Path::new(&roots.state).join("abc123.broker").exists());
    assert!(Path::new(&roots.state).join("probe").exists());
}

/// A session's broker directory is removed with the rest of it.
#[test]
fn a_broker_directory_is_removed_with_its_session() {
    let roots = roots();
    session(&roots, "abc123", "abc123");
    let broker = Path::new(&roots.state).join("abc123.broker");
    std::fs::create_dir_all(&broker).unwrap();
    std::fs::write(broker.join("socket"), "x").unwrap();
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let sweep = sweep(&plan, &live);

    let cold = cold_sessions(&sweep, &[record(&roots, "abc123", "abc123", 0)], false).cold;

    assert_eq!(ids(&cold), ["abc123"]);
    assert_eq!(cold[0].broker_dir, broker);
    assert_eq!(cold[0].paths().len(), 4);
    assert_eq!(cold[0].paths_for_guest().len(), 3);
    assert_eq!(cold[0].bytes, 31);
    collect(&sweep, &cold[0]).expect("collected");
    assert!(!broker.exists());
}

/// Unindexed, a project goes with its state only when the id is a bare token,
/// as an unnamed session's is, and no entry works in that directory.
#[test]
fn an_unindexed_project_goes_only_when_it_can_only_be_the_sessions() {
    let roots = roots();
    for id in ["abc123", "def456", "demo-ghi789"] {
        session(&roots, id, id);
    }
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let mut judged = sweep(&plan, &live);
    judged.now_ms = crate::log::now_ms() + 40 * DAY;
    let mut named = record(&roots, "demo2-jkl012", "def456", judged.now_ms);
    named.project_path = Path::new(&roots.projects)
        .join("def456")
        .display()
        .to_string();

    let mut cold = cold_sessions(&judged, &[named], true).cold;
    cold.sort_by(|a, b| a.session_id.cmp(&b.session_id));

    let unnamed: Vec<_> = cold
        .iter()
        .map(|cold| (cold.session_id.as_str(), cold.project_path.is_some()))
        .collect();
    assert_eq!(
        unnamed,
        [("abc123", true), ("def456", false), ("demo-ghi789", false)]
    );
}

/// An unindexed project another session reaches through a link is that
/// session's too, so the scan leaves it alone.
#[test]
fn an_unindexed_project_linked_from_another_session_stays() {
    let roots = roots();
    session(&roots, "abc123", "abc123");
    session(&roots, "named-x", "other");
    let link = Path::new(&roots.projects).join("link");
    std::os::unix::fs::symlink(Path::new(&roots.projects).join("abc123"), &link).unwrap();

    let mut named = record(&roots, "named-x", "other", NOW);
    named.project_path = link.display().to_string();
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let mut judged = sweep(&plan, &live);
    judged.now_ms = crate::log::now_ms() + 40 * DAY;

    let cold = cold_sessions(&judged, &[named], true).cold;
    let found = cold
        .iter()
        .find(|cold| cold.session_id == "abc123")
        .expect("the unindexed session is cold");

    assert!(found.project_path.is_none());
    collect(&judged, found).expect("collected");
    assert!(Path::new(&roots.projects).join("abc123").exists());
}

/// An unnamed session's directory that a later session took as its named
/// project is that session's too, and stays when the old one is collected.
#[test]
fn a_project_another_session_named_stays() {
    let roots = roots();
    session(&roots, "abc123", "abc123");
    let mut later = record(&roots, "abc123-def456", "abc123", NOW);
    later.project_path = Path::new(&roots.projects)
        .join("abc123")
        .display()
        .to_string();
    let records = [record(&roots, "abc123", "abc123", 0), later];
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let sweep = sweep(&plan, &live);

    let cold = cold_sessions(&sweep, &records, false).cold;

    assert_eq!(ids(&cold), ["abc123"]);
    assert!(cold[0].project_path.is_none());
    collect(&sweep, &cold[0]).expect("collected");
    assert!(Path::new(&roots.projects).join("abc123").exists());
}

/// A session whose index entry is old but whose transcript was written
/// recently is still in use, and is kept.
#[test]
fn a_recent_turn_keeps_a_session_its_index_calls_old() {
    let roots = roots();
    session(&roots, "busy", "busy");
    std::fs::write(
        Path::new(&roots.state).join("busy.record/transcript.jsonl"),
        "{}\n",
    )
    .unwrap();
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let mut judged = sweep(&plan, &live);
    judged.now_ms = crate::log::now_ms();

    let cold = cold_sessions(&judged, &[record(&roots, "busy", "busy", 0)], false).cold;

    assert!(cold.is_empty(), "{cold:?}");
}

/// A record on an extra pair is judged and collected from that pair, not
/// from the primary roots.
#[test]
fn a_record_on_an_extra_pair_is_collected_from_it() {
    let primary = roots();
    let extra = roots();
    session(&extra, "abc123", "abc123");
    let plan = plan_with(&primary, Some((&extra, true)));
    let live = |_: &str| false;
    let sweep = sweep(&plan, &live);

    let found = cold_sessions(&sweep, &[record(&extra, "abc123", "abc123", 0)], false);

    assert_eq!(ids(&found.cold), ["abc123"]);
    assert_eq!(
        found.cold[0].state_dir,
        Path::new(&extra.state).join("abc123")
    );
    assert_eq!(
        found.cold[0].project_path.as_deref(),
        Some(Path::new(&extra.projects).join("abc123").as_path())
    );
    collect(&sweep, &found.cold[0]).expect("collected");
    assert!(!Path::new(&extra.state).join("abc123").exists());
    assert!(!Path::new(&extra.projects).join("abc123").exists());
}

/// A record on an unavailable pair is reported as skipped, never collected,
/// and its data stays.
#[test]
fn a_record_on_an_unavailable_pair_is_skipped() {
    let primary = roots();
    let extra = roots();
    session(&extra, "abc123", "abc123");
    let plan = plan_with(&primary, Some((&extra, false)));
    let live = |_: &str| false;
    let sweep = sweep(&plan, &live);

    let found = cold_sessions(&sweep, &[record(&extra, "abc123", "abc123", 0)], false);

    assert!(found.cold.is_empty(), "{found:?}");
    assert_eq!(found.skipped.len(), 1);
    assert_eq!(found.skipped[0].session_id, "abc123");
    assert_eq!(found.skipped[0].thread_id.as_deref(), Some("thread-abc123"));
    assert!(found.skipped[0].root_unavailable);
    assert!(Path::new(&extra.state).join("abc123").exists());
}

/// A record whose state directory cannot be resolved because its root is
/// unusable is reported as skipped for an unavailable pair.
#[test]
fn a_record_under_an_unresolvable_root_is_skipped_as_unavailable() {
    let primary = roots();
    let extra = roots();
    std::fs::remove_dir_all(&extra.state).unwrap();
    std::fs::write(&extra.state, "not a directory").unwrap();
    let plan = plan_with(&primary, Some((&extra, false)));
    let live = |_: &str| false;

    let found = cold_sessions(
        &sweep(&plan, &live),
        &[record(&extra, "abc123", "abc123", 0)],
        false,
    );

    assert!(found.cold.is_empty(), "{found:?}");
    assert_eq!(found.skipped.len(), 1);
    assert!(
        found.skipped[0].reason.contains("could not be resolved"),
        "{found:?}"
    );
    assert!(found.skipped[0].root_unavailable);
}

/// A record whose paths do not belong to the plan is reported as skipped.
#[test]
fn a_record_that_fails_validation_is_skipped() {
    let roots = roots();
    let mut bad = record(&roots, "abc123", "abc123", 0);
    bad.state_dir = Path::new(&roots.projects)
        .join("abc123")
        .display()
        .to_string();
    let live = |_: &str| false;
    let plan = plan_for(&roots);

    let found = cold_sessions(&sweep(&plan, &live), &[bad], false);

    assert!(found.cold.is_empty(), "{found:?}");
    assert_eq!(found.skipped.len(), 1);
    assert!(!found.skipped[0].reason.is_empty());
    assert!(!found.skipped[0].root_unavailable);
}

/// A record whose session id is not a plausible name is reported as skipped,
/// so it is never collected and never forgotten.
#[test]
fn a_record_with_an_implausible_id_is_skipped() {
    let roots = roots();
    std::fs::create_dir_all(Path::new(&roots.state).join("bad name")).unwrap();
    std::fs::create_dir_all(Path::new(&roots.projects).join("demo")).unwrap();
    let bad = record(&roots, "bad name", "demo", 0);
    let live = |_: &str| false;
    let plan = plan_for(&roots);

    let found = cold_sessions(&sweep(&plan, &live), &[bad], false);

    assert!(found.cold.is_empty(), "{found:?}");
    assert_eq!(found.skipped.len(), 1);
    assert_eq!(found.skipped[0].session_id, "bad name");
    assert_eq!(
        found.skipped[0].thread_id.as_deref(),
        Some("thread-bad name")
    );
    assert!(!found.skipped[0].root_unavailable);
}

/// An unnamed project on an extra pair goes with its session.
#[test]
fn an_unnamed_project_on_an_extra_pair_goes() {
    let primary = roots();
    let extra = roots();
    session(&extra, "abc123", "abc123");
    let plan = plan_with(&primary, Some((&extra, true)));
    let live = |_: &str| false;
    let sweep = sweep(&plan, &live);

    let cold = cold_sessions(&sweep, &[record(&extra, "abc123", "abc123", 0)], false).cold;

    assert_eq!(ids(&cold), ["abc123"]);
    collect(&sweep, &cold[0]).expect("collected");
    assert!(!Path::new(&extra.projects).join("abc123").exists());
}

/// Unindexed state is found under every available state root.
#[test]
fn unindexed_state_is_found_on_two_roots() {
    let primary = roots();
    let extra = roots();
    session(&primary, "aaa111", "aaa111");
    session(&extra, "bbb222", "bbb222");
    let live = |_: &str| false;
    let plan = plan_with(&primary, Some((&extra, true)));
    let mut judged = sweep(&plan, &live);
    judged.now_ms = crate::log::now_ms() + 40 * DAY;

    let mut cold = cold_sessions(&judged, &[], true).cold;
    cold.sort_by(|a, b| a.session_id.cmp(&b.session_id));

    assert_eq!(ids(&cold), ["aaa111", "bbb222"]);
    assert_eq!(cold[0].state_dir, Path::new(&primary.state).join("aaa111"));
    assert_eq!(cold[1].state_dir, Path::new(&extra.state).join("bbb222"));
    for session in &cold {
        collect(&judged, session).expect("collected");
    }
    assert!(!Path::new(&primary.state).join("aaa111").exists());
    assert!(!Path::new(&extra.state).join("bbb222").exists());
}

/// An unavailable state root is not read by the unindexed scan, so what it
/// holds is left alone.
#[test]
fn an_unavailable_root_is_skipped_by_the_unindexed_scan() {
    let primary = roots();
    let extra = roots();
    session(&primary, "aaa111", "aaa111");
    session(&extra, "bbb222", "bbb222");
    let live = |_: &str| false;
    let plan = plan_with(&primary, Some((&extra, false)));
    let mut judged = sweep(&plan, &live);
    judged.now_ms = crate::log::now_ms() + 40 * DAY;

    let cold = cold_sessions(&judged, &[], true).cold;

    assert_eq!(ids(&cold), ["aaa111"]);
    assert!(Path::new(&extra.state).join("bbb222").exists());
}

/// Without a storage section there is no pair to probe, so the unindexed
/// scan reads the primary state root directly.
#[test]
fn a_single_root_plan_scans_unindexed_state_without_a_probe() {
    let roots = roots();
    session(&roots, "abc123", "abc123");
    let live = |_: &str| false;
    let plan = single_root_plan(&roots);
    let mut judged = sweep(&plan, &live);
    judged.now_ms = crate::log::now_ms() + 40 * DAY;

    let cold = cold_sessions(&judged, &[], true).cold;

    assert_eq!(ids(&cold), ["abc123"]);
}

/// A bare-token project on an extra pair is looked for under that pair's
/// project root, not the primary one.
#[test]
fn a_bare_token_project_on_an_extra_pair_comes_only_from_that_pair() {
    let primary = roots();
    let extra = roots();
    std::fs::create_dir_all(Path::new(&primary.projects).join("abc123")).unwrap();
    session(&extra, "abc123", "abc123");
    let live = |_: &str| false;
    let plan = plan_with(&primary, Some((&extra, true)));
    let mut judged = sweep(&plan, &live);
    judged.now_ms = crate::log::now_ms() + 40 * DAY;

    let cold = cold_sessions(&judged, &[], true).cold;

    assert_eq!(ids(&cold), ["abc123"]);
    assert_eq!(
        cold[0].project_path.as_deref(),
        Some(Path::new(&extra.projects).join("abc123").as_path())
    );
    collect(&judged, &cold[0]).expect("collected");
    assert!(Path::new(&primary.projects).join("abc123").exists());
    assert!(!Path::new(&extra.projects).join("abc123").exists());
}

/// A named project is the operator's and stays, whatever the session did.
#[test]
fn a_named_project_is_left_alone() {
    let roots = roots();
    session(&roots, "demo-abc123", "demo");
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let sweep = sweep(&plan, &live);

    let cold = cold_sessions(&sweep, &[record(&roots, "demo-abc123", "demo", 0)], false).cold;

    assert_eq!(ids(&cold), ["demo-abc123"]);
    assert!(cold[0].project_path.is_none());
    collect(&sweep, &cold[0]).expect("collected");
    assert!(Path::new(&roots.projects).join("demo").exists());
}

/// A record whose paths are all already gone is still collected, so the
/// caller forgets its index entry.
#[test]
fn a_record_whose_paths_are_gone_is_still_collected() {
    let roots = roots();
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let sweep = sweep(&plan, &live);

    let cold = cold_sessions(&sweep, &[record(&roots, "abc123", "abc123", 0)], false).cold;

    assert_eq!(ids(&cold), ["abc123"]);
    assert!(cold[0].paths().is_empty());
    assert_eq!(cold[0].thread_id.as_deref(), Some("thread-abc123"));
    collect(&sweep, &cold[0]).expect("nothing to delete");
}

/// A plan with no storage section reads only the primary roots and never
/// probes a root for availability.
#[test]
fn a_single_root_plan_needs_no_availability_probe() {
    let roots = roots();
    session(&roots, "abc123", "abc123");
    let live = |_: &str| false;
    let plan = single_root_plan(&roots);

    let cold = cold_sessions(
        &sweep(&plan, &live),
        &[record(&roots, "abc123", "abc123", 0)],
        false,
    )
    .cold;

    assert_eq!(ids(&cold), ["abc123"]);
}

/// A link at a session's state name is removed as a link, and what it points
/// at survives.
#[test]
fn a_state_link_is_removed_without_its_target() {
    let roots = roots();
    let target = Path::new(&roots.state).join("sub/abc123");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("precious"), "keep").unwrap();
    let link = Path::new(&roots.state).join("abc123");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    std::fs::create_dir_all(Path::new(&roots.state).join("abc123.record")).unwrap();
    std::fs::create_dir_all(Path::new(&roots.projects).join("abc123")).unwrap();
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let sweep = sweep(&plan, &live);

    let cold = cold_sessions(&sweep, &[record(&roots, "abc123", "abc123", 0)], false).cold;

    assert_eq!(cold[0].state_dir, link);
    collect(&sweep, &cold[0]).expect("collected");
    assert!(std::fs::symlink_metadata(&link).is_err());
    assert!(target.join("precious").exists());
}

/// A link at a session's project name is removed as a link, and what it
/// points at survives.
#[test]
fn a_project_link_is_removed_without_its_target() {
    let roots = roots();
    let target = Path::new(&roots.projects).join("real");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("precious"), "keep").unwrap();
    let link = Path::new(&roots.projects).join("abc123");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    std::fs::create_dir_all(Path::new(&roots.state).join("abc123")).unwrap();
    std::fs::create_dir_all(Path::new(&roots.state).join("abc123.record")).unwrap();
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let sweep = sweep(&plan, &live);

    let cold = cold_sessions(&sweep, &[record(&roots, "abc123", "abc123", 0)], false).cold;

    assert_eq!(cold[0].project_path.as_deref(), Some(link.as_path()));
    collect(&sweep, &cold[0]).expect("collected");
    assert!(std::fs::symlink_metadata(&link).is_err());
    assert!(target.join("precious").exists());
}

/// Nothing outside a configured root and no configured root itself is
/// deleted, and a path that is not there is nothing to do.
#[test]
fn nothing_outside_a_root_or_the_root_itself_is_deleted() {
    let roots = roots();
    let plan = plan_for(&roots);
    let outside = tempfile::tempdir().unwrap();
    let precious = outside.path().join("precious");
    std::fs::write(&precious, "keep").unwrap();

    assert!(remove_path(&plan, &precious).is_err());
    assert!(precious.exists());
    assert!(remove_path(&plan, Path::new(&roots.state)).is_err());
    assert!(remove_path(&plan, Path::new(&roots.projects)).is_err());
    assert!(Path::new(&roots.state).exists());
    assert!(Path::new(&roots.projects).exists());
    remove_path(&plan, &Path::new(&roots.state).join("missing")).expect("nothing to do");
}

/// A link under a root is removed as a link, and what it points at survives.
#[test]
fn a_link_is_removed_without_its_target() {
    let roots = roots();
    let plan = plan_for(&roots);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("precious"), "keep").unwrap();
    let link = Path::new(&roots.state).join("linked");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();

    remove_path(&plan, &link).expect("the link is removed");

    assert!(std::fs::symlink_metadata(&link).is_err());
    assert!(outside.path().join("precious").exists());
}

/// A file under a root is removed, and a missing path is nothing to do.
#[test]
fn a_file_under_a_root_is_removed_and_a_missing_one_is_nothing() {
    let roots = roots();
    let plan = plan_for(&roots);
    let file = Path::new(&roots.state).join("stuck");
    std::fs::write(&file, "not a directory").unwrap();

    remove_path(&plan, &file).expect("the file is removed");

    assert!(std::fs::symlink_metadata(&file).is_err());
    remove_path(&plan, &file).expect("nothing to do");
}

/// A path that fails to delete stops the collection, so the caller keeps the
/// index entry and a later sweep tries again.
#[test]
fn a_failed_delete_stops_the_collection() {
    let roots = roots();
    let outside = tempfile::tempdir().unwrap();
    let stuck = outside.path().join("stuck");
    std::fs::create_dir_all(&stuck).unwrap();
    let live = |_: &str| false;
    let plan = plan_for(&roots);
    let sweep = sweep(&plan, &live);
    let cold = Cold {
        session_id: "stuck".to_owned(),
        thread_id: None,
        state_dir: stuck.clone(),
        project_path: None,
        record_dir: outside.path().join("stuck.record"),
        broker_dir: outside.path().join("stuck.broker"),
        bytes: 0,
    };

    let failed = collect(&sweep, &cold).expect_err("refused");

    assert!(failed.contains("stuck"), "{failed}");
    assert!(stuck.exists());
}
