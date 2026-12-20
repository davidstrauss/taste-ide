//! **What a subagent has done, in sum**: the files it changed and by how
//! much, the commands it ran and how many failed, and what it read,
//! searched, and fetched — the account its page in the Subagents tab
//! (`super::agents_tab`) opens on, so how it is getting on reads at a
//! glance rather than step by step (David, 2026-12-20: "I mostly want to
//! see, at a high level, how the agent is making progress").
//!
//! Counted from its steps as the model keeps them (`Model::child_step`),
//! and from nothing it does not report: Claude Code sends a subagent's tool
//! calls and neither its prose nor a plan of its own. Nothing here touches
//! a widget.

use agent_client_protocol::v1::schema::{ToolCallContent, ToolKind};

use super::model::Step;
use super::{checkout_path, edit_from, is_command_call, mcp_tool_name};

/// What one step did, as the account counts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Did {
    /// Changed files: each one's path in its checkout, and the lines its
    /// diff adds and removes — none yet while the edit runs.
    Edited(Vec<(String, usize, usize)>),
    Ran {
        failed: bool,
    },
    Read,
    Searched,
    Fetched,
    Other,
}

/// What step `step` did. A diff is measured here, so a caller keeps the
/// answer for as long as the step does not change.
pub(super) fn did(step: &Step) -> Did {
    let diffs: Vec<(String, usize, usize)> = step
        .content
        .iter()
        .flatten()
        .filter_map(|item| match item {
            ToolCallContent::Diff(diff) => {
                let edit = edit_from(diff);
                let (added, removed) = crate::chatdoc::edit_counts(&edit);
                Some((checkout_path(&edit.path.to_string_lossy()), added, removed))
            }
            _ => None,
        })
        .collect();
    if !diffs.is_empty() {
        return Did::Edited(diffs);
    }
    let tool = mcp_tool_name(step.key());
    if is_command_call(step.kind, step.key()) {
        return Did::Ran {
            failed: step.tone == "fail",
        };
    }
    // An edit refused or failed changed nothing.
    if step.tone == "fail" {
        return Did::Other;
    }
    match tool.as_deref() {
        Some("ide_edit_file" | "ide_write_file") => {
            let path = step
                .input
                .as_ref()
                .and_then(|input| input.get("path").or_else(|| input.get("file_path")))
                .and_then(serde_json::Value::as_str);
            return match path {
                Some(path) => Did::Edited(vec![(checkout_path(path), 0, 0)]),
                None => Did::Other,
            };
        }
        Some("ide_read_file" | "ide_open_file") => return Did::Read,
        Some(
            "ide_search" | "ide_semantic_search" | "ide_find" | "ide_references" | "ide_list_files",
        ) => return Did::Searched,
        _ => {}
    }
    match step.kind {
        ToolKind::Edit | ToolKind::Delete | ToolKind::Move => match step
            .input
            .as_ref()
            .and_then(|input| input.get("file_path").or_else(|| input.get("path")))
        {
            Some(serde_json::Value::String(path)) => Did::Edited(vec![(checkout_path(path), 0, 0)]),
            _ => Did::Other,
        },
        ToolKind::Read => Did::Read,
        ToolKind::Search => Did::Searched,
        ToolKind::Fetch => Did::Fetched,
        _ => Did::Other,
    }
}

/// One file a subagent changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileWork {
    /// Its path in its checkout.
    pub path: String,
    pub edits: usize,
    /// Lines its edits added and removed, each edit's counted.
    pub added: usize,
    pub removed: usize,
    /// The last step that changed it, which a click opens.
    pub last: String,
}

/// What a subagent has done, in sum.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Work {
    /// The files it changed, in the order it first changed them.
    pub files: Vec<FileWork>,
    pub commands: usize,
    pub failed: usize,
    pub reads: usize,
    pub searches: usize,
    pub fetches: usize,
}

impl Work {
    /// Its steps' account, each as (its call, what it did).
    pub fn of<'a>(steps: impl IntoIterator<Item = (&'a str, &'a Did)>) -> Work {
        let mut work = Work::default();
        for (call, did) in steps {
            match did {
                Did::Edited(files) => {
                    for (path, added, removed) in files {
                        let at = match work.files.iter().position(|file| file.path == *path) {
                            Some(at) => at,
                            None => {
                                work.files.push(FileWork {
                                    path: path.clone(),
                                    edits: 0,
                                    added: 0,
                                    removed: 0,
                                    last: String::new(),
                                });
                                work.files.len() - 1
                            }
                        };
                        let file = &mut work.files[at];
                        file.edits += 1;
                        file.added += added;
                        file.removed += removed;
                        file.last = call.to_string();
                    }
                }
                Did::Ran { failed } => {
                    work.commands += 1;
                    work.failed += usize::from(*failed);
                }
                Did::Read => work.reads += 1,
                Did::Searched => work.searches += 1,
                Did::Fetched => work.fetches += 1,
                Did::Other => {}
            }
        }
        work
    }

    /// Nothing counted.
    pub fn is_empty(&self) -> bool {
        *self == Work::default()
    }

    /// Its one line: "Changed 9 files · ran 34 commands, 3 failed · read 27
    /// files · 5 searches", what it did none of left out.
    pub fn line(&self) -> String {
        let plural =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let mut parts: Vec<String> = Vec::new();
        if !self.files.is_empty() {
            parts.push(format!(
                "changed {}",
                plural(self.files.len(), "file", "files")
            ));
        }
        if self.commands > 0 {
            let mut ran = format!("ran {}", plural(self.commands, "command", "commands"));
            if self.failed > 0 {
                ran.push_str(&format!(", {} failed", self.failed));
            }
            parts.push(ran);
        }
        if self.reads > 0 {
            parts.push(format!("read {}", plural(self.reads, "file", "files")));
        }
        if self.searches > 0 {
            parts.push(plural(self.searches, "search", "searches"));
        }
        if self.fetches > 0 {
            parts.push(format!("fetched {}", plural(self.fetches, "page", "pages")));
        }
        let mut line = parts.join(" · ");
        if let Some(first) = line.get(..1) {
            line = first.to_uppercase() + &line[1..];
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subagents_steps_sum_to_what_it_did_file_by_file() {
        let edit = |path: &str, added, removed| Did::Edited(vec![(path.into(), added, removed)]);
        let steps = [
            ("a", Did::Read),
            ("b", edit("src/window.rs", 12, 3)),
            ("c", Did::Ran { failed: true }),
            ("d", edit("src/travel.rs", 40, 0)),
            ("e", edit("src/window.rs", 2, 2)),
            ("f", Did::Ran { failed: false }),
            ("g", Did::Searched),
            ("h", Did::Other),
        ];
        let work = Work::of(steps.iter().map(|(call, did)| (*call, did)));
        assert_eq!(
            work.files,
            vec![
                FileWork {
                    path: "src/window.rs".into(),
                    edits: 2,
                    added: 14,
                    removed: 5,
                    last: "e".into(),
                },
                FileWork {
                    path: "src/travel.rs".into(),
                    edits: 1,
                    added: 40,
                    removed: 0,
                    last: "d".into(),
                },
            ]
        );
        assert_eq!(
            work.line(),
            "Changed 2 files · ran 2 commands, 1 failed · read 1 file · 1 search"
        );
        assert!(Work::of(std::iter::empty()).is_empty());
    }
}
