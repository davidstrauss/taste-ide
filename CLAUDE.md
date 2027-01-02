# taste-ide

Opinionated AI-supported IDE: Rust, GTK4/libadwaita, Flatpak-first,
devcontainer-native via rootless Podman, ACP client as the primary agent
abstraction. Read `docs/ARCHITECTURE.md` before structural changes — the
opinions in it (fixed pane layout, git-in-the-file-tree, IDE-mediated
agents, reload-without-restart) are design commitments, not defaults.

## Building

The host is expected to be bare (immutable Fedora + podman only). Everything
builds inside this repo's own devcontainer:

```sh
# one-time image build
podman build -t taste-ide-devcontainer .devcontainer

# any cargo command
podman run --rm --userns=keep-id:uid=1000,gid=1000 \
  -v "$PWD:/workspaces/taste-ide:z" -v taste-ide-cargo:/home/dev/.cargo \
  taste-ide-devcontainer cargo build --workspace
```

**Builds are contended, and it is the HOST they contend for.** Every
container the IDE runs is in a VM that takes this machine's memory as a
commitment (a VM's memory is committed, not shared — qemu's RSS climbs to
the ceiling under a build, and the guest hands back what it frees, and
cache gone cold, only after: `provision`'s "The balloon"), and this devcontainer, the one you build in, is
rootless podman on this machine's kernel. So a build that goes wrong
still takes the machine down: two concurrent `cargo build`s power-cycled
this host twice. **Never start a workspace-wide build while another
environment is in one.** Cap each build with `CARGO_BUILD_JOBS=8` and the
container's memory limit (`--memory=16g --memory-swap=16g` on a bare
`podman run`), and prefer `cargo check` and per-crate tests until the
final gate. **A build yields to the user's desktop and to the IDE they
are working in**: run it with `--cpu-shares=64`, which only orders it
against the other containers in the user manager's `user.slice`, where
rootless podman puts them — so the slice itself is lowered too,
`systemctl --user set-property --runtime user.slice CPUWeight=10
IOWeight=10`, for as long as builds run beside the user's work (David,
2026-12-13: "It's essential that the IDE itself remain snappy at all
times if it is at all under our control"). The IDE's own VMs sit in
`app.slice` at `provision::VM_WEIGHT`.

