//! Tests for where the daemon's own answers are said.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use serde_json::json;
use serenity::model::id::ChannelId;

use super::{
    BoxedGateRead, NO_CHAT_REPLY, addressed, answer_in, brokerable_providers,
    brokering_credential_names, check_fleet_identity_files, check_no_provider_credentials,
    check_provider_names, due_providers, fixed_until_restart, host_of, identity_file_problem,
    looks_like_credential_var, next_wake, provider_upstreams, read_usage, rebuild_catalog, refusal,
    refuse_gateway_budget, reload_launch_settings, reply_callbacks, reply_to, usage_sources,
};
use crate::chat::gateway_budget::Refusal;
use crate::config::schema::Role;
use crate::config::validate::validate_config;
use crate::log::{LogFields, LogLevel, Logger};
use crate::provider::discover::Catalog;
use crate::provider::models::STORE_FILENAME;
use crate::provider::usage::{Quota, QuotaGate, UsageSource};

/// A gateway budget under the floor exits with its own status, so the service
/// can suppress the restart that would only repeat the refusal.
#[test]
fn budget_refusal_uses_exit_five() {
    let refusal = Refusal {
        remaining: 2,
        reset_after: 45_000,
    };
    let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_lines = Arc::clone(&lines);
    let sink: crate::log::Sink = Arc::new(move |level: LogLevel, line: &str| {
        sink_lines
            .lock()
            .expect("the lines lock")
            .push((level, line.to_owned()));
    });
    let log = Logger::new(LogFields::new(), sink);

    let exit = refuse_gateway_budget(&refusal, &log);

    assert_eq!(exit, super::Exit::GatewayBudget);
    assert_eq!(exit.code(), 5);
    let taken = lines.lock().expect("the lines lock");
    assert_eq!(
        taken
            .iter()
            .filter(|(level, _)| *level == LogLevel::Error)
            .count(),
        1,
        "the refusal is logged once"
    );
    let line = &taken[0].1;
    assert!(line.contains("remaining=2"), "{line}");
    assert!(line.contains("resetAfterMs=45000"), "{line}");
    assert!(line.contains("identifyFloor"), "{line}");
}

/// A head configuration that carries a provider credential is refused before
/// the runtime is built. Validation refuses such a file, so this starts from a
/// valid head and injects a credential into the resolved definition: the
/// runtime check is the second line of defence when the two disagree.
#[test]
fn a_head_with_a_provider_credential_in_config_is_refused() {
    let mut config = head_config();
    config
        .agent
        .providers
        .get_mut("gateway")
        .expect("the head defines a provider")
        .as_object_mut()
        .expect("a provider definition is an object")
        .insert("credential".to_owned(), json!("provider-secret"));

    assert_eq!(config.role, Role::Head);
    let (exit, line) = checked_head(&config, &BTreeMap::new());

    assert_eq!(exit, super::Exit::Refused);
    assert!(
        line.contains("agent.providers.gateway.credential"),
        "{line}"
    );
    assert!(
        line.contains("move the provider definition to a node"),
        "{line}"
    );
    assert!(line.contains("set config.role to combined"), "{line}");
}

/// A credential can reach a head through its environment without appearing in
/// the configuration file. The check reads the injected environment, so a key
/// in a provider's named variable is refused without touching the real one.
#[test]
fn a_head_with_a_provider_credential_in_the_environment_is_refused() {
    let mut config = head_config();
    config
        .agent
        .providers
        .get_mut("gateway")
        .expect("the head defines a provider")
        .as_object_mut()
        .expect("a provider definition is an object")
        .insert("credentialName".to_owned(), json!("GATEWAY_API_KEY"));
    let env = BTreeMap::from([("GATEWAY_API_KEY".to_owned(), "provider-secret".to_owned())]);

    assert_eq!(config.role, Role::Head);
    let (exit, line) = checked_head(&config, &env);

    assert_eq!(exit, super::Exit::Refused);
    assert!(line.contains("GATEWAY_API_KEY"), "{line}");
    assert!(
        line.contains("move the provider definition to a node"),
        "{line}"
    );
}

/// A credential-looking variable need not name a configured provider to be
/// refused: a key that reaches a head under any such name defeats the split,
/// so the scan reads the names in the environment rather than the ones the
/// configuration happens to declare.
#[test]
fn a_head_refuses_a_credential_var_without_a_configured_provider() {
    let config = head_config();
    let env = BTreeMap::from([
        ("HOME".to_owned(), "/tmp/home".to_owned()),
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        ("STRAY_API_KEY".to_owned(), "provider-secret".to_owned()),
    ]);

    assert_eq!(config.role, Role::Head);
    let (exit, line) = checked_head(&config, &env);

    assert_eq!(exit, super::Exit::Refused);
    assert!(line.contains("STRAY_API_KEY"), "{line}");
    assert!(
        line.contains("move the provider definition to a node"),
        "{line}"
    );
}

/// Only provider-shaped names are refused; a head still runs with the
/// variables every process carries.
#[test]
fn unrelated_environment_variables_are_accepted() {
    let config = head_config();
    let env = BTreeMap::from([
        ("HOME".to_owned(), "/tmp/home".to_owned()),
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        ("ERRAND_CONFIG".to_owned(), "/tmp/config.json".to_owned()),
    ]);

    assert_eq!(config.role, Role::Head);
    let (exit, lines) = checked_head_with_lines(&config, &env);

    assert_eq!(exit, Ok(()));
    assert!(lines.is_empty(), "{lines:?}");
    assert!(!looks_like_credential_var("HOME"));
    assert!(!looks_like_credential_var("PATH"));
    assert!(!looks_like_credential_var("ERRAND_CONFIG"));
    assert!(looks_like_credential_var("ERRAND_PROVIDER_GATEWAY_API_KEY"));
    assert!(looks_like_credential_var("GATEWAY_API_KEY"));
    assert!(looks_like_credential_var("GATEWAY_TOKEN"));
    assert!(looks_like_credential_var("GATEWAY_KEY"));
}

