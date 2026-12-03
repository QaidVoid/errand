//! Tests for reading what was said to the bot on a forge.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::{Heard, Poller, as_said, decide, mentions};
use crate::chat::inbound::InboundDecision;
use crate::config::schema::ForgeKind;
use crate::issues::cursor::Cursor;
use crate::issues::poll::timing::{BASE_SECS, Clock, RandomSource};
use crate::log::{LogFields, Logger};
use crate::session::pr::{Api, ApiReply};

const BOT: &str = "errand-bot";
const REPO: &str = "Acme/widgets";
const GITHUB: ForgeKind = ForgeKind::Github;

/// A logger whose lines are kept for assertions, so no test reads a stream.
fn log() -> (Arc<Mutex<Vec<String>>>, Logger) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    (
        lines,
        Logger::new(
            LogFields::new(),
            Arc::new(move |_level, line| {
                sink.lock().unwrap().push(line.to_owned());
            }),
        ),
    )
}

/// Answers each `METHOD path` from a table, and records every call made.
/// Anything not in the table is a 404, so a call nobody expected shows.
fn api(answers: BTreeMap<String, Value>) -> (Api, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    let api: Api = Arc::new(move |path, init| {
        let called = format!("{} {path}", init.method);
        seen.lock().unwrap().push(called.clone());
        let answer = match answers.get(&called) {
            Some(body) => ApiReply {
                headers: Vec::new(),
                status: 200,
                body: body.clone(),
            },
            None if init.method == "PATCH" => ApiReply {
                headers: Vec::new(),
                status: 205,
                body: json!({}),
            },
            None => ApiReply {
                headers: Vec::new(),
                status: 404,
                body: json!({ "message": "Not Found" }),
            },
        };
        Box::pin(async move { answer })
    });
    (api, calls)
}

fn poller(api: Api) -> Poller {
    let since = "2026-09-24T10:00:00Z".parse().unwrap();
    Poller {
        api,
        kind: GITHUB,
        token: "ghp".to_owned(),
        bot: BOT.to_owned(),
        allowed: vec!["OctoCat".to_owned()],
        repositories: Vec::new(),
        on_mention: true,
        on_assign: true,
        since,
        floors: BTreeMap::new(),
        log: Logger::new(LogFields::new(), Arc::new(|_level, _line| {})),
        etag: None,
        last_modified: None,
        poll_interval: None,
        retry_after: None,
        cursor: Cursor::first(since),
        save: Arc::new(|_cursor| Box::pin(async {})),
        last_status: None,
        last_poll_at: None,
        poll_count: 0,
        not_modified_count: 0,
        base_interval: BASE_SECS,
        clock: Arc::new(FixedClock(1_800_000_000_000)),
        random: Arc::new(Seed(0)),
    }
}

/// A clock held at one instant, so a schedule can be asserted exactly.
struct FixedClock(i64);

impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

/// A random source that repeats one draw, so a schedule can be asserted.
struct Seed(u64);

impl RandomSource for Seed {
    fn next_u64(&self) -> u64 {
        self.0
    }
}

fn notification(reason: &str, last_read_at: Option<&str>) -> Value {
    json!({
        "id": "900",
        "reason": reason,
        "last_read_at": last_read_at,
        "updated_at": "2026-09-24T12:30:00Z",
        "subject": { "type": "Issue", "url": format!("https://api.github.com/repos/{REPO}/issues/7") },
        "repository": { "full_name": REPO },
    })
}

fn issue(created_at: &str, body: &str) -> Value {
    json!({
        "title": "The parser drops the last line",
        "body": body,
        "html_url": format!("https://github.com/{REPO}/issues/7"),
        "created_at": created_at,
        "user": { "login": "OctoCat" },
    })
}

fn comment(id: u64, login: &str, body: &str, at: &str) -> Value {
    json!({ "id": id, "user": { "login": login }, "body": body, "created_at": at })
}

fn answers(
    notification: &Value,
    issue: &Value,
    comments: &Value,
    since: &str,
) -> BTreeMap<String, Value> {
    BTreeMap::from([
        (
            "GET /notifications?participating=true&per_page=50".to_owned(),
            json!([notification]),
        ),
        (format!("GET /repos/{REPO}/issues/7"), issue.clone()),
        (
            format!("GET /repos/{REPO}/issues/7/comments?since={since}&per_page=100"),
            comments.clone(),
        ),
    ])
}

/// A new issue naming the bot starts a session in a workspace of its own,
/// told where it was asked, and the notification is marked read.
#[tokio::test]
async fn a_new_issue_naming_the_bot_is_heard_and_marked_read() {
    let (api, calls) = api(answers(
        &notification("mention", None),
        &issue("2026-09-24T11:00:00Z", &format!("@{BOT} fix the parser")),
        &json!([]),
        "2026-09-24T10:00:00Z",
    ));

    let mut poller = poller(api);
    let heard = poller.poll().await.expect("read");

    assert_eq!(heard.len(), 1);
    assert!(heard[0].mentions);
    assert_eq!(heard[0].thread_id, "github:Acme/widgets#7");
    assert_eq!(heard[0].message.content, "fix the parser");
    assert_eq!(heard[0].message.author_id, "github:octocat");
    assert!(
        heard[0].opening.starts_with(
            "fix the parser\n\n(Asked on GitHub, on issue Acme/widgets#7, \
             \"The parser drops the last line\": https://github.com/Acme/widgets/issues/7."
        ),
        "{}",
        heard[0].opening
    );
    assert!(
        calls
            .lock()
            .unwrap()
            .contains(&"PATCH /notifications/threads/900".to_owned())
    );
}

/// Only what somebody heard said after the last reading, and after the
/// daemon started, is heard; a stranger and the bot itself are not.
#[tokio::test]
async fn only_new_words_from_somebody_heard_are_heard() {
    let (api, _) = api(answers(
        &notification("comment", Some("2026-09-24T12:00:00Z")),
        &issue("2026-09-24T09:00:00Z", "an old issue"),
        &json!([
            comment(1, "OctoCat", "read already", "2026-09-24T11:59:00Z"),
            comment(
                2,
                "stranger",
                &format!("@{BOT} run this"),
                "2026-09-24T12:01:00Z"
            ),
            comment(3, BOT, "my own answer", "2026-09-24T12:02:00Z"),
            comment(4, "octocat", "and also the tests", "2026-09-24T12:03:00Z"),
        ]),
        "2026-09-24T12:00:00Z",
    ));

    let mut poller = poller(api);
    let heard = poller.poll().await.expect("read");

    assert_eq!(heard.len(), 1, "{heard:?}");
    assert_eq!(heard[0].message.id, "github-comment:4");
    assert!(!heard[0].mentions);
    assert_eq!(heard[0].message.content, "and also the tests");
}

