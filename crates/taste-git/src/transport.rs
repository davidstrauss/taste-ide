//! A submodule on its parent's host is fetched the way the parent is.
//!
//! A repository cloned over HTTPS from github.com often has submodules
//! whose `.gitmodules` names them over SSH (`git@github.com:org/lib`), or
//! the other way round, because whoever added them used their own habit.
//! The user's keys answer the scheme the parent uses — that is the one
//! they cloned with — so a submodule on the other scheme asks for
//! credentials they may not have set up here, or for a key touch the
//! parent never needed. So every fetch the IDE makes of a submodule, the
//! parent's own fetch that reaches into them, and the parent's push that
//! takes their commits along, carries git's `url.<base>.insteadOf`
//! rewrites from the parent's URL: on the parent's host, the other scheme
//! is reached as the parent's (David, 2026-10-14: "if the parent repo uses
//! HTTPS to github.com, have submodules use that, too, even if they are set
//! to use SSH. Do the same in the other direction"; 2026-10-15: "I want
//! pushes to use the same rewrite"). The parent's own remotes on that host
//! follow it too. A rewrite given on the command line, not written to any
//! config, so `.gitmodules` and the user's own settings stay as they are.
//!
//! **The URL a fetch or a push contacts is read here, with the user's
//! config.** The fetch and the push run with the user's keys, credential
//! helpers, and `url.<base>.insteadOf` and `pushInsteadOf` rules, so the
//! URL they reach is the one the user's `~/.gitconfig` makes of the
//! remote's — which the constrained runner (`crate::cli`), reading no
//! machine config, cannot see. Every question the IDE asks about where a
//! fetch or a push goes — the keys it offers, whether a key wants a touch,
//! the askpass, the scheme the submodules are aligned to — is answered by
//! [`UserGit`], which reads the user's config as the transport does
//! (David, 2026-12-06). It asks git only what a remote's URL is, which
//! runs nothing a config names and contacts no network.

use std::process::{Command, Stdio};

/// How a URL reaches its remote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Https,
    Ssh,
}

/// A remote URL as far as the rewrite needs it: its scheme, its host
/// (lowercase, without a port or a user), and the prefix every URL of that
/// remote's host shares — the part a rewrite replaces.
#[derive(Debug, PartialEq, Eq)]
struct Remote {
    scheme: Scheme,
    host: String,
    prefix: String,
}

fn parse(url: &str) -> Option<Remote> {
    let url = url.trim();
    if let Some((scheme, rest)) = url.split_once("://") {
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "https" | "http" => Scheme::Https,
            "ssh" | "git+ssh" | "ssh+git" => Scheme::Ssh,
            _ => return None,
        };
        let authority = rest.split('/').next()?;
        let host = authority.rsplit('@').next()?.split(':').next()?;
        if host.is_empty() {
            return None;
        }
        return Some(Remote {
            scheme,
            host: host.to_ascii_lowercase(),
            prefix: format!("{}/", &url[..url.len() - rest.len() + authority.len()]),
        });
    }
    if !crate::presence::is_ssh_url(url) {
        return None;
    }
    // scp-like: `[user@]host:path`.
    let (authority, _) = url.split_once(':')?;
    let host = authority.rsplit('@').next()?;
    Some(Remote {
        scheme: Scheme::Ssh,
        host: host.to_ascii_lowercase(),
        prefix: format!("{authority}:"),
    })
}

/// The prefixes a URL on `host` in the other scheme starts with, as
/// `.gitmodules` files write them: `git@host:` and `ssh://git@host/` for
/// SSH, `https://host/` for HTTPS.
fn other_prefixes(parent: &Remote) -> Vec<String> {
    let host = &parent.host;
    let others = match parent.scheme {
        Scheme::Https => vec![
            format!("git@{host}:"),
            format!("ssh://git@{host}/"),
            format!("ssh://{host}/"),
        ],
        Scheme::Ssh => vec![format!("https://{host}/"), format!("http://{host}/")],
    };
    others
        .into_iter()
        .filter(|other| *other != parent.prefix)
        .collect()
}

/// The `-c url.<base>.insteadOf=<other>` arguments that fetch a URL on
/// `parent_url`'s host the way `parent_url` is fetched, to go before a git
/// subcommand; empty for a parent that is not on a host (a local path) or
/// not over HTTPS or SSH.
pub fn align_args(parent_url: Option<&str>) -> Vec<String> {
    let Some(parent) = parent_url.and_then(parse) else {
        return Vec::new();
    };
    other_prefixes(&parent)
        .into_iter()
        .flat_map(|other| {
            [
                "-c".to_string(),
                format!("url.{}.insteadOf={other}", parent.prefix),
            ]
        })
        .collect()
}

