# A workspace kept in a bucket

Proposed 2026-12-24, not approved, and nothing here is built. David asked for
"a plan where we persist workspace state in GCS/S3-compatible buckets instead
of (or as an alternative to) syncing to a local directory. This would mostly
be to support workspace portability between machines and cloud-based envs",
and then: "I don't want the access to be slow and synchronous. I want an env
(local or cloud) to lock the workspace (with ability to break it later if
necessary) and sync state async to the bucket."

## In one paragraph

A workspace is kept in a folder, as now, or in a bucket. One kept in a bucket
is held by one environment at a time, on this machine or in the cloud, and
that environment works on its own disk at full speed. What it does is saved to
the bucket behind it, and nothing it does waits for a save. The lock stays
with it through closed windows and restarts, so opening the workspace again
where it was last used asks the network nothing. Another machine takes the
workspace by breaking the lock, which always works, at once, whether or not
the holder can be reached. Anything the old holder had not yet saved arrives
later as a branch of its own, and is never lost and never merged unasked.

## Why not a third copy to sync

The folder and Personal's checkout are two working copies edited at once,
which is why docs/SYNC.md needs an archive, conflicts, and two model-checked
specifications. A bucket added to that would be a third. Under a lock there is
one working copy, and the bucket only receives, so there is nothing to
reconcile while working and no conflict to ask about.

So a workspace kept in a bucket has **no folder**. The IDE holds a bare
repository in its own state, which does what the folder does today apart from
the files: it is the environments' git peer, the review surfaces read it, and
Push and Pull run from it with the user's keys. What is given up is opening
the files with other programs on this machine. Keeping one workspace in both
is left out on purpose: a second machine's folder from last week would have to
be told apart from one edited since, which is the problem this avoids.

## The bucket is a log, and the lock is its turn

    <workspace>/turns/<t>            who holds turn t, and where turn t-1 was cut
    <workspace>/log/<t>/<lane>/<n>   one save: refs, the packs they need, state
    <workspace>/packs/<sha256>       git bundles and archives, named by content

- **Everything is written once.** A turn and a save are each written only if
  that name does not exist yet. That is the one thing asked of a store beyond
  get, list, and delete.
- **A lane has one writer.** Each environment has one, and the workspace has
  one for what belongs to no environment. They need no agreement between them.
- **A save** puts its packs first and then its log entry, so an entry never
  names what is not there. A save cut short leaves an unused pack, and nothing
  else.
- **Breaking the lock** writes turn t+1, naming the last entry seen in each
  lane of turn t. Of two machines breaking it at once, the store lets one
  write that name.
- **A displaced holder can do no harm.** Its saves go on landing under turn t,
  past the cut, where the new holder finds them and offers them as a branch,
  `kept/<machine>-<time>`. It looks for turn t+1 after each save. Once it sees
  one, it lets a turn under way finish, saves that, and takes no more prompts.
  No clock decides anything.
- **Settled.** When nothing is unsaved and no agent is working, the holder
  says so in its last entry. Taking a settled workspace asks nothing. Taking
  one that is not says what is at stake first: "The laptop holds this, and
  last saved 4 minutes ago with an agent working. Take it?"

## What waits, and what never does

| | |
| - | - |
| Editing, commits, agents' turns, starting an environment | Never wait. Unsaved work queues on disk |
| Opening the workspace where it is held | Never waits. The lock is checked behind it |
| Working with no network | Goes on, and saves when the network returns |
| Breaking the lock | One list and one small write |
| Opening on a machine that has not had it | Downloads Personal's history once. The other environments come when started |
| Closing the window | Waits for "settled", with Close Now, as closing waits for the folder's sync today. After Close Now the keeper finishes the save |

The price of not asking first: a machine whose lock was broken while it was
offline does not know until it is back, and what it did meanwhile is a kept
branch.

A save is made when a turn ends, at a commit, and at most every 30 seconds
while files change. Measured on this repository, 2026-12-24: all of it is a
102 MiB bundle, made in 1.2 s and restored in 1.2 s, transfer aside. A commit
changing 20 files bundles to 35 KiB in 34 ms, and the 20 commits on `main`
since 16 December come to 123 KiB. So a first save is a real upload, and every later one is
small. When the later ones add up, the holder writes a fresh whole bundle, and
packs that nothing names go after seven days.

## What is saved

| | |
| - | - |
| Every environment's branches, and its uncommitted work (the snapshot that already exists, `taste_git::snapshot`) | Yes |
| Stashes, submodules' histories | Yes, each as refs. A stash's older entries are only in a reflog today |
| The environments, their names, settings, standing answers | Yes, in the workspace's lane |
| Remotes, upstreams, and the author from the repository's config | Yes, as a short list. Never the config file: a line of it can name a program that runs on the host |
| Conversations, and the agent's home, which is what lets it resume one | Proposed yes; see the questions |
| Volumes the project declares, such as a database | Only on a deliberate move, with the container stopped, as a move does now. A copy taken while it runs can be torn |
| Ignored files, images, caches, the search index | No. They are made again |
| Credentials: Claude's, the cloud's, the bucket's own | Never. Each machine is given its own |