**Where the IDE's own containers run, as of 2026-12-02.** In a Fedora
CoreOS VM the IDE provisions per workspace under systemd-vmspawn, each VM
a transient service of the user's own systemd (`taste-vm-<name>`),
reached by ssh over vsock and its podman through a forwarded socket
(`taste_devcontainer::provision`, `pool`, `sizing`; a pool per workspace,
environments placed across it by capacity; docs/spikes/vmspawn.md) — or, when an environment is
started with the cloud Start (or `environment_create`'s `where: "cloud"`), on a
host of the same pool in the project's GCP, reached through an IAP tunnel
(`taste_devcontainer::cloud`; ENVIRONMENTS → "Cloud hosts, as built";
`examples/cloud-host` brings one up by hand) — and **nowhere else**: every
environment's checkout and container, the primary's included, live in a
VM of the pool. The primary's checkout is placed there at reconcile from
the folder you opened, which becomes its git **peer** (its refs, the
fetch and push with your keys, the review surfaces); the panes read the
checkout through the files service (`taste_core::files`, the keeper), and
the folder MIRRORS the checkout both ways (`taste_git::mirror`, since
2026-09-23): its branch, and its working tree less what is ignored, follow
Personal's; a file changed in the folder goes to the checkout first; a path
both sides changed is asked about, never overwritten. What is ignored is
decluttering (and keeping two architectures' build output apart), not a
security boundary: a rule's removal, whoever makes it and committed or
not, takes effect outright, and what it kept here goes to the checkout
(David, 2026-10-09: "It's not to protect sensitive data in my local
working copy from moving to the envs"). A workspace
whose provisioner cannot supply a VM has environments that **refuse to
start** with the reason on their rows — there is no host rung and no
`podman machine` (ENVIRONMENTS.md → "There is no rung below VM
isolation"); the host's own podman is reached only by the test suites
(`Substrate::host_for_tests`). The first launch on a host does a one-time
download of the guest image (about a gigabyte), drawn in the Environments panel's
header. `TASTE_PROVISION_TESTS=1` runs the live provisioning test, which
boots a VM and is run by a person.

A `podman build` goes silent after a big RUN's last line: that is the
layer commit (every file read back through rootless fuse-overlayfs and
hashed), minutes for this image, and it prints nothing until the layer id
lands. The IDE's environment log and bootstrap.sh both say so after twenty
quiet seconds; a bare `podman build` does not.
`./bootstrap.sh` is that image build plus the first run on a fresh host,
explained inline in the script and in README → Bootstrap; CI
(`.github/workflows/ci.yml`) runs fmt, clippy and the tests inside the same
image, so what passes there passes here — **built from the same file, not
the same bytes**: the base is pinned by digest but `dnf install rust …`
takes whatever Fedora ships that day, and CI builds the image fresh on
every run. A local image built weeks ago keeps an older toolchain, whose
clippy passes what CI's newer one refuses — which is how CI failed on every
push from 2026-10-20 to 2026-10-23 (Rust 1.99's
`needless_borrows_for_generic_args`) while the local gate passed on 1.98.
When CI fails on a lint the local gate did not, rebuild the image without
the cache (`podman build --no-cache -t taste-ide-devcontainer
.devcontainer`) before anything else, and check `rustc --version` in it
against the version CI's log installs.

Every config edit mints a `taste-img-<config-hash>` and nothing removes the
one it replaced, so they accumulate — 50 tagged images against 6 in use,
after sixteen days. `build-aux/prune-images.sh` collects them: dry by
default, `--apply` to remove, `--keep N` for how many previous generations
to hold. It decides by REACHABILITY rather than ownership — a tag is
content-addressed on the config's bytes, so two projects with identical
configs share one image and the `taste.workspace` label names only whoever
built it last — and it touches nothing outside `taste-img-*`.

`build-aux/gcp-setup.sh PROJECT` is the one-time GCP setup for the cloud
machines (ENVIRONMENTS → "A model on a cloud VM"): the APIs, a custom
role of exactly the calls the IDE makes, and a keyless `taste-ide`
service account holding it that the user may impersonate, run as the
user with gcloud signed in; `--remove` takes it back out. The IDE runs
the same file with its own pinned gcloud (`taste_gcp::setup`), never one
installed on the base system, and a test holds its permission list equal
to the crate's.

`cargo test --workspace` runs headless the same way. Running the GUI needs
`--env` forwarding of `WAYLAND_DISPLAY`/`XDG_RUNTIME_DIR` plus the socket
mount, or a host GTK stack — or no display at all via GTK Broadway:
`gtk4-broadwayd :5` + `build-aux/headless/broadway-client.py` (echoes the
roundtrips that gate the frame clock), then run with
`GDK_BACKEND=broadway BROADWAY_DISPLAY=:5`. `TASTE_PROBE_CHECK=1` makes
the app screenshot its own panes to `/tmp/probe-*.png`, dump their
computed geometry, and quit — the headless way to *see* a UI change.
`TASTE_PROBE_VIEW` picks which face gets shot (`hero`,
`watching`, `review`, `review-diff`, `gadget`, `consolidated`,
`consolidated-console`, `backlog` — the Environments panel, a row's menu
open on it —, `orchestrator`,
`port` (a forwarded port's tab on its REST face),
`utilization`, `search` — the one query posed, every pane answering it,
the index mid-build on the meaning button (`TASTE_PROBE_INDEX=held`: waiting
for mains instead, a struck plug in the minutes' place) —,
`dirty` — the Dirty filter view, for measuring the column's rows —,
`stashed` — the Stashed filter view with two rows checked, its pane's
Unstash and held trash in the frame, against the checkout's own stash)
and `TASTE_PROBE_CHAT` the transcript's
(`empty`, `top`, `quoted` — `top` with a prompt that quotes, its `>` lines drawn dim beside a bar, one a level (`chat::prompt_blocks`) —, `busy`, `quiet` — `busy` silent for over a minute, the
working line saying for how long and naming Stop —, `background` — a command the agent moved to the background, its step finished and printing on, wearing Stop because the agent says it can stop it (the ACP v2 bridge's `tasteTerminalCancel`, `taste_core::agent_host`) —, `queued` — `busy` with a message sent during the turn waiting behind it, as an agent that does not steer has it, its fast-forward (a click asks for a turn, `taste_core::nudge`; a two-second hold stops the turn and sends it alone) and its trash can at the badge's end —, `steered` — `busy` with a message sent during the turn taken INTO it, as Claude Code takes one (`_session/steering`, `taste_acp::session`): no badge, the agent's answer under it, and the composer's button Send rather than Queue —, `refused` — `busy` with a message the agent refused, kept where it was sent and marked so —, `starting` — the line above the composer while the environment comes up,
a message waiting on it —, `loading` — a chat whose agent is not up yet:
in the middle of the empty transcript, "Claude Code is not running yet"
and why while its environment comes up, or a spinner over "Starting
Claude Code" once the agent itself is starting (`Loading::starting`),
`TASTE_PROBE_LOADING` naming which
(`container`, the default — its container starting —, `vm`, `hosting` —
the container being asked whether it can run the agent, the wait a
spawn is now held for —, `paused` — its VM paused by the disk guard
while the host's disk is nearly full —, `agent`, `conversation`, or `reattaching` —
an agent that kept running while no IDE was attached, the chat catching
up on what it did meanwhile —; `chat.rs`'s `loading`) —, `loading-sent` — the same with a message sent while
waiting, its held card and the `starting` line under it —,
`loading-kept` — a conversation still on screen while its agent comes
back, the phase said on the working line rather than over the rows —,
`returned` — a chat whose agent worked on while no IDE was attached, as
the returning window shows what the keeper kept (`ChatPane::take_kept`,
from a keeper queue's entries): the stretch's note ("The IDE was away
…; 3 turns ran; 2 questions and 1 permission are kept for you"), each
kept request's amber card with its Allow Now or Answer…, a refused call's
note, and the turn still running on the working line "since HH:MM, while
the IDE was away" —, `returned-ask` — the same with a kept question asked
again on the card above the composer —, `returned-answered` — a kept
permission allowed and a kept question answered, each card settled and
each answer sent as a prompt —,
`parked` — an environment's chat after its container stopped under its
agent: the one-line note saying so (`chat::CONTAINER_STOPPED_NOTE`), and
the line above the composer saying the environment is stopped and that a
send starts it — nothing respawns the agent (`chat::parked_by_stop`) —, `replies` — the turn over on a question, the agent's suggested replies
under it as the question card's radios and Send (`TASTE_PROBE_REPLIES=several`: replies that combine, as checkboxes; `=open`: the turn still open, as a background subagent keeps it, the card up once the agent has written nothing for two seconds; `=passed`: that, and a message sent past the question, which takes the card down and leaves the step folded) —, `restored` — the same conversation as a restore
replays it, the buttons read back from the `suggest_replies` call's input
because the IDE's own event is not part of any replay —, `answered` — the
same turn with the second reply picked on the card and sent, the step that
offered them keeping every option under its title, the pick's radio filled
and the rest dim, and the reply under it as the user's prompt (the answer is
the chat's `tasteAnswer` record, `chat/model.rs`, so a restore draws it the
same; a reply typed into Dispatch instead leaves the options there, none
picked) —, `reseat` — a prompt sent mid-turn to an agent that does not steer and taken after it, the marker left where it was typed with the rail running through it, the prompt seated below the turn —, `noted` — a message that waited behind a turn (an agent that does not steer, or a steer the agent declined) as a replay reads it back, the note it went out after (`taste_core::queued`) drawn as its card's badge, and two more that waited behind the same turn and went out together in one prompt, back as their own cards —, `stopped` — the same turn stopped, the steps it left running settled on their hollow "never reported finishing" dot —, `away` — a conversation the adapter compacted while the user was away, its compaction step titled by what it freed and why (`trigger: "idle"`) —, `table` — a finished answer with a three-column table of sentence-long cells in a reply long enough to clip, the row that once stood a page tall under its last line (`table.rs`) —, `pictures` — an answer with two pictures side by side in a table, one alone, a diagram, and one whose file is gone, each at its own height in a row that is given its minimum (`steady.rs`; pictures decode as the viewer's do, so the container needs the two `--security-opt` flags) —, `ask` — the agent's questions on the card above the composer, two as the adapter sends an AskUserQuestion of them (an ACP form elicitation: described options, a multi-select, the "Other" boxes; `elicit.rs`) —, `ask-other` — the same with an answer of the user's own typed into the first question's box, which selects that box's own radio —, `ask-answered` — the same questions
answered on the card, the first with words of the user's own and both of the
second's boxes ticked, and AskUserQuestion's step keeping them, options and
picks, once the card is gone —, `rebuild` — the agent's own rebuild call coming back as the connection closing, drawn finished rather than failed, the IDE's note under it —, `task` — two background subagents reporting back into a turn, one
finished with its report one click away and one failed, which is what
Claude Code's `<task-notification>` messages are drawn as —, `subagent-busy` —
a background subagent 140 steps in and two messages the user sent after its
launch, answered meanwhile: none of its steps a row, its launch's dim line
counting them and naming the one it is on, a click away from its page in the
Subagents tab, where its steps are (`Launch`, `chat/model.rs`), and
`subagent-busy-detail` that page open, on its Progress (the step it is on,
what it has done in sum, and the three files it changed; `chat/work.rs`)
—, `subagents` — a
turn that started three subagents, a foreground one finished, a background one
still at work, and one whose launch failed, with the chat header's Subagents
tab open over them (`chat/agents_tab.rs`; the list is the model's,
`chat/subagents.rs`), `subagents-detail` with the running one's page open,
`subagents-report` the finished one's, its report drawn, `subagents-transcript`
the tab shut on the launches' rows, and `subagents-empty`
the tab over a conversation that started none —, `acts` — the coordinator's transcript, its
created/merged/destroyed/prompted/reinstantiated cards —, `permission`,
`permission-edit`, `permission-standing`, `standing`,
`none` — no chat seeded at all —, and with any of them
`TASTE_PROBE_THOUGHT=open` opens the transcript's thoughts 1.5s in, as a
click does (`top` and a tall `TASTE_PROBE_HEIGHT` bring the seeded one into
the frame; an opened thought once stood a screen tall, `rows::thought_body`),
`stash` — the conversation this machine kept for an environment whose
agent has none, which is where a workspace restored from its archive
lands: a transcript long enough to be scrolled to the bottom, the line
saying so where the restored part ends, seeded by writing the stash and reading it back through the
real replay so the frame is a state the code can reach —, `trimmed` — the
same as a stash past its cap leaves it, cut by the archive's own trim
inside an answer's code block: the answer saying its start was not kept,
the block's fence given back, and its copy refusing with why —, `history` — a
conversation of `TASTE_PROBE_TURNS` turns (400) drawn from its record as a
restore draws it, then read a page at a time up to its first message, a
jump to the middle, and back down, printing the items and the rows drawn,
the row at the top of the view, whether the view showed nothing drawn, and
the longest the main thread was held, at each step, and how many pages up
came up blank (`TASTE_PROBE_HISTORY_AT=middle` jumps to the middle and stays, for the shot; `=end` stays at the bottom; `=agents` opens the Subagents tab over it on the newest one's page; `=prompt` goes to the last prompt's card and prints each drawn row's line as the model has it against the line its rail draws; `=drag` drags the scrollbar's slider as GtkRange does — down to halfway, held, nudged a pixel either way, on to the top — and prints how far the slider strayed from the pointer, how often the view moved against it, and how often the extent changed under it (`chat/rowbar.rs`); `TASTE_PROBE_HISTORY_FILE=<a stash .jsonl>` draws a
real conversation instead — copy one under `target/`, never commit it);
give it `TASTE_PROBE_DELAY_MS=150000` —, `kept` — the same file written to
the chat's archive and its last session drawn as a resume draws it, the
view's state said every two seconds —, `roundtrip` — a
conversation lived the way the event handler and a send live it, then its
record read back and made into rows as a restore makes them, and the two
compared row by row, widget by widget (text, what shows, its classes),
printing `DIFFERS` with the first differences and whether they are the
same — the Subagents tab's list as well, lived and read back, a stopped
turn's among them, and what a keeper kept with a kept permission allowed
since —, then the live turn carried on —; the three permission variants
are the permission card asking about a command (all four answers, which
is the widest it gets), about a file edit, and about one of the IDE's own
reads (the one whose "don't ask again" the PROJECT keeps, so the only one
whose scope line says so), where the default poses one of the coordinator's own destructive
tools, the environment destroy, since a rebuild asks nobody now; `standing` asks nothing and opens the settings shade on
the answers this project has already settled, which is where they are
taken back; `controls` opens the shade scrolled to its Model and security
section — the permissions row, the model drop-down, fast mode, and the
effort slider — posed from what the pinned adapter advertises, which a
probe otherwise never has, since that half of the shade needs a session);
`TASTE_PROBE_DOC` (`edit`, `command`, `prompt`, `changes` — a submodule's change as the Dirty list opens it, `submodule_diff.rs` —, `response` — an
answer's rendered face —, and `source` — the same answer on its Markdown,
the face the toggle at the editor's tab bar's end switches it to) opens that step of the
seeded transcript whole in the editor's strip, the page a truncated block
opens onto; `TASTE_PROBE_PREVIEW=README.md` (a markdown file, relative
to where the probe was started; an image, a PDF, or audio or video opens in
its viewer tab instead, `viewer.rs` — a picture decodes in glycin's
sandbox, which starts in a container only run with `--security-opt
unmask=ALL --security-opt label=disable` (as `shoot.sh`'s comment has it),
and audio plays only with a sound server up (`pipewire`, `wireplumber`, and
`pipewire-pulse`, all in the image) —, and `build-aux/headless/fixtures/sample.pdf`
is a one-page PDF for it, and `TASTE_PROBE_CHANGED=pending` or `=auto` poses
the viewer's changed-on-disk bar — a change waiting, or Reload automatically
on — and `=unseen` puts `sample.typ` in front and changes the viewer behind
it, for the mark a background tab wears, `=page:N` turns a PDF to page N, `=keys` presses Page Down in it and prints the scroll before and after, `=single` lays it out one page at a time, `=next` that and the Right arrow pressed, and `=zoom:VALUE` zooms it (`page-fit`, `1.5`), each printing what the toolbar says and the page in view, `=find` lights "Page" with the find and clears it, counting the lit spans before and after, and `=present` opens the presentation from page 2, prints its page and whether it is full screen, draws it to `/tmp/probe-present.png`, and turns a page with Right (`build-aux/headless/fixtures/pages.pdf` is four numbered pages for these, and `slide.pdf` one page the shape of the probe's 1440x900 screen, framed in blue at its very edges, so a presented frame shows whether the page reaches them), and `=reload` scrolls a PDF down, reloads it,
and prints where it came back, as a pixel offset and a page: swap the file just
before the reload for one whose earlier page is taller to check that a reload
holds the place in the document rather than the pixel) opens it on its preview face in front,
which is how the preview's rendering — its pictures, its tables, its
path links — gets looked at; `build-aux/headless/fixtures/markdown-table.md`
is a short document with a table and path links for exactly that,
`fixtures/markdown-table-pictures.md` one with pictures in its table's
cells, side by side as a README shows screenshots, and a remote one,
`fixtures/markdown-flow.md` one of every block the preview's text holds
— nested and hanging lists, a quote, a code block, and a rule —,
`fixtures/markdown-lists.md` an ordered list from 8 to 12 that wraps,
nested, beside bullets and tasks, for `TASTE_PROBE_LISTS=1`, which prints
where each item's marker, its period, its text, and its wrapped lines
stand (`DocView::lists_for_probe`) — a list's periods and text each stand
in one column —,
`fixtures/sample.mdx` an MDX one — front matter, imports, a component
around Markdown, a component alone, an inline tag, and a fenced example,
which the preview draws as `crate::mdx` leaves them — and `fixtures/html/index.html` a page with a stylesheet, a picture, and a script beside it, and a picture and a fetch aimed at 127.0.0.1:8765, which the preview's policy must refuse — serve that port and see that nothing arrives, and `fixtures/archives/page.wacz` (or `page.warc.gz`, `page.mhtml`) the same page archived, which opens in a viewer tab of its own, its pages on the tab bar's drop-down (`sample.ipynb` and `figures.ipynb` beside it are notebooks, the second made by running real matplotlib and Seaborn cells through the kernel bridge: a PNG, a retina PNG, an SVG, and the objects interface, and `widgets.ipynb` real ipywidgets saved with their state, `interact` over a Seaborn plot among them; `TASTE_PROBE_NOTEBOOK=failed` poses the kernel-failed banner, `TASTE_PROBE_NOTEBOOK=drag` runs the notebook's cells for real and drags its first slider, printing what the widgets did (`build-aux/headless/notebook-drag.sh`, run on the host, is that against `widgets.ipynb` in this image plus Jupyter and Task, in a scratch workspace whose Taskfile defines the `jupyter:kernel` task the kernel is (`taste_core::kernel_task`): inside a container the container IS the environment, so no VM is needed), and `TASTE_PROBE_PREVIEW_AT=0.5` scrolls any preview that far down before the shot), and
a SHORT document is the case to shoot, since a two-block preview once
came out as a blank window while a long one rendered; `TASTE_PROBE_STOP` (a section's name: `ports`, `chat`, …) puts
the search's Tab stop on that section, for the lit lozenge and an empty
section's lit banner — several, comma-separated, WALK them in order, which
is how "press Tab a few times" gets posed (each section the stop passes
through has to give its mark up, and one frame at one stop cannot say
that); pair it with `TASTE_PROBE_QUERY` so the sections have rows to land
on and `TASTE_PROBE_DELAY_MS` so the walk finishes before the shot;
`TASTE_PROBE_MEANING=live` leaves the search view's meaning fixtures out
so a real index answers instead (a store and manifest under
`XDG_STATE_HOME`, the model under `XDG_DATA_HOME`) — the way to check the
semantic path end to end rather than its rendering; `TASTE_PROBE_REVEAL=1` holds F1 for the shot, every
key's bubble up, `=controller` the logo button's set instead;
`TASTE_PROBE_CHECKED=i-0002,i-0004` marks those environments' rows for
the intervention bar — checking is a hover gesture and a shot has no pointer,
so what gets posed is the state it leaves: boxes in the slots the status
glyphs came out of, and the bar naming how many;
`TASTE_PROBE_HOLD=0.65` poses the bar's Remove held that far towards
confirming — the completion ring in place of its icon — and, with a chat
pose that shows Stop (`busy`), Stop held that far towards dropping the
messages waiting behind the turn;
`TASTE_PROBE_GUEST_FETCH=612/976` poses the Environments panel header's guest image
indicator that far into a fetch (MiB), rate and time left in its tooltip
— a download is a minute of a machine's life and a shot has none of it;
`TASTE_PROBE_BACKLOG_FILTER=stopped` (or `all`, `live`)
poses the Environments panel's status filter on that button, through the toggle
itself — the filtered list, and the panel's height, which a filter must
not move;
`TASTE_PROBE_NEW_ENVIRONMENT=1` adds an environment made with New
environment (`e-k7m2qx`, named, no issue) to the seeded fleet and opens the
Environments panel header's New environment question in the slot under the list
(`=row` leaves it shut, and any other value is typed into its field);
`TASTE_PROBE_SYNCED=crates/taste-app/src/fleet.rs,docs/` poses those
file-tree rows as ignored and synced anyway (a trailing slash for a folder),
the ⇅ in the status letter's place (`taste_git::sync_ignored`) — a probe
opens a folder on this host, which never syncs; the two `taste-app/src`
files are the rows the hero frame shows (a path's own rule wears ⇅, the
policy, rightmost, and a synced file the chasing arrows, its status, left
of it, `sync_mark.rs`); `TASTE_PROBE_RESTORE=1` reopens the tabs a workspace state file holds, each in
the mode it was left in (edit, preview, changes; `taste_core::ide_state::TabMode`),
its chats left out, and prints each restored tab with its mode — write the
file under a scratch `XDG_STATE_HOME`, never the real one;
`TASTE_PROBE_SYNCING=crates/taste-app/src/filetree.rs:up:0.4,crates/taste-app/src/fleet.rs:down`
poses files on their way between the folder and Personal — the progress
ring, its arrow, and the dim words beside it — up or down, that far
through, or waiting with no fraction (`taste_devcontainer::transfers`), in
the tree and, with `TASTE_PROBE_VIEW=dirty`, in the changed files' lists;
`TASTE_PROBE_SUBMODULES=tpl:clone,ext/lib:behind` poses the file tree's
submodule banner (`submodule_bar.rs`) for those submodules (`clone`,
`fetch`, or `behind`), since the folder a probe opens has none — with
`TASTE_PROBE_VIEW=dirty` for the pane's geometry in the dump, and
`TASTE_PROBE_SUBMODULE_PROGRESS="3/16:ext/lib:Receiving objects:  42%
(1234/2938), 3.1 MiB | 2.2 MiB/s"` poses that banner as a running setup
draws it — its sentence "Setting up 3 of 16: ext/lib" over git's last
line, dim and on one line, the Set Up button on its spinner and the Show
Log button beside it (`again:` before the step poses a later pass,
"Moving forward"), with nothing run behind it — and
`TASTE_PROBE_GITLOG=1` opens the Git log's tab on a clone's few lines, its
progress bar drawn over itself (`taste_core::git_log`);
`TASTE_PROBE_MERGED=contained` (or `equivalent`, `gone`) poses the file
tree's banner for a branch already in the default branch
(`merged_bar.rs`, `taste_git::merged`), with its Switch to main, since the
folder a probe opens is on its own branch;
`TASTE_PROBE_AUTHOR=1` poses the file tree's banner for a project that
names no git author (`author_bar.rs`), its name and email fields filled
with a made-up identity rather than the photographer's own (`=edited`
changes the email from it, `=above` chooses the nearest folder above on
the save menu, and `=menu` opens that menu, shot as `window.author-menu`);
`TASTE_PROBE_AWAITING=folder` poses the file tree as Personal's checkout
leaves it before it is in the VM — the folder's git, read by a git
confined to its repository (`taste_git::cli::confined`,
`worktree::hold_folder`), its branch dimmed and its rows and sync tools
offering nothing to do — `=1` as a machine that cannot confine git leaves
it, with no git and one line saying what comes first
(`FileTree::apply_awaiting`), and `=refused` as a repository git refuses
leaves it (an extension it does not know, its reason the tooltip), since
a probe otherwise reads its folder's status unconfined;
`TASTE_PROBE_ALIGN=1` prints where the file tree header's folder, branch,
and All rows start their icon and text, which stand in one column;
`TASTE_PROBE_TREE_END=1` scrolls the file tree to the end of its listing,
where every folder's New File… and New Folder… rows are;
`TASTE_PROBE_SEARCH_CLEAR=<query>` opens a folder, poses that query, and
clears it, printing the folders open before, while it stands, and after —
after must be before, since a query's end puts back the folders its tree
opened;
`TASTE_PROBE_SELECTION=1` puts README.md in front, opens a folder above
it, makes files above it and refreshes the tree in place, then lights a
folder and takes the focus out of the tree, printing the lit row against
the file in front at each step — the highlight maps to what is open — and
last puts an ignored file the tree does not list in front, closes the
folder that opened looking for it, refreshes, and prints whether it
opened again (it must not);
`TASTE_PROBE_NAME_PROMPT=1` opens the New file dialog and prints where
the keyboard is, and `=menu` opens it from the project folder's menu, its
item clicked, since the popover closing around the dialog is what that
path adds;
`TASTE_PROBE_DROP=move:<path>:<folder>` (or `copy:` for a Ctrl-drag, or
`in:<a path on this host>:<folder>` for a drop from outside; several,
comma-separated, a second and a half apart from four seconds in), paths from the folder the
probe opened, does what that drop on the file tree does (`tree_drop.rs`)
and prints the tabs then open, which say whether they followed what moved
— open a scratch repository, since the files really move, and list it
after;
`TASTE_PROBE_TASKVARS=1` opens the
question the seeded `lint`'s play asks — a field for `FILE`, a choice for
its `MODE` enum — and `=file` asks it as a file's menu does, the file
given; `TASTE_PROBE_TASKMENU=<path>` opens that row's menu, its Run Task
section among the rest (a row the listing has drawn; `.` is the project
folder's own, on its header, which a folder's `FILE_OR_DIR` task is on);
`TASTE_PROBE_LINK=<path#fragment>` opens a reference as a clicked link
opens it (`taste_core::anchor`: `#L12` a line, a PDF's `#page=3`), and
for a PDF prints the page in view once it is up, and for a Markdown
document the line asked for, the face it is on, and its preview's display
lines at the top and where a line is put, with how far down the view the
line's place came out (`doc_text::DocView::reveal_line`) — several,
comma-separated, open three seconds apart, which is how a line asked of a
tab already open is posed (`build-aux/headless/fixtures/markdown-long.md`
has a paragraph's middle line at 48, a list item at 85, a code block's
line at 143, and a table's row at 195, each below the first screen);
`TASTE_PROBE_KEEP=above,deleted,below,…` (with `TASTE_PROBE_PREVIEW=<a
long .md>`, `markdown-long.md` the one it is checked against) scrolls the
preview partway into a line, refreshes the document as each case says,
and prints the display line at the top and how far into it the top edge
is, before and after, `held` or `MOVED` (`doc_text::DocView::swap`, which
keeps the reader's place by source line through the edit): `above`
inserts a heading and a paragraph a dozen source lines above the view,
`deleted` deletes two blocks there, `below` inserts them well below it,
`same` edits the source line at the top (its text comes out changed, at
the same pixel), `picture` and `diagram` insert a picture or a Mermaid
diagram above the view and show the rendering before it comes in,
`width` narrows the window, `drag` narrows it six pixels a frame and
widens it back, as a resize drag does, `still` presents the same text again, `top`
inserts above a view at its top, and `grow` appends to a view at its
end; `case@0.7` scrolls that far down instead of 0.45, and the last
case's change is left in place for the shot — give it
`TASTE_PROBE_DELAY_MS` of about six seconds a case;
`TASTE_PROBE_FOCUS=1` (with `TASTE_PROBE_PREVIEW`) uses a control at the
tab bar's end — the zoom menu opened and closed where the tab has one,
else another mode's toggle — and prints where the keyboard is after,
which should be the document;
`TASTE_PROBE_BRANCHES=1` opens the branch switcher once the branches are
read and shoots it as `window.branch-menu` (a popover, its own surface;
give the fixture more branches than fit, since the create row under the
scrolling list is what a long list once cut off, and branches only its
remote has, which are drawn gray; any value but `1` is typed into the
switcher's filter, `=fix` for the rows that word leaves);
`TASTE_PROBE_CARD=push` (or `pull`, `canon`) shows that sync count's hover
card once the counts land (`sync_card.rs`, drawn in the window, so the
shot has it), since a shot has no pointer to hover with, and shoots the
card whole as `window.sync-card` beside the pane it runs past (`push:detail`
also opens its first commit's detail card beside it, `window.commit-card`,
and `push:loss` the first file's evidence of what a push over a rewritten
branch does not keep, `window.loss-card`; open a scratch clone whose
remote is behind, or the list is empty — `target/probe/card-loss.sh`-style
fixtures make one that has diverged, with another author's commit there);
`TASTE_PROBE_SYNC=running` (or `conflict`, `failed`, `done`) poses the
title bar's cloud — the folder's sync and the Google Cloud connection,
one badge — in that state with its popover open;
`TASTE_PROBE_PORTS=none` leaves the Ports section empty, for its ghost row;
`TASTE_PROBE_TASKS=none` leaves the Tasks section empty the same way (it
otherwise poses more tasks than fit, namespaced ones among them), and
`=adhoc` puts an agent's ad hoc runs above them on the board itself — a
command running twelve minutes, its Stop, and a watch that ended after
three, its Remove, and the header's broom counting it
(`taste_core::tasks::Adhoc`),
and `TASTE_PROBE_VIEW=task` opens a task's output in front, its row lit
(with `TASTE_PROBE_TASKS=failed`, the failed one's, wearing Prompt Agent);
`TASTE_PROBE_RESOURCES=vm` (with `TASTE_PROBE_VIEW=consolidated-console`)
poses the console's Resources tree as a workspace on a VM has it — the VM
at the root; Personal's container under it with its image, its volumes,
and a Compose service; a stopped environment's and the files service's,
folded; a volume left behind and the images nothing runs, under a row of
their own; a second VM,
stopped; every running container with its graphs — built by the real
`taste_devcontainer::resources::vm_tree` from fixture podman output, which
a shot otherwise never has, since a probe provisions nothing — and
`TASTE_PROBE_VM=paused` with it poses that VM as the disk guard leaves one
it froze (`VmSession::guard_disk`): the amber pause on its glyph's screen,
the guard's reason as the row's tooltip, and its graphs gone flat since,
which otherwise needs a host writing itself under its floor (and the
host's own row, first in the list, its disk red under that floor), and
`TASTE_PROBE_HOST=congested` poses that row with work waiting on memory,
its memory graph and words amber (`taste_devcontainer::host`);
`TASTE_PROBE_PORT=listening` poses the port tab on its browser face over
whatever the probe's machine serves on 3000, and `TASTE_PROBE_PORT_SAVE=<path>`
with it saves that page five seconds in as the address bar's Save button
does (MHTML, WebKit's own) and opens the file again with the archive
viewer's unpacker, printing what it found — serve `fixtures/html` on 3000
for a page with a stylesheet, a picture, and a script;
`TASTE_PROBE_PORT=loopback` (or `nothing`) poses the port tab in the
state its published address cannot show — a server on the container's
own loopback, or nothing behind the port at all — on the browser face,
where the load fails for real and the IDE's error page names which of
the two it is; otherwise it needs a container running a server bound
the wrong way; `TASTE_PROBE_PORT_NEWTAB=1` with it has the posed page
call `window.open`, as a link with a target does, and prints when the page
lands in a tab of its own beside the port's (`PortPage::open_related`),
and `TASTE_PROBE_PORT_DEVICE=phone` (or `tablet`) poses the page at that
device's width (`portview::Device`), and `TASTE_PROBE_PORT_PROBLEMS=1`
opens the address bar's problem list four seconds in and shoots it as
`window.port-problems` (`port_problems.rs`) — serve a page on 3000 that
fails at something (a file on 5432 under `0.0.0.0`, one on a port the
probe does not forward, a 404, a `throw`) for rows to read,
and `TASTE_PROBE_PORT_PASSKEYS=1` makes two authenticators in the probe's
store beside the fresh one it starts with, alice chosen, and opens the
address bar's passkey menu six seconds in, shot as `window.passkey-menu`
(`passkey_menu.rs`, `taste_core::passkeys`) — serve a page on 3000 that
signs up and in with `navigator.credentials` to see the whole round trip —
and `=autofill` leaves the menu shut, since opening it takes the keyboard
from the page and so its sign-in field's autofill list down (serve a page
that signs up, focuses an `autocomplete="username webauthn"` field, and
asks with `mediation: "conditional"`);
`TASTE_PROBE_PORT_CHECK=3000` (or `3000/login`) prints what
`ide_port_check` answers for that port and path — the page loaded unseen,
its failed requests, error statuses and script errors — on a spec of its
own, since the tool reads ports from a resolved config a probe never has
(`PortPage::check`; serve something on the port first);
`TASTE_PROBE_BANNER=ready` (or `building` — the project's config
building beside the baseline, which it replaces once built —, `failed`,
`passed`, `none`) poses the safe-mode banner's running-baseline face;
`TASTE_PROBE_STARTUP=vm` (its ring and time left against the last
boot; or `full` — the host with no room for the workspace's VM, the reconcile waiting on other projects' VMs, each with when it is stopped and its Stop Now (`Event::RoomWait`) —, `full-failed` — the refusal left when nothing else holds the room —, `image` — the guest image fetching inside
the VM's bring-up, its rate's time left —, `verify` — the unpacked image's digest check partway,
read and hashed as its row's detail —, `novm` — that bring-up failing once the image is in,
as a host with VT-x off does —, `service` — the files service's image building
in the VM, its podman step as the row's detail —, `place` — the checkout's seed partway,
git's progress as its detail, its percent as the ring, and the time left —, `catchup` — a checkout already in the VM, the
folder's changes following it in beside the image's build, its ring and
time left (`taste_devcontainer::catch_up`) —, `catchup-ready` — the same
still going once the environment is ready, which keeps the page up —, `build`
(its ring and time left against the last build of the same image,
`taste_devcontainer::timings`; `build-over` past it), `failed`, `waiting` — a build that could not reach
the network trying again, the wait on its row —, `offline` — the same after its last try,
the page saying the network was the reason —, `noconfig`, `ready`, `compose` —
the start of a Compose project of three services, its step in the plural —, `move` —
the page as a move to a VM on the current release draws it, its work saved,
its container stopped, its agent's home copied out, the new VM booted, and
the home copied in partway, a minute and more along — folded to fit the
default window's short strip (`Supervisor::begin_move`, `StartupPage::fit`) —,
`premove` — a move getting ready while the environment runs on, its guest
image downloading partway, the page OFFERED as a tab beside the others,
pinned while busy, and the selection left where it was
(`Editor::offer_startup`) —, `premove-failed` — that download failing, the
tab unpinned and marked for attention —, `beside` — a rebuild's image
building beside the running container, offered and pinned
(the `change` on the state's `Running`) —, `beside-built` — built, waiting for the agent's
turn to end —, `beside-swap` — the swap under way, still pinned —,
`beside-failed` — the build failing, nothing running touched, the tab
unpinned and marked —, `beside-offline` — the build losing the network,
waited out rather than failed, the tab unpinned and unmarked —, any of these with `:open`
to select the tab five seconds in, as a click does, to see its page, and
each printing whether its tab is pinned)
poses the environment's startup page — the checklist over the stripes,
the log below, the safe-mode note on the fallback faces
— offered in the editor's strip as a real start offers it, spinning
while busy, and selected five seconds in as a click selects it
(`:aside` leaves it unselected, the editor in front, which is how a
launch's first frames look with a file open), which
otherwise needs a bring-up under way; — the project's config ready to
rebuild into, its image failed to build (View Log, Prompt Agent),
refused, or absent — which otherwise needs a checkout in that state
under a running baseline; `=ask` poses git's
question on the strip (a key's passphrase, hidden, with its send button and close) and
`=touch` its notice (a security key waiting for a touch), which
otherwise need a Pull over a remote that asks;
`TASTE_PROBE_AIM=i-0002` aims the panes as a click on that environment's
row does — a stopped one poses the editor's play in the middle of the
window (`Editor::set_call_to_action`);
`TASTE_PROBE_PENDING=e-p3n9wd` aims the panes at an environment still being
made, as New environment does — its own tab set, its chat's page, its row lit, and
the files area saying its files come with its checkout (`FileTree::
aim_pending`) — pair it with `TASTE_PROBE_STARTUP=vm` for its start in front;
`TASTE_PROBE_DICTATING=1` puts the words the microphone has heard so far in
Dispatch, dimmed and slanted, which is the only way to see that styling
without a microphone and a model;
`TASTE_PROBE_CLOUD` poses the Google Cloud section of the title bar's
cloud popover (`cloud_form.rs`) and opens it (`unset`, `fetching` — the
IDE's own gcloud partway down —, `no-account` — signed in, the setup not
yet run —, `missing` — a test that found the role short —, `quota` —
ready, but the project's quotas too low for a cloud environment host,
with Request More Quota… —, or ready by default), since every real state of it needs a
Google account and a project; with `TASTE_PROBE_SYNC` the badge shows
the worse of the two;
`TASTE_PROBE_PRESENTING=on` (or `off`) poses the title bar's
presentation mode (`presentation.rs`, `taste_core::presenting`) an hour
in, or not on, with its popover open and shot as
`window.presentation-menu` — without the shared file or the desktop's
inhibitor, since a probe's machine presents nothing;
`TASTE_PROBE_CLOSING=1` poses the window as a close leaves it, the
closing page over everything with its steps partway (`closing.rs`) —
pair it with `TASTE_PROBE_SYNC=running` for a transfer in the frame;
`TASTE_PROBE_CUSTOM=1` poses the chat as Claude Code (Custom) — the
header's identity naming it, its Plan gauge gone, and the settings shade's
Custom model group up — which otherwise needs a provisioned
`custom-model.json` and a server at the other end of it;
it is orthogonal to `TASTE_PROBE_VIEW`, because what it changes is the
header every view has; `=models` also opens the Model row's chooser on a
hosted provider's list (pair it with `TASTE_PROBE_CHAT=controls` so the
shade is open under it);
`TASTE_PROBE_PLAN=spent` poses the plan with its session window past the
limit and turns served on extra usage, the Plan gauge full and red (pair it
with `TASTE_PROBE_VIEW=utilization` for the rows that say so);
`TASTE_PROBE_CREDENTIAL=work` poses this project as provisioned with a
credential the user named, which is the third thing that slot carries —
the name REPLACES "Plan", because the slot holds one
caption — and which the Utilization tab's Subscription section names in
full; otherwise reachable only by writing a real `anthropic.json` for the
workspace, which a screenshot has no business doing. Pair it with a view
that seeds a pool (`utilization`, `consolidated`), because the slot does
not exist until a turn has been observed;
`TASTE_PROBE_TYPE=<text>` TYPES that text into Dispatch a character at a
time (`TASTE_PROBE_TYPE_MS` sets the gap; a backspace character in the
text deletes the last one, so `$'…\b\b'` types past a wrap and back),
then shoots the compose pane
and dumps its geometry — typing is
not the same act as setting the text, and several faults live only in the
difference, because the slash-command completion, the buttons'
per-keystroke tooltips, the restyle debounce and the completion popup's
own frame clock all do their work in the GAPS between keystrokes, and a
field that grows by less than a line and scrolls its first line up does
so only on the way there (pair it with `TASTE_PROBE_HEIGHT` for a
squeezed column); `TASTE_PROBE_PASTE=<text>` pastes it instead, through the
clipboard in one go as Ctrl+V does, into an emptied field — steps separated
by U+0001 paste one after another, each over the whole of what is there, which
is how a long paste replaced by a short one is posed — and is shot the same way;
the fixtures behind them live beside the code they exercise, so a shot
that looks wrong is a fixture to fix, never a screenshot to retouch.
`TASTE_PROBE_WIDTH` (and `TASTE_PROBE_HEIGHT`) override the window size a
view is posed at: a responsive rung is a *band*, and a dump at one point
in it says nothing about the rest. `TASTE_PROBE_ROUNDTRIP=1` poses the
view at that width, lets the rung apply, then grows the window back to
1440x900 and shoots THAT — the only way to check that a rung gives
everything back (the window's own frame comes out blank right after an
X11 resize, so judge the round trip from the pane shots and the geometry
dump); `=WxH` makes the trip to that size instead, which is how a shrink
across a rung is posed (half a 1920 screen lands on the consolidated
rung's 960 exactly). Every probe run also prints `fit
<pane>: … ok|OFF-WINDOW` — a pane whose right edge is past the window's
is a layout that does not fit, whatever the screenshot looks like.
`TASTE_PROBE_WALK=1500-380[:20]` is that check as a *sweep*: it poses the
window at every width in the range (descending if you write it that way,
which is the gesture bugs get reported from), prints each rung's verdict
with the layout's own minimum and the thresholds in force, and exits
non-zero on any width where a pane leaves the frame — the gate for the
responsive ladder. `TASTE_MEASURE_MIN=1` prints each pane's minimum width
(`TASTE_MEASURE_AXIS=height` its minimum height, which is the audit for
"AdwToastOverlay exceeds AdwApplicationWindow height")
and attributes it down the widget tree (`TASTE_MEASURE_FLOOR` moves the
reporting cutoff; `TASTE_MEASURE_DELAY_MS` moves the moment, since a
minimum that grows only after a view has posed itself is invisible at the
default 400ms), which is where a minimum that grew gets pinned on a
label that stopped ellipsizing. It prints each divider's position too,
and the range a drag can move it in: `movable 750..750` is a divider a
pane's minimum has pinned. Under `TASTE_MEASURE_MIN` alone the chat
shows its empty page; add `TASTE_PROBE_CHECK=1 TASTE_PROBE_CHAT=busy` to
measure against a transcript. A file a probe opens
(`TASTE_PROBE_PREVIEW`) is open only with `TASTE_PROBE_CHECK=1` and a
`TASTE_PROBE_DELAY_MS` past `TASTE_MEASURE_DELAY_MS` — without them the
editor measured is the empty one, which is how a preview pinning the
editor at 750px measured 152 (2026-11-09) — and the same goes for
`TASTE_PROBE_WALK`, which stands down the probe that opens files, so a
walk passes whatever a document's face does to the minimums.
`build-aux/headless/near-miss.py <probe-run.log> [pane…]` reads the
geometry dumps a probe run prints and lists every pair of column-spanning
edges that differ by a few pixels without being equal — a card inset 12
beside a bar inset 10 — naming the widgets that own them. That is the
defect this UI has been caught at most often, and it is invisible in the
source (the two numbers live in different files, or one is a theme
default) and nearly invisible in a screenshot; run it on the dump before
judging the frame, and treat a new near-miss as a regression — but read
what it names, because it flags *edges* and some edges are a label's text
width rather than an inset anyone stated
(docs/spikes/header-budget-glyphs-and-port-traffic.md § 5).
Every label and text view in the dump also reports `first_line` — where
its first line of text actually sits inside its own box, and that line's
centre (`textline.rs`). That is the number a dot, a bullet or an icon
beside the text has to match, and it is not the widget's box: a label's
leading, a card's padding and a text view's `pixels_above_lines` each push
the two apart in a different system. A row type that looks a couple of
pixels out is measured here, never estimated from a screenshot.
Broadway clamps the display to 1024x768 (see broadway-client.py), so a
shot that must be a given size wants Xvfb and `GDK_BACKEND=x11` instead —
that is how `docs/screenshots` is made, and
`build-aux/headless/shoot.sh <view>` is that recipe as a thing you run
(1440x900, dark, optipng, straight into `docs/screenshots/<view>.png`).
The docs set is shot against a fixture repository, not a working checkout
— the file-tree pane shows the branch you are on, so a shot taken from an
agent worktree bakes that worktree's generated branch name into the frame:
`build-aux/headless/fixture-repo.sh` builds it and `WORKSPACE=` points
shoot.sh at it.
`build-aux/headless/typing.sh [text]` is the other recipe: the same Xvfb,
with `TASTE_PROBE_TYPE` and `G_DEBUG=fatal-criticals` under a session bus,
so a GTK assertion during typing is an abort with an exit code rather than
a line in a log nobody reads. It is the gate for anything the composer
does per keystroke (i-0023 is why it exists). `TASTE_LOG_BACKTRACE=1` on
any run prints a Rust backtrace at every GLib warning and CRITICAL, C
frames included — which is how you find out WHICH popup, tooltip or
popover complained, since there is no gdb in the devcontainer and the
message never says.

A running app whose main thread is stuck (the stall log's "main thread
stalled" with no "back after") is sampled with perf, never attached to:
yama's `ptrace_scope=1` refuses gdb, and perf in a container is refused
the host's processes by the user namespace. Install `perf` in a
throwaway container of this image, `podman cp` its binary out (on this
host it needs no libraries the host lacks), and run it on the host as
the user: `perf record -e cpu-clock:u --call-graph fp --user-callchains
-t <pid> -- sleep 3` (`:u` and `--user-callchains` are what
`perf_event_paranoid=2` allows; dwarf unwinding is refused). GTK has
frame pointers and our debug build does not, so a Rust frame comes out
as the GTK call it made: copy `/proc/<pid>/exe` first, since a rebuild
deletes the binary the process runs, and resolve the addresses with
`addr2line -f -C -i` at the address less the mapping's start in
`/proc/<pid>/maps`. That is how a resize that froze the app was found
in the preview's kept place (2026-11-16, `doc_text::DocView::queue_settle`).

## House rules

These are standing instructions, not preferences to weigh. They were
scattered across a session-memory directory until 2026-09-08, when David
pointed out that project knowledge belongs in the project ("these should
be recorded into the project, not a random file in my home dir").

That covers an agent's **own** memory directory, whatever its tooling
suggests — being pointed at `~/.claude/.../memory/` by a harness is not a
reason, and it is how this rule got broken again on 2026-09-13. Anything
worth remembering about this project goes in this tree, where it is
committed, reviewed, and present on whichever machine the work happens on
(David: "You should save project instructions to this project's
commitable tree, not some file that will be missing if I work on this
project on my laptop or another machine"). A standing instruction goes
here; a design commitment goes in `docs/`, beside the thing it commits
to.

- **Oxford commas, in everything written here** — code comments, docs,
  commit messages: "a label's leading, a card's padding, and a text
  view's padding", never "…padding and a text view's". This codebase's
  comments are long-form prose, so the rule comes up constantly.
- **Commit per verified batch; never push.** Standing authorization to
  commit once a batch passes the gate (`cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`, and a probe or a walk when the change is
  visual; and for any change to the sync between the folder and Personal,
  `build-aux/sync-gate.sh`, over seeds it has not run before — it runs the
  sync's scripts where the VM runs them, and no sync change is committed
  over a seed that fails, however old the bug: docs/SYNC.md). The remote is the user's: nothing is ever pushed.
  **Rebase on `origin` before every new commit, wherever it can be done**
  — `git fetch`, then rebase the local work onto `origin/main` — since
  the user pushes from other machines and a commit made on a stale base
  is a merge left for him (David, 2026-12-06: "you should always rebase
  if possible before making new commits"). A rebase that would disturb
  someone's uncommitted work in the same tree waits until it is
  committed.
  **When the user is waiting on a fix to relaunch with, the binary comes
  before the gate.** Keep the batch small, run the touched crates' tests,
  build `taste-app`, and say it is ready; the full gate (and the sync's
  seeded simulation, where the sync is touched) runs after the relaunch,
  and the commit waits for it. A large batch gated whole before anything
  is usable is the wrong order (David, 2026-12-13: "Can you not figure
  this out with a much smaller batch?" … "much better").
  **Other agents are working on other machines**, and `docs/WORKING.md` is
  the only way you see them. Read it after every rebase. Keep your stream's
  section current in the same commits as the work, especially where your
  change affects code the other streams are in.
- **Intended interfaces only.** Agents and tools are used through their
  documented surfaces — public CLI, documented env vars, ACP, MCP — and
  never by reverse-engineering their internals, scraping their private
  state, or depending on an undocumented file format. If a capability
  needs one of those, it is not available yet; say so. A file format
  with a published schema is one of those surfaces — a Taskfile, a
  `devcontainer.json` — and may be parsed directly (David, 2026-10-26:
  "If the Taskfile is documented and published as a public schema, then
  it's actually a defined interface, and you should be allowed to parse
  it"). A reader of one is held to the tool's own behavior by a test
  that runs the tool on the same fixtures and compares, never to the
  schema's text alone.
- **What an adapter implements, the IDE uses — and drops its own.** A
  feature the pinned adapter provides is removed from the IDE, not kept
  beside it as a second implementation that differs by a detail; when an
  adapter bump brings one, the IDE's copy goes in the same batch (David,
  2026-11-14: "maximize use of what these adaptors implement, eagerly
  removing junk from the IDE codebase where possible"; of keeping the IDE's
  idle compaction over the adapter's: "One minute of different is a
  terrible reason to keep a different implementation").
- **Reach for a lighter subagent.** Sonnet or the default weight for
  scoped fixes, resolvers, screenshots, and documentation; Opus only for
  design-heavy work or an unknown mechanism. A heavyweight agent on a
  mechanical task is spend with nothing bought.
- **Devcontainer configs stay VS Code- and Codespaces-compatible**, and
  services inside them are systemd units, socket-activated where that
  fits. The config is shared across ecosystems; ours is not the only
  thing that reads it. Compatible is the whole of it: nothing goes in
  only for an editor's sake — no `customizations.vscode` extensions or
  settings — and nothing of that kind already there is taken out (David,
  2026-10-22: "I don't want stuff added that is unnecessary for
  compatibility like extensions. Nor should the agent remove them if
  present, though"). One exception: a project with a Taskfile lists VS
  Code's Task extension, `task.vscode-task` (David, 2026-11-13: "an
  exception to the general rule"). Compatible means it comes UP there,
  not only that VS Code can parse it — VS Code has none of what the IDE
  adds to a container — so the image installs Task itself (the IDE's
  bundled Task stays, as the fallback for images that do not), a built
  Compose service names its image under `localhost/`, a Compose project
  works as root on a bind of the repository alone with `:z` (VS Code on
  podman gives a single container `label=disable` and `keep-id` itself
  and a Compose service neither; root in a rootless container is the
  user, and `z` is Docker's own syntax — David, 2026-11-13: "avoid these
  Podman-isms"), and lifecycle commands succeed when run a second time; each is a failure good_job's config met in VS
  Code on 2026-11-13. Agents are told all of this in
  `taste_mcp::guidance`, the environment tool's conventions, and
  `devcontainer_ui::author_prompt`, each from
  `taste_core::conventions::VS_CODE`. Compose runs through
  `docker compose` on both sides; `podman compose` is not supported
  (David, 2026-11-13: "it's basically deprecated").
- **Credentials are the project's, and never imported from the machine.**
  A project is provisioned with its own file or it is unprovisioned;
  nothing reads a machine-wide credential, and nothing offers to copy one
  into a project (David, 2026-09-16: "Never offer to import system
  credentials into a project. Always require project-level creds"). The
  offer that once did is gone; do not bring it back as a toast, a card, a
  setting, or a fallback. **The same holds for the git author**: commits,
  containers, and anything else a project uses carry the
  author the project's repository sets, and never the host's
  `~/.gitconfig` — no `repo.signature()`, no `git config --get` over the
  whole chain, no inheriting into a container (David, 2026-10-24: "YOU
  HAVE BEEN EXPLICITLY TOLD TO NOT ACCESS USER MACHINE STATE TO PULL INTO
  PROJECT USE"). The most the IDE does for a project that names nobody is
  a banner that says so, names the user's identity, and copies it into the
  repository's own config only when the user says to.
- **Nothing pushed carries Taste's fingerprints.** No ref, signature, or
  commit message that can reach a remote names the IDE: what the IDE signs
  when a project names no author is the generic `nobody <nobody@localhost>`
  (`taste_git::NOBODY_NAME`), never `taste-ide` (David, 2026-10-24: "I
  don't want fingerprints on what gets pushed with git"). What stays local
  — `refs/taste/*` bookkeeping, reflog messages — and the names of VMs and
  containers may say taste ("Naming VMs and containers taste is fine").
- **Agent-facing text is designed for the smallest model that will read
  it, and never framed as coaching a lesser one.** Tool descriptions,
  tool results, the prompts the IDE composes, the errors it returns: short,
  typed, self-contained, with the evidence attached rather than fetched.
  This is token efficiency for every model, frontier ones included — what
  is ergonomic for a small model is effortlessly ergonomic for a large
  one — so it is stated as the design, not as an accommodation, in code
  comments and docs alike (David, 2026-09-16: "quit it with the
  frustration in coaching a dumb model. This is also an optimization for
  token efficiency even for frontier models"). What every agent is told
  at the start lives in `taste_mcp::guidance` (and `ide_guide` gives it
  back); its `GUIDANCE_REVISION` is the high-water mark a conversation
  briefed under an older one is caught up to before its next prompt, and a
  test fails until the revision is raised with the text.
- **One keeper, always wrapping the agents; never a switch at close.** The
  keeper is every agent's client whether or not a window is open, and the
  window is a client of the keeper that comes and goes (David, 2026-12-22,
  having said it before: "I don't want a switch to the keeper when the IDE
  closes. I want a keeper that always wraps the agent/loop and gracefully
  handles the IDE being present or not"). The code is not there yet: the
  window still serves agents itself and hands over at close. Don't extend
  the handover, and don't design it back in; the plan is
  docs/spikes/one-keeper.md.
- **Supervision happens at the orchestrator level.** David works from the
  coordinator's chat by preference rather than habit (2026-09-13: "I
  mostly want to mostly work at the orchestrator/supervisor level"), so
  anything fleet-facing is designed toward that surface: news arrives
  there, decisions get made there, and "the user goes to that
  environment's own tab" is a cost to be justified rather than the
  default. The fleet grows and he does not, so a surface whose work
  scales with the number of environments is the wrong surface. Note what
  this is not yet: the orchestrator transcript renders only the
  coordinator's own acts (`act_kind`, `crates/taste-app/src/chat.rs`), so
  an environment failing to build, or blocking on a
  permission prompt has no representation in it.

## Layout

- `crates/taste-core` — events, workspace state. No GTK below `taste-app`.
  `standing.rs` is the project's "don't ask again" answers: one handle
  every chat pane shares, so an answer given in one environment is in
  force in all of them (ARCHITECTURE → Permissions).
- `crates/taste-acp` — ACP client, agent registry, SDK escape hatch.
- `crates/taste-authproxy` — loopback proxy holding the Anthropic
  credential; agents get a placeholder, kept in the project's state
  (`placeholders.json`, 0600, no credential in it) so the next IDE and the
  keeper honour it. On by default (`TASTE_AUTH_PROXY=0` opts out); a
  relocated agent reaches it through its environment channel.
- `crates/taste-git` — status/stage/commit/push, through the host's
  `git` run one constrained way (`cli.rs`: no hooks, no drivers, no
  machine config), in either object format (docs/spikes/git-cli.md);
  confined as well (`cli::confined`: read-only, the repository alone, no
  socket) for a folder the panes read before its checkout is placed.
- `crates/taste-devcontainer` — config discovery/hashing, podman lifecycle,
  and the substrate: which podman (a VM of the workspace's pool, or a
  remote connection) those containers actually run on — never the host's.
- `crates/taste-mcp` — IDE MCP server (unix socket).
- `crates/taste-serve` — what a workspace serves its environments with no
  window: the auth proxy's start, the registry, the MCP server, the
  semantic index, and the environment channels' IDE side (`channel.rs`).
  The window calls it, and so will the headless keeper
  (docs/spikes/agent-continuity.md, phase 4); no GTK.
- `crates/taste-models` — the pinned local models: one fetcher, digest
  checked, for the speech and embedding models.
- `crates/taste-semantic` — search by meaning: a per-checkout index kept
  current in the background, the `ide_semantic_search` answer. No GTK, and
  no llama.cpp: the model runs in `crates/taste-embed`, a helper process,
  because whisper.cpp (voice) and llama.cpp each bundle a ggml and two
  cannot share one binary.
- `crates/taste-confine` — kernel confinement for helper processes:
  Landlock (read-only system and font paths, no write anywhere, no TCP,
  no signals out) and seccomp (no sockets — the session bus and its
  host-exec portal with them — no io_uring, ptrace, or namespaces),
  applied between fork and exec. Refuses on a kernel below Landlock ABI 3;
  confinement is not best-effort.
- `crates/taste-diagram` — Mermaid drawn in a confined process (merman
  for layout and SVG, resvg for pixels); `taste-app`'s `mermaid.rs` is
  its client, and checks every reply before believing it.
- `crates/taste-taskfile` — what a task's `requires` asks for, read from
  the Taskfiles in a confined process (serde_yaml_ng); `taste-app`'s
  `taskfile.rs` is its client. `tests/against_task.rs` holds the reader to
  the pinned Task's `--dry` on every fixture under `tests/fixtures`, which
  is why the devcontainer image carries that Task: a Taskfile shape the
  reader gets wrong is a fixture to add there.
- `crates/taste-archive` — web archives (MHTML, WARC, WACZ) unpacked in
  a confined process, their HTML and CSS rewritten (lol_html) so every URL
  leads back into the archive; `taste-app`'s `archive_view.rs` is its
  client, serving the result to a WebKit view. `tests/fixtures.rs` reads
  the archives under `build-aux/headless/fixtures/archives`, made by real
  tools from `fixtures/html` (`make.sh` there: warcio's WARC from a live
  server, the WACZ around it, an MHTML in Chrome's layout).
- `crates/taste-voice` — voice input: the pinned speech model, microphone
  capture (GStreamer), local transcription (whisper.cpp). No GTK; the
  composer drives it.
- `crates/taste-app` — the libadwaita app; the only GTK-linking crate.
  File icons are Material Icon Theme, vendored and pinned by
  `build-aux/vendor-file-icons.sh` (`file_icons.rs` resolves a name).
  Its one-box-and-a-pad layer: `compose.rs` (Dispatch, the universal
  composer — one field, two send buttons: Enter, and F6 held; Ctrl+D
  to focus),
  `controller.rs` (an Xbox-layout
  pad off evdev, published as `Event::Controller`), `reveal.rs` (hold F1:
  every key's speech bubble, drawn in-window on a root overlay).

## Rules of the road

- GTK objects never leave the main thread; tokio-side code communicates via
  `taste_core::EventBus` only.
- **std locks are `tracing_mutex::stdsync`'s**, and clippy refuses std's
  own: a debug build refuses a lock that closes a cycle in the order locks
  are taken in, so a test fails on a deadlock that never had to happen
  (docs/LOCKS.md). Never hold a lock across a call that may take it again,
  an `RwLock`'s read included.
- **The boundary is the host, not the agent.** The agent and the
  containers sit on one side; the host and `$HOME` sit on the other.
  Nothing an agent or a container runs reaches the user's home, their ssh
  keys, their credentials, or a host process. That is the line to defend,
  and the only one whose weakening is a design change. What that line is
  FOR, what it deliberately grants a project (spending the API
  allocation, rewriting its own working copy, egress), and what it still
  does not cover are written down in ENVIRONMENTS → "Isolation: the
  standard, and what meets it". Read it before arguing that something is
  safe because it is sandboxed.
- **Mediation is user experience, not a gate.** `fs/read_text_file` exists
  so an agent reads unsaved buffers; the IDE-applied write exists so edits
  land in the user's undo stack; `ide_exec` exists so one environment is
  of record. Real value — but do not defend any of it on security
  grounds. The agent writes the code the container runs, so agent and repo
  code are one principal, and a boundary between them means nothing. This
  is VS Code's position and it is deliberate.
- **Where the agent runs follows VS Code: beside the files.** In container
  mode that is the devcontainer, and it is where the agent actually runs
  (relocation shipped — ENVIRONMENTS → Relocation). In safe mode that is
  the IDE's baseline container, and the agent relocates into it too: the
  relocation gate asks `has_exec_target()`, not `is_container()`, because
  "is there somewhere to be" and "whose config is in force" are different
  questions. Only the rung below both — no podman, nothing to relocate
  into — spawns confined outside a container against a stand-in workspace,
  with no exec target at all; that path is permanent infrastructure, not
  legacy. An agent living in the container is run by that container's
  agent host, which outlives the IDE: a window that quits or crashes
  leaves it working, the keeper (`taste-keep`) serves it while no window
  is open, and the next window attaches to the same process and catches
  up from the host's numbered journal rather than starting another
  (docs/spikes/agent-continuity.md). What ends the process — a reload, a
  rebuild, a relocation, a VM stopped — still ends it, and across those
  continuity comes from the persisted session id and `session/load`,
  which works only because the cwd and the home volume are identical in
  both topologies. Changing either at one spawn site and not the other
  silently loses every conversation; and where an attach finds the agent
  is decided once (`taste_serve::aim`), for the chat and the keeper alike,
  so the two cannot name different ones.
- New agent integrations go through ACP. The `EmbeddedAgent` escape hatch is
  for capabilities ACP cannot express yet — justify in the PR.
- **Neither agents nor the repo are trusted.** Agents launch only confined
  (`taste-acp::sandbox`) — never unconfined, no host home access, no push,
  no runtime-dir sockets. No agent-triggered process ever falls
  back to the host, and none runs directly in safe mode.
  Any new spawn site must refuse the no-container case itself; inheriting
  `ExecContext`'s host passthrough is a hole, not a default. Repo-supplied devcontainer configs
  pass `taste-devcontainer::security` or refuse to start. Weakening any of
  these is a design change, not a bug fix.
- **Configuration authority is execution authority — in the VM.** Letting
  an agent write `.devcontainer/` is letting it run commands, because
  applying that config runs its lifecycle hooks. While those hooks ran on
  the user's kernel, the agent authored and the USER applied, and
  `devcontainer_reload` asked by name. They run in the VM now, so the
  agent authors AND applies: the reload asks nobody, and the user is told
  once, at the end, whether it succeeded — by the startup page when that
  environment is the one the panes are aimed at, which ends on ready or on
  the failure, and by its row's light otherwise (David, 2026-09-21: "I
  only need a notification on the final success/failure of the rebuild if
  that env is active. Drop the confirmation dialogs"; 2026-09-23, of a
  toast on top of that page: "I don't need this sort of toast"). The rule that remains: any agent-writable path
  that feeds something executed OUTSIDE the VM needs the author/apply
  split back.
- Two modes only, and **both are containers** — they differ in *config
  authority*, not in whether anything is running. Container mode is the
  project's own `.devcontainer/`; safe mode is the IDE's in-tree baseline
  environment (`taste_devcontainer::baseline`), which runs when the
  project's config is absent or broken — and RUNS, brought up on its own
  whenever the user's checkout has no container
  (`Supervisor::reload_baseline`, which builds a project config that has
  not been built rather than setting it aside, since 2026-09-23); an
  agent with no container at all is
  the rung below both, and it sees no files. `taste_core::ConfigAuthority`
  is that distinction and it rides on the exec target so the two can never
  disagree. Exec exists in **both**: "no exec in safe mode" was derived
  from having no container, and that premise is gone. What is untouched is
  the principle underneath it — no agent-triggered process on the host,
  ever — so `ExecContext::has_exec_target()` is what the exec gates ask,
  and a `false` there is still refused by every one of them rather than
  falling through. Below the baseline sits one last rung: no podman, so
  nothing builds, and the agent keeps the outside-confined topology with
  no exec target at all.
  **The modes say what runs, never what may be written.** Safe mode once
  held writes, the user's and the agent's, to `.devcontainer/` and a few
  dotfiles, with the baseline binding the checkout read-only; since
  2026-12-12 it restricts nothing, and is the environment of a project
  without a working config of its own (David: "this ends the general
  restrictions during safe mode -- becoming basically a non-devcontainer
  mode"). Do not bring a mode-dependent write scope back.
  `taste_core::policy::write_allowed` is the single source of truth for
  write checks — inside the workspace, never its `.git`, for the user and
  the agent alike; consult it, don't reimplement it, and don't reintroduce
  a second mechanism that has to agree with it. Know its reach: it bounds
  writes that go THROUGH the IDE. `ide_exec` is a shell with the workspace
  writable in either mode, so it is not a wall around the agent.
- **Third-party code that parses untrusted content runs in a confined
  helper, not in the IDE.** The IDE's process is the host side of the
  boundary — the Flatpak grants it the home, the network, and the portal
  that runs host commands — so a dependency linked into it acts with all
  of that, and a parser bug an input can drive does too. A renderer or
  parser fed what a repository or an agent wrote goes in a helper binary
  started through `taste_confine::confine` (David, 2026-10-09, of the
  Mermaid renderer's eighty crates: "Build the sandboxed helper first").
  `taste-embed` (llama.cpp over the checkout's text) is one, and refuses
  to run otherwise. Images and media use the platform's own sandboxes
  instead of a helper of ours: pictures decode through glycin
  (`glycin.rs`, a sandboxed loader process per image), and audio and
  video play in a WebKit view, whose web process is sandboxed — never
  GDK's `Texture::from_bytes` or a `GtkVideo` in the IDE's process.
- Adapter packages fetched from registries stay version-pinned.
- **Red is for failures and nothing else** (David, 2026-11-18: "Red
  should only be for failures"). Something running low, nearly full, or
  needing attention is amber; a full context window, which the agent
  compacts, is not a status at all. Red is what has gone wrong: a failed
  build, a refused request, a closed plan window.
- **Expected errors are avoided or handled, never surfaced as failures**
  (David, 2026-12-17: "expected errors should either be avoided or
  handled thoughtfully, not surfaced in ways that make the user think
  things are misbehaving"; "I don't need this to push a desktop
  notification or show an error when it's expected"). A network that
  drops, an agent that goes with the container a rebuild replaced, a
  mirror's outage: the IDE waits it out or recovers, and says what it is
  doing in plain words where someone will look — no error row, no red, no
  desktop notification, no tab marked for attention, and nothing sent to
  an agent that invites it to "fix" what is not broken. Before an error
  reaches a surface, ask whether it was foreseeable; if it was, handle it.
- **The interface must be beautiful — and the chat pane and prompt box
  are held to the highest bar in the app.** Beauty here means libadwaita
  HIG fluency (spacing, typography, focus, motion), streaming that never
  stutters or jumps, and input behavior that anticipates (scroll
  anchoring, keyboard-first, honest busy states). UI work is not done
  until it has been *looked at*: screenshot it (probe/Broadway) and judge
  it before shipping. "Works" is the floor, not the bar.
- **Performance is a no-compromise requirement — snappy, always.** The GTK
  main thread never blocks: no filesystem IO, git operations, process
  spawns, or network on it (offload via `runtime().spawn_blocking` and
  apply results with `glib::spawn_future_local`). Per-keystroke work must be
  bounded or coalesced (see the markdown restyle debounce). Widget lists are
  virtualized `ListView`s — the transcript's included, an item per row
  of the conversation's model, built when it comes on screen (ARCHITECTURE
  → "A transcript is a model of rows"). Measure before
  shipping hot paths: `cargo test -p <crate> perf_ -- --ignored --nocapture`
  runs the in-repo profiling harness; for frame-level analysis run the GUI
  under sysprof or `GDK_DEBUG=frames`. Transcript scrolling has a probe of
  its own: `TASTE_PROBE_CHECK=1 TASTE_PROBE_SCROLL=1
  TASTE_PROBE_DELAY_MS=60000` fills the transcript with 200 rows and
  scrolls it down and back up, printing each frame's work and the time
  between frames (`=prose`, `=shell`, `=edit` for one kind of row,
  `TASTE_PROBE_SCROLL_ROWS=N` for fewer rows, or more — past the ~200
  the list binds at once, it builds rows as it scrolls, and the bench
  says what each kind took to build; `TASTE_PROBE_SCROLL_CLOSED=1` leaves
  the steps closed, as a conversation has them). `TASTE_PROBE_ANCHOR=1` (with
`TASTE_PROBE_CHAT=busy`) draws sixty turns from their record, parks the
transcript mid-history, as a reader up it has it, watches it left alone for
six seconds, and then prints whether the row at the top of the view stayed
put through what could move it — rows added below, a row above the view
grown taller, a row above it built again, hundreds more rows below —
`held` or `MOVED` for each. `TASTE_PROBE_SELECT=1` (with
`TASTE_PROBE_PREVIEW=<a long .md>`) grows a selection across the preview's
whole text a step a frame, as a drag does, and prints its frames (a
notebook's face, which is widgets, its longest label instead), and
`=nomap` hides the overview strip first, which tells the strip's cost
apart from the text's; `=focus` gives the preview the keyboard as
a mode's toggle does and prints where it went and whether anything came out
selected, which must be nothing; `=cells` (with
`fixtures/markdown-table.md`) gives the text and a table cell each a
selection and poses a press on the cell and one on the text, printing
what stays selected after each — one selection at a time
(`DocView::one_selection_at`). `TASTE_PROBE_EXPAND=<folder>` expands that folder of the
file tree and prints the longest the main thread was held while its rows
landed (`TASTE_PROBE_EXPAND_PENDING=<file>` with a tab's selection waiting
on a file in it); open a scratch repository with a folder of thousands of
files to make it mean something. Run it on the machine that
  lags, in the build it runs: in the devcontainer it measures llvmpipe's
  software rendering, about 30ms a frame whatever the transcript holds.
- **Convention over configuration over code.** Fixed locations for project
  behavior (see ARCHITECTURE → Conventions); add configuration only where a
  convention can't hold; never add per-project scripting of IDE behavior,
  plugins, or extension points. User-level customization is plain files in
  `~/.config/taste-ide/` (e.g. `templates/<file-name>/<variant>`).
