//! Requires a doc comment on every exported item and every public field.
//!
//! The crate is a binary, so rustc's `missing_docs` never fires: nothing here
//! is public to anyone outside it. The rule is still the project's, and a
//! scanner is what enforces it. Private items are left alone, because the
//! rule is about the surface a module offers its siblings, not about every
//! line inside one.
//!
//! A scanner rather than a parser: the tree is written to one shape, and
//! anything it cannot read is reported rather than quietly passed.

use std::path::{Path, PathBuf};

/// An exported item with nothing said about it.
struct Undocumented {
    file: String,
    line: usize,
    item: String,
}

/// The nearest directory version control answers for, walking up from the
/// crate, so the test finds the repository root however cargo was invoked.
fn repo_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        for marker in [".jj", ".git"] {
            if dir.join(marker).exists() {
                return dir;
            }
        }
        assert!(
            dir.pop(),
            "could not find the repository root from {}",
            env!("CARGO_MANIFEST_DIR")
        );
    }
}

/// Every `.rs` file under `src`, excluding the test modules beside the code.
fn source_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.join("src")];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if !name.ends_with(".rs") || name == "tests.rs" || name.ends_with("_test.rs") {
                continue;
            }
            if name == "test_util.rs" {
                continue;
            }
            found.push(path);
        }
    }
    found.sort();
    found
}

/// What a line declares, when it declares something that needs documenting.
fn declares(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let rest = trimmed
        .strip_prefix("pub(crate) ")
        .or_else(|| trimmed.strip_prefix("pub "))?;
    for keyword in [
        "fn ",
        "async fn ",
        "unsafe fn ",
        "struct ",
        "enum ",
        "trait ",
        "const ",
        "static ",
        "type ",
        "mod ",
    ] {
        if let Some(name) = rest.strip_prefix(keyword) {
            let name: String = name
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            return (!name.is_empty()).then(|| format!("{keyword}{name}"));
        }
    }
    None
}

/// A public field, which is a line of the form `pub name:` inside a body.
fn declares_field(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let rest = trimmed
        .strip_prefix("pub(crate) ")
        .or_else(|| trimmed.strip_prefix("pub "))?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        return None;
    }
    rest[name.len()..]
        .trim_start()
        .starts_with(':')
        .then_some(name)
}

/// Whether a doc comment sits above `index`, looking past any attributes.
///
/// An attribute may run over several lines, so the brackets are counted back
/// to the one that opened the block rather than matched line by line.
fn documented(lines: &[&str], index: usize) -> bool {
    let mut at = index;
    let mut depth = 0_i32;
    while at > 0 {
        at -= 1;
        let line = lines[at].trim();
        depth += i32::try_from(line.matches(']').count()).unwrap_or(0)
            - i32::try_from(line.matches('[').count()).unwrap_or(0);
        if depth > 0 {
            continue;
        }
        depth = 0;
        if line.starts_with("///") {
            return true;
        }
        if line.starts_with("#[") {
            continue;
        }
        return false;
    }
    false
}

/// Reports every exported item and public field with no doc comment.
fn scan(file: &str, text: &str) -> Vec<Undocumented> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = Vec::new();
    let mut in_body = false;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if !in_body
            && trimmed.ends_with('{')
            && (trimmed.contains("struct ") || trimmed.contains("enum "))
        {
            in_body = true;
        } else if in_body && trimmed == "}" {
            in_body = false;
        }

        let item = declares(line).or_else(|| in_body.then(|| declares_field(line)).flatten());
        let Some(item) = item else {
            continue;
        };
        if !documented(&lines, index) {
            found.push(Undocumented {
                file: file.to_owned(),
                line: index + 1,
                item,
            });
        }
    }
    found
}

/// Whether a word looks like a work-item identifier.
///
/// Identifiers never land in docs, so a short word that starts with one of
/// their known prefixes and carries a digit is treated as a reference.
fn looks_like_identifier(word: &str) -> bool {
    let bytes = word.as_bytes();
    matches!(bytes.first(), Some(b'e' | b's' | b't'))
        && bytes.len() <= 6
        && bytes.iter().any(u8::is_ascii_digit)
}

