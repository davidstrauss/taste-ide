//! What an agent reads of a command's output, narrowed by typed fields the
//! IDE applies (David, 2026-12-06).
//!
//! Agents piped a command through the lines they wanted to read —
//! `cargo build … 2>&1 | grep -E "^(error|warning)" -A12 | head -80; echo
//! BUILD-DONE` — and that pipe cost twice: the user's Tasks tab showed only
//! what was left (`BUILD-DONE`), and the run's exit code was the last
//! stage's, so a broken build read as done. So the command runs whole, the
//! user sees all of it, and what the agent reads is narrowed here instead:
//! `match` (a regex), `context` (lines around each match), and `head` and
//! `tail` (line caps), on the read rather than at launch, so the same run
//! can be read again another way. The answer says how many lines there
//! were, beside the command's real exit code.
//!
//! The pattern is the agent's, and runs in the IDE: the `regex` crate
//! matches in time linear in the text whatever the pattern, and its
//! compiled size is capped, so no pattern can stall the server.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

/// Lines of context around a match, at most.
const MAX_CONTEXT: u64 = 50;

/// A cap's largest value.
const MAX_LINES: u64 = 10_000;

/// The pattern's compiled size, at most.
const REGEX_SIZE: usize = 1 << 20;

/// The fields, as an agent gave them. Empty is no filter.
#[derive(Debug, Default)]
pub struct ReadFilter {
    matching: Option<regex::Regex>,
    context: usize,
    head: Option<usize>,
    tail: Option<usize>,
}

/// What a filter left of some output.
#[derive(Debug, PartialEq)]
pub struct Read {
    pub lines: Vec<String>,
    /// How many lines there were before the filter.
    pub total: usize,
    /// How many matched `match`, when one was given.
    pub matched: Option<usize>,
}

/// The line that stands where lines were left out between two that were
/// kept, as grep marks it.
pub const GAP: &str = "--";

impl ReadFilter {
    /// The filter `args` asks for: `match`, `context`, `head`, and `tail`
    /// (with `tail_default` when none is given, as `task_output`'s `lines`
    /// was). A pattern that does not compile is refused with why.
    pub fn from_args(args: &Value, tail_default: Option<usize>) -> Result<Self> {
        let cap = |key: &str| -> Result<Option<usize>> {
            match args.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => {
                    let n = v
                        .as_u64()
                        .with_context(|| format!("`{key}` is a number of lines"))?;
                    Ok(Some(n.clamp(1, MAX_LINES) as usize))
                }
            }
        };
        let matching = match args.get("match") {
            None | Some(Value::Null) => None,
            Some(Value::String(pattern)) if pattern.is_empty() => None,
            Some(Value::String(pattern)) => Some(
                regex::RegexBuilder::new(pattern)
                    .size_limit(REGEX_SIZE)
                    .build()
                    .map_err(|e| anyhow::anyhow!("`match` is not a regex this reads: {e}"))?,
            ),
            Some(_) => bail!("`match` is a regex, as a string (e.g. \"^(error|warning)\")"),
        };
        let context = match args.get("context") {
            None | Some(Value::Null) => 0,
            Some(v) => v
                .as_u64()
                .context("`context` is a number of lines")?
                .min(MAX_CONTEXT) as usize,
        };
        let head = cap("head")?;
        let tail = cap("tail")?.or(if head.is_none() { tail_default } else { None });
        Ok(Self {
            matching,
            context,
            head,
            tail,
        })
    }

    /// The last `n` lines, and nothing else: a report's own default.
    pub fn last(n: usize) -> Self {
        Self {
            tail: Some(n),
            ..Self::default()
        }
    }

    /// Whether it leaves every line as it is.
    pub fn is_empty(&self) -> bool {
        self.matching.is_none() && self.head.is_none() && self.tail.is_none()
    }

    /// Whether the agent asked for any of it (a default tail is not asking).
    pub fn asked(args: &Value) -> bool {
        ["match", "context", "head", "tail"]
            .iter()
            .any(|key| args.get(*key).is_some_and(|v| !v.is_null()))
    }

    /// `lines` as the filter leaves them: the matches with their context
    /// first, a gap marked between runs that are not adjacent, then the
    /// first `head` and the last `tail` of what is left (both: the first,
    /// a gap, and the last).
    pub fn apply<S: AsRef<str>>(&self, lines: &[S]) -> Read {
        let total = lines.len();
        let mut matched = None;
        // Indexes kept, in order; `None` marks a gap.
        let mut kept: Vec<Option<usize>> = match &self.matching {
            None => (0..total).map(Some).collect(),
            Some(pattern) => {
                let hits: Vec<usize> = (0..total)
                    .filter(|&i| pattern.is_match(lines[i].as_ref()))
                    .collect();
                matched = Some(hits.len());
                let mut out = Vec::new();
                let mut last: Option<usize> = None;
                for hit in hits {
                    let from = hit.saturating_sub(self.context);
                    let to = (hit + self.context).min(total.saturating_sub(1));
                    let start = match last {
                        Some(l) if from <= l + 1 => l + 1,
                        Some(_) => {
                            out.push(None);
                            from
                        }
                        None => from,
                    };
                    for i in start..=to {
                        out.push(Some(i));
                    }
                    last = Some(to.max(last.unwrap_or(0)));
                }
                out
            }
        };
        kept = match (self.head, self.tail) {
            (Some(head), Some(tail)) if kept.len() > head + tail => {
                let mut out: Vec<Option<usize>> = kept[..head].to_vec();
                out.push(None);
                out.extend_from_slice(&kept[kept.len() - tail..]);
                out
            }
            (Some(head), None) => kept.into_iter().take(head).collect(),
            (None, Some(tail)) => {
                let skip = kept.len().saturating_sub(tail);
                kept.into_iter().skip(skip).collect()
            }
            _ => kept,
        };
        // No gap at either end, and never two together.
        let mut out: Vec<String> = Vec::with_capacity(kept.len());
        for item in kept {
            match item {
                Some(i) => out.push(lines[i].as_ref().to_string()),
                None if out.last().is_some_and(|l| l != GAP) => out.push(GAP.to_string()),
                None => {}
            }
        }
        while out.last().is_some_and(|l| l == GAP) {
            out.pop();
        }
        Read {
            lines: out,
            total,
            matched,
        }
    }

    /// `text` as the filter leaves it, a line at a time.
    pub fn apply_text(&self, text: &str) -> Read {
        let lines: Vec<&str> = text.lines().collect();
        self.apply(&lines)
    }
}

