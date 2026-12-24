# A workspace kept in a bucket

Proposed 2026-12-24. Its first questions are answered ("Decided", below), but
building it is not yet approved, and nothing here is built. David asked for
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

So a workspace is kept in a folder or in a bucket, never both (David,
2026-12-24: "Never both"), and one kept in a bucket has **no folder**. The IDE holds a bare
repository in its own state, which does what the folder does today apart from
the files: it is the environments' git peer, the review surfaces read it, and
Push and Pull run from it with the user's keys. What is given up is opening
the files with other programs on this machine. With both, a second machine's
folder from last week would have to be told apart from one edited since, which
is the problem this avoids.

## The bucket is a log, and the lock is its turn

    <workspace>/turns/<t>            who holds turn t, and where turn t-1 was cut
    <workspace>/log/<t>/<lane>/<n>   one save: refs, the packs they need, state
    <workspace>/packs/<sha256>       git bundles and archives, named by content
    <workspace>/keys/<n>             the trust chain's copy ("Keys", below)

Everything is encrypted before it leaves, and a pack is named by its
encrypted bytes, so its name says nothing of what is in it.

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
| Conversations, and the agent's home, which is what lets it resume one | Yes (David, 2026-12-24), never as git refs, and gone seven days after their environment is |
| Volumes the project declares, such as a database | Only on a deliberate move, with the container stopped, as a move does now. A copy taken while it runs can be torn |
| Ignored files, images, caches, the search index | No. They are made again |
| Credentials: Claude's, the cloud's, the bucket's own | Never. Each machine is given its own |

## Keys

David, 2026-12-24, asked whether he wanted a key of his own over the contents:
"Yes, but tied into FIDO2 if possible. If we go this route, I'd want to manage
my enrolled keys for e2e encryption either by chaining the enrollment/trust or
an out-of-band method like a git repo that tracks the trust."

It is possible, and the two methods fit together: **the chain is what is
trusted, and a git repository is where it is kept.**

**What a security key does.** FIDO2's `hmac-secret` gives a secret that only
that key can make, and only after its PIN. The same touch signs a hash of the
IDE's choosing. So one PIN and one touch both open the workspace and sign for
what is being done. The keys are the ones the user has, if they support
`hmac-secret` (a YubiKey 5 does; a U2F-only key does not). Each enrolment
takes a credential of its own that uses none of the key's limited slots.

**A roster** is a set of security keys and machines that trust each other. It
is a list of entries, each naming the hash of the one before:

| Entry | Signed by |
| - | - |
| The first security key | Itself |
| Another security key | One already in the roster, and the new one |
| A machine | A security key in the roster |
| A removal, of either | A security key that stays |

- **The new key signs its own enrolment**, over the whole chain before it. So
  on a machine that has seen nothing, the key in the user's hand vouches for
  the chain it is in, and a chain somebody else made up does not pass. Nothing
  is trusted for being seen first.
- **A machine is enrolled once**, the first time it opens a workspace of that
  roster: one PIN and one touch. It then has a key of its own, in the IDE's
  state, beside the workspace's files, which are on the same disk unencrypted.
  After that, saving, opening, and breaking a lock ask for no touch, and a
  keeper started from a phone or a shell works.
- **The roster has one key pair**, wrapped for every security key and machine
  in it, and each workspace's keys are wrapped for the roster. Adding a
  security key or a machine rewraps that one pair, and opens every workspace
  of the roster at once.

**Removing one takes effect workspace by workspace.** The roster gets a new
pair at once. Each workspace gets new keys and a fresh whole save when its
holder next runs, and its older packs are then deleted. The IDE lists the
workspaces still to do. What a removed machine had already downloaded, it
still has: nothing can take that back. A lost security key is no use without
its PIN.

**Where the chain is kept.** In a small git repository of the user's own,
named when the roster is made, and pushed with the user's keys like any other.
Each bucket has a copy, so opening a workspace needs only the bucket.

- One roster then serves many workspaces, and its history can be read and
  reviewed with plain git. Work and personal can be two rosters: a workspace
  names the one it uses, and none is assumed for the machine.
- It is a second witness. A bucket could hide a removal by serving an old
  copy of the chain, which a signature cannot show. The IDE takes the longer
  of the two copies, and refuses one shorter than it has seen before.
- The repository holds public keys, wrapped keys, and the names the user gave
  them. It can be private or not; private hides how many keys there are.
- Without a repository, the bucket's copy still works, and a new machine
  cannot tell a hidden removal. The IDE says so.

