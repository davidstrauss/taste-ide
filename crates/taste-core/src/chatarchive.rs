//! Conversations stashed on the user's own machine, and nowhere else.
//!
//! A chat is the one artifact this IDE keeps that is **deliberately not in
//! the restorable archive**. Everything else an environment produces
//! becomes refs — the working copy, the backlog, review verdicts — because
//! refs travel, which is what makes a workspace restorable on another
//! machine or another provisioner (docs/ENVIRONMENTS.md → "Isolation").
//! Conversations do not get that treatment, for two reasons the user gave
//! together (David, 2026-09-17):
//!
//! > I'm concerned about conversations getting pushed to GitHub, and I care
//! > less about them than other artifacts. I want the IDE to back them up
//! > to state the IDE keeps on my machine — but not store in the restorable
//! > archive itself.
//!
//! Both halves matter. A transcript is the likeliest place in the whole
//! system for a pasted secret to be sitting, and a ref is a thing that gets
//! mirrored and can be pushed; keeping conversations out of refs means they
//! cannot leave the machine by accident. And they are worth less than the
//! code, so paying for their durability with that risk would be a bad
//! trade.
//!
//! So the archive is host-side state, under the workspace's own state
//! directory ([`crate::state::workspace_state_dir`]) — which the backup
//! excludes wholesale, because that is also where credentials live.
//!
//! **What restore does:** look for a stash for the environment being
//! restored; replay it if it is there, and start the chat fresh if it is
//! not. There is no error case. A conversation is a nicety that survives
//! when the machine that heard it is still around, and a workspace restored
//! onto a new laptop starts talking again rather than failing to.
//!
//! **What is stored** is the ACP `SessionUpdate` stream verbatim, one JSON
//! object per line, as it arrived. That is the documented interface — the
//! wire type, `Serialize` and all — rather than the adapter's own history
//! directory, whose layout is private, undocumented, and different for
//! every agent. This module does not interpret the payload: it owns an
//! envelope with a timestamp in it, and the caller owns what the envelope
//! carries.
//!
//! **A session's history is marked where it begins** ([`ChatArchive::mark_session`]):
//! a record whose payload is `{"tasteSession": "<id>"}` instead of an
//! update, which no older reader takes for one. The records after the last
//! marker for a session are that session's whole conversation — the user's
//! messages included, which the stash once lacked because they never
//! arrive as live updates — so a chat can reconnect with `session/resume`,
//! which sends no history, and draw its history from here
//! ([`Loaded::session`]). A stash with no marker for the session, written
//! before markers were, is rewritten whole from the next `session/load`'s
//! replay ([`ChatArchive::replace`]). The marker's id is also kept beside
//! the stash (`<env>.session`), so whether a session can be resumed is a
//! read of a few bytes rather than of the whole conversation
//! ([`ChatArchive::marked_session`]).
//!
//! **An update the agent host numbered keeps its number**
//! ([`ArchivedUpdate::seq`], docs/spikes/agent-continuity.md): a chat that
//! attaches to an agent still running asks for what lies above the highest
//! number it holds ([`ChatArchive::recorded_seq`]), so an update is recorded
//! once, however often the IDE went away while the agent worked on.
//!
//! **Retention is seven days** ([`RETENTION`]), swept by mtime. "Delete old
//! chat archives after 7 days" — so an archive restored after a fortnight
//! finds nothing and starts fresh, which is the intended outcome and not a
//! failure.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::environment::EnvironmentId;

/// How long a stashed conversation is kept after its last update.
pub const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The most one environment's stash may hold. What is stashed is what the
/// agent streamed, and an agent decides how much that is; a week of it,
/// unbounded, is this host's disk. Past this the oldest half goes: the
/// replay is of a conversation's end, which is the part worth having.
pub const MAX_STASH_BYTES: u64 = 32 * 1024 * 1024;

/// One update as stashed: an envelope this module owns, around a payload it
/// does not read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArchivedUpdate {
    /// Unix seconds. Not for display — this is for ordering a file two
    /// writers appended to, and for saying how old a conversation is.
    pub at: u64,
    /// The number the agent host gave this update, and the agent process
    /// it numbers in (`crate::agent_host`): what a chat asks to be replayed
    /// from is the highest it holds, plus one, so an update is recorded
    /// once however often its IDE went away. Absent in records written
    /// before the host numbered anything, and for what no host numbers —
    /// the user's messages, the IDE's notes, an agent outside a container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<String>,
    /// The ACP `SessionUpdate` exactly as it arrived.
    pub update: serde_json::Value,
}

