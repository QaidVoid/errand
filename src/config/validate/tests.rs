//! Tests for validation, ported from `validate_test.ts`.

use serde_json::{Value, json};

use super::validate_config;
use crate::config::schema::EgressMode;
use crate::config::schema::{ConfigError, ForgeKind, Role, defaults};

fn valid(overrides: Value) -> Value {
    let mut base = json!({
        "chat": {
            "token": "a.token.value",
            "channelId": "111222333444555666",
            "allowedUserIds": ["777888999000111222"],
        },
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
            },
        },
        "projectRoot": "/tmp/errand/projects",
        "stateDir": "/tmp/errand/state",
    });
    let Value::Object(fields) = &mut base else {
        unreachable!()
    };
    let Value::Object(overrides) = overrides else {
        unreachable!()
    };
    for (key, value) in overrides {
        fields.insert(key, value);
    }
    base
}

fn problems_of(raw: &Value) -> Vec<String> {
    match validate_config(raw) {
        Err(ConfigError { problems }) => problems,
        Ok(_) => panic!("the configuration was expected to be refused"),
    }
}

fn problems_contain(raw: &Value, needle: &str) -> bool {
    problems_of(raw)
        .iter()
        .any(|problem| problem.contains(needle))
}

#[test]
fn an_omitted_role_keeps_the_combined_shape_of_existing_configurations() {
    let config = validate_config(&valid(json!({})))
        .expect("an existing file with chat and a provider key resolves");

    assert_eq!(config.role, Role::Combined);
    assert!(config.chat.is_some());
}

#[test]
fn a_file_can_name_the_combined_role() {
    let config = validate_config(&valid(json!({ "role": "combined" })))
        .expect("an explicit combined role resolves");

    assert_eq!(config.role, Role::Combined);
}

/// The head half of the split: chat present, no provider key.
fn a_head() -> Value {
    valid(json!({
        "role": "head",
        "agent": {
            "provider": "anthropic",
            "providers": { "anthropic": { "models": [{ "id": "m" }] } },
        },
    }))
}

/// The node half of the split: a provider key, no chat.
fn a_node() -> Value {
    json!({
        "role": "node",
        "agent": {
            "provider": "anthropic",
            "providers": { "anthropic": { "credential": "secret-value" } },
        },
        "projectRoot": "/tmp/errand/projects",
        "stateDir": "/tmp/errand/state",
    })
}

#[test]
fn both_roles_parse_from_the_file() {
    for (raw, written) in [(a_head(), "head"), (a_node(), "node")] {
        let config =
            validate_config(&raw).unwrap_or_else(|error| panic!("{written} resolves: {error}"));
        assert_eq!(config.role.to_string(), written);
    }
}

#[test]
fn a_valid_head_is_accepted() {
    let config = validate_config(&a_head()).expect("a head resolves");

    assert_eq!(config.role, Role::Head);
    assert!(config.chat.is_some());
}

#[test]
fn a_valid_node_is_accepted() {
    let config = validate_config(&a_node()).expect("a node resolves");

    assert_eq!(config.role, Role::Node);
    assert_eq!(config.chat, None);
}

#[test]
fn a_head_with_a_provider_credential_is_refused() {
    let problems = problems_of(&valid(json!({ "role": "head" })));

    assert!(
        problems.iter().any(|problem| problem
            .contains("config.role is head, which refuses agent.providers.anthropic.credential")
            && problem.contains("set config.role to combined")),
        "{problems:?}"
    );
}

#[test]
fn a_node_with_chat_is_refused() {
    let mut node = a_node();
    node["chat"] = json!({
        "token": "a.token.value",
        "channelId": "111222333444555666",
        "allowedUserIds": ["777888999000111222"],
    });

    assert!(problems_contain(
        &node,
        "config.role is node, which refuses chat"
    ));
}

#[test]
fn a_node_without_a_provider_credential_is_refused() {
    let raw = json!({
        "role": "node",
        "agent": {
            "provider": "anthropic",
            "providers": { "anthropic": { "models": [{ "id": "m" }] } },
        },
        "projectRoot": "/tmp/errand/projects",
        "stateDir": "/tmp/errand/state",
    });

    assert!(problems_contain(
        &raw,
        "config.role is node, which requires a provider credential"
    ));
}

#[test]
fn head_and_node_problems_are_reported_together() {
    let problems = problems_of(&valid(json!({
        "role": "head",
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credential": "secret-value" },
                "other": { "credential": "other-secret" },
            },
        },
    })));
    let said = problems.join("\n");

    assert!(
        said.contains("agent.providers.anthropic.credential"),
        "{said}"
    );
    assert!(said.contains("agent.providers.other.credential"), "{said}");
}

#[test]
fn an_explicit_head_without_chat_is_refused() {
    let raw = json!({
        "role": "head",
        "agent": {
            "provider": "anthropic",
            "providers": { "anthropic": { "models": [{ "id": "m" }] } },
        },
        "projectRoot": "/tmp/errand/projects",
        "stateDir": "/tmp/errand/state",
    });

    assert!(problems_contain(
        &raw,
        "config.role is head, which requires chat"
    ));
}

#[test]
fn an_unknown_role_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "role": "gateway" })),
        "config.role must be one of combined, head, node"
    ));
    assert!(problems_contain(
        &valid(json!({ "role": 7 })),
        "config.role must be one of combined, head, node"
    ));
}

#[test]
fn a_minimal_file_resolves_with_the_documented_defaults_filled_in() {
    let config = validate_config(&valid(json!({}))).expect("a minimal file resolves");

    assert_eq!(
        config.chat.as_ref().expect("chat is configured").channel_id,
        "111222333444555666"
    );
    assert_eq!(config.agent.model, None);
    assert_eq!(config.sandbox.backend, defaults::BACKEND);
    assert_eq!(
        config.limits.max_concurrent_turns,
        defaults::MAX_CONCURRENT_TURNS
    );
    assert_eq!(config.timeouts.idle_ms, defaults::IDLE_MS);
    assert_eq!(
        config.timeouts.provider_connect_ms,
        defaults::PROVIDER_CONNECT_MS
    );
    assert_eq!(
        config
            .chat
            .as_ref()
            .expect("chat is configured")
            .blocked_user_ids,
        Vec::<String>::new()
    );
    assert_eq!(
        config.agent.max_provider_retries,
        defaults::MAX_PROVIDER_RETRIES
    );
}

#[test]
fn the_agent_retry_count_is_taken_from_the_file_and_checked() {
    let agent = json!({
        "provider": "anthropic",
        "providers": {
            "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
        },
        "maxProviderRetries": 3,
    });
    let config =
        validate_config(&valid(json!({ "agent": agent }))).expect("a retry count is accepted");
    assert_eq!(config.agent.max_provider_retries, 3);

    let refused = json!({
        "provider": "anthropic",
        "providers": {
            "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
        },
        "maxProviderRetries": 0,
    });
    assert!(problems_contain(
        &valid(json!({ "agent": refused })),
        "agent.maxProviderRetries must be a number greater than zero"
    ));
}

#[test]
fn chat_request_budget_defaults_to_the_configured_amounts() {
    let config = validate_config(&valid(json!({}))).expect("a minimal file resolves");

    assert_eq!(
        config
            .chat
            .as_ref()
            .expect("chat is configured")
            .request_budget
            .rate
            .to_bits(),
        defaults::CHAT_REQUEST_BUDGET_RATE.to_bits()
    );
    assert_eq!(
        config
            .chat
            .as_ref()
            .expect("chat is configured")
            .request_budget
            .burst
            .to_bits(),
        defaults::CHAT_REQUEST_BUDGET_BURST.to_bits()
    );
    assert_eq!(
        config
            .chat
            .as_ref()
            .expect("chat is configured")
            .request_budget
            .start_rate
            .to_bits(),
        defaults::CHAT_REQUEST_BUDGET_START_RATE.to_bits()
    );
    assert_eq!(
        config
            .chat
            .as_ref()
            .expect("chat is configured")
            .request_budget
            .invalid_request_threshold,
        defaults::INVALID_REQUEST_THRESHOLD
    );
}

#[test]
fn chat_request_budget_accepts_written_amounts() {
    let config = validate_config(&valid(json!({
        "chat": {
            "token": "a.token.value",
            "channelId": "111222333444555666",
            "allowedUserIds": ["777888999000111222"],
            "requestBudget": {
                "rate": 10.5,
                "burst": 20,
                "startRate": 2,
                "invalidRequestThreshold": 300,
            },
        },
    })))
    .expect("the budget resolves");

    assert_eq!(
        config
            .chat
            .as_ref()
            .expect("chat is configured")
            .request_budget
            .rate
            .to_bits(),
        10.5_f64.to_bits()
    );
    assert_eq!(
        config
            .chat
            .as_ref()
            .expect("chat is configured")
            .request_budget
            .burst
            .to_bits(),
        20.0_f64.to_bits()
    );
    assert_eq!(
        config
            .chat
            .as_ref()
            .expect("chat is configured")
            .request_budget
            .start_rate
            .to_bits(),
        2.0_f64.to_bits()
    );
    assert_eq!(
        config
            .chat
            .as_ref()
            .expect("chat is configured")
            .request_budget
            .invalid_request_threshold,
        300
    );
}

#[test]
fn chat_request_budget_refuses_non_positive_or_non_finite_amounts() {
    for (key, bad) in [
        ("rate", json!(0)),
        ("rate", json!(-1)),
        ("rate", json!("fast")),
        ("burst", json!(0)),
        ("burst", json!(null)),
        ("startRate", json!(-2.5)),
        ("startRate", json!("5")),
        ("startRate", json!(1e-300)),
        ("invalidRequestThreshold", json!(0)),
        ("invalidRequestThreshold", json!(-1)),
        ("invalidRequestThreshold", json!(2.5)),
        ("invalidRequestThreshold", json!("800")),
    ] {
        let problems = problems_of(&valid(json!({
            "chat": { "requestBudget": { key: bad } },
        })));
        let at = format!("chat.requestBudget.{key} ");
        assert!(
            problems.iter().any(|problem| problem.starts_with(&at)),
            "{key} {bad} was not refused: {problems:?}"
        );
    }
}

#[test]
fn identify_floor_defaults_to_the_configured_count() {
    let config = validate_config(&valid(json!({}))).expect("a minimal file resolves");

    assert_eq!(
        config
            .chat
            .as_ref()
            .expect("chat is configured")
            .identify_floor,
        defaults::IDENTIFY_FLOOR
    );
}

#[test]
fn identify_floor_accepts_a_written_count_and_zero() {
    let at = |floor| {
        validate_config(&valid(json!({
            "chat": {
                "token": "a.token.value",
                "channelId": "111222333444555666",
                "allowedUserIds": ["777888999000111222"],
                "identifyFloor": floor,
            },
        })))
        .expect("the floor resolves")
        .chat
        .expect("chat is configured")
        .identify_floor
    };
    assert_eq!(at(json!(1)), 1);
    assert_eq!(at(json!(0)), 0, "zero turns the refusal off");
    assert_eq!(at(json!(40)), 40);
}

#[test]
fn identify_floor_refuses_negative_fractional_and_unreadable_counts() {
    for bad in [json!(-1), json!(1.5), json!("5"), json!(null), json!(true)] {
        let problems = problems_of(&valid(json!({
            "chat": {
                "token": "a.token.value",
                "channelId": "111222333444555666",
                "allowedUserIds": ["777888999000111222"],
                "identifyFloor": bad,
            },
        })));
        assert!(
            problems.iter().any(|p| p.starts_with("chat.identifyFloor")),
            "{bad} was not refused: {problems:?}"
        );
    }
}

#[test]
fn chat_request_budget_refuses_unknown_keys_and_non_objects() {
    assert!(problems_contain(
        &valid(json!({ "chat": { "requestBudget": { "cepacity": 1 } } })),
        "chat.requestBudget.cepacity is not a setting"
    ));
    assert!(problems_contain(
        &valid(json!({ "chat": { "requestBudget": 40 } })),
        "chat.requestBudget must be an object"
    ));
}

#[test]
fn every_problem_is_reported_not_only_the_first() {
    let problems = problems_of(&json!({ "chat": {}, "agent": {} }));

    assert!(problems.len() > 3);
    let said = problems.join("\n");
    assert!(said.contains("chat.token"));
    assert!(said.contains("agent.provider"));
    assert!(said.contains("projectRoot"));
}

/// A setting that takes no effect is worse than one that is rejected: the
/// daemon then runs without a guarantee somebody believes they configured.
#[test]
fn a_misspelled_setting_is_refused_rather_than_ignored() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "requireFullEnforcment": false } })),
        "sandbox.requireFullEnforcment is not a setting"
    ));

    assert!(problems_contain(
        &valid(json!({ "projectRooot": "/tmp/x" })),
        "config.projectRooot is not a setting"
    ));
}

/// A file without chat starts no gateway and needs none of the channel's
/// token, channel id or allowlist, or the request budget that paces it.
#[test]
fn a_file_without_chat_needs_no_channel_settings() {
    let raw = json!({
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credential": "secret-value" },
            },
        },
        "projectRoot": "/tmp/errand/projects",
        "stateDir": "/tmp/errand/state",
    });

    let config = validate_config(&raw).expect("a file without chat is accepted");
    assert_eq!(config.chat, None);
}

