//! What can be typed at a session, who may type it, and how it reads.
//!
//! Kept apart from the session that runs the commands so that the rule about
//! who may do what is one table rather than a check scattered through a
//! lifecycle. Everything here is pure, so the access rule can be tested
//! against every command without a session, a sandbox, or a connection.

use crate::config::schema::ForgeKind;
use crate::forge;
use crate::session::event::{Card, CardColor, CardPage, pack_pages};
use crate::session::model::{LEVELS, split_level};

use CommandAccess::{Anyone, Guest, Host, Operator, Owner};
use CommandGroup::{People, Project, Session, You};

/// Who may run a command.
///
/// `anyone` is any permitted account. `guest` adds the owner, the operators,
/// and anyone the owner has invited to this thread. `owner` is the owner and
/// the operators alone. `host` acts on the machine rather than on a session,
/// so no session role grants it.
///
/// Declared per command rather than kept in a separate list, so a command
/// added later cannot quietly default to being open to everyone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandAccess {
    /// Any permitted account.
    Anyone,
    /// The owner, operators, and invited guests.
    Guest,
    /// The owner and the operators.
    Owner,
    /// Acts on the machine; the daemon answers it itself.
    Host,
    /// Acts on the daemon. The daemon answers it, for operators only.
    Operator,
}

/// What a command is for, so help reads as groups rather than one long list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandGroup {
    /// Change what the session is doing.
    Session,
    /// Who may take part.
    People,
    /// Read the project.
    Project,
    /// About the caller, the daemon, or the provider.
    You,
}

impl CommandGroup {
    /// The heading a group is listed under.
    pub fn title(self) -> &'static str {
        match self {
            Self::Session => "The session",
            Self::People => "Who takes part",
            Self::Project => "The project",
            Self::You => "You and the host",
        }
    }
}

/// One command: who may run it, what it does, and what it takes.
#[derive(Debug, Clone, Copy)]
pub struct CommandMeta {
    /// Who may run it.
    pub access: CommandAccess,
    /// What it is for, for grouping in help.
    pub group: CommandGroup,
    /// What it does.
    pub summary: &'static str,
    /// The argument, as a person would write it. None when it takes none.
    pub argument: Option<&'static str>,
}