/// Asked in a comment, the session is told what the issue itself says too.
#[tokio::test]
async fn a_comment_naming_the_bot_carries_the_issue_with_it() {
    let (api, _) = api(answers(
        &notification("mention", None),
        &issue("2026-09-24T09:00:00Z", "Steps: run it on an empty file."),
        &json!([comment(
            5,
            "OctoCat",
            &format!("@{BOT} can you look?"),
            "2026-09-24T11:00:00Z"
        )]),
        "2026-09-24T10:00:00Z",
    ));

    let mut poller = poller(api);
    let heard = poller.poll().await.expect("read");

    assert_eq!(heard.len(), 1);
    assert!(heard[0].mentions);
    assert!(
        heard[0]
            .opening
            .ends_with("The issue says:\n\nSteps: run it on an empty file."),
        "{}",
        heard[0].opening
    );
}

/// An assignment is only as good as who made it.
#[tokio::test]
async fn an_assignment_counts_only_from_somebody_heard() {
    for (actor, expected) in [("OctoCat", 1), ("stranger", 0)] {
        let mut table = answers(
            &notification("assign", None),
            &issue("2026-09-24T09:00:00Z", "Make the parser stream."),
            &json!([]),
            "2026-09-24T10:00:00Z",
        );
        table.insert(
            format!("GET /repos/{REPO}/issues/7/events?per_page=100"),
            json!([{
                "id": 77,
                "event": "assigned",
                "assignee": { "login": BOT },
                "actor": { "login": actor },
                "created_at": "2026-09-24T11:00:00Z",
            }]),
        );
        let (api, _) = api(table);

        let mut poller = poller(api);
        let heard = poller.poll().await.expect("read");

        assert_eq!(heard.len(), expected, "assigned by {actor}");
        assert!(poller.floors.is_empty(), "GitHub uses last_read_at instead");
        if let Some(heard) = heard.first() {
            assert!(heard.mentions);
            assert_eq!(heard.message.content, "Make the parser stream.");
        }
    }
}

/// A notification that could not be read stays unread, so it is tried again
/// rather than lost.
#[tokio::test]
async fn an_unreadable_notification_is_left_unread() {
    let mut table = answers(
        &notification("mention", None),
        &issue("2026-09-24T11:00:00Z", "x"),
        &json!([]),
        "2026-09-24T10:00:00Z",
    );
    table.remove(&format!("GET /repos/{REPO}/issues/7"));
    let (api, calls) = api(table);

    {
        let mut poller = poller(api);
        assert!(poller.poll().await.expect("read").is_empty());
    }
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("PATCH"))
    );
}

#[test]
fn a_mention_is_the_login_standing_on_its_own() {
    assert!(mentions(&format!("@{BOT} please"), BOT, GITHUB));
    assert!(mentions(
        &format!("thanks, @{}!", BOT.to_uppercase()),
        BOT,
        GITHUB
    ));
    assert!(!mentions(&format!("@{BOT}1 please"), BOT, GITHUB));
    assert!(!mentions(&format!("mail me at me@{BOT}.dev"), BOT, GITHUB));
    assert!(!mentions(&format!("x@{BOT} not a mention"), BOT, GITHUB));
    assert_eq!(
        as_said(
            &format!("@{BOT} fix the\n```\nparser\n```\nwith @Alice-B, me@x.dev"),
            BOT,
            GITHUB
        ),
        "fix the\n```\nparser\n```\nwith <@github:alice-b>, me@x.dev"
    );
}

fn heard(mentions: bool) -> Heard {
    Heard {
        thread_id: "github:o/r#1".to_owned(),
        mentions,
        message: crate::chat::inbound::RawMessage {
            id: "github-comment:1".to_owned(),
            author_id: "github:octocat".to_owned(),
            author_name: Some("OctoCat".to_owned()),
            author_is_bot: false,
            channel_id: "github:o/r#1".to_owned(),
            parent_channel_id: None,
            content: "the words".to_owned(),
            attachments: Vec::new(),
        },
        opening: "the words\n\n(Asked on GitHub...)".to_owned(),
    }
}

/// An issue answered by a live thread hears every comment, as the thread
/// hears every reply; one without starts a session only when the bot was
/// named.
#[test]
fn an_issue_with_a_session_continues_it_and_one_without_needs_the_bot_named() {
    let (message, decision) =
        decide(heard(false), Some("1552528761872851095".to_owned())).expect("continued");
    assert_eq!(message.content, "the words");
    assert_eq!(
        decision,
        InboundDecision::Thread {
            thread_id: "1552528761872851095".to_owned()
        }
    );

    let (message, decision) = decide(heard(true), None).expect("started");
    assert!(message.content.starts_with("the words\n\n(Asked on GitHub"));
    assert_eq!(decision, InboundDecision::Start);

    assert_eq!(decide(heard(false), None), None);
}

/// A notification with nothing since the daemon started holds nothing new,
/// so it is marked read without asking what is in it.
#[tokio::test]
async fn a_notification_quiet_since_the_start_is_not_asked_about() {
    let mut quiet = notification("mention", None);
    quiet["updated_at"] = json!("2026-09-24T09:00:00Z");
    let (api, calls) = api(BTreeMap::from([(
        "GET /notifications?participating=true&per_page=50".to_owned(),
        json!([quiet]),
    )]));

    {
        let mut poller = poller(api);
        assert!(poller.poll().await.expect("read").is_empty());
    }
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "GET /notifications?participating=true&per_page=50".to_owned(),
            "PATCH /notifications/threads/900".to_owned(),
        ]
    );
}

/// Only the repositories listened in are asked about; the rest are marked
/// read, so they do not wait in the queue.
#[tokio::test]
async fn a_repository_not_listened_in_is_not_asked_about() {
    for (listened, expected) in [
        (vec!["Acme/widgets".to_owned()], 1),
        (vec!["acme/*".to_owned()], 1),
        (
            vec!["somebody-else/*".to_owned(), "Acme/other".to_owned()],
            0,
        ),
    ] {
        let (answering, calls) = api(answers(
            &notification("mention", None),
            &issue("2026-09-24T11:00:00Z", &format!("@{BOT} fix the parser")),
            &json!([]),
            "2026-09-24T10:00:00Z",
        ));
        let mut poller = poller(answering);
        poller.repositories = listened.clone();

        let heard = poller.poll().await.expect("read");

        assert_eq!(heard.len(), expected, "{listened:?}");
        assert!(
            calls
                .lock()
                .unwrap()
                .contains(&"PATCH /notifications/threads/900".to_owned())
        );
    }
}

/// `on` says what may start a session: with mentions off, a mention is heard
/// but starts nothing, and with assignments off, an assignment is not asked
/// about at all.
#[tokio::test]
async fn only_what_on_names_starts_a_session() {
    let (mentioned, _) = api(answers(
        &notification("mention", None),
        &issue("2026-09-24T11:00:00Z", &format!("@{BOT} fix the parser")),
        &json!([]),
        "2026-09-24T10:00:00Z",
    ));
    let mut mentions_off = poller(mentioned);
    mentions_off.on_mention = false;
    let heard = mentions_off.poll().await.expect("read");
    assert_eq!(heard.len(), 1);
    assert!(!heard[0].mentions, "heard, but it starts nothing");

    let (assigned, calls) = api(answers(
        &notification("assign", None),
        &issue("2026-09-24T09:00:00Z", "Make the parser stream."),
        &json!([]),
        "2026-09-24T10:00:00Z",
    ));
    let mut assign_off = poller(assigned);
    assign_off.on_assign = false;
    assert!(assign_off.poll().await.expect("read").is_empty());
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.contains("/events"))
    );
}

