//! Memory as a session reaches it: the store on this host, or the head's,
//! asked across the link.
//!
//! A fleet keeps one store, on its head, so every node remembers the same
//! people and projects and a session reads the same facts wherever it was
//! placed. A node asks the head for each read and write in a frame and waits
//! for the answer. A host on its own reads its store directly.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::store::{Fact, MemoryStore, Scope};

/// How long a node waits for the head to answer about memory.
const ASK_TIMEOUT: Duration = Duration::from_secs(10);

/// One read or write of the store, as a node asks it of the head.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum MemoryAsk {
    /// Records the name a person goes by.
    RememberUser {
        /// Who.
        user_id: String,
        /// The name they go by.
        display_name: String,
        /// When, in milliseconds.
        now: i64,
    },
    /// Reads the name a person goes by.
    DisplayName {
        /// Who.
        user_id: String,
    },
    /// Stores one fact.
    Remember {
        /// Whether it is about a person or a project.
        scope: Scope,
        /// The person's id or the project's name.
        subject: String,
        /// What to remember.
        fact: String,
        /// The session that learned it.
        session_id: String,
        /// When, in milliseconds.
        now: i64,
    },
    /// Reads a subject's facts, newest first.
    FactsFor {
        /// Whether it is about a person or a project.
        scope: Scope,
        /// The person's id or the project's name.
        subject: String,
        /// How many at most.
        limit: i64,
    },
    /// Reads a subject's facts that hold every word of a query.
    Search {
        /// Whether it is about a person or a project.
        scope: Scope,
        /// The person's id or the project's name.
        subject: String,
        /// The words to look for.
        query: String,
        /// How many at most.
        limit: i64,
    },
    /// Drops everything about a subject.
    Forget {
        /// Whether it is about a person or a project.
        scope: Scope,
        /// The person's id or the project's name.
        subject: String,
    },
    /// What the agent is told about a person, for its system prompt.
    Render {
        /// Who.
        user_id: String,
        /// The most characters to spend.
        budget: usize,
    },
    /// What the agent is told about a person who joins a thread.
    RenderForSpeaker {
        /// Who.
        user_id: String,
        /// The most characters to spend.
        budget: usize,
    },
    /// What the agent is told about a project.
    RenderProject {
        /// The project's name.
        project: String,
        /// The most characters to spend.
        budget: usize,
    },
}

/// What the store said to one ask.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MemoryAnswer {
    /// The write was made.
    Done,
    /// The name a person goes by, if one is known.
    Name(Option<String>),
    /// Whether a fact was new.
    Stored(bool),
    /// The facts asked for.
    Facts(Vec<Fact>),
    /// How many facts were dropped.
    Forgot(usize),
    /// Words for the agent.
    Text(String),
    /// The store could not answer, and why.
    Failed(String),
}

/// Answers one ask from `store`.
pub fn answer(store: &MemoryStore, ask: MemoryAsk) -> MemoryAnswer {
    let answered = match ask {
        MemoryAsk::RememberUser {
            user_id,
            display_name,
            now,
        } => store
            .remember_user(&user_id, &display_name, now)
            .map(|()| MemoryAnswer::Done),
        MemoryAsk::DisplayName { user_id } => store.display_name(&user_id).map(MemoryAnswer::Name),
        MemoryAsk::Remember {
            scope,
            subject,
            fact,
            session_id,
            now,
        } => store
            .remember(scope, &subject, &fact, &session_id, now)
            .map(MemoryAnswer::Stored),
        MemoryAsk::FactsFor {
            scope,
            subject,
            limit,
        } => store
            .facts_for(scope, &subject, limit)
            .map(MemoryAnswer::Facts),
        MemoryAsk::Search {
            scope,
            subject,
            query,
            limit,
        } => store
            .search(scope, &subject, &query, limit)
            .map(MemoryAnswer::Facts),
        MemoryAsk::Forget { scope, subject } => {
            store.forget(scope, &subject).map(MemoryAnswer::Forgot)
        }
        MemoryAsk::Render { user_id, budget } => {
            store.render(&user_id, budget).map(MemoryAnswer::Text)
        }
        MemoryAsk::RenderForSpeaker { user_id, budget } => store
            .render_for_speaker(&user_id, budget)
            .map(MemoryAnswer::Text),
        MemoryAsk::RenderProject { project, budget } => store
            .render_project(&project, budget)
            .map(MemoryAnswer::Text),
    };
    answered.unwrap_or_else(|error| MemoryAnswer::Failed(error.to_string()))
}

