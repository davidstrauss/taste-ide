//! **Files, wherever an environment's checkout is.**
//!
//! An environment's working copy may be on this host or in a VM
//! ([`crate::environment::Checkout`]). Everything the IDE does to files —
//! open one in the editor, list a directory for the tree, save a buffer,
//! run `git status`, search — has to work in both worlds, and the only way
//! that stays true is one API with two implementations rather than two
//! code paths at every call site. [`Files`] is that API.
//!
//! # Synchronous, and off the GTK thread
//!
//! Every method blocks. For a local checkout that is `std::fs`, which is
//! what every call site did already; for a remote one it is a round trip
//! to the VM, which the caller waits on the same way. The rule this
//! imposes is the rule the codebase already has (CLAUDE.md → Performance):
//! **no filesystem IO on the main thread** — a `Files` call belongs in
//! `spawn_blocking`, exactly where its `std::fs` predecessor did. Making
//! the API synchronous keeps taste-core free of a runtime and keeps the
//! conversion mechanical: `std::fs::read(p)` becomes `files.read(p)`.
//!
//! # Paths are the checkout's own
//!
//! Every path handed in is in the checkout's world — a host path for a
//! local checkout, a VM path for a remote one — which is what
//! [`crate::environment::Checkout::path`] gives. The service does not
//! translate; the container that mounts the checkout sees the same path,
//! and so does the agent, so nothing anywhere has to.
//!
//! # `exec` is for the remote world
//!
//! [`Files::exec`] runs a program beside the files: `git`, `rg`, `tar`. A
//! local checkout has `taste_git`'s constrained git and the in-process
//! search for that, and those stay the right answer on this host; `exec`
//! exists so the remote implementation can run the same tools where the
//! files are. The local arm is implemented so a caller can be written once
//! and tested locally, not as an invitation to shell out where the IDE's
//! own code already serves.

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;

/// What a path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

impl Kind {
    pub fn from_name(name: &str) -> Self {
        match name {
            "file" => Kind::File,
            "dir" => Kind::Dir,
            "symlink" => Kind::Symlink,
            _ => Kind::Other,
        }
    }

    fn of(meta: &std::fs::Metadata) -> Self {
        let ft = meta.file_type();
        if ft.is_symlink() {
            Kind::Symlink
        } else if ft.is_dir() {
            Kind::Dir
        } else if ft.is_file() {
            Kind::File
        } else {
            Kind::Other
        }
    }
}

/// What `stat` says about a path. The symlink itself, never its target:
/// a tree that resolved links would show the same file twice and a save
/// through one could land somewhere the tree did not show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stat {
    pub kind: Kind,
    pub size: u64,
    /// Milliseconds since the epoch.
    pub mtime_ms: u64,
    /// Permission bits.
    pub mode: u32,
}

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
}