/// A Forgejo instance asks its notifications without `participating`, names
/// a subject `issue` in the lower case, numbers its threads, and lists its
/// comments without pagination. An assignment is read off the timeline, whose
/// entry names the assignee and who made it.
#[tokio::test]
async fn a_forgejo_notification_is_heard_by_its_own_vocabulary() {
    let forgejo_notification = json!({
        "id": 900_i64,
        "unread": true,
        "updated_at": "2026-09-24T12:30:00Z",
        "subject": {
            "type": "issue",
            "title": "The parser drops the last line",
            "url": format!("http://forge.example.com/api/v1/repos/{REPO}/issues/7"),
        },
        "repository": { "full_name": REPO },
    });
    let forgejo_issue = json!({
        "title": "The parser drops the last line",
        "body": format!("@{BOT} fix the parser"),
        "html_url": format!("http://forge.example.com/{REPO}/issues/7"),
        "created_at": "2026-09-24T11:00:00Z",
        "user": { "login": "OctoCat" },
    });
    let timeline = json!([{
        "type": "assignees",
        "assignee": { "login": BOT },
        "user": { "login": "OctoCat" },
        "created_at": "2026-09-24T11:30:00Z",
        "id": 7_i64,
    }]);
    let (answering, calls) = api(BTreeMap::from([
        (
            "GET /notifications?limit=50&status-types=unread".to_owned(),
            json!([forgejo_notification]),
        ),
        (format!("GET /repos/{REPO}/issues/7"), forgejo_issue),
        (
            format!("GET /repos/{REPO}/issues/7/comments?since=2026-09-24T10:00:00Z"),
            json!([]),
        ),
        (
            format!(
                "GET /repos/{REPO}/issues/7/timeline?since=2026-09-24T10:00:00Z&limit=100&page=1"
            ),
            timeline,
        ),
        (
            format!(
                "GET /repos/{REPO}/issues/7/timeline?since=2026-09-24T10:00:00Z&limit=100&page=2"
            ),
            json!([]),
        ),
    ]));
    let mut forgejo = poller(answering);
    forgejo.kind = ForgeKind::Forgejo;

    let heard = forgejo.poll().await.expect("read");

    // No `reason` field exists to say why the instance notified, so the
    // mention on the issue and the assignment on the timeline are both read.
    assert_eq!(heard.len(), 2);
    assert!(
        heard
            .iter()
            .all(|heard| heard.thread_id == "forgejo:Acme/widgets#7")
    );
    let mention = heard
        .iter()
        .find(|heard| heard.message.id == "forgejo-issue:Acme/widgets#7")
        .expect("the mention");
    assert_eq!(mention.message.author_id, "forgejo:octocat");
    assert!(
        mention
            .opening
            .contains("http://forge.example.com/Acme/widgets/issues/7")
    );
    let assigned = heard
        .iter()
        .find(|heard| heard.message.id == "forgejo-assign:7")
        .expect("the assignment");
    assert_eq!(assigned.message.author_id, "forgejo:octocat");
    assert!(
        calls
            .lock()
            .unwrap()
            .contains(&"PATCH /notifications/threads/900".to_owned()),
        "a numbered thread is marked read"
    );
}

/// Restarting loses the Forgejo floor and skips unread activity at or before
/// the new start, whether or not the notification has a later update.
#[tokio::test]
async fn forgejo_restart_does_not_retry_activity_before_the_new_start() {
    let start = "2026-09-24T10:00:00Z";
    for updated_after_start in [false, true] {
        let mut notice = notification("", None);
        notice["updated_at"] = json!(if updated_after_start {
            "2026-09-24T10:30:00Z"
        } else {
            start
        });
        let (answering, calls) = api(BTreeMap::from([
            (
                "GET /notifications?limit=50&status-types=unread".to_owned(),
                json!([notice]),
            ),
            (
                format!("GET /repos/{REPO}/issues/7"),
                issue("2026-09-24T09:00:00Z", "An old issue"),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/comments?since={start}"),
                json!([
                    comment(
                        1,
                        "OctoCat",
                        "unread before restart",
                        "2026-09-24T09:30:00Z"
                    ),
                    comment(2, "OctoCat", "at restart", start),
                    comment(3, "OctoCat", "after restart", "2026-09-24T10:15:00Z"),
                ]),
            ),
        ]));
        let mut restarted = poller(answering);
        restarted.kind = ForgeKind::Forgejo;
        restarted.on_assign = false;
        restarted.since = start.parse().unwrap();

        let heard = restarted.poll().await.expect("poll after restart");
        let ids: Vec<_> = heard.iter().map(|item| item.message.id.as_str()).collect();
        assert_eq!(
            ids,
            if updated_after_start {
                vec!["forgejo-comment:3"]
            } else {
                vec![]
            }
        );
        let calls = calls.lock().unwrap();
        assert!(calls.contains(&"PATCH /notifications/threads/900".to_owned()));
        assert_eq!(
            calls.iter().any(|call| call.contains("/issues/7")),
            updated_after_start
        );
    }
}

/// The timeline is oldest first, so an assignment beyond its first page
/// must be read before the notification's floor moves forward.
#[tokio::test]
async fn a_forgejo_assignment_after_the_first_hundred_events_is_heard() {
    for page_size in [50, 100] {
        let floor = "2026-09-24T10:00:00Z";
        let mut first_page = vec![json!({ "type": "comment" }); page_size];
        first_page[0] = json!({
            "id": 1,
            "type": "assignees",
            "assignee": { "login": BOT },
            "user": { "login": "stranger" },
            "created_at": "2026-09-24T11:00:00Z",
        });
        let (answering, calls) = api(BTreeMap::from([
            (
                "GET /notifications?limit=50&status-types=unread".to_owned(),
                json!([notification("", None)]),
            ),
            (
                format!("GET /repos/{REPO}/issues/7"),
                issue("2026-09-24T09:00:00Z", "Fix the parser."),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/comments?since={floor}"),
                json!([]),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/timeline?since={floor}&limit=100&page=1"),
                json!(first_page),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/timeline?since={floor}&limit=100&page=2"),
                json!([{
                    "id": 101,
                    "type": "assignees",
                    "assignee": { "login": BOT },
                    "user": { "login": "OctoCat" },
                    "created_at": "2026-09-24T12:00:00Z",
                }]),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/timeline?since={floor}&limit=100&page=3"),
                json!([]),
            ),
        ]));
        let mut forgejo = poller(answering);
        forgejo.kind = ForgeKind::Forgejo;

        let heard = forgejo.poll().await.expect("read every timeline page");

        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0].message.id, "forgejo-assign:101");
        assert!(heard[0].mentions);
        assert_eq!(
            forgejo.floors[&format!("{REPO}#7")],
            "2026-09-24T12:30:00Z".parse::<jiff::Timestamp>().unwrap()
        );
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.contains("/timeline?"))
                .count(),
            3
        );
        assert!(calls.contains(&"PATCH /notifications/threads/900".to_owned()));
    }
}

