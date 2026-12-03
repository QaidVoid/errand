//! Tests for the reference page generator.

use super::{
    characters_page, commands_page, config_schema, pages, read_schema, required_fields,
    stale_pages, write_pages,
};
use crate::chat::chars::all_chars;
use crate::session::commands::COMMANDS;

/// The real schema, as the generator reads it.
fn schema() -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/config/schema.rs"),
    )
    .expect("the schema is in the tree")
}

#[test]
fn the_schema_is_read_into_every_documented_section() {
    let sections = read_schema(&schema());

    for (name, _) in super::KEYS {
        assert!(
            sections.iter().any(|section| section.name == name),
            "{name} is missing from the scan"
        );
    }
}

/// A pipe ends a markdown table cell even inside a code span, so a row
/// with one unescaped in a cell splits into more cells than its header,
/// and a `<word>` pushed out of its backticks stops the site from building.
/// Every row of every generated table has as many cells as its header.
#[test]
fn every_table_row_has_as_many_cells_as_its_header() {
    let cells = |line: &str| {
        let mut count = 0;
        let mut escaped = false;
        for character in line.chars() {
            match character {
                '\\' if !escaped => escaped = true,
                '|' if !escaped => count += 1,
                _ => escaped = false,
            }
        }
        count
    };
    for (path, page) in super::pages(&schema()) {
        if std::path::Path::new(&path)
            .extension()
            .is_none_or(|extension| extension != "md")
        {
            continue;
        }
        let mut header = None;
        for line in page.lines() {
            if !line.starts_with('|') {
                header = None;
                continue;
            }
            let width = cells(line);
            match header {
                None => header = Some(width),
                Some(expected) => assert_eq!(width, expected, "{path}: {line}"),
            }
        }
    }
}

#[test]
fn every_command_appears_in_the_command_page() {
    let page = commands_page();

    for (name, meta) in COMMANDS {
        let spelled = meta
            .argument
            .map_or_else(|| name.to_string(), |argument| format!("{name} {argument}"));
        let written = spelled.replace('|', "\\|");
        assert!(
            page.contains(&format!("| `{written}` |")),
            "{spelled} is missing"
        );
    }
    for title in [
        "The session",
        "Who takes part",
        "The project",
        "You and the host",
    ] {
        assert!(page.contains(&format!("## {title}")), "{title} is missing");
    }
}

#[test]
fn every_character_appears_in_the_characters_page() {
    let page = characters_page();

    for character in all_chars() {
        assert!(
            page.contains(character.name),
            "{} is missing",
            character.name
        );
    }
    assert!(page.contains("In total"), "the total is not stated");
}

#[test]
fn the_configuration_page_names_every_field_the_schema_has() {
    let sections = read_schema(&schema());
    let page = super::configuration_page(&sections, &required_fields());

    let count = page.matches("| `").count();
    assert!(count > 40, "the page carries only {count} fields");
    assert!(page.contains("`channelId`"), "the chat channel is missing");
    assert!(
        page.contains("`requireFullEnforcement`"),
        "enforcement is missing"
    );
}

#[test]
fn the_schema_for_editors_is_valid_json_naming_the_top_level() {
    let sections = read_schema(&schema());
    let schema = config_schema(&sections);

    let parsed: serde_json::Value = serde_json::from_str(&schema).expect("the schema is JSON");
    assert_eq!(parsed["title"], "errand configuration");
    assert!(parsed["properties"]["chat"].is_object(), "chat is missing");
    assert!(
        parsed["properties"]["$schema"].is_object(),
        "the schema pointer is missing"
    );
}

/// A tree whose pages match its code has nothing to report.
#[test]
fn the_check_passes_on_a_tree_whose_pages_match() {
    let root = mirrored_tree();

    assert!(stale_pages(root.path()).is_empty(), "nothing is stale");
}

/// A deliberately stale page is named rather than silently accepted.
#[test]
fn the_check_names_a_deliberately_stale_page() {
    let root = mirrored_tree();
    std::fs::write(
        root.path().join("docs/reference/characters.md"),
        "a page somebody edited by hand",
    )
    .expect("the page is rewritten");

    let stale = stale_pages(root.path());

    assert_eq!(stale, ["docs/reference/characters.md"]);
}

