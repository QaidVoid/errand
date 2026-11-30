use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::{
    Api, ApiCall, ApiReply, PullRequestError, Ran, Repo, Request, Run, Sleep, current_branch,
    find_repository, open_pull_request, origin_remote, parse_remote, pull_request_body,
    refuse_borrowed_store, run_command, snapshot_git_directory,
};
use crate::config::schema::ForgeConfig;
use crate::session::github::SessionLinks;

type Answer = (u16, serde_json::Value);

fn github() -> ForgeConfig {
    ForgeConfig {
        kind: crate::config::schema::ForgeKind::Github,
        url: None,
        token: "ghp-value".to_owned(),
        user_name: "errand-bot".to_owned(),
        user_email: "bot@example.com".to_owned(),
        trigger: None,
        app: None,
    }
}

fn forgejo(url: &str) -> ForgeConfig {
    ForgeConfig {
        kind: crate::config::schema::ForgeKind::Forgejo,
        url: Some(url.to_owned()),
        ..github()
    }
}

fn ok(stdout: &str) -> Ran {
    Ran {
        code: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

const KNOWN_GIT: [&str; 4] = ["rev-parse", "remote", "push", "log"];

/// A git that answers by subcommand, and records everything it was asked.
struct FakeGit {
    answers: BTreeMap<String, Ran>,
    calls: Mutex<Vec<RecordedCall>>,
}

struct RecordedCall {
    args: Vec<String>,
    env: Option<BTreeMap<String, String>>,
    cwd: Option<String>,
}

impl Clone for RecordedCall {
    fn clone(&self) -> Self {
        Self {
            args: self.args.clone(),
            env: self.env.clone(),
            cwd: self.cwd.clone(),
        }
    }
}

impl FakeGit {
    /// The git dir a real repository resolves to is inside it. A test that is
    /// proving a redirect out of the tree answers this itself.
    fn answer(&self, command: &[String], cwd: Option<&str>) -> Ran {
        if command.iter().any(|word| word == "--absolute-git-dir")
            && !self.answers.contains_key("--absolute-git-dir")
        {
            return ok(&format!("{}/.git\n", cwd.unwrap_or_default()));
        }
        let subcommand = command
            .iter()
            .find(|word| self.answers.contains_key(*word) || KNOWN_GIT.contains(&word.as_str()))
            .map(String::as_str)
            .unwrap_or_default();
        self.answers
            .get(subcommand)
            .cloned()
            .unwrap_or_else(|| ok(""))
    }

    fn call_pushing(&self) -> Option<RecordedCall> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .find(|call| call.args.iter().any(|word| word == "push"))
            .cloned()
    }
}

fn fake_git(answers: BTreeMap<String, Ran>) -> (Arc<FakeGit>, Run) {
    let fake = Arc::new(FakeGit {
        answers,
        calls: Mutex::new(Vec::new()),
    });
    let runner = Arc::clone(&fake);
    let run: Run = Arc::new(move |command, cwd, env| {
        let fake = Arc::clone(&runner);
        Box::pin(async move {
            fake.calls.lock().unwrap().push(RecordedCall {
                args: command.clone(),
                env: Some(env),
                cwd: cwd.clone(),
            });
            fake.answer(&command, cwd.as_deref())
        })
    });
    (fake, run)
}

fn plain_git() -> (Arc<FakeGit>, Run) {
    fake_git(BTreeMap::new())
}

struct FakeApi {
    answers: BTreeMap<String, Answer>,
    paths: Mutex<Vec<String>>,
    /// The JSON bodies sent, so a test can assert on what was asked for.
    bodies: Mutex<Vec<serde_json::Value>>,
}

fn fake_api(answers: BTreeMap<String, Answer>) -> (Arc<FakeApi>, Api) {
    let fake = Arc::new(FakeApi {
        answers,
        paths: Mutex::new(Vec::new()),
        bodies: Mutex::new(Vec::new()),
    });
    let caller = Arc::clone(&fake);
    let api: Api = Arc::new(move |path, init| {
        let fake = Arc::clone(&caller);
        Box::pin(async move {
            fake.paths
                .lock()
                .unwrap()
                .push(format!("{} {}", init.method, path));
            if let Some(body) = &init.body {
                fake.bodies.lock().unwrap().push(body.clone());
            }
            let (status, body) = fake
                .answers
                .get(&format!("{} {}", init.method, path))
                .cloned()
                .unwrap_or((200, serde_json::json!({})));
            ApiReply {
                headers: Vec::new(),
                status,
                body,
            }
        })
    });
    (fake, api)
}

fn forked() -> Answer {
    (
        202,
        serde_json::json!({"name": "project-1", "owner": {"login": "errand-bot-login"}}),
    )
}

fn working_api() -> (Arc<FakeApi>, Api) {
    fake_api(BTreeMap::from([
        ("POST /repos/upstream/project/forks".to_owned(), forked()),
        (
            "GET /repos/errand-bot-login/project-1".to_owned(),
            (200, serde_json::json!({})),
        ),
        (
            "GET /repos/upstream/project".to_owned(),
            (200, serde_json::json!({"default_branch": "trunk"})),
        ),
        (
            "POST /repos/upstream/project/pulls".to_owned(),
            (
                201,
                serde_json::json!({"html_url": "https://github.com/upstream/project/pull/7"}),
            ),
        ),
    ]))
}

fn repo_git() -> (Arc<FakeGit>, Run) {
    fake_git(BTreeMap::from([
        ("rev-parse".to_owned(), ok("feature/thing\n")),
        (
            "remote".to_owned(),
            ok("https://github.com/upstream/project.git\n"),
        ),
        ("log".to_owned(), ok("what changed and why\n")),
    ]))
}

/// A session directory holding one repository, `project`.
struct WithRepo {
    /// Held for its lifetime: dropping it takes the directory with it.
    root: tempfile::TempDir,
    project: String,
    repo: String,
}

fn with_repo() -> WithRepo {
    let root = tempfile::tempdir().expect("a temp directory");
    let project = root.path().join("project");
    std::fs::create_dir_all(project.join(".git")).expect("the repository is made");
    WithRepo {
        root,
        project: project.parent().unwrap().display().to_string(),
        repo: project.display().to_string(),
    }
}

fn immediate_sleep() -> Sleep {
    Arc::new(|ms: u64| {
        Box::pin(async move {
            let _ = ms;
        }) as Pin<Box<dyn Future<Output = ()> + Send>>
    })
}

fn request(project: &str, title: &str, asked: &str) -> Request {
    Request {
        forge: github(),
        project_path: project.to_owned(),
        repository: None,
        title: title.to_owned(),
        requested_by: asked.to_owned(),
        links: SessionLinks::default(),
    }
}

#[test]
fn a_remote_is_read_in_either_form_it_was_cloned_in() {
    assert_eq!(
        parse_remote("https://github.com/owner/repo.git", &github()),
        Some(Repo {
            owner: "owner".to_owned(),
            name: "repo".to_owned()
        })
    );
    assert_eq!(
        parse_remote("git@github.com:owner/repo.git", &github()),
        Some(Repo {
            owner: "owner".to_owned(),
            name: "repo".to_owned()
        })
    );
    assert_eq!(
        parse_remote(
            "https://x-access-token:tok@github.com/owner/repo",
            &github()
        ),
        Some(Repo {
            owner: "owner".to_owned(),
            name: "repo".to_owned()
        })
    );
}

#[test]
fn a_remote_that_is_not_github_is_not_a_repository_this_can_open() {
    assert_eq!(
        parse_remote("https://gitlab.com/owner/repo.git", &github()),
        None
    );
    assert_eq!(parse_remote("/srv/git/local.git", &github()), None);
    assert_eq!(parse_remote("", &github()), None);
}

#[test]
fn http_remotes_are_scoped_to_the_forgejo_installation_path() {
    let forge = forgejo("https://code.example/services/forge/");
    assert_eq!(
        parse_remote(
            "https://token:secret@code.example/services/forge/owner/repo.git",
            &forge,
        ),
        Some(Repo {
            owner: "owner".to_owned(),
            name: "repo".to_owned(),
        })
    );
    for remote in [
        "https://code.example/owner/repo.git",
        "https://code.example/services/repo.git",
        "https://code.example/services/forge-extra/repo.git",
        "https://code.example/services/forge/repo.git",
    ] {
        assert_eq!(parse_remote(remote, &forge), None, "{remote}");
    }

    let forge = forgejo("https://code.example/forge");
    for remote in [
        "https://code.example/forge-extra/repo.git",
        "https://code.example/forge/repo.git",
    ] {
        assert_eq!(parse_remote(remote, &forge), None, "{remote}");
    }
}

#[test]
fn http_remote_hosts_and_default_ports_are_normalized() {
    let expected = Some(Repo {
        owner: "owner".to_owned(),
        name: "repo".to_owned(),
    });
    for (base, remote) in [
        (
            "https://CODE.example:443",
            "https://code.EXAMPLE/owner/repo.git",
        ),
        (
            "https://code.example",
            "https://CODE.example:443/owner/repo.git",
        ),
        (
            "http://code.example:80",
            "http://code.example/owner/repo.git",
        ),
        (
            "http://code.example",
            "http://code.example:80/owner/repo.git",
        ),
        (
            "https://code.example:8443",
            "https://CODE.example:8443/owner/repo.git",
        ),
    ] {
        assert_eq!(parse_remote(remote, &forgejo(base)), expected, "{base}");
    }
    for remote in [
        "https://code.example/owner/repo.git",
        "https://code.example:9443/owner/repo.git",
        "https://code.example.other:8443/owner/repo.git",
    ] {
        assert_eq!(
            parse_remote(remote, &forgejo("https://code.example:8443")),
            None,
            "{remote}",
        );
    }
    assert_eq!(
        parse_remote("http://github.com/owner/repo.git", &github()),
        expected,
    );
}

#[test]
fn http_remote_transports_must_match_the_forgejo_installation() {
    for (base, remote) in [
        ("https://code.example", "http://code.example/owner/repo.git"),
        ("http://code.example", "https://code.example/owner/repo.git"),
        (
            "https://code.example:8443",
            "http://code.example:8443/owner/repo.git",
        ),
        (
            "http://code.example:8443",
            "https://code.example:8443/owner/repo.git",
        ),
    ] {
        assert_eq!(parse_remote(remote, &forgejo(base)), None, "{base}");
    }
}

#[test]
fn remote_queries_and_fragments_are_not_repository_addresses() {
    for remote in [
        "https://github.com/owner/repo.git?query=value",
        "https://github.com/owner/repo.git#fragment",
        "ssh://git@github.com/owner/repo.git?query=value",
        "ssh://git@github.com/owner/repo.git#fragment",
        "git@github.com:owner/repo.git?query=value",
        "git@github.com:owner/repo.git#fragment",
    ] {
        assert_eq!(parse_remote(remote, &github()), None, "{remote}");
    }
}

#[test]
fn ssh_remotes_use_the_hostname_not_the_web_port_or_subpath() {
    let forge = forgejo("https://code.example:8443/forge");
    let expected = Some(Repo {
        owner: "owner".to_owned(),
        name: "repo".to_owned(),
    });
    for remote in [
        "git@code.example:owner/repo.git",
        "git@CODE.example:owner/repo.git",
        "ssh://git@code.example/owner/repo.git",
        "ssh://git@code.example:2222/owner/repo.git",
        "ssh://git@CODE.example:22/owner/repo.git",
    ] {
        assert_eq!(parse_remote(remote, &forge), expected, "{remote}");
    }
    for remote in [
        "git@code.example.other:owner/repo.git",
        "git@other-code.example:owner/repo.git",
        "ssh://git@code.example.other:2222/owner/repo.git",
        "ssh://git@other-code.example:2222/owner/repo.git",
        "ssh://git@code.example:2222/forge/owner/repo.git",
    ] {
        assert_eq!(parse_remote(remote, &forge), None, "{remote}");
    }
    assert_eq!(
        parse_remote("ssh://git@github.com:2222/owner/repo.git", &github()),
        expected,
    );
}

#[test]
fn ipv6_remote_hosts_are_compared_without_confusing_their_ports() {
    let forge = forgejo("https://[2001:db8::1]:8443/forge");
    let expected = Some(Repo {
        owner: "owner".to_owned(),
        name: "repo".to_owned(),
    });
    for remote in [
        "https://[2001:db8::1]:8443/forge/owner/repo.git",
        "ssh://git@[2001:db8::1]:2222/owner/repo.git",
        "git@[2001:db8::1]:owner/repo.git",
    ] {
        assert_eq!(parse_remote(remote, &forge), expected, "{remote}");
    }
    assert_eq!(
        parse_remote("ssh://git@[2001:db8::2]:2222/owner/repo.git", &forge),
        None,
    );
}

/// The session directory is not the repository: whatever was asked for is
/// cloned into it. Looking only at the top reported that there was nothing to
/// open when there plainly was.
#[test]
fn the_repository_is_found_one_level_down_from_the_session() {
    let kept = with_repo();
    assert_eq!(find_repository(&kept.project, None).unwrap(), kept.repo);
}

#[test]
fn a_session_that_is_itself_a_repository_is_the_repository() {
    let kept = with_repo();
    std::fs::create_dir_all(kept.root.path().join(".git")).unwrap();
    let project = kept.root.path().display().to_string();
    assert_eq!(find_repository(&project, None).unwrap(), project);
}

#[test]
fn several_repositories_are_named_so_somebody_can_say_which() {
    let kept = with_repo();
    std::fs::create_dir_all(kept.root.path().join("other").join(".git")).unwrap();

    let error = find_repository(&kept.project, None).unwrap_err();

    assert!(error.to_string().contains("other, project"));
    assert_eq!(
        find_repository(&kept.project, Some("other")).unwrap(),
        kept.root.path().join("other").display().to_string()
    );
}

#[test]
fn a_session_holding_no_repository_says_so_plainly() {
    let kept = with_repo();
    std::fs::remove_dir_all(&kept.repo).unwrap();

    let error = find_repository(&kept.project, None).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("nothing in this session is a git repository")
    );
}