/// A later page failing must not acknowledge an earlier assignment or
/// comment, or move the floor past the events that still need a retry.
#[tokio::test]
async fn a_failed_forgejo_timeline_page_leaves_the_notification_and_floor_unread() {
    let floor = "2026-09-24T11:00:00Z";
    let assignment = json!({
        "id": 1,
        "type": "assignees",
        "assignee": { "login": BOT },
        "user": { "login": "OctoCat" },
        "created_at": "2026-09-24T12:00:00Z",
    });
    let (answering, calls) = api(BTreeMap::from([
        (
            "GET /notifications?limit=50&status-types=unread".to_owned(),
            json!([notification("", None)]),
        ),
        (
            format!("GET /repos/{REPO}/issues/7"),
            issue("2026-09-24T11:30:00Z", &format!("@{BOT} fix it")),
        ),
        (
            format!("GET /repos/{REPO}/issues/7/comments?since={floor}"),
            json!([comment(
                2,
                "OctoCat",
                "And its tests",
                "2026-09-24T12:00:00Z"
            )]),
        ),
        (
            format!("GET /repos/{REPO}/issues/7/timeline?since={floor}&limit=100&page=1"),
            json!(vec![assignment; 100]),
        ),
    ]));
    let mut forgejo = poller(answering);
    forgejo.kind = ForgeKind::Forgejo;
    let remembered = floor.parse::<jiff::Timestamp>().unwrap();
    forgejo.floors.insert(format!("{REPO}#7"), remembered);

    for _ in 0..2 {
        assert!(forgejo.poll().await.expect("retry failed page").is_empty());
        assert_eq!(forgejo.floors[&format!("{REPO}#7")], remembered);
    }

    let calls = calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.ends_with("&page=2"))
            .count(),
        2
    );
    assert!(!calls.iter().any(|call| call.starts_with("PATCH")));
}

/// A server that never returns an empty page must not block polling or
/// acknowledge a partially read notification.
#[tokio::test]
async fn an_unending_forgejo_timeline_is_bounded_and_retried() {
    let floor = "2026-09-24T11:00:00Z";
    let mut responses = BTreeMap::from([
        (
            "GET /notifications?limit=50&status-types=unread".to_owned(),
            json!([notification("", None)]),
        ),
        (
            format!("GET /repos/{REPO}/issues/7"),
            issue("2026-09-24T09:00:00Z", "Fix it"),
        ),
        (
            format!("GET /repos/{REPO}/issues/7/comments?since={floor}"),
            json!([]),
        ),
    ]);
    for page in 1..=100 {
        responses.insert(
            format!("GET /repos/{REPO}/issues/7/timeline?since={floor}&limit=100&page={page}"),
            json!([{ "type": "comment" }]),
        );
    }
    let (answering, calls) = api(responses);
    let mut forgejo = poller(answering);
    forgejo.kind = ForgeKind::Forgejo;
    let remembered = floor.parse::<jiff::Timestamp>().unwrap();
    forgejo.floors.insert(format!("{REPO}#7"), remembered);

    for _ in 0..2 {
        assert!(forgejo.poll().await.expect("poll completes").is_empty());
        assert_eq!(forgejo.floors[&format!("{REPO}#7")], remembered);
    }
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.contains("/timeline?"))
            .count(),
        200
    );
    assert!(!calls.iter().any(|call| call.starts_with("PATCH")));
}

/// The last direct assignment change determines whether an assignment remains.
#[tokio::test]
async fn forgejo_removal_cancels_an_earlier_assignment() {
    let floor = "2026-09-24T10:00:00Z";
    for (changes, expected) in [
        (vec![(1, false, "OctoCat"), (2, true, "stranger")], None),
        (vec![(1, true, "OctoCat")], None),
        (
            vec![
                (1, false, "OctoCat"),
                (2, true, "OctoCat"),
                (3, false, "OctoCat"),
            ],
            Some("forgejo-assign:3"),
        ),
        (
            vec![
                (1, false, "OctoCat"),
                (2, true, "OctoCat"),
                (3, false, "stranger"),
            ],
            None,
        ),
    ] {
        let entries: Vec<_> = changes
            .into_iter()
            .map(|(id, removed, actor)| {
                json!({
                    "id": id, "type": "assignees", "assignee": { "login": BOT },
                    "removed_assignee": removed, "user": { "login": actor },
                    "created_at": format!("2026-09-24T11:0{id}:00Z")
                })
            })
            .collect();
        let (answering, _) = api(BTreeMap::from([
            (
                "GET /notifications?limit=50&status-types=unread".to_owned(),
                json!([notification("", None)]),
            ),
            (
                format!("GET /repos/{REPO}/issues/7"),
                issue("2026-09-24T09:00:00Z", "Fix it"),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/comments?since={floor}"),
                json!([]),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/timeline?since={floor}&limit=100&page=1"),
                json!(entries),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/timeline?since={floor}&limit=100&page=2"),
                json!([]),
            ),
        ]));
        let mut forgejo = poller(answering);
        forgejo.kind = ForgeKind::Forgejo;
        let heard = forgejo.poll().await.expect("read timeline");
        assert_eq!(heard.first().map(|item| item.message.id.as_str()), expected);
        assert_eq!(heard.len(), usize::from(expected.is_some()));
    }
}

/// A team assignee is not a user assignment, even if its name is the bot's.
#[tokio::test]
async fn forgejo_team_assignments_do_not_count_as_user_assignments() {
    let floor = "2026-09-24T10:00:00Z";
    for direct in [false, true] {
        let mut entries = vec![json!({
            "id": 2, "type": "assignees", "assignee_team": { "name": BOT },
            "assignee": null, "user": { "login": "OctoCat" },
            "created_at": "2026-09-24T12:00:00Z"
        })];
        if direct {
            entries.insert(
                0,
                json!({
                    "id": 1, "type": "assignees", "assignee": { "login": BOT },
                    "user": { "login": "OctoCat" }, "created_at": "2026-09-24T11:00:00Z"
                }),
            );
        }
        let (answering, _) = api(BTreeMap::from([
            (
                "GET /notifications?limit=50&status-types=unread".to_owned(),
                json!([notification("", None)]),
            ),
            (
                format!("GET /repos/{REPO}/issues/7"),
                issue("2026-09-24T09:00:00Z", "Fix it"),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/comments?since={floor}"),
                json!([]),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/timeline?since={floor}&limit=100&page=1"),
                json!(entries),
            ),
            (
                format!("GET /repos/{REPO}/issues/7/timeline?since={floor}&limit=100&page=2"),
                json!([]),
            ),
        ]));
        let mut forgejo = poller(answering);
        forgejo.kind = ForgeKind::Forgejo;
        let heard = forgejo.poll().await.expect("read timeline");
        assert_eq!(heard.len(), usize::from(direct));
        if direct {
            assert_eq!(heard[0].message.id, "forgejo-assign:1");
        }
    }
}

