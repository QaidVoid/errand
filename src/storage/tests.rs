//! Tests for the root plan and the containment rules a path is judged by.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::{Pair, Plan, RootProbe, RootStat};
use crate::config::schema::Config;
use crate::config::validate::validate_config;

/// A probe that answers from values a test configures by path.
#[derive(Debug, Default)]
struct FakeProbe {
    stats: BTreeMap<String, RootStat>,
}

impl FakeProbe {
    fn new() -> Self {
        Self::default()
    }

    fn with(mut self, path: &str, stat: RootStat) -> Self {
        self.stats.insert(path.to_owned(), stat);
        self
    }
}

impl RootProbe for FakeProbe {
    fn stat(&self, path: &str) -> std::io::Result<RootStat> {
        self.stats.get(path).copied().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("no stat for {path}"))
        })
    }
}

fn configuration(project_root: &str, state_dir: &str, extra: &[(&str, &str)]) -> Config {
    let roots: Vec<Value> = extra
        .iter()
        .map(|(project_root, state_dir)| {
            json!({
                "projectRoot": project_root,
                "stateDir": state_dir,
            })
        })
        .collect();
    let mut raw = json!({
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
        "projectRoot": project_root,
        "stateDir": state_dir,
    });
    if !extra.is_empty() {
        raw["storage"] = json!({ "roots": roots });
    }
    validate_config(&raw).expect("a valid configuration")
}

fn plan_of(config: &Config) -> Plan {
    Plan::new(config, Arc::new(FakeProbe::new()))
}

fn text(path: &Path) -> String {
    path.to_str().expect("a UTF-8 path").to_owned()
}

fn make(path: &Path) {
    std::fs::create_dir_all(path).expect("a directory");
}

#[test]
fn the_plan_reads_the_primary_pair_and_the_extras() {
    let config = configuration(
        "/srv/primary/projects",
        "/srv/primary/state",
        &[("/srv/extra/projects", "/srv/extra/state")],
    );
    let plan = plan_of(&config);
    let pairs: Vec<&Pair> = plan.pairs().collect();

    assert!(plan.has_storage());
    assert_eq!(pairs.len(), 2);
    assert!(pairs[0].primary);
    assert_eq!(pairs[0].project_root, "/srv/primary/projects");
    assert_eq!(pairs[0].state_dir, "/srv/primary/state");
    assert!(!pairs[1].primary);
    assert_eq!(pairs[1].project_root, "/srv/extra/projects");
    assert_eq!(pairs[1].state_dir, "/srv/extra/state");
    assert_eq!(plan.primary(), pairs[0]);

    let single = configuration("/srv/primary/projects", "/srv/primary/state", &[]);
    let single = plan_of(&single);
    assert!(!single.has_storage());
    assert_eq!(single.pairs().count(), 1);
}

#[test]
fn a_sibling_prefix_is_not_inside_a_project_root() {
    let dir = TempDir::new().expect("a temp directory");
    let root = dir.path().join("projects");
    let sibling = dir.path().join("projects-old");
    let state = dir.path().join("state");
    make(&root);
    make(&sibling);
    make(&state);

    let plan = plan_of(&configuration(&text(&root), &text(&state), &[]));
    let inside = text(&sibling.join("session"));

    assert!(!plan.contains_project(&inside));
    assert_eq!(plan.pair_for_project(&inside), None);
}

#[test]
fn a_parent_escape_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let root = dir.path().join("projects");
    let state = dir.path().join("state");
    let outside = dir.path().join("outside");
    make(&root);
    make(&state);
    make(&outside);

    let plan = plan_of(&configuration(&text(&root), &text(&state), &[]));
    let escape = text(&root.join("../outside/session"));

    assert!(!plan.contains_project(&escape));
    assert_eq!(plan.pair_for_project(&escape), None);
}