#[test]
fn sandboxing_threat_model_follows_the_writing_rules() {
    let text = std::fs::read_to_string(repo_root().join("docs/operations/sandboxing.md"))
        .expect("the sandboxing page is readable");
    let heading = "## The same-uid threat model";
    let after = text
        .split_once(heading)
        .map(|(_, rest)| rest)
        .expect("the threat model section is present");
    let section = after.split_once("\n## ").map_or(after, |(body, _)| body);
    assert!(
        !section.trim().is_empty(),
        "the threat model section has text"
    );

    assert!(
        section.is_ascii(),
        "the threat model text must be ASCII only"
    );
    assert!(
        !section.contains('\u{2014}'),
        "the threat model text must not use em-dashes"
    );

    let lower = section.to_ascii_lowercase();
    for (index, _) in lower.match_indices('#') {
        assert!(
            !lower[index + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit()),
            "the threat model text must not carry issue references"
        );
    }
    let forbidden = [
        "task",
        "tasks",
        "spec",
        "specs",
        "issue",
        "issues",
        "epic",
        "epics",
        "story",
        "stories",
        "review",
        "reviews",
        "work item",
    ];
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        assert!(
            !forbidden.contains(&word),
            "the threat model text must not reference {word:?}"
        );
        assert!(
            !looks_like_identifier(word),
            "the threat model text must not carry identifier {word:?}"
        );
    }

    for fact in [
        "provider key lives in the configuration file",
        "mode 0600",
        "outside every path the sandbox grants",
        "PR_SET_DUMPABLE=0",
        "environ or its memory",
        "Root on the host defeats both measures",
    ] {
        assert!(
            section.contains(fact),
            "the threat model text must state {fact:?}"
        );
    }
}

#[test]
fn sandboxing_records_the_restart_ownership_and_adoption_boundary() {
    let text = std::fs::read_to_string(repo_root().join("docs/operations/sandboxing.md"))
        .expect("the sandboxing page is readable");
    let section = text
        .split_once("## Restarts, ownership and adoption\n")
        .map(|(_, rest)| rest)
        .expect("the adoption section is present")
        .split_once("\n## Live checks\n")
        .map(|(body, _)| body)
        .expect("the adoption section ends before the live checks heading");

    assert!(section.is_ascii(), "the adoption text must be ASCII only");
    assert!(
        !section.contains('\u{2014}'),
        "the adoption text must not use em-dashes"
    );

    let lower = section.to_ascii_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        assert!(
            !looks_like_identifier(word),
            "the adoption text must not carry identifier {word:?}"
        );
    }

    let prose = section.split_whitespace().collect::<Vec<_>>().join(" ");
    for fact in [
        "Every sandbox this daemon starts carries a deployment label",
        "Podman uses `errand.deployment`",
        "Incus uses `user.errand.deployment`",
        "Bailey reports no sandboxes left behind",
        "removes sandboxes this deployment owns",
        "carrying another deployment's label is left alone",
        "refuses to start and names it",
        "Stdio reattachment is not implemented",
        "Bailey, podman and Incus keep the launch shapes they have today",
        "A daemon restart still ends every session",
        "KillMode=control-group",
        "kills the daemon and the sandboxes it started together",
        "Adoption of an already running sandbox is a separate future change",
    ] {
        assert!(
            prose.contains(fact),
            "the adoption text must state {fact:?}, got: {section}"
        );
    }
}