/// One record to append: its payload, and its number when the agent host
/// gave it one.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub update: serde_json::Value,
    pub seq: Option<Numbered>,
}

/// A host's number for an update: the agent process's epoch, and the
/// number within it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Numbered {
    pub epoch: String,
    pub seq: u64,
}

impl From<serde_json::Value> for Entry {
    fn from(update: serde_json::Value) -> Self {
        Self { update, seq: None }
    }
}

impl Entry {
    fn archived(self, at: u64) -> ArchivedUpdate {
        let (seq, epoch) = match self.seq {
            Some(numbered) => (Some(numbered.seq), Some(numbered.epoch)),
            None => (None, None),
        };
        ArchivedUpdate {
            at,
            seq,
            epoch,
            update: self.update,
        }
    }
}

/// The key of a session marker's payload.
pub const SESSION_MARKER: &str = "tasteSession";

/// The key of the record a trim leaves where it cut: its value is the
/// `sessionUpdate` of the last update that went, or null. What was cut
/// through is how a restore tells an answer whose start went with the
/// rest — its chunks run on from one that went — from one that began
/// after the cut, and marks the first rather than drawing it as whole.
pub const TRIM_MARKER: &str = "tasteTrimmed";

/// The session a record marks the start of, when it is a marker.
pub fn marker_of(record: &ArchivedUpdate) -> Option<&str> {
    record.update.get(SESSION_MARKER)?.as_str()
}

/// One workspace's stashed conversations, one file per environment.
pub struct ChatArchive {
    dir: PathBuf,
}

impl ChatArchive {
    /// The archive for a workspace, beside its other host-side state.
    pub fn for_workspace(root: &Path) -> Self {
        Self::at(crate::state::workspace_state_dir(root).join("chats"))
    }