/// Where a session's memory is kept.
#[derive(Clone)]
pub enum Memory {
    /// In a store on this host.
    Local(Arc<MemoryStore>),
    /// In the head's store, asked across the link.
    Head(Arc<HeadMemory>),
}

impl Memory {
    /// Records the name a person goes by.
    pub async fn remember_user(
        &self,
        user_id: &str,
        display_name: &str,
        now: i64,
    ) -> Result<(), String> {
        match self
            .ask(MemoryAsk::RememberUser {
                user_id: user_id.to_owned(),
                display_name: display_name.to_owned(),
                now,
            })
            .await?
        {
            MemoryAnswer::Done => Ok(()),
            other => Err(out_of_turn(&other)),
        }
    }

    /// The name a person goes by, if one is known.
    pub async fn display_name(&self, user_id: &str) -> Result<Option<String>, String> {
        match self
            .ask(MemoryAsk::DisplayName {
                user_id: user_id.to_owned(),
            })
            .await?
        {
            MemoryAnswer::Name(name) => Ok(name),
            other => Err(out_of_turn(&other)),
        }
    }

    /// Stores one fact, answering whether it was new.
    pub async fn remember(
        &self,
        scope: Scope,
        subject: &str,
        fact: &str,
        session_id: &str,
        now: i64,
    ) -> Result<bool, String> {
        match self
            .ask(MemoryAsk::Remember {
                scope,
                subject: subject.to_owned(),
                fact: fact.to_owned(),
                session_id: session_id.to_owned(),
                now,
            })
            .await?
        {
            MemoryAnswer::Stored(new) => Ok(new),
            other => Err(out_of_turn(&other)),
        }
    }

    /// A subject's facts, newest first.
    pub async fn facts_for(
        &self,
        scope: Scope,
        subject: &str,
        limit: i64,
    ) -> Result<Vec<Fact>, String> {
        self.facts(MemoryAsk::FactsFor {
            scope,
            subject: subject.to_owned(),
            limit,
        })
        .await
    }

    /// A subject's facts that hold every word of `query`, newest first.
    pub async fn search(
        &self,
        scope: Scope,
        subject: &str,
        query: &str,
        limit: i64,
    ) -> Result<Vec<Fact>, String> {
        self.facts(MemoryAsk::Search {
            scope,
            subject: subject.to_owned(),
            query: query.to_owned(),
            limit,
        })
        .await
    }

    /// Drops everything about a subject, answering how many facts went.
    pub async fn forget(&self, scope: Scope, subject: &str) -> Result<usize, String> {
        match self
            .ask(MemoryAsk::Forget {
                scope,
                subject: subject.to_owned(),
            })
            .await?
        {
            MemoryAnswer::Forgot(gone) => Ok(gone),
            other => Err(out_of_turn(&other)),
        }
    }

    /// What the agent is told about a person, for its system prompt.
    pub async fn render(&self, user_id: &str, budget: usize) -> Result<String, String> {
        self.text(MemoryAsk::Render {
            user_id: user_id.to_owned(),
            budget,
        })
        .await
    }

    /// What the agent is told about a person who joins a thread.
    pub async fn render_for_speaker(&self, user_id: &str, budget: usize) -> Result<String, String> {
        self.text(MemoryAsk::RenderForSpeaker {
            user_id: user_id.to_owned(),
            budget,
        })
        .await
    }