/// A file that names chat still needs every setting a gateway runs on.
#[test]
fn a_file_that_names_chat_still_needs_a_token_channel_and_allowlist() {
    let problems = problems_of(&json!({
        "chat": {},
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credential": "secret-value" },
            },
        },
        "projectRoot": "/tmp/errand/projects",
        "stateDir": "/tmp/errand/state",
    }));
    let said = problems.join("\n");
    assert!(said.contains("chat.token"), "{said}");
    assert!(said.contains("chat.channelId"), "{said}");
    assert!(said.contains("chat.allowedUserIds"), "{said}");
}

#[test]
fn an_empty_allowlist_refuses_to_start_rather_than_admitting_everyone() {
    assert!(problems_contain(
        &valid(
            json!({ "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": [] } })
        ),
        "allow-everyone"
    ));
}

#[test]
fn paths_must_be_absolute_and_neither_may_sit_inside_the_other() {
    assert!(problems_contain(
        &valid(json!({ "projectRoot": "./projects" })),
        "projectRoot must be an absolute path"
    ));
    assert!(problems_contain(
        &valid(json!({ "projectRoot": "/tmp/same", "stateDir": "/tmp/same" })),
        "must be separate directories"
    ));
    // The record directory is `{stateDir}.record`, kept out of the agent's
    // write grant on purpose. State inside the project puts it back in.
    assert!(problems_contain(
        &valid(json!({ "projectRoot": "/tmp/work", "stateDir": "/tmp/work/state" })),
        "must be separate directories"
    ));
    // The other way round is no better: the project would be inside the
    // state directory a session is also given.
    assert!(problems_contain(
        &valid(json!({ "projectRoot": "/tmp/state/projects", "stateDir": "/tmp/state" })),
        "must be separate directories"
    ));
    // A sibling whose name merely starts with the other's is fine.
    assert!(
        validate_config(&valid(
            json!({ "projectRoot": "/tmp/work", "stateDir": "/tmp/workspace" })
        ))
        .is_ok(),
        "a sibling is not a nesting"
    );
}

#[test]
fn sizes_and_counts_are_checked_so_a_typo_cannot_become_a_limit() {
    let problems = problems_of(&valid(json!({
        "sandbox": { "memory": "four gigs", "cpus": 0 },
        "limits": { "maxQueueLength": -3 },
    })));

    let said = problems.join("\n");
    assert!(said.contains("sandbox.memory must be a size"));
    assert!(said.contains("sandbox.cpus must be a number greater than zero"));
    assert!(said.contains("limits.maxQueueLength"));
}

#[test]
fn attachment_hosts_default_to_the_chat_service_cdn() {
    let config = validate_config(&valid(json!({}))).expect("a minimal file resolves");

    assert_eq!(
        config.limits.allowed_attachment_hosts,
        vec![
            "cdn.discordapp.com".to_owned(),
            "media.discordapp.net".to_owned(),
        ]
    );
}

#[test]
fn attachment_hosts_are_accepted_case_insensitively_and_lower_cased() {
    let config = validate_config(&valid(json!({
        "limits": { "allowedAttachmentHosts": ["CDN.DiscordApp.com", "FILES.EXAMPLE.NET"] },
    })))
    .expect("host names resolve");

    assert_eq!(
        config.limits.allowed_attachment_hosts,
        vec![
            "cdn.discordapp.com".to_owned(),
            "files.example.net".to_owned(),
        ]
    );
}

#[test]
fn an_empty_attachment_host_list_refuses_every_host() {
    let config = validate_config(&valid(json!({
        "limits": { "allowedAttachmentHosts": [] },
    })))
    .expect("an empty list resolves");

    assert!(config.limits.allowed_attachment_hosts.is_empty());
}

#[test]
fn malformed_attachment_hosts_are_refused_with_the_key_named() {
    for bad in [
        "https://cdn.discordapp.com/x",
        "cdn.discordapp.com/x",
        "evil.com:443",
        "",
        "x",
    ] {
        let problems = problems_of(&valid(json!({
            "limits": { "allowedAttachmentHosts": [bad] },
        })));
        assert!(
            problems.iter().any(|problem| {
                problem.contains("limits.allowedAttachmentHosts")
                    && problem.contains("is not a hostname")
            }),
            "{bad} was not named: {problems:?}"
        );
    }

    assert!(problems_contain(
        &valid(json!({ "limits": { "allowedAttachmentHosts": "cdn.discordapp.com" } })),
        "limits.allowedAttachmentHosts must be a list of hostnames"
    ));
    assert!(problems_contain(
        &valid(json!({ "limits": { "allowedAttachmentHosts": [3] } })),
        "limits.allowedAttachmentHosts entry 3 is not a hostname"
    ));
}

#[test]
fn a_backend_that_does_not_exist_is_named_with_the_ones_that_do() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "backend": "docker" } })),
        "sandbox.backend must be one of podman, bailey, incus"
    ));
}

#[test]
fn the_incus_block_has_its_own_defaults() {
    let config = validate_config(&valid(json!({}))).expect("a minimal file resolves");
    assert_eq!(config.sandbox.incus.project, defaults::INCUS_PROJECT);
    assert_eq!(config.sandbox.incus.image, defaults::INCUS_IMAGE);
    assert_eq!(config.sandbox.incus.golden, None);
    assert_eq!(config.sandbox.incus.root_size, defaults::INCUS_ROOT_SIZE);
    assert_eq!(config.sandbox.incus.guest_uid, defaults::INCUS_GUEST_UID);
}

#[test]
fn the_incus_image_does_not_inherit_the_podman_image() {
    let config = validate_config(&valid(json!({
        "sandbox": {
            "backend": "incus",
            "image": "localhost/podman-only:latest",
            "incus": { "project": "mine" },
        },
    })))
    .expect("the file resolves");

    assert_eq!(config.sandbox.image, "localhost/podman-only:latest");
    assert_eq!(config.sandbox.incus.image, defaults::INCUS_IMAGE);
    assert_eq!(config.sandbox.incus.project, "mine");
}

#[test]
fn an_unknown_incus_setting_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "incus": { "projekt": "errand" } } })),
        "sandbox.incus.projekt is not a setting"
    ));
}

#[test]
fn a_guest_uid_a_guest_cannot_hold_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "incus": { "guestUid": 70000 } } })),
        "sandbox.incus.guestUid must be a uid a guest can hold"
    ));
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "incus": { "guestUid": 0 } } })),
        "sandbox.incus.guestUid must be a number greater than zero"
    ));
}

#[test]
fn an_incus_root_size_must_be_a_size() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "incus": { "rootSize": "large" } } })),
        "sandbox.incus.rootSize must be a size"
    ));
}

#[test]
fn incus_settings_under_another_backend_are_accepted() {
    let config = validate_config(&valid(json!({
        "sandbox": { "backend": "podman", "incus": { "project": "mine" } },
    })))
    .expect("the file resolves");
    assert_eq!(config.sandbox.incus.project, "mine");
}

#[test]
fn anything_that_is_not_an_object_is_refused_with_one_clear_reason() {
    assert_eq!(
        problems_of(&json!([1, 2, 3])),
        vec!["the configuration file must contain a JSON object"]
    );
    assert_eq!(
        problems_of(&json!("nope")),
        vec!["the configuration file must contain a JSON object"]
    );
}

/// Inert under bailey, required under podman, and validated the same either way.
#[test]
fn the_container_image_defaults_and_is_refused_when_it_is_not_a_name() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert_eq!(config.sandbox.image, defaults::IMAGE);

    let config = validate_config(&valid(
        json!({ "sandbox": { "image": "localhost/mine:v2" } }),
    ))
    .expect("resolves");
    assert_eq!(config.sandbox.image, "localhost/mine:v2");

    assert!(problems_contain(
        &valid(json!({ "sandbox": { "image": 7 } })),
        "sandbox.image must be a non-empty string"
    ));
}

#[test]
fn a_daemon_with_no_github_identity_is_configured_not_broken() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert_eq!(config.forge, None);
}

#[test]
fn a_github_identity_is_taken_whole() {
    let github = validate_config(&valid(json!({
        "github": { "token": "ghp-value", "userName": "errand-bot", "userEmail": "bot@example.com" },
    })))
    .expect("resolves")
    .forge;

    assert_eq!(
        github.as_ref().map(|github| github.user_name.as_str()),
        Some("errand-bot")
    );
    assert_eq!(
        github.as_ref().map(|github| github.token.as_str()),
        Some("ghp-value")
    );
}

/// Pushing as half an identity is worse than not being able to push.
#[test]
fn a_github_section_missing_a_field_is_refused_not_half_filled() {
    let problems = problems_of(&valid(json!({ "github": { "token": "ghp-value" } }))).join("\n");

    assert!(problems.contains("github.userName is required"));
    assert!(problems.contains("github.userEmail is required"));
}

/// The generic spelling is read into the same identity, and says which forge
/// it is. Naming no forge leaves GitHub, since the section was named for it
/// before `forge` existed.
#[test]
fn a_forge_section_is_read_whole_and_says_its_kind() {
    let github = validate_config(&valid(json!({
        "forge": { "type": "github", "token": "ghp-value", "userName": "n", "userEmail": "e" },
    })))
    .expect("resolves")
    .forge
    .expect("a forge");
    assert_eq!(github.kind, ForgeKind::Github);
    assert_eq!(github.url, None);

    let left_unnamed = validate_config(&valid(json!({
        "forge": { "token": "ghp-value", "userName": "n", "userEmail": "e" },
    })))
    .expect("resolves")
    .forge
    .expect("a forge");
    assert_eq!(left_unnamed.kind, ForgeKind::Github);

    let forgejo = validate_config(&valid(json!({
        "forge": {
            "type": "forgejo",
            "url": "https://forge.example.com",
            "token": "forge-value",
            "userName": "n",
            "userEmail": "e",
        },
    })))
    .expect("resolves")
    .forge
    .expect("a forge");
    assert_eq!(forgejo.kind, ForgeKind::Forgejo);
    assert_eq!(forgejo.url.as_deref(), Some("https://forge.example.com"));
}

/// A Forgejo forge exists at an address, which the daemon reaches the API and
/// clones through, so it refuses a forge of that kind that names none, or a
/// trailing query a clone address could never carry.
#[test]
fn a_forgejo_forge_names_a_plausible_instance() {
    let problems = |extra: Value| {
        problems_of(&valid(json!({
            "forge": json!({ "type": "forgejo", "userName": "n", "userEmail": "e", "token": "forge-value" }).as_object().map(|fields| {
                let mut all = fields.clone();
                if let Some(extra) = extra.as_object() {
                    all.extend(extra.clone());
                }
                all
            }).unwrap_or_default(),
        })))
        .join("\n")
    };

    assert!(problems(json!({})).contains("forge.url is required for a Forgejo forge"));
    assert!(problems(json!({ "url": "forge.example.com" })).contains("must start with its scheme"));
    assert!(
        problems(json!({ "url": "ftp://forge.example.com" })).contains("must be an http or https")
    );
    assert!(
        problems(json!({ "url": "https://forge.example.com/?page=1" }))
            .contains("a query or a fragment has no place")
    );
    assert!(problems(json!({ "url": 7 })).contains("forge.url must be the instance's address"));
}

/// A GitHub App is minted from, not configured onto, a Forgejo forge: the
/// section is refused whole rather than read and quietly ignored.
#[test]
fn a_forgejo_forge_takes_no_app() {
    let problems = problems_of(&valid(json!({
        "forge": {
            "type": "forgejo",
            "url": "https://forge.example.com",
            "token": "forge-value",
            "userName": "n",
            "userEmail": "e",
            "app": { "appId": 1, "installationId": 2, "privateKeyPath": "/p.pem" },
        },
    })))
    .join("\n");

    assert!(problems.contains("forge.app"), "{problems}");
}

/// The forge is configured once: both spellings together is a contradiction,
/// whichever order they were written in.
#[test]
fn the_forge_is_named_once_under_one_spelling() {
    let problems = problems_of(&valid(json!({
        "github": { "token": "ghp-value", "userName": "n", "userEmail": "e" },
        "forge": { "type": "github", "token": "ghp-value", "userName": "n", "userEmail": "e" },
    })))
    .join("\n");

    assert!(problems.contains("forge and github cannot both be set"));
}

/// The deprecated spelling still works, and says so where an operator reads.
#[test]
fn the_github_spelling_is_warned_as_deprecated() {
    let warnings = crate::config::validate::forge_deprecations(&valid(json!({
        "github": { "token": "ghp-value", "userName": "n", "userEmail": "e" },
    })));
    assert_eq!(warnings.len(), 1, "{}", warnings.join("\n"));

    let renamed = crate::config::validate::forge_deprecations(&valid(json!({
        "forge": { "type": "github", "token": "ghp-value", "userName": "n", "userEmail": "e" },
    })));
    assert!(renamed.is_empty());

    let unconfigured = crate::config::validate::forge_deprecations(&valid(json!({})));
    assert!(unconfigured.is_empty());
}

#[test]
fn a_misspelled_github_setting_is_refused_like_any_other() {
    assert!(problems_contain(
        &valid(json!({
            "github": { "token": "github-token", "userName": "n", "userEmail": "e", "userNmae": "typo" },
        })),
        "github.userNmae is not a setting"
    ));
}

