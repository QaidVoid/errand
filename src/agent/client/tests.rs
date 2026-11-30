//! Tests for the agent client over ACP frames.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::watch;

use super::{AgentClient, AgentHandlers, AgentProcess, AnswerOutcome, without_inline_images};
use crate::agent::protocol::DialogRequest;
use crate::agent::protocol::ProducedMedia;
use crate::agent::protocol::Usage;
use crate::log::{LogFields, Logger};

/// A process a test writes frames into, standing in for the agent.
struct Fake {
    exit: watch::Receiver<Option<i32>>,
    queue: Mutex<VecDeque<u8>>,
    written: Mutex<Vec<String>>,
    closed: Mutex<bool>,
}

fn fake_process() -> (Arc<Fake>, FakeControls) {
    let (exit_sender, exit_receiver) = watch::channel(None);
    let fake = Arc::new(Fake {
        queue: Mutex::new(VecDeque::new()),
        written: Mutex::new(Vec::new()),
        closed: Mutex::new(false),
        exit: exit_receiver,
    });
    let controls = FakeControls {
        fake: Arc::clone(&fake),
        sender: Mutex::new(Some(exit_sender)),
    };
    (fake, controls)
}

struct FakeControls {
    fake: Arc<Fake>,
    sender: Mutex<Option<watch::Sender<Option<i32>>>>,
}

impl FakeControls {
    fn send(&self, record: &Value) {
        self.chunk(&format!("{record}\n"));
    }

    /// Bytes exactly as given, so a test can send something malformed.
    fn chunk(&self, text: &str) {
        self.fake.queue.lock().unwrap().extend(text.bytes());
    }

    fn written(&self) -> Vec<String> {
        self.fake.written.lock().unwrap().clone()
    }

    fn close(&self, code: i32) {
        *self.fake.closed.lock().unwrap() = true;
        self.fake.queue.lock().unwrap().clear();
        if let Some(sender) = self.sender.lock().unwrap().take() {
            let _ = sender.send(Some(code));
        }
    }
}

impl AgentProcess for Fake {
    fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.written
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(bytes).trim().to_owned());
        Ok(())
    }

    fn read_stdout<'a>(
        &'a self,
        buf: &'a mut [u8],
    ) -> Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send + 'a>> {
        Box::pin(async move {
            // An open stream with nothing buffered stays pending until a push
            // or the close, which is what a live agent's stdout does.
            loop {
                {
                    let mut queue = self.queue.lock().unwrap();
                    let count = queue.len().min(buf.len());
                    if count > 0 {
                        for (index, byte) in queue.drain(..count).enumerate() {
                            buf[index] = byte;
                        }
                        return Ok(count);
                    }
                    if *self.closed.lock().unwrap() {
                        return Ok(0);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
    }

    fn read_stderr<'a>(
        &'a self,
        _buf: &'a mut [u8],
    ) -> Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send + 'a>> {
        Box::pin(async { Ok(0) })
    }

    fn exited(&self) -> Pin<Box<dyn Future<Output = Option<i32>> + Send>> {
        let mut receiver = self.exit.clone();
        Box::pin(async move {
            let _ = receiver.changed().await;
            *receiver.borrow()
        })
    }
}

struct TestSetup {
    agent: AgentClient,
    controls: FakeControls,
    done: tokio::task::JoinHandle<()>,
}

fn client(handlers: AgentHandlers, dialog_timeout_ms: u64) -> TestSetup {
    let (fake, controls) = fake_process();
    let agent = AgentClient::new(
        fake,
        handlers,
        silent(),
        dialog_timeout_ms,
        None,
        "/workspace",
    );
    let run_client = agent.clone();
    let done = tokio::spawn(async move { run_client.run().await });
    TestSetup {
        agent,
        controls,
        done,
    }
}

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

/// Waits until everything the test set going has run.
///
/// These tests run on a paused clock, which moves only once no task has
/// anything left to do, blocking work included. So this sleep ends when the
/// work has finished, however slow the host, rather than after a guess at how
/// long that takes.
async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
}

impl TestSetup {
    async fn finish(self) {
        self.controls.close(0);
        let _ = self.done.await;
    }

    /// Runs the handshake so a turn can be sent on this client.
    async fn ready(&self) {
        handshake(self).await;
    }
}

/// Drives the handshake: initialize answered, session opened.
async fn handshake(setup: &TestSetup) {
    let asking = setup.agent.clone();
    let ready = tokio::spawn(async move { asking.wait_until_ready(1_000).await });
    settle().await;
    let first: Value =
        serde_json::from_str(&setup.controls.written()[0]).expect("the handshake first");
    assert_eq!(first["method"], "initialize");
    setup.controls.send(&json!({
        "jsonrpc": "2.0",
        "id": first["id"],
        "result": {
            "protocolVersion": 1,
            "agentInfo": { "name": "kage", "version": "0.7.0 (60a9279)" },
        },
    }));
    settle().await;
    let second: Value =
        serde_json::from_str(&setup.controls.written()[1]).expect("the handshake second");
    assert_eq!(second["method"], "session/new");
    assert_eq!(second["params"]["cwd"], "/workspace");
    setup
        .controls
        .send(&json!({ "jsonrpc": "2.0", "id": second["id"], "result": { "sessionId": "s-1" } }));
    ready.await.expect("driven").expect("ready");
    settle().await;
}

/// One turn notification, as the agent streams it.
fn update(update: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": "s-1", "update": update },
    })
}

fn turn_start() -> Value {
    update(&json!({ "sessionUpdate": "_kage/turn", "phase": "start" }))
}

fn turn_end() -> Value {
    update(&json!({ "sessionUpdate": "_kage/turn", "phase": "end" }))
}

/// The agent's answer to a prompt, which is what ends the turn.
fn prompt_answer(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "stopReason": "end_turn" },
    })
}

fn text_chunk(text: &str) -> Value {
    update(&json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "text", "text": text },
    }))
}

/// The last frame the client wrote matching `method`.
fn last_written(controls: &FakeControls, method: &str) -> Value {
    controls
        .written()
        .iter()
        .rev()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON"))
        .find(|frame| frame.get("method").and_then(Value::as_str) == Some(method))
        .unwrap_or_else(|| panic!("a {method} frame"))
}

