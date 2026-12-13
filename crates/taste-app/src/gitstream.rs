//! A git step run with its output read as it comes, rather than at its end.
//!
//! The submodule banner's Set Up runs a clone that can take minutes, and
//! `Command::output()` says nothing until it exits: the bar showed a
//! spinner and a sentence for as long as that was (David, 2026-12-13: "This
//! should show progress, even open (or have a button to open) logs tailing
//! the process"). So this reads both of the child's streams while it runs:
//!
//! - every line goes to the Git log (`taste_core::git_log`), which the tab
//!   tails, with its `\r` redraws kept (`taste_core::redraw`), so a bar of
//!   "Receiving objects" stays on its line there as it does in a terminal;
//! - the latest of them, plained of escapes, goes to a `watch` channel the
//!   banner reads on its own clock.
//!
//! Everything here runs on the runtime. Lines are handed on in batches, one
//! per [`BATCH`], so a clone that writes a progress line on every chunk
//! costs the ring a lock and the banner a read ten times a second, never a
//! wake-up per byte; the GTK side only ever reads the channel.

use std::time::Duration;

use taste_core::redraw::{self, Splitter};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, watch};

/// How long lines are held before they are handed on together.
const BATCH: Duration = Duration::from_millis(100);

/// Both streams' lines as a reader of them is given them: each stream
/// split at `\n` and at a lone `\r` (`redraw::Splitter`), the pieces of one
/// stream kept in order across the chunks that carried them.
pub struct LineReader {
    splitter: Splitter,
}

impl LineReader {
    pub fn new() -> Self {
        Self {
            splitter: Splitter::new(),
        }
    }

    /// The lines `bytes` completes, marked as `redraw` marks them.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.splitter.push(bytes)
    }

    /// The stream is over: whatever is left, closed.
    pub fn finish(&mut self) -> Vec<String> {
        self.splitter.finish()
    }
}

/// What a line says, for the one line under the banner's sentence: its
/// marks and escapes off, git's `remote: ` kept (it says who is talking),
/// and the clear-to-end-of-line padding git ends a progress line with
/// trimmed. Empty when the line says nothing.
pub fn progress_text(line: &str) -> String {
    let read = redraw::read(line);
    crate::ansi::strip_escapes(read.text).trim().to_string()
}

/// What went wrong, from the stderr a failed step left: the first line
/// git calls `fatal:` or `error:`, which names the cause where the ones
/// after it name what it led to ("Failed to recurse into submodule"), else
/// the last line that is not a progress bar, else nothing.
#[derive(Debug, Default)]
pub struct Reason {
    cause: Option<String>,
    last: Option<String>,
}

impl Reason {
    /// Note one line of stderr.
    pub fn note(&mut self, line: &str) {
        let read = redraw::read(line);
        // A progress bar is open until it ends, and is a redraw after the
        // first; neither says what went wrong.
        if read.open || read.redraw {
            return;
        }
        let text = progress_text(line);
        if text.is_empty() {
            return;
        }
        if self.cause.is_none() && (text.starts_with("fatal:") || text.starts_with("error:")) {
            self.cause = Some(text.clone());
        }
        self.last = Some(text);
    }

    pub fn text(self) -> String {
        self.cause
            .or(self.last)
            .unwrap_or_else(|| "failed".to_string())
    }
}

/// `program`'s `args` as the Git log's header gives them: what git is told
/// to do, without the `-c` settings and the repository it is pointed at,
/// which are the IDE's plumbing and long.
pub fn describe(program: &str, args: &[String]) -> String {
    let mut shown = vec![program.to_string()];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "-C" | "--git-dir" | "--work-tree" => {
                args.next();
            }
            _ => shown.push(arg.clone()),
        }
    }
    shown.join(" ")
}