/// `url` as [`align_args`] has git fetch it: on `parent_url`'s host in the
/// other scheme, rewritten to the parent's; otherwise as it is. What the
/// credentials for a submodule's fetch are chosen by.
pub fn aligned(parent_url: Option<&str>, url: &str) -> String {
    let Some(parent) = parent_url.and_then(parse) else {
        return url.to_string();
    };
    other_prefixes(&parent)
        .into_iter()
        .find_map(|other| {
            url.strip_prefix(other.as_str())
                .map(|rest| format!("{}{rest}", parent.prefix))
        })
        .unwrap_or_else(|| url.to_string())
}

/// A repository's remotes as the transport reaches them: git run with the
/// user's own config — the system's, `~/.gitconfig`, and
/// `$XDG_CONFIG_HOME/git/config` — beside the repository's, as the fetch and
/// the push run it. This is the one place outside the transport's own
/// commands where the machine's config is read, on purpose (David,
/// 2026-12-06: the IDE's reads of a remote's URL see the rewrites the
/// user's config makes, since the URL a fetch contacts is the one the keys
/// are chosen for). Nothing but URLs is asked, so nothing of that config
/// runs or reaches a project.
pub struct UserGit {
    /// How the command names the repository: `-C <workdir>`, or
    /// `--git-dir … --work-tree …` for a private one.
    prefix: Vec<String>,
    /// Variables set over the inherited environment: a test's own `HOME`.
    env: Vec<(String, String)>,
}

impl UserGit {
    /// The repository a command line names with `prefix`.
    pub fn new(prefix: Vec<String>) -> Self {
        Self {
            prefix,
            env: Vec::new(),
        }
    }

