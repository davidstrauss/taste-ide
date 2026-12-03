//! Which of an agent's permission requests are settled without asking
//! anyone, and how — read the same way by the chat pane, which asks the
//! user the rest, and by the keeper, which holds the rest for a while and
//! then declines them once (docs/spikes/agent-continuity.md, phase 5). One
//! reading, so a request the window would have answered by itself is
//! answered the same way while no window is open.

use agent_client_protocol::schema::v1::{PermissionOption, RequestPermissionRequest, ToolKind};
use taste_core::{StandingAnswer, StandingAnswers};

/// Why a request was answered without asking anyone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    /// The tool reads where the agent runs, which is never refused
    /// (`taste_mcp::never_refused`).
    NeverRefused { tool: String },
    /// The tool's whole effect is in the VM and is reported when it ends
    /// (`taste_mcp::asks_nobody`).
    AsksNobody { tool: String },
    /// The project's standing answer for the tool.
    Standing {
        tool: String,
        answer: StandingAnswer,
    },
    /// An edit through the IDE's tools, in a mode where edits run
    /// without asking.
    EditUnasked,
    /// The chat's auto-approve is on.
    AutoApprove,
}

impl Settled {
    /// Whether the answer is yes.
    pub fn allows(&self) -> bool {
        !matches!(
            self,
            Self::Standing {
                answer: StandingAnswer::Deny,
                ..
            }
        )
    }
}

/// How `request` is answered without asking anyone, and with which of its
/// options — or `None`, when it needs a person. In order: a read of where
/// the agent runs, a tool that asks nobody, the project's standing answer
/// (a specific instruction, so ahead of the blanket ones below, and a
/// standing yes to a tool that runs code never honoured however it got
/// into the file), an edit in a mode that runs edits unasked, and
/// auto-approve. Each needs an option to say it with; a request offering
/// none needs a person.
pub fn settle<'a>(
    request: &'a RequestPermissionRequest,
    standing: &StandingAnswers,
    edits_unasked: bool,
    auto_approve: bool,
) -> Option<(Settled, &'a PermissionOption)> {
    let allow = || taste_acp::session::allow_option(&request.options);
    let tool = standing_tool(request);
    if let Some(tool) = tool.as_ref() {
        if taste_mcp::never_refused(tool) {
            if let Some(option) = allow() {
                return Some((Settled::NeverRefused { tool: tool.clone() }, option));
            }
        }
        if taste_mcp::asks_nobody(tool) {
            if let Some(option) = allow() {
                return Some((Settled::AsksNobody { tool: tool.clone() }, option));
            }
        }
        if let Some(answer) = standing.answer(tool) {
            if answer == StandingAnswer::Allow && !taste_mcp::may_stand(tool) {
                tracing::warn!(
                    "the workspace state names a standing allow for {tool}, which runs code \
                     — asking instead"
                );
            } else {
                let option = match answer {
                    StandingAnswer::Allow => allow(),
                    StandingAnswer::Deny => taste_acp::session::reject_option(&request.options),
                };
                if let Some(option) = option {
                    return Some((
                        Settled::Standing {
                            tool: tool.clone(),
                            answer,
                        },
                        option,
                    ));
                }
            }
        }
    }
    let edit = request
        .tool_call
        .fields
        .title
        .as_deref()
        .is_some_and(is_ide_edit_title);
    if edit && edits_unasked {
        if let Some(option) = allow() {
            return Some((Settled::EditUnasked, option));
        }
    }
    if auto_approve {
        if let Some(option) = allow() {
            return Some((Settled::AutoApprove, option));
        }
    }
    None
}

/// The IDE tool a permission request is about, when it is one of ours —
/// the only requests a project's standing answer can be about. The
/// project-wide "don't ask again" is the IDE's judgement for this server's
/// tools alone; the IDE has no business ruling on another server's. An
/// agent's own built-in tools do not qualify either, and that is not an
/// oversight: a `Bash` call's title is the command, not a tool identity,
/// so the only stable key it offers is the whole command line — which is
/// the agent's own grain to keep, and it does keep it.
///
/// [`mcp_tool_name`] does the reading, in whichever dress the adapter gave
/// the call, because a second parser for the same thing is how the first
/// one drifts.
///
/// A call the adapter typed `Execute` is its shell, whatever its title
/// says: a bare title is read as a tool name, so a command that happened
/// to be called `devcontainer_reload` would otherwise take that tool's
/// standing answer, or pass as one that asks nobody (review, 2026-09-23).
pub fn standing_tool(request: &RequestPermissionRequest) -> Option<String> {
    if request.tool_call.fields.kind == Some(ToolKind::Execute) {
        return None;
    }
    mcp_tool_name(&request_key(request)?).filter(|name| taste_mcp::is_ide_tool(name))
}

/// What a permission question's call is told apart by (`call_key`): the
/// name it carries — or the one the chat filled in from the call's step —
/// before its title.
pub fn request_key(request: &RequestPermissionRequest) -> Option<String> {
    let fields = &request.tool_call.fields;
    let title = fields.title.as_deref().unwrap_or_default();
    Some(call_key(fields.name.as_deref(), title))
        .filter(|key| !key.is_empty())
        .map(str::to_string)
}

