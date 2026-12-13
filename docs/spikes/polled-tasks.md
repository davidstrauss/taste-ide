# A job inside the app, on the Tasks list

Status: built, 2026-12-13 (David: "Build both"), as proposed below, with
these choices made in the building:
- The rules reach the wrapper as flags before the id
  (`--taste-watch --until=RE --failed-if=RE ID DESCRIPTION OUTPUT [WAIT]`),
  since WAIT already makes the positional count vary.
- The IDE checks only that a pattern is one line of at most 500
  characters. JavaScript compiles it in the wrapper, and a pattern it
  cannot read is a failed run (exit 2) whose output says why, since Rust's
  `regex` would refuse patterns JavaScript takes and take ones it refuses.
- The row's latest line skips the run's own header and the board's end
  line, and a run's output redraws the Tasks section at most once a second
  (`window.rs`, on `Event::TaskOutput`).

## What was asked

The bandit project's agent, listing what slowed it down (2026-12-12):
the jobs its web app runs (a stem separation, a render) are on no list,
so the user cannot see them, and it asked for "a task that polls this URL
and shows what it says".

## What exists

Most of it already does. `task_monitor` puts work that is running
elsewhere on the user's Tasks list (`taste_core::tasks::Adhoc::Watch`):
`command`'s output is the row's output, and its exit, or `wait_command`'s,
ends the watch. A poll is a command like any other:

```sh
while sleep 5; do curl -fsS localhost:3000/jobs/42; echo; done
```

That runs through the environment's task wrapper, so it is journaled,
keeps the VM up, outlives the IDE, and is read with `task_output` and
waited on with `wait`, like every other run. Nothing about a URL needs a
kind of task of its own, and adding one would be a second way to do what
a shell line does (convention over configuration over code).

So the agent did not lack the mechanism. Three things kept it from being
the answer:

1. **Nothing told it a poll is a watch.** `task_monitor`'s description
   and the guidance talk about logs and PIDs (`tail -f`, `tail --pid`),
   not a job the app reports on over HTTP. An agent reading them does not
   see a job queue there.
2. **The row does not say what the job says.** An ad hoc run's row reads
   its description over `watching: <command>` (`Adhoc::summary`). For a
   poll, the command is the least interesting thing about it; what the
   user wants at a glance is the last thing the job reported: `stems:
   3/4`, `rendering 62%`.
3. **A poll never ends on its own.** A loop runs until stopped, so a
   finished job leaves a row running forever, and `wait` on it never
   returns for the reason the agent cares about. The loop can test for
   the end itself (`… | grep -q '"state":"done"' && break`), but that
   is fiddly to write on one line, and a pipe through `grep` is exactly
   what the guidance tells agents not to put in front of the user.

## Proposal

Three small changes, none a new kind of task.

### 1. The row shows the run's latest line

An ad hoc run's subtitle becomes the last non-empty line of its output
(trimmed, one line, ANSI stripped by `plain_line`) once it has printed
one, and stays `watching: <command>` / the command until then. The full
command stays in the tooltip (`Adhoc::header`). This is for every ad hoc
run, not only polls: a background build's last line (`Compiling foo`) is
more use on its row than the command that started it, too. The board
already holds each run's lines (`TaskBoard::lines`), so this is a read of
what is there; the row is redrawn when lines land, coalesced to the
board's existing pace so a chatty run does not redraw per line.

Open point: a poll whose line is JSON (`{"state":"running","done":3,
"of":4}`) shows as JSON. That is legible enough at a row's width and
honest; the agent can shape it with `jq -r` in the command if it wants
words. No extraction language goes into the IDE.

### 2. `task_monitor` takes `until`

An optional regex. When a line of `command`'s output matches it, the
watch ends: the run's state is finished (exit 0), its row stops spinning,
and a `wait` on it returns. A second optional regex, `failed_if`, ends it
failed (exit 1), for a job that reports an error. Without them a watch
ends as it does now. This is evaluated by the task wrapper in the
container, beside the watch it already runs, so it holds while the IDE
is closed and the keeper serves the run.

```json
{
  "description": "Separate stems for track 7",
  "command": "while sleep 5; do curl -fsS localhost:3000/jobs/42 | jq -r '\"\\(.state) \\(.done)/\\(.of)\"'; done",
  "until": "^done ",
  "failed_if": "^failed "
}
```

### 3. Say so where agents read it

`task_monitor`'s description gains the poll as its second example (one
sentence, with `until`), and the guidance's long-running-work paragraph
names "a job the app runs" beside "a process started earlier, a job, a
deploy". That raises `GUIDANCE_REVISION`.

## Not proposed

- **A URL argument** (`url`, `every`), with the IDE doing the fetching.
  It would fetch from the IDE's process, on the host side of the
  boundary, at a port the container chose; the wrapper's curl in the
  container is the right side for it. It would also need its own answer
  for headers, auth, and methods, each of which a shell line already has.
- **Progress bars from a parsed fraction.** Tempting (`3/4` → a bar),
  but a convention the IDE invents and the agent must learn. The latest
  line is the honest first step; a bar can follow if the lines turn out
  to be fractions nearly every time.

## Cost

Small: the subtitle is `filetree.rs`'s `adhoc_row` and a redraw on new
lines; `until`/`failed_if` are two optional fields on `Adhoc::Watch`,
carried in `wrapper_args` and `from_report`, and two regex checks in the
wrapper's watch (the script `taste_devcontainer::channel` installs, at `--taste-watch`); the descriptions
and guidance are text. A probe pose (`TASTE_PROBE_TASKS=adhoc` already
seeds a watch) shows the latest line on its row.
