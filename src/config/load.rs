//! Finding and reading the configuration file.
//!
//! Separate from validating it, so that "the file is not there" and "the file
//! says something impossible" are different failures with different messages.
//!
//! Where it is read from is a search rather than one path, because the same
//! program is run in three ways: from a checkout while it is being worked on,
//! as somebody's own daemon, and as a system service. Naming the file outright
//! always wins, so none of that has to be guessed at when it matters.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use jsonc_parser::ParseOptions;
use serde_json::Value;

use crate::config::resolve;
use crate::config::schema::{Config, ConfigError};
use crate::config::validate::{forge_deprecations, validate_config};

/// What the process sees of its environment, by variable name.
pub type Environment = BTreeMap<String, String>;

/// Environment variable naming the configuration file.
pub const CONFIG_VARIABLE: &str = "ERRAND_CONFIG";

/// The directory name used under a configuration root.
pub const CONFIG_DIRECTORY: &str = "errand";

/// The filename, wherever it is found.
pub const CONFIG_FILENAME: &str = "config.json";

/// The same file with the extension that says it may carry comments.
pub const CONFIG_FILENAME_JSONC: &str = "config.jsonc";

/// Both accepted basenames, plain JSON first so an existing setup is unchanged.
const CONFIG_BASENAMES: [&str; 2] = [CONFIG_FILENAME, CONFIG_FILENAME_JSONC];

/// House rules looked for beside the configuration when none were named.
pub const RULES_FILENAME: &str = "AGENTS.md";

/// The permission bits of a configuration file, when they can be read.
pub type ModeLookup = dyn Fn(&str) -> Option<u32>;

/// The message for a configuration file that other accounts can read.
pub const READABLE_MODE_WARNING: &str = "the configuration file is readable by group or others; chmod 0600 it because it holds the provider credential";

/// The file mode when it cannot be looked up.
///
/// No warning is better than a false one: a caller that cannot see the mode
/// may be reading from a source that has no mode at all.
#[cfg(test)]
fn assume_private_mode(_path: &str) -> Option<u32> {
    None
}

/// The mode of the file the reader actually opens, following the same links.
fn file_mode(path: &str) -> Option<u32> {
    std::fs::metadata(path).ok().map(|meta| meta.mode() & 0o777)
}

/// Every place the configuration is looked for, in order.
///
/// A person's own configuration comes before the system's, so running the
/// daemon by hand on a host that also serves one does not silently pick up the
/// service's token. The working directory is last: it is a convenience for a
/// checkout, not somewhere a daemon should be configured from by accident.
pub fn config_candidates(env: &Environment) -> Vec<String> {
    if let Some(named) = env
        .get(CONFIG_VARIABLE)
        .map(|value| value.trim())
        .filter(|named| !named.is_empty())
    {
        return vec![named.to_owned()];
    }

    let home = env.get("HOME").map_or("", |value| value.trim());
    let xdg = env
        .get("XDG_CONFIG_HOME")
        .map(|value| value.trim())
        .filter(|named| !named.is_empty());
    let root = match xdg {
        Some(xdg) => std::path::PathBuf::from(xdg),
        None => std::path::PathBuf::from(home).join(".config"),
    };

    let mut candidates = Vec::new();
    for dir in [
        root.join(CONFIG_DIRECTORY),
        std::path::PathBuf::from("/etc").join(CONFIG_DIRECTORY),
    ] {
        for name in CONFIG_BASENAMES {
            candidates.push(dir.join(name).to_string_lossy().into_owned());
        }
    }
    for name in CONFIG_BASENAMES {
        candidates.push(name.to_owned());
    }
    candidates
}

/// Where the configuration will be read from.
///
/// Returns the first candidate that exists, or the first candidate when none
/// do, so that a failure names the place somebody most likely meant.
pub fn config_path(env: &Environment, exists: impl Fn(&str) -> bool) -> String {
    let candidates = config_candidates(env);
    candidates
        .iter()
        .find(|candidate| exists(candidate))
        .cloned()
        .unwrap_or_else(|| candidates[0].clone())
}