#[test]
fn what_reaches_a_thread_has_documented_defaults() {
    let config = validate_config(&valid(json!({}))).expect("resolves");

    assert_eq!(
        config.output.forward_tool_output,
        defaults::FORWARD_TOOL_OUTPUT
    );
    assert_eq!(
        config.output.max_tool_output_chars,
        defaults::MAX_TOOL_OUTPUT_CHARS
    );
    assert_eq!(
        config.output.max_attachment_bytes,
        defaults::MAX_ATTACHMENT_BYTES
    );
    assert_eq!(
        config.output.max_attachments_per_message,
        defaults::MAX_ATTACHMENTS_PER_MESSAGE
    );
    assert_eq!(config.output.max_upload_bytes, defaults::MAX_UPLOAD_BYTES);
    assert_eq!(config.output.post_diffs, defaults::POST_DIFFS);
    assert_eq!(config.output.post_images, defaults::POST_IMAGES);
}

#[test]
fn what_reaches_a_thread_can_be_turned_up_or_down() {
    let config = validate_config(&valid(json!({
        "output": { "forwardToolOutput": true, "postDiffs": false, "postImages": false, "maxToolOutputChars": 4000, "maxUploadBytes": 8_388_608 },
    })))
    .expect("resolves");

    assert!(config.output.forward_tool_output);
    assert!(!config.output.post_diffs);
    assert!(!config.output.post_images);
    assert_eq!(config.output.max_tool_output_chars, 4000);
    assert_eq!(config.output.max_upload_bytes, 8_388_608);
    assert_eq!(
        config.output.max_attachments_per_message,
        defaults::MAX_ATTACHMENTS_PER_MESSAGE
    );
}

#[test]
fn an_output_limit_that_is_not_a_number_is_refused() {
    let problems = problems_of(&valid(json!({
        "output": { "maxAttachmentBytes": "5mb", "postDiffs": "yes" },
    })))
    .join("\n");

    assert!(problems.contains("output.maxAttachmentBytes must be a number"));
    assert!(problems.contains("output.postDiffs must be true or false"));
}

/// Silence about a command that turns the machine off means nobody.
#[test]
fn nobody_may_power_off_the_host_unless_somebody_is_named() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert_eq!(config.shutdown.allowed_user_ids, Vec::<String>::new());

    let config = validate_config(&valid(json!({ "shutdown": { "allowedUserIds": ["777"] } })))
        .expect("resolves");
    assert_eq!(config.shutdown.allowed_user_ids, vec!["777"]);
}

#[test]
fn a_shutdown_list_that_is_not_a_list_of_accounts_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "shutdown": { "allowedUserIds": "everyone" } })),
        "shutdown.allowedUserIds must be a list of account ids"
    ));
}

#[test]
fn a_daemon_with_no_interface_configured_serves_none() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert_eq!(config.web, None);
}

#[test]
fn an_interface_takes_its_address_port_and_role() {
    let web = validate_config(&valid(json!({
        "web": { "host": "100.64.0.2", "port": 9000, "observer": true,
                 "publicUrl": "https://errand.example" },
    })))
    .expect("resolves")
    .web;

    assert_eq!(
        web.as_ref().map(|web| web.host.as_str()),
        Some("100.64.0.2")
    );
    assert_eq!(web.as_ref().map(|web| web.port), Some(9000));
    assert_eq!(web.as_ref().map(|web| web.observer), Some(true));
    assert_eq!(
        web.and_then(|web| web.public_url),
        Some("https://errand.example".to_owned())
    );
}

/// A public address with nobody logging in would hand the operator's
/// authority to anyone who found it, so it has to say which it means.
#[test]
fn a_public_interface_must_log_people_in_or_only_watch() {
    let open = validate_config(&valid(json!({
        "web": { "publicUrl": "https://errand.example" },
    })));
    let problems = open.expect_err("refused").problems;
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("set web.login")),
        "{problems:?}"
    );

    for safe in [
        json!({ "publicUrl": "https://errand.example", "observer": true }),
        json!({
            "publicUrl": "https://errand.example",
            "login": { "clientId": "app", "clientSecret": "a-client-secret" },
        }),
        json!({ "observer": false }),
    ] {
        assert!(validate_config(&valid(json!({ "web": safe }))).is_ok());
    }
}

#[test]
fn an_interface_that_says_only_that_it_exists_gets_the_defaults() {
    let web = validate_config(&valid(json!({ "web": {} })))
        .expect("resolves")
        .web;

    assert_eq!(
        web.as_ref().map(|web| web.host.as_str()),
        Some(defaults::WEB_HOST)
    );
    assert_eq!(web.as_ref().map(|web| web.port), Some(defaults::WEB_PORT));
    assert_eq!(web.as_ref().map(|web| web.observer), Some(false));
    assert_eq!(web.and_then(|web| web.public_url), None);
}

#[test]
fn an_interface_port_that_is_not_a_port_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "web": { "port": "8080" } })),
        "web.port must be a number greater than zero"
    ));
}

/// A count that does not fit the width it is carried in is refused, not
/// clipped: a port of 70000 must not become 65535 and bind a different port.
#[test]
fn a_count_past_its_ceiling_is_refused_not_clipped() {
    assert!(problems_contain(
        &valid(json!({ "web": { "port": 70000 } })),
        "web.port must be a whole number between 1 and 65535"
    ));
    assert!(problems_contain(
        &valid(json!({ "web": { "port": 65536 } })),
        "web.port must be a whole number between 1 and 65535"
    ));
    let edge = validate_config(&valid(json!({ "web": { "port": 65535 } })))
        .expect("the largest port resolves");
    assert_eq!(edge.web.as_ref().map(|web| web.port), Some(65535));
}

/// A fraction would be cut to a smaller whole number by a cast: 0.5 of a
/// port becomes none, which the socket layer reads as "pick one at random".
#[test]
fn a_fractional_count_is_refused_not_cut() {
    assert!(problems_contain(
        &valid(json!({ "web": { "port": 0.5 } })),
        "web.port must be a whole number between 1 and 65535"
    ));
    assert!(problems_contain(
        &valid(json!({ "agent": { "maxProviderRetries": 2.5 } })),
        "agent.maxProviderRetries must be a whole number"
    ));
}

#[test]
fn no_extra_grant_is_the_same_as_no_policy_extra_section() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert_eq!(config.sandbox.policy_extra, None);
}

#[test]
fn extra_grants_are_taken_as_absolute_paths() {
    let extra = validate_config(&valid(json!({
        "sandbox": {
            "policyExtra": {
                "read": ["/opt/toolchains"],
                "write": ["/srv/output"],
                "execute": ["/opt/toolchains/bin"],
            },
        },
    })))
    .expect("resolves")
    .sandbox
    .policy_extra;

    assert_eq!(
        extra.as_ref().map(|extra| extra.read.as_slice()),
        Some(["/opt/toolchains".to_owned()].as_slice())
    );
    assert_eq!(
        extra.as_ref().map(|extra| extra.write.as_slice()),
        Some(["/srv/output".to_owned()].as_slice())
    );
    assert_eq!(
        extra.as_ref().map(|extra| extra.execute.as_slice()),
        Some(["/opt/toolchains/bin".to_owned()].as_slice())
    );
}

/// There is no working directory to resolve one against after the pivot.
#[test]
fn a_relative_path_in_a_grant_is_refused_not_resolved() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "policyExtra": { "read": ["./shared", "/fine"] } } })),
        "must be an absolute path"
    ));
}

/// A section that grants nothing is a mistake worth naming.
#[test]
fn an_empty_grant_is_refused_rather_than_silently_doing_nothing() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "policyExtra": {} } })),
        "grants nothing"
    ));
}

#[test]
fn a_misspelled_grant_list_is_refused_like_any_other_setting() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "policyExtra": { "reed": ["/opt"] } } })),
        "sandbox.policyExtra.reed is not a setting"
    ));
}

#[test]
fn no_environment_section_is_the_same_as_no_variables() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert_eq!(config.sandbox.env, None);
}

#[test]
fn variables_named_in_configuration_are_read() {
    let env = validate_config(&valid(json!({
        "sandbox": { "env": { "CARGO_HOME": "/var/cache/cargo", "RUSTUP_HOME": "/opt/rustup" } },
    })))
    .expect("resolves")
    .sandbox
    .env;

    let env = env.expect("an environment was configured");
    assert_eq!(
        env.get("CARGO_HOME").map(String::as_str),
        Some("/var/cache/cargo")
    );
    assert_eq!(
        env.get("RUSTUP_HOME").map(String::as_str),
        Some("/opt/rustup")
    );
    assert_eq!(env.len(), 2);
}

/// The policy sets both, to paths it places.
#[test]
fn a_variable_the_policy_sets_itself_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "env": { "HOME": "/somewhere" } } })),
        "must not set HOME"
    ));
}

/// Shadowing it would authenticate the agent with whatever was set here.
#[test]
fn the_variable_carrying_the_credential_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "env": { "ANTHROPIC_API_KEY": "not-the-real-one" } } })),
        "carries a provider credential"
    ));
}

#[test]
fn a_name_no_shell_would_accept_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "env": { "CARGO HOME": "/var/cache" } } })),
        "is not a variable name"
    ));
}

#[test]
fn a_value_that_is_not_a_string_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "env": { "CARGO_HOME": 7 } } })),
        "must be a string"
    ));
}

#[test]
fn an_empty_environment_is_refused_rather_than_silently_doing_nothing() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "env": {} } })),
        "names nothing"
    ));
}

#[test]
fn directories_added_to_the_path_are_taken_as_absolute_paths() {
    let path_extra = validate_config(&valid(json!({
        "sandbox": { "pathExtra": ["/opt/toolchains/bin"] },
    })))
    .expect("resolves")
    .sandbox
    .path_extra;

    assert_eq!(path_extra, Some(vec!["/opt/toolchains/bin".to_owned()]));
}

#[test]
fn a_relative_directory_on_the_path_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "pathExtra": ["bin"] } })),
        "must be an absolute path"
    ));
}

#[test]
fn the_egress_ports_default_to_https_alone() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert_eq!(config.sandbox.egress_ports, vec![443]);
}

#[test]
fn configured_egress_ports_are_read_in_order() {
    let ports = validate_config(&valid(json!({ "sandbox": { "egressPorts": [80, 443] } })))
        .expect("resolves")
        .sandbox
        .egress_ports;

    assert_eq!(ports, vec![80, 443]);
}

#[test]
fn a_port_outside_the_socket_range_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "egressPorts": [80, 70000] } })),
        "not a port between 1 and 65535"
    ));
}

#[test]
fn an_empty_egress_list_is_refused_rather_than_silencing_the_network() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "egressPorts": [] } })),
        "names no port"
    ));
}

#[test]
fn the_host_address_is_shown_to_a_session_by_default() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert!(!config.sandbox.hide_host_address);
}

#[test]
fn hiding_the_host_address_is_read_as_a_flag() {
    let hidden = validate_config(&valid(json!({ "sandbox": { "hideHostAddress": true } })))
        .expect("resolves")
        .sandbox
        .hide_host_address;

    assert!(hidden);
}

#[test]
fn an_absolute_rules_path_is_kept_and_absent_stays_absent() {
    let with_rules = validate_config(&valid(json!({
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
            },
            "rulesPath": "/etc/errand/AGENTS.md",
        },
    })))
    .expect("resolves");
    assert_eq!(
        with_rules.agent.rules_path,
        Some("/etc/errand/AGENTS.md".to_owned())
    );

    let without = validate_config(&valid(json!({}))).expect("resolves");
    assert_eq!(without.agent.rules_path, None);
}

#[test]
fn a_relative_rules_path_is_refused_rather_than_resolved_against_the_daemons_cwd() {
    // Resolving it would make the same configuration name a different file
    // depending on where the daemon happened to be started from.
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
                },
                "rulesPath": "AGENTS.md",
            },
        })),
        "agent.rulesPath must be an absolute path, got AGENTS.md"
    ));
}

#[test]
fn a_rules_path_that_is_not_a_path_at_all_is_refused() {
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
                },
                "rulesPath": "",
            },
        })),
        "agent.rulesPath must be an absolute path"
    ));
}

/// Brokered by default: it is what keeps the provider credential out of a
/// sandbox, and a lone `*` restricts no host, so what it costs is the audit
/// and the port, not reach.
#[test]
fn egress_defaults_to_a_brokered_pass_through() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert_eq!(config.sandbox.egress.mode, EgressMode::Proxy);
    assert_eq!(config.sandbox.egress.allow, vec!["*"]);
}

/// Only an absent block means any host. A block that leaves `allow` out has
/// named none, and is not widened to `*` behind the operator's back, which
/// is what the configuration page says of the field.
#[test]
fn an_egress_block_without_an_allowlist_allows_no_host_of_its_own() {
    let config = validate_config(&valid(json!({
        "sandbox": { "egress": { "mode": "proxy" } }
    })))
    .expect("resolves");
    assert_eq!(config.sandbox.egress.mode, EgressMode::Proxy);
    assert!(config.sandbox.egress.allow.is_empty());
    assert!(!config.sandbox.egress.allow_internal);
}

#[test]
fn proxy_mode_with_a_hostname_allowlist_is_accepted_and_lower_cased() {
    let egress = validate_config(&valid(json!({
        "sandbox": {
            "egress": {
                "mode": "proxy",
                "allow": ["GitHub.com", "*.githubusercontent.com"],
                "allowInternal": false,
            },
        },
    })))
    .expect("resolves")
    .sandbox
    .egress;

    assert_eq!(
        egress.allow,
        vec![
            "github.com".to_owned(),
            "*.githubusercontent.com".to_owned()
        ]
    );
}

#[test]
fn a_lone_star_catch_all_is_accepted_as_an_allowlist_entry() {
    let egress = validate_config(&valid(json!({
        "sandbox": { "egress": { "mode": "proxy", "allow": ["*"], "allowInternal": false } },
    })))
    .expect("resolves")
    .sandbox
    .egress;

    assert_eq!(egress.allow, vec!["*".to_owned()]);
}