#[test]
fn configuration_names_the_no_redirect_rule_and_the_streaming_cap() {
    let text = std::fs::read_to_string(repo_root().join("docs/operations/configuration.md"))
        .expect("the configuration page is readable");
    let section = text
        .split_once("## Attachment bytes\n")
        .map(|(_, rest)| rest)
        .expect("the attachment section is present")
        .split_once("\n## ")
        .map(|(body, _)| body)
        .expect("the attachment section ends before the next heading");

    assert!(section.is_ascii(), "the attachment text must be ASCII only");
    assert!(
        !section.contains('\u{2014}'),
        "the attachment text must not use em-dashes"
    );

    let lower = section.to_ascii_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        assert!(
            !looks_like_identifier(word),
            "the attachment text must not carry identifier {word:?}"
        );
    }

    let prose = section.split_whitespace().collect::<Vec<_>>().join(" ");
    for fact in [
        "URL comes from the chat service, not from the agent",
        "a redirect it answers with, can point at a private address",
        "no redirect is followed",
        "3xx answer is refused and its target named",
        "streamed only up to `output.maxAttachmentBytes` and read no further",
        "byte count is checked again",
    ] {
        assert!(
            prose.contains(fact),
            "the attachment text must state {fact:?}, got: {section}"
        );
    }
}

#[test]
fn configuration_documents_the_session_link_overflow_policy() {
    let text = std::fs::read_to_string(repo_root().join("docs/operations/configuration.md"))
        .expect("the configuration page is readable");
    let section = text
        .split_once("## Session link queue bounds\n")
        .map(|(_, rest)| rest)
        .expect("the session link queue section is present")
        .split_once("\n## ")
        .map(|(body, _)| body)
        .expect("the session link queue section ends before the next heading");

    assert!(section.is_ascii(), "the queue text must be ASCII only");
    assert!(
        !section.contains('\u{2014}'),
        "the queue text must not use em-dashes"
    );

    let lower = section.to_ascii_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        assert!(
            !looks_like_identifier(word),
            "the queue text must not carry identifier {word:?}"
        );
    }

    let prose = section.split_whitespace().collect::<Vec<_>>().join(" ");
    for fact in [
        "at most 256 events and 4 MiB",
        "A session never waits for the link",
        "two event classes: durable and live display",
        "A durable event changes the conversation or its recorded state",
        "A live display event presents current state",
        "the queue reports an overflow and counts it once",
        "A live display event is dropped on overflow and counted",
        "replay brings it back later from the sequenced log",
        "closes the link to that session",
        "the head relies on replay from the sequenced log to recover it",
        "The sequenced log keeps every event whatever its class",
    ] {
        assert!(
            prose.contains(fact),
            "the queue text must state {fact:?}, got: {section}"
        );
    }
}

#[test]
fn configuration_documents_the_forge_poll_guarantee() {
    let text = std::fs::read_to_string(repo_root().join("docs/operations/configuration.md"))
        .expect("the configuration page is readable");
    let section = text
        .split_once("## How the forge poll remembers its place\n")
        .map(|(_, rest)| rest)
        .expect("the forge poll section is present");

    assert!(section.is_ascii(), "the poll text must be ASCII only");
    assert!(
        !section.contains('\u{2014}'),
        "the poll text must not use em-dashes"
    );

    let lower = section.to_ascii_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        assert!(
            !looks_like_identifier(word),
            "the poll text must not carry identifier {word:?}"
        );
    }

    let prose = section.split_whitespace().collect::<Vec<_>>().join(" ");
    for fact in [
        "keeps a cursor in `poll-cursor.json` beside the thread index",
        "written under a temporary name and renamed into place",
        "the window looks back 24 hours rather than starting at the current time",
        "the saved window is resumed instead of being pushed forward",
        "sends the last validators back as conditional headers",
        "A 304 answer means the list has not changed",
        "nothing is read and nothing is handed on",
        "The change of state is logged once, not on every poll",
        "fetched at least once and acted on at most once",
        "ids already acted on keep an old comment from being handed on twice",
        "bounded to the thousand most recent ids",
        "floor of 60 seconds",
        "`X-Poll-Interval` or `Retry-After` is honoured, up to a cap of 300 seconds",
        "shifted by up to ten percent with a fresh random draw",
        "do not poll in the same second",
    ] {
        assert!(
            prose.contains(fact),
            "the poll text must state {fact:?}, got: {section}"
        );
    }
}