/// Run `program` with `args`, bounded by `limit`, its lines going to the
/// Git log and the latest of them to `latest` as they come.
pub async fn run(
    program: String,
    args: Vec<String>,
    envs: Vec<(String, String)>,
    limit: Duration,
    latest: watch::Sender<String>,
) -> Result<(), String> {
    let mut child = tokio::process::Command::new(&program)
        .envs(envs)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // The bound drops this future, and a step that outlives it must
        // not run on unseen.
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let (tx, mut rx) = mpsc::unbounded_channel::<(bool, Vec<String>)>();
    if let Some(out) = child.stdout.take() {
        tokio::spawn(read_stream(out, false, tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(read_stream(err, true, tx.clone()));
    }
    drop(tx);
    let followed = async {
        let mut reason = Reason::default();
        let mut batch: Vec<String> = Vec::new();
        let mut clock = tokio::time::interval(BATCH);
        loop {
            tokio::select! {
                got = rx.recv() => match got {
                    Some((is_err, lines)) => {
                        if is_err {
                            lines.iter().for_each(|line| reason.note(line));
                        }
                        batch.extend(lines);
                    }
                    None => break,
                },
                _ = clock.tick() => hand_on(&mut batch, &latest),
            }
        }
        hand_on(&mut batch, &latest);
        (reason, child.wait().await)
    };
    match tokio::time::timeout(limit, followed).await {
        Ok((_, Ok(status))) if status.success() => Ok(()),
        Ok((reason, Ok(_))) => Err(reason.text()),
        Ok((_, Err(e))) => Err(e.to_string()),
        Err(_) => {
            taste_core::git_log::note(&format!("timed out after {}s", limit.as_secs()));
            Err(format!("timed out after {}s", limit.as_secs()))
        }
    }
}

/// A batch to the Git log, and what its last line says to the banner.
fn hand_on(batch: &mut Vec<String>, latest: &watch::Sender<String>) {
    if batch.is_empty() {
        return;
    }
    if let Some(said) = batch
        .iter()
        .rev()
        .map(|line| progress_text(line))
        .find(|text| !text.is_empty())
    {
        latest.send_if_modified(|now| {
            let changed = *now != said;
            if changed {
                *now = said;
            }
            changed
        });
    }
    taste_core::git_log::push(batch);
    batch.clear();
}

/// One of the child's streams, cut into lines as they complete.
async fn read_stream(
    mut stream: impl tokio::io::AsyncRead + Unpin,
    is_err: bool,
    tx: mpsc::UnboundedSender<(bool, Vec<String>)>,
) {
    let mut reader = LineReader::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = match stream.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let lines = reader.push(&buf[..n]);
        if !lines.is_empty() && tx.send((is_err, lines)).is_err() {
            return;
        }
    }
    let rest = reader.finish();
    if !rest.is_empty() {
        let _ = tx.send((is_err, rest));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_and_lines_are_cut_across_chunk_boundaries() {
        let mut reader = LineReader::new();
        let mut lines = Vec::new();
        // A `\r` that ends a chunk waits for the next to say whether a `\n`
        // follows; a word split between chunks is whole when it comes out.
        for chunk in [
            "Cloning into 'ext/lib'...\nReceiving obj",
            "ects:  10% (1/10)\r",
            "Receiving objects:  50% (5/10)\r",
            "Receiving objects: 100% (10/10), done.\n",
            "next\r\n",
        ] {
            lines.extend(reader.push(chunk.as_bytes()));
        }
        lines.extend(reader.finish());
        assert_eq!(lines[0], "Cloning into 'ext/lib'...");
        assert_eq!(lines[1], "Receiving objects:  10% (1/10)\r");
        // The bar closes on a line of its own, drawn over its last state.
        assert_eq!(lines.last().map(String::as_str), Some("next"), "{lines:?}");
        assert!(lines
            .iter()
            .any(|l| l == "\rReceiving objects: 100% (10/10), done."));
    }

    #[test]
    fn a_progress_line_is_plained_of_marks_escapes_and_padding() {
        assert_eq!(
            progress_text("\r\u{1b}[1mReceiving objects:  42% (1234/2938), 3.1 MiB | 2.2 MiB/s\u{1b}[m\u{1b}[K\r"),
            "Receiving objects:  42% (1234/2938), 3.1 MiB | 2.2 MiB/s"
        );
        assert_eq!(progress_text("\r"), "");
    }

    #[test]
    fn a_failure_says_its_cause_not_the_consequence_or_a_progress_bar() {
        let mut reason = Reason::default();
        for line in [
            "Cloning into 'ext/lib'...",
            "Receiving objects:  10% (1/10)\r",
            "\rReceiving objects:  40% (4/10)\r",
            "fatal: unable to access 'https://x/lib.git/': Could not resolve host",
            "fatal: clone of 'https://x/lib.git' failed",
            "Failed to clone 'ext/lib'.",
        ] {
            reason.note(line);
        }
        assert_eq!(
            reason.text(),
            "fatal: unable to access 'https://x/lib.git/': Could not resolve host"
        );
        let mut plain = Reason::default();
        plain.note("something odd");
        assert_eq!(plain.text(), "something odd");
        assert_eq!(Reason::default().text(), "failed");
    }

    #[test]
    fn the_header_leaves_out_the_plumbing() {
        let args: Vec<String> = [
            "-C",
            "/work/deck",
            "-c",
            "user.name=x",
            "submodule",
            "update",
            "--progress",
            "--init",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            describe("git", &args),
            "git submodule update --progress --init"
        );
    }

    #[tokio::test]
    async fn a_step_streams_its_output_and_fails_with_its_cause() {
        let (tx, rx) = watch::channel(String::new());
        let ok = run(
            "sh".into(),
            vec!["-c".into(), "printf 'one\\r\\ntwo\\n'".into()],
            vec![],
            Duration::from_secs(10),
            tx,
        )
        .await;
        assert!(ok.is_ok());
        assert_eq!(*rx.borrow(), "two");
        let (tx, _rx) = watch::channel(String::new());
        let failed = run(
            "sh".into(),
            vec!["-c".into(), "echo 'fatal: no way' >&2; exit 3".into()],
            vec![],
            Duration::from_secs(10),
            tx,
        )
        .await;
        assert_eq!(failed, Err("fatal: no way".to_string()));
    }
}