/// Reads and validates the configuration, saying nothing about how it was
/// spelled.
///
/// Tests want a configuration and nothing else; the daemon itself reads
/// [`load_config_with_warnings`], since a warning belongs where the file was
/// read, on a log somebody is watching.
#[cfg(test)]
pub fn load_config(
    path: &str,
    read: impl Fn(&str) -> std::io::Result<String>,
    env: &Environment,
    exists: impl Fn(&str) -> bool,
) -> Result<Config, ConfigError> {
    load_config_with_warnings_with_mode(path, read, env, exists, &assume_private_mode)
        .map(|(config, _)| config)
}

/// Reads and validates the configuration, and says what the daemon should
/// warn about anyway.
///
/// Warnings are read off the file rather than carried on the configuration,
/// because they describe how it was spelled, which is not a setting: a
/// deprecated section name is told to whoever is reading the log, and
/// nothing downstream needs to know the file once said `github`.
pub fn load_config_with_warnings(
    path: &str,
    read: impl Fn(&str) -> std::io::Result<String>,
    env: &Environment,
    exists: impl Fn(&str) -> bool,
) -> Result<(Config, Vec<String>), ConfigError> {
    load_config_with_warnings_with_mode(path, read, env, exists, &file_mode)
}

/// Reads and validates the configuration with an injected way to see its mode.
///
/// Tests hand in a mode lookup so no file is needed. A lookup that returns no
/// mode leaves the warning out, which is what a caller that cannot see the
/// file should report.
fn load_config_with_warnings_with_mode(
    path: &str,
    read: impl Fn(&str) -> std::io::Result<String>,
    env: &Environment,
    exists: impl Fn(&str) -> bool,
    mode: &ModeLookup,
) -> Result<(Config, Vec<String>), ConfigError> {
    let text = match read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Every place that was tried, since "not at that path" is not much
            // help when the path was chosen by a search somebody did not run
            // themselves.
            let looked = config_candidates(env);
            return Err(ConfigError {
                problems: {
                    let mut problems = vec![format!("there is no configuration file at {path}")];
                    if looked.len() > 1 {
                        problems.push(format!("looked in: {}", looked.join(", ")));
                    }
                    problems.push(format!(
                        "write one there, or name it with {CONFIG_VARIABLE}"
                    ));
                    problems
                },
            });
        }
        Err(error) => {
            return Err(ConfigError {
                problems: vec![format!(
                    "the configuration file at {path} could not be read: {error}"
                )],
            });
        }
    };

    // Parsed as JSONC so a file may carry comments and trailing commas, which
    // is the difference between a config someone can annotate and one they
    // cannot. Plain JSON is a subset, so an existing file still reads.
    let parsed = jsonc_parser::parse_to_serde_value::<Value>(
        &text,
        &ParseOptions {
            allow_trailing_commas: true,
            ..ParseOptions::default()
        },
    );
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(error) => {
            return Err(ConfigError {
                problems: vec![format!(
                    "the configuration file at {path} is not valid JSON or JSONC: {error}"
                )],
            });
        }
    };

    let config = validate_config(&parsed)?;
    let mut warnings = forge_deprecations(&parsed);
    if mode(path).is_some_and(|bits| bits & 0o044 != 0) {
        warnings.push(READABLE_MODE_WARNING.to_owned());
    }
    match config.agent.rules_path {
        Some(_) => Ok((config, warnings)),
        None => Ok((with_rules_beside(config, path, &exists), warnings)),
    }
}

/// Takes house rules from beside the configuration file, when none were named.
///
/// Beside the configuration rather than at a fixed path, so the rules follow
/// whichever of the candidates was actually loaded: an operator with a file in
/// their home directory and another in `/etc` gets the one belonging to the
/// configuration in force, not whichever the search happened to reach first.
///
/// Only when the file is there. An absent one is not a refusal, because a
/// default nobody asked for must not be able to stop the daemon; naming a path
/// that is wrong still is, since that is somebody saying they want rules.
fn with_rules_beside(config: Config, path: &str, exists: &impl Fn(&str) -> bool) -> Config {
    let dir = Path::new(path).parent().unwrap_or(Path::new("/"));
    let candidate = resolve(&dir.join(RULES_FILENAME).to_string_lossy());
    if exists(&candidate) {
        let mut config = config;
        config.agent.rules_path = Some(candidate);
        return config;
    }
    config
}

/// Whether a path is a file, which is what a candidate must be to be used.
pub fn file_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[cfg(test)]
mod tests;
