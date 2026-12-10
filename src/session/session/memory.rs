//! What a session remembers between conversations, and what it forgets.
//!
//! The store itself is `crate::memory::store`. This is the session half: the
//! block a sandbox is given at launch, the facts harvested out of a turn, and
//! the commands a person uses to read or clear them.

use super::{IncomingMessage, Running};
use crate::agent::requests::delegate_instructions;
use crate::agent::requests::recall_instructions;
use crate::log::{LogValue, fields, now_ms};
use crate::memory::handle::Memory;
use crate::memory::store::{
    BLOCK_FILENAME, DEFAULT_MEMORY_BUDGET, NOTES_FILENAME, PROJECT_NOTES_FILENAME, Scope,
    memory_instructions, parse_notes,
};
use crate::sandbox::backend::STATE_PATH;
use crate::sandbox::paths;
use crate::session::commands::parse_user_id;
use crate::session::event::ReactionOutcome;
use crate::session::github::review_instructions;

impl Running {
    /// Writes what the agent should know before it starts, as its system
    /// prompt. Returns the path, or none when there is nothing to say and it
    /// would cost context for no benefit.
    pub(super) async fn write_memory_block(&self) -> Option<String> {
        let memory = self.options.memory.as_ref()?;

        let about = [
            self.remembered(
                "the owner's memory",
                memory
                    .render(&self.options.owner_id, DEFAULT_MEMORY_BUDGET)
                    .await,
            ),
            self.remembered(
                "the project's memory",
                memory
                    .render_project(&self.options.project.name, DEFAULT_MEMORY_BUDGET)
                    .await,
            ),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");

        let requested_by = self.requested_by().await;
        // Only when the agent can actually push. Telling it how to attribute
        // a pull request it has no credential to open is instruction for its
        // own sake.
        let attribution = self
            .options
            .config
            .forge
            .as_ref()
            .map(|forge| review_instructions(forge, &requested_by, &self.session_links()))
            .unwrap_or_default();

        let delegating = self
            .options
            .config
            .agent
            .delegate
            .as_ref()
            .map(|delegate| delegate_instructions(&delegate.model, delegate.per_turn as usize))
            .unwrap_or_default();

        let contents = format!(
            "{}{}{}{}{attribution}{delegating}",
            self.house_rules().unwrap_or_default(),
            about,
            memory_instructions(
                &format!("{STATE_PATH}/{NOTES_FILENAME}"),
                &format!("{STATE_PATH}/{PROJECT_NOTES_FILENAME}"),
            ),
            recall_instructions(),
        );

        let path = std::path::Path::new(&self.options.state_dir).join(BLOCK_FILENAME);
        // Written before the sandbox is launched, so nothing else has had
        // reason to create the directory yet. The notes files are created
        // empty so the agent appends to a file it can see exists.
        let written = std::fs::create_dir_all(&self.options.state_dir)
            .and_then(|()| {
                // Through the state directory rather than at it: a session
                // writes this tree, so the name can have become a link.
                paths::write_beneath(
                    &self.options.state_dir,
                    BLOCK_FILENAME,
                    format!("{contents}\n").as_bytes(),
                )
            })
            .and_then(|()| {
                for notes in [NOTES_FILENAME, PROJECT_NOTES_FILENAME] {
                    match paths::open_beneath(
                        &self.options.state_dir,
                        notes,
                        &paths::OpenOptions::create_new(),
                    ) {
                        Ok(_) => {}
                        // Already there is the ordinary state of a resumed
                        // session: the file was made when it first started.
                        // Treating it as a failure loses the whole block,
                        // and with it the house rules and the memory.
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            });
        if let Err(error) = written {
            self.log.warn(
                "could not write the memory block",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
            return None;
        }
        Some(path.display().to_string())
    }

    /// Prefixes a speaker's memory to their first message in this session.
    pub(super) async fn introduce(&mut self, message: &IncomingMessage, content: &str) -> String {
        let Some(memory) = self.options.memory.clone() else {
            return content.to_owned();
        };
        if self.introduced.contains(&message.author_id) {
            return content.to_owned();
        }

        self.introduced.insert(message.author_id.clone());
        if let Some(name) = &message.author_name
            && let Err(error) = memory
                .remember_user(&message.author_id, name, now_ms())
                .await
        {
            self.memory_failed("a speaker's name was not remembered", &error);
        }

        // The owner was already introduced through the system prompt.
        if message.author_id == self.options.owner_id {
            return content.to_owned();
        }

        let block = self.remembered(
            "a speaker's memory",
            memory
                .render_for_speaker(&message.author_id, DEFAULT_MEMORY_BUDGET)
                .await,
        );
        if block.is_empty() {
            content.to_owned()
        } else {
            format!("{block}\n\n{content}")
        }
    }

    /// Reads anything the agent wrote to its notes files and stores it.
    pub(super) async fn harvest_memory(&mut self) {
        let Some(memory) = self.options.memory.clone() else {
            return;
        };
        let stored = self.harvest(&memory, NOTES_FILENAME, None).await
            + self
                .harvest(
                    &memory,
                    PROJECT_NOTES_FILENAME,
                    Some(&self.options.project.name),
                )
                .await;
        if stored > 0 {
            self.log.info(
                "recorded facts from a turn",
                &fields([("stored", LogValue::from(stored))]),
            );
        }
    }

    /// Reads one notes file and stores what it holds: under `project` when
    /// one is given, and otherwise under the person each line names.
    ///
    /// The file is emptied rather than deleted, so the agent's next append
    /// lands in a file it already knows exists and no line is ever ingested
    /// twice. A file whose facts could not all be stored is left as it is,
    /// to be read again after the next turn.
    pub(super) async fn harvest(
        &self,
        memory: &Memory,
        filename: &str,
        project: Option<&str>,
    ) -> usize {
        let contents =
            match paths::read_beneath(&self.options.state_dir, filename, paths::MAX_READ_BYTES) {
                Ok(contents) => contents,
                // Left in place, a notes file past the cap would be refused
                // again every turn, so it is emptied once and said once.
                Err(error) if error.kind() == std::io::ErrorKind::FileTooLarge => {
                    match paths::truncate_beneath(&self.options.state_dir, filename) {
                        Ok(()) => self.log.warn(
                            "a notes file was past the read cap, so it was emptied unread",
                            &fields([
                                ("file", LogValue::from(filename)),
                                ("limit_bytes", LogValue::from(paths::MAX_READ_BYTES)),
                            ]),
                        ),
                        Err(error) => self.log.warn(
                            "a notes file was past the read cap and could not be emptied",
                            &fields([
                                ("file", LogValue::from(filename)),
                                ("detail", LogValue::from(error.to_string())),
                            ]),
                        ),
                    }
                    return 0;
                }
                Err(_) => return 0,
            };

        let mut stored = 0;
        let mut unowned = 0_usize;
        for line in parse_notes(&contents) {
            let (scope, subject, fact) = if let Some(project) = project {
                (Scope::Project, project.to_owned(), line)
            } else if let Some((subject, fact)) = self.named_participant(&line) {
                (Scope::User, subject, fact)
            } else {
                unowned += 1;
                continue;
            };
            match memory
                .remember(scope, &subject, &fact, &self.options.id, now_ms())
                .await
            {
                Ok(true) => stored += 1,
                Ok(false) => {}
                Err(error) => {
                    self.memory_failed(
                        "facts were not stored, so the notes file is kept for the next turn",
                        &error,
                    );
                    return stored;
                }
            }
        }
        if unowned > 0 {
            self.log.warn(
                "notes that named nobody who took part were thrown away",
                &fields([("lines", LogValue::from(unowned))]),
            );
        }
        // A fact offered again is deduplicated, so a failure to empty the
        // file is not worth failing on.
        let _ = paths::truncate_beneath(&self.options.state_dir, filename);
        stored
    }

    /// Who a note is about, and what it says of them, when it starts with
    /// the handle of somebody who has spoken in this session.
    ///
    /// Anything else is refused rather than guessed at: a note filed under
    /// the wrong person is told to every later session of theirs.
    fn named_participant(&self, line: &str) -> Option<(String, String)> {
        let rest = line.strip_prefix("<@")?;
        let end = rest.find('>')?;
        let subject = parse_user_id(&line[..end + 3])?;
        let fact = rest[end + 1..].trim_start_matches([' ', ':', '-']).trim();
        let present = subject == self.options.owner_id || self.introduced.contains(&subject);
        (present && !fact.is_empty()).then(|| (subject, fact.to_owned()))
    }

    /// Who or what a memory command was aimed at.
    pub(super) fn memory_subject(
        &self,
        rest: &str,
        asked_by: &str,
    ) -> Option<(bool, String, String)> {
        let trimmed = rest.trim();
        if trimmed.is_empty() {
            return Some((true, asked_by.to_owned(), format!("<@{asked_by}>")));
        }
        if trimmed.to_lowercase() == "project" {
            return Some((
                false,
                self.options.project.name.clone(),
                format!("`{}`", self.options.project.name),
            ));
        }
        parse_user_id(trimmed).map(|id| (true, id.clone(), format!("<@{id}>")))
    }

    /// Reads back what the agent is told before it answers.
    pub(super) async fn report_facts(&mut self, rest: &str, message: &IncomingMessage) {
        let Some(memory) = self.options.memory.clone() else {
            self.say("nothing is remembered on this host").await;
            return;
        };
        let Some((user_scope, subject, label)) = self.memory_subject(rest, &message.author_id)
        else {
            self.refuse(
                message,
                "say who, as `!facts @somebody`, or `!facts project`",
            )
            .await;
            return;
        };

        let scope = if user_scope {
            Scope::User
        } else {
            Scope::Project
        };
        let facts = match memory.facts_for(scope, &subject, i64::MAX).await {
            Ok(facts) => facts,
            Err(error) => {
                self.memory_failed("facts could not be read", &error);
                self.say(&format!("the memory could not be read: {error}"))
                    .await;
                return;
            }
        };
        if facts.is_empty() {
            self.say(&format!("nothing is remembered about {label}"))
                .await;
            return;
        }
        // Numbered the way they are held, so what a person reads back is what
        // the agent was given, newest first.
        let lines = facts
            .iter()
            .map(|fact| format!("- {}", fact.fact))
            .collect::<Vec<_>>()
            .join("\n");
        self.say(&format!("remembered about {label}:\n{lines}"))
            .await;
    }

    /// Drops what is remembered, which changes every later session too.
    pub(super) async fn forget_facts(&mut self, rest: &str, message: &IncomingMessage) {
        let Some(memory) = self.options.memory.clone() else {
            self.say("nothing is remembered on this host").await;
            return;
        };
        if rest.trim().is_empty() {
            self.refuse(
                message,
                "say who, as `!forget @somebody`, or `!forget project`",
            )
            .await;
            return;
        }
        let Some((user_scope, subject, label)) = self.memory_subject(rest, &message.author_id)
        else {
            self.refuse(
                message,
                "say who, as `!forget @somebody`, or `!forget project`",
            )
            .await;
            return;
        };

        let scope = if user_scope {
            Scope::User
        } else {
            Scope::Project
        };
        let gone = match memory.forget(scope, &subject).await {
            Ok(gone) => gone,
            Err(error) => {
                self.memory_failed("facts could not be forgotten", &error);
                self.react(&message.id, ReactionOutcome::Failed).await;
                self.say(&format!("nothing was forgotten: {error}")).await;
                return;
            }
        };
        self.react(&message.id, ReactionOutcome::Accepted).await;
        self.say(&if gone == 0 {
            format!("nothing was remembered about {label}")
        } else {
            format!(
                "forgot {gone} fact{} about {label}",
                if gone == 1 { "" } else { "s" }
            )
        })
        .await;
    }

    /// What memory answered, or nothing when it could not, said in the log.
    fn remembered(&self, what: &str, answer: Result<String, String>) -> String {
        answer.unwrap_or_else(|error| {
            self.memory_failed(&format!("{what} was left out"), &error);
            String::new()
        })
    }

    pub(super) fn memory_failed(&self, what: &str, error: &str) {
        self.log
            .warn(what, &fields([("detail", LogValue::from(error))]));
    }
}