/// Every in-thread command, and who may run it.
pub static COMMANDS: &[(&str, CommandMeta)] = &[
    // Change what the session is doing. The owner's alone: a guest is invited
    // to help, not to end the session.
    (
        "!stop",
        CommandMeta {
            access: Owner,
            group: Session,
            summary: "drop queued output, end the session and close the thread",
            argument: None,
        },
    ),
    (
        "!interrupt",
        CommandMeta {
            access: Owner,
            group: Session,
            summary: "drop queued output and abort the running turn",
            argument: None,
        },
    ),
    (
        "!steer",
        CommandMeta {
            access: Owner,
            group: Session,
            summary: "redirect the running turn",
            argument: Some("<instruction>"),
        },
    ),
    (
        "!then",
        CommandMeta {
            access: Guest,
            group: Session,
            summary: "hold a prompt until the turn finishes",
            argument: Some("<prompt>"),
        },
    ),
    (
        "!pr",
        CommandMeta {
            access: Owner,
            group: Session,
            summary: "open a pull request for this branch",
            argument: Some("[--repo <dir>] <title>"),
        },
    ),
    (
        "!compact",
        CommandMeta {
            access: Owner,
            group: Session,
            summary: "summarise the conversation to free context",
            argument: None,
        },
    ),
    (
        "!model",
        CommandMeta {
            access: Owner,
            group: Session,
            summary: "show the models, or switch to one",
            argument: Some("[name]"),
        },
    ),
    (
        "!gen-image",
        CommandMeta {
            access: Guest,
            group: Session,
            summary: "draw with the image model",
            argument: Some("<prompt>"),
        },
    ),
    (
        "!gen-speech",
        CommandMeta {
            access: Guest,
            group: Session,
            summary: "read aloud with the speech model",
            argument: Some("<text>"),
        },
    ),
    // Where the session may reach beyond the allowlist. The owner's, and an
    // operator's, as stopping it is, since a grant widens where the session
    // can send its data.
    (
        "!grant",
        CommandMeta {
            access: Owner,
            group: Session,
            summary: "grant a host, or list them",
            argument: Some("[host] [time]"),
        },
    ),
    (
        "!revoke",
        CommandMeta {
            access: Owner,
            group: Session,
            summary: "ungrant a host",
            argument: Some("<host>"),
        },
    ),
    // Who may take part. The owner's alone, for the same reason.
    (
        "!allow",
        CommandMeta {
            access: Owner,
            group: People,
            summary: "let somebody take part in this thread",
            argument: Some("<user>"),
        },
    ),
    (
        "!deny",
        CommandMeta {
            access: Owner,
            group: People,
            summary: "withdraw somebody from this thread",
            argument: Some("<user>"),
        },
    ),
    (
        "!guests",
        CommandMeta {
            access: Guest,
            group: People,
            summary: "who takes part in this thread",
            argument: None,
        },
    ),
    // What is remembered, which is what the agent is told before it answers. A
    // guest may ask, because the block about whoever is speaking is given to
    // the agent anyway and seeing it is no more than reading back what was
    // already said. Forgetting is the owner's: it changes what every later
    // session is told, not just this one.
    (
        "!facts",
        CommandMeta {
            access: Guest,
            group: People,
            summary: "what is remembered about somebody or the project",
            argument: Some("[@somebody|project]"),
        },
    ),
    (
        "!forget",
        CommandMeta {
            access: Owner,
            group: People,
            summary: "drop what is remembered about somebody or the project",
            argument: Some("<@somebody|project>"),
        },
    ),
    // Read the project's contents. Open to invited guests, because reading the
    // code is most of what taking part in a session means.
    (
        "!ls",
        CommandMeta {
            access: Guest,
            group: Project,
            summary: "list a directory",
            argument: Some("[path]"),
        },
    ),
    (
        "!cat",
        CommandMeta {
            access: Guest,
            group: Project,
            summary: "show a file",
            argument: Some("<path>"),
        },
    ),
    (
        "!file",
        CommandMeta {
            access: Guest,
            group: Project,
            summary: "upload a file",
            argument: Some("<path>"),
        },
    ),
    (
        "!pwd",
        CommandMeta {
            access: Guest,
            group: Project,
            summary: "show the project this session works in",
            argument: None,
        },
    ),
    // Harmless, or scoped to the caller's own data.
    (
        "!status",
        CommandMeta {
            access: Anyone,
            group: You,
            summary: "this session in a thread, the host in the channel",
            argument: None,
        },
    ),
    (
        "!help",
        CommandMeta {
            access: Anyone,
            group: You,
            summary: "list these commands",
            argument: None,
        },
    ),
    // About the provider rather than about a session, so the daemon answers it
    // and it works in the channel as well as in a thread. `refresh` is the
    // operator's, and is the only way to read a window the daemon would
    // otherwise hold: the gate stops asking a spent window about until it
    // rolls over, which a provider resetting early would leave stale.
    (
        "!usage",
        CommandMeta {
            access: Anyone,
            group: You,
            summary: "what is left of the provider's usage window",
            argument: Some("[refresh]"),
        },
    ),
    // Acts on every session at once, so the daemon answers it.
    (
        "!models",
        CommandMeta {
            access: Owner,
            group: You,
            summary: "ask the providers again for their models",
            argument: Some("refresh"),
        },
    ),
    // Acts on the machine, so the daemon answers it against its own list and a
    // session never sees it.
    (
        "!shutdown",
        CommandMeta {
            access: Host,
            group: You,
            summary: "power off this daemon's host",
            argument: None,
        },
    ),
    // Maintenance is the daemon's, so it answers these wherever they are
    // typed. A drain lets running turns finish and refuses new ones, which is
    // what makes replacing the binary safe.
    (
        "!drain",
        CommandMeta {
            access: Operator,
            group: You,
            summary: "refuse new work and say when none is running",
            argument: None,
        },
    ),
    (
        "!undrain",
        CommandMeta {
            access: Operator,
            group: You,
            summary: "accept work again, and call off a restart",
            argument: None,
        },
    ),
    (
        "!restart",
        CommandMeta {
            access: Operator,
            group: You,
            summary: "drain, then restart into the binary on disk",
            argument: Some("[now|<wait>]"),
        },
    ),
    (
        "!gc",
        CommandMeta {
            access: Operator,
            group: You,
            summary: "collect cold sessions now, or say what would go with `status`",
            argument: Some("[status]"),
        },
    ),
];

