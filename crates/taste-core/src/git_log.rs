//! The log of the git the IDE runs on this host, with the user's keys.
//!
//! A submodule's setup is a clone or a fetch that can run for minutes, and
//! the banner that asked for it said only that it was running (David,
//! 2026-12-13: "This should show progress, even open (or have a button to
//! open) logs tailing the process"). What git says while it runs lands here,
//! line by line, and the Git log tab tails it as the IDE's own log is
//! tailed (`app_log`): a bounded ring with a sequence number a follower asks
//! "everything since" of.
//!
//! Process-global like `app_log`, for the same reason: one window is one
//! process, the writers are tokio tasks that know nothing of the window,
//! and the log is the IDE's rather than any environment's.
//!
//! A line is kept as [`crate::redraw`] marks it. A progress bar redrawing
//! over the line before it replaces that line in the ring instead of
//! adding one, so a clone's thousand "Receiving objects" updates cost one
//! entry rather than the ring; the follower is given the redraw, and draws
//! it over the open line, as a terminal does.

use std::collections::VecDeque;
use tracing_mutex::stdsync::Mutex;

/// The most lines kept; the oldest go first.
pub const CAPACITY: usize = 5000;

/// A ring of lines, each with the sequence number it was last written at.
#[derive(Debug, Default)]
pub struct Ring {
    lines: VecDeque<(u64, String)>,
    total: u64,
}

impl Ring {
    /// Append `line`, or draw it over the last when it redraws a line that
    /// is still open.
    pub fn push(&mut self, line: &str) {
        self.total += 1;
        let redraws_open = crate::redraw::read(line).redraw
            && self
                .lines
                .back()
                .is_some_and(|(_, last)| crate::redraw::read(last).open);
        if redraws_open {
            // The entry takes the new sequence number, so a follower that
            // had the bar's last state is given this one.
            if let Some(last) = self.lines.back_mut() {
                *last = (self.total, line.to_string());
            }
            return;
        }
        if self.lines.len() >= CAPACITY {
            self.lines.pop_front();
        }
        self.lines.push_back((self.total, line.to_string()));
    }

    /// The lines written after sequence number `after` (0 = from the
    /// start), oldest first, and the number to ask from next time.
    pub fn since(&self, after: u64) -> (u64, Vec<String>) {
        let lines = self
            .lines
            .iter()
            .filter(|(seq, _)| *seq > after)
            .map(|(_, line)| line.clone())
            .collect();
        (self.total, lines)
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

fn ring() -> &'static Mutex<Ring> {
    static RING: std::sync::OnceLock<Mutex<Ring>> = std::sync::OnceLock::new();
    RING.get_or_init(|| Mutex::new(Ring::default()))
}

/// Append lines. Callable from any thread.
pub fn push(lines: &[String]) {
    let mut ring = ring().lock().unwrap();
    for line in lines {
        ring.push(line);
    }
}

/// Append one line, stamped with the time (`app_log::clock`): a header
/// for a command about to run, or a note on how it ended.
pub fn note(text: &str) {
    push(&[format!("{} {text}", crate::app_log::clock())]);
}

/// The lines written after sequence number `after`; see [`Ring::since`].
pub fn since(after: u64) -> (u64, Vec<String>) {
    ring().lock().unwrap().since(after)
}

/// The most recent `n` lines, oldest first.
pub fn tail(n: usize) -> Vec<String> {
    let (_, lines) = since(0);
    let skip = lines.len().saturating_sub(n);
    lines.into_iter().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_is_capped_and_drops_the_oldest() {
        let mut ring = Ring::default();
        for i in 0..(CAPACITY + 10) {
            ring.push(&format!("line {i}"));
        }
        assert_eq!(ring.len(), CAPACITY);
        let (total, lines) = ring.since(0);
        assert_eq!(total as usize, CAPACITY + 10);
        assert_eq!(lines.first().unwrap(), "line 10");
        assert_eq!(lines.last().unwrap(), &format!("line {}", CAPACITY + 9));
    }

    #[test]
    fn a_follower_reads_only_what_came_since() {
        let mut ring = Ring::default();
        ring.push("one");
        let (cursor, _) = ring.since(0);
        ring.push("two");
        let (next, lines) = ring.since(cursor);
        assert_eq!(lines, ["two"]);
        assert!(ring.since(next).1.is_empty());
    }

    #[test]
    fn a_redraw_replaces_the_open_line_and_is_still_given_to_a_follower() {
        let mut ring = Ring::default();
        ring.push("Receiving objects:  10%\r");
        let (cursor, _) = ring.since(0);
        ring.push("\rReceiving objects:  50%\r");
        ring.push("\rReceiving objects: 100%");
        // One entry holds the bar, however many times it was drawn.
        assert_eq!(ring.len(), 1);
        // A follower that had the first state is given the last.
        assert_eq!(ring.since(cursor).1, ["\rReceiving objects: 100%"]);
        // A redraw after a closed line is a line of its own.
        ring.push("\rnote");
        assert_eq!(ring.len(), 2);
    }
}
