//! Output that redraws its own line.
//!
//! A progress bar — tqdm's, pip's, curl's, git's — writes `\r` and the
//! bar again, a few times a second, and a newline only when it is done.
//! Read a line at a time, that is one line hundreds of bars long, which
//! arrives whole once the download has finished and then fills the log
//! as a wall of folded bars (David, 2026-12-10: "can you fix this progress
//! layout?", over a model download in a build). A terminal draws each
//! bar over the last; so does every log here.
//!
//! [`Splitter`] cuts output at `\n` and at a lone `\r` alike, and marks
//! each piece in its own text, so a line keeps travelling as a `String`
//! through the event bus, the supervisor's ring, and the views:
//!
//! - a leading `\r` is a **redraw**: it is drawn over the line before it,
//!   when that line is open;
//! - a trailing `\r` is **open**: the cursor is still on it, and the next
//!   redraw replaces it.
//!
//! A line with neither is an ordinary one, so a reader that knows nothing
//! of this draws every bar in turn, as before, and a redraw after a line
//! that is not open — a note between two bars — goes below it rather than
//! over it. [`read`] takes the marks off.

use std::time::{Duration, Instant};

/// A redraw that comes sooner than this after the last one drawn is
/// skipped: the bar is still drawn at the rate the eye reads it, and a
/// tool that redraws on every chunk does not cost a buffer edit each.
/// The bar's last state is never skipped — the line that closes it is
/// always given.
pub const REDRAW_EVERY: Duration = Duration::from_millis(150);

/// How long a piece of output may run with no `\n` or `\r` in it before
/// it is given as a line anyway, so a stream of something with no line
/// ends cannot grow without bound.
const LONGEST: usize = 64 * 1024;

/// A line as [`Splitter`] gives it, its marks read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Line<'a> {
    /// What it says.
    pub text: &'a str,
    /// Drawn over the line before it, when that one is open.
    pub redraw: bool,
    /// The next redraw goes over this one.
    pub open: bool,
}

/// `line`'s text and marks.
pub fn read(line: &str) -> Line<'_> {
    let (redraw, rest) = match line.strip_prefix('\r') {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    let (open, text) = match rest.strip_suffix('\r') {
        Some(text) => (true, text),
        None => (false, rest),
    };
    Line { text, redraw, open }
}

/// `line` as a terminal is given it: its text, then `\r` while it is open
/// and `\n` once it is not, so the next bar draws over it.
pub fn for_terminal(line: &str) -> String {
    let line = read(line);
    format!("{}{}", line.text, if line.open { '\r' } else { '\n' })
}

/// Output cut into lines at `\n` and at a lone `\r`, each marked as the
/// module says. `\r\n` is a line's end, as `\n` is.
#[derive(Debug, Default)]
pub struct Splitter {
    pending: Vec<u8>,
    /// The last line given (or skipped) is open, and what it says.
    open: Option<String>,
    /// When the last redraw was given.
    drawn: Option<Instant>,
}

