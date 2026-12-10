//! A command's output a line at a time, as tokio's `Lines` gives it, but
//! cut at a lone `\r` too, so a progress bar comes as redraws of one line
//! rather than one line of every bar (`taste_core::redraw`).

use std::collections::VecDeque;

use taste_core::redraw::Splitter;
use tokio::io::{AsyncRead, AsyncReadExt};

pub(crate) struct Lines<R> {
    reader: R,
    splitter: Splitter,
    ready: VecDeque<String>,
    done: bool,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader,
            splitter: Splitter::new(),
            ready: VecDeque::new(),
            done: false,
        }
    }

    /// The next line, marked as `taste_core::redraw` says, or `None` once
    /// the output is over. Cancel-safe, as a `select!` branch must be: the
    /// one await is a read, which takes nothing when it is cancelled.
    pub(crate) async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        loop {
            if let Some(line) = self.ready.pop_front() {
                return Ok(Some(line));
            }
            if self.done {
                return Ok(None);
            }
            let mut chunk = [0u8; 8192];
            let read = self.reader.read(&mut chunk).await?;
            if read == 0 {
                self.done = true;
                self.ready.extend(self.splitter.finish());
            } else {
                self.ready.extend(self.splitter.push(&chunk[..read]));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_bar_comes_as_redraws_of_its_line() {
        let output: &[u8] = b"STEP 1/2\n\r 10%\r100%\nSTEP 2/2\n";
        let mut lines = Lines::new(output);
        let mut got = Vec::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            got.push(line);
        }
        assert_eq!(got, ["STEP 1/2", " 10%\r", "\r100%", "STEP 2/2"]);
    }
}
