//! The host's `git`, run the one way the IDE runs it.
//!
//! Every git command the IDE runs on this host — on the folder you opened,
//! which is Personal's peer, and on its private repositories — is made
//! here, so what it may do is decided in one place
//! (docs/spikes/git-cli.md). The command is the user's own `git`, which
//! reads every repository their terminal does, SHA-256 included; libgit2,
//! which the IDE ran until 2026-12-06, reads SHA-1 only, which is why this
//! exists.
//!
//! **Constrained the same way every time.** Nothing the repository names
//! runs: no hooks, no fsmonitor, no external diff or textconv, no pager,
//! no editor, no `ext::` transport, no prompt for a password. Nothing of
//! the machine's own config is read — `GIT_CONFIG_NOSYSTEM` and an empty
//! global — so no identity, helper, or alias of the user's reaches a
//! project (CLAUDE.md → "the git author"); the author a command needs is
//! passed to it ([`Git::author`]). David, 2026-12-06: "as long as the
//! operations on the host are pretty constrained (no arbitrary code or
//! file access the project specifies), it's okay to keep those operations
//! on the host." The one place the user's config is wanted — fetch and
//! push with their keys — is the transport's, and is not made here.
//!
//! **Reached the way every host program is.** Inside the Flatpak the GNOME
//! runtime carries no git, so the command goes through
//! `flatpak-spawn --host`, as podman does (`taste_core::podman::host_argv`);
//! the environment does not cross that line on its own, so each variable
//! is passed with `--env`.
//!
//! **Or confined, for a folder not yet placed** ([`confined`]). Until the
//! primary's checkout is in its VM, the panes read the folder, and the git
//! that shows its status runs in the kernel's confinement
//! (`taste_confine`): it reads the repository and the system and nothing
//! else, writes nothing anywhere, and opens no socket (David, 2026-12-11,
//! of holding git off until the VM: "This really means 'until safely
//! sandboxed.' That's actually possible without the full VM"). Inside the
//! Flatpak that git is the app's own, `/app/bin/git`, which the manifest
//! builds (`build-aux/flatpak`'s `git` module), since the host's is
//! reached only through `flatpak-spawn` and so beyond any confinement this
//! process can apply (David, 2026-12-11: "I don't care if you bundle git").

use std::cell::RefCell;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{anyhow, bail, Context, Result};

/// The `-c` settings every command runs under: what turns off code a
/// repository or its config could otherwise have git run.
const CONSTRAINTS: &[&str] = &[
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.pager=cat",
    "core.askPass=",
    "credential.helper=",
    "protocol.ext.allow=never",
    "diff.external=",
    "advice.detachedHead=false",
    "init.defaultBranch=main",
];

/// `program` as the first directory on this process's `PATH` that has it
/// names it, or as it is when none does — which the spawn then fails on
/// as it would have.
///
/// Named by its path, because a command whose environment sets `PATH` and
/// whose program is a bare name cannot be started with `posix_spawn` —
/// the C library would search the parent's `PATH`, not the child's — so
/// Rust's standard library forks the whole process instead. A fork copies
/// the page tables of every byte the process has touched: in a process
/// with a gigabyte of heap, as a window's is, it took 107 ms where
/// `posix_spawn` took 2, every git, and a quiet pass of busybar's sync
/// runs 2,765 of them (2026-12-13, docs/spikes/sync-cost.md,
/// `sync_cost::perf_a_spawn`). Looked up afresh each time, which is a few
/// `stat`s, so a `PATH` changed since is honoured as it was.
fn on_path(program: &str) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(program))
                .find(|candidate| {
                    std::fs::metadata(candidate)
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                })
        })
        .map(PathBuf::into_os_string)
        .unwrap_or_else(|| program.into())
}

/// The environment every command runs with.
fn constraint_env() -> Vec<(&'static str, &'static str)> {
    vec![
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_ASKPASS", ""),
        ("SSH_ASKPASS", ""),
        // A command that would open an editor fails rather than waits.
        ("GIT_EDITOR", "false"),
        ("GIT_SEQUENCE_EDITOR", "false"),
        ("GIT_PAGER", "cat"),
        // Only what a local repository needs: a path, never a network or a
        // command. The transport, which fetches, is not made here.
        ("GIT_ALLOW_PROTOCOL", "file"),
        // A read never takes the index lock to refresh it, so a status the
        // IDE asks for cannot make a command the user is running in the
        // same repository fail on `index.lock`.
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("LC_ALL", "C"),
    ]
}