impl Splitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// The lines `bytes` completes.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(bytes);
        let mut lines = Vec::new();
        let mut from = 0;
        loop {
            let rest = &self.pending[from..];
            let Some(at) = rest.iter().position(|b| *b == b'\r' || *b == b'\n') else {
                if rest.len() > LONGEST {
                    let text = String::from_utf8_lossy(rest).into_owned();
                    from = self.pending.len();
                    self.end(text, false, &mut lines);
                }
                break;
            };
            let lone_cr = rest[at] == b'\r';
            // A `\r` last in what has come: whether a `\n` follows is not
            // known yet, and the piece waits for the next read.
            if lone_cr && at + 1 == rest.len() {
                break;
            }
            let crlf = lone_cr && rest[at + 1] == b'\n';
            let text = String::from_utf8_lossy(&rest[..at]).into_owned();
            from += at + if crlf { 2 } else { 1 };
            self.end(text, lone_cr && !crlf, &mut lines);
        }
        self.pending.drain(..from);
        lines
    }

    /// The output is over: what is left, as a closed line.
    pub fn finish(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut rest = std::mem::take(&mut self.pending);
        if rest.last() == Some(&b'\r') {
            rest.pop();
        }
        if !rest.is_empty() || self.open.is_some() {
            let text = String::from_utf8_lossy(&rest).into_owned();
            self.end(text, false, &mut lines);
        }
        lines
    }

    /// A piece of output ended, by a lone `\r` when `open`.
    fn end(&mut self, text: String, open: bool, lines: &mut Vec<String>) {
        let redraw = self.open.is_some();
        if text.is_empty() {
            match (open, self.open.take()) {
                // The cursor back at the start of a line with nothing on
                // it: nothing is drawn, and the line stays as it was.
                (true, kept) => self.open = kept,
                // The bar ended: its last state, closed.
                (false, Some(last)) => {
                    self.drawn = None;
                    lines.push(format!("\r{last}"));
                }
                (false, None) => lines.push(String::new()),
            }
            return;
        }
        if open {
            let now = Instant::now();
            let due = !redraw
                || self
                    .drawn
                    .is_none_or(|drawn| now.duration_since(drawn) >= REDRAW_EVERY);
            if due {
                self.drawn = Some(now);
                lines.push(format!("{}{text}\r", if redraw { "\r" } else { "" }));
            }
            self.open = Some(text);
            return;
        }
        self.open = None;
        self.drawn = None;
        lines.push(format!("{}{text}", if redraw { "\r" } else { "" }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(chunks: &[&str]) -> Vec<String> {
        let mut splitter = Splitter::new();
        let mut lines = Vec::new();
        for chunk in chunks {
            lines.extend(splitter.push(chunk.as_bytes()));
        }
        lines.extend(splitter.finish());
        lines
    }

    #[test]
    fn plain_lines_are_lines() {
        assert_eq!(
            split(&["one\ntw", "o\n\nthree"]),
            ["one", "two", "", "three"]
        );
        assert_eq!(split(&["one\r\ntwo\r", "\n"]), ["one", "two"]);
    }

    #[test]
    fn a_progress_bar_draws_over_itself_and_closes() {
        // tqdm's shape: `\r` before each bar, a newline once it is done.
        // The second bar comes too soon after the first to be drawn, and
        // the last is drawn whatever the clock says.
        let lines = split(&["Downloading\n\r 10%\r 20%", "\r100%\n", "done\n"]);
        assert_eq!(lines, ["Downloading", " 10%\r", "\r100%", "done"]);
        let read: Vec<_> = lines.iter().map(|l| read(l)).collect();
        assert!(read[1].open && !read[1].redraw);
        assert!(read[2].redraw && !read[2].open);
        assert_eq!(read[2].text, "100%");
    }

    #[test]
    fn a_bar_left_open_is_closed_at_its_end() {
        // Each bar ending in `\r`, as git's progress does, then a line end
        // on its own: the last bar comes back closed.
        assert_eq!(split(&["50%\r60%\r\r\n"]), ["50%\r", "\r60%"]);
        assert_eq!(split(&["50%\r60%\r", "\r\n"]), ["50%\r", "\r60%"]);
        // Or the output simply ends.
        assert_eq!(split(&["50%\r60%\r"]), ["50%\r", "\r60%"]);
        // A `\r\n` is a line's end, however it is cut.
        assert_eq!(split(&["50%\r", "\n"]), ["50%"]);
    }

    #[test]
    fn a_redraw_is_given_once_the_interval_has_passed() {
        let mut splitter = Splitter::new();
        assert_eq!(
            splitter.push(b"1\r"),
            Vec::<String>::new(),
            "waits for a \\n"
        );
        assert_eq!(splitter.push(b"2\r"), ["1\r"]);
        splitter.drawn = Some(Instant::now() - REDRAW_EVERY);
        assert_eq!(splitter.push(b"3\r"), ["\r2\r"]);
    }

    #[test]
    fn a_terminal_is_given_the_bytes_back() {
        assert_eq!(for_terminal(" 10%\r"), " 10%\r");
        assert_eq!(for_terminal("\r100%"), "100%\n");
        assert_eq!(for_terminal("done"), "done\n");
    }

    #[test]
    fn nothing_without_line_ends_grows_without_bound() {
        let mut splitter = Splitter::new();
        let lines = splitter.push(&vec![b'x'; LONGEST + 1]);
        assert_eq!(lines.len(), 1);
        assert!(splitter.pending.is_empty());
    }
}