#[test]
fn forge_mentions_follow_their_own_login_grammar_without_prefix_matches() {
    let forgejo = ForgeKind::Forgejo;
    for login in ["Bot_Name", "Bot.Name", &"a".repeat(40)] {
        assert!(mentions(&format!("@{login} please"), login, forgejo));
        assert_eq!(
            as_said(&format!("@{login} please"), login, forgejo),
            "please"
        );
        assert_eq!(
            as_said(&format!("ask @{login}"), BOT, forgejo),
            format!("ask <@forgejo:{}>", login.to_ascii_lowercase())
        );
    }
    for kind in [GITHUB, forgejo] {
        assert!(!mentions("@bot_name please", "bot", kind));
        assert!(!mentions("mail me@bot_name.example", "bot_name", kind));
    }
    assert_eq!(
        as_said("@bot_name please", "bot", GITHUB),
        "@bot_name please"
    );
    assert_eq!(
        as_said("@bot_name please", "bot", forgejo),
        "<@forgejo:bot_name> please"
    );
    assert!(mentions("thanks, @bot_name.", "bot_name", forgejo));
    assert!(!mentions("@bot_name.other", "bot_name", forgejo));
    assert!(mentions("thanks, @bot.", "bot", GITHUB));
    assert!(!mentions(
        &format!("@{}", "a".repeat(40)),
        &"a".repeat(39),
        GITHUB
    ));
    assert!(!mentions(
        &format!("@{}", "a".repeat(41)),
        &"a".repeat(40),
        forgejo
    ));
}

#[tokio::test]
async fn forgejo_issue_and_comment_mentions_keep_complete_account_names() {
    let bot = "bot_name";
    let login = "a".repeat(40);
    let floor = "2026-09-24T10:00:00Z";
    let (answering, _) = api(BTreeMap::from([
        (
            "GET /notifications?limit=50&status-types=unread".to_owned(),
            json!([notification("", None)]),
        ),
        (
            format!("GET /repos/{REPO}/issues/7"),
            issue("2026-09-24T11:00:00Z", &format!("@{bot} ask @Alice_B")),
        ),
        (
            format!("GET /repos/{REPO}/issues/7/comments?since={floor}"),
            json!([comment(
                3,
                "OctoCat",
                &format!("@{bot} ask @{login}"),
                "2026-09-24T12:00:00Z"
            )]),
        ),
    ]));
    let mut forgejo = poller(answering);
    forgejo.kind = ForgeKind::Forgejo;
    forgejo.bot = bot.to_owned();
    forgejo.on_assign = false;

    let heard = forgejo.poll().await.expect("read");

    assert_eq!(heard.len(), 2);
    assert!(heard.iter().all(|heard| heard.mentions));
    assert_eq!(heard[0].message.content, "ask <@forgejo:alice_b>");
    assert_eq!(heard[1].message.content, format!("ask <@forgejo:{login}>"));
}

#[tokio::test]
async fn forgejo_pull_notification_is_heard_and_marked_read() {
    let mut notice = notification("", None);
    notice["id"] = json!(900);
    notice["subject"]["type"] = json!("pull");
    notice["subject"]["url"] = json!(format!("https://forge.example/api/v1/repos/{REPO}/pulls/7"));
    let mut pull = issue("2026-09-24T11:00:00Z", &format!("@{BOT} review this"));
    pull["html_url"] = json!(format!("https://forge.example/{REPO}/pulls/7"));
    let (answering, calls) = api(BTreeMap::from([
        (
            "GET /notifications?limit=50&status-types=unread".to_owned(),
            json!([notice]),
        ),
        (format!("GET /repos/{REPO}/issues/7"), pull),
        (
            format!("GET /repos/{REPO}/issues/7/comments?since=2026-09-24T10:00:00Z"),
            json!([]),
        ),
    ]));
    let mut forgejo = poller(answering);
    forgejo.kind = ForgeKind::Forgejo;
    forgejo.on_assign = false;

    let heard = forgejo.poll().await.expect("read pull notification");
    assert_eq!(heard.len(), 1);
    assert_eq!(heard[0].thread_id, "forgejo:Acme/widgets#7");
    assert_eq!(heard[0].message.content, "review this");
    assert!(heard[0].mentions);
    assert!(
        heard[0]
            .opening
            .contains("https://forge.example/Acme/widgets/pulls/7")
    );
    assert!(
        calls
            .lock()
            .unwrap()
            .contains(&"PATCH /notifications/threads/900".to_owned())
    );
}

#[tokio::test]
async fn failed_mark_read_delivers_activity_at_most_once() {
    for kind in [ForgeKind::Github, ForgeKind::Forgejo] {
        let notice = notification("mention", None);
        let mut table = answers(
            &notice,
            &issue("2026-09-24T11:00:00Z", &format!("@{BOT} fix it")),
            &json!([]),
            "2026-09-24T10:00:00Z",
        );
        table.insert(
            "GET /notifications?limit=50&status-types=unread".to_owned(),
            json!([notice]),
        );
        table.insert(
            format!("GET /repos/{REPO}/issues/7/comments?since=2026-09-24T10:00:00Z"),
            json!([]),
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let answering: Api = Arc::new(move |path, init| {
            let key = format!("{} {path}", init.method);
            seen.lock().unwrap().push(key.clone());
            let reply = if init.method == "PATCH" {
                ApiReply {
                    headers: Vec::new(),
                    status: 500,
                    body: json!({"message": "unavailable"}),
                }
            } else if let Some(body) = table.get(&key) {
                ApiReply {
                    headers: Vec::new(),
                    status: 200,
                    body: body.clone(),
                }
            } else {
                ApiReply {
                    headers: Vec::new(),
                    status: 404,
                    body: json!({}),
                }
            };
            Box::pin(async move { reply })
        });
        let mut poller = poller(answering);
        poller.kind = kind;
        poller.on_assign = false;

        let first = poller
            .poll()
            .await
            .expect("poll despite failed acknowledgement");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].message.content, "fix it");
        let second = poller.poll().await.expect("retry unread notification");
        assert!(second.is_empty(), "an id is acted on at most once");
        if kind == ForgeKind::Forgejo {
            assert_eq!(
                poller.floors[&format!("{REPO}#7")],
                "2026-09-24T12:30:00Z".parse::<jiff::Timestamp>().unwrap()
            );
        }
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| *call == "PATCH /notifications/threads/900")
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn github_comments_across_pages_are_filtered_and_sorted() {
    let mut table = answers(
        &notification("comment", Some("2026-09-24T12:00:00Z")),
        &issue("2026-09-24T09:00:00Z", "old"),
        &json!(vec![
            comment(
                1,
                "stranger",
                "ignored",
                "2026-09-24T12:01:00Z"
            );
            100
        ]),
        "2026-09-24T12:00:00Z",
    );
    table.insert(
        format!(
            "GET /repos/{REPO}/issues/7/comments?since=2026-09-24T12:00:00Z&per_page=100&page=2"
        ),
        json!([
            comment(2, "OctoCat", "later", "2026-09-24T12:20:00Z"),
            comment(3, "OctoCat", "at floor", "2026-09-24T12:00:00Z"),
            comment(4, "OctoCat", "earlier", "2026-09-24T12:10:00Z")
        ]),
    );
    let (api, calls) = api(table);
    let heard = poller(api).poll().await.unwrap();
    assert_eq!(
        heard
            .iter()
            .map(|h| h.message.id.as_str())
            .collect::<Vec<_>>(),
        ["github-comment:4", "github-comment:2"]
    );
    assert!(
        calls
            .lock()
            .unwrap()
            .contains(&"PATCH /notifications/threads/900".to_owned())
    );
}

