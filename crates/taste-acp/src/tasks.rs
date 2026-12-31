//! What Claude Code says of its subagents beside ACP: when each run of one
//! begins, and how and when it ends.
//!
//! ACP v1 has no word for a subagent, and what the pinned adapter
//! (`claude-agent-acp`) sends of one in its place says when a background
//! one starts and never that it ended. A chat that went by it alone kept
//! the clock of a finished subagent running until the whole turn ended,
//! which a turn that messages are steered into does hours later
//! (2026-12-30). Claude Code itself says both, in its SDK's `task_started`
//! and `task_notification` messages, and the adapter passes on the ones a
//! session asks for in its `_meta`
//! (`claudeCode.emitRawSDKMessages`, the adapter's `NewSessionMeta`), as
//! `_claude/sdkMessage` notifications. [`asked_for`] is that `_meta`, and
//! [`SdkMessage::update`] turns each message into an update of the tool
//! call it names, carrying [`SUBAGENT_META`] — the shape the ACP v2 bridge
//! already gives the same facts in — so the record, the keeper, and the
//! chat read them as they read any other update.
//!
//! The adapter's `subagents` client capability says the same and is not
//! asked for: with it each subagent becomes a session of its own, its
//! launch is no longer a tool call, and the tokens, the tool uses, and the
//! duration are not sent.

use agent_client_protocol::v1::schema::{
    Meta, SessionUpdate, ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol::JsonRpcNotification;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use taste_core::agent_host::SUBAGENT_META;

/// The method such a message arrives under.
pub(crate) const SDK_MESSAGE: &str = "_claude/sdkMessage";

/// The `_meta` of a `session/new`, `session/load`, or `session/resume` that
/// asks for them.
pub(crate) fn asked_for() -> Meta {
    let wanted = |subtype: &str| json!({ "type": "system", "subtype": subtype });
    let mut meta = Meta::new();
    meta.insert(
        "claudeCode".into(),
        json!({ "emitRawSDKMessages": [wanted("task_started"), wanted("task_notification")] }),
    );
    meta
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_claude/sdkMessage")]
#[serde(rename_all = "camelCase")]
pub(crate) struct SdkMessage {
    pub session_id: String,
    pub message: Value,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
}

impl SdkMessage {
    /// The update it comes to: of the call that began the run it is about —
    /// the launch, or the `SendMessage` that woke a finished subagent, which
    /// is why the subagent's own id (`session`) is said as well. `None` for
    /// what is no subagent's.
    pub fn update(&self) -> Option<SessionUpdate> {
        let said = &self.message;
        let word = |key: &str| said.get(key).and_then(Value::as_str);
        let task = word("task_id")?;
        let mut facts = serde_json::Map::new();
        facts.insert("session".into(), task.into());
        if let Some(run) = word("run_id") {
            facts.insert("run".into(), run.into());
        }
        match word("subtype")? {
            "task_started" => {
                // A shell command or a monitor is a task too.
                if word("task_type") != Some("local_agent") {
                    return None;
                }
                facts.insert("state".into(), "running".into());
                if said.get("is_backgrounded").and_then(Value::as_bool) == Some(true) {
                    facts.insert("background".into(), true.into());
                }
            }
            // Of any task: only a subagent's is a call the chat knows as a
            // launch, so another's changes nothing there.
            "task_notification" => {
                facts.insert("state".into(), "idle".into());
                let ended = match word("status")? {
                    "completed" => "end_turn",
                    "failed" => "error",
                    "stopped" => "cancelled",
                    _ => return None,
                };
                facts.insert("stopReason".into(), ended.into());
                if let Some(summary) = word("summary").filter(|text| !text.trim().is_empty()) {
                    let is_report =
                        said.get("summary_is_report").and_then(Value::as_bool) == Some(true);
                    if ended == "error" {
                        facts.insert("error".into(), summary.into());
                    } else if is_report {
                        facts.insert("lastMessage".into(), summary.into());
                    }
                }
                for (from, to) in [
                    ("duration_ms", "durationMs"),
                    ("total_tokens", "tokens"),
                    ("tool_uses", "toolUses"),
                ] {
                    let count = said.get("usage").and_then(|usage| usage.get(from));
                    if let Some(count) = count.and_then(Value::as_u64) {
                        facts.insert(to.into(), count.into());
                    }
                }
            }
            _ => return None,
        }
        let mut meta = Meta::new();
        meta.insert(SUBAGENT_META.into(), Value::Object(facts));
        let call = word("tool_use_id").unwrap_or(task).to_string();
        Some(SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(call, ToolCallUpdateFields::new()).meta(meta),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As the pinned adapter sent them to a client that asked.
    fn facts(message: Value) -> Option<(String, Value)> {
        let sent = json!({ "sessionId": "s", "message": message });
        let sent: SdkMessage = serde_json::from_value(sent).unwrap();
        let SessionUpdate::ToolCallUpdate(update) = sent.update()? else {
            panic!("an update of a call");
        };
        let meta = update.meta.unwrap();
        Some((update.tool_call_id.to_string(), meta[SUBAGENT_META].clone()))
    }

    #[test]
    fn a_run_of_a_subagent_is_said_on_the_call_that_began_it() {
        let started = json!({ "type": "system", "subtype": "task_started",
            "task_id": "a41", "run_id": "r1", "tool_use_id": "toolu_1",
            "description": "Slow check", "subagent_type": "general-purpose",
            "is_backgrounded": true, "task_type": "local_agent" });
        assert_eq!(
            facts(started),
            Some((
                "toolu_1".into(),
                json!({ "session": "a41", "run": "r1", "state": "running", "background": true })
            ))
        );
        let ended = json!({ "type": "system", "subtype": "task_notification",
            "task_id": "a41", "run_id": "r1", "tool_use_id": "toolu_1",
            "status": "completed", "output_file": "/tmp/x", "summary": "All done.",
            "summary_is_report": true,
            "usage": { "total_tokens": 120, "tool_uses": 1, "duration_ms": 422 } });
        assert_eq!(
            facts(ended),
            Some((
                "toolu_1".into(),
                json!({ "session": "a41", "run": "r1", "state": "idle",
                    "stopReason": "end_turn", "lastMessage": "All done.",
                    "durationMs": 422, "tokens": 120, "toolUses": 1 })
            ))
        );
        let failed = json!({ "type": "system", "subtype": "task_notification",
            "task_id": "a41", "status": "failed", "summary": "It broke." });
        assert_eq!(
            facts(failed),
            Some((
                "a41".into(),
                json!({ "session": "a41", "state": "idle", "stopReason": "error",
                    "error": "It broke." })
            ))
        );
    }

    #[test]
    fn what_is_no_subagents_says_nothing() {
        let shell = json!({ "type": "system", "subtype": "task_started",
            "task_id": "b1", "tool_use_id": "toolu_2", "task_type": "local_bash" });
        assert_eq!(facts(shell), None);
        let other = json!({ "type": "system", "subtype": "task_progress", "task_id": "a41" });
        assert_eq!(facts(other), None);
    }
}