#[tokio::test(start_paused = true)]
async fn readiness_is_the_handshake_answering_and_it_opens_the_session() {
    let setup = client(AgentHandlers::default(), 300_000);
    handshake(&setup).await;

    assert_eq!(setup.agent.state(), super::AgentState::Ready);
    assert_eq!(
        setup.agent.agent_version().as_deref(),
        Some("0.7.0 (60a9279)")
    );
    assert!(setup.agent.prompt("hello", None, None));
    settle().await;
    let sent = last_written(&setup.controls, "session/prompt");
    assert_eq!(sent["params"]["sessionId"], "s-1");
    assert_eq!(sent["params"]["prompt"][0]["text"], "hello");

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_handshake_the_agent_refuses_is_not_readiness() {
    let setup = client(AgentHandlers::default(), 300_000);
    let asking = setup.agent.clone();
    let ready = tokio::spawn(async move { asking.wait_until_ready(1_000).await });
    settle().await;
    let first: Value =
        serde_json::from_str(&setup.controls.written()[0]).expect("the handshake first");
    setup
        .controls
        .send(&json!({ "jsonrpc": "2.0", "id": first["id"], "result": { "protocolVersion": 1 } }));
    settle().await;
    let second: Value =
        serde_json::from_str(&setup.controls.written()[1]).expect("the handshake second");
    setup.controls.send(&json!({
        "jsonrpc": "2.0", "id": second["id"],
        "error": { "code": -32602, "message": "unknown session" },
    }));
    let error = ready.await.expect("driven").expect_err("refused");
    assert!(error.contains("unknown session"), "{error}");
    assert_eq!(setup.agent.state(), super::AgentState::Starting);

    setup.finish().await;
}

/// Only a fresh `session/new` must name the session it opened. A resume
/// keeps the id it was asked to reopen; a fresh open naming none opened
/// nothing, and readiness must not be claimed over it.
#[tokio::test(start_paused = true)]
async fn a_fresh_session_without_an_id_is_no_session() {
    let setup = client(AgentHandlers::default(), 300_000);
    let asking = setup.agent.clone();
    let ready = tokio::spawn(async move { asking.wait_until_ready(1_000).await });
    settle().await;
    let first: Value =
        serde_json::from_str(&setup.controls.written()[0]).expect("the handshake first");
    setup
        .controls
        .send(&json!({ "jsonrpc": "2.0", "id": first["id"], "result": { "protocolVersion": 1 } }));
    settle().await;
    let second: Value =
        serde_json::from_str(&setup.controls.written()[1]).expect("the handshake second");
    setup
        .controls
        .send(&json!({ "jsonrpc": "2.0", "id": second["id"], "result": {} }));
    let error = ready.await.expect("driven").expect_err("no session");
    assert!(error.contains("opened no session"), "{error}");
    assert_eq!(setup.agent.agent_session_id(), None);

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_revived_session_reopens_the_recording_and_falls_back_to_fresh() {
    let setup = client(AgentHandlers::default(), 300_000);
    let asking = setup.agent.clone();
    let ready = tokio::spawn(async move { asking.resume_until_ready("s-old", 1_000).await });
    settle().await;
    let first: Value =
        serde_json::from_str(&setup.controls.written()[0]).expect("the handshake first");
    setup
        .controls
        .send(&json!({ "jsonrpc": "2.0", "id": first["id"], "result": { "protocolVersion": 1 } }));
    settle().await;
    let second: Value =
        serde_json::from_str(&setup.controls.written()[1]).expect("the handshake second");
    assert_eq!(second["method"], "session/resume");
    // The ACP resume answer carries config options alone: the session id is
    // the one the client asked to reopen.
    setup
        .controls
        .send(&json!({ "jsonrpc": "2.0", "id": second["id"], "result": {} }));
    ready.await.expect("driven").expect("resumed");
    assert_eq!(setup.agent.agent_session_id(), Some("s-old".to_owned()));
    setup.finish().await;

    let setup = client(AgentHandlers::default(), 300_000);
    let asking = setup.agent.clone();
    let ready = tokio::spawn(async move { asking.resume_until_ready("s-gone", 1_000).await });
    settle().await;
    let first: Value =
        serde_json::from_str(&setup.controls.written()[0]).expect("the handshake first");
    setup
        .controls
        .send(&json!({ "jsonrpc": "2.0", "id": first["id"], "result": { "protocolVersion": 1 } }));
    settle().await;
    let second: Value =
        serde_json::from_str(&setup.controls.written()[1]).expect("the handshake second");
    setup.controls.send(&json!({
        "jsonrpc": "2.0", "id": second["id"],
        "error": { "code": -32602, "message": "unknown session s-gone" },
    }));
    settle().await;
    let third: Value = serde_json::from_str(&setup.controls.written()[2]).expect("the fallback");
    assert_eq!(third["method"], "session/new");
    setup
        .controls
        .send(&json!({ "jsonrpc": "2.0", "id": third["id"], "result": { "sessionId": "s-2" } }));
    ready.await.expect("driven").expect("fresh");
    assert_eq!(setup.agent.agent_session_id(), Some("s-2".to_owned()));
    setup.finish().await;
}

/// The agent opens and closes an iteration per step of one prompt, so an
/// iteration end is not the end of the turn. The prompt's answer is, and it
/// is what settles.
#[tokio::test(start_paused = true)]
async fn a_turn_settles_when_the_prompt_is_answered_not_when_an_iteration_ends() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let start_seen = Arc::clone(&seen);
    let settled_seen = Arc::clone(&seen);
    let setup = client(
        AgentHandlers {
            on_turn_start: Some(Box::new(move |()| {
                start_seen.lock().unwrap().push("start".to_owned());
            })),
            on_turn_settled: Some(Box::new(move |(produced, _): (bool, Option<String>)| {
                settled_seen
                    .lock()
                    .unwrap()
                    .push(format!("settled:{produced}"));
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );
    setup.ready().await;

    assert!(setup.agent.prompt("do it", None, None));
    settle().await;
    let prompt_id = last_written(&setup.controls, "session/prompt")["id"]
        .as_u64()
        .expect("the prompt carries an id");
    setup.controls.send(&turn_start());
    settle().await;
    assert!(setup.agent.is_working());

    // The first iteration ends with a tool call pending. The turn is not
    // over: the tool has not run yet.
    setup.controls.send(&text_chunk("working"));
    setup.controls.send(&turn_end());
    settle().await;
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["start".to_owned()],
        "an iteration end must not settle the turn"
    );
    assert!(setup.agent.is_working());

    // The second iteration ends with nothing left to run, and the prompt is
    // answered. That is the end of the turn.
    setup.controls.send(&turn_start());
    setup.controls.send(&prompt_answer(prompt_id));
    settle().await;

    assert_eq!(setup.agent.state(), super::AgentState::Ready);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "start".to_owned(),
            "start".to_owned(),
            "settled:true".to_owned()
        ]
    );
    setup.finish().await;
}

fn run_start() -> Value {
    update(&json!({ "sessionUpdate": "_kage/run", "phase": "start" }))
}

fn run_end(end: &Value) -> Value {
    let mut body = json!({ "sessionUpdate": "_kage/run", "phase": "end" });
    for (key, value) in end.as_object().expect("an object") {
        body[key] = value.clone();
    }
    update(&body)
}

/// Handlers that write down each turn the client opens on its own and each
/// one that settles, with why it failed.
fn run_handlers(seen: &Arc<Mutex<Vec<String>>>) -> AgentHandlers {
    let woke = Arc::clone(seen);
    let settled = Arc::clone(seen);
    AgentHandlers {
        on_unprompted_turn: Some(Box::new(move |()| {
            woke.lock().unwrap().push("woke".to_owned());
        })),
        on_turn_settled: Some(Box::new(
            move |(produced, failure): (bool, Option<String>)| {
                settled.lock().unwrap().push(format!(
                    "settled:{produced}:{}",
                    failure.unwrap_or_default()
                ));
            },
        )),
        ..AgentHandlers::default()
    }
}

/// A run the agent began by itself, to read a background agent's result,
/// has no prompt answer to settle it, so its own end does.
#[tokio::test(start_paused = true)]
async fn a_run_nobody_prompted_opens_a_turn_and_its_end_settles_it() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let setup = client(run_handlers(&seen), 300_000);
    setup.ready().await;

    setup.controls.send(&run_start());
    settle().await;
    assert!(setup.agent.is_working());
    setup
        .controls
        .send(&text_chunk("the agent listed the files"));
    setup
        .controls
        .send(&run_end(&json!({ "stopReason": "end_turn" })));
    settle().await;

    assert_eq!(setup.agent.state(), super::AgentState::Ready);
    assert_eq!(*seen.lock().unwrap(), ["woke", "settled:true:"]);
    setup.finish().await;
}

/// A prompted run reports its start and end as well, and the prompt's answer
/// is what settles it, once.
#[tokio::test(start_paused = true)]
async fn a_prompted_run_is_settled_by_its_answer_alone() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let setup = client(run_handlers(&seen), 300_000);
    setup.ready().await;

    assert!(setup.agent.prompt("do it", None, None));
    settle().await;
    let prompt_id = last_written(&setup.controls, "session/prompt")["id"]
        .as_u64()
        .expect("the prompt carries an id");
    setup.controls.send(&run_start());
    setup.controls.send(&text_chunk("done it"));
    setup
        .controls
        .send(&run_end(&json!({ "stopReason": "end_turn" })));
    settle().await;
    assert!(setup.agent.is_working(), "the answer has not come yet");
    setup.controls.send(&prompt_answer(prompt_id));
    settle().await;

    assert_eq!(*seen.lock().unwrap(), ["settled:true:"]);
    setup.finish().await;
}