/// Bringing pages back in step writes exactly the stale ones.
#[test]
fn writing_pages_repairs_exactly_the_stale_ones() {
    let root = mirrored_tree();
    std::fs::write(root.path().join("docs/reference/characters.md"), "stale")
        .expect("the page is rewritten");

    assert_eq!(write_pages(root.path()), ["docs/reference/characters.md"]);
    assert!(stale_pages(root.path()).is_empty());
}

#[test]
fn the_committed_pages_match_the_code_this_generator_reads() {
    let root = super::repo_root();

    assert_eq!(stale_pages(&root), Vec::<String>::new());
}

/// Brings the committed pages back in step, for whoever edited the schema or
/// the tables. Not part of the ordinary run: an opt-in, so a test run never
/// writes into the tree.
#[test]
#[ignore = "writes the committed pages; run with --ignored when the code changed"]
fn regenerate_the_reference_pages() {
    let root = super::repo_root();

    write_pages(&root);
    assert_eq!(stale_pages(&root), Vec::<String>::new());
}

/// A tree laid out like the repository, with pages this generator produced.
fn mirrored_tree() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("a temp directory");
    let schema_path = root.path().join("src/config/schema.rs");
    std::fs::create_dir_all(schema_path.parent().unwrap()).expect("the schema directory");
    std::fs::write(&schema_path, schema()).expect("the schema is copied");

    for (path, wanted) in pages(&schema()) {
        let full = root.path().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).expect("the page directory");
        std::fs::write(full, wanted).expect("the page is written");
    }
    root
}

/// The egress sub-fields have defaults, so the page says what they are and
/// the schema does not demand them, as the daemon does not.
#[test]
fn the_egress_defaults_show_in_the_page_and_the_schema() {
    let generated = pages(&schema());
    let page = &generated["docs/reference/configuration.md"];
    let egress = page
        .split("## sandbox.egress\n")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("the egress section");
    for (field, default) in [
        ("mode", "`\"proxy\"`"),
        ("allow", "`[]`"),
        ("allowInternal", "`false`"),
    ] {
        let row = egress
            .lines()
            .find(|line| line.starts_with(&format!("| `{field}` |")))
            .unwrap_or_else(|| panic!("no {field} row"));
        assert!(row.contains(&format!("| {default} |")), "{row}");
    }

    let schema: serde_json::Value =
        serde_json::from_str(&generated["config.schema.json"]).expect("JSON");
    let egress = &schema["properties"]["sandbox"]["properties"]["egress"];
    assert!(egress.is_object(), "{schema}");
    assert!(egress.get("required").is_none(), "{egress}");
}

#[test]
fn plugins_are_documented_as_optional_entries_with_a_required_path() {
    let generated = pages(&schema());
    let page = &generated["docs/reference/configuration.md"];
    let agent = page
        .split("## agent\n")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    assert!(
        agent.contains("| `plugins` | `Plugin[]` | `[]` |"),
        "{agent}"
    );
    let plugin = page
        .split("## agent.plugins[]\n")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    assert!(
        plugin.contains("| `path` | `string` | required |"),
        "{plugin}"
    );
    assert!(plugin.contains("absolute path"), "{plugin}");
    assert!(
        plugin.contains("| `capabilities` | `string[]` | `[]` |"),
        "{plugin}"
    );

    let schema: serde_json::Value = serde_json::from_str(&generated["config.schema.json"]).unwrap();
    let agent = &schema["properties"]["agent"];
    let plugins = &agent["properties"]["plugins"];
    assert!(
        !agent["required"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("plugins"))
    );
    assert_eq!(plugins["type"], "array");
    assert_eq!(plugins["default"], serde_json::json!([]));
    let item = &plugins["items"];
    assert_eq!(item["type"], "object");
    assert_eq!(item["additionalProperties"], false);
    assert_eq!(item["required"], serde_json::json!(["path"]));
    assert_eq!(item["properties"].as_object().unwrap().len(), 2);
    assert_eq!(item["properties"]["path"]["type"], "string");
    let caps = &item["properties"]["capabilities"];
    assert_eq!(caps["type"], "array");
    assert_eq!(caps["items"]["type"], "string");
    assert_eq!(caps["default"], serde_json::json!([]));
}