/// A `.git` file names a repository elsewhere, which is how a session makes
/// the daemon operate on a tree outside its own. Only a real `.git` directory,
/// which is what a clone makes, is a repository the daemon will open.
#[test]
fn a_directory_whose_git_is_a_redirect_file_is_not_a_repository() {
    let kept = with_repo();
    let linked = kept.root.path().join("linked");
    std::fs::create_dir(&linked).unwrap();
    std::fs::write(linked.join(".git"), "gitdir: /elsewhere\n").unwrap();

    assert!(find_repository(&kept.project, Some("linked")).is_err());
}

/// An agent that clones the way the URL reads puts the repository three
/// levels down, and it is found there.
#[test]
fn a_repository_placed_the_way_its_url_reads_is_found() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("github.com/acme-labs/polyfill");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(root.path().join(".cache/deep/.git")).unwrap();
    let project = root.path().display().to_string();

    assert_eq!(
        find_repository(&project, None).unwrap(),
        repo.display().to_string()
    );
}

/// Several nested clones are named by their paths, and one is picked by its
/// path, written as the agent sees it or relative to the workspace.
#[test]
fn nested_repositories_are_named_and_picked_by_path() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("github.com/owner/one/.git")).unwrap();
    std::fs::create_dir_all(root.path().join("github.com/owner/two/.git")).unwrap();
    // Vendored inside one, so not a second repository to choose.
    std::fs::create_dir_all(root.path().join("github.com/owner/one/vendor/lib/.git")).unwrap();
    let project = root.path().display().to_string();

    let error = find_repository(&project, None).unwrap_err().to_string();
    assert!(
        error.contains("(github.com/owner/one, github.com/owner/two)"),
        "{error}"
    );

    let two = root
        .path()
        .join("github.com/owner/two")
        .display()
        .to_string();
    assert_eq!(
        find_repository(&project, Some("github.com/owner/two")).unwrap(),
        two
    );
    assert_eq!(
        find_repository(&project, Some("/workspace/github.com/owner/two/")).unwrap(),
        two
    );
    assert!(find_repository(&project, Some("github.com/owner")).is_err());
}