#[test]
fn an_unknown_egress_mode_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "egress": { "mode": "wideopen" } } })),
        "sandbox.egress.mode must be one of open, proxy"
    ));
}

#[test]
fn a_malformed_allowlist_entry_is_refused_rather_than_handed_to_the_broker() {
    // A broker told to permit "http://x" or "x/y" either permits nothing or
    // more than was meant, so a non-hostname is a configuration error.
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "egress": { "allow": ["http://evil.com/x"] } } })),
        "is not a hostname"
    ));
}

#[test]
fn an_unknown_key_under_egress_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "sandbox": { "egress": { "mode": "proxy", "allowlist": [] } } })),
        "sandbox.egress"
    ));
}

#[test]
fn provider_definitions_are_passed_through_and_their_shape_is_checked() {
    let config = validate_config(&valid(json!({
        "agent": {
            "provider": "meta",
            "providers": {
                "meta": {
                    "credentialName": "META_API_KEY",
                    "credential": "k",
                    "baseUrl": "https://api.meta.example/v1",
                    "kind": "anthropic",
                    "models": [{ "id": "muse-spark-1.3-contributor", "reasoning": true }],
                },
            },
        },
    })))
    .expect("resolves");

    // The definition reaches the agent's configuration as written, kind included.
    let meta = config
        .agent
        .providers
        .get("meta")
        .expect("the meta provider");
    assert_eq!(meta.get("kind").and_then(Value::as_str), Some("anthropic"));
    assert_eq!(
        meta.get("models").and_then(Value::as_array).map(Vec::len),
        Some(1)
    );
}

#[test]
fn a_provider_naming_no_known_wire_protocol_is_refused() {
    for kind in [
        json!("openai-completions"),
        json!("anthropic-messages"),
        json!(3),
    ] {
        let problems = problems_of(&valid(json!({
            "agent": {
                "provider": "meta",
                "providers": {
                    "meta": {
                        "credential": "k",
                        "baseUrl": "https://api.meta.example/v1",
                        "kind": kind,
                        "models": [{ "id": "muse-spark-1.3-contributor" }],
                    },
                },
            },
        })))
        .join("\n");

        assert!(
            problems.contains("agent.providers.meta.kind must be one of: openai, anthropic"),
            "{kind}: {problems}"
        );
    }
}

/// A configuration whose providers are `providers`, starting on `chat`.
fn with_providers(providers: &Value) -> Value {
    valid(json!({
        "agent": { "provider": "chat", "providers": providers },
    }))
}

/// kage refuses its whole configuration over one provider id it cannot
/// take, so errand refuses the id first and names it.
#[test]
fn a_provider_id_kage_cannot_take_is_refused() {
    for name in ["My_Gateway", "gateway.eu", "GW"] {
        let problems = problems_of(&with_providers(&json!({
            "chat": { "credential": "k" },
            name: { "credential": "k", "baseUrl": "https://gw.example/v1", "models": [{ "id": "m" }] },
        })))
        .join("\n");
        assert!(
            problems.contains(&format!(
                "agent.providers.{name} must be named with lowercase letters, digits and dashes"
            )),
            "{name}: {problems}"
        );
    }
}

/// Lowercase letters, digits and dashes pass, and a provider a plugin
/// registers is never written for kage, so its id is not held to kage's
/// rule.
#[test]
fn a_provider_id_kage_takes_passes() {
    validate_config(&with_providers(&json!({
        "chat": { "credential": "k" },
        "zai-coding-cn": { "credential": "k" },
        "my-gw2": { "credential": "k", "baseUrl": "https://gw.example/v1", "models": [{ "id": "m" }] },
        "My_Plugin": { "extension": true },
    })))
    .expect("every id is one kage takes, or one kage never reads");
}

#[test]
fn a_provider_may_carry_images_for_the_agent_to_generate_through() {
    let config = validate_config(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "pictures": {
            "credential": "k2",
            "baseUrl": "https://images.example/v1",
            "images": { "model": "image" },
        },
    })))
    .expect("resolves");

    assert_eq!(
        config.agent.providers["pictures"]["images"]["model"],
        json!("image")
    );
}

#[test]
fn images_name_a_model_and_only_what_errand_reads() {
    let problems = problems_of(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "a": { "credential": "k", "baseUrl": "https://a.example/v1", "images": { "models": ["x"], "modle": "y" } },
        "b": { "credential": "k", "baseUrl": "https://b.example/v1", "images": "image" },
    })))
    .join("\n");

    for wanted in [
        "agent.providers.a.images.model is required and must be a non-empty string",
        "agent.providers.a.images.models is not a setting",
        "agent.providers.a.images.modle is not a setting",
        "agent.providers.b.images must be an object naming a model",
        "only one provider may carry images, and a, b do",
    ] {
        assert!(problems.contains(wanted), "{wanted}: {problems}");
    }
}

#[test]
fn images_need_an_openai_endpoint_errand_can_name() {
    let problems = problems_of(&with_providers(&json!({
        "chat": {
            "credential": "k", "baseUrl": "https://chat.example", "kind": "anthropic",
            "models": [{ "id": "m" }], "images": { "model": "image" },
        },
    })))
    .join("\n");
    assert!(
        problems.contains("the Anthropic API has no images endpoint"),
        "{problems}"
    );

    let problems = problems_of(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "plugged": { "extension": true, "credential": "k", "images": { "model": "image" } },
    })))
    .join("\n");
    assert!(
        problems.contains("a provider a plugin registers has none"),
        "{problems}"
    );
}

#[test]
fn a_provider_definition_that_is_not_an_object_is_refused() {
    let problems = problems_of(&valid(json!({
        "agent": {
            "provider": "p",
            "providers": {
                "p": { "credentialName": "K", "credential": "k" },
                "meta": "https://api.meta.example/v1",
            },
        },
    })))
    .join("\n");

    assert!(problems.contains("agent.providers.meta"));
}

/// The credential moved into the provider it belongs to. An operator meeting
/// this has a working configuration in front of them, so the refusal names
/// the block to write rather than calling the key unknown.
#[test]
fn a_credential_at_the_old_place_is_refused_with_the_new_one() {
    let problems = problems_of(&valid(json!({
        "agent": {
            "provider": "anthropic",
            "credentialName": "ANTHROPIC_API_KEY",
            "credential": "secret",
            "providers": { "anthropic": { "credential": "secret" } },
        },
    })));

    let said = problems.join("\n");
    assert!(
        said.contains("agent.providers.anthropic.credential instead"),
        "{said}"
    );
    assert!(
        said.contains("agent.providers.anthropic.credentialName instead"),
        "{said}"
    );
}

/// A session starting on a provider nothing describes cannot reach a model,
/// which is worth saying before a sandbox is built rather than after.
#[test]
fn a_starting_provider_nothing_describes_is_refused() {
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "somewhere-else",
                "providers": { "anthropic": { "credential": "secret" } },
            },
        })),
        "agent.provider is somewhere-else but agent.providers describes only anthropic"
    ));
}

/// A variable is picked for a provider that names none, since kage reads
/// every key from the environment and registers nothing without one.
#[test]
fn a_provider_naming_no_variable_still_gets_one() {
    let config = validate_config(&valid(json!({
        "agent": {
            "provider": "acme-free",
            "providers": {
                "acme-free": { "credential": "a", "models": [{ "id": "free" }] },
                "acme-zai": { "credential": "b" },
            },
        },
    })))
    .expect("a provider needs no named variable");

    let vars = config.agent.credential_vars();
    assert_eq!(
        vars.get("acme-free").map(String::as_str),
        Some("ERRAND_PROVIDER_ACME_FREE_API_KEY")
    );
    assert_eq!(
        vars.get("acme-zai").map(String::as_str),
        Some("ERRAND_PROVIDER_ACME_ZAI_API_KEY")
    );
}

/// A named variable wins, so an operator who sets one gets exactly that.
#[test]
fn a_named_variable_is_left_as_the_operator_wrote_it() {
    let config = validate_config(&valid(json!({
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "a" },
                "meta": { "credential": "b" },
            },
        },
    })))
    .expect("the configuration resolves");

    let vars = config.agent.credential_vars();
    assert_eq!(
        vars.get("anthropic").map(String::as_str),
        Some("ANTHROPIC_API_KEY")
    );
    assert_eq!(
        vars.get("meta").map(String::as_str),
        Some("ERRAND_PROVIDER_META_API_KEY")
    );
}

/// Two ids that differ only where a variable cannot differ still get separate
/// variables, or one provider would read the other's key.
#[test]
fn ids_that_cannot_differ_in_a_variable_are_kept_apart() {
    let config = validate_config(&valid(json!({
        "agent": {
            "provider": "acme-free",
            "providers": {
                "acme-free": { "credential": "a" },
                "acme.free": { "credential": "b", "extension": true },
            },
        },
    })))
    .expect("both providers describe themselves");

    let vars = config.agent.credential_vars();
    assert_ne!(vars.get("acme-free"), vars.get("acme.free"));
}

/// A picked variable cannot be shadowed through sandbox.env, which would
/// authenticate the agent with whatever was set there.
#[test]
fn a_picked_variable_is_refused_in_sandbox_env() {
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "acme-free",
                "providers": { "acme-free": { "credential": "a" } },
            },
            "sandbox": { "env": { "ERRAND_PROVIDER_ACME_FREE_API_KEY": "not-the-real-one" } },
        })),
        "sandbox.env must not set ERRAND_PROVIDER_ACME_FREE_API_KEY"
    ));
}

/// A provider with no key gets no variable, so nothing is claimed on its
/// behalf and kage's own default name still stands.
#[test]
fn a_provider_without_a_key_gets_no_variable() {
    let config = validate_config(&valid(json!({
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "a" },
                "free-models": { "extension": true, "models": [{ "id": "fast" }] },
            },
        },
    })))
    .expect("the configuration resolves");

    assert!(!config.agent.credential_vars().contains_key("free-models"));
}

/// Every provider's variable is checked, not just the one a session starts on.
#[test]
fn a_shadowed_credential_variable_is_refused_for_any_provider() {
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "a" },
                    "meta": { "credentialName": "META_API_KEY", "credential": "b" },
                },
            },
            "sandbox": { "env": { "META_API_KEY": "not-the-real-one" } },
        })),
        "sandbox.env must not set META_API_KEY"
    ));
}

/// The image model `!gen-image` asks for is taken as written: an alias, a
/// level on the end and all, since what it names is settled when the command
/// is used and a name nothing lists is refused there.
#[test]
fn an_image_model_is_taken_as_written_and_absent_stays_absent() {
    let config = validate_config(&valid(json!({
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
            },
            "imageGen": "image:max",
        },
    })))
    .expect("an image model is accepted");

    assert_eq!(config.agent.image_gen.as_deref(), Some("image:max"));
    assert_eq!(
        validate_config(&valid(json!({})))
            .expect("a minimal file resolves")
            .agent
            .image_gen,
        None
    );
}

/// An image model that is not a string is a typo worth naming.
#[test]
fn an_image_model_that_is_not_a_string_is_refused() {
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
                },
                "imageGen": 7,
            },
        })),
        "agent.imageGen"
    ));
}

/// A provider a plugin registers needs no credential to start: the plugin
/// carries its own, and errand does not reach it. The credential an entry
/// does name is delivered whole, since a signing plugin cannot sign with a
/// nonce.
#[test]
fn an_extension_provider_starts_without_a_credential() {
    let resolved = validate_config(&valid(json!({
        "agent": {
            "provider": "free-models",
            "model": "free-fast",
            "providers": {
                "free-models": {
                    "extension": true,
                    "models": [{ "id": "free-fast" }],
                },
            },
        },
    })));

    let config = resolved.expect("an extension provider needs no credential");
    assert_eq!(config.agent.provider, "free-models");
    assert!(config.agent.is_extension_provider("free-models"));
}

/// A provider's `broker` switch is a boolean: anything else is a typo worth
/// naming rather than a default silently taken.
#[test]
fn a_providers_broker_switch_must_be_a_boolean() {
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "k", "broker": "no" },
                },
            },
        })),
        "agent.providers.anthropic.broker must be true or false"
    ));
}

/// The pi-era extension list is answered with where the idea went.
#[test]
fn extensions_are_answered_with_plugins() {
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": {},
                "extensions": ["/home/somebody/.pi/extensions/free-models"],
            },
        })),
        "agent.extensions is gone with pi"
    ));
}

/// Each plugin names one absolute `.lua` file and the capabilities granted
/// it; anything else is refused with the entry named.
#[test]
fn plugins_are_validated_one_entry_at_a_time() {
    let cases: Vec<(&str, serde_json::Value, &str)> = vec![
        (
            "relative",
            json!([{ "path": "plugins/x.lua" }]),
            "must be an absolute path",
        ),
        (
            "not lua",
            json!([{ "path": "/home/somebody/plugins/x" }]),
            "must name a .lua file",
        ),
        (
            "no path",
            json!([{ "capabilities": ["net"] }]),
            "path is required",
        ),
        (
            "bad shape",
            json!(["/home/somebody/plugins/x.lua"]),
            "must be an object with a path",
        ),
        (
            "bad capabilities",
            json!([{ "path": "/home/somebody/plugins/x.lua", "capabilities": [3] }]),
            "not a capability name",
        ),
        (
            "unknown key",
            json!([{ "path": "/home/somebody/plugins/x.lua", "enabled": true }]),
            "is not a setting",
        ),
    ];
    for (case, plugins, problem) in cases {
        assert!(
            problems_contain(
                &valid(json!({
                    "agent": {
                        "provider": "anthropic",
                        "providers": {
                            "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
                        },
                        "plugins": plugins,
                    },
                })),
                problem
            ),
            "{case}: expected {problem}"
        );
    }

    let resolved = validate_config(&valid(json!({
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
            },
            "plugins": [
                {
                    "path": "/home/somebody/.config/kage/plugins/x.lua",
                    "capabilities": ["env", "net"],
                },
                { "path": "/home/somebody/.config/kage/plugins/y.lua" },
            ],
        },
    })))
    .expect("well shaped plugins resolve");
    assert_eq!(resolved.agent.plugins.len(), 2);
    assert_eq!(resolved.agent.plugins[0].capabilities, ["env", "net"]);
    assert!(resolved.agent.plugins[1].capabilities.is_empty());
}

