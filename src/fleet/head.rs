//! The head's session dispatch over the node links it places.
//!
//! A head holds chat, the thread index and the fleet registry. It starts a
//! session by dialling a configured node, keeps that link for later messages,
//! and applies the events the node sends to the chat thread it belongs to.
//! No sandbox and no session runtime is built here: the node owns both.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::chat::inbound::{InboundDecision, RawMessage};
use crate::chat::render::thread_name;
use crate::daemon::{ReplyInChannel, SlashCommand};
use crate::fleet::placement::{Dial, FrameReader, Placer, Reservation, SessionLink};
use crate::fleet::registry::NodeRegistry;
use crate::log::{LogValue, Logger, fields};
use crate::node::protocol::{Attachment, EndCause, Frame, Message, Spec};
use crate::session::attachments::RawAttachment;
use crate::session::event::Answer;
use crate::session::manager::ThreadFactory;
use crate::session::session::IncomingMessage;
use crate::session::views::SessionView;

/// What a head needs to place and drive sessions.
pub struct HeadOptions<D: Dial + Send + Sync + 'static> {
    /// The placer over the configured nodes.
    pub placer: Arc<Placer<D>>,
    /// What makes a chat thread for a new session.
    pub threads: Arc<dyn ThreadFactory>,
    /// Posts a refusal back to the channel.
    pub reply_in_channel: ReplyInChannel,
    /// The node registry, kept current from heartbeats.
    pub registry: Arc<Mutex<NodeRegistry>>,
    /// The provider name a session starts under.
    pub provider: String,
    /// The model a session starts on.
    pub model: String,
    /// Where the head reports what it is doing.
    pub log: Logger,
}

/// The head's live view of the sessions it placed.
pub struct Head<D: Dial + Send + Sync + 'static> {
    options: HeadOptions<D>,
    links: Mutex<BTreeMap<String, LinkHandle>>,
    reservations: Mutex<BTreeMap<String, Reservation>>,
}

/// One placed session's write half, shared by everyone that sends to it.
type LinkHandle = Arc<Mutex<Box<dyn SessionLink>>>;

