//! Tests for redaction, ported from `redact_test.ts`.

use serde_json::{Value, json};

use super::{MINTED_PREFIX, REDACTION, contains_secret, redact_config, redact_text, secret_values};
use crate::config::load::{Environment, load_config};
use crate::config::schema::{Config, SECRET_PATHS};
use crate::config::validate::validate_config;

const TOKEN: &str = "chat-token-2f8a41cc";
const CREDENTIAL: &str = "sk-live-9f3c7a11d4e6";
const GITHUB_TOKEN: &str = "ghp-4b1d90ff7ac2";
const PROVIDER_KEY: &str = "zai-5c2e80bb41af";
const SECOND_KEY: &str = "muse-77ad13e9f0b2";
const LOGIN_SECRET: &str = "oauth-3e91c0d27b55";
const ENV_SECRET: &str = "envvar-8c41d0e92b76";

fn config() -> Config {
    load_config(
        "/anywhere",
        |_| {
            Ok(json!({
                "chat": { "token": TOKEN, "channelId": "c", "allowedUserIds": ["u"] },
                "agent": {
                    "provider": "anthropic",
                    "providers": {
                        "anthropic": { "credentialName": "ANTHROPIC_API_KEY",
                                       "credential": CREDENTIAL },
                        "zai": { "credential": PROVIDER_KEY,
                                 "options": { "baseURL": "https://api.example/v1" } },
                        "muse": { "credential": SECOND_KEY },
                    },
                },
                "github": { "token": GITHUB_TOKEN, "userName": "errand-bot",
                            "userEmail": "bot@example.com" },
                "web": { "login": { "clientId": "app", "clientSecret": LOGIN_SECRET } },
                "sandbox": { "env": { "MY_API_KEY": ENV_SECRET } },
                "projectRoot": "/tmp/errand/projects",
                "stateDir": "/tmp/errand/state",
            })
            .to_string())
        },
        &Environment::new(),
        |_| false,
    )
    .expect("a valid configuration")
}

#[test]
fn the_configuration_can_be_logged_with_every_secret_field_blanked() {
    let shown = redact_config(&config()).to_string();

    assert!(!shown.contains(TOKEN));
    assert!(!shown.contains(CREDENTIAL));
    assert!(!shown.contains(GITHUB_TOKEN));
    assert!(!shown.contains(LOGIN_SECRET));
    // An operator names their own providers, so these are found by walking
    // rather than by the fixed paths.
    assert!(
        !shown.contains(PROVIDER_KEY),
        "a defined provider's key: {shown}"
    );
    assert!(
        !shown.contains(SECOND_KEY),
        "a second provider's key: {shown}"
    );
    assert!(
        !shown.contains(ENV_SECRET),
        "a session environment value: {shown}"
    );
    // The name of the variable stays, so the operator can still read what is
    // set; only the value is gone.
    assert!(shown.contains("MY_API_KEY"));
    assert_eq!(shown.matches(REDACTION).count(), SECRET_PATHS.len() + 3 + 1);
    // What is not a secret is still there to read.
    assert!(shown.contains("https://api.example/v1"));
}

/// Blanking a copy: the running daemon still needs the real values.
#[test]
fn redacting_for_the_log_does_not_disturb_the_configuration() {
    let held = config();
    let _ = redact_config(&held);

    assert_eq!(held.chat.as_ref().expect("chat is configured").token, TOKEN);
}

#[test]
fn what_a_running_session_must_scrub_is_every_secret_it_holds() {
    let mut held = secret_values(&config());
    held.sort();
    let mut expected = vec![
        TOKEN.to_owned(),
        CREDENTIAL.to_owned(),
        GITHUB_TOKEN.to_owned(),
        PROVIDER_KEY.to_owned(),
        SECOND_KEY.to_owned(),
        LOGIN_SECRET.to_owned(),
        ENV_SECRET.to_owned(),
    ];
    expected.sort();

    assert_eq!(held, expected);
}

/// A section that is not configured has no secret, and gains no field.
#[test]
fn a_secret_in_a_section_that_was_omitted_is_simply_not_there() {
    let mut without_github = config();
    without_github.forge = None;

    let mut held = secret_values(&without_github);
    held.sort();
    let mut expected = vec![
        TOKEN.to_owned(),
        CREDENTIAL.to_owned(),
        PROVIDER_KEY.to_owned(),
        SECOND_KEY.to_owned(),
        LOGIN_SECRET.to_owned(),
        ENV_SECRET.to_owned(),
    ];
    expected.sort();
    assert_eq!(held, expected);
    assert_eq!(
        redact_config(&without_github).get("forge"),
        Some(&Value::Null)
    );
}

#[test]
fn a_secret_is_scrubbed_wherever_it_appears_in_free_text() {
    let text = format!("Authorization: Bearer {CREDENTIAL}\nretrying with {CREDENTIAL}");

    let scrubbed = redact_text(&text, &[CREDENTIAL.to_owned()]);

    assert!(!scrubbed.contains(CREDENTIAL));
    assert_eq!(scrubbed.matches(REDACTION).count(), 2);
    assert!(scrubbed.starts_with("Authorization: Bearer "));
}

/// A configuration can hold a short value in a secret field. Replacing it
/// everywhere would rewrite ordinary prose without hiding anything worth
/// hiding, so it is left alone in text and blanked structurally instead.
#[test]
fn a_value_too_short_to_be_a_credential_is_not_scrubbed_from_prose() {
    assert_eq!(
        redact_text("the cat sat on the mat", &["cat".to_owned()]),
        "the cat sat on the mat"
    );

    let mut shortened = config();
    shortened.chat.as_mut().expect("chat is configured").token = "short".to_owned();
    let mut held = secret_values(&shortened);
    held.sort();
    let mut expected = vec![
        CREDENTIAL.to_owned(),
        GITHUB_TOKEN.to_owned(),
        PROVIDER_KEY.to_owned(),
        SECOND_KEY.to_owned(),
        LOGIN_SECRET.to_owned(),
        ENV_SECRET.to_owned(),
    ];
    expected.sort();
    assert_eq!(held, expected);
}