/// An ordinary starting provider still must carry a credential; the relaxation
/// is only for the extension case.
#[test]
fn an_ordinary_starting_provider_still_needs_its_credential() {
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "bare",
                "providers": { "bare": { "baseUrl": "https://api.example/v1" } },
            },
        })),
        "agent.providers.bare.credential is required"
    ));
}

/// Asking a provider needs somewhere to ask and a key to ask with, and a
/// misshapen `discover` or `usage` is refused rather than quietly skipped.
#[test]
fn asking_a_provider_needs_a_base_url_and_a_key() {
    let raw = valid(json!({
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credential": "secret-value" },
                "keyless": { "baseUrl": "https://keyless.example/v1", "usage": "gateway" },
                "nowhere": { "credential": "k", "usage": "gateway", "discover": true },
                "zai": { "credential": "k", "usage": "zai" },
                "odd": { "baseUrl": "https://odd.example/v1", "credential": "k", "discover": 1 },
            },
        },
    }));
    let problems = problems_of(&raw);

    assert!(
        problems
            .contains(&"agent.providers.keyless.usage needs a credential to ask with".to_owned())
    );
    assert!(
        problems.contains(&"agent.providers.nowhere.usage needs a baseUrl to ask under".to_owned())
    );
    assert!(
        problems
            .contains(&"agent.providers.nowhere.discover needs a baseUrl to ask under".to_owned())
    );
    assert!(
        problems
            .iter()
            .any(|problem| problem.starts_with("agent.providers.odd.discover"))
    );
    assert!(
        !problems
            .iter()
            .any(|problem| problem.contains("providers.zai"))
    );
}

/// Asking for work from GitHub names who may, and never everybody.
#[test]
fn a_github_trigger_names_who_may_ask_and_never_everybody() {
    let github = |trigger: Value| {
        valid(json!({ "github": {
            "token": "ghp-test-token", "userName": "bot", "userEmail": "bot@example.com",
            "trigger": trigger,
        } }))
    };

    let config = validate_config(&github(json!({ "allowedUsers": ["OctoCat"] }))).expect("valid");
    assert_eq!(
        config
            .forge
            .and_then(|github| github.trigger)
            .map(|trigger| trigger.allowed_users),
        Some(vec!["OctoCat".to_owned()])
    );
    assert!(problems_contain(
        &github(json!({ "allowedUsers": [] })),
        "must name the logins"
    ));
    assert!(problems_contain(
        &github(json!({ "allowedUsers": ["*"] })),
        "cannot be \"*\""
    ));
    let trigger = |extra: Value| {
        validate_config(&github(extra))
            .expect("valid")
            .forge
            .and_then(|github| github.trigger)
            .expect("a trigger")
    };
    let both = trigger(json!({ "allowedUsers": ["a"] }));
    assert!(both.on_mention && both.on_assign && both.repositories.is_empty());
    let narrowed = trigger(json!({
        "allowedUsers": ["a"],
        "on": ["assign"],
        "repositories": ["QaidVoid/errand", "acme-labs/*"],
    }));
    assert!(!narrowed.on_mention && narrowed.on_assign);
    assert_eq!(narrowed.repositories, ["QaidVoid/errand", "acme-labs/*"]);

    assert!(problems_contain(
        &github(json!({ "allowedUsers": ["a"], "on": ["assigned"] })),
        "`mention` or `assign`"
    ));
    assert!(problems_contain(
        &github(json!({ "allowedUsers": ["a"], "on": [] })),
        "names nothing"
    ));
    assert!(problems_contain(
        &github(json!({ "allowedUsers": ["a"], "repositories": ["errand"] })),
        "not `owner/repo`"
    ));
    assert!(problems_contain(
        &github(json!({ "allowedUsers": ["a"], "events": [] })),
        "github.trigger"
    ));
}

/// A denied command pattern is read as written, so the operator's list is
/// what the agent is given to refuse.
#[test]
fn denied_commands_are_read_into_the_configuration() {
    let config = validate_config(&valid(json!({
        "agent": {
            "provider": "anthropic",
            "providers": { "anthropic": { "credential": "a" } },
            "deny": ["rm -rf *", "git push --force*"],
        },
    })))
    .expect("the configuration resolves");

    assert_eq!(config.agent.deny, ["rm -rf *", "git push --force*"]);
}

/// A group that is closed early is caught too: a stray `]` leaves the count
/// below zero, and a pattern the agent cannot compile is one it would refuse
/// every call against.
#[test]
fn a_deny_pattern_with_unbalanced_grouping_is_refused() {
    for case in ["rm -rf [unclosed", "rm -rf ]stray"] {
        assert!(
            problems_contain(
                &valid(json!({
                    "agent": {
                        "provider": "anthropic",
                        "providers": { "anthropic": { "credential": "a" } },
                        "deny": [case],
                    },
                })),
                "is not a usable pattern"
            ),
            "{case} was accepted"
        );
    }
}

/// An empty pattern would refuse every command, which is not what an empty
/// entry means, and a list is what the key takes.
#[test]
fn a_deny_list_must_be_a_list_of_usable_patterns() {
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": { "anthropic": { "credential": "a" } },
                "deny": [""],
            },
        })),
        "empty pattern"
    ));
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": { "anthropic": { "credential": "a" } },
                "deny": "rm -rf *",
            },
        })),
        "agent.deny must be a list"
    ));
}

/// A refused tool is named as the agent names it, and an empty list is no
/// list at all.
#[test]
fn denied_tools_are_read_into_the_configuration() {
    let config = validate_config(&valid(json!({
        "agent": {
            "provider": "anthropic",
            "providers": { "anthropic": { "credential": "a" } },
            "deniedTools": ["web_search", "write"],
        },
    })))
    .expect("the configuration resolves");

    assert_eq!(config.agent.denied_tools, ["web_search", "write"]);
    assert!(
        validate_config(&valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": { "anthropic": { "credential": "a" } },
            },
        })))
        .expect("the configuration resolves")
        .agent
        .denied_tools
        .is_empty()
    );
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": { "anthropic": { "credential": "a" } },
                "deniedTools": [""],
            },
        })),
        "does not name a tool"
    ));
}

/// A refused command is not refused by naming it alone: it must actually be
/// matched. The gate walks the whole command line, so a pattern ending in a
/// star covers the form that is typed.
#[test]
fn a_denied_command_reaches_the_agent_as_a_rule_it_can_match() {
    use crate::sandbox::agent_config::kage_config;
    use crate::sandbox::backend::Denials;
    use crate::sandbox::kage_providers::as_installed;

    let config = kage_config(
        &serde_json::Map::new(),
        &std::collections::BTreeMap::new(),
        &std::collections::BTreeMap::new(),
        &std::collections::BTreeMap::new(),
        &[],
        &Denials {
            commands: vec!["rm -rf *".to_owned()],
            tools: vec!["web_search".to_owned()],
        },
        defaults::MAX_PROVIDER_RETRIES,
        &as_installed(),
    )
    .toml;

    // The agent reads `deny` and `allow` as lists; a bare string is a parse
    // error that ends the launch.
    assert!(config.contains(r#"deny = ["rm -rf *"]"#), "{config}");
    assert!(
        config.contains("[permissions.tools.web_search]\ndefault = \"deny\""),
        "{config}"
    );
}

#[test]
fn images_without_any_endpoint_or_credential_are_refused() {
    for name in ["pictures", "openai"] {
        for definition in [
            json!({"images": {"model": "image"}}),
            json!({"images": {"model": "image"}, "models": [{"id": "m"}]}),
            json!({"images": {"model": "image"}, "baseUrl": ""}),
            json!({"images": {"model": "image"}, "baseUrl": "  ", "credential": " ", "credentialName": " "}),
        ] {
            let mut providers =
                json!({"chat": {"credential": "k", "baseUrl": "https://chat.example/v1"}});
            providers[name] = definition;
            let problems = problems_of(&with_providers(&providers)).join("\n");
            assert!(
                problems.contains(&format!("agent.providers.{name}.images needs a baseUrl")),
                "{problems}"
            );
        }
    }
}

#[test]
fn images_can_use_an_endpoint_or_a_builtin_credential_binding() {
    for (name, extra) in [
        ("pictures", json!({"baseUrl": "https://images.example/v1"})),
        ("openai", json!({"credential": "k"})),
        (
            "openai",
            json!({"credential": "k", "credentialName": "IMAGE_KEY"}),
        ),
        ("openai", json!({"baseUrl": "https://images.example/v1"})),
    ] {
        let mut providers =
            json!({"chat": {"credential": "k", "baseUrl": "https://chat.example/v1"}});
        providers[name] = extra;
        providers[name]["images"] = json!({"model": "image"});
        validate_config(&with_providers(&providers)).expect("reachable image provider");
    }
}

/// A named variable is filled from the credential, so naming one with no
/// credential gives a session nothing to start with and is refused at load.
#[test]
fn a_credential_name_without_a_credential_is_refused() {
    for definition in [
        json!({"credentialName": "CHAT_KEY"}),
        json!({"credentialName": "CHAT_KEY", "credential": "  "}),
    ] {
        let mut providers =
            json!({"chat": {"credential": "k", "baseUrl": "https://chat.example/v1"}});
        providers["other"] = definition;
        let problems = problems_of(&with_providers(&providers)).join("\n");
        assert!(
            problems.contains("agent.providers.other.credentialName names a variable"),
            "{problems}"
        );
    }
}

/// A provider a plugin registers is refused for that alone: it has no
/// endpoint errand writes, so a second message about one would be noise.
#[test]
fn an_extension_images_provider_gets_only_the_plugin_refusal() {
    let problems = problems_of(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1" },
        "plugged": { "extension": true, "images": { "model": "image" } },
    })))
    .join("\n");
    assert!(
        problems.contains("a provider a plugin registers has none"),
        "{problems}"
    );
    assert!(!problems.contains("needs a baseUrl"), "{problems}");
}

#[test]
fn a_provider_may_carry_speech_for_the_agent_to_speak_through() {
    let config = validate_config(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "voices": {
            "credential": "k2",
            "baseUrl": "https://speech.example/v1",
            "speech": { "model": "tts", "voice": "alloy" },
        },
    })))
    .expect("resolves");

    assert_eq!(
        config.agent.providers["voices"]["speech"]["model"],
        json!("tts")
    );
    assert_eq!(
        config.agent.providers["voices"]["speech"]["voice"],
        json!("alloy")
    );
}

#[test]
fn speech_names_a_model_and_a_voice_and_only_what_errand_reads() {
    let problems = problems_of(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "a": { "credential": "k", "baseUrl": "https://a.example/v1", "speech": { "models": ["x"], "modle": "y" } },
        "b": { "credential": "k", "baseUrl": "https://b.example/v1", "speech": "tts" },
        "c": { "credential": "k", "baseUrl": "https://c.example/v1", "speech": { "model": " ", "voice": "" } },
        "d": { "credential": "k", "baseUrl": "https://d.example/v1", "speech": { "model": "tts", "voice": 7 } },
    })))
    .join("\n");

    for wanted in [
        "agent.providers.a.speech.model is required and must be a non-empty string",
        "agent.providers.a.speech.models is not a setting",
        "agent.providers.a.speech.modle is not a setting",
        "agent.providers.b.speech must be an object naming a model",
        "agent.providers.c.speech.model is required and must be a non-empty string",
        "agent.providers.c.speech.voice must be a non-empty string when it is set",
        "agent.providers.d.speech.voice must be a non-empty string when it is set",
        "only one provider may carry speech, and a, b, c, d do",
    ] {
        assert!(problems.contains(wanted), "{wanted}: {problems}");
    }
}

#[test]
fn speech_needs_an_openai_endpoint_errand_can_name() {
    let problems = problems_of(&with_providers(&json!({
        "chat": {
            "credential": "k", "baseUrl": "https://chat.example", "kind": "anthropic",
            "models": [{ "id": "m" }], "speech": { "model": "tts" },
        },
    })))
    .join("\n");
    assert!(
        problems.contains("the Anthropic API has no speech endpoint"),
        "{problems}"
    );

    let problems = problems_of(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "plugged": { "extension": true, "credential": "k", "speech": { "model": "tts" } },
    })))
    .join("\n");
    assert!(
        problems.contains("a provider a plugin registers has none"),
        "{problems}"
    );
}

#[test]
fn two_providers_carrying_speech_are_refused() {
    let problems = problems_of(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "a": { "credential": "k", "baseUrl": "https://a.example/v1", "speech": { "model": "tts" } },
        "b": { "credential": "k", "baseUrl": "https://b.example/v1", "speech": { "model": "tts2" } },
    })))
    .join("\n");
    assert!(
        problems.contains("only one provider may carry speech, and a, b do"),
        "{problems}"
    );
}