## Who writes, and with what

- **On this machine, the host does**: the window at first, and the keeper once
  it supervises ([one-keeper.md](one-keeper.md), batch 3). No VM holds the
  bucket's credential.
- **A cloud host saves its own lanes** straight from the VM, so its work
  neither crosses the laptop's uplink nor waits for the laptop. It gets no
  credential either, only leave to add new entries to its own lanes, until a
  set time. It cannot read, change, or delete anything.
- **What an agent's VM can write is treated as an agent's**: git reads it as
  from an untrusted remote, and it can carry work, never settings. Standing
  answers are taken from the host's lane alone.

**GCS** uses the project's Google Cloud connection as it is. The role
`gcp-setup.sh` makes can already create a bucket and read, write, list, and
delete its objects. **S3-compatible** stores take an endpoint, a bucket, and a
key given for that project.

| Store | Write only if absent |
| - | - |
| GCS | Documented, by generation. Not in its XML multipart uploads, so large packs are named by content and only the small entries need it |
| Amazon S3, Cloudflare R2, MinIO | Documented, `If-None-Match` |
| Backblaze B2 and others | Not confirmed |

Setup writes one name twice, and refuses a store that accepts the second.
The bucket is private, with public access blocked where the store can block
it, and encrypted by the store.

## Cloud environments

- **Personal can hold the lock from the cloud.** It is local today because it
  mirrors the folder (ROADMAP → "Personal in the cloud"). Of that
  entry's four obstacles, two go: the lock says where Personal is, so a launch
  follows it, and there is no folder to sync at close. Never stopping its host
  for being idle, with what that costs, and the Start on its row remain.
- **A new cloud host fetches from the bucket**, not through the tunnel from
  this machine.
- **With every machine of the user's off, a cloud agent still cannot think.**
  The Claude credential stays in the keeper, so its turn ends at the next
  model call. This plan makes its work safe and portable, not unattended.
  Unattended needs the credential service [remote.md](remote.md) describes,
  or a keeper on a machine that stays on.

## The batches

1. **The log.** A `taste-bucket` crate: the store, turns, lanes, saves, cuts,
   and pruning, with no UI. A TLA+ model beside `Sync.tla` (two machines
   breaking, saves landing late, a crash at any step) and a seeded simulation
   over a store that fails, repeats, and stalls. The property: every version
   anyone wrote is in the current turn or in a kept branch. It touches nothing
   the parked keeper work does.
2. **Saving.** A workspace can be moved from its folder into a bucket. It gets
   an identity that is not its path's hash, which is what names its VMs,
   volumes, and state today, and the IDE's own bare repository in place of the
   folder. The folder is left as an ordinary clone. The title bar's cloud says
   what is unsaved and since when. Checked with a store that never answers:
   opening, typing, a turn, a commit, and a start take as long as without one.
3. **Taking.** Open from a bucket, break a lock, and the kept branches.
   Checked live between two machines, the first cut off mid-turn.
4. **The cloud.** Hosts restoring from and saving to the bucket, then Personal
   in the cloud.

Batches 2 to 4 go better after the keeper's batch 3, so saving is written once,
in the process that is there with no window. Batch 1 can go first.

## Questions

1. **Folder or bucket, never both?** *Recommendation:* yes. A read-only export
   of the files to a folder can come later if they are missed.
2. **Conversations in the bucket?** On 2026-09-17 David kept them out of
   anything restorable, over their being pushed to GitHub, and restored on the
   machine that had them. A private bucket is not a git remote, and without
   them a workspace arrives on the second machine with its agents remembering
   nothing. *Recommendation:* yes, never as git refs, and gone from the bucket
   seven days after their environment is.
3. **A key of the user's own over the contents?** *Recommendation:* no. The
   store encrypts at rest, and a lost key is a lost workspace.

## To settle in building it

- How a cloud host is let add entries and nothing else: signed URLs name one
  object each and last at most seven days (`taste_gcp::signed`), so a week is
  thousands of them. A signed upload policy over a prefix, or a service account
  that can only create, may do it better.
- How a second machine reaches a cloud host the first one made, whose ssh key
  is in the first one's state.
- What becomes of a displaced holder's conversation, where the new holder has
  gone on with its own copy: a branch can sit beside another, and a chat has
  one line.
- How large an agent's home is, and so how often it is worth saving.

## Sources

[S3 conditional writes](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html),
[GCS request preconditions](https://docs.cloud.google.com/storage/docs/request-preconditions),
[R2 conditional operations](https://developers.cloudflare.com/r2/api/s3/conditional-operations/),
[MinIO S3 compatibility](https://docs.min.io/aistor/developers/s3-api-compatibility/),
and [git-remote-s3](https://pypi.org/project/git-remote-s3/0.3.1/), which keeps
a repository in a bucket as one whole bundle a branch, uploaded again at every
push, with a lock file a branch.