/// Named as it is known on GitHub rather than where it sits, a repository is
/// not found, and the refusal says what the ones here are called.
#[test]
fn a_repository_named_as_on_github_is_refused_with_the_ones_here() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("edu/playground/.git")).unwrap();
    let project = root.path().display().to_string();

    let error = find_repository(&project, Some("github.com/acme/playground"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("there is no repository at"), "{error}");
    assert!(
        error.ends_with("under /workspace: edu/playground"),
        "{error}"
    );
}

/// A symlink along the way could name a repository anywhere on the host, so
/// it is neither followed in the search nor accepted in a name.
#[test]
fn a_symlink_never_leads_to_a_repository() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(outside.path().join("repo/.git")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("hop")).unwrap();
    let project = root.path().display().to_string();

    assert!(find_repository(&project, None).is_err());
    assert!(find_repository(&project, Some("hop/repo")).is_err());
}

#[test]
fn a_repository_deeper_than_the_search_is_not_found() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("a/b/c/d/e/.git")).unwrap();
    let project = root.path().display().to_string();

    let error = find_repository(&project, None).unwrap_err().to_string();
    assert!(error.contains("levels down"), "{error}");
    assert!(find_repository(&project, Some("a/b/c/d/e")).is_ok());
}

#[test]
fn a_name_that_is_a_path_is_not_the_name_of_a_repository() {
    let kept = with_repo();

    for name in ["../escape", ".", ".."] {
        assert!(find_repository(&kept.project, Some(name)).is_err());
    }
}

#[tokio::test]
async fn a_detached_head_has_no_branch_to_open_a_request_for() {
    let (_fake, run) = fake_git(BTreeMap::from([("rev-parse".to_owned(), ok("HEAD\n"))]));

    let error = current_branch(&run, "/p").await.unwrap_err();
    assert!(error.to_string().contains("no branch checked out"));
}

#[tokio::test]
async fn a_project_with_no_origin_cannot_say_what_to_open_against() {
    let (_fake, run) = fake_git(BTreeMap::from([(
        "remote".to_owned(),
        Ran {
            code: 1,
            stdout: String::new(),
            stderr: "no such remote".to_owned(),
        },
    )]));

    let error = origin_remote(&run, "/p", &github()).await.unwrap_err();
    assert!(error.to_string().contains("no origin remote"));
}

#[test]
fn a_remote_url_is_quoted_without_its_userinfo() {
    for (url, want) in [
        (
            "https://user:token@example.com/owner/repo",
            "https://example.com/owner/repo",
        ),
        (
            "https://user:token@example.com:8443/owner/repo",
            "https://example.com:8443/owner/repo",
        ),
        (
            "https://token@example.com/owner/repo",
            "https://example.com/owner/repo",
        ),
        (
            "https://example.com/owner/repo",
            "https://example.com/owner/repo",
        ),
        ("https://example.com", "https://example.com"),
        ("ssh://user:pass@host:22/path", "ssh://host:22/path"),
        ("http://user:pass@[::1]:8080/path", "http://[::1]:8080/path"),
        ("HTTPS://User:Pass@Host/Path", "HTTPS://Host/Path"),
        ("https://user:p@ss@host/x", "https://host/x"),
        ("https://host?token=hunter2", "https://host"),
        ("https://u@h/p?x=1#frag", "https://h/p"),
        // scp-style remotes carry no password in git, and a scheme-less
        // remote may be a path whose parts are not credentials.
        (
            "git@github.com:owner/repo.git",
            "git@github.com:owner/repo.git",
        ),
        ("/home/ops/user@old/repo", "/home/ops/user@old/repo"),
    ] {
        assert_eq!(super::redact_remote(url), want);
    }
}

#[tokio::test]
async fn an_origin_refusal_names_the_remote_without_its_credentials() {
    let (_fake, run) = fake_git(BTreeMap::from([(
        "remote".to_owned(),
        Ran {
            code: 0,
            stdout: "  https://ops:hunter2@example.com/owner/repo\n".to_owned(),
            stderr: String::new(),
        },
    )]));

    let error = origin_remote(&run, "/p", &github()).await.unwrap_err();
    let message = error.to_string();
    assert!(message.contains("example.com/owner/repo"));
    assert!(!message.contains("hunter2"));
    assert!(!message.contains("ops:"));
}

#[test]
fn the_body_carries_the_summary_and_ends_with_the_attribution() {
    let body = pull_request_body(
        "  it does the thing  ",
        "amelia",
        &SessionLinks {
            thread: Some("https://t/1".to_owned()),
            transcript: None,
        },
    );

    assert!(body.contains("it does the thing"));
    assert!(body.contains("---"));
    assert!(body.contains("Requested by amelia via errand."));
    assert!(!body.contains('@'));
}