/// The tools are separate grants: the one provider allowed each may be the
/// same one, which then draws and speaks through a single endpoint.
#[test]
fn one_provider_may_carry_both_images_and_speech() {
    validate_config(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "media": {
            "credential": "k2",
            "baseUrl": "https://media.example/v1",
            "images": { "model": "image" },
            "speech": { "model": "tts" },
        },
    })))
    .expect("resolves");
}

#[test]
fn speech_without_any_endpoint_or_credential_is_refused() {
    for name in ["voices", "openai"] {
        for definition in [
            json!({"speech": {"model": "tts"}}),
            json!({"speech": {"model": "tts"}, "models": [{"id": "m"}]}),
            json!({"speech": {"model": "tts"}, "baseUrl": ""}),
            json!({"speech": {"model": "tts"}, "baseUrl": "  ", "credential": " ", "credentialName": " "}),
        ] {
            let mut providers =
                json!({"chat": {"credential": "k", "baseUrl": "https://chat.example/v1"}});
            providers[name] = definition;
            let problems = problems_of(&with_providers(&providers)).join("\n");
            assert!(
                problems.contains(&format!("agent.providers.{name}.speech needs a baseUrl")),
                "{problems}"
            );
        }
    }
}

#[test]
fn speech_can_use_an_endpoint_or_a_builtin_credential_binding() {
    for (name, extra) in [
        ("voices", json!({"baseUrl": "https://speech.example/v1"})),
        ("openai", json!({"credential": "k"})),
        (
            "openai",
            json!({"credential": "k", "credentialName": "SPEECH_KEY"}),
        ),
        ("openai", json!({"baseUrl": "https://speech.example/v1"})),
    ] {
        let mut providers =
            json!({"chat": {"credential": "k", "baseUrl": "https://chat.example/v1"}});
        providers[name] = extra;
        providers[name]["speech"] = json!({"model": "tts"});
        validate_config(&with_providers(&providers)).expect("reachable speech provider");
    }
}

/// A provider a plugin registers is refused for that alone, as for images.
#[test]
fn an_extension_speech_provider_gets_only_the_plugin_refusal() {
    let problems = problems_of(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1" },
        "plugged": { "extension": true, "speech": { "model": "tts" } },
    })))
    .join("\n");
    assert!(
        problems.contains("a provider a plugin registers has none"),
        "{problems}"
    );
    assert!(!problems.contains("needs a baseUrl"), "{problems}");
}

/// The speech model `!gen-speech` reads aloud with is taken as written: an
/// alias, `provider/id` and all, since what it names is settled when the
/// command is used, and it takes no effort level to check here.
#[test]
fn a_speech_model_is_taken_as_written_and_absent_stays_absent() {
    let config = validate_config(&valid(json!({
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
            },
            "speechGen": "gateway/tts",
        },
    })))
    .expect("a speech model is accepted");

    assert_eq!(config.agent.speech_gen.as_deref(), Some("gateway/tts"));
    assert_eq!(
        validate_config(&valid(json!({})))
            .expect("a minimal file resolves")
            .agent
            .speech_gen,
        None
    );
}

/// A speech model that is not a string is a typo worth naming.
#[test]
fn a_speech_model_that_is_not_a_string_is_refused() {
    assert!(problems_contain(
        &valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret-value" },
                },
                "speechGen": 7,
            },
        })),
        "agent.speechGen"
    ));
}

#[test]
fn post_audio_defaults_to_true_and_can_be_turned_off() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert_eq!(config.output.post_audio, defaults::POST_AUDIO);
    assert!(config.output.post_audio);

    let config = validate_config(&valid(json!({
        "output": { "postAudio": false },
    })))
    .expect("resolves");
    assert!(!config.output.post_audio);

    assert!(problems_contain(
        &valid(json!({ "output": { "postAudio": "yes" } })),
        "output.postAudio must be true or false"
    ));
}

#[test]
fn music_names_a_model_and_only_what_errand_reads() {
    let problems = problems_of(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "a": { "credential": "k", "baseUrl": "https://a.example/v1", "music": { "model": "music", "voice": "x" } },
        "b": { "credential": "k", "baseUrl": "https://b.example/v1", "music": "music" },
        "c": {
            "credential": "k", "baseUrl": "https://c.example", "kind": "anthropic",
            "models": [{ "id": "m" }], "music": { "model": "music" },
        },
    })))
    .join("\n");
    for wanted in [
        "agent.providers.a.music.voice is not a setting",
        "agent.providers.b.music must be an object naming a model",
        "the Anthropic API has no music endpoint",
        "only one provider may carry music, and a, b, c do",
    ] {
        assert!(problems.contains(wanted), "{wanted}: {problems}");
    }
}

#[test]
fn images_may_name_an_edit_model() {
    let accepted = validate_config(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "a": { "credential": "k", "baseUrl": "https://a.example/v1", "images": { "model": "image", "editModel": "image-edit" } },
    })));
    assert!(accepted.is_ok(), "{:?}", accepted.err());

    let problems = problems_of(&with_providers(&json!({
        "chat": { "credential": "k", "baseUrl": "https://chat.example/v1", "models": [{ "id": "m" }] },
        "a": { "credential": "k", "baseUrl": "https://a.example/v1", "images": { "model": "image", "editModel": " " } },
    })))
    .join("\n");
    assert!(
        problems.contains(
            "agent.providers.a.images.editModel must be a non-empty string when it is set"
        ),
        "{problems}"
    );
}

/// A chat or GitHub token, or the login secret, too short to be scrubbed
/// from what is posted is refused at load rather than left to pass through every redaction.
#[test]
fn a_token_too_short_to_scrub_is_refused() {
    let with = |chat: &str, github: &str| {
        validate_config(&valid(json!({
            "chat": { "token": chat, "channelId": "c", "allowedUserIds": ["u"] },
            "github": { "token": github, "userName": "bot", "userEmail": "bot@example.com" },
        })))
    };
    let problems = with("short", "ghp").expect_err("refused").to_string();
    assert!(
        problems.contains("chat.token is shorter than 8 bytes"),
        "{problems}"
    );
    assert!(
        problems.contains("github.token is shorter than 8 bytes"),
        "{problems}"
    );
    assert!(with("sevench", "ghp-test").is_err());
    assert!(with("eight-ch", "ghp-tes").is_err());
    assert!(with("eight-ch", "ghp-test").is_ok());

    let login = |secret: &str| {
        validate_config(&valid(json!({
            "web": {
                "publicUrl": "https://errand.example",
                "login": { "clientId": "app", "clientSecret": secret },
            },
        })))
    };
    let problems = login("short").expect_err("refused").to_string();
    assert!(
        problems.contains("web.login.clientSecret is shorter than 8 bytes"),
        "{problems}"
    );
    assert!(login("eight-ch").is_ok());
}

/// Collection is on by default at thirty days, and a window that is not a
/// length of time is refused.
#[test]
fn retention_defaults_on_and_checks_its_lengths() {
    let config = validate_config(&valid(json!({}))).expect("resolves");
    assert!(config.retention.enabled);
    assert_eq!(config.retention.older_than, "30d");
    assert_eq!(config.retention.every, "1d");

    let set = validate_config(&valid(json!({
        "retention": { "enabled": false, "olderThan": "2w", "every": "6h" }
    })))
    .expect("resolves");
    assert!(!set.retention.enabled);
    assert_eq!(set.retention.older_than, "2w");

    let refused = validate_config(&valid(json!({ "retention": { "olderThan": "-3d" } })))
        .expect_err("refused")
        .to_string();
    assert!(
        refused.contains("retention.olderThan must be a length of time"),
        "{refused}"
    );
}

/// What a brokered route allows is checked at load with the rest of the
/// definition, and is refused on a provider whose key crosses whole, where
/// it would do nothing.
#[test]
fn a_routes_placement_and_capabilities_are_checked_at_load() {
    let with = |definition: Value| {
        valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": { "anthropic": definition },
            },
        }))
    };

    validate_config(&with(json!({
        "credential": "secret-value",
        "placement": "x-api-key",
        "capabilities": [{ "method": "POST", "path": "/v1/messages" }],
        "strictCapabilities": true,
    })))
    .expect("resolves");
    assert!(problems_contain(
        &with(json!({ "credential": "secret-value", "capabilities": [] })),
        "agent.providers.anthropic.capabilities is empty"
    ));
    assert!(problems_contain(
        &with(json!({
            "credential": "secret-value",
            "broker": false,
            "capabilities": "*",
        })),
        "applies to a brokered route"
    ));
    assert!(problems_contain(
        &with(json!({
            "credential": "secret-value",
            "extension": true,
            "placement": "bearer",
        })),
        "this provider is not brokered"
    ));
    assert!(problems_contain(
        &with(json!({
            "credential": "secret-value",
            "baseUrl": "https://api.example.com/v1",
            "placement": "x-api-key",
            "images": { "model": "draw-1" },
        })),
        "the images tool sends it as Authorization: Bearer"
    ));
}

/// A custom header route on a provider carrying a media tool is refused the
/// same way as an x-api-key one: the tool sends a bearer token the route will
/// not accept. The refusal names the provider and the tool.
#[test]
fn a_custom_header_placement_is_refused_on_a_provider_with_a_media_tool() {
    let with = |placement: &str, entry: &str| {
        valid(json!({
            "agent": {
                "provider": "media-provider",
                "providers": {
                    "media-provider": {
                        "credential": "secret-value",
                        "baseUrl": "https://media.example/v1",
                        "placement": placement,
                        entry: { "model": "draw-1" },
                    },
                },
            },
        }))
    };

    for (entry, placement, header) in [
        (
            "images",
            "header:cf-aig-authorization",
            "the cf-aig-authorization header",
        ),
        (
            "speech",
            "header:CF-AIG-Authorization",
            "the cf-aig-authorization header",
        ),
        (
            "music",
            "header:x-provider-key",
            "the x-provider-key header",
        ),
    ] {
        let problems = problems_of(&with(placement, entry));
        let expected = format!(
            "agent.providers.media-provider.{entry} borrows this provider's brokered route, \
             which takes its key in {header}, and the {entry} tool sends it as \
             Authorization: Bearer"
        );
        assert!(
            problems.iter().any(|problem| problem == &expected),
            "{entry}: {problems:?}"
        );
    }
}

/// An App is read whole: its ids as numbers, its key as an absolute path,
/// and what each token asks for checked, so a typo is said at load rather
/// than found as a session that cannot start.
#[test]
fn a_github_app_is_read_whole_and_checked() {
    let with = |app: Value| {
        valid(json!({
            "github": {
                "token": "ghp-long-enough",
                "userName": "bot",
                "userEmail": "bot@example.com",
                "app": app,
            },
        }))
    };

    let config = validate_config(&with(json!({
        "appId": 42,
        "installationId": "7",
        "privateKeyPath": "/etc/errand/app.pem",
        "permissions": { "contents": "write", "issues": "read" },
        "repositories": ["errand"],
    })))
    .expect("resolves");
    let app = config.forge.unwrap().app.expect("the app");
    assert_eq!((app.app_id, app.installation_id), (42, 7));
    assert_eq!(app.permissions["issues"], "read");

    for (app, says) in [
        (
            json!({ "installationId": 7, "privateKeyPath": "/k.pem" }),
            "github.app.appId",
        ),
        (
            json!({ "appId": 1, "installationId": 7, "privateKeyPath": "k.pem" }),
            "absolute",
        ),
        (
            json!({ "appId": 1, "installationId": 7, "privateKeyPath": "/k.pem", "permissions": { "contents": "admin" } }),
            "permissions.contents",
        ),
        (
            json!({ "appId": 1, "installationId": 7, "privateKeyPath": "/k.pem", "repositories": ["o/r"] }),
            "without its owner",
        ),
        (
            json!({ "appId": 1, "installationId": 7, "privateKeyPath": "/k.pem", "key": "x" }),
            "github.app",
        ),
        (
            json!({ "appId": 1, "installationId": 7, "privateKeyPath": "/tmp/errand/state/app.pem" }),
            "outside every project and state root",
        ),
    ] {
        assert!(problems_contain(&with(app.clone()), says), "{app}");
    }
}

/// A misspelt route key is refused, since leaving the real one out lets every
/// call through, while a key errand does not read and resembles none of them
/// is left alone.
#[test]
fn a_misspelt_route_key_is_refused_rather_than_failing_open() {
    let with = |definition: Value| {
        valid(json!({
            "agent": {
                "provider": "anthropic",
                "providers": { "anthropic": definition },
            },
        }))
    };
    for (written, meant) in [
        ("strictCapabilites", "strictCapabilities"),
        ("capabilties", "capabilities"),
        ("placemnt", "placement"),
        ("StrictCapabilities", "strictCapabilities"),
        ("strict", "strictCapabilities"),
        ("capability", "capabilities"),
        ("strictCaps", "strictCapabilities"),
        ("place", "placement"),
        ("capab", "capabilities"),
        ("placem", "placement"),
        ("strictness", "strictCapabilities"),
    ] {
        assert!(
            problems_contain(
                &with(json!({ "credential": "secret-value", written: true })),
                &format!("did you mean {meant}?")
            ),
            "{written}"
        );
    }
    for unrelated in [
        "displayName",
        "platform",
        "plans",
        "strategy",
        "capital",
        "capacity",
    ] {
        validate_config(&with(
            json!({ "credential": "secret-value", unrelated: "x" }),
        ))
        .unwrap_or_else(|error| panic!("{unrelated} was refused: {error}"));
    }
}