impl Read {
    /// The lines as one text, as a command's output field carries it.
    pub fn text(&self) -> String {
        let mut text = self.lines.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        text
    }

    /// What the answer says of the filter: how many lines there were, and
    /// how many matched.
    pub fn counts(&self) -> Value {
        let mut out = json!({ "lines": self.total, "shown": self.lines.iter().filter(|l| *l != GAP).count() });
        if let Some(matched) = self.matched {
            out["matched"] = json!(matched);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(n: usize) -> Vec<String> {
        (1..=n).map(|i| format!("line {i}")).collect()
    }

    fn filter(args: Value) -> ReadFilter {
        ReadFilter::from_args(&args, None).unwrap()
    }

    #[test]
    fn no_fields_keep_everything() {
        let read = filter(json!({})).apply(&lines(3));
        assert_eq!(read.lines, lines(3));
        assert_eq!(read.total, 3);
        assert_eq!(read.matched, None);
        assert!(!ReadFilter::asked(&json!({"command": "x"})));
        assert!(ReadFilter::asked(&json!({"tail": 5})));
    }

    /// A match keeps its lines and their context, merges runs that touch,
    /// and marks a gap between runs that do not, as grep -C does.
    #[test]
    fn a_match_keeps_its_context_and_marks_the_gaps() {
        let text = [
            "compiling a",
            "warning: unused",
            "  --> a.rs:1",
            "compiling b",
            "compiling c",
            "compiling d",
            "error: mismatched",
            "  --> d.rs:9",
            "finished",
        ];
        let read = filter(json!({"match": "^(error|warning)", "context": 1})).apply(&text);
        assert_eq!(
            read.lines,
            [
                "compiling a",
                "warning: unused",
                "  --> a.rs:1",
                GAP,
                "compiling d",
                "error: mismatched",
                "  --> d.rs:9",
            ]
        );
        assert_eq!(read.matched, Some(2));
        assert_eq!(read.total, 9);
        let touching = filter(json!({"match": "compiling (b|d)", "context": 1})).apply(&text);
        assert_eq!(
            touching.lines,
            [
                "  --> a.rs:1",
                "compiling b",
                "compiling c",
                "compiling d",
                "error: mismatched"
            ]
        );
    }

    /// The caps apply after the match: the first `head`, the last `tail`,
    /// and both together the first, a gap, and the last.
    #[test]
    fn head_and_tail_cap_what_is_left() {
        assert_eq!(
            filter(json!({"head": 2})).apply(&lines(5)).lines,
            ["line 1", "line 2"]
        );
        assert_eq!(
            filter(json!({"tail": 2})).apply(&lines(5)).lines,
            ["line 4", "line 5"]
        );
        assert_eq!(
            filter(json!({"head": 1, "tail": 1})).apply(&lines(5)).lines,
            ["line 1", GAP, "line 5"]
        );
        assert_eq!(
            filter(json!({"head": 3, "tail": 3})).apply(&lines(5)).lines,
            lines(5)
        );
        assert_eq!(
            filter(json!({"match": "[24]", "tail": 1}))
                .apply(&lines(5))
                .lines,
            ["line 4"]
        );
    }

    /// A default tail stands in for none given, and goes when head is.
    #[test]
    fn a_default_tail_is_only_a_default() {
        let read = ReadFilter::from_args(&json!({}), Some(2))
            .unwrap()
            .apply(&lines(5));
        assert_eq!(read.lines, ["line 4", "line 5"]);
        let read = ReadFilter::from_args(&json!({"head": 1}), Some(2))
            .unwrap()
            .apply(&lines(5));
        assert_eq!(read.lines, ["line 1"]);
    }

    #[test]
    fn a_bad_pattern_is_refused_with_why() {
        let err = ReadFilter::from_args(&json!({"match": "(unclosed"}), None).unwrap_err();
        assert!(err.to_string().contains("not a regex"), "{err}");
        assert!(ReadFilter::from_args(&json!({"match": 3}), None).is_err());
        assert!(ReadFilter::from_args(&json!({"tail": "x"}), None).is_err());
    }

    #[test]
    fn text_is_read_a_line_at_a_time_and_counted() {
        let read = filter(json!({"match": "b"})).apply_text("a\nb\nc\n");
        assert_eq!(read.text(), "b\n");
        assert_eq!(read.counts(), json!({"lines": 3, "shown": 1, "matched": 1}));
    }
}