#[test]
fn text_holding_no_secret_is_returned_as_it_was() {
    assert_eq!(
        redact_text("nothing to see", &[CREDENTIAL.to_owned()]),
        "nothing to see"
    );
    assert_eq!(REDACTION, "[redacted]");
}

/// A second provider's key is as much a secret as the first one's.
#[test]
fn a_defined_providers_credential_is_scrubbed_too() {
    let config = validate_config(&json!({
        "chat": { "token": "chat-token-value", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "zai",
            "providers": {
                "zai": { "credentialName": "K", "credential": "the-default-key" },
                "meta": { "baseUrl": "https://api.meta.example/v1",
                                     "credential": "the-meta-key" },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("resolves");

    let secrets = secret_values(&config);
    assert!(secrets.contains(&"the-meta-key".to_owned()));
    assert!(secrets.contains(&"the-default-key".to_owned()));
    assert!(redact_text("key=the-meta-key here", &secrets).contains(REDACTION));
}

/// A secret minted for a session is scrubbed by its shape, though no list
/// names it: it is minted after the session's list is fixed.
#[test]
fn a_minted_session_secret_is_scrubbed_without_being_listed() {
    let minted = format!("{MINTED_PREFIX}{}", "0123456789abcdef".repeat(4));
    assert_eq!(
        redact_text(
            &format!("KEY={minted}\nPROXY=http://session:{minted}@h"),
            &[]
        ),
        "KEY=[redacted]\nPROXY=http://session:[redacted]@h"
    );
    // Two in a row, and one run into more hex: each minted value goes, and
    // what follows it stays.
    assert_eq!(
        redact_text(&format!("{minted}{minted}f"), &[]),
        "[redacted][redacted]f"
    );
}

/// Output is cut to length before it is reported, so what is left of a
/// minted secret is scrubbed too. The prefix with no digit after it is prose
/// naming the shape, and is left as written.
#[test]
fn a_cut_minted_secret_is_scrubbed_and_the_bare_prefix_is_not() {
    let cut = format!("{MINTED_PREFIX}{}", "a".repeat(63));
    assert_eq!(redact_text(&format!("KEY={cut}"), &[]), "KEY=[redacted]");
    assert_eq!(redact_text(&format!("{cut}g"), &[]), "[redacted]g");
    for text in [
        format!("values look like {MINTED_PREFIX}<hex>"),
        format!("ends with {MINTED_PREFIX}"),
    ] {
        assert_eq!(redact_text(&text, &[]), text);
    }
}

/// A file is sent in pieces, and a token split across two of them must not
/// slip through because neither piece held all of it.
#[test]
fn a_secret_split_across_pieces_is_still_scrubbed() {
    let secrets = [CREDENTIAL.to_owned(), GITHUB_TOKEN.to_owned()];
    let whole = format!("export KEY={CREDENTIAL}\ntoken {GITHUB_TOKEN} end");

    for size in 1..whole.len() {
        let mut scrubber = super::ByteScrubber::new(&secrets);
        let mut out = Vec::new();
        for piece in whole.as_bytes().chunks(size) {
            out.extend(scrubber.push(piece));
        }
        out.extend(scrubber.finish());
        let out = String::from_utf8(out).unwrap();

        assert_eq!(out, redact_text(&whole, &secrets), "pieces of {size}");
    }
}

#[test]
fn bytes_with_no_secret_pass_through_unchanged() {
    let mut scrubber = super::ByteScrubber::new(&[CREDENTIAL.to_owned()]);
    let mut out = scrubber.push(b"\x00\xffbinary");
    out.extend(scrubber.push(b" data"));
    out.extend(scrubber.finish());

    assert_eq!(out, b"\x00\xffbinary data");
}

/// What cannot be scrubbed is checked for a secret instead, as bytes, under
/// the same floor and with minted secrets known by their shape.
#[test]
fn bytes_are_checked_for_a_secret_under_the_same_floor() {
    let secrets = ["eight-ch".to_owned(), "seven-c".to_owned(), String::new()];
    assert!(contains_secret(b"xx eight-ch xx", &secrets));
    assert!(!contains_secret(b"xx seven-c xx", &secrets));
    assert!(!contains_secret(b"eight", &secrets));
    assert!(!contains_secret(b"", &secrets));

    let mut binary = vec![0xff, 0x00, 0xfe];
    binary.extend_from_slice(b"eight-ch");
    assert!(contains_secret(&binary, &secrets));

    assert!(contains_secret(
        format!("k={MINTED_PREFIX}a").as_bytes(),
        &[]
    ));
    assert!(!contains_secret(
        format!("the {MINTED_PREFIX}<hex> shape").as_bytes(),
        &[]
    ));
}

/// A minted value is scrubbed from bytes by its shape, as it is from text,
/// with no list naming it and however the bytes are cut into pieces.
#[test]
fn bytes_lose_a_minted_value_by_its_shape_across_any_cut() {
    let minted = format!("{}{}", super::MINTED_PREFIX, "ab12".repeat(16));
    let file = format!("before {minted} after").into_bytes();
    for cut in 1..file.len() {
        let mut scrubber = super::ByteScrubber::new(&[]);
        let mut out = scrubber.push(&file[..cut]);
        out.extend(scrubber.push(&file[cut..]));
        out.extend(scrubber.finish());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("before {} after", super::REDACTION),
            "cut at {cut}"
        );
    }
}