**What is encrypted to what.** Packs and saves are files in the published
[age](https://age-encryption.org) format, not one of our own. A workspace has
one key pair for its code, one for each environment's lane, and one for its
settings and conversations. **A cloud host** is given the code's and its own
lane's, held in memory, and never the last. Saves are also signed, by the
machine that made them or by a key the holder gave that cloud host for its own
lanes, so whoever runs the store can withhold a save but cannot forge one, nor
break a lock.

**What the store still sees**: that a workspace exists under a random name,
how many lanes it has, and the size and time of each save.

**Losing keys.** The IDE asks for a second security key before the first
workspace is moved into a bucket. If every security key is lost, a machine
that holds a workspace still has it whole on its disk, and can start a new
roster and save it again. Only with every key and every machine gone is it
lost, and no store or IDE can help.

**What it needs of the machine.** The Flatpak cannot see a security key today:
it is given `dri` and `input` devices only, and Flatpak has no permission for
security keys alone, so it would take `--device=all`. A portal for them is
being written (`credentialsd`) and is still experimental. The code that talks
to the key goes in a helper of its own, given that device and nothing else.

## Who writes, and with what

- **On this machine, the host does**: the window at first, and the keeper once
  it supervises ([one-keeper.md](one-keeper.md), batch 3). No VM holds the
  bucket's credential.
- **A cloud host saves its own lanes** straight from the VM, so its work
  neither crosses the laptop's uplink nor waits for the laptop. It gets no
  credential for the bucket either, only leave to add new entries to its own
  lanes, until a set time, and to fetch the packs it starts from. It cannot
  change or delete anything.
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
it.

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
   and pruning, encrypted and signed from the start, with no UI. A TLA+ model
   beside `Sync.tla` (two machines breaking, saves landing late, a crash at any
   step) and a seeded simulation over a store that fails, repeats, and stalls.
   The property: every version anyone wrote is in the current turn or in a
   kept branch. It touches nothing the parked keeper work does.
2. **The keys.** The roster and its chain, the helper that talks to a security
   key, and a place in the IDE to enrol, name, and remove keys and machines.
   Tested against a software authenticator, with every kind of forged,
   reordered, and shortened chain refused, and live with two real keys.
3. **Saving.** A workspace can be moved from its folder into a bucket. It gets
   an identity that is not its path's hash, which is what names its VMs,
   volumes, and state today, and the IDE's own bare repository in place of the
   folder. The move ends by restoring from the bucket and comparing, and only
   then is the folder let go, left as an ordinary clone. The title bar's cloud
   says what is unsaved and since when. Checked with a store that never
   answers: opening, typing, a turn, a commit, and a start take as long as
   without one.
4. **Taking.** Open from a bucket, break a lock, and the kept branches.
   Checked live between two machines, the first cut off mid-turn.
5. **The cloud.** Hosts restoring from and saving to the bucket, then Personal
   in the cloud.

Batches 3 to 5 go better after the keeper's batch 3, so saving is written once,
in the process that is there with no window. Batches 1 and 2 can go first.

## Decided

David, 2026-12-24: a folder or a bucket, "Never both"; conversations go in the
bucket, "Yes", which for a bucket replaces keeping them out of anything
restorable (2026-09-17, over their being pushed to GitHub); and the contents
are encrypted with keys of his own, tied to FIDO2, the enrolments chained or
tracked in a git repository.

## To settle in building it

- How a cloud host is let add entries and nothing else: signed URLs name one
  object each and last at most seven days (`taste_gcp::signed`), so a week is
  thousands of them. A signed upload policy over a prefix, or a service account
  that can only create, may do it better.
- How a second machine reaches a cloud host the first one made, whose ssh key
  is in the first one's state.
- Which security keys and firmware the helper is held to, and whether `age`'s
  post-quantum recipients can be used from the start. The Rust crate has had
  them since 0.13.0 (2026-12-01), and a bucket's contents can be copied now
  and read later.
- What becomes of a displaced holder's conversation, where the new holder has
  gone on with its own copy: a branch can sit beside another, and a chat has
  one line.
- How large an agent's home is, and so how often it is worth saving.

## Sources

[CTAP 2.1](https://fidoalliance.org/specs/fido-v2.1-ps-20210615/fido-client-to-authenticator-protocol-v2.1-ps-20210615.html)
(12.5: a secret for a verified user, apart from the one for an unverified one,
and up to two in one touch; 6.2.2: the signature over a hash the caller gives),
[passkeys and age](https://words.filippo.io/passkey-encryption/) (such a secret
is symmetric, which is why keys and machines get key pairs wrapped by it),
[the Rust age crate's changelog](https://raw.githubusercontent.com/str4d/rage/main/age/CHANGELOG.md),
[Linux's credentials portal](https://github.com/linux-credentials),
[Flatpak and security keys](https://github.com/LadybirdBrowser/ladybird/issues/18611),
[S3 conditional writes](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html),
[GCS request preconditions](https://docs.cloud.google.com/storage/docs/request-preconditions),
[R2 conditional operations](https://developers.cloudflare.com/r2/api/s3/conditional-operations/),
[MinIO S3 compatibility](https://docs.min.io/aistor/developers/s3-api-compatibility/),
and [git-remote-s3](https://pypi.org/project/git-remote-s3/0.3.1/), which keeps
a repository in a bucket as one whole bundle a branch, uploaded again at every
push, with a lock file a branch.