/// What a call is told apart by: its programmatic name when the agent sent
/// one, its title when it did not.
///
/// ACP made a tool call's `name` stable on 2026-09-17, beside the title
/// that is for people. A title is whatever the adapter chose to say — the
/// IDE rewrites an edit's to "Edit <file>" itself — and a shell command
/// may be titled anything at all, so a title that reads as one of the
/// IDE's tools is a guess. A name is what the agent called: Claude Code's
/// `mcp__taste-ide__chat_send` for ours, `Bash` or `Read` for its own,
/// which no tool of ours is. Every reader of a call's identity
/// ([`mcp_tool_name`] and what is built on it) takes this rather than the
/// title, so an agent that names its calls is read by name throughout, and
/// one that does not is read as before.
pub fn call_key<'a>(name: Option<&'a str>, title: &'a str) -> &'a str {
    name.filter(|name| !name.trim().is_empty()).unwrap_or(title)
}

/// The IDE tool this title IS, if it is one — in whichever dress the agent
/// gives an MCP call: Claude Code's `mcp__taste-ide__chat_send`,
/// Copilot's `taste-ide-chat_send`, a bare `chat_send`, Gemini's
/// `chat_send (taste-ide MCP Server)`.
///
/// "Is", not "mentions": a grep titled "Searching for
/// 'issue_create|mcp-bridge'" wore the Filed glyph and headlined itself
/// "Filing ·" (David, 2026-09-07).
pub fn mcp_tool_name(title: &str) -> Option<String> {
    let lowered = title.trim().to_ascii_lowercase();
    let (rest, prefixed) = [
        "mcp__taste-ide__",
        "taste-ide__",
        "taste-ide-",
        "taste-ide:",
    ]
    .iter()
    .find_map(|prefix| lowered.strip_prefix(prefix))
    .map_or((lowered.as_str(), false), |rest| (rest, true));
    let name_len = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let (name, tail) = rest.split_at(name_len);
    // Nothing may follow the identifier unless the prefix already said
    // whose tool it is, or the tail is a parenthetical naming the server.
    let tail = tail.trim_start();
    if !tail.is_empty() && !prefixed && !(tail.starts_with('(') && tail.contains("taste")) {
        return None;
    }
    (!name.is_empty()).then(|| name.to_string())
}

/// Whether a call's title is one of the IDE's edit tools.
pub fn is_ide_edit_title(title: &str) -> bool {
    mcp_tool_name(title).is_some_and(|tool| tool == "ide_edit_file" || tool == "ide_write_file")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::v1::{
        PermissionOptionKind, ToolCallUpdate, ToolCallUpdateFields,
    };

    fn request(title: &str, kind: Option<ToolKind>) -> RequestPermissionRequest {
        let mut fields = ToolCallUpdateFields::new();
        fields.title = Some(title.into());
        fields.kind = kind;
        RequestPermissionRequest::new(
            "s",
            ToolCallUpdate::new("t1", fields),
            vec![
                PermissionOption::new("allow", "Allow", PermissionOptionKind::AllowOnce),
                PermissionOption::new("reject", "Reject", PermissionOptionKind::RejectOnce),
            ],
        )
    }

    fn book() -> (tempfile::TempDir, StandingAnswers) {
        let dir = tempfile::tempdir().unwrap();
        let book = StandingAnswers::with_base_for_tests(dir.path(), dir.path());
        (dir, book)
    }

    /// The order the window answers in, and the keeper the same: a read of
    /// where the agent runs is never refused, not even by a standing no;
    /// a standing answer outranks auto-approve in the direction that
    /// counts; a shell call never takes an IDE tool's answer; and anything
    /// else needs a person.
    #[test]
    fn what_is_settled_without_asking() {
        let (_dir, book) = book();
        let tool = |title| request(title, None);
        let read = tool("mcp__taste-ide__ide_read_file");
        book.remember("ide_read_file", StandingAnswer::Deny);
        let (why, option) = settle(&read, &book, false, false).unwrap();
        assert!(matches!(why, Settled::NeverRefused { .. }));
        assert_eq!(option.option_id.to_string(), "allow");
        let keep = tool("mcp__taste-ide__keep_awake");
        assert!(matches!(
            settle(&keep, &book, false, false),
            Some((Settled::AsksNobody { .. }, _))
        ));

        let memory = tool("mcp__taste-ide__memory_save");
        book.remember("memory_save", StandingAnswer::Deny);
        let (why, option) = settle(&memory, &book, false, true).unwrap();
        assert!(!why.allows(), "a standing no beats auto-approve: {why:?}");
        assert_eq!(option.option_id.to_string(), "reject");

        let shell = request("memory_save", Some(ToolKind::Execute));
        assert_eq!(settle(&shell, &book, false, false), None);
        assert!(matches!(
            settle(&shell, &book, false, true),
            Some((Settled::AutoApprove, _))
        ));

        let edit = tool("mcp__taste-ide__ide_edit_file");
        assert_eq!(settle(&edit, &book, false, false), None);
        assert!(matches!(
            settle(&edit, &book, true, false),
            Some((Settled::EditUnasked, _))
        ));
        assert_eq!(settle(&tool("rm -rf build"), &book, false, false), None);
    }

    /// The tool a call IS, in each adapter's dress — and nothing that only
    /// mentions one.
    #[test]
    fn a_tool_is_read_in_every_dress() {
        for title in [
            "mcp__taste-ide__chat_send",
            "taste-ide-chat_send",
            "chat_send",
            "chat_send (taste-ide MCP Server)",
        ] {
            assert_eq!(
                mcp_tool_name(title).as_deref(),
                Some("chat_send"),
                "{title}"
            );
        }
        assert_eq!(
            mcp_tool_name("Searching for 'issue_create|mcp-bridge'"),
            None
        );
        assert_eq!(call_key(Some(" "), "t"), "t");
        assert_eq!(call_key(Some("n"), "t"), "n");
    }
}