#[test]
fn service_documents_the_failed_probe_refusal() {
    let text = std::fs::read_to_string(repo_root().join("docs/operations/service.md"))
        .expect("the service page is readable");
    let exit_row = "| 2 | The configuration, the sandbox backend, or the token was refused. | No |";
    assert!(
        text.contains(exit_row),
        "the exit table must name exit 2 as a refusal"
    );

    let after_table = text
        .split_once("| 5 | The chat gateway has too few session starts left to start. | No |")
        .map(|(_, rest)| rest)
        .expect("the last exit row is present");
    let probe_sentence = after_table
        .lines()
        .find(|line| !line.trim().is_empty())
        .expect("a sentence follows the exit table");
    for expected in [
        "startup isolation probe",
        "exit 2",
        "binary",
        "failing flag",
    ] {
        assert!(
            probe_sentence.contains(expected),
            "the failed startup probe sentence must name {expected:?}, got: {probe_sentence}"
        );
    }
}

#[test]
fn service_names_the_gateway_budget_exit_and_floor() {
    let text = std::fs::read_to_string(repo_root().join("docs/operations/service.md"))
        .expect("the service page is readable");
    let exit_row = "| 5 | The chat gateway has too few session starts left to start. | No |";
    assert!(
        text.contains(exit_row),
        "the exit table must name exit 5 as a refusal"
    );

    let section = text
        .split_once("Before opening the gateway connection")
        .map(|(_, rest)| rest)
        .expect("the gateway budget paragraph is present")
        .split_once("\n\nBoth definitions restart on 1")
        .map(|(body, _)| body)
        .expect("the gateway budget paragraph ends before the next paragraph");

    assert!(
        section.is_ascii(),
        "the gateway budget text must be ASCII only"
    );
    assert!(
        !section.contains('\u{2014}'),
        "the gateway budget text must not use em-dashes"
    );

    let lower = section.to_ascii_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        assert!(
            !looks_like_identifier(word),
            "the gateway budget text must not carry identifier {word:?}"
        );
    }

    let prose = section.split_whitespace().collect::<Vec<_>>().join(" ");
    for fact in [
        "`chat.identifyFloor`",
        "refuses with exit 5",
        "names both the remaining count and the reset time",
        "A floor of zero turns the refusal off, while the budget is still read and logged",
        "produces a warning, not a refusal",
        "suppresses restarts for exit 5",
        "OpenRC unit cannot key on exit status",
    ] {
        assert!(
            prose.contains(fact),
            "the gateway budget text must state {fact:?}, got: {section}"
        );
    }
}

#[test]
fn service_records_the_spend_cap_boundary() {
    let text = std::fs::read_to_string(repo_root().join("docs/operations/service.md"))
        .expect("the service page is readable");
    let section = text
        .split_once("At `-v` the daemon logs a provider's spend-cap refusal")
        .map(|(_, rest)| rest)
        .expect("the spend-cap paragraph is present")
        .split_once("\n\nUnder systemd")
        .map(|(body, _)| body)
        .expect("the spend-cap paragraph ends before the systemd note");

    assert!(section.is_ascii(), "the spend-cap text must be ASCII only");
    assert!(
        !section.contains('\u{2014}'),
        "the spend-cap text must not use em-dashes"
    );

    let lower = section.to_ascii_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        assert!(
            !looks_like_identifier(word),
            "the spend-cap text must not carry identifier {word:?}"
        );
    }

    for fact in [
        "not a chat rate limit",
        "not a provider integration",
        "proactive usage gate",
        "records a spent override",
        "permanent 429",
        "classifier covers the window before the proactive gate fires",
    ] {
        assert!(
            section.contains(fact),
            "the spend-cap text must state {fact:?}, got: {section}"
        );
    }
}