/// What a program run beside the files produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    /// The exit status, or -1 for a signal.
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl ExecOutput {
    pub fn success(&self) -> bool {
        self.status == 0
    }

    pub fn stdout_utf8(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_utf8(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// The remote half: a service that has the files and answers for them.
/// Implemented by the keeper in `taste-devcontainer`, which reaches a VM
/// over the transport every other environment fact already rides.
pub trait RemoteFiles: Send + Sync + fmt::Debug {
    /// One phrase naming where the files are, for errors and the log.
    fn describe(&self) -> String;
    /// Whether this arm reaches files at all; only the stand-in for a
    /// files service not connected yet says no.
    fn connected(&self) -> bool {
        true
    }
    fn stat(&self, path: &Path) -> io::Result<Stat>;
    fn list(&self, path: &Path) -> io::Result<Vec<Entry>>;
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// Atomic: written beside the target and renamed into place, with the
    /// parents made.
    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;
    /// [`Self::write`], telling `sent` how many bytes have gone as they
    /// go, for a file large enough to be watched arriving.
    fn write_reporting(
        &self,
        path: &Path,
        bytes: &[u8],
        sent: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        self.write(path, bytes)?;
        sent(bytes.len() as u64);
        Ok(())
    }
    fn mkdir_all(&self, path: &Path) -> io::Result<()>;
    fn remove(&self, path: &Path, recursive: bool) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn exec(&self, cwd: &Path, argv: &[String]) -> io::Result<ExecOutput>;
    /// [`Self::exec`], ended early once `stop` says so: the program is
    /// killed where it runs, and the answer is an `Interrupted` error. One
    /// that cannot be ended runs to its end.
    fn exec_until(
        &self,
        cwd: &Path,
        argv: &[String],
        stop: &dyn Fn() -> bool,
    ) -> io::Result<ExecOutput> {
        let _ = stop;
        self.exec(cwd, argv)
    }
}

/// How to reach an environment's files.
#[derive(Clone, Debug)]
pub enum Files {
    /// This host's filesystem.
    Local,
    /// A service that has them somewhere else.
    Remote(Arc<dyn RemoteFiles>),
}

/// Two `Files` are equal when they are the same service: the local one, or
/// the same remote object. What an aim needs to know to say "nothing about
/// the address changed".
impl PartialEq for Files {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Files::Local, Files::Local) => true,
            (Files::Remote(a), Files::Remote(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Eq for Files {}

/// The remote arm's stand-in while the service is not connected — a
/// checkout in a VM whose keeper has not come up yet, or whose VM is gone.
/// Every operation fails with the reason, so a caller sees "the files
/// service for VM x is not connected" rather than a read of a path that
/// does not exist on this host.
#[derive(Debug)]
struct Unavailable {
    reason: String,
}

impl Unavailable {
    fn err(&self) -> io::Error {
        io::Error::new(io::ErrorKind::NotConnected, self.reason.clone())
    }
}

impl RemoteFiles for Unavailable {
    fn describe(&self) -> String {
        self.reason.clone()
    }
    fn connected(&self) -> bool {
        false
    }
    fn stat(&self, _: &Path) -> io::Result<Stat> {
        Err(self.err())
    }
    fn list(&self, _: &Path) -> io::Result<Vec<Entry>> {
        Err(self.err())
    }
    fn read(&self, _: &Path) -> io::Result<Vec<u8>> {
        Err(self.err())
    }
    fn write(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        Err(self.err())
    }
    fn mkdir_all(&self, _: &Path) -> io::Result<()> {
        Err(self.err())
    }
    fn remove(&self, _: &Path, _: bool) -> io::Result<()> {
        Err(self.err())
    }
    fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
        Err(self.err())
    }
    fn exec(&self, _: &Path, _: &[String]) -> io::Result<ExecOutput> {
        Err(self.err())
    }
}

impl Files {
    pub fn is_local(&self) -> bool {
        matches!(self, Files::Local)
    }

    /// Whether the files can be reached at all. A files service not
    /// connected yet answers "no such file" for everything a question like
    /// `is_file` asks, which is not the same as the file being absent.
    pub fn is_connected(&self) -> bool {
        match self {
            Files::Local => true,
            Files::Remote(remote) => remote.connected(),
        }
    }

    /// A remote arm that is not connected: every call fails with `reason`.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Files::Remote(Arc::new(Unavailable {
            reason: reason.into(),
        }))
    }

    /// Where the files are, for errors and the log.
    pub fn describe(&self) -> String {
        match self {
            Files::Local => "this machine".into(),
            Files::Remote(remote) => remote.describe(),
        }
    }

    pub fn stat(&self, path: &Path) -> io::Result<Stat> {
        match self {
            Files::Local => {
                let meta = std::fs::symlink_metadata(path)?;
                Ok(Stat {
                    kind: Kind::of(&meta),
                    size: meta.len(),
                    mtime_ms: meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0),
                    mode: {
                        use std::os::unix::fs::PermissionsExt;
                        meta.permissions().mode() & 0o7777
                    },
                })
            }
            Files::Remote(remote) => remote.stat(path),
        }
    }

    /// Whether something is at `path`, or why that could not be told: a
    /// files service out of reach has not said the file is gone. What
    /// decides anything asks this; [`Self::exists`] is for what is only
    /// shown.
    pub fn there(&self, path: &Path) -> io::Result<bool> {
        match self.stat(path) {
            Ok(_) => Ok(true),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    pub fn exists(&self, path: &Path) -> bool {
        self.stat(path).is_ok()
    }

    pub fn is_dir(&self, path: &Path) -> bool {
        self.stat(path).is_ok_and(|s| s.kind == Kind::Dir)
    }

    pub fn is_file(&self, path: &Path) -> bool {
        self.stat(path).is_ok_and(|s| s.kind == Kind::File)
    }

    /// Entries of a directory, sorted by name.
    pub fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        let mut entries = match self {
            Files::Local => std::fs::read_dir(path)?
                .map(|entry| {
                    let entry = entry?;
                    let kind = entry.file_type().map(|ft| {
                        if ft.is_symlink() {
                            Kind::Symlink
                        } else if ft.is_dir() {
                            Kind::Dir
                        } else if ft.is_file() {
                            Kind::File
                        } else {
                            Kind::Other
                        }
                    })?;
                    Ok(Entry {
                        name: entry.file_name().to_string_lossy().into_owned(),
                        kind,
                    })
                })
                .collect::<io::Result<Vec<_>>>()?,
            Files::Remote(remote) => remote.list(path)?,
        };
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    pub fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        match self {
            Files::Local => std::fs::read(path),
            Files::Remote(remote) => remote.read(path),
        }
    }

    pub fn read_to_string(&self, path: &Path) -> io::Result<String> {
        let bytes = self.read(path)?;
        String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Write a file whole, making its parents. Atomic on both arms: the
    /// remote service renames into place, and the local arm writes beside
    /// the target and renames too, so a reader never sees a half-written
    /// file and a crash never leaves a truncated one.
    pub fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        match self {
            Files::Local => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let part = part_name(path);
                std::fs::write(&part, bytes)?;
                std::fs::rename(&part, path).inspect_err(|_| {
                    let _ = std::fs::remove_file(&part);
                })
            }
            Files::Remote(remote) => remote.write(path, bytes),
        }
    }

    /// [`Self::write`], telling `sent` how many bytes have gone as they go.
    pub fn write_reporting(
        &self,
        path: &Path,
        bytes: &[u8],
        sent: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        match self {
            Files::Local => {
                self.write(path, bytes)?;
                sent(bytes.len() as u64);
                Ok(())
            }
            Files::Remote(remote) => remote.write_reporting(path, bytes, sent),
        }
    }

    pub fn mkdir_all(&self, path: &Path) -> io::Result<()> {
        match self {
            Files::Local => std::fs::create_dir_all(path),
            Files::Remote(remote) => remote.mkdir_all(path),
        }
    }

    pub fn remove(&self, path: &Path, recursive: bool) -> io::Result<()> {
        match self {
            Files::Local => {
                let meta = std::fs::symlink_metadata(path)?;
                if meta.is_dir() {
                    if recursive {
                        std::fs::remove_dir_all(path)
                    } else {
                        std::fs::remove_dir(path)
                    }
                } else {
                    std::fs::remove_file(path)
                }
            }
            Files::Remote(remote) => remote.remove(path, recursive),
        }
    }

    pub fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        match self {
            Files::Local => std::fs::rename(from, to),
            Files::Remote(remote) => remote.rename(from, to),
        }
    }

    /// Run a program beside the files, with `cwd` as its working directory,
    /// and wait for it.
    pub fn exec(&self, cwd: &Path, argv: &[String]) -> io::Result<ExecOutput> {
        match self {
            Files::Local => {
                let (program, args) = argv
                    .split_first()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty argv"))?;
                let output = std::process::Command::new(program)
                    .args(args)
                    .current_dir(cwd)
                    .stdin(std::process::Stdio::null())
                    .output()?;
                Ok(ExecOutput {
                    status: output.status.code().unwrap_or(-1),
                    stdout: output.stdout,
                    stderr: output.stderr,
                })
            }
            Files::Remote(remote) => remote.exec(cwd, argv),
        }
    }

    /// [`Self::exec`], ended early once `stop` says so, where the files
    /// service can end it ([`RemoteFiles::exec_until`]). This machine's
    /// own runs to its end: nothing here runs one long enough to matter.
    pub fn exec_until(
        &self,
        cwd: &Path,
        argv: &[String],
        stop: &dyn Fn() -> bool,
    ) -> io::Result<ExecOutput> {
        match self {
            Files::Local => self.exec(cwd, argv),
            Files::Remote(remote) => remote.exec_until(cwd, argv, stop),
        }
    }
}