/// One repository, as the commands on it name it.
#[derive(Debug, Clone)]
pub struct Git {
    /// `-C` this: the working tree, or the repository for a bare one.
    dir: PathBuf,
    /// A repository kept apart from its working tree — the IDE's private
    /// ones (`crate::private`) — named with `--git-dir`.
    git_dir: Option<PathBuf>,
    /// Who a commit made here is by: the project's author, or `nobody`.
    author: Option<(String, String)>,
    /// Extra environment, such as a temporary index.
    env: Vec<(String, String)>,
}

impl Git {
    /// The repository `dir` is in: its own, or the IDE's private one for
    /// a folder without git (`crate::private::cli_prefix`).
    pub fn at(dir: &Path) -> Self {
        let git_dir = crate::private::find_private(dir).filter(|_| !dir.join(".git").exists());
        Self {
            dir: dir.to_path_buf(),
            git_dir,
            author: None,
            env: Vec::new(),
        }
    }

    /// The repository whose working tree is `work_tree`, named exactly as
    /// given and nothing looked up: `-C work_tree` when `git_dir` is
    /// `None`, `--git-dir git_dir --work-tree work_tree` when it names a
    /// repository kept apart from its working tree. What a
    /// [`crate::GitWorkspace`] holds once it has found both.
    pub fn exactly(work_tree: &Path, git_dir: Option<&Path>) -> Self {
        Self {
            dir: work_tree.to_path_buf(),
            git_dir: git_dir.map(Path::to_path_buf),
            author: None,
            env: Vec::new(),
        }
    }

    /// Commits made by this one are by `name <email>`, as author and
    /// committer alike.
    pub fn author(mut self, name: &str, email: &str) -> Self {
        self.author = Some((name.to_string(), email.to_string()));
        self
    }

