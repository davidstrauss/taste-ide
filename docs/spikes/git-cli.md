# Spike: the host's git through the `git` command, not libgit2

A plan, written 2026-12-06, for a migration under way. No measurement
here; every fact about the code names the file it was read from.

**Conclusion up front: every git operation the IDE runs on this host —
the folder you opened, which is Personal's peer, and the IDE's private
repositories — goes through one hardened `git` runner instead of
libgit2, method by method behind the API `taste_git::GitWorkspace`
already has, so callers do not change; each batch's tests run against a
SHA-1 and a SHA-256 repository; and libgit2 leaves the build when the
last method has moved.**

## Why

A clone in SHA-256 (`extensions.objectformat = sha256`, which a GitHub
repository in that format clones to) does not open in libgit2 1.9, which
reads SHA-1 only; git2's `unstable-sha256` is experimental, and was not
the choice (David, 2026-12-06: "dropping anything that couldn't support
those repos and just using git CLI"). libgit2's refusal read as "no
repository": the file tree offered Initialize Repository over a fresh
clone, and placement gave the folder a private stand-in repository and
seeded Personal's checkout in the VM from that one-commit history instead
of the user's. Two changes stand until this one is done:

- `taste_git::private::unreadable_repository` tells a repository libgit2
  cannot open apart from a folder without git: such a folder is never
  given a private repository, an old stand-in is not found, and
  `place_primary` refuses it with the reason.
- The file tree shows no git for Personal until its checkout is in the
  VM (`FileTree::apply_awaiting`; David: "I would hold off on showing git
  status until it can all run in the VM").

When the last method has moved, the first goes: a SHA-256 repository is
then one like any other, and what is locked out is only what `git`
itself refuses.

## What stays on this host, and on what terms

The VM side already runs `git` (`taste_devcontainer::worktree`, the
keeper). The host keeps what the boundary puts there: the folder, its
refs, and the fetch and push that carry the user's keys. David,
2026-12-06: "as long as the operations on the host are pretty
constrained (no arbitrary code or file access the project specifies,
it's okay to keep those operations on the host."

So the runner, `taste_git::cli`, is the one way a host git command is
made, and it is constrained the same way every time:

- **Which git.** The host's: `git` directly, or `flatpak-spawn --host git`
  inside the Flatpak (the GNOME runtime carries none), as
  `taste_core::podman` reaches podman. The version is the user's own,
  which is the one their terminal reads the repository with.
- **No code the repository names.** `core.hooksPath=/dev/null`,
  `core.fsmonitor=false`, `--no-ext-diff`, `--no-textconv` where a
  command takes them, no `filter.*` drivers (`--no-filters` where offered;
  otherwise the operations that would run one read blobs rather than the
  working tree), `protocol.ext.allow=never`, `GIT_ALLOW_PROTOCOL` set for
  anything that may follow a `.gitmodules` URL, `GIT_TERMINAL_PROMPT=0`,
  no pager, and no editor: `GIT_EDITOR=false`, so a command that would
  open one fails rather than waits on it.
- **No machine config, but where it is the point.**
  `GIT_CONFIG_NOSYSTEM=1` and `GIT_CONFIG_GLOBAL=/dev/null` for every
  command, so nothing of `~/.gitconfig` reaches the project (CLAUDE.md →
  "the git author"); the author is passed explicitly, the project's or
  `nobody`. The one exception is the transport — fetch and push with the
  user's keys and credential helpers (`taste_git::transport`), which reads
  the user's config on purpose and already runs `git`.
- **Stable output.** `LC_ALL=C`, porcelain formats with `-z`,
  `GIT_OPTIONAL_LOCKS=0` for reads, so a status never takes the index lock
  from under a command the user is running.

## The type that changes

`taste_git::Oid` is libgit2's (`pub use git2::Oid`, lib.rs), twenty bytes.
It becomes a hex string newtype that holds either length and compares
across them as never equal; parsing accepts 40 or 64 hex digits. Callers
that print one, compare two, or store one in JSON keep working; callers
that construct one from bytes are few and move with the batch that owns
them.

## Batches

Each ends on the gate, and each adds its operations to a test matrix that
runs them on a SHA-1 and a SHA-256 repository made by `git` itself.

1. **The runner and the type.** `taste_git::cli`, the Oid newtype, the
   two-format fixture.
2. **Reads.** Status (`status --porcelain=v2 -z`), the branch, refs
   (`for-each-ref`), `read_ref`, trees and blobs at a ref (`ls-tree`,
   `cat-file --batch`), ahead/behind (`rev-list --left-right --count`),
   merged (`merged.rs`), the review listing (`review.rs`), and remotes.
   The file tree, the review surfaces, and the branch switcher are then on
   the runner.
3. **Writes that never touch the working tree.** `set_ref`
   (`update-ref` with the old value), `commit_to_ref` (a temporary index:
   `GIT_INDEX_FILE`, `read-tree`, `update-index`, `write-tree`,
   `commit-tree`), snapshots (`snapshot.rs`), and the IDE's private
   repositories (`private.rs`, `init` with the folder as work tree).
4. **Writes that do.** Merge and fast-forward (`merge.rs`), publish
   (`mediate.rs`), switching and stashing.
5. **The mirror and placement.** `mirror.rs` and
   `taste_devcontainer::peer`: the folder and Personal's checkout kept in
   step, now readable in either format; placement makes the checkout in the
   VM with the folder's own object format.
6. **libgit2 out.** The last `git2::` outside tests removed, then the tests'
   own, and the dependency with them; `unreadable_repository` keyed on
   `git` refusing rather than libgit2.

## Risks, named

- **Speed.** A process per question where libgit2 answered in-process.
  The file tree's status is one `git status` either way; the hot paths
  that asked libgit2 many small questions (the review listing, the
  mirror's per-path checks) are batched into one command each, or one
  `cat-file --batch` kept open for the batch.
- **Behavior drift.** libgit2 and git disagree at the edges (ignore rules,
  CRLF, submodules); `git` is the one the user's terminal agrees with, so
  where they differ the new answer is the right one, and a test that
  pinned libgit2's answer is corrected rather than kept.
- **Zanjero's checkout.** Personal's checkout in that VM was seeded from
  the stand-in; it is thrown away and placed again once batch 5 lands.

## Status

**Landed, 2026-12-06.** Every git operation the IDE runs on this host goes
through `taste_git::cli`, and libgit2 is out of the build: no crate depends
on `git2`, and the tests make their repositories with `git` itself, each
migrated operation in a SHA-1 and a SHA-256 repository.

What it changed in behaviour:

- **git's answers won.** Where libgit2 and git disagreed — ignore rules,
  line endings, submodules, an `ident` file's length — the IDE now says
  what the user's terminal says, and the tests that pinned libgit2's
  answer were corrected rather than kept.
- **A repository is unreadable only when git refuses it.**
  `taste_git::private::unreadable_repository` asks `git rev-parse
  --git-dir` and gives git's own words when it fails — an extension the
  host's git does not know, a config it cannot parse, a git too old for
  the object format. A SHA-256 or reftable repository is a repository like
  any other: it is never given a private stand-in, `place_primary` places
  it, and the file tree shows it once Personal's checkout is in the VM.
  The file tree still waits for the VM before showing Personal's git.
- **Placement keeps the format.** The repository a checkout in the VM is
  seeded into is made with `--object-format` of the one it is seeded
  from — Personal's from the folder, an agent environment's from its
  peer, a submodule's staging repository from the folder's clone — since
  git refuses a push between two formats.
- **A driver the repository names is never run.** Filter drivers are
  emptied for the commands that touch the working tree, and a merge whose
  file has a merge driver the repository's attributes name comes back
  conflicted, nothing written, rather than running it (David, 2026-12-06).

Still to do: **zanjero's checkout** in its VM was seeded from the stand-in
and is to be thrown away and placed again, now that placement carries a
SHA-256 folder's own history.