    /// An archive at a directory of the caller's choosing. For tests, and
    /// for anything that already knows where state lives.
    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// TASTE_PROBE_CHECK only: an archive under the temporary directory, so
    /// a screenshot run can write a conversation and read it back without
    /// leaving one in the user's state. The same reason `semantic` keeps its
    /// index out of a probe run.
    pub fn for_probe() -> Self {
        Self::at(std::env::temp_dir().join("taste-probe-chats"))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where one environment's conversation is stashed.
    ///
    /// The environment's id is its own file name: `EnvironmentId` is already
    /// constrained to what a container name may contain, so it needs no
    /// escaping here.
    pub fn path_for(&self, env: &EnvironmentId) -> PathBuf {
        self.dir.join(format!("{env}.jsonl"))
    }

    /// Where the id of the session last marked in an environment's stash
    /// is kept.
    fn session_path_for(&self, env: &EnvironmentId) -> PathBuf {
        self.dir.join(format!("{env}.session"))
    }

    /// Where the last number recorded in an environment's stash is kept:
    /// `<epoch> <seq>`.
    fn seq_path_for(&self, env: &EnvironmentId) -> PathBuf {
        self.dir.join(format!("{env}.seq"))
    }

    /// The last number the agent host gave an update this stash holds,
    /// with its agent process — what a chat that attaches again asks to be
    /// replayed from — read from a few bytes beside the stash rather than
    /// from the stash.
    pub fn recorded_seq(&self, env: &EnvironmentId) -> Option<Numbered> {
        if !self.has(env) {
            return None;
        }
        let text = std::fs::read_to_string(self.seq_path_for(env)).ok()?;
        let (epoch, seq) = text.trim().rsplit_once(' ')?;
        Some(Numbered {
            epoch: epoch.to_string(),
            seq: seq.parse().ok()?,
        })
    }

    /// Note the last number among `records`, if any carries one.
    fn note_seq(&self, env: &EnvironmentId, records: &[ArchivedUpdate]) -> Result<()> {
        let last = records
            .iter()
            .rev()
            .find_map(|r| Some((r.epoch.as_deref()?, r.seq?)));
        if let Some((epoch, seq)) = last {
            std::fs::write(self.seq_path_for(env), format!("{epoch} {seq}"))
                .with_context(|| format!("recording {env}'s last numbered update"))?;
        }
        Ok(())
    }

    /// The session whose history the stash holds from its marker on, if
    /// any: what a reconnect may `session/resume` without a replay.
    pub fn marked_session(&self, env: &EnvironmentId) -> Option<String> {
        std::fs::read_to_string(self.session_path_for(env))
            .ok()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            // A marker without the stash it marks is nothing to resume.
            .filter(|_| self.has(env))
    }

    /// Mark where `session`'s history begins: everything appended after
    /// this, until another marker, is that session's conversation.
    pub fn mark_session(&self, env: &EnvironmentId, session: &str) -> Result<()> {
        self.append_all(env, vec![serde_json::json!({ SESSION_MARKER: session })])?;
        std::fs::write(self.session_path_for(env), session)
            .with_context(|| format!("recording {env}'s session"))
    }

    /// Replace the stash with `session`'s whole history, `updates`, oldest
    /// first: what a `session/load` replayed, which is complete where the
    /// live stash was not. Written beside and renamed over.
    pub fn replace<E: Into<Entry>>(
        &self,
        env: &EnvironmentId,
        session: &str,
        updates: impl IntoIterator<Item = E>,
    ) -> Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let at = now_secs();
        let mut text = String::new();
        let marker = Entry::from(serde_json::json!({ SESSION_MARKER: session }));
        let records: Vec<ArchivedUpdate> = std::iter::once(marker)
            .chain(updates.into_iter().map(Into::into))
            .map(|entry| entry.archived(at))
            .collect();
        for record in &records {
            text.push_str(&serde_json::to_string(record).context("serialising a chat update")?);
            text.push('\n');
        }
        self.note_seq(env, &records)?;
        let path = self.path_for(env);
        let staged = path.with_extension("jsonl.replace");
        std::fs::write(&staged, &text).with_context(|| format!("writing {}", staged.display()))?;
        std::fs::rename(&staged, &path).with_context(|| format!("replacing {}", path.display()))?;
        std::fs::write(self.session_path_for(env), session)
            .with_context(|| format!("recording {env}'s session"))?;
        if text.len() as u64 > MAX_STASH_BYTES {
            self.keep_newest(&path, MAX_STASH_BYTES / 2)?;
        }
        Ok(())
    }

    /// Whether this environment has a conversation stashed — the question
    /// restore asks before deciding whether to replay or start fresh.
    pub fn has(&self, env: &EnvironmentId) -> bool {
        self.path_for(env).is_file()
    }

    /// Append one update.
    ///
    /// One line, one `write`, in append mode: two windows writing the same
    /// environment's chat is not a case this design has, and a single
    /// append-mode write of a short line does not interleave in practice
    /// even if it arose. The cost of being wrong is one unparseable line,
    /// which [`ChatArchive::load`] skips.
    pub fn append(&self, env: &EnvironmentId, update: serde_json::Value) -> Result<()> {
        self.append_all(env, vec![update])
    }