#[test]
fn trigger_schemas_describe_input_events_instead_of_resolved_flags() {
    let sections = read_schema(&schema());
    let schema: serde_json::Value = serde_json::from_str(&config_schema(&sections)).expect("JSON");
    for key in ["forge", "github"] {
        let trigger = &schema["properties"][key]["properties"]["trigger"];
        let properties = trigger["properties"].as_object().expect("trigger fields");
        assert_eq!(properties.len(), 3, "{key}: {properties:?}");
        assert!(!properties.contains_key("onMention"));
        assert!(!properties.contains_key("onAssign"));
        assert_eq!(trigger["additionalProperties"], false);
        assert_eq!(trigger["required"], serde_json::json!(["allowedUsers"]));
        assert_eq!(properties["allowedUsers"]["minItems"], 1);
        assert_eq!(properties["repositories"]["default"], serde_json::json!([]));
        let on = &properties["on"];
        assert_eq!(on["type"], "array");
        assert_eq!(on["items"]["type"], "string");
        assert_eq!(
            on["items"]["enum"],
            serde_json::json!(["mention", "assign"])
        );
        assert_eq!(on["minItems"], 1);
        assert_eq!(on["default"], serde_json::json!(["mention", "assign"]));
    }
}

#[test]
fn the_forge_discriminator_is_optional_and_defaults_to_github() {
    let sections = read_schema(&schema());
    let schema: serde_json::Value = serde_json::from_str(&config_schema(&sections)).expect("JSON");
    let forge = &schema["properties"]["forge"];
    assert_eq!(forge["properties"]["type"]["type"], "string");
    assert_eq!(forge["properties"]["type"]["default"], "github");
    assert_eq!(
        forge["properties"]["type"]["enum"],
        serde_json::json!(["github", "forgejo"])
    );
    assert_eq!(
        forge["required"],
        serde_json::json!(["token", "userName", "userEmail"])
    );
}

#[test]
fn the_legacy_github_input_is_deprecated_and_exclusive_with_forge() {
    let sections = read_schema(&schema());
    let schema: serde_json::Value = serde_json::from_str(&config_schema(&sections)).expect("JSON");
    let github = &schema["properties"]["github"];
    assert_eq!(github["type"], "object");
    assert_eq!(github["deprecated"], true);
    assert_eq!(github["additionalProperties"], false);
    assert_eq!(
        github["properties"]
            .as_object()
            .expect("legacy fields")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["token", "userName", "userEmail", "trigger", "app"]
    );
    assert_eq!(
        github["required"],
        serde_json::json!(["token", "userName", "userEmail"])
    );
    for field in ["trigger", "app"] {
        assert_eq!(
            github["properties"][field],
            schema["properties"]["forge"]["properties"][field]
        );
    }
    let required = schema["required"].as_array().expect("root required fields");
    assert!(!required.contains(&serde_json::json!("forge")));
    assert!(!required.contains(&serde_json::json!("github")));
    assert_eq!(
        schema["not"],
        serde_json::json!({ "required": ["forge", "github"] })
    );
}

#[test]
fn the_reference_explains_forge_input_defaults_and_legacy_support() {
    let generated = pages(&schema());
    let page = &generated["docs/reference/configuration.md"];
    let trigger = page
        .split("## forge.trigger\n")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("trigger reference");
    assert!(trigger.contains("| `on` | `string[] or undefined` | `[\"mention\",\"assign\"]` |"));
    assert!(trigger.contains("| `allowedUsers` | `string[]` | required |"));
    assert!(trigger.contains("| `repositories` | `string[]` | `[]` |"));
    assert!(!page.contains("`onMention`"));
    assert!(!page.contains("`onAssign`"));
    assert!(page.contains("| `type` | `ForgeKind` | `\"github\"` |"));
    assert!(page.contains("## github\n"));
    assert!(page.contains("Deprecated but still supported"));
    assert!(page.contains("Do not set both sections."));
    assert!(page.contains("not `type` or `url`"));
}

