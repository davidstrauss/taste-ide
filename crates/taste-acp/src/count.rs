//! How far the agent has got: the count a queued message's note is made
//! from (`taste_core::queued`).
//!
//! The session keeps one, where the note is written, since a count kept by
//! whoever draws the conversation is late: the note goes out the moment a
//! turn ends, before its last message has been drawn. A hub keeps another
//! over the same events, to know what the count was at each of them
//! ([`crate::remote`]).

use std::collections::HashSet;

use agent_client_protocol::v1::schema::{ContentBlock, MessageId, SessionUpdate};
use taste_core::queued::Progress;

/// The agent's messages and steps, counted as the chat counts them: a step
/// when it first has a title, and a message once something ends it — a
/// step, another message, the user's words, or the turn. A thought does not end a message,
/// and a subagent's own steps are its launch's, not the conversation's.
#[derive(Default)]
pub(crate) struct Counter {
    progress: Progress,
    /// A message is being written, and whether it has a word in it yet.
    writing: Option<bool>,
    /// Which message that is, as the agent names it.
    message: Option<MessageId>,
    steps: HashSet<String>,
    subagents: HashSet<String>,
}

impl Counter {
    pub fn progress(&self) -> &Progress {
        &self.progress
    }

    pub fn hear(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                if let ContentBlock::Text(text) = &chunk.content {
                    if chunk.message_id.is_some() {
                        if self.message.is_some() && self.message != chunk.message_id {
                            self.message_over();
                        }
                        self.message = chunk.message_id.clone();
                    }
                    *self.writing.get_or_insert(false) |= !text.text.trim().is_empty();
                }
            }
            SessionUpdate::ToolCall(call) => {
                let id = call.tool_call_id.to_string();
                self.step(id, Some(&call.title), call.meta.as_ref());
            }
            // What became of a subagent is no step, and ends no message
            // being written when it comes in the middle of one.
            SessionUpdate::ToolCallUpdate(update)
                if update.fields.title.is_none()
                    && update.fields.status.is_none()
                    && update.meta.as_ref().is_some_and(|meta| {
                        meta.contains_key(taste_core::agent_host::SUBAGENT_META)
                    }) => {}
            SessionUpdate::ToolCallUpdate(update) => {
                let id = update.tool_call_id.to_string();
                self.step(id, update.fields.title.as_deref(), update.meta.as_ref());
            }
            SessionUpdate::UserMessageChunk(_) => self.message_over(),
            _ => {}
        }
    }

    /// The message being written is finished: the turn is over, say.
    pub fn message_over(&mut self) {
        if self.writing.take() == Some(true) {
            self.progress.count();
        }
    }

    fn step(
        &mut self,
        id: String,
        title: Option<&str>,
        meta: Option<&serde_json::Map<String, serde_json::Value>>,
    ) {
        let launch = meta
            .and_then(|meta| meta.get("claudeCode"))
            .and_then(|claude| claude.get("parentToolUseId"))
            .and_then(serde_json::Value::as_str);
        // Of a launch this conversation has: any other stands in it.
        if launch.is_some_and(|launch| self.steps.contains(launch)) {
            self.subagents.insert(id);
            return;
        }
        if self.subagents.contains(&id) {
            return;
        }
        self.message_over();
        if self.steps.insert(id) && title.is_some_and(|title| !title.trim().is_empty()) {
            self.progress.count();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(value: serde_json::Value) -> SessionUpdate {
        serde_json::from_value(value).unwrap()
    }

    fn says(text: &str) -> SessionUpdate {
        update(serde_json::json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text },
        }))
    }

    fn says_in(message: &str, text: &str) -> SessionUpdate {
        update(serde_json::json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": message,
            "content": { "type": "text", "text": text },
        }))
    }

    fn step(id: &str, launch: Option<&str>) -> SessionUpdate {
        update(serde_json::json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": "Read a file",
            "_meta": { "claudeCode": { "parentToolUseId": launch } },
        }))
    }

    /// The rule is the chat's (`chat/model.rs`'s lines).
    #[test]
    fn the_count_is_the_chats() {
        let thought = update(serde_json::json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "hm" },
        }));
        let done = update(serde_json::json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "a",
            "status": "completed",
        }));
        let subagent = update(serde_json::json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "a",
            "_meta": { "tasteSubagent": { "state": "idle" } },
        }));
        let mut counter = Counter::default();
        // None is a turn's end.
        for (heard, count) in [
            (Some(says("Look")), 0),
            (Some(thought), 0),
            (Some(says("ing.")), 0),
            (Some(step("a", None)), 2),
            (Some(done), 2),
            (Some(step("b", Some("a"))), 2),
            (Some(says("And")), 2),
            (Some(subagent), 2),
            (Some(step("b", Some("a"))), 2),
            // A launch this conversation never had: the step is its own.
            (Some(step("c", Some("unseen"))), 4),
            (Some(says("  ")), 4),
            (None, 4),
            (Some(says("Done.")), 4),
            (None, 5),
            // Two messages with nothing between them are two.
            (Some(says_in("m", "It only affects")), 5),
            (Some(says_in("m", " the test store.")), 5),
            (Some(says_in("n", "Removing works.")), 6),
            (None, 7),
        ] {
            match &heard {
                Some(update) => counter.hear(update),
                None => counter.message_over(),
            }
            assert_eq!(counter.progress().get(), count, "after {heard:?}");
        }
    }
}