/// What marks a message the agent is never told about.
///
/// Three marks rather than one, so it cannot be typed by accident and cannot
/// collide with a command: a command is matched by its whole first word, and
/// no command begins with this.
pub const ASIDE: &str = "!!!";

/// The first whitespace-separated word, which is what names a command.
pub fn first_word(content: &str) -> &str {
    content.split_whitespace().next().unwrap_or("")
}

/// What follows a command name, or nothing when none was given.
///
/// The name must be followed by nothing or by whitespace, so `!usagereport`
/// carries no argument rather than the tail of its own name. Every caller has
/// already matched the whole first word, so this only holds the line for
/// whoever reads this next.
pub fn argument_of<'a>(content: &'a str, name: &str) -> &'a str {
    let rest = content.trim().strip_prefix(name).unwrap_or_default();
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        rest.trim()
    } else {
        ""
    }
}

/// Whether a message names a command rather than something to send the agent.
pub fn is_command(content: &str) -> bool {
    let first = first_word(content);
    COMMANDS.iter().any(|(name, _)| *name == first)
}

/// Whether a message is addressed to a bot rather than to the agent.
///
/// `!` is the conventional prefix for a chat bot, and a served channel is
/// usually shared with others that answer to it. A message beginning with it
/// is a command: this system's, or somebody else's. Either way it is not a
/// prompt, and forwarding an unknown one to the agent means paying a model to
/// read a command meant for a different bot.
pub fn is_addressed_to_bot(content: &str) -> bool {
    content.trim_start().starts_with('!')
}