    /// What the agent is told about a project.
    pub async fn render_project(&self, project: &str, budget: usize) -> Result<String, String> {
        self.text(MemoryAsk::RenderProject {
            project: project.to_owned(),
            budget,
        })
        .await
    }

    async fn facts(&self, ask: MemoryAsk) -> Result<Vec<Fact>, String> {
        match self.ask(ask).await? {
            MemoryAnswer::Facts(facts) => Ok(facts),
            other => Err(out_of_turn(&other)),
        }
    }

    async fn text(&self, ask: MemoryAsk) -> Result<String, String> {
        match self.ask(ask).await? {
            MemoryAnswer::Text(text) => Ok(text),
            other => Err(out_of_turn(&other)),
        }
    }

    async fn ask(&self, ask: MemoryAsk) -> Result<MemoryAnswer, String> {
        let answered = match self {
            Memory::Local(store) => answer(store, ask),
            Memory::Head(head) => head.ask(ask).await?,
        };
        match answered {
            MemoryAnswer::Failed(why) => Err(why),
            other => Ok(other),
        }
    }
}

fn out_of_turn(answer: &MemoryAnswer) -> String {
    format!("the memory answered a different question: {answer:?}")
}

/// Sends one ask to the head under its nonce.
pub type SendAsk = Box<dyn Fn(u64, MemoryAsk) -> Result<(), String> + Send + Sync>;

/// The head's store, as a node reaches it over whichever link is current.
///
/// Each ask waits under a nonce the head echoes back. A link that closes
/// fails whatever was waiting on it, and with no link an ask fails at once,
/// so a session is never left waiting on a head that is not there.
#[derive(Default)]
pub struct HeadMemory {
    link: Mutex<Option<(u64, SendAsk)>>,
    waiting: Mutex<BTreeMap<u64, oneshot::Sender<MemoryAnswer>>>,
    nonce: AtomicU64,
}

impl HeadMemory {
    /// Asks through this link from now on.
    pub fn attach(&self, generation: u64, send: SendAsk) {
        *self.link.lock().expect("the memory link lock") = Some((generation, send));
    }

    /// Stops asking through a link that closed, failing what waited on it.
    ///
    /// A link that has already been replaced is left alone.
    pub fn detach(&self, generation: u64) {
        let mut link = self.link.lock().expect("the memory link lock");
        if link
            .as_ref()
            .is_some_and(|(current, _)| *current == generation)
        {
            *link = None;
            self.waiting.lock().expect("the memory wait lock").clear();
        }
    }

    /// Hands the head's answer to whoever asked, answering whether anyone
    /// was still waiting for it.
    pub fn answered(&self, nonce: u64, answer: MemoryAnswer) -> bool {
        self.waiting
            .lock()
            .expect("the memory wait lock")
            .remove(&nonce)
            .is_some_and(|waiting| waiting.send(answer).is_ok())
    }

    async fn ask(&self, ask: MemoryAsk) -> Result<MemoryAnswer, String> {
        let nonce = self.nonce.fetch_add(1, Ordering::SeqCst) + 1;
        let (answer, answered) = oneshot::channel();
        self.waiting
            .lock()
            .expect("the memory wait lock")
            .insert(nonce, answer);
        let sent = match &*self.link.lock().expect("the memory link lock") {
            Some((_, send)) => send(nonce, ask),
            None => Err("no head is linked to this node, and the head keeps the memory".to_owned()),
        };
        if let Err(why) = sent {
            self.forget_ask(nonce);
            return Err(why);
        }
        match tokio::time::timeout(ASK_TIMEOUT, answered).await {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(_)) => Err("the link to the head closed before it answered".to_owned()),
            Err(_) => {
                self.forget_ask(nonce);
                Err(format!(
                    "the head did not answer about memory within {}s",
                    ASK_TIMEOUT.as_secs()
                ))
            }
        }
    }

    fn forget_ask(&self, nonce: u64) {
        self.waiting
            .lock()
            .expect("the memory wait lock")
            .remove(&nonce);
    }
}

#[cfg(test)]
mod tests;