/// A node runs sessions and needs its provider credentials, so the same check
/// accepts one that carries a key in both the file and its environment.
#[test]
fn a_node_with_credentials_is_accepted() {
    let config = validate_config(&json!({
        "role": "node",
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": {
                    "credentialName": "GATEWAY_API_KEY",
                    "credential": "provider-secret",
                    "models": [{ "id": "m" }],
                },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("a node with a credential resolves");
    let env = BTreeMap::from([("GATEWAY_API_KEY".to_owned(), "provider-secret".to_owned())]);

    assert_eq!(config.role, Role::Node);
    let (exit, lines) = checked_head_with_lines(&config, &env);

    assert_eq!(exit, Ok(()));
    assert!(lines.is_empty(), "{lines:?}");
}

/// A valid head with a provider definition but no credential. The tests that
/// need one inject it into the resolved definition, so a credential can be
/// placed in either the config or the environment independently.
fn head_config() -> crate::config::schema::Config {
    validate_config(&json!({
        "role": "head",
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": {
                    "baseUrl": "https://gateway.example/v1",
                    "models": [{ "id": "m" }],
                },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("a head with no credential resolves")
}

/// A head refuses to start when a configured node's identity file is missing,
/// naming the node and the path rather than failing when the first session is
/// placed.
#[test]
fn a_head_refuses_a_missing_identity_file() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let missing = dir.path().join("id_ed25519");
    let config = validate_config(&json!({
        "role": "head",
        "fleet": {
            "epoch": 1,
            "nodes": [{
                "name": "build-1",
                "address": "ssh://build.example",
                "identityFile": missing.display().to_string(),
                "limits": {},
            }],
        },
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": {
                    "baseUrl": "https://gateway.example/v1",
                    "models": [{ "id": "m" }],
                },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("a head with a fleet resolves");
    let log = Logger::new(LogFields::new(), Arc::new(|_level, _line| {}));

    assert!(matches!(
        check_fleet_identity_files(&config, &log),
        Err(crate::serve::Exit::Refused)
    ));
}

/// An identity file readable by group or others is refused, and one only its
/// owner can read is accepted.
#[cfg(unix)]
#[test]
fn an_identity_file_must_be_private() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("a temporary directory");
    let key = dir.path().join("id_ed25519");
    std::fs::write(&key, "private key").expect("the key file");
    let shown = key.display().to_string();

    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644))
        .expect("the shared mode");
    assert!(identity_file_problem(&shown).is_err());

    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))
        .expect("the private mode");
    assert!(identity_file_problem(&shown).is_ok());
}