/// Whether a message is meant for the people in the thread, not the agent.
pub fn is_aside(content: &str) -> bool {
    content.trim_start().starts_with(ASIDE)
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Every place `word` starts at a left boundary in `text`.
///
/// Only the left side is checked here; each pattern decides what may follow,
/// which is what a boundary before the verb but not after it means.
fn word_starts(text: &str, word: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut starts = Vec::new();
    let mut from = 0;
    while let Some(found) = text[from..].find(word) {
        let start = from + found;
        if start == 0 || !is_word_byte(bytes[start - 1]) {
            starts.push(start);
        }
        from = start + 1;
    }
    starts
}

/// Whether `verb requests` is written, with an optional space or dash between.
///
/// The noun carries no left boundary of its own: `pullrequests` reads the
/// same as `pull requests`, as the pattern this reimplements has it.
fn verb_with_requests(text: &str, verb: &str) -> bool {
    let bytes = text.as_bytes();
    for start in word_starts(text, verb) {
        let mut after = start + verb.len();
        if text[after..]
            .chars()
            .next()
            .is_some_and(|character| character.is_whitespace() || character == '-')
        {
            after += text[after..]
                .chars()
                .next()
                .expect("checked above")
                .len_utf8();
        }
        if !text[after..].starts_with("request") {
            continue;
        }
        let mut end = after + "request".len();
        if bytes.get(end) == Some(&b's') {
            end += 1;
        }
        if end == bytes.len() || !is_word_byte(bytes[end]) {
            return true;
        }
    }
    false
}

/// Splits `!pr [--repo <dir>] <title>` into the repository, when one
/// is named, and the title.
///
/// A flag rather than a leading word, since a title may begin with anything,
/// a word with a slash included.
pub fn pull_request_args(rest: &str) -> (Option<&str>, &str) {
    let rest = rest.trim();
    let Some(after) = rest
        .strip_prefix("--repo")
        .filter(|after| after.starts_with(char::is_whitespace))
    else {
        return (None, rest);
    };
    let after = after.trim_start();
    let (directory, title) = after.split_once(char::is_whitespace).unwrap_or((after, ""));
    (Some(directory), title.trim())
}

/// Splits `!gen-image [--effort <level>] [<model>:<level>] <prompt>` into the
/// effort asked for, the model named, and the prompt.
///
/// Two ways to say the effort, because both are already used elsewhere: a
/// trailing `:level` on a model is how `!model` and `-m` say it, and a flag is
/// how `!pr` says `--repo`. A flag wins when both are given, since it is the
/// more explicit of the two.
///
/// The model is only taken when its last word carries a level this host knows,
/// so a prompt that happens to begin with a word is left as the prompt. An
/// effort that is not a level is refused rather than passed through, since
/// nothing would use it.
pub fn image_args(rest: &str) -> Result<ImageArgs<'_>, String> {
    let mut rest = rest.trim();
    let mut effort: Option<String> = None;
    // A bare `--effort` with nothing after it is a flag nobody finished, not a
    // prompt, so it is refused rather than drawn as the words "--effort".
    if rest == "--effort" {
        return Err("say how hard to work, as `!gen-image --effort <level> <prompt>`".to_owned());
    }
    if let Some(after) = rest
        .strip_prefix("--effort")
        .filter(|after| after.starts_with(char::is_whitespace))
    {
        let after = after.trim_start();
        let (level, remaining) = after.split_once(char::is_whitespace).unwrap_or((after, ""));
        if level.is_empty() {
            return Err(
                "say how hard to work, as `!gen-image --effort <level> <prompt>`".to_owned(),
            );
        }
        let named = level.to_lowercase();
        if !LEVELS.contains(&named.as_str()) {
            return Err(format!(
                "`{level}` is not an effort; name one of {}",
                LEVELS.join(", ")
            ));
        }
        effort = Some(named);
        rest = remaining.trim();
    }

    // A first word carrying a known level names the model to draw with, and
    // the effort it asks for. Anything else is the prompt, untouched.
    let mut model: Option<&str> = None;
    let mut prompt = rest;
    if let Some((first, remaining)) = rest.split_once(char::is_whitespace) {
        let (_, level) = split_level(first);
        if !level.is_empty() {
            model = Some(first);
            if effort.is_none() {
                effort = Some(level.trim_start_matches(':').to_lowercase());
            }
            prompt = remaining.trim();
        }
    }

    Ok(ImageArgs {
        model,
        effort,
        prompt,
    })
}

/// What `!gen-image` was asked for, after its arguments were read.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageArgs<'a> {
    /// The model named on the command, with its level still on it, when one
    /// was. None leaves `agent.imageGen`.
    pub model: Option<&'a str>,
    /// How hard to work, lowercased, when it was asked for.
    pub effort: Option<String>,
    /// What to draw.
    pub prompt: &'a str,
}

/// Splits `!gen-speech [--voice <name>] [--language <code>] <text>` into the
/// voice and language asked for, and the text.
///
/// The flags may come in either order, since a slash command offers them in
/// its own order and a person types them in theirs. A flag value beginning
/// with another flag is refused rather than swallowed, since a voice named
/// `--language` is a command nobody finished. Anything else is the text,
/// untouched: an unknown flag in it is read aloud rather than acted on,
/// which is how `!gen-image` treats one too.
pub fn speech_args(rest: &str) -> Result<SpeechArgs<'_>, String> {
    let mut rest = rest.trim();
    let mut voice: Option<String> = None;
    let mut language: Option<String> = None;
    while let Some((name, after)) = next_speech_flag(rest) {
        // A flag with nothing, or with another flag, after it is one nobody
        // finished, not a value nobody meant.
        if after.trim().is_empty() || after.trim_start().starts_with("--") {
            return Err(match name {
                "--voice" => "say which voice, as `!gen-speech --voice <name> <text>`".to_owned(),
                _ => "say which language, as `!gen-speech --language <code> <text>`".to_owned(),
            });
        }
        let (value, remaining) = after
            .trim_start()
            .split_once(char::is_whitespace)
            .unwrap_or((after.trim_start(), ""));
        if name == "--voice" {
            voice = Some(value.to_owned());
        } else {
            language = Some(value.to_owned());
        }
        rest = remaining.trim();
    }
    if rest.is_empty() {
        return Err(
            "say what to read, as `!gen-speech [--voice <name>] [--language <code>] <text>`"
                .to_owned(),
        );
    }
    Ok(SpeechArgs {
        voice,
        language,
        text: rest,
    })
}