#[test]
fn a_symlink_into_another_root_is_resolved_to_that_root() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let extra_project = dir.path().join("extra");
    let extra_state = dir.path().join("extra-state");
    make(&primary_project);
    make(&primary_state);
    make(&extra_project);
    make(&extra_state);
    make(&extra_project.join("session"));
    std::os::unix::fs::symlink(&extra_project, primary_project.join("link")).expect("a symlink");

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[(&text(&extra_project), &text(&extra_state))],
    ));
    let through_link = text(&primary_project.join("link/session"));

    assert!(plan.contains_project(&through_link));
    let pair = plan
        .pair_for_project(&through_link)
        .expect("the extra pair contains the resolved path");
    assert!(!pair.primary);
    assert_eq!(pair.project_root, text(&extra_project));

    let missing_through_link = text(&primary_project.join("link/missing"));
    let pair = plan
        .pair_for_project(&missing_through_link)
        .expect("the existing part of the path resolves through the link");
    assert!(!pair.primary);
    assert_eq!(pair.project_root, text(&extra_project));
}

#[test]
fn a_missing_path_is_resolved_lexically() {
    let dir = TempDir::new().expect("a temp directory");
    let root = dir.path().join("projects");
    let state = dir.path().join("state");
    make(&root);
    make(&state);

    let plan = plan_of(&configuration(&text(&root), &text(&state), &[]));

    assert!(plan.contains_project(&text(&root.join("missing/deeper"))));
    assert!(plan.contains_project(&text(&root.join("missing/../session"))));
    assert!(!plan.contains_project(&text(&root.join("missing/../../outside"))));
    assert_eq!(
        plan.pair_for_project(&text(&root.join("missing"))),
        Some(plan.primary())
    );
    assert!(plan.contains_state(&text(&state.join("missing"))));
}

#[test]
fn a_dangling_symlink_outside_a_root_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let root = dir.path().join("projects");
    let state = dir.path().join("state");
    let elsewhere = dir.path().join("elsewhere");
    make(&root);
    make(&state);
    std::os::unix::fs::symlink(&elsewhere, root.join("dangling")).expect("a symlink");

    let plan = plan_of(&configuration(&text(&root), &text(&state), &[]));
    let through = text(&root.join("dangling/session"));

    assert!(!plan.contains_project(&through));
    assert_eq!(plan.pair_for_project(&through), None);
    assert!(!plan.contains_project(&text(&root.join("dangling"))));
    assert_eq!(plan.pair_for_project(&text(&root.join("dangling"))), None);
}

#[test]
fn a_dangling_symlink_inside_a_root_is_accepted() {
    let dir = TempDir::new().expect("a temp directory");
    let root = dir.path().join("projects");
    let state = dir.path().join("state");
    make(&root);
    make(&state);
    std::os::unix::fs::symlink(root.join("target"), root.join("inward")).expect("a symlink");

    let plan = plan_of(&configuration(&text(&root), &text(&state), &[]));
    let through = text(&root.join("inward/session"));

    assert!(plan.contains_project(&through));
    assert_eq!(plan.pair_for_project(&through), Some(plan.primary()));
}

#[test]
fn pair_for_project_finds_the_pair_that_contains_a_path() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let extra_project = dir.path().join("extra");
    let extra_state = dir.path().join("extra-state");
    let elsewhere = dir.path().join("elsewhere");
    make(&primary_project);
    make(&primary_state);
    make(&extra_project);
    make(&extra_state);
    make(&elsewhere);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[(&text(&extra_project), &text(&extra_state))],
    ));
    let project_path = text(&extra_project.join("session"));
    let state_path = text(&extra_state.join("session"));

    let pair = plan
        .pair_for_project(&project_path)
        .expect("the extra project root contains the path");
    assert_eq!(pair.project_root, text(&extra_project));
    assert_eq!(plan.pair_for_paths(&state_path, &project_path), Some(pair));
    assert!(plan.contains_state(&state_path));
    assert!(!plan.contains_state(&project_path));
    assert_eq!(
        plan.pair_for_project(&text(&elsewhere.join("session"))),
        None
    );
    assert_eq!(
        plan.pair_for_paths(&state_path, &text(&elsewhere.join("session"))),
        None
    );
}

#[test]
fn the_fake_probe_reports_configured_stats() {
    let probe = FakeProbe::new().with(
        "/srv/extra",
        RootStat {
            dev: 7,
            free: 42,
            is_dir: true,
        },
    );

    assert_eq!(
        probe.stat("/srv/extra").expect("a configured root"),
        RootStat {
            dev: 7,
            free: 42,
            is_dir: true,
        }
    );
    assert!(probe.stat("/srv/missing").is_err());
}
