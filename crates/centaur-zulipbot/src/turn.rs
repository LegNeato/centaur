//! The session API requests for one message that starts work.

use std::fmt::Write as _;

use centaur_session_core::{
    HarnessType, MessageRole, SessionMessageInput, ThreadKey,
    api::{AppendMessagesRequest, CreateSessionRequest, ExecuteSessionRequest, OnHarnessConflict},
    destination::{ZulipDestination, ZulipDirect, ZulipTopic},
};
use serde_json::{Value, json};

use crate::{command, files::Files, requester::Requester, selection::Selection, status::Status};
use centaur_zulip::{Conversation, Message, UserId};

/// The `source` value in session and message metadata.
const SOURCE: &str = "zulipbot";
const PLATFORM: &str = "zulip";

/// Returns the thread key of `conversation`. It returns `None` when the
/// conversation does not fit in a thread key. Zulip's own limits on topics
/// and participants prevent that case.
pub fn thread_key(conversation: &Conversation) -> Option<ThreadKey> {
    let destination = match conversation {
        Conversation::Topic {
            channel_id, topic, ..
        } => ZulipDestination::Topic(ZulipTopic::new(channel_id.0, topic)),
        Conversation::Direct { .. } => ZulipDestination::Direct(ZulipDirect::new(
            conversation.participant_ids().map(|user_id| user_id.0),
        )?),
    };
    destination.thread_key().ok()
}

/// The execution limits that the bot sends to api-rs. A `None` field keeps
/// the api-rs default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExecutionLimits {
    pub idle_timeout_ms: Option<u64>,
    pub max_duration_ms: Option<u64>,
}

/// Returns the request that creates or reuses the session of
/// `conversation`. `restart` lets api-rs restart a session that runs another
/// harness. The persona applies only to a new session.
pub fn create_request(
    conversation: &Conversation,
    harness_type: HarnessType,
    persona_id: Option<String>,
    restart: bool,
) -> CreateSessionRequest {
    CreateSessionRequest {
        harness_type,
        persona_id,
        metadata: Some(json!({
            "source": SOURCE,
            "platform": PLATFORM,
            // iron-control uses this name for the session principal.
            "zulip_conversation_name": conversation.display_name(),
        })),
        on_harness_conflict: if restart {
            OnHarnessConflict::Restart
        } else {
            OnHarnessConflict::Reject
        },
        principal: None,
    }
}

/// The message that starts work, with its choices and its sender.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub message: &'a Message,
    /// The text of the message without its flags.
    pub text: &'a str,
    pub selection: &'a Selection,
    pub requester: &'a Requester,
}

/// A message that starts work, together with its conversation and the
/// messages that precede it.
#[derive(Debug)]
pub struct Turn<'a> {
    pub thread_key: &'a ThreadKey,
    pub conversation: &'a Conversation,
    pub request: Request<'a>,
    bot: UserId,
    /// The bounded Zulip history, oldest first, including the bot's replies.
    history: Vec<Message>,
    /// Index of the first historical message whose uploads to fetch.
    uploads_from: usize,
    restarted: bool,
}

impl<'a> Turn<'a> {
    /// Builds a turn from `history`. `history` holds the messages before the
    /// request in oldest-first order. A reaction records delivery progress,
    /// but cannot establish what a fresh or resumed harness remembers.
    pub fn new(
        thread_key: &'a ThreadKey,
        conversation: &'a Conversation,
        request: Request<'a>,
        history: Vec<Message>,
        bot: UserId,
        restarted: bool,
    ) -> Self {
        let mut history = history;
        history.retain(|message| !command::is_stop(&message.content));
        let uploads_from = if restarted {
            0
        } else {
            history
                .iter()
                .rposition(|message| Status::of(message, bot).is_some_and(Status::marks_handoff))
                .map_or(0, |index| index + 1)
        };
        Self {
            thread_key,
            conversation,
            request,
            bot,
            history,
            uploads_from,
            restarted,
        }
    }

    /// Returns true when the bot answered none of the fetched messages of the
    /// conversation.
    pub fn is_first(&self) -> bool {
        !self.restarted && self.uploads_from == 0
    }

    /// Returns the messages in the order of their download priority. The
    /// trigger comes first, followed by earlier messages with new uploads
    /// in newest-first order. A harness switch fetches from the whole window.
    pub fn by_file_priority(&self) -> impl Iterator<Item = &Message> {
        std::iter::once(self.request.message).chain(
            self.history[self.uploads_from..]
                .iter()
                .rev()
                .filter(|message| message.sender_id != self.bot),
        )
    }