/// The temporary name a write lands under before it is renamed into
/// place. Beside the target, so the rename is within one filesystem.
pub fn part_name(path: &Path) -> std::path::PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".taste-part");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The local arm is `std::fs` with the shape the remote arm has to
    /// match: symlinks reported as themselves, entries sorted, writes
    /// atomic, exec captured.
    #[test]
    fn the_local_arm_answers_like_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let files = Files::Local;
        assert!(files.is_local());

        files.write(&root.join("a/b/hello.txt"), b"hi\n").unwrap();
        assert_eq!(
            files.read_to_string(&root.join("a/b/hello.txt")).unwrap(),
            "hi\n"
        );
        assert!(
            !part_name(&root.join("a/b/hello.txt")).exists(),
            "the part was renamed"
        );
        let stat = files.stat(&root.join("a/b/hello.txt")).unwrap();
        assert_eq!(stat.kind, Kind::File);
        assert_eq!(stat.size, 3);
        assert!(stat.mtime_ms > 0);

        std::os::unix::fs::symlink("hello.txt", root.join("a/b/link")).unwrap();
        assert_eq!(
            files.stat(&root.join("a/b/link")).unwrap().kind,
            Kind::Symlink
        );
        files.mkdir_all(&root.join("a/b/zdir")).unwrap();
        let listed = files.list(&root.join("a/b")).unwrap();
        let names: Vec<&str> = listed.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["hello.txt", "link", "zdir"], "sorted by name");
        assert_eq!(listed[2].kind, Kind::Dir);
        assert!(files.is_dir(&root.join("a")));
        assert!(!files.exists(&root.join("nope")));

        files
            .rename(&root.join("a/b/hello.txt"), &root.join("a/moved.txt"))
            .unwrap();
        assert!(files.is_file(&root.join("a/moved.txt")));
        assert!(files.remove(&root.join("a/b"), false).is_err(), "not empty");
        files.remove(&root.join("a/b"), true).unwrap();
        assert!(!files.exists(&root.join("a/b")));

        let out = files
            .exec(
                root,
                &[
                    "sh".into(),
                    "-c".into(),
                    "echo out; echo err >&2; exit 3".into(),
                ],
            )
            .unwrap();
        assert_eq!(out.status, 3);
        assert_eq!(out.stdout_utf8(), "out\n");
        assert_eq!(out.stderr_utf8(), "err\n");
        assert!(!out.success());

        // A missing file is NotFound on this arm, and the remote arm maps
        // its ENOENT to the same kind, so `textfile::load`'s "new file"
        // branch works in both worlds.
        let missing = files.read(&root.join("missing")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    /// The stand-in fails every call with its reason and a kind a caller
    /// can branch on, and equality is by service.
    #[test]
    fn an_unavailable_service_says_why_and_files_compare_by_service() {
        let gone = Files::unavailable("the files service for VM x is not connected");
        assert!(!gone.is_local());
        let err = gone.read(Path::new("/anything")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
        assert!(err.to_string().contains("VM x"));
        assert!(!gone.exists(Path::new("/anything")));
        assert_eq!(Files::Local, Files::Local);
        assert_ne!(Files::Local, gone);
        assert_eq!(gone, gone.clone(), "the same service");
        assert_ne!(gone, Files::unavailable("another"), "a different one");
    }

    #[test]
    fn a_kind_round_trips_through_its_name() {
        for (name, kind) in [
            ("file", Kind::File),
            ("dir", Kind::Dir),
            ("symlink", Kind::Symlink),
            ("socket", Kind::Other),
        ] {
            assert_eq!(Kind::from_name(name), kind);
        }
    }
}