    /// One more variable for every command, such as `GIT_INDEX_FILE`.
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_string(), value.to_string()));
        self
    }

    /// The command for `args`, constrained, wrapped for the sandbox when
    /// there is one, and confined inside [`confined`].
    pub fn command<S: AsRef<str>>(&self, args: &[S]) -> Command {
        #[cfg(feature = "faults")]
        if faults::due(args) {
            let mut command = Command::new("sh");
            command.args([
                "-c",
                "echo 'fatal: a fault the test asked for' >&2; exit 128",
            ]);
            return command;
        }
        let mut argv: Vec<String> = Vec::new();
        for setting in CONSTRAINTS {
            argv.push("-c".into());
            argv.push((*setting).into());
        }
        match &self.git_dir {
            Some(git_dir) => {
                argv.push("--git-dir".into());
                argv.push(git_dir.display().to_string());
                argv.push("--work-tree".into());
                argv.push(self.dir.display().to_string());
            }
            None => {
                argv.push("-C".into());
                argv.push(self.dir.display().to_string());
            }
        }
        argv.extend(args.iter().map(|a| a.as_ref().to_string()));

        let mut env: Vec<(String, String)> = constraint_env()
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if let Some((name, email)) = &self.author {
            for (key, value) in [
                ("GIT_AUTHOR_NAME", name),
                ("GIT_AUTHOR_EMAIL", email),
                ("GIT_COMMITTER_NAME", name),
                ("GIT_COMMITTER_EMAIL", email),
            ] {
                env.push((key.to_string(), value.clone()));
            }
        }
        env.extend(self.env.iter().cloned());

        if let Some(confinement) = CONFINED.with(|c| c.borrow().clone()) {
            return confinement.command(&argv, env);
        }
        if sandboxed() {
            let mut command = Command::new("flatpak-spawn");
            command.arg("--host");
            for (key, value) in &env {
                command.arg(format!("--env={key}={value}"));
            }
            command.arg("git").args(&argv);
            command
        } else {
            let mut command = Command::new(on_path("git"));
            command.args(&argv).env_clear();
            // What finding git and its helpers needs, and nothing else of
            // the IDE's environment.
            for key in ["PATH", "HOME", "TMPDIR"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            command.envs(env);
            command
        }
    }

    /// Run `args` and return what it printed, or fail with what git said.
    pub fn run<S: AsRef<str>>(&self, args: &[S]) -> Result<Vec<u8>> {
        let output = self.output(args, None)?;
        Self::checked(args, output)
    }

    /// [`Git::run`], with `input` on its standard input.
    pub fn run_with_input<S: AsRef<str>>(&self, args: &[S], input: &[u8]) -> Result<Vec<u8>> {
        let output = self.output(args, Some(input))?;
        Self::checked(args, output)
    }

    /// [`Git::run`], its output as text with the trailing newline gone.
    pub fn text<S: AsRef<str>>(&self, args: &[S]) -> Result<String> {
        let out = self.run(args)?;
        let mut text = String::from_utf8(out).context("git printed something that is not UTF-8")?;
        while text.ends_with('\n') {
            text.pop();
        }
        Ok(text)
    }

    /// Ask git a question it can answer no: what it printed, `None` for
    /// its "no" (exit 1: no such ref under `rev-parse -q --verify`, a
    /// detached HEAD under `symbolic-ref -q`, no such key under `config
    /// --get`), and an error for anything else. "No" and "could not tell"
    /// are two answers, and one read as the other is how the sync's guards
    /// failed (docs/SYNC.md → "A question that fails is not an answer").
    pub fn ask<S: AsRef<str>>(&self, args: &[S]) -> Result<Option<Vec<u8>>> {
        let output = self.output(args, None)?;
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        Self::checked(args, output).map(Some)
    }

    /// Run `args` and return its exit and output as they came, for the
    /// commands whose failing is an answer (`rev-parse --verify`).
    pub fn output<S: AsRef<str>>(&self, args: &[S], input: Option<&[u8]>) -> Result<Output> {
        let mut command = self.command(args);
        command
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().context("running git")?;
        if let Some(input) = input {
            let mut stdin = child.stdin.take().context("git's standard input")?;
            stdin.write_all(input).context("writing to git")?;
        }
        child.wait_with_output().context("waiting for git")
    }

    fn checked<S: AsRef<str>>(args: &[S], output: Output) -> Result<Vec<u8>> {
        if output.status.success() {
            return Ok(output.stdout);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let said = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("git failed")
            .trim()
            .to_string();
        let verb = args.first().map(|a| a.as_ref()).unwrap_or("git");
        bail!("git {verb}: {said}")
    }

    /// The repository's object format: `sha1` or `sha256`.
    pub fn object_format(&self) -> Result<String> {
        self.text(&["rev-parse", "--show-object-format"])
    }

    /// This one with every filter and merge driver the repository's config
    /// names turned off, for a command that reads or writes the working
    /// tree or merges files — `status`, `add`, `checkout`, `commit`,
    /// `read-tree -m`, `merge-tree` — and so would run a filter's `clean` or
    /// `smudge` on the files it touches, or a merge driver on a file both
    /// sides changed.
    ///
    /// A driver is a command, and the config that names one is the
    /// repository's own, which an `include.path` can point into the working
    /// tree: code the repository names, which nothing here runs
    /// (docs/spikes/git-cli.md → "What stays on this host"). Git has no
    /// switch for "no drivers" on these commands, so each filter the config
    /// names is given an empty `clean`, `smudge`, and `process` and made not
    /// `required`, which git takes as no filter, and each merge driver
    /// becomes `false`, which git takes as a conflict in that file: nothing
    /// written, rather than a command run (David, 2026-12-06). The settings
    /// go in at the command line's scope (`GIT_CONFIG_COUNT`), which
    /// outranks every file. What is left is git's own conversion — line
    /// endings, `ident` — which is what libgit2 applied too, having no
    /// drivers of its own. A config that cannot be read leaves this as it
    /// was: the command that follows fails on the same config.
    pub fn without_drivers(self) -> Self {
        let named = self
            .run(&[
                "config",
                "--name-only",
                "--get-regexp",
                r"^(filter|merge)\..+\.(smudge|clean|process|driver)$",
            ])
            .unwrap_or_default();
        let mut settings: Vec<(String, &str)> = Vec::new();
        for key in String::from_utf8_lossy(&named).lines() {
            let Some((section, rest)) = key.split_once('.') else {
                continue;
            };
            let Some((name, _)) = rest.rsplit_once('.') else {
                continue;
            };
            let off: &[(&str, &str)] = match section {
                "filter" => &[
                    ("clean", ""),
                    ("smudge", ""),
                    ("process", ""),
                    ("required", "false"),
                ],
                "merge" => &[("driver", "false")],
                _ => continue,
            };
            for (variable, value) in off {
                let setting = (format!("{section}.{name}.{variable}"), *value);
                if !settings.contains(&setting) {
                    settings.push(setting);
                }
            }
        }
        if settings.is_empty() {
            return self;
        }
        let mut git = self.env("GIT_CONFIG_COUNT", &settings.len().to_string());
        for (n, (key, value)) in settings.iter().enumerate() {
            git = git
                .env(&format!("GIT_CONFIG_KEY_{n}"), key)
                .env(&format!("GIT_CONFIG_VALUE_{n}"), value);
        }
        git
    }

    /// `question` asked of this one with what it writes kept out of the
    /// repository: a merge made only to be looked at — `merge-tree
    /// --write-tree` for whether a branch is merged, or what a push would
    /// lose — writes its tree and its merged blobs into a scratch object
    /// directory that sees the repository's own through an alternate, and
    /// the directory goes when the question is answered, so the repository
    /// is left with no object it did not have. Every read of what the merge
    /// wrote happens inside `question`, on the command it is given, which
    /// also has every driver off ([`Git::without_drivers`]): a merge runs a
    /// merge driver the attributes name, and a question is no occasion to.
    /// Never for a merge whose result is then committed: that one's objects
    /// are the commit's. `None` when the scratch directory cannot be made.
    ///
    /// The directory is beside the object directory, in the repository,
    /// because the git that writes into it is the host's, which inside the
    /// Flatpak does not see the sandbox's own temporary directory.
    pub fn with_scratch_objects<T>(&self, question: impl FnOnce(&Git) -> T) -> Option<T> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let objects = self
            .text(&[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ])
            .ok()?;
        let objects = PathBuf::from(objects);
        let scratch = objects.parent()?.join(format!(
            "taste-merge.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&scratch).ok()?;
        let git = self
            .clone()
            .without_drivers()
            .env("GIT_OBJECT_DIRECTORY", &scratch.to_string_lossy())
            .env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                &objects.to_string_lossy(),
            );
        let answer = question(&git);
        let _ = std::fs::remove_dir_all(&scratch);
        Some(answer)
    }
}

/// Whether this process is inside the Flatpak's sandbox.
pub(crate) fn sandboxed() -> bool {
    Path::new("/.flatpak-info").exists()
}

thread_local! {
    /// The confinement every git made on this thread runs in, while
    /// [`confined`] is running its question.
    static CONFINED: RefCell<Option<Arc<Confinement>>> = const { RefCell::new(None) };
}

/// A git that reads one folder's repository and nothing else of the user's.
#[derive(Debug)]
struct Confinement {
    /// The program run: one in this process's own world, never
    /// `flatpak-spawn --host`, whose git would run outside the confinement
    /// (and whose D-Bus a confined process could not reach anyway).
    git: PathBuf,
    policy: taste_confine::Policy,
}

impl Confinement {
    fn command(&self, argv: &[String], env: Vec<(String, String)>) -> Command {
        let mut command = Command::new(&self.git);
        command.args(argv).env_clear().envs(env);
        // No home to read config, ignores, or attributes from: each of
        // those is the machine's, and the confinement refuses them anyway,
        // which git reports as a warning a missing file does not earn.
        command
            .env("HOME", "/nonexistent")
            .env("XDG_CONFIG_HOME", "/nonexistent")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("PATH", "/usr/bin:/bin");
        if let Err(e) = taste_confine::confine(&mut command, &self.policy) {
            tracing::warn!("a git on a folder not yet placed could not be confined: {e:#}");
            // Refused rather than run unconfined: the child fails before
            // its exec, and the caller sees an error.
            // SAFETY: allocates nothing; an error of a bare kind is a
            // constant.
            unsafe {
                command.pre_exec(|| Err(std::io::ErrorKind::PermissionDenied.into()));
            }
        }
        command
    }
}

/// Run `question` with every git it makes on this thread confined to the
/// repository of `folder`: read beneath the folder, its repository's own
/// directory where a `.git` file names one elsewhere, and the IDE's private
/// repository for a folder without git; read and execute git itself and
/// the system it loads; write nothing, anywhere; no socket and no network
/// (`taste_confine`). What a repository's config could make git do beyond
/// reading it — a hook, a filter, an fsmonitor, an `include.path` aimed at
/// a key — the constraints above turn off, and the kernel refuses whatever
/// they miss.
///
/// Fails, running nothing, where git cannot be confined: a kernel without
/// Landlock ABI 3, a Flatpak built without its own git (the GNOME runtime
/// carries none, and the host's is reached only by `flatpak-spawn`, so the
/// manifest bundles one), or a folder inside a larger repository, whose
/// git would read the larger one. A repository whose config includes a
/// file outside it is refused by git itself, which cannot read the
/// include: the question fails, and nothing outside is read.
pub fn confined<T>(folder: &Path, question: impl FnOnce() -> T) -> Result<T> {
    let confinement = Arc::new(confinement_for(folder)?);
    struct Restore(Option<Arc<Confinement>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CONFINED.with(|c| *c.borrow_mut() = previous);
        }
    }
    let _restore = Restore(CONFINED.with(|c| c.borrow_mut().replace(confinement)));
    Ok(question())
}