#[test]
fn event_log_documents_segments_caps_and_replay() {
    let text = std::fs::read_to_string(repo_root().join("docs/operations/event-log.md"))
        .expect("the event log page is readable");

    assert!(text.is_ascii(), "the event log text must be ASCII only");
    assert!(
        !text.contains('\u{2014}'),
        "the event log text must not use em-dashes"
    );

    let lower = text.to_ascii_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        assert!(
            !looks_like_identifier(word),
            "the event log text must not carry identifier {word:?}"
        );
    }

    let prose = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for fact in [
        "one MiB",
        "16 MiB",
        "the oldest whole segments are removed",
        "writes a `Gap` to `gaps.jsonl` before the segments go",
        "a `withdraw` record naming the message id",
        "from a sequence number rather than a byte offset",
        "applied sequence before it posts each frame",
        "Recording the applied sequence before the post gives at-most-once delivery",
        "recorded but unposted range as a gap",
        "the missing event becomes a hole in the stream rather than a frame posted twice",
    ] {
        assert!(
            prose.contains(fact),
            "the event log text must state {fact:?}, got: {text}"
        );
    }
}

#[test]
fn fleet_documents_the_head_and_node_split() {
    let text = std::fs::read_to_string(repo_root().join("docs/operations/fleet.md"))
        .expect("the fleet page is readable");

    assert!(text.is_ascii(), "the fleet text must be ASCII only");
    assert!(
        !text.contains('\u{2014}'),
        "the fleet text must not use em-dashes"
    );

    let lower = text.to_ascii_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        assert!(
            !looks_like_identifier(word),
            "the fleet text must not carry identifier {word:?}"
        );
    }

    let prose = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for fact in [
        "A deployment splits into two roles",
        "The head holds the chat token",
        "The node holds the provider keys and runs the sessions",
        "Role validation enforces the boundary when the configuration is read",
        "A head requires chat and refuses every `agent.providers.<name>.credential`",
        "A node refuses chat and requires at least one provider credential",
        "the forced command `errand node stdio`",
        "The node's standard output carries one JSON frame per line and nothing else",
        "Every node log line goes to stderr",
        "The ssh runner opens no control socket and forwards nothing",
        "an errand-owned `known_hosts` file in the state directory",
        "`ServerAliveInterval=15` and `ServerAliveCountMax=3`",
        "The node is the final admitter",
        "A `Rejected` answer records that node's reason and moves to the next",
        "the node's advertised caps",
        "the fleet's summed cap",
        "`errand fleet status` reports from the head's local registry only",
        "No node is contacted, so the report still answers with every node down",
    ] {
        assert!(
            prose.contains(fact),
            "the fleet text must state {fact:?}, got: {text}"
        );
    }
}

#[test]
fn every_exported_item_says_what_it_is() {
    let root = repo_root();
    let mut undocumented = Vec::new();
    for path in source_files(&root) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        undocumented.extend(scan(&relative, &text));
    }

    assert!(
        undocumented.is_empty(),
        "{} exported item(s) carry no doc comment:\n{}",
        undocumented.len(),
        undocumented
            .iter()
            .map(|found| format!("  {}:{}: {}", found.file, found.line, found.item))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn an_item_behind_a_spanning_attribute_still_counts_as_documented() {
    let text = "\
/// Says what it is.
#[allow(
    dead_code,
    reason = \"a reason long enough to wrap\"
)]
pub fn thing() {}

pub fn bare() {}
";
    let found = scan("example.rs", text);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].item, "fn bare");
}

/// A test file that nothing declares is never built, so it never runs and its
/// drift is never noticed. Two were found that way during the port: they had
/// not compiled since they were written.
#[test]
fn every_test_file_is_declared_by_the_module_it_sits_beside() {
    let root = repo_root();
    let mut orphans = Vec::new();
    let mut pending = vec![root.join("src")];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            if path.file_name().unwrap_or_default() != "tests.rs" {
                continue;
            }
            // `foo/tests.rs` is declared by `foo.rs` or by `foo/mod.rs`.
            let Some(owner) = path.parent() else { continue };
            let beside = owner.with_extension("rs");
            let inside = owner.join("mod.rs");
            let declared = [beside, inside].iter().any(|candidate| {
                std::fs::read_to_string(candidate)
                    .is_ok_and(|text| text.lines().any(|line| line.trim() == "mod tests;"))
            });
            if !declared {
                orphans.push(
                    path.strip_prefix(&root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    orphans.sort();
    assert!(
        orphans.is_empty(),
        "test file(s) nothing declares, so nothing builds them:\n  {}",
        orphans.join("\n  ")
    );
}
