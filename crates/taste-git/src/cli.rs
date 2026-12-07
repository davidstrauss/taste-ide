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

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};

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
    /// there is one.
    pub fn command<S: AsRef<str>>(&self, args: &[S]) -> Command {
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

        if sandboxed() {
            let mut command = Command::new("flatpak-spawn");
            command.arg("--host");
            for (key, value) in &env {
                command.arg(format!("--env={key}={value}"));
            }
            command.arg("git").args(&argv);
            command
        } else {
            let mut command = Command::new("git");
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