/// Whether [`confined`] could confine a git for `folder`, and why not.
pub fn can_confine(folder: &Path) -> Result<()> {
    confinement_for(folder).map(|_| ())
}

/// Whether this thread is inside [`confined`].
pub fn confining() -> bool {
    CONFINED.with(|c| c.borrow().is_some())
}

fn confinement_for(folder: &Path) -> Result<Confinement> {
    match taste_confine::landlock_abi() {
        Some(abi) if abi >= 3 => {}
        Some(abi) => bail!("this kernel's Landlock is ABI {abi}; confining git needs ABI 3"),
        None => bail!("this kernel has no Landlock, so git cannot be confined"),
    }
    let (git, exec_git) = confinable_git()?;
    let mut policy = taste_confine::Policy::for_program(&git)?;
    if let Some(exec_git) = exec_git.filter(|e| *e != git) {
        policy.exec.push(exec_git);
    }
    policy.read.extend(folder_reads(folder)?);
    // Its own children's null stdin and stdout: git opens it for both.
    policy.devices.push(PathBuf::from("/dev/null"));
    // Address space, not memory: git maps pack windows of a gigabyte.
    policy.memory = 32 << 30;
    Ok(Confinement { git, policy })
}

/// What a confined git on `folder` may read: the folder, and the
/// repository's own directories where a `.git` file puts them elsewhere —
/// read here from the files themselves, since asking git would be asking
/// an unconfined one.
fn folder_reads(folder: &Path) -> Result<Vec<PathBuf>> {
    let folder = folder
        .canonicalize()
        .with_context(|| format!("reading {}", folder.display()))?;
    let mut reads = vec![folder.clone()];
    if let Some(above) = folder
        .ancestors()
        .skip(1)
        .find(|dir| dir.join(".git").symlink_metadata().is_ok())
    {
        if folder.join(".git").symlink_metadata().is_err() {
            bail!(
                "{} is inside the repository at {}, which a git confined to the folder cannot \
                 read",
                folder.display(),
                above.display()
            );
        }
    }
    let dot = folder.join(".git");
    if dot.is_file() {
        let text =
            std::fs::read_to_string(&dot).with_context(|| format!("reading {}", dot.display()))?;
        if let Some(named) = text.lines().find_map(|l| l.strip_prefix("gitdir:")) {
            let git_dir = folder.join(named.trim());
            if let Ok(common) = std::fs::read_to_string(git_dir.join("commondir")) {
                reads.push(git_dir.join(common.trim()));
            }
            reads.push(git_dir);
        }
    }
    // The IDE's own repository for a folder without git, found by name:
    // `private::find_private` would ask an unconfined git first.
    if let Some(private) = folder
        .ancestors()
        .filter_map(crate::private::private_dir)
        .find(|dir| dir.join("HEAD").exists())
    {
        reads.push(private);
    }
    Ok(reads)
}