#[test]
fn forge_app_required_fields_and_forgejo_example_are_documented() {
    let sections = read_schema(&schema());
    let page = super::configuration_page(&sections, &required_fields());
    let app = page
        .split("## forge.app\n")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    for (field, kind) in [
        ("appId", "number"),
        ("installationId", "number"),
        ("privateKeyPath", "string"),
    ] {
        assert!(app.contains(&format!("| `{field}` | `{kind}` | required |")));
    }
    assert!(page.contains("\"type\": \"forgejo\""));
    assert!(page.contains("forge token and repository traffic in cleartext"));
}

/// A storage root is a typed entry in the page and the editor schema, not an
/// unconstrained object: its two paths are required and its flag is boolean.
#[test]
fn storage_roots_are_documented_as_required_pairs_with_a_draining_flag() {
    let generated = pages(&schema());
    let page = &generated["docs/reference/configuration.md"];
    assert!(page.contains("## storage\n"), "{page}");
    assert!(page.contains("## storage.roots[]\n"), "{page}");
    let storage = page
        .split("## storage\n")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("the storage section");
    assert!(
        storage.contains("| `roots` | `StorageRoot[]` | required |"),
        "{storage}"
    );
    assert!(
        storage.contains("| `primaryDraining` | `boolean` | `false` |"),
        "{storage}"
    );
    let roots = page
        .split("## storage.roots[]\n")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("the storage.roots section");
    for (field, kind, default) in [
        ("projectRoot", "string", "required"),
        ("stateDir", "string", "required"),
        ("draining", "boolean", "`false`"),
    ] {
        assert!(
            roots.contains(&format!("| `{field}` | `{kind}` | {default} |")),
            "{roots}"
        );
    }

    let schema: serde_json::Value =
        serde_json::from_str(&generated["config.schema.json"]).expect("JSON");
    let roots = &schema["properties"]["storage"]["properties"]["roots"];
    assert_eq!(roots["type"], "array", "{roots}");
    let item = &roots["items"];
    assert_eq!(item["type"], "object", "{item}");
    assert_eq!(item["additionalProperties"], false, "{item}");
    assert_eq!(
        item["required"],
        serde_json::json!(["projectRoot", "stateDir"]),
        "{item}"
    );
    assert_eq!(item["properties"]["projectRoot"]["type"], "string");
    assert_eq!(item["properties"]["stateDir"]["type"], "string");
    assert_eq!(item["properties"]["draining"]["type"], "boolean");
    assert_eq!(
        schema["properties"]["storage"]["properties"]["primaryDraining"]["type"],
        "boolean"
    );
    assert_eq!(
        schema["properties"]["storage"]["required"],
        serde_json::json!(["roots"])
    );
}

#[test]
fn web_login_credentials_are_required_when_login_is_configured() {
    let required = required_fields();
    let page = super::configuration_page(&read_schema(&schema()), &required);
    let login = page
        .split("## web.login\n")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    for field in ["clientId", "clientSecret"] {
        assert!(required.contains(&format!("web.login.{field}")));
        assert!(
            login.contains(&format!("| `{field}` | `string` | required |")),
            "{login}"
        );
    }
}

#[test]
fn the_reference_explains_where_attachment_bytes_come_from() {
    let page = super::configuration_page(&read_schema(&schema()), &required_fields());
    let row = page
        .lines()
        .find(|line| line.starts_with("| `allowedAttachmentHosts` |"))
        .expect("the attachment host row is present");

    for fact in [
        "The URL comes from the chat service, not from the agent.",
        "No redirect is followed",
        "a 3xx answer is refused and its target named",
        "streamed up to `output.maxAttachmentBytes` and read no further",
        "a compromised service or a redirect can point at a private address",
        "The resolved address is checked before the request and pinned for it",
    ] {
        assert!(
            row.contains(fact),
            "the attachment host row must state {fact:?}, got: {row}"
        );
    }
}