    /// Append a whole turn's worth of updates in one write.
    ///
    /// The form callers should reach for. A streaming answer is hundreds of
    /// chunks, and the GTK thread may not do filesystem IO at all, so the
    /// chat pane buffers a turn and writes it here once — which also makes
    /// the write atomic per turn rather than per chunk, so two flushes that
    /// overlap can only reorder turns and never interleave lines.
    pub fn append_all<E: Into<Entry>>(
        &self,
        env: &EnvironmentId,
        updates: impl IntoIterator<Item = E>,
    ) -> Result<()> {
        let at = now_secs();
        let records: Vec<ArchivedUpdate> = updates
            .into_iter()
            .map(|entry| entry.into().archived(at))
            .collect();
        if records.is_empty() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let mut text = String::new();
        for record in &records {
            text.push_str(&serde_json::to_string(record).context("serialising a chat update")?);
            text.push('\n');
        }
        let path = self.path_for(env);
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("appending to {}", path.display()))?;
        drop(file);
        self.note_seq(env, &records)?;
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if size > MAX_STASH_BYTES {
            self.keep_newest(&path, MAX_STASH_BYTES / 2)?;
        }
        Ok(())
    }

    /// Cut a stash down to its newest `keep` bytes, whole lines only,
    /// written beside and renamed over. The launches of the subagents whose
    /// steps stay are kept above the cut ([`launches_of`]).
    fn keep_newest(&self, path: &Path, keep: u64) -> Result<()> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let cut = text.len().saturating_sub(keep as usize);
        // By byte: `cut` may fall inside a character, and the newline after
        // it never does.
        let start = text.as_bytes()[cut..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(text.len(), |i| cut + i + 1);
        // The last marker in what goes is the session what stays begins in:
        // kept at the top, so the session's history is still found, its
        // oldest part gone as a trimmed stash's always is.
        let marker = text[..start].lines().rev().find(|line| {
            serde_json::from_str::<ArchivedUpdate>(line)
                .ok()
                .is_some_and(|record| marker_of(&record).is_some())
        });
        // Where the cut was, and what it cut through: the last record
        // that went, by kind, so a restore can mark what ran on past it.
        let last_gone = text[..start]
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<ArchivedUpdate>(line).ok());
        let trim = ArchivedUpdate {
            at: last_gone.as_ref().map_or_else(now_secs, |record| record.at),
            seq: None,
            epoch: None,
            update: serde_json::json!({
                TRIM_MARKER: last_gone
                    .as_ref()
                    .and_then(|record| record.update.get("sessionUpdate"))
                    .and_then(serde_json::Value::as_str),
            }),
        };
        let trim = serde_json::to_string(&trim).context("serialising a trim's record")?;
        let mut kept = String::new();
        for line in marker
            .into_iter()
            .chain(launches_of(&text[start..], &text[..start]))
            .chain([trim.as_str()])
        {
            kept.push_str(line);
            kept.push('\n');
        }
        kept.push_str(&text[start..]);
        let staged = path.with_extension("jsonl.trim");
        std::fs::write(&staged, kept).with_context(|| format!("writing {}", staged.display()))?;
        std::fs::rename(&staged, path).with_context(|| format!("replacing {}", path.display()))
    }

    /// Cut `env`'s stash down to its newest `keep` bytes as a stash past
    /// its cap is cut: for a probe that poses a trimmed conversation.
    #[doc(hidden)]
    pub fn trim_for_probe(&self, env: &EnvironmentId, keep: u64) -> Result<()> {
        self.keep_newest(&self.path_for(env), keep)
    }

    /// Everything stashed for this environment, oldest first.
    ///
    /// Never an error, and deliberately tolerant: an IDE killed mid-append
    /// leaves a half-written last line, and one bad line must not cost the
    /// conversation above it. Unreadable lines are skipped and counted so
    /// the caller can say so if it wants to.
    pub fn load(&self, env: &EnvironmentId) -> Loaded {
        let Ok(text) = std::fs::read_to_string(self.path_for(env)) else {
            return Loaded::default();
        };
        let mut loaded = Loaded::default();
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<ArchivedUpdate>(line) {
                Ok(record) => loaded.updates.push(record),
                Err(_) => loaded.skipped += 1,
            }
        }
        loaded
    }

    /// Forget one environment's conversation — its environment is gone, or
    /// the user asked.
    pub fn forget(&self, env: &EnvironmentId) -> Result<()> {
        let _ = std::fs::remove_file(self.session_path_for(env));
        let _ = std::fs::remove_file(self.seq_path_for(env));
        let path = self.path_for(env);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            // Already absent is the outcome asked for.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
        }
    }

    /// Delete conversations untouched for longer than [`RETENTION`], and
    /// report how many went.
    ///
    /// By mtime, which is the last append: a file's last write and its last
    /// record's timestamp are the same moment, and mtime does not require
    /// reading a megabyte of transcript to learn it.
    pub fn sweep(&self) -> usize {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        let now = SystemTime::now();
        let mut removed = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            // A file from the future keeps: a clock that moved backwards is
            // not a reason to delete somebody's conversation.
            let Ok(age) = now.duration_since(modified) else {
                continue;
            };
            if age > RETENTION && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

/// What [`ChatArchive::load`] found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loaded {
    pub updates: Vec<ArchivedUpdate>,
    /// Lines that could not be parsed — a crash mid-append leaves one.
    pub skipped: usize,
}

