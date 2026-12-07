//! What happened while no IDE was attached, for the IDE that comes back
//! (docs/spikes/agent-continuity.md, phase 5).
//!
//! The keeper serves a workspace's agents while no window is open, and
//! what a window would have shown meanwhile — a call it refused because it
//! needed the window, a question it declined because it needed the user, a
//! file written through the IDE's tools, a memory saved — is appended here,
//! numbered, to `queue.jsonl` in the workspace's state. The agents' own
//! conversations are not: those are in each agent host's journal, which
//! the returning chat attaches to.
//!
//! The returning IDE applies what is pending exactly once. Each entry has a
//! number; `queue.applied` holds the highest applied, written whole and
//! renamed into place, so a reader never sees half of it. The log is only
//! appended to, and emptied once everything in it is applied, after which
//! the numbers carry on from the mark. Every change is made under an
//! advisory lock on `queue.lock`, which is what lets a keeper append while
//! another process reads.
//!
//! Nothing here assumes it runs on this machine's host: it is a directory
//! and three files, and the keeper's code that writes them is the same
//! wherever the keeper runs.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One thing the IDE would have shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// A tool call that needed the window or the supervisor, refused
    /// unrun.
    Refused { tool: String },
    /// A request that needed the user, answered once in the user's absence
    /// — a permission declined, a question cancelled — and kept for them.
    Kept {
        request: KeptKind,
        /// What it asked, in the agent's words.
        title: String,
        /// What it was answered.
        answer: String,
        /// The request itself, as the agent sent it — a
        /// `RequestPermissionRequest` or a `CreateElicitationRequest` — for
        /// the returning IDE to ask the user again.
        #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
        asked: serde_json::Value,
    },
    /// The stretch a keeper served this environment while no IDE was
    /// attached, written when it stops serving: from when it began, until
    /// when it stopped, and how many turns ran meanwhile.
    Away {
        /// RFC 3339.
        from: String,
        /// RFC 3339.
        until: String,
        turns: u32,
    },
    /// A file written through the IDE's tools.
    Wrote { path: String },
    /// The project's memory changed (`memory_save`, `memory_delete`).
    Memory { tool: String, name: String },
    /// The agent's process ended under the keeper — not taken over by
    /// another client — and `why`, as its session said. A turn it was
    /// running did not finish, and the returning window says so rather
    /// than leaving the stretch's "1 turn ran" to read as one that did.
    Stopped { why: String },
}

/// What kind of request was kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeptKind {
    Permission,
    Question,
}

/// An entry of the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queued {
    /// Its number, from 1, never reused.
    pub n: u64,
    /// When, RFC 3339.
    pub at: String,
    /// The environment it happened in.
    pub env: String,
    #[serde(flatten)]
    pub event: Event,
}

impl Queued {
    /// The entry as a line a transcript can show.
    pub fn describe(&self) -> String {
        let when = self
            .at
            .get(11..16)
            .map_or(String::new(), |hm| format!("{hm} UTC — "));
        let what = match &self.event {
            Event::Refused { tool } => {
                format!("{tool} was not run: no IDE was attached")
            }
            Event::Kept {
                request: KeptKind::Permission,
                title,
                answer,
                ..
            } => format!(
                "asked permission for “{title}”, and was answered {answer}: no IDE was attached"
            ),
            Event::Kept {
                request: KeptKind::Question,
                title,
                answer,
                ..
            } => format!("asked “{title}”, and was answered {answer}: no IDE was attached"),
            Event::Away { from, until, turns } => format!(
                "no IDE was attached from {} to {} UTC; {turns} turn{} ran",
                from.get(11..16).unwrap_or(from),
                until.get(11..16).unwrap_or(until),
                if *turns == 1 { "" } else { "s" }
            ),
            Event::Wrote { path } => format!("wrote {path}"),
            Event::Memory { tool, name } => format!("{tool}: {name}"),
            Event::Stopped { why } => {
                format!("the agent stopped while no IDE was attached: {why}")
            }
        };
        format!("{when}{what}")
    }
}

/// Which pending entries a window has handed out and which of those have
/// been written to their chat's own record. The queue's mark may only pass
/// a contiguous run of entries written, so one still waiting on its chat is
/// re-offered by a relaunch rather than lost, and nothing is offered twice
/// within a window.
#[derive(Debug, Default)]
pub struct Marks {
    /// Offered, and whether written yet, by number.
    offered: std::collections::BTreeMap<u64, bool>,
    /// The highest number the mark has been taken to.
    mark: u64,
}

impl Marks {
    /// Those of `pending` not offered before, which are now offered.
    pub fn offer(&mut self, pending: Vec<Queued>) -> Vec<Queued> {
        let mut fresh = Vec::new();
        for entry in pending {
            if entry.n > self.mark && !self.offered.contains_key(&entry.n) {
                self.offered.insert(entry.n, false);
                fresh.push(entry);
            }
        }
        fresh
    }