/// The git a confined command runs, and the one beneath its exec path,
/// which git runs for a submodule: inside the Flatpak the app's own, and
/// on a host the first on `PATH`.
fn confinable_git() -> Result<(PathBuf, Option<PathBuf>)> {
    static FOUND: OnceLock<std::result::Result<(PathBuf, Option<PathBuf>), String>> =
        OnceLock::new();
    FOUND
        .get_or_init(|| {
            let git = if sandboxed() {
                Some(PathBuf::from("/app/bin/git")).filter(|git| git.is_file())
            } else {
                std::env::var_os("PATH").and_then(|path| {
                    std::env::split_paths(&path)
                        .map(|dir| dir.join("git"))
                        .find(|git| git.is_file())
                })
            };
            let git = git
                .ok_or_else(|| {
                    if sandboxed() {
                        "this Flatpak was built without its own git to confine".to_string()
                    } else {
                        "no git on PATH".to_string()
                    }
                })?
                .canonicalize()
                .map_err(|e| format!("finding git: {e}"))?;
            // Asked of no repository, from the root, with nothing of the
            // environment: it reads no config.
            let exec_path = Command::new(&git)
                .arg("--exec-path")
                .env_clear()
                .current_dir("/")
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()));
            let exec_git = exec_path
                .map(|dir| dir.join("git"))
                .and_then(|git| git.canonicalize().ok());
            Ok((git, exec_git))
        })
        .clone()
        .map_err(|e| anyhow!(e))
}