/// An App key that a `..` or a link puts inside a root a session reads is
/// refused as one written there directly would be.
#[test]
fn an_app_key_reached_through_a_link_into_the_state_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let projects = root.path().join("projects");
    let keys = root.path().join("keys");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&projects).unwrap();
    std::os::unix::fs::symlink(&state, &keys).unwrap();
    std::fs::write(state.join("app.pem"), "key").unwrap();
    let with = |key: String| {
        valid(json!({
            "projectRoot": projects.display().to_string(),
            "stateDir": state.display().to_string(),
            "github": {
                "token": "ghp-long-enough",
                "userName": "bot",
                "userEmail": "bot@example.com",
                "app": { "appId": 1, "installationId": 2, "privateKeyPath": key },
            },
        }))
    };

    for key in [
        keys.join("app.pem").display().to_string(),
        format!("{}/../state/app.pem", projects.display()),
    ] {
        assert!(
            problems_contain(&with(key.clone()), "outside every project and state root"),
            "{key}"
        );
    }
}

#[test]
fn forge_urls_validate_authority_and_preserve_valid_addresses() {
    let config = |url: &str| {
        valid(json!({"forge": {
            "type": "forgejo", "url": url, "token": "forge-value",
            "userName": "Bot Name", "userEmail": "bot@example.com"
        }}))
    };
    for (url, expected) in [
        ("https://forge.example.com/", "https://forge.example.com"),
        (
            "http://localhost:3000/forge/",
            "http://localhost:3000/forge",
        ),
        ("https://[::1]:8443/forge", "https://[::1]:8443/forge"),
    ] {
        let forge = validate_config(&config(url)).unwrap().forge.unwrap();
        assert_eq!(forge.url.as_deref(), Some(expected));
    }
    for url in ["https://example.com/a b", "https://exa mple.com"] {
        let errors = problems_of(&config(url)).join("\n");
        assert!(
            errors.contains("forge.url must not contain whitespace"),
            "{url:?}: {errors}"
        );
    }
    for url in [
        "https://example.com:\u{0a}443",
        "https://example.com/path\u{0a}[credential]",
        "https://example.com:abc",
        "https://example.com:65536",
        "https://example.com:0",
        "https://example.com:",
        "https:///example.com",
        "https://[::1",
        "https://::1/",
        "https://user@example.com",
        "https://example.com/\"evil",
        "https://example.com/\\evil",
    ] {
        let errors = problems_of(&config(url)).join("\n");
        assert!(errors.contains("forge.url"), "{url:?}: {errors}");
    }
}

#[test]
fn forge_identity_cannot_inject_git_config() {
    for section in ["forge", "github"] {
        for field in ["userName", "userEmail"] {
            for value in [
                "name\n[core]\neditor = evil",
                "name\rvalue",
                "name\0value",
                "name\\n",
                "name\"",
                "name#comment",
                "name;comment",
            ] {
                let mut identity = json!({"token":"forge-value", "userName":"Bot Name", "userEmail":"bot@example.com"});
                identity[field] = json!(value);
                let mut raw = json!({});
                raw[section] = identity;
                let errors = problems_of(&valid(raw)).join("\n");
                assert!(
                    errors.contains(&format!("{section}.{field}")),
                    "{value:?}: {errors}"
                );
            }
        }
    }
}

#[test]
fn invalid_forge_type_does_not_cascade_to_type_specific_errors() {
    let errors = problems_of(&valid(json!({"forge": {
        "type": "unknown", "url": "https://forge.example.com", "app": {},
        "token": "forge-value", "userName": "Bot", "userEmail": "bot@example.com"
    }})))
    .join("\n");
    assert!(errors.contains("forge.type"));
    assert!(!errors.contains("forge.url"), "{errors}");
    assert!(!errors.contains("forge.app"), "{errors}");
}

#[test]
fn a_web_login_without_chat_is_refused() {
    let raw = json!({
        "agent": {
            "provider": "anthropic",
            "providers": { "anthropic": { "credential": "secret-value" } },
        },
        "projectRoot": "/tmp/errand/projects",
        "stateDir": "/tmp/errand/state",
        "web": {
            "login": { "clientId": "app", "clientSecret": "a-client-secret" },
        },
    });
    let problems = problems_of(&raw);
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("web.login needs chat")),
        "{problems:?}"
    );
}

#[test]
fn web_login_requires_both_credentials_only_when_configured() {
    assert!(validate_config(&valid(json!({ "web": {} }))).is_ok());
    let errors = problems_of(&valid(json!({ "web": { "login": {} } }))).join("\n");
    for field in ["clientId", "clientSecret"] {
        assert!(
            errors.contains(&format!("web.login.{field} is required")),
            "{errors}"
        );
    }
    assert!(
        validate_config(&valid(json!({ "web": { "login": {
        "clientId": "app", "clientSecret": "client-secret"
    } } })))
        .is_ok()
    );
}

/// A switch or model option kage would not read is refused by name, since the
/// writer would otherwise leave it out of the agent's configuration quietly.
#[test]
fn kage_options_kage_could_not_read_are_refused() {
    let problems = problems_of(&with_providers(&json!({
        "chat": {
            "credential": "k",
            "baseUrl": "https://gw.example/v1",
            "caching": "yes",
            "discover": { "defaults": { "interleaved": true } },
            "models": [
                { "id": "a", "interleaved": "thoughts" },
                { "id": "b", "cost": { "input": 3 } },
                { "id": "c", "cost": { "input": 3, "output": -1, "cacheRead": "cheap" } },
            ],
        },
    })))
    .join("\n");

    for expected in [
        "agent.providers.chat.caching must be true or false",
        "agent.providers.chat.models[0].interleaved must be one of: reasoning_content, \
         reasoning_details",
        "agent.providers.chat.models[1].cost needs output",
        "agent.providers.chat.models[2].cost.output must be a price",
        "agent.providers.chat.models[2].cost.cacheRead must be a price",
        "agent.providers.chat.discover.defaults.interleaved must be one of",
    ] {
        assert!(problems.contains(expected), "{expected}\n{problems}");
    }
}

/// The same options, well formed, load without a word.
#[test]
fn kage_options_kage_reads_are_accepted() {
    let config = with_providers(&json!({
        "chat": {
            "credential": "k",
            "baseUrl": "https://gw.example/v1",
            "caching": true,
            "toolUse": false,
            "models": [{
                "id": "a",
                "interleaved": "reasoning_content",
                "cost": { "input": 3, "output": 15, "cache_read": 0.3 },
            }],
        },
    }));

    assert!(validate_config(&config).is_ok(), "{config}");
}

/// A storage section names the extra pairs the daemon may place sessions on.
/// Both flags default to taking new sessions, and an absent section means
/// only the primary pair exists.
#[test]
fn storage_names_extra_roots_and_defaults_to_taking_sessions() {
    let config = validate_config(&valid(json!({
        "storage": {
            "roots": [
                { "projectRoot": "/srv/extra/projects", "stateDir": "/srv/extra/state" },
            ],
        },
    })))
    .expect("a storage section with one root resolves");

    let storage = config.storage.expect("the storage section");
    assert!(!storage.primary_draining);
    assert_eq!(storage.roots.len(), 1);
    assert_eq!(storage.roots[0].project_root, "/srv/extra/projects");
    assert_eq!(storage.roots[0].state_dir, "/srv/extra/state");
    assert!(!storage.roots[0].draining);

    let draining = validate_config(&valid(json!({
        "storage": {
            "primaryDraining": true,
            "roots": [
                {
                    "projectRoot": "/srv/extra/projects",
                    "stateDir": "/srv/extra/state",
                    "draining": true,
                },
            ],
        },
    })))
    .expect("a draining storage section resolves")
    .storage
    .expect("the storage section");
    assert!(draining.primary_draining);
    assert!(draining.roots[0].draining);

    assert!(
        validate_config(&valid(json!({})))
            .expect("a minimal file resolves")
            .storage
            .is_none()
    );
}

/// A misspelt key in the storage section or in one of its roots is refused,
/// since a setting that takes no effect is worse than one that is rejected.
#[test]
fn a_misspelled_storage_setting_is_refused_like_any_other() {
    assert!(problems_contain(
        &valid(json!({ "storage": { "primaryDrainig": true, "roots": [] } })),
        "storage.primaryDrainig is not a setting"
    ));
    assert!(problems_contain(
        &valid(json!({
            "storage": {
                "roots": [
                    {
                        "projectRoot": "/srv/extra/projects",
                        "stateDir": "/srv/extra/state",
                        "drainig": true,
                    },
                ],
            },
        })),
        "storage.roots[0].drainig is not a setting"
    ));
    assert!(problems_contain(
        &valid(json!({ "storage": { "oopsKey": true, "roots": [] } })),
        "storage.oopsKey is not a setting"
    ));
    assert!(problems_contain(
        &valid(json!({
            "storage": {
                "roots": [
                    {
                        "projectRoot": "/srv/extra/projects",
                        "stateDir": "/srv/extra/state",
                        "oopsKey": true,
                    },
                ],
            },
        })),
        "storage.roots[0].oopsKey is not a setting"
    ));
}

#[test]
fn a_root_repeating_the_primary_pair_is_refused() {
    assert!(problems_contain(
        &valid(json!({
            "storage": {
                "roots": [
                    {
                        "projectRoot": "/tmp/errand/projects",
                        "stateDir": "/tmp/errand/state",
                    },
                ],
            },
        })),
        "repeats the primary projectRoot and stateDir pair"
    ));
}

#[test]
fn the_repeated_primary_pair_refusal_names_primary_draining() {
    assert!(problems_contain(
        &valid(json!({
            "storage": {
                "roots": [
                    {
                        "projectRoot": "/tmp/errand/projects",
                        "stateDir": "/tmp/errand/state",
                    },
                ],
            },
        })),
        "set storage.primaryDraining instead of naming it as a root"
    ));
}

#[test]
fn a_relative_path_in_an_extra_root_names_its_indexed_label() {
    let problems = problems_of(&valid(json!({
        "storage": {
            "roots": [
                { "projectRoot": "projects", "stateDir": "/srv/one/state" },
                { "projectRoot": "/srv/two/projects", "stateDir": "state" },
            ],
        },
    })))
    .join("\n");

    assert!(
        problems.contains("storage.roots[0].projectRoot must be an absolute path"),
        "{problems}"
    );
    assert!(
        problems.contains("storage.roots[1].stateDir must be an absolute path"),
        "{problems}"
    );
}

#[test]
fn an_empty_storage_section_is_refused_as_a_no_op() {
    assert!(problems_contain(
        &valid(json!({ "storage": { "roots": [] } })),
        "storage is set but names nothing"
    ));
}

#[test]
fn storage_without_roots_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "storage": {} })),
        "storage.roots is required"
    ));
}

#[test]
fn storage_roots_that_are_not_a_list_are_refused() {
    assert!(problems_contain(
        &valid(json!({ "storage": { "roots": "/srv/extra" } })),
        "storage.roots must be a list of root pairs"
    ));
}

#[test]
fn a_root_entry_that_is_not_an_object_is_refused() {
    assert!(problems_contain(
        &valid(json!({ "storage": { "roots": ["/srv/extra"] } })),
        "storage.roots[0] must be an object naming projectRoot and stateDir"
    ));
}

#[test]
fn an_app_key_inside_an_extra_root_is_refused() {
    assert!(problems_contain(
        &valid(json!({
            "storage": {
                "roots": [
                    {
                        "projectRoot": "/srv/extra/projects",
                        "stateDir": "/srv/extra/state",
                    },
                ],
            },
            "github": {
                "token": "ghp-long-enough",
                "userName": "bot",
                "userEmail": "bot@example.com",
                "app": {
                    "appId": 1,
                    "installationId": 2,
                    "privateKeyPath": "/srv/extra/state/app.pem",
                },
            },
        })),
        "outside every project and state root"
    ));
}

/// An App key inside an extra root reached through a link is refused, because
/// the extra root is compared where it really is rather than as it is spelled.
#[cfg(unix)]
#[test]
fn an_app_key_inside_a_linked_extra_root_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let real_state = temp.path().join("real-extra-state");
    let extra_projects = temp.path().join("extra-projects");
    std::fs::create_dir_all(&real_state).unwrap();
    std::fs::create_dir_all(&extra_projects).unwrap();
    let key = real_state.join("app.pem");
    std::fs::write(&key, "key").unwrap();
    let linked_state = temp.path().join("linked-extra-state");
    std::os::unix::fs::symlink(&real_state, &linked_state).unwrap();

    assert!(
        !linked_state.starts_with(&key) && !key.starts_with(&linked_state),
        "the link and the key are not spelled inside one another"
    );

    let problems = problems_of(&valid(json!({
        "storage": {
            "roots": [
                {
                    "projectRoot": extra_projects.display().to_string(),
                    "stateDir": linked_state.display().to_string(),
                },
            ],
        },
        "github": {
            "token": "ghp-long-enough",
            "userName": "bot",
            "userEmail": "bot@example.com",
            "app": {
                "appId": 1,
                "installationId": 2,
                "privateKeyPath": key.display().to_string(),
            },
        },
    })));

    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("outside every project and state root"),
        "{problems:?}"
    );
}