#[tokio::test]
async fn a_pull_request_is_opened_against_the_upstream_from_the_bots_fork() {
    let kept = with_repo();
    let (_fake, run) = repo_git();
    let (api_fake, api) = working_api();

    let url = open_pull_request(
        &request(&kept.project, "Do the thing", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap();

    assert_eq!(url, "https://github.com/upstream/project/pull/7");
    let paths = api_fake.paths.lock().unwrap().join("\n");
    assert!(paths.contains("POST /repos/upstream/project/forks"));
    assert!(paths.contains("POST /repos/upstream/project/pulls"));
}

/// The fork's own name and owner are read from the answer. An account that
/// already holds a repository of that name gets the fork under another, and
/// the owner is a login, which the configured author name need not be.
#[tokio::test]
async fn the_push_goes_to_the_fork_github_actually_made() {
    let kept = with_repo();
    let (fake, run) = repo_git();
    let (_api_fake, api) = working_api();

    open_pull_request(
        &request(&kept.project, "t", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap();

    let push = fake.call_pushing().expect("a push happened");
    let joined = push.args.join(" ");
    assert!(joined.contains("https://github.com/errand-bot-login/project-1.git"));
    assert!(joined.contains("refs/heads/feature/thing:refs/heads/feature/thing"));
}

/// In `ps` for anyone on the host, and in git's own error output.
#[tokio::test]
async fn the_token_is_passed_in_the_environment_never_on_a_command_line() {
    let kept = with_repo();
    let (fake, run) = repo_git();
    let (_api_fake, api) = working_api();

    open_pull_request(
        &request(&kept.project, "t", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap();

    let push = fake.call_pushing().expect("a push happened");
    let joined = push.args.join(" ");
    assert!(!joined.contains("ghp-value"));
    assert_eq!(
        push.env.as_ref().unwrap().get("ERRAND_GH_TOKEN"),
        Some(&"ghp-value".to_owned())
    );
    assert!(joined.contains("$ERRAND_GH_TOKEN"));
}

#[tokio::test]
async fn the_request_is_opened_against_whatever_the_upstream_merges_into() {
    let kept = with_repo();
    let (_fake, run) = repo_git();
    let (_api_fake, api) = fake_api(BTreeMap::from([
        ("POST /repos/upstream/project/forks".to_owned(), forked()),
        (
            "GET /repos/errand-bot-login/project-1".to_owned(),
            (200, serde_json::json!({})),
        ),
        (
            "GET /repos/upstream/project".to_owned(),
            (200, serde_json::json!({"default_branch": "develop"})),
        ),
        (
            "POST /repos/upstream/project/pulls".to_owned(),
            (201, serde_json::json!({"html_url": "https://x/1"})),
        ),
    ]));
    let opened = Arc::new(Mutex::new(serde_json::Value::Null));
    let watcher = Arc::clone(&opened);
    let watching: Api = Arc::new(move |path: String, init: ApiCall| {
        let watcher = Arc::clone(&watcher);
        let base = Arc::clone(&api);
        Box::pin(async move {
            if path.ends_with("/pulls") {
                *watcher.lock().unwrap() = init.body.clone().unwrap_or(serde_json::Value::Null);
            }
            base(path, init).await
        })
    });

    open_pull_request(
        &request(&kept.project, "t", "amelia"),
        &run,
        &watching,
        &immediate_sleep(),
    )
    .await
    .unwrap();

    let opened = opened.lock().unwrap().clone();
    assert_eq!(opened.get("base"), Some(&serde_json::json!("develop")));
    assert_eq!(
        opened.get("head"),
        Some(&serde_json::json!("errand-bot-login:feature/thing"))
    );
}

/// Forking is asynchronous and answered before it has finished. Pushing inside
/// that window fails as though the repository did not exist, which is what
/// this poll is for.
#[tokio::test]
async fn a_fork_that_is_not_there_yet_is_waited_for() {
    let kept = with_repo();
    let (_fake, run) = repo_git();
    let (_api_fake, api) = working_api();
    let looks = Arc::new(AtomicUsize::new(0));
    let waited = Arc::new(AtomicUsize::new(0));

    let watcher = Arc::clone(&looks);
    let looking: Api = Arc::new(move |path: String, init: ApiCall| {
        let base = Arc::clone(&api);
        let watcher = Arc::clone(&watcher);
        Box::pin(async move {
            if path == "/repos/errand-bot-login/project-1" && init.method == "GET" {
                let seen = watcher.fetch_add(1, Ordering::SeqCst) + 1;
                let status = if seen < 3 { 404 } else { 200 };
                return ApiReply {
                    headers: Vec::new(),
                    status,
                    body: serde_json::json!({}),
                };
            }
            base(path, init).await
        })
    });
    let ticks = Arc::clone(&waited);
    let counting_sleep: Sleep = Arc::new(move |ms: u64| {
        let ticks = Arc::clone(&ticks);
        Box::pin(async move {
            ticks.fetch_add(1, Ordering::SeqCst);
            let _ = ms;
        }) as Pin<Box<dyn Future<Output = ()> + Send>>
    });

    open_pull_request(
        &request(&kept.project, "t", "amelia"),
        &run,
        &looking,
        &counting_sleep,
    )
    .await
    .unwrap();

    assert_eq!(looks.load(Ordering::SeqCst), 3);
    assert_eq!(waited.load(Ordering::SeqCst), 2);
}

/// A repository the token cannot see is reported as missing, not forbidden.
#[tokio::test]
async fn a_fork_that_is_refused_says_the_token_may_not_reach_the_repository() {
    let kept = with_repo();
    let (_fake, run) = repo_git();
    let (_api_fake, api) = fake_api(BTreeMap::from([(
        "POST /repos/upstream/project/forks".to_owned(),
        (404, serde_json::json!({"message": "Not Found"})),
    )]));

    let error = open_pull_request(
        &request(&kept.project, "t", "a"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap_err();

    assert!(error.to_string().contains("may not have access"));
}

#[tokio::test]
async fn a_push_that_fails_says_why_in_one_line_worth_posting() {
    let kept = with_repo();
    let (_fake, run) = fake_git(BTreeMap::from([
        ("rev-parse".to_owned(), ok("feature/thing\n")),
        (
            "remote".to_owned(),
            ok("https://github.com/upstream/project.git\n"),
        ),
        (
            "push".to_owned(),
            Ran {
                code: 1,
                stdout: String::new(),
                stderr: "! [rejected] stale info\nhint: read this\n".to_owned(),
            },
        ),
    ]));
    let (_api_fake, api) = working_api();

    let error = open_pull_request(
        &request(&kept.project, "t", "a"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap_err();

    assert!(error.to_string().contains("rejected"));
    assert!(!error.to_string().contains("hint:"));
}

#[tokio::test]
async fn a_request_github_refuses_is_reported_with_what_it_said() {
    let kept = with_repo();
    let (_fake, run) = repo_git();
    let (_api_fake, api) = fake_api(BTreeMap::from([
        ("POST /repos/upstream/project/forks".to_owned(), forked()),
        (
            "GET /repos/errand-bot-login/project-1".to_owned(),
            (200, serde_json::json!({})),
        ),
        (
            "POST /repos/upstream/project/pulls".to_owned(),
            (
                422,
                serde_json::json!({"message": "A pull request already exists"}),
            ),
        ),
    ]));

    let error = open_pull_request(
        &request(&kept.project, "t", "a"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap_err();

    assert!(error.to_string().contains("already exists"));
}

/// The daemon's git runs on the host, outside the sandbox, against a tree the
/// session can write. A repository is code as much as data, so none of what it
/// says about commands to run may be honoured.
#[tokio::test]
async fn the_sessions_repository_cannot_make_the_daemon_run_anything() {
    let kept = with_repo();
    let (fake, run) = repo_git();
    let (_api_fake, api) = working_api();

    open_pull_request(
        &request(&kept.project, "t", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap();

    let calls = fake.calls.lock().unwrap();
    for call in calls.iter().filter(|call| call.args[0] == "git") {
        let line = call.args.join(" ");
        // Hooks are the direct route: a pre-push in the session's own tree.
        assert!(line.contains("core.hooksPath=/dev/null"));
        // A helper is a command too, and the repository's list is reset before
        // the daemon's own is added.
        assert!(line.contains("credential.helper="));
        // The host's own files are not consulted either.
        assert_eq!(
            call.env.as_ref().unwrap().get("GIT_CONFIG_NOSYSTEM"),
            Some(&"1".to_owned())
        );
        assert_eq!(
            call.env.as_ref().unwrap().get("GIT_CONFIG_GLOBAL"),
            Some(&"/dev/null".to_owned())
        );
    }

    // A helper named for one URL, and an insteadOf, cannot be reset from the
    // command line, so the push does not happen in the session's repository.
    let push = calls
        .iter()
        .find(|call| call.args.iter().any(|word| word == "push"))
        .expect("a push happened");
    assert!(!push.args.contains(&kept.repo));
    let everything = calls
        .iter()
        .map(|call| call.args.join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(everything.contains("clone --shared --bare"));
}

/// A crafted commit and a `gpg.program` in a repository's own config ran on
/// the host when git verified the commit's signature. The commit is read from
/// the clone instead, whose configuration is git's own rather than the
/// session's.
#[tokio::test]
async fn the_commit_is_never_read_in_the_tree_the_session_can_write() {
    let kept = with_repo();
    let (fake, run) = repo_git();
    let (_api_fake, api) = working_api();

    open_pull_request(
        &request(&kept.project, "t", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap();

    let calls = fake.calls.lock().unwrap();
    // The clone happens in a temp dir, and the commit body is read there.
    let clone = calls
        .iter()
        .find(|call| call.args.iter().any(|word| word == "clone"))
        .expect("a clone happened");
    let staging_root = clone.cwd.as_ref().expect("a staging root");

    let log = calls
        .iter()
        .find(|call| call.args.iter().any(|word| word == "log"))
        .expect("a log happened");
    // Read under the staging root, and specifically not in the session's repo.
    assert!(log.cwd.as_ref().expect("a cwd").starts_with(staging_root));
    assert_ne!(log.cwd.as_deref(), Some(kept.repo.as_str()));
    assert_ne!(log.cwd.as_deref(), Some(kept.project.as_str()));

    // And every host-side git call refuses to verify a signature, which is
    // what invoked the program a repository could name, and none runs in, or
    // names, the session's repository: the copy is the one that reads it.
    for call in calls.iter().filter(|call| call.args[0] == "git") {
        assert!(call.args.join(" ").contains("log.showSignature=false"));
        assert!(
            call.cwd
                .as_ref()
                .is_some_and(|cwd| cwd.starts_with(staging_root)),
            "{:?}",
            call.args
        );
        assert!(!call.args.contains(&kept.repo), "{:?}", call.args);
    }
}

/// A `.git` that points out of the tree is how a session makes the daemon read
/// and push a repository elsewhere on the host. Only a real `.git` directory
/// is a repository the daemon will open.
#[tokio::test]
async fn a_project_whose_git_directory_is_a_redirect_file_is_not_opened() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir(&project).unwrap();
    // The attacker's redirect: `.git` is a file naming a repo outside the tree.
    std::fs::write(project.join(".git"), "gitdir: /home/someone/private/.git\n").unwrap();

    let (_fake, run) = plain_git();
    let (api_fake, api) = working_api();

    let outcome = open_pull_request(
        &request(project.display().to_string().as_str(), "t", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await;

    assert!(matches!(outcome, Err(PullRequestError(_))));
    // The daemon never forked or pushed anything.
    assert!(
        !api_fake
            .paths
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.contains("forks"))
    );
}

/// The backstop, for a git directory git itself would follow out of the tree.
#[tokio::test]
async fn a_git_directory_resolved_outside_the_repository_is_refused() {
    let kept = with_repo();
    let (_api_fake, api) = working_api();
    // git reports an absolute git dir that is not inside the repository.
    let (_fake, run) = fake_git(BTreeMap::from([
        (
            "--absolute-git-dir".to_owned(),
            ok("/etc/somewhere-else/.git\n"),
        ),
        (
            "remote".to_owned(),
            ok("https://github.com/upstream/project.git\n"),
        ),
    ]));

    let outcome = open_pull_request(
        &request(&kept.project, "t", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await;

    assert!(matches!(outcome, Err(PullRequestError(_))));
    assert!(outcome.unwrap_err().to_string().contains("outside it"));
}

/// GitHub refuses a request with no `User-Agent`, and the refusal is a 403
/// that reads as a repository the bot cannot see. Every call has to carry one.
#[tokio::test]
async fn every_call_to_github_names_the_daemon() {
    let seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&seen);
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
        let captured = Arc::clone(&captured);
        async move {
            *captured.lock().unwrap() = headers
                .get(axum::http::header::USER_AGENT)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            "{}"
        }
    });
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("a loopback port");
    let port = listener.local_addr().expect("a local address").port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("the server serves");
    });

    let sent = super::forge_client()
        .get(format!("http://127.0.0.1:{port}/repos/someone/theirs"))
        .send()
        .await;
    assert!(sent.is_ok(), "the request reached the server");

    let named = seen.lock().unwrap().clone();
    assert_eq!(named.as_deref(), Some(super::USER_AGENT));
}

/// GitHub refuses to fork a repository into the account that owns it, so a
/// session working in one of the bot's own repositories could never open a
/// pull request. When the bot can already push, there is nothing to fork.
#[tokio::test]
async fn its_own_repository_is_pushed_to_directly_and_never_forked() {
    let kept = with_repo();
    let (git, run) = repo_git();
    let (api_fake, api) = fake_api(BTreeMap::from([
        (
            "GET /repos/upstream/project".to_owned(),
            (
                200,
                serde_json::json!({
                    "default_branch": "trunk",
                    "permissions": { "push": true },
                }),
            ),
        ),
        (
            "POST /repos/upstream/project/pulls".to_owned(),
            (
                201,
                serde_json::json!({"html_url": "https://github.com/upstream/project/pull/9"}),
            ),
        ),
    ]));

    let url = open_pull_request(
        &request(&kept.project, "Do the thing", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .expect("a pull request on the bot's own repository");

    assert_eq!(url, "https://github.com/upstream/project/pull/9");
    let paths = api_fake.paths.lock().unwrap().join("\n");
    assert!(!paths.contains("forks"), "nothing was forked: {paths}");

    // The branch went to the upstream itself.
    let pushed = git
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.args.join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        pushed.contains("https://github.com/upstream/project.git"),
        "{pushed}"
    );

    // A same-repository request names the branch alone: GitHub refuses the
    // owner-qualified form when head and base are the same repository.
    let sent = api_fake.bodies.lock().unwrap().clone();
    let head = sent
        .iter()
        .find_map(|body| body.get("head").and_then(|head| head.as_str()))
        .expect("a head");
    assert!(!head.contains(':'), "head was qualified: {head}");
}

/// A repository the bot cannot push to is still forked first, which is the
/// whole reason the fork-first flow exists.
#[tokio::test]
async fn somebody_elses_repository_is_still_forked_first() {
    let kept = with_repo();
    let (_git, run) = repo_git();
    let (api_fake, api) = working_api();

    open_pull_request(
        &request(&kept.project, "Do the thing", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .expect("a pull request through the fork");

    let paths = api_fake.paths.lock().unwrap().join("\n");
    assert!(
        paths.contains("POST /repos/upstream/project/forks"),
        "{paths}"
    );
    let sent = api_fake.bodies.lock().unwrap().clone();
    let head = sent
        .iter()
        .find_map(|body| body.get("head").and_then(|head| head.as_str()))
        .expect("a head");
    assert!(
        head.contains(':'),
        "a cross-repository head is qualified: {head}"
    );
}

/// A session that cloned its fork still means the work for the original. The
/// pull request is made against the fork's parent, the branch stays on the
/// fork the bot can push to, and nothing new is forked.
#[tokio::test]
async fn a_pull_request_from_a_fork_is_opened_against_its_parent() {
    let kept = with_repo();
    let (git, run) = fake_git(BTreeMap::from([
        ("rev-parse".to_owned(), ok("feature/thing\n")),
        (
            "remote".to_owned(),
            ok("https://github.com/errand-bot-login/project.git\n"),
        ),
        ("log".to_owned(), ok("what changed and why\n")),
    ]));
    let (api_fake, api) = fake_api(BTreeMap::from([
        (
            "GET /repos/errand-bot-login/project".to_owned(),
            (
                200,
                serde_json::json!({
                    "default_branch": "main",
                    "permissions": { "push": true },
                    "parent": {"name": "project", "owner": {"login": "upstream"}},
                }),
            ),
        ),
        (
            "GET /repos/upstream/project".to_owned(),
            (200, serde_json::json!({"default_branch": "trunk"})),
        ),
        (
            "POST /repos/upstream/project/pulls".to_owned(),
            (
                201,
                serde_json::json!({"html_url": "https://github.com/upstream/project/pull/5"}),
            ),
        ),
    ]));

    let url = open_pull_request(
        &request(&kept.project, "Do the thing", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .expect("a pull request against the parent");

    assert_eq!(url, "https://github.com/upstream/project/pull/5");
    let paths = api_fake.paths.lock().unwrap().join("\n");
    assert!(!paths.contains("forks"), "nothing was forked: {paths}");
    assert!(
        paths.contains("POST /repos/upstream/project/pulls"),
        "{paths}"
    );

    // The branch went to the fork, and the request names it as the fork's.
    let pushed = git
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.args.join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        pushed.contains("https://github.com/errand-bot-login/project.git"),
        "{pushed}"
    );
    let sent = api_fake.bodies.lock().unwrap().clone();
    let pull = sent
        .iter()
        .find(|body| body.get("head").is_some())
        .expect("a pull request body");
    assert_eq!(
        pull.get("head"),
        Some(&serde_json::json!("errand-bot-login:feature/thing"))
    );
    assert_eq!(pull.get("base"), Some(&serde_json::json!("trunk")));
}

/// Somebody else's fork is forked itself, and the request is opened against
/// it rather than against the root of its fork network: the work was asked
/// for there.
#[tokio::test]
async fn somebodys_fork_is_forked_and_opened_against_itself() {
    let kept = with_repo();
    let (_git, run) = fake_git(BTreeMap::from([
        ("rev-parse".to_owned(), ok("feature/thing\n")),
        (
            "remote".to_owned(),
            ok("https://github.com/bywalker/project.git\n"),
        ),
        ("log".to_owned(), ok("what changed and why\n")),
    ]));
    let (api_fake, api) = fake_api(BTreeMap::from([
        (
            "GET /repos/bywalker/project".to_owned(),
            (
                200,
                serde_json::json!({
                    "default_branch": "main",
                    "parent": {"name": "project", "owner": {"login": "upstream"}},
                }),
            ),
        ),
        ("POST /repos/bywalker/project/forks".to_owned(), forked()),
        (
            "GET /repos/errand-bot-login/project-1".to_owned(),
            (200, serde_json::json!({})),
        ),
        (
            "POST /repos/bywalker/project/pulls".to_owned(),
            (201, serde_json::json!({"html_url": "https://x/2"})),
        ),
    ]));

    open_pull_request(
        &request(&kept.project, "t", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .expect("a pull request against the fork it was asked for");

    let paths = api_fake.paths.lock().unwrap().join("\n");
    assert!(
        paths.contains("POST /repos/bywalker/project/forks"),
        "{paths}"
    );
    assert!(
        !paths.contains("POST /repos/upstream/project/forks"),
        "{paths}"
    );
    assert!(
        paths.contains("POST /repos/bywalker/project/pulls"),
        "{paths}"
    );
    assert!(
        !paths.contains("POST /repos/upstream/project/pulls"),
        "{paths}"
    );
    let sent = api_fake.bodies.lock().unwrap().clone();
    let pull = sent
        .iter()
        .find(|body| body.get("head").is_some())
        .expect("a pull request body");
    assert_eq!(
        pull.get("head"),
        Some(&serde_json::json!("errand-bot-login:feature/thing"))
    );
    // The branch the request merges into is the fork's own default.
    assert_eq!(pull.get("base"), Some(&serde_json::json!("main")));
}

/// Runs real git in `cwd` with a fixed identity, for building repositories.
fn real_git(cwd: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A repository with one commit, in `root/name`.
fn real_repository(root: &std::path::Path, name: &str, file: &str) -> std::path::PathBuf {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    real_git(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join(file), file).unwrap();
    real_git(&repo, &["add", file]);
    real_git(&repo, &["commit", "--quiet", "-m", file]);
    repo
}

/// The real copy and the borrowed-store check, as a push runs them, with the
/// staging directory the copy lives in.
async fn snapshot_and_check(
    repo: &std::path::Path,
) -> (tempfile::TempDir, Result<String, PullRequestError>) {
    let staging = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(staging.path()).unwrap();
    let run: Run = Arc::new(run_command);
    let repo = repo.display().to_string();
    let session_root = std::path::Path::new(&repo)
        .parent()
        .unwrap()
        .display()
        .to_string();
    let checked = async {
        let snapshot = snapshot_git_directory(&session_root, &repo, &root).await?;
        refuse_borrowed_store(&run, &snapshot, &repo).await?;
        Ok(snapshot)
    }
    .await;
    (staging, checked)
}

/// The issue's own reproduction: a repository whose object store borrows
/// another's, and a ref to a commit only the other holds, is refused before
/// anything could push that commit.
#[tokio::test]
async fn the_guard_refuses_a_borrowed_object_store() {
    let root = tempfile::tempdir().unwrap();
    let secret = real_repository(root.path(), "secret", "secret.txt");
    let session = real_repository(root.path(), "session", "work.txt");
    let secret_commit = real_git(&secret, &["rev-parse", "HEAD"]);
    for name in ["alternates", "http-alternates"] {
        let info = session.join(".git/objects/info");
        std::fs::write(
            info.join(name),
            format!("{}\n", secret.join(".git/objects").display()),
        )
        .unwrap();
        // Only a local alternates file lends objects, so only it can back a
        // ref to the borrowed commit. Either file is refused.
        if name == "alternates" {
            real_git(
                &session,
                &["update-ref", "refs/heads/stolen", &secret_commit],
            );
        }

        let refused = snapshot_and_check(&session).await.1.expect_err("refused");
        assert!(refused.0.contains("alternates"), "{name}: {}", refused.0);
        assert!(refused.0.contains("git repack -a -d"), "{}", refused.0);
        std::fs::remove_file(info.join(name)).unwrap();
        if name == "alternates" {
            real_git(&session, &["update-ref", "-d", "refs/heads/stolen"]);
        }
    }
}

/// A `commondir`, a link anywhere in the git directory, and a config include
/// each borrow from outside the repository, and each is refused.
#[tokio::test]
async fn the_guard_refuses_a_commondir_a_link_and_an_include() {
    let root = tempfile::tempdir().unwrap();
    let elsewhere = real_repository(root.path(), "elsewhere", "other.txt");

    let commondir = real_repository(root.path(), "commondir", "a.txt");
    std::fs::write(
        commondir.join(".git/commondir"),
        elsewhere.join(".git").display().to_string(),
    )
    .unwrap();
    let refused = snapshot_and_check(&commondir).await.1.expect_err("refused");
    assert!(refused.0.contains("commondir"), "{}", refused.0);

    let linked = real_repository(root.path(), "linked", "b.txt");
    std::os::unix::fs::symlink(
        elsewhere.join(".git/refs"),
        linked.join(".git/refs/borrowed"),
    )
    .unwrap();
    let (_staging, checked) = snapshot_and_check(&linked).await;
    let snapshot = checked.expect("a link is left out, not refused");
    assert!(
        std::fs::symlink_metadata(std::path::Path::new(&snapshot).join(".git/refs/borrowed"))
            .is_err(),
        "the link reached the copy"
    );

    let included = real_repository(root.path(), "included", "c.txt");
    let config = included.join(".git/config");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "{text}[includeIf \"gitdir:/\"]\n\tpath = {}\n",
            elsewhere.join(".git/config").display()
        ),
    )
    .unwrap();
    let refused = snapshot_and_check(&included).await.1.expect_err("refused");
    assert!(refused.0.contains("include"), "{}", refused.0);
}

/// An ordinary clone borrows nothing, so it is never turned away.
#[tokio::test]
async fn an_ordinary_clone_passes_the_guard() {
    let root = tempfile::tempdir().unwrap();
    let upstream = real_repository(root.path(), "upstream", "a.txt");
    real_git(
        root.path(),
        &[
            "clone",
            "--quiet",
            &upstream.display().to_string(),
            "cloned",
        ],
    );

    let (_staging, checked) = snapshot_and_check(&root.path().join("cloned")).await;
    let snapshot = checked.expect("an ordinary clone passes");
    assert!(std::path::Path::new(&snapshot).join(".git/HEAD").is_file());
}

/// A partial clone fetches what it lacks from its promisor remote, which a
/// session can point at another repository, and configuration git reads
/// past a stray byte or a byte-order mark still includes what it names. Each
/// is refused, as git itself reads the configuration.
#[tokio::test]
async fn the_guard_refuses_a_promisor_and_an_include_git_would_still_read() {
    let root = tempfile::tempdir().unwrap();
    let elsewhere = real_repository(root.path(), "elsewhere", "other.txt");

    let promisor = real_repository(root.path(), "promisor", "a.txt");
    real_git(&promisor, &["config", "extensions.partialClone", "promi"]);
    real_git(
        &promisor,
        &[
            "config",
            "remote.promi.url",
            &elsewhere.display().to_string(),
        ],
    );
    real_git(&promisor, &["config", "remote.promi.promisor", "true"]);
    let refused = snapshot_and_check(&promisor).await.1.expect_err("refused");
    assert!(refused.0.contains("partial clone"), "{}", refused.0);

    for prefix in [&b"# \xff\n"[..], b"\xef\xbb\xbf"] {
        let odd = real_repository(root.path(), &format!("odd-{}", prefix.len()), "b.txt");
        let config = odd.join(".git/config");
        let mut bytes = prefix.to_vec();
        bytes.extend(std::fs::read(&config).unwrap());
        bytes.extend(
            format!(
                "[include]\n\tpath = {}\n",
                elsewhere.join(".git/config").display()
            )
            .as_bytes(),
        );
        std::fs::write(&config, bytes).unwrap();
        let refused = snapshot_and_check(&odd).await.1.expect_err("refused");
        assert!(refused.0.contains("include"), "{}", refused.0);
    }

    let worktree = real_repository(root.path(), "worktree", "c.txt");
    std::fs::write(
        worktree.join(".git/config.worktree"),
        format!(
            "[include]\n\tpath = {}\n",
            elsewhere.join(".git/config").display()
        ),
    )
    .unwrap();
    let refused = snapshot_and_check(&worktree).await.1.expect_err("refused");
    assert!(
        refused.0.contains("config.worktree includes"),
        "{}",
        refused.0
    );
}

/// A runner that runs git for real, but answers a push itself, handing
/// `on_push` the clone it would have pushed from while it is still there,
/// and calls `after_copy` before the first git call, which comes once the
/// copy is made.
fn real_runner_but_push(
    on_push: Arc<dyn Fn(&str) + Send + Sync>,
    after_copy: Arc<dyn Fn() + Send + Sync>,
) -> Run {
    Arc::new(move |command: Vec<String>, cwd, env| {
        let on_push = Arc::clone(&on_push);
        let after_copy = Arc::clone(&after_copy);
        Box::pin(async move {
            if command.iter().any(|word| word == "push") {
                on_push(cwd.as_deref().unwrap_or_default());
                return ok("");
            }
            if command.iter().any(|word| word == "--absolute-git-dir") {
                after_copy();
            }
            run_command(command, cwd, env).await
        })
    })
}

/// A repository on a branch, with a GitHub origin, as a session leaves it.
fn real_session_repository(root: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let project = root.join("project");
    let repo = real_repository(&project, "repo", "work.txt");
    real_git(&repo, &["checkout", "--quiet", "-b", "the-work"]);
    real_git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/upstream/project.git",
        ],
    );
    (project, repo)
}

/// A borrowed store in the session's repository stops the pull request
/// before anything is pushed.
#[tokio::test]
async fn a_borrowed_store_stops_the_pull_request_before_the_push() {
    let root = tempfile::tempdir().unwrap();
    let secret = real_repository(root.path(), "secret", "secret.txt");
    let (project, repo) = real_session_repository(root.path());
    std::fs::write(
        repo.join(".git/objects/info/alternates"),
        format!("{}\n", secret.join(".git/objects").display()),
    )
    .unwrap();
    let pushed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let noted = Arc::clone(&pushed);
    let run = real_runner_but_push(
        Arc::new(move |_| noted.store(true, Ordering::SeqCst)),
        Arc::new(|| {}),
    );
    let (_api_fake, api) = working_api();

    let refused = open_pull_request(
        &request(&project.display().to_string(), "t", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .expect_err("refused");

    assert!(refused.0.contains("alternates"), "{}", refused.0);
    assert!(!pushed.load(Ordering::SeqCst), "a push happened");
}

/// What a session plants once the copy is made does not reach the push: the
/// clone pushed from is of the daemon's copy, so a commit borrowed from
/// elsewhere is not in it, and nothing in it points at the session's tree.
#[tokio::test]
async fn a_planted_alternates_after_the_copy_does_not_reach_the_push() {
    let root = tempfile::tempdir().unwrap();
    let secret = real_repository(root.path(), "secret", "secret.txt");
    let secret_commit = real_git(&secret, &["rev-parse", "HEAD"]);
    let (project, repo) = real_session_repository(root.path());
    let seen = Arc::new(Mutex::new(None));
    let inspect = {
        let seen = Arc::clone(&seen);
        let secret_commit = secret_commit.clone();
        Arc::new(move |clone: &str| {
            let found = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["cat-file", "-e", &secret_commit])
                .current_dir(clone)
                .status()
                .unwrap()
                .success();
            let alternates = std::fs::read_to_string(
                std::path::Path::new(clone).join("objects/info/alternates"),
            )
            .unwrap_or_default();
            *seen.lock().unwrap() = Some((clone.to_owned(), found, alternates));
        })
    };
    let plant = {
        let repo = repo.clone();
        let secret = secret.clone();
        let secret_commit = secret_commit.clone();
        Arc::new(move || {
            std::fs::write(
                repo.join(".git/objects/info/alternates"),
                format!("{}\n", secret.join(".git/objects").display()),
            )
            .unwrap();
            real_git(
                &repo,
                &["update-ref", "refs/heads/the-work", &secret_commit],
            );
        })
    };
    let run = real_runner_but_push(inspect, plant);
    let (_api_fake, api) = working_api();

    open_pull_request(
        &request(&project.display().to_string(), "t", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .expect("the pull request opens from the copy");

    let (clone, found, alternates) = seen.lock().unwrap().clone().expect("a push happened");
    assert!(!clone.starts_with(&repo.display().to_string()), "{clone}");
    assert!(!found, "the borrowed commit reached the push");
    assert!(
        !alternates.contains(&repo.display().to_string()),
        "{alternates}"
    );
    assert!(
        !alternates.contains(&secret.display().to_string()),
        "{alternates}"
    );
}

fn forgejo_git() -> (Arc<FakeGit>, Run) {
    fake_git(BTreeMap::from([
        ("rev-parse".to_owned(), ok("feature/thing\n")),
        (
            "remote".to_owned(),
            ok("https://code.example/forge/upstream/project.git\n"),
        ),
        ("log".to_owned(), ok("what changed and why\n")),
    ]))
}

fn forgejo_request(project: &str) -> Request {
    let mut request = request(project, "Do the thing", "amelia");
    request.forge = forgejo("https://code.example/forge/");
    request
}

#[tokio::test]
async fn forgejo_opens_a_pull_request_from_a_new_fork() {
    let kept = with_repo();
    let (git, run) = forgejo_git();
    let (fake, api) = fake_api(BTreeMap::from([
        ("POST /repos/upstream/project/forks".into(), forked()),
        (
            "GET /repos/upstream/project".into(),
            (200, serde_json::json!({"default_branch": "trunk"})),
        ),
        (
            "POST /repos/upstream/project/pulls".into(),
            (
                201,
                serde_json::json!({"html_url": "https://code.example/forge/upstream/project/pulls/7"}),
            ),
        ),
    ]));
    let url = open_pull_request(
        &forgejo_request(&kept.project),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap();
    assert_eq!(url, "https://code.example/forge/upstream/project/pulls/7");
    let push = git.call_pushing().unwrap().args.join(" ");
    assert!(push.contains("https://code.example/forge/errand-bot-login/project-1.git"));
    let paths = fake.paths.lock().unwrap();
    assert!(paths.contains(&"GET /repos/errand-bot-login/project-1".to_owned()));
    assert!(paths.contains(&"POST /repos/upstream/project/pulls".to_owned()));
    let bodies = fake.bodies.lock().unwrap();
    let body = bodies.last().unwrap();
    assert_eq!(body["head"], "errand-bot-login:feature/thing");
    assert_eq!(body["base"], "trunk");
    assert_eq!(body["title"], "Do the thing");
    assert!(body.get("maintainer_can_modify").is_none());
}

#[tokio::test]
async fn forgejo_collision_reuses_only_the_existing_fork_of_the_target() {
    let kept = with_repo();
    let (git, run) = forgejo_git();
    let (fake, api) = fake_api(BTreeMap::from([
        (
            "POST /repos/upstream/project/forks".into(),
            (
                409,
                serde_json::json!({"message": "repository already exists"}),
            ),
        ),
        (
            "GET /user".into(),
            (200, serde_json::json!({"login": "actual-bot"})),
        ),
        (
            "GET /repos/actual-bot/project".into(),
            (
                200,
                serde_json::json!({"name": "project", "owner": {"login": "actual-bot"}, "fork": true, "parent": {"name": "project", "owner": {"login": "upstream"}}}),
            ),
        ),
        (
            "GET /repos/upstream/project".into(),
            (200, serde_json::json!({"default_branch": "main"})),
        ),
        (
            "POST /repos/upstream/project/pulls".into(),
            (
                201,
                serde_json::json!({"html_url": "https://code.example/forge/upstream/project/pulls/8"}),
            ),
        ),
    ]));
    let url = open_pull_request(
        &forgejo_request(&kept.project),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap();
    assert!(url.ends_with("/pulls/8"));
    assert!(
        git.call_pushing()
            .unwrap()
            .args
            .join(" ")
            .contains("https://code.example/forge/actual-bot/project.git")
    );
    let paths = fake.paths.lock().unwrap();
    assert!(paths.contains(&"GET /user".to_owned()));
    assert!(paths.contains(&"GET /repos/actual-bot/project".to_owned()));
    assert_eq!(
        fake.bodies.lock().unwrap().last().unwrap()["head"],
        "actual-bot:feature/thing"
    );
}

#[tokio::test]
async fn forgejo_collision_never_pushes_to_an_unrelated_repository() {
    for (fork, parent) in [(false, "upstream"), (true, "someone-else")] {
        let kept = with_repo();
        let (git, run) = forgejo_git();
        let (fake, api) = fake_api(BTreeMap::from([
            (
                "POST /repos/upstream/project/forks".into(),
                (
                    409,
                    serde_json::json!({"message": "repository already exists"}),
                ),
            ),
            (
                "GET /user".into(),
                (200, serde_json::json!({"login": "actual-bot"})),
            ),
            (
                "GET /repos/actual-bot/project".into(),
                (
                    200,
                    serde_json::json!({"name": "project", "owner": {"login": "actual-bot"}, "fork": fork, "parent": {"name": "project", "owner": {"login": parent}}}),
                ),
            ),
        ]));
        let error = open_pull_request(
            &forgejo_request(&kept.project),
            &run,
            &api,
            &immediate_sleep(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("not its fork"), "{error}");
        assert!(git.call_pushing().is_none());
        assert!(
            !fake
                .paths
                .lock()
                .unwrap()
                .iter()
                .any(|path| path.ends_with("/pulls"))
        );
    }
}

#[tokio::test]
async fn forgejo_api_for_sends_the_expected_http_request() {
    use axum::{
        Router,
        body::{Body, to_bytes},
        extract::Request as HttpRequest,
        response::IntoResponse,
        routing::any,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let sender = Arc::new(Mutex::new(Some(tx)));
    let app = Router::new().fallback(any(move |request: HttpRequest<Body>| {
        let sender = Arc::clone(&sender);
        async move {
            let (parts, body) = request.into_parts();
            let body = to_bytes(body, 4096).await.unwrap();
            sender
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send((parts, body))
                .unwrap();
            (
                axum::http::StatusCode::CREATED,
                axum::Json(serde_json::json!({"html_url": "https://example/pulls/1"})),
            )
                .into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let api = super::api_for(&forgejo(&format!("http://{address}/forge/")));
    let reply = api(
        "/repos/upstream/project/pulls".into(),
        ApiCall {
            headers: Vec::new(),
            method: "POST".into(),
            token: "wire-token".into(),
            body: Some(serde_json::json!({"head": "bot:branch"})),
        },
    )
    .await;
    let (parts, body) = rx.await.unwrap();
    server.abort();
    assert_eq!(reply.status, 201);
    assert_eq!(reply.body["html_url"], "https://example/pulls/1");
    assert_eq!(parts.method, "POST");
    assert_eq!(
        parts.uri.path(),
        "/forge/api/v1/repos/upstream/project/pulls"
    );
    assert_eq!(parts.headers["authorization"], "token wire-token");
    assert_eq!(parts.headers["accept"], "application/json");
    assert_eq!(parts.headers["content-type"], "application/json");
    assert!(parts.headers.get("x-github-api-version").is_none());
    assert!(
        parts.headers["user-agent"]
            .to_str()
            .unwrap()
            .starts_with("errand/")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({"head": "bot:branch"})
    );
}

#[tokio::test]
async fn github_conflict_is_not_treated_as_a_forgejo_fork_collision() {
    let kept = with_repo();
    let (git, run) = repo_git();
    let (fake, api) = fake_api(BTreeMap::from([(
        "POST /repos/upstream/project/forks".into(),
        (409, serde_json::json!({"message": "conflict"})),
    )]));
    let error = open_pull_request(
        &request(&kept.project, "Work", "amelia"),
        &run,
        &api,
        &immediate_sleep(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("conflict"));
    assert!(!fake.paths.lock().unwrap().contains(&"GET /user".to_owned()));
    assert!(git.call_pushing().is_none());
}

#[tokio::test]
async fn forge_api_reuses_a_connection_between_calls() {
    use axum::{Router, extract::ConnectInfo, routing::get};
    use std::net::SocketAddr;

    let app = Router::new().route(
        "/forge/api/v1/user",
        get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
            axum::Json(serde_json::json!({"peer": peer.to_string()}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let api = super::api_for(&forgejo(&format!("http://{address}/forge")));
    let mut peers = Vec::new();
    for _ in 0..2 {
        let reply = api(
            "/user".into(),
            ApiCall {
                headers: Vec::new(),
                method: "GET".into(),
                token: "token".into(),
                body: None,
            },
        )
        .await;
        assert_eq!(reply.status, 200);
        peers.push(reply.body["peer"].as_str().unwrap().to_owned());
    }
    server.abort();
    assert_eq!(peers[0], peers[1]);
}

#[tokio::test]
async fn forge_api_for_sends_extra_headers_and_reads_watched_ones() {
    use axum::{Router, body::Body, extract::Request as HttpRequest, routing::any};
    let (tx, rx) = tokio::sync::oneshot::channel();
    let sender = Arc::new(Mutex::new(Some(tx)));
    let app = Router::new().fallback(any(move |request: HttpRequest<Body>| {
        let sender = Arc::clone(&sender);
        async move {
            let (parts, _) = request.into_parts();
            sender.lock().unwrap().take().unwrap().send(parts).unwrap();
            let mut reply = axum::http::Response::new(axum::body::Body::empty());
            reply
                .headers_mut()
                .insert("etag", "\"v7\"".parse().unwrap());
            reply
                .headers_mut()
                .insert("x-poll-interval", "90".parse().unwrap());
            reply
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let api = super::api_for(&forgejo(&format!("http://{address}/forge")));
    let reply = api(
        "/user".into(),
        ApiCall {
            method: "GET".into(),
            token: "token".into(),
            body: None,
            headers: vec![("If-None-Match".into(), "\"v6\"".into())],
        },
    )
    .await;
    let parts = rx.await.unwrap();
    server.abort();
    assert_eq!(parts.headers["if-none-match"], "\"v6\"");
    assert!(reply.headers.contains(&("etag".into(), "\"v7\"".into())));
    assert!(
        reply
            .headers
            .contains(&("x-poll-interval".into(), "90".into()))
    );
}