/// it holds chat and the provider keys together, so the head's refusal must
/// not apply to it.
#[test]
fn a_combined_daemon_keeps_its_provider_credentials() {
    let config = validate_config(&json!({
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": {
                    "baseUrl": "https://gateway.example/v1",
                    "credentialName": "GATEWAY_API_KEY",
                    "credential": "provider-secret",
                    "models": [{ "id": "m" }],
                },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("a file without a role resolves");
    let env = BTreeMap::from([("GATEWAY_API_KEY".to_owned(), "provider-secret".to_owned())]);

    assert_eq!(config.role, Role::Combined);
    let (result, lines) = checked_head_with_lines(&config, &env);
    assert!(result.is_ok(), "{lines:?}");
}

/// Runs the startup check with a captured log and returns its exit and one
/// joined line, so a test needs neither the process environment nor stderr.
fn checked_head(
    config: &crate::config::schema::Config,
    env: &BTreeMap<String, String>,
) -> (super::Exit, String) {
    let (result, lines) = checked_head_with_lines(config, env);
    let exit = result.expect_err("a refusal is expected");
    (exit, lines.join("\n"))
}

fn checked_head_with_lines(
    config: &crate::config::schema::Config,
    env: &BTreeMap<String, String>,
) -> (Result<(), super::Exit>, Vec<String>) {
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let kept = Arc::clone(&lines);
    let log = Logger::new(
        LogFields::new(),
        Arc::new(move |_level, line| kept.lock().unwrap().push(line.to_owned())),
    );
    let result = check_no_provider_credentials(config, env, &log);
    (result, lines.lock().unwrap().clone())
}

/// A file without chat validates without any channel settings and starts no
/// gateway. Building the gateway and its transport is the part that needs a
/// token, and neither is attempted when the section is absent.
///
/// The callbacks the daemon is started with are checked separately below,
/// since validation alone never ran the branch that used to unwrap the bot.
#[test]
fn a_configuration_without_chat_has_no_gateway() {
    let config = validate_config(&json!({
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": { "baseUrl": "https://gateway.example/v1", "credential": "g-key" },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("a file without chat is accepted");

    assert_eq!(config.chat, None);
    let gateway = config.chat.as_ref().map(|chat| chat.token.clone());
    assert_eq!(gateway, None);
}

/// A no-chat startup still builds the daemon's reply callbacks, and they
/// refuse cleanly rather than unwrapping a client that was never made. This
/// drives the branch `run` takes when the configuration names no chat.
#[tokio::test]
async fn replies_without_chat_say_where_the_answers_go() {
    let config = validate_config(&json!({
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": { "baseUrl": "https://gateway.example/v1", "credential": "g-key" },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("a file without chat is accepted");
    assert_eq!(config.chat, None);

    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let kept = Arc::clone(&lines);
    let log = Logger::new(
        LogFields::new(),
        Arc::new(move |_level, line| kept.lock().unwrap().push(line.to_owned())),
    );
    let (reply, reply_with_file) = reply_callbacks(
        None,
        crate::chat::threads::ChatBudget::new(
            &crate::config::schema::RequestBudgetConfig::default(),
        ),
        ChannelId::new(111),
        &Arc::new(crate::chat::pager::Pager::new(crate::log::now_ms)),
        crate::config::live::LiveConfig::new(config),
        log,
    );

    let message = crate::session::session::IncomingMessage {
        id: "42".to_owned(),
        author_id: "u".to_owned(),
        channel_id: "111".to_owned(),
        author_name: None,
        content: String::new(),
        attachments: Vec::new(),
        from_interface: false,
    };
    reply(message.clone(), "an answer".to_owned().into()).await;
    let posted = reply_with_file(
        message,
        "note.txt".to_owned(),
        b"bytes".to_vec(),
        String::new(),
    )
    .await;

    assert!(!posted, "a file cannot be posted without a channel");
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 2, "{lines:?}");
    for line in lines.iter() {
        assert!(line.contains(NO_CHAT_REPLY), "{line}");
    }
}

/// A question asked in a thread is answered in that thread. Answering in the
/// channel put `!usage` and "this session has ended" in front of everybody
/// except the person who asked.
#[test]
fn an_answer_goes_where_the_question_was_asked() {
    let served = ChannelId::new(111);

    assert_eq!(answer_in("222", served), ChannelId::new(222));
    // Nowhere of its own, as for a message from the interface.
    assert_eq!(answer_in("", served), served);
    // Nothing a channel could be, rather than a channel that is nothing.
    assert_eq!(answer_in("not-an-id", served), served);
    assert_eq!(answer_in("0", served), served);
}

/// A provider the agent has built in is brokered from where the store serves
/// it, since the configuration names no URL for it. Without a route it has no
/// key inside the sandbox, and a switch to it is refused.
#[test]
fn a_built_in_provider_is_brokered_from_the_store() {
    let store = tempfile::tempdir().expect("a store directory");
    std::fs::write(
        store.path().join(STORE_FILENAME),
        json!({
            "zai-coding-cn": { "models": [
                { "id": "glm-5.3", "baseUrl": "https://zai.example/v4" },
                { "id": "glm-5.3-flash", "baseUrl": "https://zai.example/v4" },
            ] },
            "openrouter": { "models": [
                { "id": "a", "baseUrl": "https://or.example/api" },
                { "id": "b", "baseUrl": "https://or.example/api/v1" },
                { "id": "c", "baseUrl": "https://or.example/api/v1" },
            ] },
        })
        .to_string(),
    )
    .expect("written");
    let config = validate_config(&json!({
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": { "baseUrl": "https://gateway.example/v1", "credential": "g-key" },
                "zai-coding-cn": { "credential": "z-key", "models": [{ "id": "glm-5.3-flash" }] },
                "openrouter": { "credential": "o-key" },
                "free": { "extension": true, "models": [{ "id": "free-model" }] },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("resolves");

    let store_dir = store.path().display().to_string();
    assert_eq!(
        brokerable_providers(&config.agent, Some(&store_dir)),
        [
            (
                "gateway".to_owned(),
                "https://gateway.example/v1".to_owned(),
                "g-key".to_owned()
            ),
            (
                "zai-coding-cn".to_owned(),
                "https://zai.example/v4".to_owned(),
                "z-key".to_owned()
            ),
            (
                "openrouter".to_owned(),
                "https://or.example/api/v1".to_owned(),
                "o-key".to_owned()
            ),
        ]
    );
}

/// A provider a plugin registers is unbrokered by default: the plugin signs
/// with the real credential, so its variable stays out of what the broker
/// manages and crosses whole instead of being nonce-swapped or stripped as
/// one the broker cannot route. `broker: true` opts one in, and
/// `broker: false` takes an ordinary provider back out.
#[test]
fn an_extension_providers_credential_is_not_the_brokers_to_manage() {
    let config = validate_config(&json!({
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": { "baseUrl": "https://gateway.example/v1", "credential": "g-key" },
                "zhipuai-coding-plan": {
                    "extension": true,
                    "credential": "z-key",
                    "credentialName": "ZAI_CODING_API_KEY",
                },
                "signed-out": {
                    "extension": true,
                    "credential": "s-key",
                    "credentialName": "SIGNED_KEY",
                    "broker": true,
                },
                "plain-out": { "credential": "p-key", "broker": false },
                "routed": { "credential": "r-key" },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("resolves");

    let names = brokering_credential_names(&config.agent);
    // A plugin provider by default: the operator's named variable crosses
    // whole, so the plugin can sign with it.
    assert!(!names.contains_key("zhipuai-coding-plan"), "{names:?}");
    // Opted in: the broker manages it again.
    assert_eq!(
        names.get("signed-out").map(String::as_str),
        Some("SIGNED_KEY")
    );
    // An ordinary provider the operator took back out.
    assert!(!names.contains_key("plain-out"), "{names:?}");
    assert_eq!(
        names.get("gateway").map(String::as_str),
        Some("ERRAND_PROVIDER_GATEWAY_API_KEY")
    );
    // A credential provider the broker cannot route stays managed, so its
    // key is still stripped rather than carried whole.
    assert!(names.contains_key("routed"), "{names:?}");
}

/// A plugin provider is routed only when it says so: `broker: true` puts it
/// on the broker like any other provider, while the default leaves it off
/// whatever the model store resolves for it.
#[test]
fn a_plugin_provider_is_routed_only_when_it_opts_in() {
    let store = tempfile::tempdir().expect("a store directory");
    std::fs::write(
        store.path().join(STORE_FILENAME),
        json!({
            "zhipuai-coding-plan": { "models": [
                { "id": "glm-5.3-flash", "baseUrl": "https://zai.example/api/anthropic" },
            ] },
        })
        .to_string(),
    )
    .expect("written");
    let base = |broker: serde_json::Value| {
        json!({
            "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
            "agent": {
                "provider": "gateway",
                "providers": {
                    "gateway": { "baseUrl": "https://gateway.example/v1", "credential": "g-key" },
                    "zhipuai-coding-plan": {
                        "extension": true,
                        "credential": "z-key",
                        "broker": broker,
                    },
                },
            },
            "projectRoot": "/tmp/p",
            "stateDir": "/tmp/s",
        })
    };
    let store_dir = store.path().display().to_string();

    let config = validate_config(&base(json!(true))).expect("resolves");
    assert_eq!(
        brokerable_providers(&config.agent, Some(&store_dir)),
        [
            (
                "gateway".to_owned(),
                "https://gateway.example/v1".to_owned(),
                "g-key".to_owned()
            ),
            (
                "zhipuai-coding-plan".to_owned(),
                "https://zai.example/api/anthropic".to_owned(),
                "z-key".to_owned()
            ),
        ]
    );

    let config = validate_config(&base(json!(false))).expect("resolves");
    assert_eq!(
        brokerable_providers(&config.agent, Some(&store_dir)),
        [(
            "gateway".to_owned(),
            "https://gateway.example/v1".to_owned(),
            "g-key".to_owned()
        )]
    );
}

/// A provider is metered because its definition says how, never because of
/// its name, whether or not sessions start on it, and the one they start on is
/// listed first.
#[test]
fn every_metered_provider_is_asked_the_default_first() {
    let config = validate_config(&json!({
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "gateway",
            "providers": {
                "zai-coding-cn": { "credential": "z-key", "usage": "zai" },
                "zai-unmetered": { "credential": "u-key" },
                "mapped": {
                    "baseUrl": "https://mapped.example/v1",
                    "credential": "m-key",
                    "usage": { "percent": "left", "percentIs": "left" },
                },
                "plain": { "baseUrl": "https://plain.example/v1", "credential": "p-key" },
                "gateway": {
                    "baseUrl": "https://gateway.example/v1",
                    "usage": "gateway",
                    "credential": "g-key",
                },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("resolves");

    let asked: Vec<String> = usage_sources(&config)
        .into_iter()
        .map(|source| source.provider)
        .collect();
    assert_eq!(asked, ["gateway", "zai-coding-cn", "mapped"]);
}

/// One source whose provider answers `percentage`, counting every read so the
/// test can tell a read that happened from one the gate held.
///
/// `resets_at` is set in the future, which is what makes a spent window
/// holdable: without a time to wait for there is nothing to trust, so the gate
/// asks again rather than believing what it was told.
fn counted_source(
    provider: &str,
    percentage: f64,
    reads: Arc<AtomicI64>,
) -> UsageSource<BoxedGateRead> {
    let read: BoxedGateRead = Box::new(move || {
        let reads = Arc::clone(&reads);
        Box::pin(async move {
            reads.fetch_add(1, Ordering::Relaxed);
            Some(Quota {
                percentage,
                resets_at: Some(500_000),
            })
        }) as Pin<Box<dyn Future<Output = Option<Quota>> + Send>>
    });
    UsageSource {
        provider: provider.to_owned(),
        gate: QuotaGate::new(read, || 1_000),
        spent_refuses: true,
    }
}

/// Every provider's window is asked for at once: each read here waits until
/// both have been asked, which a read one after the other never gets past.
#[tokio::test(start_paused = true)]
async fn usage_windows_are_read_all_at_once() {
    let asked = Arc::new(tokio::sync::Barrier::new(2));
    let waiting = |provider: &str| {
        let asked = Arc::clone(&asked);
        let read: BoxedGateRead = Box::new(move || {
            let asked = Arc::clone(&asked);
            Box::pin(async move {
                asked.wait().await;
                Some(Quota {
                    percentage: 10.0,
                    resets_at: None,
                })
            }) as Pin<Box<dyn Future<Output = Option<Quota>> + Send>>
        });
        UsageSource {
            provider: provider.to_owned(),
            gate: QuotaGate::new(read, || 1_000),
            spent_refuses: true,
        }
    };
    let mut sources = vec![waiting("first"), waiting("second")];

    let rows = tokio::time::timeout(Duration::from_secs(5), read_usage(&mut sources, true))
        .await
        .expect("both were asked before either answered");

    let providers: Vec<&str> = rows.iter().map(|(provider, _)| provider.as_str()).collect();
    assert_eq!(providers, ["first", "second"]);
}

/// A spent window is held until it rolls over, so a provider that resets early
/// goes unread. A refresh is what makes the daemon ask again, and read it is
/// where the flag has to be acted on rather than merely carried.
#[tokio::test]
async fn a_refresh_makes_the_gate_ask_where_a_plain_read_does_not() {
    let reads = Arc::new(AtomicI64::new(0));
    let mut sources = vec![counted_source("spent", 100.0, Arc::clone(&reads))];

    read_usage(&mut sources, false).await;
    read_usage(&mut sources, false).await;
    assert_eq!(reads.load(Ordering::Relaxed), 1, "the second read was held");

    read_usage(&mut sources, true).await;
    read_usage(&mut sources, true).await;
    assert_eq!(
        reads.load(Ordering::Relaxed),
        3,
        "a refresh must not be answered from what was held"
    );
}

/// Every provider is refreshed, not only the first, and each row keeps the
/// provider it belongs to.
#[tokio::test]
async fn a_refresh_covers_every_provider() {
    let reads = Arc::new(AtomicI64::new(0));
    let mut sources = vec![
        counted_source("one", 100.0, Arc::clone(&reads)),
        counted_source("two", 100.0, Arc::clone(&reads)),
        counted_source("three", 100.0, Arc::clone(&reads)),
    ];

    read_usage(&mut sources, false).await;
    assert_eq!(reads.load(Ordering::Relaxed), 3);

    read_usage(&mut sources, true).await;
    assert_eq!(reads.load(Ordering::Relaxed), 6);
    let rows = read_usage(&mut sources, true).await;
    assert_eq!(
        rows.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
        ["one", "two", "three"]
    );
}

/// A reading of nothing is carried through as nothing, so a provider that
/// cannot be reached is absent from the table rather than shown as full.
#[tokio::test]
async fn a_provider_that_answers_nothing_is_reported_as_nothing() {
    let reads = Arc::new(AtomicI64::new(0));
    let read: BoxedGateRead = Box::new(move || {
        let reads = Arc::clone(&reads);
        Box::pin(async move {
            reads.fetch_add(1, Ordering::Relaxed);
            None
        }) as Pin<Box<dyn Future<Output = Option<Quota>> + Send>>
    });
    let mut sources = vec![UsageSource {
        provider: "quiet".to_owned(),
        gate: QuotaGate::new(read, || 1_000),
        spent_refuses: true,
    }];

    let rows = read_usage(&mut sources, true).await;
    assert_eq!(rows, vec![("quiet".to_owned(), None)]);
}

/// A spent window refuses a session, unless its provider says it bills past
/// the window, in which case the session starts while `!usage` still reads
/// the window as spent.
#[tokio::test]
async fn a_spent_window_refuses_only_where_the_provider_says_it_does() {
    let reads = Arc::new(AtomicI64::new(0));
    let billed = UsageSource {
        spent_refuses: false,
        ..counted_source("billed", 100.0, Arc::clone(&reads))
    };
    let mut sources = vec![counted_source("capped", 100.0, Arc::clone(&reads)), billed];

    assert!(refusal(&mut sources, "capped").await.is_some());
    assert_eq!(refusal(&mut sources, "billed").await, None);
    assert_eq!(refusal(&mut sources, "unmetered").await, None);

    let rows = read_usage(&mut sources, false).await;
    assert_eq!(
        rows[1].1.as_ref().map(|quota| quota.percentage),
        Some(100.0)
    );
}

/// The list a provider serves is what `!model` reads, and it is derived from
/// the file rather than written down at startup, so an edit to the file's
/// `models` has to reach the catalog. It did not: the catalog was built once
/// and only ever replaced by `!models refresh`, so an edited list was in force
/// while every answer still came from the one from before.
#[tokio::test]
async fn an_edited_models_list_reaches_the_catalog() {
    let named = |id: &str| {
        validate_config(&json!({
            "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
            "agent": {
                "provider": "zai",
                "providers": { "zai": { "credential": "z-key", "models": [{ "id": id }] } },
            },
            "projectRoot": "/tmp/p",
            "stateDir": "/tmp/s",
        }))
        .expect("a configuration naming one model")
        .agent
    };
    let listed = |catalog: &Catalog| {
        let mut ids: Vec<String> = catalog.models().into_iter().map(|model| model.id).collect();
        ids.sort();
        ids
    };
    let log = Logger::new(LogFields::new(), std::sync::Arc::new(|_level, _line| {}));
    let catalog = Catalog::default();

    rebuild_catalog(&named("glm-5.3"), |_| true, None, &log, &catalog, 10_000).await;
    assert_eq!(
        listed(&catalog),
        ["glm-5.3"],
        "the first list was not taken in"
    );

    rebuild_catalog(
        &named("glm-5.3-air"),
        |_| true,
        None,
        &log,
        &catalog,
        10_000,
    )
    .await;
    assert_eq!(
        listed(&catalog),
        ["glm-5.3-air"],
        "the edited list did not replace the one from before"
    );
}

/// A provider is due when the interval its `discover.everyMs` names has run
/// out and not before, one the loop has never noted is due at once, and a
/// provider without `everyMs` is never on a cadence. The next wake is the
/// soonest interval that has yet to run out.
#[test]
fn a_provider_is_due_when_its_interval_runs_out() {
    let agent = validate_config(&json!({
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "fast",
            "providers": {
                "fast": {
                    "baseUrl": "https://fast.example/v1",
                    "credential": "k",
                    "discover": { "everyMs": 60_000 },
                },
                "slow": {
                    "baseUrl": "https://slow.example/v1",
                    "credential": "k",
                    "discover": { "everyMs": 3_600_000 },
                },
                "manual": {
                    "baseUrl": "https://manual.example/v1",
                    "credential": "k",
                    "discover": true,
                },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("resolves")
    .agent;
    let asked = BTreeMap::from([
        ("fast".to_owned(), 1_000_000),
        ("slow".to_owned(), 1_000_000),
    ]);

    assert_eq!(
        due_providers(&agent, &asked, 1_000_000),
        Vec::<String>::new()
    );
    assert_eq!(
        due_providers(&agent, &asked, 1_059_999),
        Vec::<String>::new()
    );
    assert_eq!(due_providers(&agent, &asked, 1_060_000), ["fast"]);
    assert_eq!(
        due_providers(&agent, &BTreeMap::new(), 0),
        ["fast", "slow"],
        "a provider the loop has never noted is due at once; manual is never on a cadence"
    );

    assert_eq!(
        next_wake(&agent, &asked, 1_000_000),
        Duration::from_secs(60)
    );
    assert_eq!(next_wake(&agent, &asked, 1_060_000), Duration::from_secs(1));
}

/// A picture posted in a shared channel is addressed to whoever asked for it,
/// so it is visibly theirs rather than something that happened.
#[test]
fn a_posted_picture_is_addressed_to_whoever_asked() {
    assert_eq!(
        addressed("100000000000000001", "drawn on `image:max`"),
        "<@100000000000000001> drawn on `image:max`"
    );
}

/// A caption opening with a quoted prompt starts on its own line, where the
/// quote renders, rather than after the mention, where it would not.
#[test]
fn a_quoted_caption_starts_below_the_mention() {
    assert_eq!(
        addressed("100000000000000001", "> a lighthouse\ndrawn on `image:max`"),
        "<@100000000000000001>\n> a lighthouse\ndrawn on `image:max`"
    );
}

/// An account from somewhere else is written as its bare login, since a
/// channel cannot mention one and the syntax would render as literal text.
#[test]
fn an_account_the_channel_cannot_mention_is_written_plainly() {
    assert_eq!(
        addressed("github:amelia", "drawn on `image:max`"),
        "amelia drawn on `image:max`"
    );
}

/// A message typed at the channel has an id the service knows, so the picture
/// hangs off it and the channel shows what it answers.
#[test]
fn a_picture_replies_to_the_message_that_asked_for_it() {
    let mut message = crate::session::session::IncomingMessage {
        id: "123456789012345678".to_owned(),
        author_id: "100000000000000001".to_owned(),
        channel_id: "222".to_owned(),
        author_name: Some("amelia".to_owned()),
        content: "!gen-image a lighthouse".to_owned(),
        attachments: Vec::new(),
        from_interface: false,
    };

    assert_eq!(
        reply_to(&message),
        Some(serenity::model::id::MessageId::new(123_456_789_012_345_678))
    );

    // A slash command names no message to reply to.
    message.id = "slash-100000000000000001".to_owned();
    assert_eq!(reply_to(&message), None);

    // Nor does one from a surface with no message of its own.
    message.id = String::new();
    assert_eq!(reply_to(&message), None);
    message.id = "0".to_owned();
    assert_eq!(reply_to(&message), None);
}

/// A base URL's host is read by the same parser the broker dials with, so a
/// port spelled before an `@` names the host after it, as a dial would.
#[test]
fn a_base_urls_host_is_read_as_a_dial_reads_it() {
    for (url, host) in [
        ("https://API.example.com:443/x", Some("api.example.com")),
        (
            "https://api.anthropic.com:443@evil.example/x",
            Some("evil.example"),
        ),
        ("http://[::1]:8080/v1", Some("::1")),
        ("  https://api.example.com/v1  ", Some("api.example.com")),
        ("api.example.com/v1", None),
    ] {
        assert_eq!(host_of(url).as_deref(), host, "{url}");
    }
}

/// A provider whose base URL the broker will not dial is named at startup,
/// rather than first seen as a failed turn.
#[tokio::test]
async fn an_undialable_provider_base_url_is_warned_about_at_startup() {
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let kept = Arc::clone(&lines);
    let log = Logger::new(
        LogFields::new(),
        Arc::new(move |_level, line| kept.lock().unwrap().push(line.to_owned())),
    );
    let providers = [
        ("/provider/plain", "http://api.example.test/v1", "not HTTPS"),
        ("/provider/bare", "api.example.test/v1", "no scheme"),
    ]
    .map(
        |(prefix, upstream, _)| crate::sandbox::broker::ProviderUpstream {
            name: prefix.trim_start_matches("/provider/").to_owned(),
            prefix: prefix.to_owned(),
            upstream: upstream.to_owned(),
            credential: "key".to_owned(),
            policy: crate::config::route::RoutePolicy::default(),
        },
    );

    check_provider_names(&providers, false, &log).await;

    let lines = lines.lock().unwrap();
    for (prefix, why) in [
        ("/provider/plain", "not HTTPS"),
        ("/provider/bare", "no scheme"),
    ] {
        assert!(
            lines.iter().any(|line| line.contains("will not dial")
                && line.contains(prefix)
                && line.contains(why)),
            "{prefix}: {lines:?}"
        );
    }
}

/// What a definition declares about its route reaches the route the broker is
/// built from, and a provider that declares nothing keeps the default.
#[test]
fn a_definitions_route_policy_reaches_its_broker_route() {
    use crate::config::route::{Capabilities, Placement};

    let config = validate_config(&json!({
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": {
                    "baseUrl": "https://gateway.example/v1",
                    "credential": "g-key",
                    "kind": "anthropic",
                    "capabilities": [{ "method": "POST", "path": "/v1/messages" }],
                    "strictCapabilities": true,
                },
                "plain": { "baseUrl": "https://plain.example/v1", "credential": "p-key" },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("resolves");

    let upstreams = provider_upstreams(&config.agent, None);
    let policy_of = |name: &str| {
        upstreams
            .iter()
            .find(|upstream| upstream.name == name)
            .map(|upstream| upstream.policy.clone())
            .expect("routed")
    };

    let gateway = policy_of("gateway");
    assert_eq!(gateway.placement, Placement::ApiKey);
    assert!(gateway.strict);
    assert!(matches!(gateway.capabilities, Capabilities::Declared(ref list) if list.len() == 1));
    assert_eq!(
        policy_of("plain"),
        crate::config::route::RoutePolicy::default()
    );
}

/// The configuration a reload test starts from, with `providers` defined and
/// its state kept under `state`.
fn reloadable(
    state: &std::path::Path,
    providers: &serde_json::Value,
) -> crate::config::schema::Config {
    validate_config(&json!({
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": { "provider": "first", "providers": providers },
        "projectRoot": "/tmp/p",
        "stateDir": state.display().to_string(),
        "sandbox": {
            "egress": { "mode": "proxy", "allow": ["*"], "allowInternal": true },
        },
    }))
    .expect("resolves")
}

/// A reload puts the new file's broker routes in force for the next launch,
/// and leaves the backend and image the probe checked as they were.
#[tokio::test]
async fn a_reload_replaces_the_routes_and_keeps_the_probed_backend() {
    use crate::config::schema::SandboxBackend;
    use crate::sandbox::backend::{LaunchSettings, LiveSettings};

    let state = tempfile::tempdir().expect("a temporary directory");
    let started = reloadable(
        state.path(),
        &json!({ "first": { "baseUrl": "http://127.0.0.1:8080", "credential": "k" } }),
    );
    let settings = LiveSettings::new(LaunchSettings {
        sandbox: started.sandbox.clone(),
        broker: None,
        built_in: std::collections::BTreeMap::new(),
    });
    let mut now = reloadable(
        state.path(),
        &json!({
            "first": { "baseUrl": "http://127.0.0.1:8080", "credential": "k" },
            "zai-proxy": {
                "baseUrl": "http://127.0.0.1:8081",
                "kind": "anthropic",
                "credential": "z",
                "models": [{ "id": "glm-5.3-flash" }],
            },
        }),
    );
    now.sandbox.backend = SandboxBackend::Podman;
    now.sandbox.image = "another".to_owned();
    now.sandbox.memory = "8g".to_owned();
    let log = Logger::new(LogFields::new(), Arc::new(|_level, _line| {}));

    reload_launch_settings(&now, &settings, None, &log).await;

    let current = settings.get();
    let routed: Vec<&str> = current
        .broker
        .as_ref()
        .expect("a broker under proxy mode")
        .providers
        .iter()
        .map(|provider| provider.name.as_str())
        .collect();
    assert_eq!(routed, ["first", "zai-proxy"]);
    assert_eq!(current.sandbox.backend, started.sandbox.backend);
    assert_eq!(current.sandbox.image, started.sandbox.image);
    assert_eq!(current.sandbox.memory, "8g");
    assert_eq!(
        fixed_until_restart(&started, &now),
        ["sandbox.backend", "sandbox.image"]
    );
}

/// The role, the fleet, and the chat budgets are read once at startup, so a
/// reload that changes them says they wait for a restart.
#[test]
fn role_fleet_and_chat_budgets_wait_for_a_restart() {
    let state = tempfile::tempdir().expect("a temporary directory");
    let started = reloadable(
        state.path(),
        &json!({ "first": { "baseUrl": "http://127.0.0.1:8080", "credential": "k" } }),
    );
    let mut now = started.clone();
    now.role = crate::config::schema::Role::Head;
    now.fleet = Some(crate::config::schema::FleetConfig {
        epoch: 2,
        nodes: Vec::new(),
    });
    let chat = now.chat.as_mut().expect("the fixture serves chat");
    chat.request_budget.rate *= 2.0;
    chat.identify_floor += 1;

    let fixed = fixed_until_restart(&started, &now);

    assert!(fixed.contains(&"role"), "{fixed:?}");
    assert!(fixed.contains(&"fleet"), "{fixed:?}");
    assert!(fixed.contains(&"chat.requestBudget"), "{fixed:?}");
    assert!(fixed.contains(&"chat.identifyFloor"), "{fixed:?}");
}

#[test]
fn forge_changes_are_reported_as_affecting_startup_components() {
    let state = tempfile::tempdir().expect("a temporary directory");
    let started = reloadable(
        state.path(),
        &json!({ "first": { "baseUrl": "http://127.0.0.1:8080", "credential": "k" } }),
    );
    let mut now = started.clone();
    let forge = crate::config::schema::ForgeConfig {
        kind: crate::config::schema::ForgeKind::Github,
        url: None,
        token: "secret-token".to_owned(),
        user_name: "user".to_owned(),
        user_email: "user@example.com".to_owned(),
        trigger: None,
        app: None,
    };
    assert!(fixed_until_restart(&started, &now).is_empty());
    now.forge = Some(forge);
    assert_eq!(fixed_until_restart(&started, &now), ["forge"]);
    let with_forge = now.clone();
    now.forge.as_mut().unwrap().token = "another-secret".to_owned();
    assert_eq!(fixed_until_restart(&with_forge, &now), ["forge"]);
    now.forge = with_forge.forge.clone();
    now.forge.as_mut().unwrap().trigger = Some(crate::config::schema::ForgeTrigger {
        allowed_users: vec!["operator".to_owned()],
        repositories: vec![],
        on_mention: true,
        on_assign: true,
    });
    assert_eq!(fixed_until_restart(&with_forge, &now), ["forge"]);
    now.forge = None;
    assert_eq!(fixed_until_restart(&with_forge, &now), ["forge"]);
    assert!(fixed_until_restart(&started, &now).is_empty());
}

/// The configuration a root reload test starts from, with one provider.
fn rooted(state: &std::path::Path) -> crate::config::schema::Config {
    reloadable(
        state,
        &json!({ "first": { "baseUrl": "http://127.0.0.1:8080", "credential": "k" } }),
    )
}

/// A storage section with the named roots and their draining flags.
fn storage(
    primary_draining: bool,
    roots: &[(&str, &str, bool)],
) -> crate::config::schema::StorageConfig {
    crate::config::schema::StorageConfig {
        primary_draining,
        roots: roots
            .iter()
            .map(
                |(project_root, state_dir, draining)| crate::config::schema::StorageRoot {
                    project_root: (*project_root).to_owned(),
                    state_dir: (*state_dir).to_owned(),
                    draining: *draining,
                },
            )
            .collect(),
    }
}

#[test]
fn a_project_root_change_is_reported_as_a_restart_change() {
    let state = tempfile::tempdir().expect("a temporary directory");
    let started = rooted(state.path());
    let mut now = started.clone();
    now.project_root = "/tmp/another-project-root".to_owned();

    assert_eq!(fixed_until_restart(&started, &now), ["projectRoot"]);
}

#[test]
fn adding_or_removing_storage_is_reported_as_a_restart_change() {
    let state = tempfile::tempdir().expect("a temporary directory");
    let started = rooted(state.path());
    let mut added = started.clone();
    added.storage = Some(storage(false, &[]));

    assert_eq!(fixed_until_restart(&started, &added), ["storage.roots"]);
    assert_eq!(fixed_until_restart(&added, &started), ["storage.roots"]);
}

#[test]
fn changing_the_root_set_is_reported_as_a_restart_change() {
    let state = tempfile::tempdir().expect("a temporary directory");
    let mut started = rooted(state.path());
    started.storage = Some(storage(
        false,
        &[
            ("/srv/a/projects", "/srv/a/state", false),
            ("/srv/b/projects", "/srv/b/state", false),
        ],
    ));

    let mut removed = started.clone();
    removed.storage = Some(storage(
        false,
        &[("/srv/a/projects", "/srv/a/state", false)],
    ));
    assert_eq!(fixed_until_restart(&started, &removed), ["storage.roots"]);

    let mut added = started.clone();
    added.storage = Some(storage(
        false,
        &[
            ("/srv/a/projects", "/srv/a/state", false),
            ("/srv/b/projects", "/srv/b/state", false),
            ("/srv/c/projects", "/srv/c/state", false),
        ],
    ));
    assert_eq!(fixed_until_restart(&started, &added), ["storage.roots"]);

    let mut reordered = started.clone();
    reordered.storage = Some(storage(
        false,
        &[
            ("/srv/b/projects", "/srv/b/state", false),
            ("/srv/a/projects", "/srv/a/state", false),
        ],
    ));
    assert_eq!(fixed_until_restart(&started, &reordered), ["storage.roots"]);

    let mut moved = started.clone();
    moved.storage = Some(storage(
        false,
        &[
            ("/srv/a/projects", "/srv/a/state", false),
            ("/srv/b/projects", "/srv/b/state-moved", false),
        ],
    ));
    assert_eq!(fixed_until_restart(&started, &moved), ["storage.roots"]);

    let mut project_moved = started.clone();
    project_moved.storage = Some(storage(
        false,
        &[
            ("/srv/a/projects", "/srv/a/state", false),
            ("/srv/b/projects-moved", "/srv/b/state", false),
        ],
    ));
    assert_eq!(
        fixed_until_restart(&started, &project_moved),
        ["storage.roots"]
    );
}

#[test]
fn changing_only_a_roots_draining_flag_is_not_a_restart_change() {
    let state = tempfile::tempdir().expect("a temporary directory");
    let mut started = rooted(state.path());
    started.storage = Some(storage(
        false,
        &[("/srv/a/projects", "/srv/a/state", false)],
    ));
    let mut now = started.clone();
    now.storage = Some(storage(false, &[("/srv/a/projects", "/srv/a/state", true)]));

    assert!(fixed_until_restart(&started, &now).is_empty());
}

#[test]
fn changing_only_primary_draining_is_not_a_restart_change() {
    let state = tempfile::tempdir().expect("a temporary directory");
    let mut started = rooted(state.path());
    started.storage = Some(storage(
        false,
        &[("/srv/a/projects", "/srv/a/state", false)],
    ));
    let mut now = started.clone();
    now.storage = Some(storage(true, &[("/srv/a/projects", "/srv/a/state", false)]));

    assert!(fixed_until_restart(&started, &now).is_empty());
}