impl Loaded {
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty()
    }

    /// `session`'s history: the records after its last marker, markers of
    /// other sessions excluded — `None` when the stash never marked it.
    pub fn session(&self, session: &str) -> Option<Vec<&ArchivedUpdate>> {
        let start = self
            .updates
            .iter()
            .rposition(|record| marker_of(record) == Some(session))?;
        Some(
            self.updates[start + 1..]
                .iter()
                .take_while(|record| marker_of(record).is_none())
                .collect(),
        )
    }
}

/// The call whose launch a subagent's own call names, in an update.
fn launch_named(update: &serde_json::Value) -> Option<&str> {
    update["_meta"]["claudeCode"]["parentToolUseId"]
        .as_str()
        .filter(|call| !call.is_empty())
}

/// The lines of `gone` that launched the subagents whose steps are in
/// `kept`, oldest first: each launch's call and every update of it, and the
/// launch of whatever launched that. A subagent at work for an hour outlives
/// the records around its launch, and its steps with no launch to belong to
/// are nobody's: a restored chat had eleven hundred of them in the user's
/// own conversation (pet-store, 2026-12-31).
fn launches_of<'a>(kept: &str, gone: &'a str) -> Vec<&'a str> {
    let named = "\"parentToolUseId\"";
    let mut wanted = std::collections::BTreeSet::new();
    for line in kept.lines().filter(|line| line.contains(named)) {
        if let Ok(record) = serde_json::from_str::<ArchivedUpdate>(line) {
            wanted.extend(launch_named(&record.update).map(str::to_string));
        }
    }
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut launches = Vec::new();
    for line in gone.lines().rev() {
        if !wanted.iter().any(|call| line.contains(call.as_str())) {
            continue;
        }
        let Ok(record) = serde_json::from_str::<ArchivedUpdate>(line) else {
            continue;
        };
        let call = record.update["toolCallId"].as_str();
        if call.is_some_and(|call| wanted.contains(call)) {
            wanted.extend(launch_named(&record.update).map(str::to_string));
            launches.push(line);
        }
    }
    launches.reverse();
    launches
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A numbered update keeps its number and its agent process through the
    /// stash, the last of them is a read of a few bytes, and a record
    /// written before numbers were — or one no host numbered — still loads,
    /// with none.
    #[test]
    fn a_numbered_update_is_recorded_with_its_number_and_old_records_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let archive = ChatArchive::at(dir.path().to_path_buf());
        let env = EnvironmentId::primary();
        assert_eq!(archive.recorded_seq(&env), None);
        let numbered = |seq| Entry {
            update: serde_json::json!({ "sessionUpdate": "agent_message_chunk", "n": seq }),
            seq: Some(Numbered {
                epoch: "41-1700000000000-1".into(),
                seq,
            }),
        };
        archive
            .append_all(
                &env,
                vec![
                    Entry::from(serde_json::json!({ "tasteSay": "hello" })),
                    numbered(7),
                    numbered(8),
                ],
            )
            .unwrap();
        // ...and one line as an IDE before numbers wrote it.
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(archive.path_for(&env))
            .unwrap();
        writeln!(file, r#"{{"at":1,"update":{{"sessionUpdate":"plan"}}}}"#).unwrap();
        drop(file);
        let loaded = archive.load(&env);
        assert_eq!(loaded.skipped, 0);
        assert_eq!(loaded.updates.len(), 4);
        assert_eq!(loaded.updates[0].seq, None);
        assert_eq!(loaded.updates[1].seq, Some(7));
        assert_eq!(
            loaded.updates[2].epoch.as_deref(),
            Some("41-1700000000000-1")
        );
        assert_eq!(loaded.updates[3].seq, None);
        assert_eq!(loaded.updates[3].update["sessionUpdate"], "plan");
        assert_eq!(
            archive.recorded_seq(&env),
            Some(Numbered {
                epoch: "41-1700000000000-1".into(),
                seq: 8
            })
        );
        // Nothing numbered in an append leaves the last number as it was.
        archive
            .append_all(&env, vec![serde_json::json!({ "tasteSay": "more" })])
            .unwrap();
        assert_eq!(archive.recorded_seq(&env).unwrap().seq, 8);
        // A replay replacing the stash records its own numbers.
        archive.replace(&env, "s", vec![numbered(3)]).unwrap();
        assert_eq!(archive.recorded_seq(&env).unwrap().seq, 3);
        // The serialised line carries the number only when there is one.
        let text = std::fs::read_to_string(archive.path_for(&env)).unwrap();
        assert!(text.lines().next().unwrap().find("\"seq\"").is_none());
        assert!(text.lines().nth(1).unwrap().contains("\"seq\":3"));
        archive.forget(&env).unwrap();
        assert_eq!(archive.recorded_seq(&env), None);
    }

    /// A session's history is what follows its marker, until another
    /// session's; a replace puts a whole history under one; a trim keeps
    /// the marker the remaining records belong to.
    #[test]
    fn a_session_is_found_by_its_marker_through_replace_and_trim() {
        let dir = tempfile::tempdir().unwrap();
        let archive = ChatArchive::at(dir.path().to_path_buf());
        let env = EnvironmentId::primary();
        archive
            .append_all(&env, vec![serde_json::json!({"sessionUpdate": "old"})])
            .unwrap();
        assert_eq!(archive.marked_session(&env), None);
        archive.mark_session(&env, "s1").unwrap();
        archive
            .append_all(
                &env,
                vec![serde_json::json!({"n": 1}), serde_json::json!({"n": 2})],
            )
            .unwrap();
        assert_eq!(archive.marked_session(&env).as_deref(), Some("s1"));
        let loaded = archive.load(&env);
        assert_eq!(loaded.session("s1").unwrap().len(), 2);
        assert!(loaded.session("s0").is_none());

        archive.mark_session(&env, "s2").unwrap();
        archive
            .append_all(&env, vec![serde_json::json!({"n": 3})])
            .unwrap();
        let loaded = archive.load(&env);
        assert_eq!(
            loaded.session("s1").unwrap().len(),
            2,
            "up to the next marker"
        );
        assert_eq!(loaded.session("s2").unwrap().len(), 1);

        archive
            .replace(&env, "s3", (0..5).map(|n| serde_json::json!({"n": n})))
            .unwrap();
        let loaded = archive.load(&env);
        assert_eq!(loaded.session("s3").unwrap().len(), 5);
        assert!(loaded.session("s1").is_none(), "replaced whole");

        // Trimmed: the marker of the records that stay is kept.
        let path = archive.path_for(&env);
        archive.keep_newest(&path, 60).unwrap();
        let loaded = archive.load(&env);
        let kept = loaded.session("s3").expect("the marker survives the trim");
        assert!(!kept.is_empty() && kept.len() < 5, "{}", kept.len());
    }
    use serde_json::json;

    #[test]
    fn a_stash_past_its_cap_keeps_its_newest_half() {
        let (_dir, archive) = archive();
        let env = EnvironmentId::parse("review").unwrap();
        let chunk = "é".repeat(64 * 1024);
        let mut n = 0;
        while archive.path_for(&env).metadata().map_or(0, |m| m.len())
            <= MAX_STASH_BYTES - 256 * 1024
        {
            archive
                .append(&env, json!({ "n": n, "text": chunk }))
                .unwrap();
            n += 1;
        }
        archive
            .append(&env, json!({ "n": n, "text": chunk }))
            .unwrap();
        archive
            .append(&env, json!({ "n": n + 1, "text": chunk }))
            .unwrap();
        let size = archive.path_for(&env).metadata().unwrap().len();
        assert!(size <= MAX_STASH_BYTES, "{size}");
        let loaded = archive.load(&env);
        assert_eq!(loaded.skipped, 0, "only whole lines are kept");
        assert_eq!(loaded.updates.last().unwrap().update["n"], n + 1);
        assert_eq!(
            loaded.updates[0].update,
            json!({ TRIM_MARKER: null }),
            "the cut is marked where it was"
        );
        assert!(
            loaded.updates[1].update["n"].as_u64().unwrap() > 0,
            "the oldest went"
        );
    }

    #[test]
    fn a_trim_names_what_it_cut_through() {
        let (_dir, archive) = archive();
        let env = env("review");
        let chunk = |n: u32| json!({ "sessionUpdate": "agent_message_chunk", "n": n });
        archive.mark_session(&env, "s1").unwrap();
        archive.append_all(&env, (0..20).map(chunk)).unwrap();
        let path = archive.path_for(&env);
        archive.keep_newest(&path, 200).unwrap();
        let kept = archive.load(&env);
        let kept = kept.session("s1").expect("the session's marker stays");
        assert_eq!(
            kept[0].update,
            json!({ TRIM_MARKER: "agent_message_chunk" }),
            "the answer the cut went through is named"
        );
        assert_eq!(kept[1].update["sessionUpdate"], "agent_message_chunk");
        assert_eq!(kept.last().unwrap().update["n"], 19);
    }

    /// A trim keeps the launch of every subagent whose steps stay, with
    /// what was said of it since and the launch above it, over the cut; one
    /// with no step left goes with the rest. So does the next trim.
    #[test]
    fn a_trim_keeps_the_launches_of_the_steps_that_stay() {
        let (_dir, archive) = archive();
        let env = env("review");
        let call = |id: &str, parent: Option<&str>| {
            json!({ "sessionUpdate": "tool_call", "toolCallId": id,
                "_meta": { "claudeCode": { "parentToolUseId": parent } } })
        };
        let said = |id: &str| json!({ "sessionUpdate": "tool_call_update", "toolCallId": id });
        archive.mark_session(&env, "s1").unwrap();
        let mut updates = vec![
            call("launch-over", None),
            call("step-over", Some("launch-over")),
            call("launch-top", None),
            call("launch-nested", Some("launch-top")),
            said("launch-nested"),
        ];
        updates.extend((0..40).map(|n| json!({ "sessionUpdate": "agent_message_chunk", "n": n })));
        updates.extend((0..3).map(|n| call(&format!("step-{n}"), Some("launch-nested"))));
        archive.append_all(&env, updates).unwrap();
        let path = archive.path_for(&env);
        for keep in [1200, 700] {
            archive.keep_newest(&path, keep).unwrap();
            let loaded = archive.load(&env);
            let kept = loaded.session("s1").expect("the session's marker stays");
            let calls: Vec<&str> = kept
                .iter()
                .filter_map(|record| record.update["toolCallId"].as_str())
                .collect();
            assert_eq!(
                calls[..3],
                ["launch-top", "launch-nested", "launch-nested"],
                "{calls:?}"
            );
            assert!(calls[3..].iter().all(|call| call.starts_with("step-")));
            assert!(!calls.contains(&"launch-over") && !calls.contains(&"step-over"));
            assert!(
                kept[3].update.get(TRIM_MARKER).is_some(),
                "the cut is marked under them, where it was"
            );
        }
    }

    fn archive() -> (tempfile::TempDir, ChatArchive) {
        let dir = tempfile::tempdir().unwrap();
        let archive = ChatArchive::at(dir.path().join("chats"));
        (dir, archive)
    }

    fn env(slug: &str) -> EnvironmentId {
        EnvironmentId::parse(slug).unwrap()
    }

    fn age(path: &Path, age: Duration) {
        let when = SystemTime::now() - age;
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
    }

    #[test]
    fn updates_round_trip_in_order() {
        let (_dir, archive) = archive();
        let one = env("i-0001");
        assert!(!archive.has(&one));
        assert!(archive.load(&one).is_empty());

        archive
            .append(&one, json!({"sessionUpdate": "user_message_chunk"}))
            .unwrap();
        archive
            .append(&one, json!({"sessionUpdate": "agent_message_chunk"}))
            .unwrap();

        assert!(archive.has(&one));
        let loaded = archive.load(&one);
        assert_eq!(loaded.skipped, 0);
        assert_eq!(loaded.updates.len(), 2);
        assert_eq!(
            loaded.updates[0].update["sessionUpdate"],
            "user_message_chunk"
        );
        assert_eq!(
            loaded.updates[1].update["sessionUpdate"],
            "agent_message_chunk"
        );
        assert!(loaded.updates[0].at > 0);
    }

    /// The batched form is one write, and keeps its order.
    #[test]
    fn a_turn_is_appended_in_one_write_and_in_order() {
        let (_dir, archive) = archive();
        let one = env("i-0001");
        archive
            .append_all(
                &one,
                vec![json!({"n": 1}), json!({"n": 2}), json!({"n": 3})],
            )
            .unwrap();
        archive
            .append_all(&one, Vec::<serde_json::Value>::new())
            .unwrap();
        let loaded = archive.load(&one);
        assert_eq!(loaded.updates.len(), 3, "an empty flush writes nothing");
        let order: Vec<i64> = loaded
            .updates
            .iter()
            .map(|u| u.update["n"].as_i64().unwrap())
            .collect();
        assert_eq!(order, vec![1, 2, 3]);
    }

    /// Environments do not share a stash.
    #[test]
    fn each_environment_has_its_own() {
        let (_dir, archive) = archive();
        archive.append(&env("i-0001"), json!({"n": 1})).unwrap();
        archive.append(&env("i-0002"), json!({"n": 2})).unwrap();
        assert_eq!(archive.load(&env("i-0001")).updates[0].update["n"], 1);
        assert_eq!(archive.load(&env("i-0002")).updates[0].update["n"], 2);
    }

    /// An IDE killed mid-append leaves a half-written line. It must cost
    /// that line and nothing above it.
    #[test]
    fn a_torn_last_line_does_not_cost_the_conversation() {
        let (_dir, archive) = archive();
        let one = env("i-0001");
        archive.append(&one, json!({"n": 1})).unwrap();
        archive.append(&one, json!({"n": 2})).unwrap();
        // ...and then the process died half a line in.
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(archive.path_for(&one))
            .unwrap();
        file.write_all(b"{\"at\":1,\"upda").unwrap();

        let loaded = archive.load(&one);
        assert_eq!(loaded.updates.len(), 2, "the good lines survived");
        assert_eq!(loaded.skipped, 1, "and the torn one is counted, not hidden");
    }

    /// Seven days, by mtime, and a fresh conversation is not collateral.
    #[test]
    fn conversations_older_than_the_retention_are_swept() {
        let (_dir, archive) = archive();
        let old = env("i-0001");
        let recent = env("i-0002");
        archive.append(&old, json!({"n": 1})).unwrap();
        archive.append(&recent, json!({"n": 2})).unwrap();

        age(&archive.path_for(&old), RETENTION + Duration::from_secs(60));

        assert_eq!(archive.sweep(), 1);
        assert!(!archive.has(&old), "the old conversation went");
        assert!(archive.has(&recent), "the recent one stayed");
        // And a restore now finds nothing for it, which is "start fresh"
        // rather than an error.
        assert!(archive.load(&old).is_empty());
    }

    /// A conversation right at the edge is kept: retention is a floor on
    /// how long it lives, not a race.
    #[test]
    fn a_conversation_inside_the_retention_is_kept() {
        let (_dir, archive) = archive();
        let one = env("i-0001");
        archive.append(&one, json!({"n": 1})).unwrap();
        age(&archive.path_for(&one), RETENTION - Duration::from_secs(60));
        assert_eq!(archive.sweep(), 0);
        assert!(archive.has(&one));
    }

    /// A clock that jumped backwards must not delete anything.
    #[test]
    fn a_file_dated_in_the_future_is_left_alone() {
        let (_dir, archive) = archive();
        let one = env("i-0001");
        archive.append(&one, json!({"n": 1})).unwrap();
        let when = SystemTime::now() + Duration::from_secs(3600);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(archive.path_for(&one))
            .unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
        assert_eq!(archive.sweep(), 0);
        assert!(archive.has(&one));
    }

    #[test]
    fn forgetting_is_idempotent_and_sweeping_an_absent_archive_is_not_an_error() {
        let (_dir, archive) = archive();
        let one = env("i-0001");
        assert_eq!(archive.sweep(), 0, "no directory yet");
        archive.forget(&one).unwrap();
        archive.append(&one, json!({"n": 1})).unwrap();
        archive.forget(&one).unwrap();
        archive.forget(&one).unwrap();
        assert!(!archive.has(&one));
    }

    /// The stash lives under the workspace's own state directory, which is
    /// what keeps it out of the restorable archive: the backup excludes
    /// that directory wholesale, because credentials are in it too.
    #[test]
    fn the_stash_is_under_the_workspaces_own_state_directory() {
        let root = Path::new("/home/dev/project");
        let archive = ChatArchive::for_workspace(root);
        let state = crate::state::workspace_state_dir(root);
        assert!(
            archive.dir().starts_with(&state),
            "{} is not under {}",
            archive.dir().display(),
            state.display()
        );
        assert!(archive.dir().ends_with("chats"));
    }
}