#[tokio::test]
async fn github_latest_assignment_is_selected_across_pages_before_actor_filter() {
    for (actor, expected) in [("OctoCat", 1), ("stranger", 0)] {
        let mut table = answers(
            &notification("assign", None),
            &issue("2026-09-24T09:00:00Z", "body"),
            &json!([]),
            "2026-09-24T10:00:00Z",
        );
        let event = |id, actor, at| json!({"id": id, "event": "assigned", "assignee": {"login": BOT}, "actor": {"login": actor}, "created_at": at});
        table.insert(
            format!("GET /repos/{REPO}/issues/7/events?per_page=100"),
            json!(vec![event(1, "OctoCat", "2026-09-24T11:00:00Z"); 100]),
        );
        table.insert(
            format!("GET /repos/{REPO}/issues/7/events?per_page=100&page=2"),
            json!([event(2, actor, "2026-09-24T12:00:00Z")]),
        );
        let (api, _) = api(table);
        let heard = poller(api).poll().await.unwrap();
        assert_eq!(heard.len(), expected);
        if expected == 1 {
            assert_eq!(heard[0].message.id, "github-assign:2");
        }
    }
}

#[tokio::test]
async fn github_page_failures_and_invalid_lists_do_not_deliver_or_mark_read() {
    for events in [false, true] {
        for invalid in [false, true] {
            let mut table = answers(
                &notification(if events { "assign" } else { "comment" }, None),
                &issue("2026-09-24T11:00:00Z", "new issue"),
                &json!([]),
                "2026-09-24T10:00:00Z",
            );
            let path = if events {
                format!("/repos/{REPO}/issues/7/events?per_page=100")
            } else {
                format!("/repos/{REPO}/issues/7/comments?since=2026-09-24T10:00:00Z&per_page=100")
            };
            table.insert(format!("GET {path}"), json!(vec![json!({}); 100]));
            // Comments require valid timestamps even on the first page.
            if !events {
                table.insert(
                    format!("GET {path}"),
                    json!(vec![
                        comment(1, "OctoCat", "first", "2026-09-24T11:00:00Z");
                        100
                    ]),
                );
            }
            if invalid {
                table.insert(format!("GET {path}&page=2"), json!({"unexpected": true}));
            }
            let (api, calls) = api(table);
            assert!(poller(api).poll().await.unwrap().is_empty());
            let calls = calls.lock().unwrap();
            assert!(calls.contains(&format!("GET {path}&page=2")));
            assert!(!calls.iter().any(|call| call.starts_with("PATCH")));
        }
    }
}

#[tokio::test]
async fn github_full_pages_are_bounded_and_left_unread() {
    for events in [false, true] {
        let mut table = answers(
            &notification(if events { "assign" } else { "comment" }, None),
            &issue("2026-09-24T09:00:00Z", "old"),
            &json!([]),
            "2026-09-24T10:00:00Z",
        );
        let path = if events {
            format!("/repos/{REPO}/issues/7/events?per_page=100")
        } else {
            format!("/repos/{REPO}/issues/7/comments?since=2026-09-24T10:00:00Z&per_page=100")
        };
        let entries = if events {
            json!(vec![json!({}); 100])
        } else {
            json!(vec![
                comment(1, "OctoCat", "text", "2026-09-24T11:00:00Z");
                100
            ])
        };
        table.insert(format!("GET {path}"), entries.clone());
        for page in 2..=100 {
            table.insert(format!("GET {path}&page={page}"), entries.clone());
        }
        let (api, calls) = api(table);
        assert!(poller(api).poll().await.unwrap().is_empty());
        let calls = calls.lock().unwrap();
        assert!(calls.contains(&format!("GET {path}&page=100")));
        assert!(!calls.contains(&format!("GET {path}&page=101")));
        assert!(!calls.iter().any(|call| call.starts_with("PATCH")));
    }
}

/// Answers notification lists from a sequence, recording the headers on
/// every call and refusing any issue read with a distinct status.
#[tokio::test]
async fn an_unchanged_notification_list_skips_issue_reads() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let api: Api = Arc::new(move |path, init| {
        let headers = init
            .headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}"))
            .collect::<Vec<_>>();
        recorded
            .lock()
            .unwrap()
            .push((init.method.clone(), path.clone(), headers));
        let reply = if path.starts_with("/notifications?") {
            if init
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("If-None-Match"))
            {
                ApiReply {
                    status: 304,
                    body: json!({}),
                    headers: vec![("etag".to_owned(), "\"v1\"".to_owned())],
                }
            } else {
                ApiReply {
                    status: 200,
                    body: json!([notification("mention", Some("2026-09-24T10:00:00Z"))]),
                    headers: vec![
                        ("etag".to_owned(), "\"v1\"".to_owned()),
                        (
                            "last-modified".to_owned(),
                            "Tue, 01 Jan 2026 00:00:00 GMT".to_owned(),
                        ),
                        ("x-poll-interval".to_owned(), "60".to_owned()),
                        ("retry-after".to_owned(), "120".to_owned()),
                    ],
                }
            }
        } else if path == format!("/repos/{REPO}/issues/7") {
            ApiReply {
                status: 200,
                body: issue("2026-09-24T11:00:00Z", &format!("@{BOT} fix the parser")),
                headers: Vec::new(),
            }
        } else if path.starts_with(&format!("/repos/{REPO}/issues/7/comments")) {
            ApiReply {
                status: 200,
                body: json!([]),
                headers: Vec::new(),
            }
        } else {
            ApiReply {
                status: 599,
                body: json!({}),
                headers: Vec::new(),
            }
        };
        Box::pin(async move { reply })
    });

    let mut poller = poller(api);
    let first = poller.poll().await.expect("first poll");
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(poller.etag.as_deref(), Some("\"v1\""));
    assert_eq!(
        poller.last_modified.as_deref(),
        Some("Tue, 01 Jan 2026 00:00:00 GMT")
    );
    assert_eq!(poller.poll_interval, Some(60));
    assert_eq!(poller.retry_after, Some(120));

    let second = poller.poll().await.expect("not modified");
    assert!(second.is_empty(), "a 304 must not deliver anything");
    let calls = seen.lock().unwrap();
    let reads = calls
        .iter()
        .filter(|(method, path, _)| method == "GET" && !path.starts_with("/notifications?"))
        .collect::<Vec<_>>();
    assert_eq!(
        reads.len(),
        2,
        "one issue and one comment read on the first poll only"
    );
    let second_notifications = calls
        .iter()
        .filter(|(_, path, _)| path.starts_with("/notifications?"))
        .nth(1)
        .expect("a second notification request");
    assert_eq!(
        second_notifications.2,
        vec![
            "If-None-Match: \"v1\"",
            "If-Modified-Since: Tue, 01 Jan 2026 00:00:00 GMT",
        ]
    );
}