impl<D: Dial + Send + Sync + 'static> Head<D> {
    /// Builds a head over its placer, chat threads and node registry.
    #[must_use]
    pub fn new(options: HeadOptions<D>) -> Self {
        Self {
            options,
            links: Mutex::new(BTreeMap::new()),
            reservations: Mutex::new(BTreeMap::new()),
        }
    }

    /// Handles one message the gateway admitted.
    pub async fn handle(&self, raw: RawMessage, decision: InboundDecision) {
        if let InboundDecision::Ignore { .. } = decision {
            return;
        }
        let message = incoming(&raw);
        match decision {
            InboundDecision::Thread { thread_id } => self.deliver(thread_id, message).await,
            InboundDecision::Start | InboundDecision::Ignore { .. } => {
                self.start(message).await;
            }
        }
    }

    /// Answers a slash command.
    pub fn run_command(&self, command: &SlashCommand) -> String {
        let word = command
            .content
            .split_whitespace()
            .next()
            .unwrap_or_default();
        if word == "!stop" {
            let Some(thread_id) = command.thread_id.as_deref() else {
                return "there is no session here to stop".to_owned();
            };
            self.end_thread(thread_id, EndCause::Stopped);
            return "the session was stopped".to_owned();
        }
        let Some(thread_id) = command.thread_id.as_deref() else {
            return "commands that need a session run inside a thread".to_owned();
        };
        let message = Message {
            id: format!("slash-{}", command.user_id),
            author_id: command.user_id.clone(),
            author_name: Some(command.user_name.clone()),
            content: command.content.clone(),
            attachments: Vec::new(),
        };
        if let Err(error) = self.send(thread_id, |link| link.deliver(thread_id, &message)) {
            return format!("the message did not reach the node: {error}");
        }
        String::new()
    }

    /// Ends a thread's session because its thread is gone.
    pub fn thread_closed(&self, thread_id: &str) {
        self.end_thread(thread_id, EndCause::ThreadArchived);
    }

    /// Takes back a message from the thread it was sent in.
    pub fn withdraw(&self, message_id: &str, thread_id: Option<&str>) {
        let Some(thread_id) = thread_id else {
            return;
        };
        if let Err(error) = self.send(thread_id, |link| link.withdraw(thread_id, message_id)) {
            self.options.log.warn(
                "a withdrawal did not reach the node",
                &fields([
                    ("thread", LogValue::from(thread_id)),
                    ("detail", LogValue::from(error)),
                ]),
            );
        }
    }

    /// Tells every node its link is closing and releases the fleet capacity.
    pub fn shutdown(&self) {
        let links: Vec<_> = std::mem::take(&mut *self.links.lock().expect("the head links lock"))
            .into_values()
            .collect();
        for link in links {
            if let Ok(mut link) = link.lock() {
                let _ = link.shutdown();
            }
        }
        let reservations: Vec<Reservation> = std::mem::take(
            &mut *self
                .reservations
                .lock()
                .expect("the head reservations lock"),
        )
        .into_values()
        .collect();
        for reservation in &reservations {
            self.options.placer.release(reservation);
        }
    }

    async fn start(&self, message: IncomingMessage) {
        let name = thread_name(&message.content);
        let created = match Arc::clone(&self.options.threads)
            .create(message.clone(), name)
            .await
        {
            Ok(created) => created,
            Err(error) => {
                self.reply(message, format!("no session was started: {error}"))
                    .await;
                return;
            }
        };
        let spec = Spec {
            project: created.id.clone(),
            model: self.options.model.clone(),
            provider: self.options.provider.clone(),
            initial_prompt: message.content.clone(),
            author_id: message.author_id.clone(),
            author_name: message.author_name.clone(),
            attachments: message.attachments.iter().map(attachment).collect(),
        };
        let placer = Arc::clone(&self.options.placer);
        let thread_id = created.id.clone();
        let outcome = tokio::task::spawn_blocking(move || placer.place(&spec, &thread_id)).await;
        let admitted = match outcome {
            Ok(Ok(placed_session)) => placed_session,
            Ok(Err(error)) => {
                self.reply(message, error.to_string()).await;
                return;
            }
            Err(error) => {
                self.reply(message, format!("the placement task failed: {error}"))
                    .await;
                return;
            }
        };
        self.options.log.info(
            "a session was placed on a node",
            &fields([
                ("thread", LogValue::from(created.id.as_str())),
                ("node", LogValue::from(admitted.node.as_str())),
            ]),
        );
        let link = Arc::new(Mutex::new(admitted.session));
        let node = admitted.node.clone();
        let reader = link.lock().expect("the head link lock").take_reader();
        self.links
            .lock()
            .expect("the head links lock")
            .insert(created.id.clone(), Arc::clone(&link));
        self.reservations
            .lock()
            .expect("the head reservations lock")
            .insert(created.id.clone(), admitted.reservation);
        if let Some(reader) = reader {
            self.read_frames(created.id, node, reader, created.view);
        }
    }

    async fn deliver(&self, thread_id: String, message: IncomingMessage) {
        let outgoing = Message {
            id: message.id.clone(),
            author_id: message.author_id.clone(),
            author_name: message.author_name.clone(),
            content: message.content.clone(),
            attachments: message.attachments.iter().map(attachment).collect(),
        };
        if let Err(error) = self.send(&thread_id, |link| link.deliver(&thread_id, &outgoing)) {
            self.reply(
                message,
                format!("the message did not reach the node: {error}"),
            )
            .await;
        }
    }

    fn end_thread(&self, thread_id: &str, cause: EndCause) {
        if let Err(error) = self.send(thread_id, |link| link.end(thread_id, cause)) {
            self.options.log.warn(
                "an end did not reach the node",
                &fields([
                    ("thread", LogValue::from(thread_id)),
                    ("detail", LogValue::from(error)),
                ]),
            );
        }
        self.forget(thread_id);
    }

    fn send(
        &self,
        thread_id: &str,
        write: impl FnOnce(&mut Box<dyn SessionLink>) -> Result<(), String>,
    ) -> Result<(), String> {
        let link = self
            .links
            .lock()
            .expect("the head links lock")
            .get(thread_id)
            .cloned()
            .ok_or_else(|| "this thread has no session on a node".to_owned())?;
        let mut link = link.lock().expect("the head link lock");
        write(&mut link)
    }

    fn forget(&self, thread_id: &str) {
        self.links
            .lock()
            .expect("the head links lock")
            .remove(thread_id);
        if let Some(reservation) = self
            .reservations
            .lock()
            .expect("the head reservations lock")
            .remove(thread_id)
        {
            self.options.placer.release(&reservation);
        }
    }

    /// Applies one link's frames to its chat thread until the link ends.
    fn read_frames(
        &self,
        thread_id: String,
        node: String,
        mut reader: Box<dyn FrameReader>,
        view: Arc<dyn SessionView>,
    ) {
        let (frames, mut received) = mpsc::unbounded_channel::<Result<Frame, String>>();
        std::thread::spawn(move || {
            loop {
                let frame = reader.read();
                let ended = frame.is_err();
                if frames.send(frame).is_err() || ended {
                    break;
                }
            }
        });
        let registry = Arc::clone(&self.options.registry);
        let log = self.options.log.clone();
        tokio::spawn(async move {
            while let Some(frame) = received.recv().await {
                match frame {
                    Ok(Frame::Event { event, .. }) => {
                        if let Err(error) = view.observe(&event).await {
                            log.warn(
                                "an event could not be shown in its thread",
                                &fields([
                                    ("thread", LogValue::from(thread_id.as_str())),
                                    ("detail", LogValue::from(error.to_string())),
                                ]),
                            );
                        }
                    }
                    Ok(mut frame @ Frame::Heartbeat { .. }) => {
                        if let Frame::Heartbeat { node: reported, .. } = &mut frame {
                            reported.clone_from(&node);
                        }
                        let mut registry = registry.lock().expect("the node registry lock");
                        registry.record_heartbeat(&frame);
                        registry.save();
                    }
                    Ok(Frame::NodeLost { reason, .. }) => {
                        log.warn(
                            "a node link ended",
                            &fields([
                                ("thread", LogValue::from(thread_id.as_str())),
                                ("reason", LogValue::from(format!("{reason:?}"))),
                            ]),
                        );
                        break;
                    }
                    Ok(Frame::Rejected { reason, .. }) => {
                        log.warn(
                            "a node refused a message",
                            &fields([
                                ("thread", LogValue::from(thread_id.as_str())),
                                ("reason", LogValue::from(format!("{reason:?}"))),
                            ]),
                        );
                    }
                    Ok(Frame::Gap { .. } | Frame::Shutdown { .. }) => break,
                    Ok(_) => {}
                    Err(error) => {
                        log.warn(
                            "a node link ended",
                            &fields([
                                ("thread", LogValue::from(thread_id.as_str())),
                                ("detail", LogValue::from(error)),
                            ]),
                        );
                        let _ = view
                            .observe(&crate::session::event::SessionEvent::Notice {
                                text: "the node link ended".to_owned(),
                                level: crate::session::event::NoticeLevel::Warning,
                                card: None,
                            })
                            .await;
                        break;
                    }
                }
            }
        });
    }

    async fn reply(&self, message: IncomingMessage, text: String) {
        (self.options.reply_in_channel)(message, Answer::Text(text)).await;
    }
}

/// The message a node receives, built from a chat message.
fn incoming(raw: &RawMessage) -> IncomingMessage {
    IncomingMessage {
        id: raw.id.clone(),
        author_id: raw.author_id.clone(),
        channel_id: raw.channel_id.clone(),
        author_name: raw.author_name.clone(),
        content: raw.content.clone(),
        attachments: raw
            .attachments
            .iter()
            .map(|file| RawAttachment {
                id: file.id.clone(),
                name: file.name.clone(),
                url: file.url.clone(),
                size: file.size,
                content_type: file.content_type.clone(),
            })
            .collect(),
        from_interface: false,
    }
}

/// The attachment metadata the node fetches itself.
fn attachment(raw: &RawAttachment) -> Attachment {
    Attachment {
        id: raw.id.clone(),
        name: raw.name.clone(),
        url: raw.url.clone(),
        size: raw.size,
        content_type: raw.content_type.clone(),
    }
}

#[cfg(test)]
mod tests;