/// Git failing where a test says, as it does on a full disk or with a
/// lock held: exit 128, a reason on stderr, and nothing done. What the
/// sync's simulation uses to find a failure read as an answer.
#[cfg(feature = "faults")]
pub mod faults {
    use std::cell::RefCell;

    /// Whether the git about to run, by its arguments, is to fail.
    type Fault = Box<dyn Fn(&str) -> bool>;

    thread_local! {
        static FAULT: RefCell<Option<Fault>> = const { RefCell::new(None) };
    }

    /// Run `body` with each git this thread starts asked of `fault` first.
    pub fn during<T>(fault: impl Fn(&str) -> bool + 'static, body: impl FnOnce() -> T) -> T {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                FAULT.with(|f| f.borrow_mut().take());
            }
        }
        FAULT.with(|f| *f.borrow_mut() = Some(Box::new(fault)));
        let _clear = Clear;
        body()
    }

    pub(super) fn due<S: AsRef<str>>(args: &[S]) -> bool {
        FAULT.with(|f| {
            f.borrow().as_ref().is_some_and(|fault| {
                let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
                fault(&args.join(" "))
            })
        })
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    //! Repositories made by `git` itself, in each object format the IDE
    //! reads, for the tests that hold an operation to both.

    use super::*;

    /// The formats every migrated operation is tested in.
    pub const FORMATS: [&str; 2] = ["sha1", "sha256"];

    /// A repository on `main` in `format`, with one commit of `README.md`.
    pub fn repository(format: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let git = Git::at(dir.path()).author("t", "t@example.invalid");
        git.run(&["init", "-q", &format!("--object-format={format}")])
            .unwrap();
        std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
        git.run(&["add", "README.md"]).unwrap();
        git.run(&["commit", "-q", "-m", "Initial commit"]).unwrap();
        dir
    }

    /// [`repository`] with two branches off its first commit, each changing
    /// a file of its own and `both.txt` unlike the other, so a merge of the
    /// two writes a tree, a merged blob, and a conflict: `main`'s tip and
    /// `other`'s, as `(main, other)`.
    pub fn diverged(format: &str) -> (tempfile::TempDir, String, String) {
        let dir = repository(format);
        let git = Git::at(dir.path()).author("t", "t@example.invalid");
        let commit = |files: &[(&str, &str)]| {
            for (name, text) in files {
                std::fs::write(dir.path().join(name), text).unwrap();
                git.run(&["add", name]).unwrap();
            }
            git.run(&["commit", "-q", "-m", files[0].0]).unwrap();
            git.text(&["rev-parse", "HEAD"]).unwrap()
        };
        commit(&[("both.txt", "one\ntwo\nthree\n")]);
        git.run(&["branch", "other"]).unwrap();
        let main = commit(&[("mine.txt", "mine\n"), ("both.txt", "one\nTWO\nthree\n")]);
        git.run(&["checkout", "-q", "other"]).unwrap();
        let other = commit(&[("theirs.txt", "theirs\n"), ("both.txt", "one\n2\nthree\n")]);
        git.run(&["checkout", "-q", "main"]).unwrap();
        (dir, main, other)
    }

    /// How many objects the repository holds, loose and packed.
    pub fn object_count(dir: &Path) -> u64 {
        let counts = Git::at(dir).text(&["count-objects", "-v"]).unwrap();
        counts
            .lines()
            .filter_map(|line| line.split_once(": "))
            .filter(|(key, _)| matches!(*key, "count" | "in-pack"))
            .map(|(_, value)| value.parse::<u64>().unwrap())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    /// Whether this kernel confines, which the devcontainer's does; a
    /// test of the confinement says so and passes where it cannot.
    fn confines() -> bool {
        let ok = taste_confine::landlock_abi().is_some_and(|abi| abi >= 3);
        if !ok {
            eprintln!("no Landlock ABI 3 here: the confinement is not tested");
        }
        ok
    }

    /// A confined git answers what the tree asks — the status, the branch,
    /// the head — in either object format.
    #[test]
    fn a_confined_git_reads_the_folder() {
        if !confines() {
            return;
        }
        for format in FORMATS {
            let repo = repository(format);
            std::fs::write(repo.path().join("README.md"), "changed\n").unwrap();
            std::fs::write(repo.path().join("new"), "new\n").unwrap();
            let (status, branch) = confined(repo.path(), || {
                assert!(confining());
                let git = Git::at(repo.path());
                (
                    git.text(&["status", "--porcelain"]).unwrap(),
                    git.text(&["branch", "--show-current"]).unwrap(),
                )
            })
            .unwrap();
            assert!(!confining());
            assert_eq!(status, " M README.md\n?? new", "{format}");
            assert_eq!(branch, "main");
        }
    }

    /// Nothing a confined git does writes: a commit is refused, and the
    /// repository is as it was.
    #[test]
    fn a_confined_git_writes_nothing() {
        if !confines() {
            return;
        }
        let repo = repository("sha1");
        let git = Git::at(repo.path()).author("t", "t@example.invalid");
        let head = git.text(&["rev-parse", "HEAD"]).unwrap();
        std::fs::write(repo.path().join("b"), "b\n").unwrap();
        let tried = confined(repo.path(), || {
            git.run(&["add", "b"])
                .and_then(|_| git.run(&["commit", "-q", "-m", "b"]))
        })
        .unwrap();
        assert!(tried.is_err(), "a confined git wrote");
        assert_eq!(git.text(&["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(git.text(&["status", "--porcelain"]).unwrap(), "?? b");
    }

    /// What the repository's config points at outside the folder is not
    /// read: an `include.path` aimed at a file of the user's gives git
    /// nothing of it.
    #[test]
    fn a_confined_git_reads_nothing_outside_the_folder() {
        if !confines() {
            return;
        }
        let repo = repository("sha1");
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, "[user]\n\tname = SECRET\n").unwrap();
        let git = Git::at(repo.path());
        git.run(&["config", "include.path", &secret.to_string_lossy()])
            .unwrap();
        assert_eq!(git.text(&["config", "user.name"]).unwrap(), "SECRET");
        let read = confined(repo.path(), || {
            git.output(&["config", "user.name"], None).unwrap()
        })
        .unwrap();
        assert!(
            !String::from_utf8_lossy(&read.stdout).contains("SECRET"),
            "a confined git read a file outside the folder"
        );
    }

    /// A folder inside a larger repository is refused: its git would read
    /// the larger one.
    #[test]
    fn a_folder_inside_a_larger_repository_is_not_confined() {
        let repo = repository("sha1");
        let inner = repo.path().join("inner");
        std::fs::create_dir(&inner).unwrap();
        assert!(can_confine(&inner).is_err());
    }

    #[test]
    fn a_repository_in_either_format_answers() {
        for format in FORMATS {
            let repo = repository(format);
            let git = Git::at(repo.path());
            assert_eq!(git.object_format().unwrap(), format);
            let head = git.text(&["rev-parse", "HEAD"]).unwrap();
            assert_eq!(head.len(), if format == "sha1" { 40 } else { 64 });
            assert_eq!(git.text(&["branch", "--show-current"]).unwrap(), "main");
        }
    }

    /// A hook the repository has does not run, and nothing of a global
    /// config reaches a command: the author is the one passed.
    #[test]
    fn a_repositorys_hooks_do_not_run_and_the_author_is_the_one_given() {
        let repo = repository("sha1");
        let marker = repo.path().join("hook-ran");
        let hook = repo.path().join(".git/hooks/pre-commit");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let git = Git::at(repo.path()).author("nobody", "nobody@localhost");
        std::fs::write(repo.path().join("b"), "b\n").unwrap();
        git.run(&["add", "b"]).unwrap();
        git.run(&["commit", "-q", "-m", "b"]).unwrap();
        assert!(!marker.exists(), "the pre-commit hook ran");
        assert_eq!(
            git.text(&["log", "-1", "--format=%an <%ae>"]).unwrap(),
            "nobody <nobody@localhost>"
        );
    }

    /// The machine's own config does not reach a command: a home whose
    /// `.gitconfig` names someone is not who a repository's config says.
    #[test]
    fn the_machines_config_is_not_read() {
        let repo = repository("sha256");
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(".gitconfig"),
            "[user]\n\tname = Leaked\n[alias]\n\tst = status\n",
        )
        .unwrap();
        let git = Git::at(repo.path()).env("HOME", &home.path().to_string_lossy());
        assert!(git.text(&["config", "user.name"]).is_err());
        assert!(git.run(&["st"]).is_err(), "an alias of the machine's ran");
    }

    /// Every filter the config names comes back with no command and not
    /// required, and every merge driver as `false`, a dotted name's
    /// included, while a repository naming none is left as it was.
    #[test]
    fn every_filter_and_merge_driver_is_turned_off() {
        for format in FORMATS {
            let repo = repository(format);
            let git = Git::at(repo.path());
            assert!(git.clone().without_drivers().env.is_empty(), "{format}");
            for (key, value) in [
                ("filter.evil.clean", "touch x"),
                ("filter.evil.required", "true"),
                ("filter.lfs.process", "git-lfs filter-process"),
                ("merge.evil.driver", "touch %A"),
                ("merge.with.dots.driver", "touch %A"),
            ] {
                git.run(&["config", key, value]).unwrap();
            }
            let off = git.without_drivers();
            for (key, value) in [
                ("filter.evil.clean", ""),
                ("filter.evil.smudge", ""),
                ("filter.evil.required", "false"),
                ("filter.lfs.process", ""),
                ("filter.lfs.required", "false"),
                ("merge.evil.driver", "false"),
                ("merge.with.dots.driver", "false"),
            ] {
                assert_eq!(off.text(&["config", key]).unwrap(), value, "{key}");
            }
        }
    }

    /// A merge asked inside the scratch directory writes its tree where the
    /// question can read it, and leaves the repository with the objects it
    /// had, the scratch directory gone with them.
    #[test]
    fn a_merge_asked_as_a_question_writes_nothing_into_the_repository() {
        for format in FORMATS {
            let (repo, main, other) = diverged(format);
            let before = object_count(repo.path());
            let git = Git::at(repo.path());
            let (tree, kind) = git
                .with_scratch_objects(|git| {
                    let out = git
                        .output(&["merge-tree", "--write-tree", &main, &other], None)
                        .unwrap();
                    assert_eq!(out.status.code(), Some(1), "a conflict ({format})");
                    let tree = String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .next()
                        .unwrap()
                        .to_string();
                    let kind = git.text(&["cat-file", "-t", &tree]).unwrap();
                    (tree, kind)
                })
                .unwrap();
            assert_eq!(kind, "tree");
            assert_eq!(object_count(repo.path()), before, "{format}");
            assert!(git.text(&["cat-file", "-t", &tree]).is_err());
            let left: Vec<_> = std::fs::read_dir(repo.path().join(".git"))
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("taste-merge.")
                })
                .collect();
            assert!(left.is_empty(), "the scratch directory was left");
        }
    }

    /// A command that wants an editor fails, rather than waiting on one.
    #[test]
    fn a_command_that_wants_an_editor_fails() {
        let repo = repository("sha1");
        let git = Git::at(repo.path()).author("t", "t@example.invalid");
        assert!(git.run(&["commit", "--amend"]).is_err());
    }
}