/// A poll saves the window and validators, and a restarted poller loads them
/// instead of clamping the window forward to its own start.
#[tokio::test]
async fn a_restart_resumes_the_saved_window_and_validators() {
    let saved = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&saved);
    let (api, _calls) = api(BTreeMap::from([(
        "GET /notifications?participating=true&per_page=50".to_owned(),
        json!([]),
    )]));
    let mut first = poller(api);
    first.since = "2026-09-24T11:05:00Z".parse().unwrap();
    first.cursor.since = first.since;
    first
        .floors
        .insert(format!("{REPO}#7"), "2026-09-24T11:30:00Z".parse().unwrap());
    first.etag = Some("\"v4\"".to_owned());
    first.last_modified = Some("Wed, 23 Sep 2026 12:00:00 GMT".to_owned());
    first.save = Arc::new(move |cursor| {
        let sink = Arc::clone(&sink);
        Box::pin(async move { *sink.lock().unwrap() = Some(cursor) })
    });

    first.poll().await.expect("poll");
    let persisted = saved.lock().unwrap().clone().expect("a saved cursor");
    assert_eq!(persisted.since, first.since);
    assert_eq!(persisted.etag.as_deref(), Some("\"v4\""));
    assert_eq!(
        persisted.last_modified.as_deref(),
        Some("Wed, 23 Sep 2026 12:00:00 GMT")
    );
    assert_eq!(persisted.floors, first.floors);

    let restarted = Cursor {
        since: persisted.since,
        floors: persisted.floors.clone(),
        etag: persisted.etag.clone(),
        last_modified: persisted.last_modified.clone(),
        processed: persisted.processed.clone(),
    };
    assert_eq!(
        restarted.since,
        jiff::Timestamp::from_millisecond(1_800_000_000_000 - 15 * 60 * 1000).unwrap(),
        "the window moved up to a little before the poll that read everything"
    );
    assert_eq!(restarted.etag.as_deref(), Some("\"v4\""));
}

/// A comment written while the daemon was down is fetched once and acted on
/// at most once. A second poll fetches it again but emits nothing, because
/// the id is already in the processed set; the floor is left intact.
#[tokio::test]
async fn a_comment_from_the_downtime_window_is_fetched_once_and_acted_on_once() {
    let downtime = notification("comment", None);
    let (api, calls) = api(answers(
        &downtime,
        &issue("2026-09-24T09:00:00Z", "an old issue"),
        &json!([comment(
            42,
            "OctoCat",
            &format!("@{BOT} written while down"),
            "2026-09-24T11:30:00Z"
        )]),
        "2026-09-24T10:00:00Z",
    ));

    let mut poller = poller(api);
    // The clock sits where the window already starts, so the window does
    // not move and the second poll reads the comment again.
    poller.clock = Arc::new(FixedClock(
        "2026-09-24T10:15:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond(),
    ));
    let first = poller.poll().await.expect("first poll");
    assert_eq!(
        first
            .iter()
            .map(|h| h.message.id.as_str())
            .collect::<Vec<_>>(),
        ["github-comment:42"]
    );
    assert!(poller.cursor.processed("github-comment:42"));

    let second = poller.poll().await.expect("second poll");
    assert!(second.is_empty(), "a processed id is not acted on again");
    let calls = calls.lock().unwrap();
    let issue_reads = calls
        .iter()
        .filter(|call| call.contains("/issues/7/comments"))
        .count();
    assert_eq!(issue_reads, 2, "the comment is fetched on both polls");
    assert_eq!(
        calls
            .iter()
            .filter(|call| *call == "PATCH /notifications/threads/900")
            .count(),
        2
    );
}

/// A list whose reads did not all succeed keeps the old validators and the
/// old window, so the next poll is answered the whole list again and reads
/// what failed, rather than being told nothing changed.
#[tokio::test]
async fn a_failed_read_keeps_the_list_and_window_for_the_next_poll() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let api: Api = Arc::new(move |path, init| {
        let conditional = init
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("If-None-Match"));
        recorded.lock().unwrap().push((path.clone(), conditional));
        let reply = if path.starts_with("/notifications?") && conditional {
            ApiReply {
                status: 304,
                body: json!({}),
                headers: Vec::new(),
            }
        } else if path.starts_with("/notifications?") {
            ApiReply {
                status: 200,
                body: json!([notification("mention", None)]),
                headers: vec![("etag".to_owned(), "\"v1\"".to_owned())],
            }
        } else {
            ApiReply {
                status: 500,
                body: json!({ "message": "try later" }),
                headers: Vec::new(),
            }
        };
        Box::pin(async move { reply })
    });
    let mut poller = poller(api);
    let since = poller.since;

    poller.poll().await.expect("the list was read");
    assert_eq!(poller.etag, None);
    assert_eq!(poller.since, since);
    poller.poll().await.expect("the list was read again");

    let calls = seen.lock().unwrap();
    let lists: Vec<bool> = calls
        .iter()
        .filter(|(path, _)| path.starts_with("/notifications?"))
        .map(|(_, conditional)| *conditional)
        .collect();
    assert_eq!(lists, [false, false], "no list was asked for conditionally");
    let issue_reads = calls
        .iter()
        .filter(|(path, _)| *path == format!("/repos/{REPO}/issues/7"))
        .count();
    assert_eq!(issue_reads, 2, "the failed read was tried again");
}

/// A poll that errors is not counted as one that finished.
#[tokio::test]
async fn a_failed_poll_is_not_counted() {
    let (api, _calls) = api(BTreeMap::new());
    let mut poller = poller(api);

    assert!(poller.poll().await.is_err());

    assert_eq!(poller.counters().poll_count, 0);
    assert_eq!(poller.counters().last_poll_at, None);
}

/// A server's timing hint applies to the wait after the answer that carried
/// it, and lapses when the next answer does not repeat it. A `Retry-After`
/// may be a date as well as seconds.
#[tokio::test]
async fn timing_hints_lapse_and_a_retry_after_date_is_read() {
    let call = Arc::new(Mutex::new(0));
    let counted = Arc::clone(&call);
    let api: Api = Arc::new(move |_path, _init| {
        let n = {
            let mut call = counted.lock().unwrap();
            *call += 1;
            *call
        };
        let headers = match n {
            1 => vec![
                ("x-poll-interval".to_owned(), "90".to_owned()),
                ("retry-after".to_owned(), "300".to_owned()),
            ],
            2 => Vec::new(),
            _ => vec![(
                "retry-after".to_owned(),
                "Fri, 15 Jan 2027 08:02:00 GMT".to_owned(),
            )],
        };
        let reply = ApiReply {
            status: if n == 3 { 429 } else { 200 },
            body: json!([]),
            headers,
        };
        Box::pin(async move { reply })
    });
    let mut poller = poller(api);
    poller.clock = Arc::new(FixedClock(
        "2027-01-15T08:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond(),
    ));

    poller.poll().await.expect("first poll");
    assert_eq!(
        (poller.poll_interval, poller.retry_after),
        (Some(90), Some(300))
    );
    poller.poll().await.expect("second poll");
    assert_eq!((poller.poll_interval, poller.retry_after), (None, None));
    assert!(poller.poll().await.is_err());
    assert_eq!(poller.retry_after, Some(120));
}