/// A run nobody prompted that fails says why, as a failed prompt would.
#[tokio::test(start_paused = true)]
async fn a_failed_unprompted_run_settles_with_its_error() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let setup = client(run_handlers(&seen), 300_000);
    setup.ready().await;

    setup.controls.send(&run_start());
    setup
        .controls
        .send(&run_end(&json!({ "error": "provider down" })));
    settle().await;

    assert_eq!(
        *seen.lock().unwrap(),
        ["woke", "settled:false:the run failed: provider down"]
    );
    setup.finish().await;
}

/// The caller has to release what it was holding for a turn that will never
/// settle, so it is told whether one was running.
#[tokio::test(start_paused = true)]
async fn an_exit_during_a_turn_says_so_and_an_idle_exit_does_not() {
    let during: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));

    let first_during = Arc::clone(&during);
    let first = client(
        AgentHandlers {
            on_exit: Some(Box::new(move |(_, during_turn): (i64, bool)| {
                first_during.lock().unwrap().push(during_turn);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );
    first.ready().await;
    assert!(first.agent.prompt("do it", None, None));
    settle().await;
    first.controls.close(1);
    let _ = first.done.await;

    let second_during = Arc::clone(&during);
    let second = client(
        AgentHandlers {
            on_exit: Some(Box::new(move |(_, during_turn): (i64, bool)| {
                second_during.lock().unwrap().push(during_turn);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );
    second.controls.close(0);
    let _ = second.done.await;

    assert_eq!(*during.lock().unwrap(), vec![true, false]);
}

#[tokio::test(start_paused = true)]
async fn the_exit_is_reported_once_with_the_code() {
    let codes: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
    let exit_codes = Arc::clone(&codes);
    let setup = client(
        AgentHandlers {
            on_exit: Some(Box::new(move |(code, _): (i64, bool)| {
                exit_codes.lock().unwrap().push(code);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.close(3);
    let _ = setup.done.await;

    assert_eq!(*codes.lock().unwrap(), vec![3]);
}

#[tokio::test(start_paused = true)]
async fn commands_are_dropped_once_the_agent_has_ended() {
    let setup = client(AgentHandlers::default(), 300_000);
    setup.controls.close(0);
    let _ = setup.done.await;

    assert!(!setup.agent.prompt("anything", None, None));
    assert!(!setup.agent.is_alive());
}

/// A handshake that fails because the process is already gone reports the
/// exit, not a refusal to listen. The two read the same to whoever is
/// starting a session, and only one of them says what happened.
#[tokio::test(start_paused = true)]
async fn a_handshake_after_an_exit_reports_the_exit_rather_than_a_refusal() {
    let setup = client(AgentHandlers::default(), 300_000);
    settle().await;
    setup.controls.close(1);
    let _ = setup.done.await;

    let error = setup
        .agent
        .wait_until_ready(300_000)
        .await
        .expect_err("the process is gone");
    assert!(error.contains("exited with code 1"), "{error}");
    assert!(!error.contains("not accepting commands"), "{error}");
}

/// The exit report names what the process last printed, which is the only
/// part that separates the ways an agent fails to start.
#[test]
fn an_exit_report_carries_the_last_thing_the_agent_printed() {
    assert_eq!(
        super::describe_exit(1, "kage: rpc: no provider credentials found"),
        "the agent exited with code 1: kage: rpc: no provider credentials found"
    );
    assert_eq!(
        super::describe_exit(1, "a warning\nthe real reason\n"),
        "the agent exited with code 1: the real reason"
    );
    assert_eq!(
        super::describe_exit(137, ""),
        "the agent exited with code 137 and said nothing about why"
    );
}

/// Under bailey the launcher's closing line is passed over for the agent's
/// own reason, and kept only when the launcher said everything there is.
#[test]
fn an_exit_report_names_the_agent_rather_than_its_launcher() {
    assert_eq!(
        super::describe_exit(
            1,
            "bailey: created private home\nkage: no provider credentials found\n\
             bailey: enforced: landlock, seccomp\nbailey: target exited with 1\n"
        ),
        "the agent exited with code 1: kage: no provider credentials found"
    );
    assert_eq!(
        super::describe_exit(
            1,
            "bailey: not applying the policy\nbailey: target exited with 1"
        ),
        "the agent exited with code 1: bailey: target exited with 1"
    );
}

#[tokio::test(start_paused = true)]
async fn prompts_before_readiness_are_dropped_for_want_of_a_session() {
    let setup = client(AgentHandlers::default(), 300_000);

    assert!(!setup.agent.prompt("too early", None, None));
    assert!(setup.controls.written().is_empty());

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn steering_sends_the_prompt_with_delivery_steer() {
    let setup = client(AgentHandlers::default(), 300_000);
    handshake(&setup).await;

    assert!(setup.agent.steer("that way", None));
    settle().await;
    let sent = last_written(&setup.controls, "session/prompt");
    assert_eq!(sent["params"]["delivery"], "steer");
    assert_eq!(sent["params"]["prompt"][0]["text"], "that way");

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn abort_sends_cancel_and_is_true_with_nothing_to_stop() {
    let setup = client(AgentHandlers::default(), 300_000);
    assert!(setup.agent.abort());

    handshake(&setup).await;
    assert!(setup.agent.abort());
    settle().await;
    let sent = last_written(&setup.controls, "session/cancel");
    assert_eq!(sent["params"]["sessionId"], "s-1");

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn switching_models_sends_the_qualified_id_and_refusals_fail() {
    let setup = client(AgentHandlers::default(), 300_000);
    handshake(&setup).await;

    let switching = setup.agent.clone();
    let switched = tokio::spawn(async move { switching.set_model("mock", "other", 1_000).await });
    settle().await;
    let sent = last_written(&setup.controls, "session/set_config_option");
    assert_eq!(sent["params"]["configId"], "model");
    assert_eq!(sent["params"]["value"], "mock/other");
    setup.controls.send(&json!({
        "jsonrpc": "2.0", "id": sent["id"], "result": {},
    }));
    switched.await.expect("driven").expect("switched");

    let refusing = setup.agent.clone();
    let refused = tokio::spawn(async move { refusing.set_model("mock", "missing", 1_000).await });
    settle().await;
    let denied = last_written(&setup.controls, "session/set_config_option");
    setup.controls.send(&json!({
        "jsonrpc": "2.0", "id": denied["id"],
        "error": { "code": -32602, "message": "unknown model mock/missing" },
    }));
    let error = refused.await.expect("driven").expect_err("refused");
    assert!(error.contains("unknown model"), "{error}");

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn compacting_reports_the_counts_from_the_compaction_update() {
    let setup = client(AgentHandlers::default(), 300_000);
    handshake(&setup).await;

    let compacting = setup.agent.clone();
    let compacted = tokio::spawn(async move { compacting.compact(1_000).await });
    settle().await;
    let sent = last_written(&setup.controls, "_kage/session/compact");
    setup.controls.send(&update(&json!({
        "sessionUpdate": "_kage/compaction",
        "kept": 2, "before": 9000, "after": 3000,
    })));
    setup
        .controls
        .send(&json!({ "jsonrpc": "2.0", "id": sent["id"], "result": {} }));
    let answer = compacted.await.expect("driven").expect("compacted");
    assert_eq!(answer["data"]["tokensBefore"], 9000.0);
    assert_eq!(answer["data"]["estimatedTokensAfter"], 3000.0);

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn text_fragments_are_reported_as_one_message_when_the_span_ends() {
    let said: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let text_seen = Arc::clone(&said);
    let setup = client(
        AgentHandlers {
            on_assistant_text: Some(Box::new(move |text: String| {
                text_seen.lock().unwrap().push(text);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.send(&text_chunk("the "));
    setup.controls.send(&text_chunk("answer"));
    setup.controls.send(&update(&json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "image", "data": "aGk=", "mimeType": "image/png" },
    })));
    // The span is still open here: nothing has ended it.
    assert!(said.lock().unwrap().is_empty());
    setup.controls.send(&turn_end());
    settle().await;

    assert_eq!(*said.lock().unwrap(), vec!["the answer".to_owned()]);
    setup.finish().await;
}

/// A long answer is reported a paragraph at a time as it streams, so a
/// thread can show it growing, but a blank line inside a code fence is not
/// a paragraph break and the fence arrives whole.
#[tokio::test(start_paused = true)]
async fn settled_paragraphs_are_reported_before_the_span_ends_but_a_fence_is_kept_whole() {
    let said: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let text_seen = Arc::clone(&said);
    let setup = client(
        AgentHandlers {
            on_assistant_text: Some(Box::new(move |text: String| {
                text_seen.lock().unwrap().push(text);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup
        .controls
        .send(&text_chunk("First paragraph.\n\nSecond"));
    settle().await;
    assert_eq!(
        *said.lock().unwrap(),
        vec!["First paragraph.\n\n".to_owned()]
    );

    setup
        .controls
        .send(&text_chunk(" one.\n```\nlet a = 1;\n\nlet b = 2;\n"));
    settle().await;
    assert_eq!(said.lock().unwrap().len(), 1, "the fence is still open");

    setup.controls.send(&text_chunk("```\n\nDone."));
    setup.controls.send(&turn_end());
    settle().await;
    assert_eq!(
        *said.lock().unwrap(),
        vec![
            "First paragraph.\n\n".to_owned(),
            "Second one.\n```\nlet a = 1;\n\nlet b = 2;\n```\n\n".to_owned(),
            "Done.".to_owned(),
        ]
    );
    setup.finish().await;
}

/// A paragraph that goes on without a break is reported up to its last space
/// once it has been held a while, so a long answer still grows as it is
/// written. An open code fence is held until it closes.
#[tokio::test(start_paused = true)]
async fn a_long_paragraph_is_reported_at_its_last_space_once_held_a_while() {
    let said: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let text_seen = Arc::clone(&said);
    let setup = client(
        AgentHandlers {
            on_assistant_text: Some(Box::new(move |text: String| {
                text_seen.lock().unwrap().push(text);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.send(&text_chunk("The parser now reads"));
    settle().await;
    assert!(said.lock().unwrap().is_empty(), "not held long enough yet");

    tokio::time::advance(std::time::Duration::from_secs(3)).await;
    setup.controls.send(&text_chunk(" empty inp"));
    settle().await;
    assert_eq!(
        *said.lock().unwrap(),
        vec!["The parser now reads empty ".to_owned()]
    );

    setup.controls.send(&text_chunk("ut.\n```\nlet a = 1;"));
    tokio::time::advance(std::time::Duration::from_secs(3)).await;
    setup.controls.send(&text_chunk(" let b = 2;"));
    settle().await;
    assert_eq!(said.lock().unwrap().len(), 1, "the fence is still open");

    setup.controls.send(&turn_end());
    settle().await;
    assert_eq!(
        said.lock().unwrap().concat(),
        "The parser now reads empty input.\n```\nlet a = 1; let b = 2;"
    );
    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_whitespace_only_fragment_is_kept_between_words() {
    let said: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let text_seen = Arc::clone(&said);
    let setup = client(
        AgentHandlers {
            on_assistant_text: Some(Box::new(move |text: String| {
                text_seen.lock().unwrap().push(text);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.send(&text_chunk("created, public,"));
    setup.controls.send(&text_chunk(" "));
    setup.controls.send(&text_chunk("0BSD."));
    setup.controls.send(&text_chunk("\n"));
    setup
        .controls
        .send(&text_chunk("Reframed around the problem."));
    setup.controls.send(&turn_end());
    settle().await;

    assert_eq!(
        *said.lock().unwrap(),
        vec!["created, public, 0BSD.\nReframed around the problem.".to_owned()]
    );
    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn thinking_is_reported_once_a_turn_and_each_span_of_thought_as_it_ends() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let thinking_seen = Arc::clone(&seen);
    let thought_seen = Arc::clone(&seen);
    let setup = client(
        AgentHandlers {
            on_thinking: Some(Box::new(move |()| {
                thinking_seen.lock().unwrap().push("thinking".to_owned());
            })),
            on_thought: Some(Box::new(move |text| {
                thought_seen.lock().unwrap().push(format!("thought:{text}"));
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.send(&turn_start());
    setup.controls.send(&update(&json!({
        "sessionUpdate": "agent_thought_chunk",
        "content": { "type": "text", "text": "weighed it" },
    })));
    setup.controls.send(&update(&json!({
        "sessionUpdate": "agent_thought_chunk",
        "content": { "type": "text", "text": "then this" },
    })));
    setup.controls.send(&turn_end());
    settle().await;

    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "thinking".to_owned(),
            "thought:weighed itthen this".to_owned()
        ]
    );
    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn interleaved_thought_and_text_are_reported_in_the_order_said() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let thought_seen = Arc::clone(&seen);
    let text_seen = Arc::clone(&seen);
    let setup = client(
        AgentHandlers {
            on_thought: Some(Box::new(move |text| {
                thought_seen.lock().unwrap().push(format!("thought:{text}"));
            })),
            on_assistant_text: Some(Box::new(move |text| {
                text_seen.lock().unwrap().push(format!("text:{text}"));
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    let thought = |text: &str| {
        update(&json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": text },
        }))
    };
    for frame in [
        text_chunk("because"),
        thought("the reason"),
        text_chunk(" so"),
        thought(" more"),
    ] {
        setup.controls.send(&frame);
    }
    setup.controls.send(&turn_end());
    settle().await;

    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "text:because".to_owned(),
            "thought:the reason".to_owned(),
            "text: so".to_owned(),
            "thought: more".to_owned(),
        ]
    );
    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn tool_calls_report_their_target_and_whether_they_failed() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let start_seen = Arc::clone(&seen);
    let end_seen = Arc::clone(&seen);
    let setup = client(
        AgentHandlers {
            on_tool_start: Some(Box::new(
                move |(id, name, target): (String, String, Option<String>)| {
                    start_seen
                        .lock()
                        .unwrap()
                        .push(format!("start:{id}:{name}:{}", target.unwrap_or_default()));
                },
            )),
            on_tool_end: Some(Box::new(
                move |(id, _name, failed, output, images): (
                    String,
                    String,
                    bool,
                    String,
                    Vec<ProducedMedia>,
                )| {
                    end_seen
                        .lock()
                        .unwrap()
                        .push(format!("end:{id}:{failed}:{output}:{}", images.len()));
                },
            )),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.send(&update(&json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "t1", "title": "bash",
        "rawInput": {},
    })));
    setup.controls.send(&update(&json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "t1", "status": "in_progress",
        "rawInput": { "command": "ls -la" },
    })));
    setup.controls.send(&update(&json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "t1", "status": "failed",
        "content": [{ "type": "text", "text": "no such file" }],
    })));
    settle().await;

    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "start:t1:bash:ls -la".to_owned(),
            "end:t1:true:no such file:0".to_owned(),
        ]
    );
    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn media_reaches_the_tool_end_and_agent_media_handlers() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (end_seen, reply_seen) = (Arc::clone(&seen), Arc::clone(&seen));
    let setup = client(
        AgentHandlers {
            on_tool_end: Some(Box::new(
                move |(_, _, _, _, media): (String, String, bool, String, Vec<ProducedMedia>)| {
                    for item in media {
                        end_seen
                            .lock()
                            .unwrap()
                            .push(format!("tool:{}", item.bytes.len()));
                    }
                },
            )),
            on_agent_media: Some(Box::new(move |media: ProducedMedia| {
                reply_seen
                    .lock()
                    .unwrap()
                    .push(format!("reply:{}", media.bytes.len()));
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );
    setup.controls.send(&update(&json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "t2", "status": "completed",
        "content": [
            { "type": "content", "content": { "type": "text", "text": "Generated an image" } },
            { "type": "content", "content": {
                "type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png",
            } },
        ],
    })));
    setup.controls.send(&update(&json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" },
    })));
    settle().await;

    assert_eq!(*seen.lock().unwrap(), ["tool:8", "reply:5"]);
    setup.finish().await;
}

#[test]
fn a_long_inline_image_is_replaced_by_its_size() {
    let payload = "A".repeat(2_000_000);
    let text = format!("Here it is:\n![image](data:image/png;base64,{payload})\nDone.");
    let folded = without_inline_images(&text);
    assert_eq!(
        folded,
        "Here it is:\n![image]([inline image omitted: 1500 kB])\nDone."
    );

    let icon = format!("tiny data:image/svg+xml;base64,{} icon", "B".repeat(100));
    assert_eq!(without_inline_images(&icon), icon);
    let unrelated = "data:image/png is a scheme, and data:text/plain;base64,QQ== is not an image";
    assert_eq!(without_inline_images(unrelated), unrelated);
    let two = format!("a data:image/jpeg;base64,{payload} b data:image/webp;base64,{payload}");
    assert_eq!(
        without_inline_images(&two),
        "a [inline image omitted: 1500 kB] b [inline image omitted: 1500 kB]"
    );
}

#[tokio::test(start_paused = true)]
async fn usage_is_reported_from_the_update_and_sizes_the_window() {
    let seen: Arc<Mutex<Vec<Usage>>> = Arc::new(Mutex::new(Vec::new()));
    let usage_seen = Arc::clone(&seen);
    let setup = client(
        AgentHandlers {
            on_usage: Some(Box::new(move |usage: Usage| {
                usage_seen.lock().unwrap().push(usage);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.send(&update(&json!({
        "sessionUpdate": "usage_update",
        "used": 900, "size": 200_000, "cost": { "amount": 0.02 },
    })));
    settle().await;

    assert_eq!(setup.agent.context_window(), Some(200_000.0));
    assert_eq!(seen.lock().unwrap().len(), 1);

    setup.finish().await;
}

fn permission_ask(id: u64, options: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/request_permission",
        "params": {
            "sessionId": "s-1",
            "toolCall": {
                "toolCallId": "c1", "title": "rm",
                "rawInput": { "command": "rm -rf /tmp/x" },
            },
            "options": options,
        },
    })
}

fn allow_deny() -> Value {
    json!([
        { "optionId": "allow", "name": "Allow", "kind": "allowOnce" },
        { "optionId": "deny", "name": "Deny", "kind": "rejectOnce" },
    ])
}

#[tokio::test(start_paused = true)]
async fn a_select_dialog_is_answered_by_number_or_by_name() {
    let setup = client(AgentHandlers::default(), 300_000);
    setup.controls.send(&permission_ask(41, &allow_deny()));
    settle().await;

    assert_eq!(
        setup.agent.pending_dialog().map(|dialog| dialog.title),
        Some("rm".to_owned())
    );
    assert_eq!(
        setup.agent.answer_dialog("41", "2"),
        AnswerOutcome::Accepted
    );
    let last: Value =
        serde_json::from_str(setup.controls.written().last().expect("a written command"))
            .expect("JSON");
    assert_eq!(last["id"], 41);
    assert_eq!(last["result"]["outcome"]["optionId"], "deny");

    setup.controls.send(&permission_ask(42, &allow_deny()));
    settle().await;
    assert_eq!(
        setup.agent.answer_dialog("42", "ALLOW"),
        AnswerOutcome::Accepted
    );
    let last: Value =
        serde_json::from_str(setup.controls.written().last().expect("a written command"))
            .expect("JSON");
    assert_eq!(last["result"]["outcome"]["optionId"], "allow");

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_reply_that_answers_nothing_leaves_the_dialog_standing() {
    let setup = client(AgentHandlers::default(), 300_000);
    setup.controls.send(&permission_ask(41, &allow_deny()));
    settle().await;

    assert_eq!(
        setup.agent.answer_dialog("41", "maybe later"),
        AnswerOutcome::Unrecognized
    );
    assert_eq!(
        setup.agent.pending_dialog().map(|dialog| dialog.id),
        Some("41".to_owned())
    );
    assert_eq!(
        setup.agent.answer_dialog("99", "Allow"),
        AnswerOutcome::Unknown
    );
    assert_eq!(
        setup.agent.answer_dialog("41", "Allow"),
        AnswerOutcome::Accepted
    );

    setup.finish().await;
}

/// A chat thread cannot serve a plan review, so it is cancelled rather than
/// hung on.
#[tokio::test(start_paused = true)]
async fn a_plan_review_is_cancelled_immediately() {
    let unsupported: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let unsupported_seen = Arc::clone(&unsupported);
    let setup = client(
        AgentHandlers {
            on_unsupported_dialog: Some(Box::new(move |method: String| {
                unsupported_seen.lock().unwrap().push(method);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.send(&json!({
        "jsonrpc": "2.0",
        "id": 41,
        "method": "session/request_permission",
        "params": {
            "sessionId": "s-1",
            "toolCall": { "toolCallId": "c1" },
            "options": [{ "optionId": "a", "name": "A", "kind": "allowOnce" }],
            "_meta": { "kage": { "planReview": { "plan": "do it" } } },
        },
    }));
    settle().await;

    assert_eq!(*unsupported.lock().unwrap(), vec!["editor".to_owned()]);
    assert_eq!(setup.agent.pending_dialog(), None);
    let last: Value =
        serde_json::from_str(setup.controls.written().last().expect("a written command"))
            .expect("JSON");
    assert_eq!(last["id"], 41);
    assert_eq!(last["result"]["outcome"]["outcome"], "cancelled");

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_dialog_nobody_answers_is_cancelled_and_the_caller_told() {
    let timed_out: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let timeout_seen = Arc::clone(&timed_out);
    let setup = client(
        AgentHandlers {
            on_dialog_timeout: Some(Box::new(move |request: DialogRequest| {
                timeout_seen.lock().unwrap().push(request.id);
            })),
            ..AgentHandlers::default()
        },
        10,
    );

    setup.controls.send(&permission_ask(41, &allow_deny()));
    settle().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    assert_eq!(*timed_out.lock().unwrap(), vec!["41".to_owned()]);
    assert_eq!(setup.agent.pending_dialog(), None);
    let last: Value =
        serde_json::from_str(setup.controls.written().last().expect("a written command"))
            .expect("JSON");
    assert_eq!(last["result"]["outcome"]["outcome"], "cancelled");

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn an_ask_the_agent_withdraws_releases_the_caller() {
    let timed_out: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let timeout_seen = Arc::clone(&timed_out);
    let setup = client(
        AgentHandlers {
            on_dialog_timeout: Some(Box::new(move |request: DialogRequest| {
                timeout_seen.lock().unwrap().push(request.id);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.send(&permission_ask(41, &allow_deny()));
    settle().await;
    assert!(setup.agent.pending_dialog().is_some());
    setup.controls.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel_request",
        "params": { "requestId": 41 },
    }));
    settle().await;

    assert_eq!(*timed_out.lock().unwrap(), vec!["41".to_owned()]);
    assert_eq!(setup.agent.pending_dialog(), None);

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn an_unknown_method_is_refused_so_the_agent_never_waits() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let dialog_seen = Arc::clone(&seen);
    let setup = client(
        AgentHandlers {
            on_dialog: Some(Box::new(move |request: DialogRequest| {
                dialog_seen.lock().unwrap().push(request.id);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.send(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "session/tell_joke",
        "params": {},
    }));
    setup.controls.send(&json!({
        "jsonrpc": "2.0",
        "method": "window/logMessage",
        "params": {},
    }));
    settle().await;

    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(setup.agent.pending_dialog(), None);
    let last: Value =
        serde_json::from_str(setup.controls.written().last().expect("a written command"))
            .expect("JSON");
    assert_eq!(last["id"], 7);
    assert_eq!(last["error"]["code"], -32601);

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_prompt_the_agent_refuses_is_reported() {
    let rejected: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let rejected_seen = Arc::clone(&rejected);
    let setup = client(
        AgentHandlers {
            on_command_rejected: Some(Box::new(move |(command, detail): (String, String)| {
                rejected_seen
                    .lock()
                    .unwrap()
                    .push(format!("{command}:{detail}"));
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );
    handshake(&setup).await;
    assert!(setup.agent.prompt("hello", None, None));
    settle().await;

    let sent = last_written(&setup.controls, "session/prompt");
    setup.controls.send(&json!({
        "jsonrpc": "2.0", "id": sent["id"],
        "error": { "code": -32602, "message": "no api key" },
    }));
    settle().await;

    assert_eq!(
        *rejected.lock().unwrap(),
        vec!["prompt:no api key".to_owned()]
    );
    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_request_resolves_on_its_answer_and_rejects_on_its_deadline() {
    let setup = client(AgentHandlers::default(), 300_000);

    let asking = setup.agent.clone();
    let answered = tokio::spawn(async move {
        asking
            .request(
                json!({ "jsonrpc": "2.0", "method": "_kage/session/compact", "params": {} }),
                1_000,
            )
            .await
    });
    settle().await;
    let sent: Value =
        serde_json::from_str(setup.controls.written().last().expect("a written command"))
            .expect("JSON");
    setup.controls.send(&json!({
        "jsonrpc": "2.0", "id": sent["id"], "result": { "freed": 1_200 },
    }));
    let record = answered.await.expect("answered").expect("answered");
    assert_eq!(record["result"]["freed"], 1_200);

    let deadline_ask = setup.agent.clone();
    let deadline = tokio::spawn(async move {
        deadline_ask
            .request(
                json!({ "jsonrpc": "2.0", "method": "_kage/session/compact", "params": {} }),
                10,
            )
            .await
    });
    let error = deadline.await.expect("driven").expect_err("refused");
    assert!(error.contains("did not answer"), "{error}");

    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_request_outstanding_when_the_agent_dies_is_failed_not_left_hanging() {
    let setup = client(AgentHandlers::default(), 300_000);
    let pending_ask = setup.agent.clone();
    let pending = tokio::spawn(async move {
        pending_ask
            .request(
                json!({ "jsonrpc": "2.0", "method": "_kage/session/compact", "params": {} }),
                60_000,
            )
            .await
    });
    settle().await;

    setup.controls.close(1);
    let _ = setup.done.await;

    let outcome = pending.await.expect("driven");
    // The pending request is failed rather than left hanging; the exit code
    // names why.
    let failed = match outcome {
        Ok(record) => record["failed"]
            .as_str()
            .expect("a reason")
            .contains("exited with code 1"),
        Err(error) => error.contains("exited with code 1"),
    };
    assert!(failed);
}

/// Handlers that record each settled turn's failure, and where they go.
fn settled_failures() -> (AgentHandlers, Arc<Mutex<Vec<Option<String>>>>) {
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let handlers = AgentHandlers {
        on_turn_settled: Some(Box::new(move |(_, failure): (bool, Option<String>)| {
            recorded.lock().unwrap().push(failure);
        })),
        ..AgentHandlers::default()
    };
    (handlers, seen)
}

/// The provider's own words reach whoever is told the turn failed.
#[tokio::test(start_paused = true)]
async fn a_refused_turn_carries_the_refusal() {
    let (handlers, seen) = settled_failures();
    let setup = client(handlers, 300_000);
    handshake(&setup).await;
    assert!(setup.agent.prompt("hello", None, None));
    settle().await;

    setup.controls.send(&turn_start());
    let sent = last_written(&setup.controls, "session/prompt");
    setup.controls.send(&text_chunk("never mind"));
    setup.controls.send(&json!({
        "jsonrpc": "2.0", "id": sent["id"], "result": { "stopReason": "refusal" },
    }));
    setup.controls.send(&turn_end());
    settle().await;

    assert_eq!(
        *seen.lock().unwrap(),
        vec![Some("the model refused".to_owned())]
    );
    setup.finish().await;
}

/// A failure the agent will not retry past ends the run, so the turn fails
/// with it and still backs the admission off.
#[tokio::test(start_paused = true)]
async fn a_retryable_prompt_failure_backs_off_and_fails_the_turn() {
    let (mut handlers, seen) = settled_failures();
    let retries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let retry_seen = Arc::clone(&retries);
    handlers.on_retry = Some(Box::new(move |detail: String| {
        retry_seen.lock().unwrap().push(detail);
    }));
    let setup = client(handlers, 300_000);
    handshake(&setup).await;
    assert!(setup.agent.prompt("hello", None, None));
    settle().await;

    setup.controls.send(&turn_start());
    let sent = last_written(&setup.controls, "session/prompt");
    setup.controls.send(&json!({
        "jsonrpc": "2.0", "id": sent["id"],
        "error": { "code": -32000, "message": "429 overloaded_error" },
    }));
    setup.controls.send(&text_chunk("done"));
    setup.controls.send(&turn_end());
    settle().await;

    assert_eq!(
        *retries.lock().unwrap(),
        vec!["429 overloaded_error".to_owned()]
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![Some("429 overloaded_error".to_owned())]
    );
    setup.finish().await;
}

/// A permanent quota failure is reported once to its own handler and settles
/// nothing, so the session that owns the turn can report it without a retry
/// or a second settled report.
#[tokio::test(start_paused = true)]
async fn a_spent_quota_stops_retrying_and_reports_once() {
    let quotas: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let retries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let rejected: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let quota_seen = Arc::clone(&quotas);
    let retry_seen = Arc::clone(&retries);
    let rejected_seen = Arc::clone(&rejected);
    let (handlers, seen) = settled_failures();
    let setup = client(
        AgentHandlers {
            on_quota_spent: Some(Box::new(move |detail: String| {
                quota_seen.lock().unwrap().push(detail);
            })),
            on_retry: Some(Box::new(move |detail: String| {
                retry_seen.lock().unwrap().push(detail);
            })),
            on_command_rejected: Some(Box::new(move |(command, detail): (String, String)| {
                rejected_seen
                    .lock()
                    .unwrap()
                    .push(format!("{command}:{detail}"));
            })),
            on_turn_settled: handlers.on_turn_settled,
            ..AgentHandlers::default()
        },
        300_000,
    );
    handshake(&setup).await;
    assert!(setup.agent.prompt("hello", None, None));
    settle().await;

    let sent = last_written(&setup.controls, "session/prompt");
    setup.controls.send(&json!({
        "jsonrpc": "2.0", "id": sent["id"],
        "error": { "code": -32603, "message": "rate limited: 429 insufficient_quota" },
    }));
    setup
        .controls
        .send(&text_chunk("ignored after the refusal"));
    setup.controls.send(&turn_end());
    settle().await;

    assert_eq!(
        *quotas.lock().unwrap(),
        vec!["rate limited: 429 insufficient_quota".to_owned()]
    );
    assert!(retries.lock().unwrap().is_empty());
    assert!(rejected.lock().unwrap().is_empty());
    assert!(seen.lock().unwrap().is_empty());
    setup.finish().await;
}

/// A bare 429 is still transient: it goes to the retry handler and settles
/// the turn, the same path a quota failure must not take.
#[tokio::test(start_paused = true)]
async fn a_non_quota_429_still_retries() {
    let quotas: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let retries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let quota_seen = Arc::clone(&quotas);
    let retry_seen = Arc::clone(&retries);
    let (handlers, seen) = settled_failures();
    let setup = client(
        AgentHandlers {
            on_quota_spent: Some(Box::new(move |detail: String| {
                quota_seen.lock().unwrap().push(detail);
            })),
            on_retry: Some(Box::new(move |detail: String| {
                retry_seen.lock().unwrap().push(detail);
            })),
            on_turn_settled: handlers.on_turn_settled,
            ..AgentHandlers::default()
        },
        300_000,
    );
    handshake(&setup).await;
    assert!(setup.agent.prompt("hello", None, None));
    settle().await;

    let sent = last_written(&setup.controls, "session/prompt");
    setup.controls.send(&json!({
        "jsonrpc": "2.0", "id": sent["id"],
        "error": { "code": -32603, "message": "rate limited: 429 rate limit exceeded" },
    }));
    settle().await;

    assert!(quotas.lock().unwrap().is_empty());
    assert_eq!(
        *retries.lock().unwrap(),
        vec!["rate limited: 429 rate limit exceeded".to_owned()]
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![Some("rate limited: 429 rate limit exceeded".to_owned())]
    );
    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_notice_from_the_agent_is_reported_as_an_error() {
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let error_seen = Arc::clone(&errors);
    let setup = client(
        AgentHandlers {
            on_error: Some(Box::new(move |detail: String| {
                error_seen.lock().unwrap().push(detail);
            })),
            ..AgentHandlers::default()
        },
        300_000,
    );

    setup.controls.send(&update(&json!({
        "sessionUpdate": "_kage/notice",
        "tone": "error",
        "text": "the provider dropped the connection",
    })));
    settle().await;

    assert_eq!(
        *errors.lock().unwrap(),
        vec!["the provider dropped the connection".to_owned()]
    );
    setup.finish().await;
}

#[tokio::test(start_paused = true)]
async fn probe_a_real_kage_ask() {
    let ask = |id: u64| {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": {
                "sessionId": "s-1",
                "toolCall": {
                    "toolCallId": "c1",
                    "title": "Bash(cargo build)",
                    "kind": "execute",
                    "status": "pending",
                    "rawInput": { "command": "cargo build" },
                },
                "options": [
                    { "optionId": "allow", "name": "Allow Bash(cargo build)", "kind": "allowOnce" },
                    { "optionId": "allow_session", "name": "Allow Bash(cargo build) for this session", "kind": "allowAlways" },
                    { "optionId": "reject", "name": "Reject Bash(cargo build)", "kind": "rejectOnce" },
                ],
            },
        })
    };
    let setup = client(AgentHandlers::default(), 300_000);
    setup.controls.send(&ask(7));
    settle().await;

    let dialog = setup.agent.pending_dialog().expect("a dialog is pending");
    println!("title: {:?}", dialog.title);
    println!("message: {:?}", dialog.message);
    println!("options: {:?}", dialog.options);
    println!("--- the thread would show ---");
    println!("{}", crate::chat::render::dialog_lines(&dialog));

    let mut id = 20;
    for reply in ["1", "2", "3", "allow", "yes", "ok"] {
        id += 1;
        let before = setup.controls.written().len();
        setup.controls.send(&ask(id));
        settle().await;
        let pending = setup.agent.pending_dialog().expect("pending");
        let outcome = setup.agent.answer_dialog(&pending.id, reply);
        let wrote = setup.controls.written().len() - before;
        let sent = setup.controls.written().last().cloned().unwrap_or_default();
        println!("reply {reply:>6} -> {outcome:?} wrote={wrote} {sent}");
    }
    setup.finish().await;
}