    /// Returns the request that stores the context and the trigger. Each
    /// message has its Zulip message ID as the client message ID. A repeated
    /// append therefore stores nothing new. Each message holds its sender,
    /// its text, and its files. api-rs steers a running execution with the
    /// stored parts.
    pub fn append_request(&self, files: &Files) -> AppendMessagesRequest {
        AppendMessagesRequest {
            messages: self
                .messages()
                .map(|message| {
                    let mut parts =
                        vec![json!({"type": "text", "text": self.stored_text(message)})];
                    parts.extend(files.parts([message]));
                    SessionMessageInput {
                        client_message_id: Some(message.id.to_string()),
                        role: MessageRole::User,
                        parts,
                        metadata: message_metadata(message),
                    }
                })
                .collect(),
        }
    }

    /// Returns the request that starts the execution. The trigger's message
    /// ID is the idempotency key. A repeated request therefore returns the
    /// same execution.
    pub fn execute_request(&self, limits: ExecutionLimits, files: &Files) -> ExecuteSessionRequest {
        let mut metadata = message_metadata(self.request.message);
        metadata["action"] = json!("execute");
        let mut content = vec![
            json!({"type": "text", "text": self.context_text()}),
            json!({"type": "text", "text": self.request.text}),
        ];
        content.extend(files.parts(self.messages()));
        let mut input_line = json!({
            "type": "user",
            "thread_key": self.thread_key.as_str(),
            "trace_metadata": metadata,
            "message": {
                "role": "user",
                "content": content,
            },
        });
        // The harness applies these blocks-protocol fields to the turn.
        for (field, value) in [
            ("model", self.request.selection.model.as_deref()),
            ("provider", self.request.selection.provider.as_deref()),
            ("reasoning", self.request.selection.reasoning.as_deref()),
        ] {
            if let Some(value) = value {
                input_line[field] = json!(value);
            }
        }
        ExecuteSessionRequest {
            idempotency_key: Some(self.request.message.id.to_string()),
            metadata: Some(metadata),
            input_lines: vec![input_line.to_string()],
            idle_timeout_ms: limits.idle_timeout_ms,
            max_duration_ms: limits.max_duration_ms,
        }
    }

    /// Offer every earlier participant message to api-rs so an interrupted
    /// hand-off can recover missing records. The store deduplicates by ID
    /// and steers the running execution only with newly stored messages.
    fn messages(&self) -> impl Iterator<Item = &Message> {
        self.history
            .iter()
            .filter(|message| message.sender_id != self.bot)
            .chain([self.request.message])
    }

    /// Returns the text that the session stores for `message`: a line that
    /// names the sender and then the text. The trigger keeps its text
    /// without the flags.
    fn stored_text(&self, message: &Message) -> String {
        let text = if message.id == self.request.message.id {
            self.request.text
        } else {
            &message.content
        };
        format!(
            "{} (Zulip user {}):\n{text}",
            message.sender_full_name, message.sender_id
        )
    }

    /// Returns the text that precedes the request. The text names the sender
    /// and the conversation and lists the earlier messages in that conversation.
    fn context_text(&self) -> String {
        let place = match self.conversation {
            Conversation::Topic {
                channel_name,
                topic,
                ..
            } => format!("the topic \"{topic}\" in the channel #{channel_name}"),
            Conversation::Direct { .. } if self.conversation.is_one_to_one() => {
                "a direct message to you".to_owned()
            }
            Conversation::Direct { .. } => format!(
                "a group direct message with {}",
                self.conversation.display_name()
            ),
        };
        let mut text = format!(
            "# Zulip Conversation\n\nThis request is from {} (Zulip user {}) in {place}.\n\n{}",
            self.request.message.sender_full_name,
            self.request.message.sender_id,
            self.request.requester.context(),
        );
        if !self.history.is_empty() {
            text.push_str(if self.restarted {
                "\nThis conversation moved to a new agent harness. The harness has no \
                 history. Earlier messages in this conversation, oldest first:\n"
            } else {
                "\nEarlier messages in this conversation, oldest first:\n"
            });
            for (index, message) in self.history.iter().enumerate() {
                // Writing to a `String` cannot fail.
                let _ = if message.sender_id == self.bot {
                    write!(text, "\n{}. You, in an earlier answer:\n", index + 1)
                } else {
                    write!(
                        text,
                        "\n{}. {} (user {}):\n",
                        index + 1,
                        message.sender_full_name,
                        message.sender_id
                    )
                };
                for line in message.content.lines() {
                    let _ = writeln!(text, "   {line}");
                }
            }
        }
        text.push_str(
            "\nThe request follows in the next content block. The files of these \
             messages follow the request.\n---",
        );
        text
    }
}

fn message_metadata(message: &Message) -> Value {
    json!({
        "source": SOURCE,
        "platform": PLATFORM,
        "message_id": message.id.to_string(),
        // iron-control reads the acting user from `user_id`.
        "user_id": message.sender_id.to_string(),
        "user_name": message.sender_full_name,
        "timestamp": message.timestamp,
    })
}

#[cfg(test)]
mod tests;