#[test]
fn extra_roots_must_not_share_or_nest_paths() {
    let duplicate = problems_of(&valid(json!({
        "storage": {
            "roots": [
                { "projectRoot": "/srv/one/projects", "stateDir": "/srv/one/state" },
                { "projectRoot": "/srv/two/projects", "stateDir": "/srv/one/state" },
            ],
        },
    })))
    .join("\n");
    assert!(
        duplicate.contains(
            "storage.roots[1].stateDir and storage.roots[0].stateDir are the same directory"
        ),
        "{duplicate}"
    );

    let nested = problems_of(&valid(json!({
        "storage": {
            "roots": [
                { "projectRoot": "/srv/one/projects", "stateDir": "/srv/one/state" },
                { "projectRoot": "/srv/one/state/extra", "stateDir": "/srv/two/state" },
            ],
        },
    })))
    .join("\n");
    assert!(
        nested.contains(
            "storage.roots[1].projectRoot and storage.roots[0].stateDir must not sit inside one another"
        ),
        "{nested}"
    );
}

#[test]
fn two_extra_pairs_are_accepted() {
    let storage = validate_config(&valid(json!({
        "storage": {
            "roots": [
                { "projectRoot": "/srv/one/projects", "stateDir": "/srv/one/state" },
                { "projectRoot": "/srv/two/projects", "stateDir": "/srv/two/state" },
            ],
        },
    })))
    .expect("two extra pairs resolve")
    .storage
    .expect("the storage section");

    assert_eq!(storage.roots.len(), 2);
    assert_eq!(storage.roots[1].project_root, "/srv/two/projects");
    assert_eq!(storage.roots[1].state_dir, "/srv/two/state");
}

#[test]
fn an_empty_storage_is_accepted_when_the_primary_drains() {
    let storage = validate_config(&valid(json!({
        "storage": { "primaryDraining": true, "roots": [] },
    })))
    .expect("a draining primary with no extra roots resolves")
    .storage
    .expect("the storage section");

    assert!(storage.primary_draining);
    assert!(storage.roots.is_empty());
}

#[test]
fn two_extra_roots_may_not_share_a_project_root() {
    assert!(problems_contain(
        &valid(json!({
            "storage": {
                "roots": [
                    { "projectRoot": "/srv/one/projects", "stateDir": "/srv/one/state" },
                    { "projectRoot": "/srv/one/projects", "stateDir": "/srv/two/state" },
                ],
            },
        })),
        "storage.roots[1].projectRoot and storage.roots[0].projectRoot are the same directory"
    ));
}

#[test]
fn two_extra_roots_may_not_name_the_same_pair() {
    assert!(problems_contain(
        &valid(json!({
            "storage": {
                "roots": [
                    { "projectRoot": "/srv/one/projects", "stateDir": "/srv/one/state" },
                    { "projectRoot": "/srv/one/projects", "stateDir": "/srv/one/state" },
                ],
            },
        })),
        "storage.roots[1].projectRoot and storage.roots[0].projectRoot are the same directory"
    ));
}

#[test]
fn a_root_project_inside_its_own_state_is_refused() {
    assert!(problems_contain(
        &valid(json!({
            "storage": {
                "roots": [
                    { "projectRoot": "/srv/one/state/projects", "stateDir": "/srv/one/state" },
                ],
            },
        })),
        "storage.roots[0].projectRoot and storage.roots[0].stateDir must be separate directories"
    ));
}

#[test]
fn a_root_state_inside_its_own_project_is_refused() {
    assert!(problems_contain(
        &valid(json!({
            "storage": {
                "roots": [
                    { "projectRoot": "/srv/one/projects", "stateDir": "/srv/one/projects/state" },
                ],
            },
        })),
        "storage.roots[0].projectRoot and storage.roots[0].stateDir must be separate directories"
    ));
}

#[test]
fn a_parent_step_may_not_hide_a_root_inside_another() {
    assert!(problems_contain(
        &valid(json!({
            "storage": {
                "roots": [
                    { "projectRoot": "/srv/one/projects", "stateDir": "/srv/one/state" },
                    {
                        "projectRoot": "/srv/one/projects/../state/nested",
                        "stateDir": "/srv/two/state",
                    },
                ],
            },
        })),
        "storage.roots[1].projectRoot and storage.roots[0].stateDir must not sit inside one another"
    ));
}

/// An extra root spelled as a link that really points inside the primary state
/// root is refused, because the comparison is made where each path really is.
#[cfg(unix)]
#[test]
fn an_extra_root_reached_through_a_link_into_the_primary_state_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let primary_projects = temp.path().join("primary-projects");
    let primary_state = temp.path().join("primary-state");
    let nested = primary_state.join("nested");
    let extra_projects = temp.path().join("extra-projects");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&extra_projects).unwrap();
    let link = temp.path().join("linked-state");
    std::os::unix::fs::symlink(&nested, &link).unwrap();

    assert!(
        !link.starts_with(&primary_state),
        "the link is not spelled inside the primary state"
    );

    let problems = problems_of(&valid(json!({
        "projectRoot": primary_projects.display().to_string(),
        "stateDir": primary_state.display().to_string(),
        "storage": {
            "roots": [
                {
                    "projectRoot": extra_projects.display().to_string(),
                    "stateDir": link.display().to_string(),
                },
            ],
        },
    })))
    .join("\n");

    assert!(
        problems.contains("storage.roots[0].stateDir and stateDir must not sit inside one another"),
        "{problems}"
    );
}

/// A fleet is absent until the file names one, and an empty node list is a
/// mistake worth naming rather than a fleet that quietly places nothing.
#[test]
fn an_absent_fleet_is_none_and_an_empty_list_is_refused() {
    let none = validate_config(&valid(json!({}))).expect("a minimal file resolves");
    assert_eq!(none.fleet, None);

    let problems = problems_of(&valid(json!({ "fleet": { "nodes": [] } })));
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("fleet.nodes is empty")),
        "{problems:?}"
    );
}

/// One node is read whole: its name, where to reach it, its identity file
/// and the limits it advertises on its own, under the epoch the operator
/// wrote.
#[test]
fn a_fleet_names_its_nodes_addresses_identity_files_limits_and_epoch() {
    let config = validate_config(&valid(json!({
        "fleet": {
            "epoch": 7,
            "nodes": [
                {
                    "name": "node-a",
                    "address": "ssh://node-a.example",
                    "identityFile": "a-node-key",
                    "limits": {
                        "maxConcurrentTurns": 8,
                        "maxLiveSessions": 16,
                        "maxQueueLength": 64,
                    },
                },
                {
                    "name": "node-b",
                    "address": "ssh://node-b.example",
                    "identityFile": "b-node-key",
                },
            ],
        },
    })))
    .expect("the fleet resolves");

    let fleet = config.fleet.expect("a fleet");
    assert_eq!(fleet.epoch, 7);
    assert_eq!(fleet.nodes.len(), 2);
    assert_eq!(fleet.nodes[0].name, "node-a");
    assert_eq!(fleet.nodes[0].address, "ssh://node-a.example");
    assert_eq!(fleet.nodes[0].identity_file, "a-node-key");
    assert_eq!(fleet.nodes[0].limits.max_concurrent_turns, 8);
    assert_eq!(fleet.nodes[0].limits.max_live_sessions, 16);
    assert_eq!(fleet.nodes[0].limits.max_queue_length, 64);
    assert_eq!(
        fleet.nodes[1].limits.max_concurrent_turns,
        defaults::MAX_CONCURRENT_TURNS
    );
}

/// A node address that starts with `-` would reach ssh as an option, so the
/// file is refused with the URI form to use instead.
#[test]
fn a_node_address_that_reads_as_an_option_is_refused() {
    assert!(problems_contain(
        &valid(json!({
            "fleet": {
                "nodes": [{
                    "name": "node-a",
                    "address": "-oProxyCommand=touch /tmp/owned",
                    "identityFile": "a-key",
                }],
            },
        })),
        "fleet.nodes[0].address must not start with '-'"
    ));
}

/// A fleet with no epoch says it is the first list; an epoch is reported
/// unchanged rather than derived from the nodes.
#[test]
fn a_fleet_epoch_defaults_to_zero_and_is_reported_as_written() {
    let raw = |epoch: Value| {
        valid(json!({
            "fleet": {
                "epoch": epoch,
                "nodes": [
                    { "name": "node-a", "address": "ssh://a.example", "identityFile": "a-key" },
                ],
            },
        }))
    };
    let config = validate_config(&raw(json!(0))).expect("zero resolves");
    assert_eq!(config.fleet.expect("a fleet").epoch, 0);

    let config = validate_config(&valid(json!({
        "fleet": {
            "nodes": [{ "name": "node-a", "address": "ssh://a.example", "identityFile": "a-key" }],
        },
    })))
    .expect("an omitted epoch resolves");
    assert_eq!(config.fleet.expect("a fleet").epoch, defaults::FLEET_EPOCH);

    let config = validate_config(&raw(json!(u64::MAX))).expect("the largest epoch resolves");
    assert_eq!(config.fleet.expect("a fleet").epoch, u64::MAX);
}

/// A fraction, a negative count or a number past what a u64 holds is not an
/// epoch two heads could agree on, and is refused rather than clipped.
#[test]
fn a_fleet_epoch_must_be_a_finite_whole_count() {
    // A float past the range a u64 holds exactly is refused rather than
    // clipped to the largest epoch. Parsed from JSON text so no cast rounds it.
    let too_large: Value = serde_json::from_str("18446744073709551616.0")
        .expect("a finite float past the u64 range parses");
    for bad in [
        json!(-1),
        json!(2.5),
        json!("7"),
        json!(null),
        json!(true),
        too_large,
    ] {
        let raw = valid(json!({
            "fleet": {
                "epoch": bad,
                "nodes": [{ "name": "node-a", "address": "ssh://a.example", "identityFile": "a-key" }],
            },
        }));
        let problems = problems_of(&raw);
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("fleet.epoch ")),
            "{bad} was not refused: {problems:?}"
        );
    }
}

/// Two nodes cannot share a name: status and placement both name a node by it.
#[test]
fn duplicate_node_names_are_refused() {
    let problems = problems_of(&valid(json!({
        "fleet": {
            "nodes": [
                { "name": "node-a", "address": "ssh://a.example", "identityFile": "a-key" },
                { "name": "node-a", "address": "ssh://b.example", "identityFile": "b-key" },
            ],
        },
    })));
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("fleet.nodes.node-a repeats a node name")),
        "{problems:?}"
    );
}

/// A node without a usable name, address or identity file cannot be reached or told
/// apart, so the whole section is refused rather than half loaded.
#[test]
fn empty_node_fields_are_refused() {
    for field in ["name", "address", "identityFile"] {
        for bad in [json!(""), json!("   "), json!(7), json!(null)] {
            let mut node = json!({
                "name": "node-a",
                "address": "ssh://a.example",
                "identityFile": "a-key",
            });
            node[field] = bad.clone();
            let problems = problems_of(&valid(json!({
                "fleet": { "nodes": [node] },
            })));
            assert!(
                problems
                    .iter()
                    .any(|problem| problem.contains(&format!("fleet.nodes[0].{field}"))),
                "{field} {bad} was not refused: {problems:?}"
            );
        }
    }
}

/// A setting that takes no effect is worse than one that is rejected, at the
/// fleet root, on a node and in its advertised limits alike.
#[test]
fn unknown_fleet_keys_are_refused() {
    let problems = problems_of(&valid(json!({
        "fleet": {
            "epch": 1,
            "nodes": [
                {
                    "name": "node-a", "address": "ssh://a.example", "identityFile": "a-key",
                    "adress": "ssh://typo.example",
                    "limits": { "maxLiveSessionss": 4 },
                },
            ],
        },
    })));
    let said = problems.join("\n");
    assert!(said.contains("fleet.epch is not a setting"), "{said}");
    assert!(
        said.contains("fleet.nodes[0].adress is not a setting"),
        "{said}"
    );
    assert!(
        said.contains("fleet.nodes[0].limits.maxLiveSessionss is not a setting"),
        "{said}"
    );
}

/// A fleet that is not an object, and nodes that are not a list or not
/// objects, are refused with the shape they should have.
#[test]
fn malformed_fleet_shapes_are_refused() {
    for (fleet, says) in [
        (json!(5), "fleet must be an object"),
        (json!({}), "fleet.nodes is required"),
        (json!({ "nodes": "node-a" }), "fleet.nodes must be a list"),
        (json!({ "nodes": [3] }), "fleet.nodes[0] must be an object"),
        (
            json!({ "nodes": [{ "name": "n", "address": "a", "identityFile": "k", "limits": 3 }] }),
            "fleet.nodes[0].limits must be an object",
        ),
    ] {
        let problems = problems_of(&valid(json!({ "fleet": fleet })));
        assert!(
            problems.iter().any(|problem| problem.contains(says)),
            "{fleet} was not refused with {says}: {problems:?}"
        );
    }
}

/// A node's advertised limits are checked where they are written, and a bad
/// one names the node rather than the top-level limits section.
#[test]
fn a_node_limit_that_cannot_be_trusted_is_refused_by_node() {
    let problems = problems_of(&valid(json!({
        "fleet": {
            "nodes": [
                {
                    "name": "node-a", "address": "ssh://a.example", "identityFile": "a-key",
                    "limits": { "maxConcurrentTurns": 0, "allowedAttachmentHosts": ["not-a-host"] },
                },
            ],
        },
    })));
    let said = problems.join("\n");
    assert!(
        said.contains("fleet.nodes[0].limits.maxConcurrentTurns"),
        "{said}"
    );
    assert!(
        said.contains("fleet.nodes[0].limits.allowedAttachmentHosts"),
        "{said}"
    );
}