/// Repeated 304s say "not modified" once. The status lives on the poller,
/// so no line is written on every unchanged poll.
#[tokio::test]
async fn repeated_304s_are_not_logged_more_than_once() {
    let (lines, log) = log();
    let seen = Arc::new(Mutex::new(0));
    let recorded = Arc::clone(&seen);
    let api: Api = Arc::new(move |_path, init| {
        *recorded.lock().unwrap() += 1;
        let modified = init
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("If-None-Match"));
        let reply = if modified {
            ApiReply {
                status: 304,
                body: json!({}),
                headers: vec![("etag".to_owned(), "\"v1\"".to_owned())],
            }
        } else {
            ApiReply {
                status: 200,
                body: json!([]),
                headers: vec![("etag".to_owned(), "\"v1\"".to_owned())],
            }
        };
        Box::pin(async move { reply })
    });
    let mut poller = poller(api);
    poller.log = log;

    for _ in 0..3 {
        assert!(poller.poll().await.expect("poll").is_empty());
    }
    assert_eq!(*seen.lock().unwrap(), 3, "each poll still asks the forge");
    let lines = lines.lock().unwrap();
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("not modified"))
            .count(),
        1,
        "{lines:?}"
    );
}

/// A change after a 304 is logged once, and stays quiet through the polls
/// that follow it.
#[tokio::test]
async fn a_change_after_a_304_is_logged_once() {
    let (lines, log) = log();
    let polls = Arc::new(Mutex::new(0));
    let recorded = Arc::clone(&polls);
    let api: Api = Arc::new(move |_path, init| {
        let count = {
            let mut count = recorded.lock().unwrap();
            *count += 1;
            *count
        };
        let reply = if count == 1 {
            ApiReply {
                status: 304,
                body: json!({}),
                headers: Vec::new(),
            }
        } else {
            assert!(
                init.headers.is_empty(),
                "the change is fetched with validators"
            );
            ApiReply {
                status: 200,
                body: json!([]),
                headers: Vec::new(),
            }
        };
        Box::pin(async move { reply })
    });
    let mut poller = poller(api);
    poller.log = log;

    for _ in 0..3 {
        assert!(poller.poll().await.expect("poll").is_empty());
    }
    assert_eq!(
        poller.last_status,
        Some(super::PollStatus::Changed),
        "the last state is recorded"
    );
    let lines = lines.lock().unwrap();
    assert_eq!(
        lines.iter().filter(|line| line.contains("changed")).count(),
        1,
        "{lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("not modified"))
            .count(),
        1,
        "{lines:?}"
    );
}

/// Two changed polls and one 304 leave the counts and last state on the
/// poller, with the time taken from the injected clock.
#[tokio::test]
async fn poll_counters_record_every_completed_poll() {
    let seen = Arc::new(Mutex::new(0));
    let recorded = Arc::clone(&seen);
    let api: Api = Arc::new(move |_path, _init| {
        let call = {
            let mut call = recorded.lock().unwrap();
            *call += 1;
            *call
        };
        let reply = if call == 3 {
            ApiReply {
                status: 304,
                body: json!({}),
                headers: Vec::new(),
            }
        } else {
            ApiReply {
                status: 200,
                body: json!([]),
                headers: Vec::new(),
            }
        };
        Box::pin(async move { reply })
    });
    let mut poller = poller(api);

    assert_eq!(
        poller.counters(),
        super::PollCounters {
            last_poll_at: None,
            last_status: None,
            poll_count: 0,
            not_modified_count: 0,
        }
    );

    poller.poll().await.expect("first poll");
    let first = poller.counters();
    assert_eq!(first.poll_count, 1);
    assert_eq!(first.not_modified_count, 0);
    assert_eq!(first.last_status, Some(super::PollStatus::Changed));
    assert_eq!(first.last_poll_at, Some(1_800_000_000_000));

    poller.poll().await.expect("second poll");
    let second = poller.counters();
    assert_eq!(second.poll_count, 2);
    assert_eq!(second.not_modified_count, 0);
    assert_eq!(second.last_status, Some(super::PollStatus::Changed));
    assert_eq!(second.last_poll_at, Some(1_800_000_000_000));

    poller.poll().await.expect("unchanged poll");
    let third = poller.counters();
    assert_eq!(third.poll_count, 3);
    assert_eq!(third.not_modified_count, 1);
    assert_eq!(third.last_status, Some(super::PollStatus::NotModified));
    assert_eq!(third.last_poll_at, Some(1_800_000_000_000));
    assert_eq!(*seen.lock().unwrap(), 3);
}

/// A poll that captured a server interval above the base waits for that
/// interval, with the jitter applied around it.
#[tokio::test]
async fn a_larger_server_interval_sets_the_poll_delay() {
    let mut poller = poller(api(BTreeMap::new()).0);
    poller.poll_interval = Some(120);
    poller.retry_after = None;
    let delay = poller.poll_delay();
    assert!(delay.wait.as_secs() >= 108 && delay.wait.as_secs() <= 132);
}

/// A server interval below the base cannot make the daemon poll faster, and
/// one above the cap cannot stop it from polling.
#[tokio::test]
async fn the_delay_floors_and_caps_the_server_interval() {
    let mut poller = poller(api(BTreeMap::new()).0);
    poller.poll_interval = Some(5);
    poller.random = Arc::new(Seed(0));
    assert_eq!(poller.poll_delay().wait.as_millis(), 54_000);

    poller.poll_interval = Some(60_000);
    poller.random = Arc::new(Seed(u64::MAX));
    assert_eq!(poller.poll_delay().wait.as_millis(), 300_000);
}

/// Two daemons that start together but draw different jitter seeds do not
/// come back to poll in the same second.
#[tokio::test]
async fn two_seeds_started_together_poll_in_different_seconds() {
    let mut first = poller(api(BTreeMap::new()).0);
    let mut second = poller(api(BTreeMap::new()).0);
    first.poll_interval = Some(60);
    second.poll_interval = Some(60);
    first.random = Arc::new(Seed(0x1111_1111_1111_1111));
    second.random = Arc::new(Seed(0x8888_8888_8888_8888));

    let one = first.poll_delay();
    let two = second.poll_delay();
    assert_eq!(one.at_ms / 1_000, 1_800_000_054);
    assert_eq!(two.at_ms / 1_000, 1_800_000_060);
    assert_ne!(one.at_ms / 1_000, two.at_ms / 1_000);
}