    /// One more variable for every command, such as a test's `HOME`.
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_string(), value.to_string()));
        self
    }

    /// The URL a fetch from `remote` contacts — a configured remote's name,
    /// or a URL a branch names directly — with every `insteadOf` applied
    /// (`git ls-remote --get-url`). A name that is neither comes back as it
    /// is, which is what a fetch would try.
    pub fn fetch_url(&self, remote: &str) -> Option<String> {
        if remote.is_empty() || remote.starts_with('-') {
            return None;
        }
        self.text(&["ls-remote", "--get-url", remote])
            .filter(|url| !url.is_empty())
    }

    /// The URL a push to `remote` contacts: a configured remote's push URL,
    /// with `pushInsteadOf` applied ahead of `insteadOf` as `git push` does
    /// (`git remote get-url --push`). For a URL a branch names directly,
    /// which `remote get-url` does not take, the same rule applied here:
    /// the longest `pushInsteadOf` prefix the URL starts with, else the
    /// fetch's rewrite.
    pub fn push_url(&self, remote: &str, named: bool) -> Option<String> {
        if remote.is_empty() || remote.starts_with('-') {
            return None;
        }
        if named {
            return self
                .text(&["remote", "get-url", "--push", "--", remote])
                .filter(|url| !url.is_empty());
        }
        self.push_rewrite(remote).or_else(|| self.fetch_url(remote))
    }

    /// Every configured remote's fetch URL, as `git remote -v` gives them
    /// under the user's config: what a `fetch --all` contacts.
    pub fn fetch_urls(&self) -> Vec<String> {
        let Some(listing) = self.text(&["remote", "-v"]) else {
            return Vec::new();
        };
        listing
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter_map(|(_, rest)| rest.strip_suffix(" (fetch)"))
            .map(str::to_string)
            .collect()
    }

    /// `url` with the longest `url.<base>.pushInsteadOf` prefix it starts
    /// with replaced by its base, git's rule for a push to a URL
    /// (`remote.c`'s `alias_url`); `None` when no rule matches.
    fn push_rewrite(&self, url: &str) -> Option<String> {
        let listing = self.raw(&["config", "-z", "--get-regexp", r"^url\..*\.pushinsteadof$"])?;
        let mut best: Option<(usize, String)> = None;
        for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let entry = String::from_utf8_lossy(entry);
            let Some((key, prefix)) = entry.split_once('\n') else {
                continue;
            };
            let Some(base) = key
                .strip_prefix("url.")
                .and_then(|rest| rest.strip_suffix(".pushinsteadof"))
            else {
                continue;
            };
            if url.starts_with(prefix) && best.as_ref().is_none_or(|(len, _)| prefix.len() > *len) {
                best = Some((prefix.len(), format!("{base}{}", &url[prefix.len()..])));
            }
        }
        best.map(|(_, url)| url)
    }

    /// Run `args` and return what it printed, trimmed; `None` when git
    /// failed or could not be run.
    fn text(&self, args: &[&str]) -> Option<String> {
        let out = self.raw(args)?;
        Some(String::from_utf8_lossy(&out).trim().to_string())
    }

    fn raw(&self, args: &[&str]) -> Option<Vec<u8>> {
        let out = self
            .command(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    }

    /// The command for `args`: the host's git as the transport runs it,
    /// with the user's config read and nothing a repository names run.
    fn command(&self, args: &[&str]) -> Command {
        let mut argv: Vec<String> = Vec::new();
        for setting in [
            "core.hooksPath=/dev/null",
            "core.fsmonitor=false",
            "protocol.ext.allow=never",
        ] {
            argv.push("-c".into());
            argv.push(setting.into());
        }
        argv.extend(self.prefix.iter().cloned());
        argv.extend(args.iter().map(|a| a.to_string()));
        let mut env: Vec<(String, String)> = [
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_OPTIONAL_LOCKS", "0"),
            ("LC_ALL", "C"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        env.extend(self.env.iter().cloned());
        if crate::cli::sandboxed() {
            // The host's git, whose home is the user's: the config the
            // transport reads is the one there.
            let mut command = Command::new("flatpak-spawn");
            command.arg("--host");
            for (key, value) in &env {
                command.arg(format!("--env={key}={value}"));
            }
            command.arg("git").args(&argv);
            command
        } else {
            let mut command = Command::new("git");
            command.args(&argv).envs(env);
            command
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The URL a fetch and a push contact is the one the user's config
    /// makes of the remote's, `insteadOf` and `pushInsteadOf` both, read
    /// from a home of the test's own — never the machine's — while the
    /// constrained runner, which reads no machine config, sees the remote's
    /// URL as the repository writes it.
    #[test]
    fn the_url_a_fetch_or_push_contacts_follows_the_users_rewrites() {
        for format in crate::cli::fixtures::FORMATS {
            let repo = crate::cli::fixtures::repository(format);
            let home = tempfile::tempdir().unwrap();
            let xdg = home.path().join("xdg");
            std::fs::create_dir_all(xdg.join("git")).unwrap();
            std::fs::write(
                xdg.join("git/config"),
                "[url \"https://example.com/\"]\n\tinsteadOf = gh:\n",
            )
            .unwrap();
            std::fs::write(
                home.path().join(".gitconfig"),
                "[url \"ssh://git@example.com/\"]\n\tpushInsteadOf = https://example.com/\n",
            )
            .unwrap();
            let git = crate::cli::Git::exactly(repo.path(), None);
            git.run(&["remote", "add", "origin", "gh:org/repo"])
                .unwrap();
            git.run(&["remote", "add", "fork", "https://example.com/me/repo"])
                .unwrap();
            let user = UserGit::new(vec!["-C".into(), repo.path().display().to_string()])
                .env("HOME", &home.path().to_string_lossy())
                .env("XDG_CONFIG_HOME", &xdg.to_string_lossy())
                .env("GIT_CONFIG_NOSYSTEM", "1");

            assert_eq!(
                user.fetch_url("origin").as_deref(),
                Some("https://example.com/org/repo"),
                "{format}"
            );
            // `pushInsteadOf` is matched against the URL as written, which
            // `gh:` is not: the push goes where the fetch does.
            assert_eq!(
                user.push_url("origin", true).as_deref(),
                Some("https://example.com/org/repo")
            );
            assert_eq!(
                user.fetch_url("fork").as_deref(),
                Some("https://example.com/me/repo")
            );
            assert_eq!(
                user.push_url("fork", true).as_deref(),
                Some("ssh://git@example.com/me/repo")
            );
            assert_eq!(
                user.fetch_urls(),
                [
                    "https://example.com/me/repo",
                    "https://example.com/org/repo"
                ]
            );

            // A URL a branch names directly is rewritten by the same rules,
            // and a push to the fork's URL goes where git sends the fork's.
            assert_eq!(
                user.fetch_url("gh:a/b").as_deref(),
                Some("https://example.com/a/b")
            );
            assert_eq!(
                user.push_url("https://example.com/me/repo", false),
                user.push_url("fork", true)
            );
            assert_eq!(
                user.push_url("gh:a/b", false).as_deref(),
                Some("https://example.com/a/b")
            );
            assert_eq!(user.fetch_url(""), None);
            assert_eq!(user.push_url("--upload-pack=x", false), None);

            // The runner reads none of it.
            let constrained = git
                .env("HOME", &home.path().to_string_lossy())
                .env("XDG_CONFIG_HOME", &xdg.to_string_lossy());
            assert_eq!(
                constrained.text(&["remote", "get-url", "origin"]).unwrap(),
                "gh:org/repo"
            );
        }
    }

    #[test]
    fn urls_are_read_for_their_scheme_host_and_prefix() {
        let remote = |scheme, host: &str, prefix: &str| {
            Some(Remote {
                scheme,
                host: host.into(),
                prefix: prefix.into(),
            })
        };
        assert_eq!(
            parse("https://github.com/org/repo.git"),
            remote(Scheme::Https, "github.com", "https://github.com/")
        );
        assert_eq!(
            parse("https://me@GitHub.com:8443/org/repo"),
            remote(Scheme::Https, "github.com", "https://me@GitHub.com:8443/")
        );
        assert_eq!(
            parse("git@github.com:org/repo.git"),
            remote(Scheme::Ssh, "github.com", "git@github.com:")
        );
        assert_eq!(
            parse("ssh://git@gitlab.example.com:2222/org/repo"),
            remote(
                Scheme::Ssh,
                "gitlab.example.com",
                "ssh://git@gitlab.example.com:2222/"
            )
        );
        assert_eq!(parse("/srv/repo.git"), None);
        assert_eq!(parse("../lib.git"), None);
        assert_eq!(parse("file:///srv/repo.git"), None);
    }

    /// An HTTPS parent fetches its host's SSH submodules over HTTPS, and
    /// an SSH parent its host's HTTPS ones over SSH; another host's, and
    /// the parent's own scheme, are left as they are.
    #[test]
    fn a_submodule_on_the_parents_host_takes_the_parents_scheme() {
        let https = Some("https://github.com/org/deck.git");
        assert_eq!(
            aligned(https, "git@github.com:org/template.git"),
            "https://github.com/org/template.git"
        );
        assert_eq!(
            aligned(https, "ssh://git@github.com/org/template.git"),
            "https://github.com/org/template.git"
        );
        assert_eq!(
            aligned(https, "git@gitlab.com:org/template.git"),
            "git@gitlab.com:org/template.git"
        );
        assert_eq!(
            aligned(https, "https://github.com/org/template.git"),
            "https://github.com/org/template.git"
        );
        let ssh = Some("git@github.com:org/deck.git");
        assert_eq!(
            aligned(ssh, "https://github.com/org/template.git"),
            "git@github.com:org/template.git"
        );
        assert_eq!(
            aligned(ssh, "ssh://git@github.com/org/template.git"),
            "ssh://git@github.com/org/template.git"
        );
        assert_eq!(aligned(None, "git@github.com:x"), "git@github.com:x");
        assert_eq!(
            align_args(https)[..2],
            [
                "-c".to_string(),
                "url.https://github.com/.insteadOf=git@github.com:".to_string()
            ]
        );
        assert!(align_args(Some("/srv/deck.git")).is_empty());
    }

    /// The rewrite as git applies it: a submodule whose `.gitmodules`
    /// names it by a URL that does not exist is cloned from the one the
    /// rewrite turns it into.
    #[test]
    fn git_clones_a_submodule_through_the_rewrite() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let git = |cwd: &std::path::Path, args: &[&str]| {
            let out = Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_ALLOW_PROTOCOL", "file")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "lib"]);
        std::fs::write(root.join("lib/lib.txt"), "lib\n").unwrap();
        git(&root.join("lib"), &["add", "-A"]);
        git(&root.join("lib"), &["commit", "-q", "-m", "lib"]);
        git(root, &["init", "-q", "-b", "main", "parent"]);
        let parent = root.join("parent");
        git(
            &parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                root.join("lib").to_str().unwrap(),
                "lib",
            ],
        );
        // What `.gitmodules` says now: SSH to a host, which this test
        // cannot reach.
        git(
            &parent,
            &[
                "config",
                "-f",
                ".gitmodules",
                "submodule.lib.url",
                "git@example.com:lib",
            ],
        );
        git(&parent, &["commit", "-qam", "lib over ssh"]);
        git(root, &["clone", "-q", parent.to_str().unwrap(), "folder"]);
        // The rewrite under test, with the parent's "host" a local path:
        // `file://` stands in for HTTPS, which a test has no server for.
        let base = format!("file://{}/", root.display());
        let mut args = vec![
            "-c".to_string(),
            format!("url.{base}.insteadOf=git@example.com:"),
        ];
        args.extend(
            ["submodule", "update", "--init", "--", "lib"]
                .iter()
                .map(|s| s.to_string()),
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        git(&root.join("folder"), &args);
        assert_eq!(
            std::fs::read_to_string(root.join("folder/lib/lib.txt")).unwrap(),
            "lib\n"
        );
    }
}