/// The flag `rest` begins with, and what follows it, when it begins with one
/// of the two this command reads. A flag left with nothing after it is one
/// of these too, so it is refused rather than read aloud.
fn next_speech_flag(rest: &str) -> Option<(&'static str, &str)> {
    for name in ["--voice", "--language"] {
        if let Some(after) = rest.strip_prefix(name)
            && (after.is_empty() || after.starts_with(char::is_whitespace))
        {
            return Some((name, after));
        }
    }
    None
}

/// What `!gen-speech` was asked for, after its arguments were read.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeechArgs<'a> {
    /// The voice to read with, when one was asked for. None leaves it to the
    /// server.
    pub voice: Option<String>,
    /// The language to read in, when one was asked for. None leaves it out.
    pub language: Option<String>,
    /// What to read.
    pub text: &'a str,
}

/// Whether a message asks for a pull request.
///
/// The agent is told to request one only when it was asked to, and mostly
/// obeys. This is what stands behind the instruction, because the cost of a
/// model mistaking a finished branch for a request to publish it falls on
/// whoever maintains the repository, not on the session that got it wrong.
pub fn asks_for_pull_request(content: &str) -> bool {
    let lower = content.to_lowercase();
    if verb_with_requests(&lower, "pull") || verb_with_requests(&lower, "merge") {
        return true;
    }
    let bytes = lower.as_bytes();
    for start in word_starts(&lower, "pr") {
        let mut end = start + 2;
        if bytes.get(end) == Some(&b's') {
            end += 1;
        }
        if end == bytes.len() || !is_word_byte(bytes[end]) {
            return true;
        }
    }
    false
}

/// Reads an account id from a mention or a bare id.
///
/// A client sends a mention as `<@id>`, and somebody typing by hand will paste
/// the id on its own, so both are accepted. A forge account, which a comment
/// names as `@login`, arrives as `<@forge:login>` with the forge's own
/// prefix. Anything else is not an account, and is refused rather than
/// guessed at: `!deny` acting on the wrong id removes the wrong person.
pub fn parse_user_id(text: &str) -> Option<String> {
    fn is_id(digits: &str) -> bool {
        (5..=25).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit())
    }

    let trimmed = text.trim();
    for kind in [ForgeKind::Github, ForgeKind::Forgejo] {
        let prefix = forge::thread_prefix(kind);
        let marker = format!("<@{prefix}");
        let Some(inside) = trimmed.strip_prefix(&marker) else {
            continue;
        };
        let Some(login) = inside.strip_suffix('>') else {
            continue;
        };
        return forge::valid_login(kind, login)
            .then(|| format!("{prefix}{}", login.to_ascii_lowercase()));
    }
    if let Some(rest) = trimmed.strip_prefix("<@") {
        let rest = rest.strip_prefix('!').unwrap_or(rest);
        if let Some(digits) = rest.strip_suffix('>') {
            return if is_id(digits) {
                Some(digits.to_owned())
            } else {
                None
            };
        }
        return None;
    }
    if is_id(trimmed) {
        return Some(trimmed.to_owned());
    }
    None
}

/// What a session knows about the account that sent a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    /// The account that opened the session.
    pub is_owner: bool,
    /// An account the owner invited to this thread.
    pub is_guest: bool,
}

