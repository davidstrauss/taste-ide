//! This process's own program, as a path another process can be started
//! from: a second window, or the keeper a closing window hands its agents
//! to.

use std::io;
use std::path::{Path, PathBuf};

/// The program this process runs, to start another of. A program rebuilt
/// or upgraded while it runs leaves this process's path to it as
/// `<path> (deleted)`, which nothing can start: a new window failed with a
/// bare "No such file or directory" (2026-10-20), and a closing window's
/// keeper with systemd-run's "Failed to find executable", which left the
/// window's agents talking to an auth proxy that was gone until a window
/// came back (2026-12-07). The program now at that path is the one to
/// start — the newer build — and, when there is none, the error says which
/// program went.
pub fn own_program() -> io::Result<PathBuf> {
    program_at(std::env::current_exe()?)
}

/// [`own_program`] for the path the kernel gives as this process's
/// program — for the test.
fn program_at(exe: PathBuf) -> io::Result<PathBuf> {
    if exe.exists() {
        return Ok(exe);
    }
    replaced(&exe).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("this program, {}, is no longer on disk", exe.display()),
        )
    })
}

/// The program now at the path a replaced one ran from, if there is one.
fn replaced(exe: &Path) -> Option<PathBuf> {
    exe.to_str()
        .and_then(|path| path.strip_suffix(" (deleted)"))
        .map(PathBuf::from)
        .filter(|path| path.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rebuilt_program_is_started_from_the_path_it_was_replaced_at() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("taste-ide");
        std::fs::write(&program, "").unwrap();
        // Running, unreplaced: its own path.
        assert_eq!(program_at(program.clone()).unwrap(), program);
        // Rebuilt under it: the kernel's name for the old file, and the
        // new one at the path.
        let deleted = PathBuf::from(format!("{} (deleted)", program.display()));
        assert_eq!(program_at(deleted.clone()).unwrap(), program);
        // Gone altogether, as when its directory moved: an error naming it.
        std::fs::remove_file(&program).unwrap();
        let err = program_at(deleted).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("taste-ide (deleted)"), "{err}");
    }
}