    /// Entry `n` is written. The new mark, if it moved: the highest number
    /// below which every entry offered is written.
    pub fn confirm(&mut self, n: u64) -> Option<u64> {
        *self.offered.get_mut(&n)? = true;
        let before = self.mark;
        while let Some(entry) = self.offered.first_entry() {
            if !*entry.get() {
                break;
            }
            self.mark = *entry.key();
            entry.remove();
        }
        (self.mark > before).then_some(self.mark)
    }
}

/// A workspace's queue.
#[derive(Debug, Clone)]
pub struct Queue {
    dir: PathBuf,
}

impl Queue {
    /// The queue of the workspace at `root`, in its state directory.
    pub fn for_workspace(root: &Path) -> Self {
        Self::at(taste_core::state::workspace_state_dir(root))
    }

    /// The queue kept in `dir`.
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn log(&self) -> PathBuf {
        self.dir.join("queue.jsonl")
    }

    fn mark(&self) -> PathBuf {
        self.dir.join("queue.applied")
    }

    /// The lock every change is made under, held until it is dropped.
    fn lock(&self) -> std::io::Result<File> {
        std::fs::create_dir_all(&self.dir)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join("queue.lock"))?;
        file.lock()?;
        Ok(file)
    }

    /// The highest number applied.
    pub fn applied(&self) -> u64 {
        std::fs::read_to_string(self.mark())
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Every entry in the log, in order. A line that does not read — the
    /// half of one a crash cut off — is skipped.
    fn entries(&self) -> Vec<Queued> {
        let Ok(file) = File::open(self.log()) else {
            return Vec::new();
        };
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str(&line).ok())
            .collect()
    }

    /// Append `event`, in `env`: its number.
    pub fn append(&self, env: &str, event: Event) -> std::io::Result<u64> {
        let _held = self.lock()?;
        let last = self.entries().last().map_or(0, |e| e.n);
        let n = last.max(self.applied()) + 1;
        let entry = Queued {
            n,
            at: taste_core::state::now_rfc3339(),
            env: env.to_string(),
            event,
        };
        let mut line = serde_json::to_string(&entry).map_err(std::io::Error::other)?;
        line.push('\n');
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log())?;
        log.write_all(line.as_bytes())?;
        log.sync_data()?;
        Ok(n)
    }

    /// What is not applied yet, in order.
    pub fn pending(&self) -> std::io::Result<Vec<Queued>> {
        let _held = self.lock()?;
        let applied = self.applied();
        Ok(self
            .entries()
            .into_iter()
            .filter(|e| e.n > applied)
            .collect())
    }

    /// Record everything up to `n` as applied: the mark is written whole
    /// and renamed into place, and once nothing in the log is left above
    /// it the log is emptied. A mark never goes back.
    pub fn mark_applied(&self, n: u64) -> std::io::Result<()> {
        let _held = self.lock()?;
        if n <= self.applied() {
            return Ok(());
        }
        let part = self.dir.join("queue.applied.part");
        {
            let mut file = File::create(&part)?;
            write!(file, "{n}")?;
            file.sync_all()?;
        }
        std::fs::rename(&part, self.mark())?;
        if self.entries().last().is_none_or(|e| e.n <= n) {
            File::create(self.log())?;
        }
        Ok(())
    }

    /// Apply what is pending, each entry once: `apply` is called on it and
    /// then the mark is advanced past it, so an entry applied is never
    /// handed out again, and one a crash cut off before its mark is the
    /// next drain's first. How many were applied.
    pub fn drain(&self, mut apply: impl FnMut(&Queued)) -> std::io::Result<usize> {
        let pending = self.pending()?;
        for entry in &pending {
            apply(entry);
            self.mark_applied(entry.n)?;
        }
        Ok(pending.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(tool: &str) -> Event {
        Event::Refused { tool: tool.into() }
    }

    /// Entries are numbered from 1 in the order they came, and a drain
    /// hands each out once: a second drain has nothing, and the log is
    /// emptied while the numbers carry on.
    #[test]
    fn each_entry_is_applied_once_and_the_numbers_carry_on() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::at(dir.path());
        assert_eq!(queue.append("e1", refused("ide_open_files")).unwrap(), 1);
        assert_eq!(
            queue
                .append(
                    "e2",
                    Event::Kept {
                        request: KeptKind::Permission,
                        title: "rm -rf build".into(),
                        answer: "declined once".into(),
                        asked: serde_json::Value::Null,
                    },
                )
                .unwrap(),
            2
        );
        let mut seen = Vec::new();
        assert_eq!(queue.drain(|e| seen.push(e.clone())).unwrap(), 2);
        assert_eq!(seen.iter().map(|e| e.n).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(seen[1].env, "e2");
        assert_eq!(queue.drain(|_| panic!("applied twice")).unwrap(), 0);
        assert_eq!(queue.applied(), 2);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("queue.jsonl")).unwrap(),
            "",
            "emptied once applied"
        );
        assert_eq!(queue.append("e1", refused("git_fetch")).unwrap(), 3);
        assert_eq!(queue.pending().unwrap()[0].n, 3);
    }

    /// Entries confirmed out of order move the mark only past the
    /// contiguous run, and a relaunch is offered the rest.
    #[test]
    fn the_mark_passes_only_a_contiguous_run_of_written_entries() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::at(dir.path());
        for tool in ["a", "b", "c", "d"] {
            queue.append("e", refused(tool)).unwrap();
        }
        let mut marks = Marks::default();
        let offered = marks.offer(queue.pending().unwrap());
        assert_eq!(offered.len(), 4);
        assert!(
            marks.offer(queue.pending().unwrap()).is_empty(),
            "never offered twice in a window"
        );
        // 3 and 2 written, 1 not: the mark stays.
        assert_eq!(marks.confirm(3), None);
        assert_eq!(marks.confirm(2), None);
        assert_eq!(marks.confirm(1), Some(3));
        queue.mark_applied(3).unwrap();
        // The window quits with 4 unwritten.
        drop(marks);
        let mut relaunched = Marks::default();
        let again = relaunched.offer(queue.pending().unwrap());
        assert_eq!(again.iter().map(|e| e.n).collect::<Vec<_>>(), vec![4]);
        assert_eq!(relaunched.confirm(4), Some(4));
        assert_eq!(relaunched.confirm(4), None, "confirmed once");
        queue.mark_applied(4).unwrap();
        assert!(queue.pending().unwrap().is_empty());
    }

    /// A drain cut off partway leaves the mark at the last entry applied:
    /// the next one starts after it.
    #[test]
    fn a_drain_cut_off_resumes_after_the_last_applied() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::at(dir.path());
        for tool in ["a", "b", "c"] {
            queue.append("e", refused(tool)).unwrap();
        }
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            queue
                .drain(|e| {
                    if e.n == 2 {
                        panic!("the IDE went");
                    }
                })
                .unwrap();
        }));
        assert!(cut.is_err());
        assert_eq!(queue.applied(), 1);
        let mut rest = Vec::new();
        queue.drain(|e| rest.push(e.n)).unwrap();
        assert_eq!(rest, [2, 3]);
    }

    /// A line half written is skipped rather than ending the read, and a
    /// mark never goes back.
    #[test]
    fn a_torn_line_is_skipped_and_the_mark_only_advances() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::at(dir.path());
        queue.append("e", refused("a")).unwrap();
        let mut log = OpenOptions::new()
            .append(true)
            .open(dir.path().join("queue.jsonl"))
            .unwrap();
        log.write_all(b"{\"n\":2,\"at\":\"x\",\"en").unwrap();
        log.write_all(b"\n").unwrap();
        queue.append("e", refused("c")).unwrap();
        let pending = queue.pending().unwrap();
        assert_eq!(pending.iter().map(|e| e.n).collect::<Vec<_>>(), [1, 2]);
        queue.mark_applied(2).unwrap();
        queue.mark_applied(1).unwrap();
        assert_eq!(queue.applied(), 2);
    }

    /// Appends from many threads at once are each kept, each with a
    /// number of its own.
    #[test]
    fn concurrent_appends_get_numbers_of_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::at(dir.path());
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let queue = queue.clone();
                std::thread::spawn(move || {
                    (0..10)
                        .map(|j| queue.append("e", refused(&format!("t{i}-{j}"))).unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut numbers: Vec<u64> = threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect();
        numbers.sort_unstable();
        assert_eq!(numbers, (1..=80).collect::<Vec<_>>());
    }

    /// What a transcript is shown: the time, and what happened, saying
    /// only that no IDE was attached.
    #[test]
    fn an_entry_reads_as_a_line() {
        let entry = Queued {
            n: 1,
            at: "2026-12-02T14:05:09Z".into(),
            env: "e".into(),
            event: Event::Kept {
                request: KeptKind::Question,
                title: "Which parser?".into(),
                answer: "cancel".into(),
                asked: serde_json::json!({"message": "Which parser?"}),
            },
        };
        assert_eq!(
            entry.describe(),
            "14:05 UTC — asked “Which parser?”, and was answered cancel: no IDE was attached"
        );
        let line = serde_json::to_string(&entry).unwrap();
        assert!(line.contains(r#""kind":"kept""#), "{line}");
        assert!(line.contains(r#""request":"question""#), "{line}");
        let back: Queued = serde_json::from_str(&line).unwrap();
        assert_eq!(back, entry, "the question asked comes back with it");
        // An entry from before the request was kept reads as asking nothing.
        let old: Queued = serde_json::from_str(
            r#"{"n":1,"at":"2026-12-02T14:05:09Z","env":"e","kind":"kept","request":"permission","title":"rm","answer":"no"}"#,
        )
        .unwrap();
        assert!(matches!(
            old.event,
            Event::Kept {
                asked: serde_json::Value::Null,
                ..
            }
        ));
        let away = Queued {
            n: 2,
            at: "2026-12-02T16:40:00Z".into(),
            env: "e".into(),
            event: Event::Away {
                from: "2026-12-02T14:02:00Z".into(),
                until: "2026-12-02T16:40:00Z".into(),
                turns: 3,
            },
        };
        assert_eq!(
            away.describe(),
            "16:40 UTC — no IDE was attached from 14:02 to 16:40 UTC; 3 turns ran"
        );
    }
}