/// Whether an account may run a command at the given access level.
///
/// `host` and `operator` are never granted here. They are answered by the
/// daemon, which is the only thing that knows who may turn the machine off or
/// restart it, and a session that answered one would be deciding on the
/// daemon's behalf.
pub fn may_run(access: CommandAccess, standing: Standing) -> bool {
    match access {
        Host | Operator => false,
        Anyone => true,
        Guest => standing.is_owner || standing.is_guest,
        Owner => standing.is_owner,
    }
}

/// Answers a command that needs no session, or nothing when it needs one.
///
/// Used where there is nothing to run a command against: a message in the
/// channel rather than in a thread. Without it `!help` starts a session and is
/// answered by the agent, or refused because the provider is busy, neither of
/// which is an answer to "what can I type".
pub fn answer_without_session(content: &str) -> Option<Card> {
    (first_word(content) == "!help").then(help_card)
}

/// The command list as a card, a page per group of commands, or a few small
/// groups to a page.
pub fn help_card() -> Card {
    let groups = help_groups()
        .into_iter()
        .map(|(title, name, rows)| CardPage {
            label: name.to_owned(),
            description: format!("```\n{title}\n{}\n```", rows.join("\n")),
            fields: Vec::new(),
        })
        .collect();
    Card::paged(
        CardColor::Settled,
        "commands".to_owned(),
        pack_pages(groups),
        Some(
            "Type these in a thread, or as slash commands. Anything else is a prompt. A \
             message starting !!! is an aside the agent never sees."
                .to_owned(),
        ),
    )
}

const GROUP_TITLES: [(CommandGroup, &str); 4] = [
    (Session, "THE SESSION"),
    (People, "WHO TAKES PART"),
    (Project, "THE PROJECT"),
    (You, "YOU"),
];

/// How access is shown, when it is worth showing at all.
fn access_note(access: CommandAccess) -> &'static str {
    match access {
        Host => "named accounts",
        Operator => "operators",
        Owner => "owner",
        Guest => "invited",
        Anyone => "",
    }
}

/// The command list, grouped and aligned.
///
/// Rendered into one fenced block: a fence is shown in a monospaced font, so
/// the columns line up for every reader, which a bulleted list does not.
/// Nothing here is decorated with a glyph, because every glyph this system
/// emits names one state and none of them names "a command exists".
pub fn help_text() -> String {
    let lines: Vec<String> = help_groups()
        .into_iter()
        .map(|(title, _, rows)| format!("{title}\n{}", rows.join("\n")))
        .collect();
    [
        "Type these in the thread, or use the same name as a slash command.".to_owned(),
        "```".to_owned(),
        lines.join("\n\n"),
        "```".to_owned(),
        HELP_ASIDE.to_owned(),
    ]
    .join("\n")
}

/// What help says after the list, about what is not a command.
const HELP_ASIDE: &str = "Anything else is a prompt for the agent. A message starting `!!!` is an\naside: the agent is never told about it.";

/// Each group of commands that has any: its heading as the list prints it,
/// its name as a page is labeled with, and its lines, aligned across every
/// group so the columns line up whichever page a reader is on.
fn help_groups() -> Vec<(&'static str, &'static str, Vec<String>)> {
    let spelled = |name: &str, meta: &CommandMeta| match meta.argument {
        None => name.to_owned(),
        Some(argument) => format!("{name} {argument}"),
    };
    let width = COMMANDS
        .iter()
        .map(|(name, meta)| spelled(name, meta).chars().count())
        .max()
        .unwrap_or(0);

    GROUP_TITLES
        .into_iter()
        .filter_map(|(group, title)| {
            let rows: Vec<String> = COMMANDS
                .iter()
                .filter(|(_, meta)| meta.group == group)
                .map(|(name, meta)| {
                    let note = access_note(meta.access);
                    let spelled_name = spelled(name, meta);
                    let padding = " ".repeat(width - spelled_name.chars().count());
                    format!(
                        "  {spelled_name}{padding}  {}{}",
                        meta.summary,
                        if note.is_empty() {
                            String::new()
                        } else {
                            format!(" ({note})")
                        },
                    )
                })
                .collect();
            (!rows.is_empty()).then(|| (title, group.title(), rows))
        })
        .collect()
}

#[cfg(test)]
mod tests;
