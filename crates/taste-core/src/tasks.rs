//! The project's tasks (taskfile.dev): listed, run in the environment,
//! and their output kept — for the Tasks section and its tabs, and for the
//! agents' `task_*` tools alike (David, 2026-09-23: "I want Taskfile.dev
//! support … Also, expose tasks to the agent").
//!
//! **Listed by `task` itself, where it can be.** `task --list-all --json`,
//! run in the environment's container, is the list as `task` sees it —
//! includes, namespaces, and all — and it needs no YAML reader here.
//! Without `task`, or without a container to run it in, nothing is listed:
//! the section and the tools say what is missing instead.
//!
//! **Run where the files are, never on the host.** A task runs through
//! the environment's exec target, which is the container; a context with
//! no target refuses rather than falling back (CLAUDE.md → the boundary is
//! the host). One [`TaskBoard`] per workspace holds every run, whoever
//! started it — the user's button or an agent's `task_run` — so a run
//! either starts shows in the same row and the same tab, and its output
//! goes out on the bus in batches (`Event::TaskOutput`) rather than a line
//! at a time. A run is one task on the tokio runtime the workspace's other
//! processes use: its two streams, the flush tick, and Stop in one
//! `select!`, the process killed if the run is dropped.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tracing_mutex::stdsync::Mutex;

use crate::environment::EnvironmentId;
use crate::event::{Event, EventBus};
use crate::{ExecContext, Files};

/// Lines a run keeps, for a tab opened late and for `task_output`.
const KEPT_LINES: usize = 5000;

/// One task, as the section lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskInfo {
    /// The name `task` runs it by — `build`, or `docker:build` from an
    /// include.
    pub name: String,
    /// Its `desc`, when it has one.
    pub desc: String,
    /// Where `task` says it is defined: the Taskfile, as a path in the
    /// container, and its key's line and column.
    pub location: Option<TaskLocation>,
    /// What it asks to be given (`requires` less what is given elsewhere),
    /// as the Taskfile reader found it (`taste-taskfile`): `None` until
    /// read, or when it could not be.
    pub requires: Option<Vec<Required>>,
    /// The port it serves, which makes it the service of that forwarded
    /// port: its own `env`'s literal `PORT`, as the Taskfile reader found
    /// it (`taste-taskfile`). `None` when it sets none, or until read.
    pub port: Option<u16>,
}

impl TaskInfo {
    /// A task listed by name alone, before anything about it is read.
    pub fn named(name: impl Into<String>, desc: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            desc: desc.into(),
            location: None,
            requires: None,
            port: None,
        }
    }

    /// Whether it asks for `var` to be given.
    pub fn takes(&self, var: &str) -> bool {
        self.requires
            .iter()
            .flatten()
            .any(|required| required.name == var)
    }

    /// The variable it is given the path of the file or folder named
    /// `name` in, when it asks for one that path fits: on a file, a
    /// `FILE_<EXT>` whose extension the name ends in, then `FILE`; on a
    /// folder, `DIR`; on either, then [`FILE_OR_DIR_VAR`]. `None` when it
    /// asks for none, and so is not offered on that row.
    pub fn path_var(&self, name: &str, is_dir: bool) -> Option<String> {
        let names = self.requires.iter().flatten().map(|r| r.name.as_str());
        if !is_dir {
            let name = name.to_lowercase();
            let typed = names
                .clone()
                .filter_map(|var| Some((var, file_ext(var)?)))
                .filter(|(_, ext)| name.len() > ext.len() && name.ends_with(ext.as_str()))
                // The longest extension that fits: `FILE_TAR_GZ` before
                // `FILE_GZ` on `a.tar.gz`.
                .max_by_key(|(_, ext)| ext.len());
            if let Some((var, _)) = typed {
                return Some(var.to_string());
            }
        }
        let own = if is_dir { DIR_VAR } else { FILE_VAR };
        [own, FILE_OR_DIR_VAR]
            .into_iter()
            .find(|var| self.takes(var))
            .map(str::to_string)
    }
}

/// The extension a `FILE_<EXT>` variable names, lowercased with its dot:
/// `FILE_RS` is `.rs`, and each further underscore is a dot, so
/// `FILE_TAR_GZ` is `.tar.gz`. `None` for any other variable, and for
/// [`FILE_OR_DIR_VAR`], which is not an extension.
pub fn file_ext(var: &str) -> Option<String> {
    let rest = var.strip_prefix("FILE_")?;
    if var == FILE_OR_DIR_VAR
        || rest
            .split('_')
            .any(|part| part.is_empty() || !part.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        return None;
    }
    Some(format!(".{}", rest.to_lowercase().replace('_', ".")))
}

/// Where a task is defined, as `task --list-all --json` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLocation {
    pub taskfile: String,
    pub line: usize,
    pub column: usize,
}

/// One variable a task asks to be given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Required {
    pub name: String,
    pub allowed: Allowed,
}

/// The values a required variable may take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allowed {
    Any,
    /// One of these (`enum: [check, write]`).
    OneOf(Vec<String>),
    /// An `enum` Task fills in at run time: anything may be typed, and
    /// Task refuses what it does not allow.
    Unresolved,
}

/// The variable a task that runs on a file asks for: the file tree offers
/// such a task on a file's menu and gives it the file. The value is the
/// path in the container, absolute, so `{{q .FILE}}` names the file
/// wherever the task's `dir` is.
pub const FILE_VAR: &str = "FILE";
/// The same for a folder.
pub const DIR_VAR: &str = "DIR";
/// The same for either: offered on a file's menu and a folder's. Not
/// `PATH`, which Task would take from the environment, so a task that
/// required it would always have it.
pub const FILE_OR_DIR_VAR: &str = "FILE_OR_DIR";
// And `FILE_<EXT>` ([`file_ext`]): a file, offered only on a file whose
// name ends in that extension, whatever its case. Nothing enforces it;
// it says where the task belongs, not what it will take.

/// Whether `var` is one of the path variables, whose value is a path in
/// the container.
pub fn is_path_var(var: &str) -> bool {
    [FILE_VAR, DIR_VAR, FILE_OR_DIR_VAR].contains(&var) || file_ext(var).is_some()
}

/// What a task's last run came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Idle,
    Running,
    Succeeded,
    Failed,
}

/// When a run started and, once it has, ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunTimes {
    pub started: std::time::SystemTime,
    pub ended: Option<std::time::SystemTime>,
}

/// A run's state as its row says it, with how long it has gone: "running
/// 12 min" while it runs, and "failure @ 3 min" once it has ended, the
/// time it took, its outcome a noun before the @ (David, 2026-12-07:
/// "running [duration]"; "success/failure @ [duration]"; 2026-12-10: "use
/// success @ instead of successful @"). The state alone where the IDE did
/// not see the run start.
pub fn run_words(state: RunState, times: Option<RunTimes>, now: std::time::SystemTime) -> String {
    let took = |from: std::time::SystemTime, to: std::time::SystemTime| {
        short_duration(to.duration_since(from).unwrap_or_default())
    };
    match (state, times) {
        (RunState::Running, Some(times)) => format!("running {}", took(times.started, now)),
        (
            RunState::Succeeded | RunState::Failed,
            Some(RunTimes {
                started,
                ended: Some(ended),
            }),
        ) => {
            let outcome = if state == RunState::Succeeded {
                "success"
            } else {
                "failure"
            };
            format!("{outcome} @ {}", took(started, ended))
        }
        _ => state.words().to_string(),
    }
}

/// `40 s`, `12 min`, `1 hr 5 min`, `3 hr`, `2 d 4 hr`: a span as a row
/// has room for it, to the unit below the largest.
pub fn short_duration(span: std::time::Duration) -> String {
    let secs = span.as_secs();
    let (days, hours, mins) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    match secs {
        0..=59 => format!("{secs} s"),
        60..=3599 => format!("{} min", secs / 60),
        3600..=86_399 if mins == 0 => format!("{} hr", secs / 3600),
        3600..=86_399 => format!("{} hr {mins} min", secs / 3600),
        _ if hours == 0 => format!("{days} d"),
        _ => format!("{days} d {hours} hr"),
    }
}

impl RunState {
    pub fn words(self) -> &'static str {
        match self {
            RunState::Idle => "",
            RunState::Running => "running",
            RunState::Succeeded => "succeeded",
            RunState::Failed => "failed",
        }
    }
}

/// A run that is no task of the Taskfile's: work an agent put on the
/// user's Tasks list so the user sees what is busy (David, 2026-12-06: "a
/// way for the agent to put something long-running into a virtual
/// Taskfile task without actually writing it to a Taskfile"). It is shown
/// at the top of the list, and its row's one button stops it while it
/// runs and removes it once it has ended. It runs through the same
/// wrapper in the container as a task does (`taste_devcontainer::channel`'s
/// reporter, `--taste-run` and `--taste-watch`), so it is journaled there,
/// keeps the VM up while it runs, and outlives the IDE as a task's run does.
///
/// Its shape is Claude Code's, so an agent of any kind meets the interface
/// Claude Code's models already know rather than one of the IDE's own
/// (David, 2026-12-06: "We don't need to invent our own"): a generated task
/// id names it, its description titles its row, and it is read and stopped
/// by that id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Adhoc {
    /// A shell command line run in the background, as Claude Code's Bash
    /// `run_in_background` runs one (`ide_exec`'s `run_in_background`).
    Command {
        command: String,
        description: String,
    },
    /// Work already running elsewhere, watched as Claude Code's Monitor
    /// watches (`task_monitor`): `output`'s stdout and stderr are the run's
    /// output and its exit ends the watch; with `wait`, `wait` exiting ends
    /// it instead, its exit status the run's, and `output` is ended. A stop
    /// ends the watching, never the work, since nothing here knows how.
    ///
    /// `until` and `failed_if` are JavaScript regular expressions the
    /// wrapper matches against each line of `output`: the first line that
    /// matches `failed_if` ends the watch failed (exit 1), and one that
    /// matches `until` ends it finished (exit 0), `failed_if` taken first
    /// on a line both match. They are the wrapper's to hold, so they hold
    /// while no IDE is listening.
    Watch {
        output: String,
        wait: Option<String>,
        description: String,
        until: Option<String>,
        failed_if: Option<String>,
    },
}

impl Adhoc {
    /// The wrapper's arguments for a run of this named `name`.
    pub fn wrapper_args(&self, name: &str) -> Vec<String> {
        match self {
            Adhoc::Command {
                command,
                description,
            } => vec![
                "--taste-run".into(),
                name.into(),
                description.clone(),
                command.clone(),
            ],
            Adhoc::Watch {
                output,
                wait,
                description,
                until,
                failed_if,
            } => {
                // The rules ride as flags right after `--taste-watch`, ahead
                // of the positionals, so the optional WAIT's place in them
                // never depends on how many rules there are (the wrapper's
                // comment at `--taste-watch` says why).
                let mut args = vec!["--taste-watch".into()];
                args.extend(until.iter().map(|re| format!("--until={re}")));
                args.extend(failed_if.iter().map(|re| format!("--failed-if={re}")));
                args.extend([name.into(), description.clone(), output.clone()]);
                args.extend(wait.clone());
                args
            }
        }
    }

    /// As the wrapper's report carries it: `{"command", "description"}` or
    /// `{"output", "wait"?, "until"?, "failed_if"?, "description"}`.
    pub fn from_report(value: &serde_json::Value) -> Option<Self> {
        let text = |key: &str| value[key].as_str().map(str::to_string);
        let description = text("description").unwrap_or_default();
        match (text("command"), text("output"), text("wait")) {
            (Some(command), None, None) => Some(Adhoc::Command {
                command,
                description,
            }),
            (None, Some(output), wait) => Some(Adhoc::Watch {
                output,
                wait,
                description,
                until: text("until"),
                failed_if: text("failed_if"),
            }),
            _ => None,
        }
    }

    /// Its output's first line, as a task's is `$ task NAME`.
    pub fn header(&self) -> String {
        match self {
            Adhoc::Command { command, .. } => format!("$ {command}"),
            Adhoc::Watch {
                output,
                wait: Some(wait),
                ..
            } => format!("$ {output} — watched until `{wait}` exits{}", self.rules()),
            Adhoc::Watch { output, .. } => {
                format!("$ {output} — watched until it exits{}", self.rules())
            }
        }
    }

    /// A watch's rules as its header says them: ", or until /…/, or failed
    /// if /…/", empty for a run with none.
    fn rules(&self) -> String {
        match self {
            Adhoc::Watch {
                until, failed_if, ..
            } => {
                let mut said = String::new();
                if let Some(re) = until {
                    said.push_str(&format!(" — until /{re}/"));
                }
                if let Some(re) = failed_if {
                    said.push_str(&format!(" — failed if /{re}/"));
                }
                said
            }
            Adhoc::Command { .. } => String::new(),
        }
    }

    /// What it is, as the agent described it — the row's title.
    pub fn description(&self) -> &str {
        match self {
            Adhoc::Command { description, .. } | Adhoc::Watch { description, .. } => description,
        }
    }

    /// What it runs, on one line, for its row's subtitle: a command of
    /// several lines has them joined with ⏎, since a subtitle that drew each
    /// stood the row six lines tall (David, 2026-12-06: "This is too
    /// tall"). Its tooltip has it whole ([`Self::header`]).
    pub fn summary(&self) -> String {
        match self {
            Adhoc::Command { command, .. } => one_line(command),
            Adhoc::Watch { output, .. } => format!("watching: {}", one_line(output)),
        }
    }

    pub fn is_watch(&self) -> bool {
        matches!(self, Adhoc::Watch { .. })
    }
}

/// `text`'s lines, trimmed and the blank ones dropped, joined with ⏎.
fn one_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ⏎ ")
}

/// Whether `description` will do as an ad hoc run's title: present, one
/// line, and short enough for a row.
pub fn adhoc_description_ok(description: &str) -> bool {
    !description.trim().is_empty()
        && description.chars().count() <= 120
        && !description.chars().any(char::is_control)
}

/// An ad hoc run as the board has it, for the Tasks section's top rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdhocRun {
    pub name: String,
    pub adhoc: Adhoc,
    pub state: RunState,
    pub times: Option<RunTimes>,
    /// What it last said ([`TaskBoard::last_line`]), for its row's subtitle.
    /// Part of the run so that a new line is a change the list sees.
    pub last_line: Option<String>,
}

/// Whether `name` will do for an ad hoc run: what a task's name is made
/// of, short, and nothing a shell, a tab's key, or the list's namespaces
/// (`:`) would read as more than a name.
pub fn adhoc_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        && !name.starts_with(['-', '.'])
}

/// What the section shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing {
    /// The checkout has no Taskfile: the ghost row alone.
    NoTaskfile,
    Tasks {
        /// The tasks as `task` lists them; empty when it could not be asked.
        tasks: Vec<TaskInfo>,
        /// Why `task` could not list them, when it could not: no container,
        /// or no `task` in it — and so none can be run either.
        cannot_run: Option<String>,
    },
}

/// The Task the IDE brings when the image has none: pinned, fetched into
/// each VM beside the agent's node and checked against these sums, and
/// mounted read-only into every container at [`IDE_TASK_DIR`]
/// (`taste_devcontainer::agentnode`). Task is one static binary, so it runs
/// whatever the image's C library. Bump all three from
/// `https://github.com/go-task/task/releases/download/v<version>/task_checksums.txt`,
/// and `.devcontainer/Containerfile`'s with them, which a test holds equal:
/// `taste-taskfile`'s reader is checked against that Task.
pub const IDE_TASK_VERSION: &str = "3.55.0";
/// `task_linux_amd64.tar.gz`.
pub const IDE_TASK_SHA256_AMD64: &str =
    "82ed42072d958476ee5da1619366bcc6bff06cc567eb1403e83be3b03a21dd03";
/// `task_linux_arm64.tar.gz`.
pub const IDE_TASK_SHA256_ARM64: &str =
    "6dadcfe592c04b1ac4cbb3175cf4388a61e01359ce699164a2ddf441a50d36db";
/// Where the IDE's runtime directory is in a container.
pub const IDE_TASK_DIR: &str = "/opt/taste-agent";

/// Where the IDE's `task` wrapper journals each run in a container: what
/// was run, its output, and how it ended, a directory a run. The run goes
/// on when the IDE closes, and a reopened one finds it here — still
/// running, or how it ended (`taste_devcontainer::channel`'s reporter).
/// The container's own, so it lasts as long as what it records can.
pub const JOURNAL_DIR: &str = "/tmp/taste-tasks";

/// A shell line setting `t` to the Task to run: the image's own, under
/// either of its names, first — a project that installs Task chose its
/// version — and the IDE's otherwise (David, 2026-10-04: "Can I have tasks
/// always work in devcontainers, similarly to how agents always work by
/// the IDE loading in the support?"). `t` is empty when there is none.
///
/// Fedora packages Task as `go-task`, binary and all, so an image that
/// installed it the obvious way had no `task` and the section said it was
/// not installed — a dead end an agent met writing a devcontainer, with the
/// tool sitting right there (2026-09-23).
pub fn locate_task() -> String {
    format!(
        "t=$(command -v task || command -v go-task || for f in \
         {IDE_TASK_DIR}/task-v{IDE_TASK_VERSION}-linux-*/task; do \
         if [ -x \"$f\" ]; then echo \"$f\"; break; fi; done)"
    )
}

/// The prelude a user's terminal in an environment starts with: `task` made
/// to resolve exactly as the GUI's runs resolve it ([`locate_task`]) — the
/// image's own `task` first, else its `go-task` (as a `task` function, since
/// that is the name everyone types), else the IDE's pinned Task, put last on
/// `PATH` — and then the interactive bash the terminal always ran, in its
/// place. Without it, `task` was the agents' and the GUI's and not the
/// user's: an agent's "run `task gmail:add` in the terminal" met
/// "task: command not found" in an image that has no Task of its own (David,
/// 2026-10-11). It runs the task as itself, with the terminal's input, so a
/// task that asks for a password or takes arguments works as it would
/// anywhere.
///
/// `wrapper` is the environment's `task` wrapper directory
/// (`taste_core::environment::container_task_wrapper_dir`): when the IDE's
/// channel has written its wrapper there, it goes first on `PATH`, and it
/// resolves the real Task this same way while telling the IDE the run is
/// happening, so it shows in the Tasks section.
pub fn terminal_prelude(wrapper: &Path) -> String {
    let wrapper = wrapper.display();
    format!(
        "if [ -x \"{wrapper}/task\" ]; then PATH=\"{wrapper}:$PATH\"; export PATH; fi; \
         if ! command -v task >/dev/null 2>&1; then \
           if command -v go-task >/dev/null 2>&1; then \
             task() {{ go-task \"$@\"; }}; export -f task; \
           else \
             for d in {IDE_TASK_DIR}/task-v{IDE_TASK_VERSION}-linux-*; do \
               if [ -x \"$d/task\" ]; then PATH=\"$PATH:$d\"; export PATH; break; fi; \
             done; \
           fi; \
         fi; \
         exec /bin/bash"
    )
}

/// `task`, wherever [`locate_task`] finds it, with `args`: the program and
/// argv to resolve in the container. The shell hands over with `exec`, so
/// there is one process, and exits 127 when there is no Task at all, which
/// is what "not installed" is read from.
fn task_command(args: &[&str]) -> (&'static str, Vec<String>) {
    let mut argv = vec![
        "-c".to_string(),
        format!(
            "{}; [ -n \"$t\" ] || exit 127; exec \"$t\" \"$@\"",
            locate_task()
        ),
        "task".to_string(),
    ];
    argv.extend(args.iter().map(|arg| arg.to_string()));
    ("sh", argv)
}

/// The tasks of the checkout at `root`, as `task` in the environment
/// lists them, else as the Taskfile names them. Blocking: a stat, maybe a
/// read, and a process in the container.
pub fn list(exec: &ExecContext, files: &Files, root: &Path) -> Listing {
    let has_taskfile = crate::conventions::TASKFILE_NAMES
        .iter()
        .any(|name| files.is_file(&root.join(name)));
    if !has_taskfile {
        return Listing::NoTaskfile;
    }
    let cannot_run = if exec.has_exec_target() {
        let (program, argv) = task_command(&["--list-all", "--json"]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let spec = exec.resolve(program, &argv, false);
        match std::process::Command::new(&spec.program)
            .args(&spec.args)
            .stdin(std::process::Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => {
                if let Some(tasks) = parse_list_json(&out.stdout) {
                    return Listing::Tasks {
                        tasks,
                        cannot_run: None,
                    };
                }
                "task listed nothing it could be read from".to_string()
            }
            Ok(out) => {
                let said = String::from_utf8_lossy(&out.stderr);
                if said.contains("executable file not found") || out.status.code() == Some(127) {
                    "task is not in the environment's image (as task, or as Fedora's \
                     go-task), and the IDE's own Task is not deployed in its VM — the \
                     Virtual Machine log says why; add Task to the image to list and run \
                     these tasks"
                        .to_string()
                } else {
                    format!(
                        "task could not read the Taskfile: {}",
                        said.lines().last().unwrap_or("").trim()
                    )
                }
            }
            Err(e) => format!("the environment could not be asked: {e}"),
        }
    } else {
        "no container is running for task to list and run them in".to_string()
    };
    // No guess at the list without `task`: a list it cannot run is no use,
    // and `task` is the only reader of a Taskfile that is right about it
    // (David, 2026-09-23: "You shouldn't bother with a fallback reader if
    // we need \"task\" installed to run tasks").
    Listing::Tasks {
        tasks: Vec::new(),
        cannot_run: Some(cannot_run),
    }
}

/// Whether `var` is a name a `NAME=value` argument gives Task: a letter
/// or an underscore, then letters, digits, and underscores.
fn is_var_name(var: &str) -> bool {
    let mut chars = var.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A run's arguments as its first line shows them: quoted as a shell would
/// need them, so the line is one that could be typed.
fn shown_args(args: &[&str]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./:=+,@%".contains(c))
            {
                arg.to_string()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A line as a terminal left it: a task runs in one, so its lines end in
/// `\r`, and a progress bar redraws itself with bare `\r`s — of which only
/// what the last one left is what a terminal ended up showing.
fn terminal_line(line: &str) -> String {
    let line = line.trim_end_matches('\r');
    line.rsplit('\r')
        .find(|part| !part.is_empty())
        .unwrap_or("")
        .to_string()
}

/// A line without its terminal escapes: what an agent reads of a task's
/// output (`task_output`), where colour is bytes to pay for and nothing to
/// see. CSI sequences (`ESC [ … final`) and OSC ones (`ESC ] … BEL` or
/// `ESC \\`) go; anything else is kept.
pub fn plain_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            // A two-character escape (`ESC (`, `ESC =`, …): both go.
            Some(_) | None => {}
        }
    }
    out
}

/// `task --list-all --json`'s tasks: `{"tasks": [{"name", "desc", …}]}`.
fn parse_list_json(bytes: &[u8]) -> Option<Vec<TaskInfo>> {
    let doc: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let tasks = doc.get("tasks")?.as_array()?;
    Some(
        tasks
            .iter()
            .filter_map(|task| {
                let location = task.get("location").and_then(|at| {
                    Some(TaskLocation {
                        taskfile: at.get("taskfile")?.as_str()?.to_string(),
                        line: at.get("line")?.as_u64()? as usize,
                        column: at.get("column")?.as_u64()? as usize,
                    })
                });
                Some(TaskInfo {
                    location,
                    ..TaskInfo::named(
                        task.get("name")?.as_str()?,
                        task.get("desc")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default(),
                    )
                })
            })
            .collect(),
    )
}

/// One line of the Tasks section's outline: a task, or a heading for the
/// namespace tasks share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineEntry {
    /// How deep it sits: 0 at the top.
    pub depth: usize,
    /// What the line says — the name's last part for a task, the
    /// namespace for a heading.
    pub label: String,
    /// The task this line is, by its index in the list; `None` for a
    /// namespace's heading.
    pub task: Option<usize>,
    /// The namespace a heading opens, `dev` or `db:migrate`; for a task,
    /// the namespace it sits in (empty at the top) — what folding keys on.
    pub path: String,
    /// A heading: it folds the lines under it. A heading can be a task too
    /// (`dev` beside `dev:init`), and then it runs as one.
    pub folds: bool,
}

/// The tasks as an outline on `task`'s own separator, in the order they
/// were listed: `dev:init` is `init` under a `dev` heading, and a task
/// named for a namespace (`dev` beside `dev:init`) is the heading itself
/// (David, 2026-09-23: "Show tasks as a hierarchy using the colon
/// separator").
pub fn outline(names: &[String]) -> Vec<OutlineEntry> {
    struct Node {
        label: String,
        task: Option<usize>,
        children: Vec<Node>,
    }
    let mut roots: Vec<Node> = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let parts: Vec<&str> = name.split(':').filter(|p| !p.is_empty()).collect();
        let mut level = &mut roots;
        for (depth, part) in parts.iter().enumerate() {
            let at = match level.iter().position(|node| node.label == *part) {
                Some(at) => at,
                None => {
                    level.push(Node {
                        label: part.to_string(),
                        task: None,
                        children: Vec::new(),
                    });
                    level.len() - 1
                }
            };
            let node = &mut level[at];
            if depth + 1 == parts.len() {
                node.task = Some(index);
            }
            level = &mut node.children;
        }
    }
    // A namespace is a heading. One that is only a namespace runs nothing;
    // one that is also a task (`dev` beside `dev:init`) is that task, and
    // runs as one (David, 2026-09-23: "It also doesn't make sense to
    // \"play\" dev if it's just a header … But you are correct that a
    // heading that's also a task gets a play button").
    fn flatten(nodes: &[Node], depth: usize, prefix: &str, out: &mut Vec<OutlineEntry>) {
        for node in nodes {
            if node.children.is_empty() {
                out.push(OutlineEntry {
                    depth,
                    label: node.label.clone(),
                    task: node.task,
                    path: prefix.to_string(),
                    folds: false,
                });
                continue;
            }
            let path = if prefix.is_empty() {
                node.label.clone()
            } else {
                format!("{prefix}:{}", node.label)
            };
            out.push(OutlineEntry {
                depth,
                label: node.label.clone(),
                task: node.task,
                path: path.clone(),
                folds: true,
            });
            flatten(&node.children, depth + 1, &path, out);
        }
    }
    let mut out = Vec::new();
    flatten(&roots, 0, "", &mut out);
    out
}

/// How long a run started through the environment's `task` wrapper may go
/// unreported before it is taken to have never started
/// ([`TaskBoard::give_up_unreported`]). The wrapper reports within a
/// second of starting; this is that with room for a loaded container.
const REPORT_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// One run's record: what it said, how it ended, and how to stop it.
struct Run {
    /// How it ended: its exit status, once it has, when it said one.
    code: Option<i32>,
    lines: Vec<String>,
    state: RunState,
    stop: Option<Arc<tokio::sync::Notify>>,
    /// Started by the board through the environment's `task` wrapper, and
    /// not yet reported by it: its stop is held for the wrapper's report,
    /// and goes to the container directly too, through `stopper`.
    pending: bool,
    stopper: Option<crate::exec::Stopper>,
    /// What it is when it is no task of the Taskfile's ([`Adhoc`]).
    adhoc: Option<Adhoc>,
    /// When the board first had it, for the order ad hoc rows stand in.
    since: std::time::SystemTime,
    /// When it started and ended, as far as this IDE saw: `started` is
    /// `None` for a run it heard of only once it had ended, from the
    /// wrapper's journal, and `ended` is `None` while it runs. What a
    /// row's "running 12 min" and "failure @ 3 min" are read from.
    started: Option<std::time::SystemTime>,
    ended: Option<std::time::SystemTime>,
}

impl Run {
    /// The last line of its output with something in it, plain and
    /// trimmed, leaving out the header the board put first ([`Adhoc::header`])
    /// and the board's own line at its end;
    /// `None` while it has said nothing. Read from the end, so a run that
    /// has said a great deal costs what its last lines do.
    fn last_line(&self) -> Option<String> {
        let header = self.adhoc.as_ref().map(Adhoc::header);
        self.lines.iter().rev().find_map(|line| {
            let line = plain_line(line);
            let line = line.trim();
            // The board's own words at a run's end ("— done —"): the row's
            // caption already says how it ended, and what the run said
            // last is the line before.
            let ending = line.starts_with("— ") && line.ends_with(" —");
            (!line.is_empty() && !ending && header.as_deref() != Some(line))
                .then(|| line.to_string())
        })
    }

    fn times(&self) -> Option<RunTimes> {
        Some(RunTimes {
            started: self.started?,
            ended: self.ended,
        })
    }
}

/// Every task run in the workspace, by environment and name — the user's
/// and the agents' alike.
#[derive(Clone)]
pub struct TaskBoard {
    runs: Arc<Mutex<HashMap<(EnvironmentId, String), Run>>>,
    events: EventBus,
}

impl TaskBoard {
    pub fn new(events: EventBus) -> Self {
        Self {
            runs: Arc::new(Mutex::new(HashMap::new())),
            events,
        }
    }

    pub fn state(&self, env: &EnvironmentId, name: &str) -> RunState {
        self.runs
            .lock()
            .unwrap()
            .get(&(env.clone(), name.to_string()))
            .map_or(RunState::Idle, |run| run.state)
    }

    /// The exit status the last run of `name` ended with: `None` while it
    /// runs, and for a run that ended without one (a signal, its
    /// container gone).
    pub fn exit_code(&self, env: &EnvironmentId, name: &str) -> Option<i32> {
        self.runs
            .lock()
            .unwrap()
            .get(&(env.clone(), name.to_string()))
            .and_then(|run| run.code)
    }

    /// What the last run of `name` has said so far.
    pub fn lines(&self, env: &EnvironmentId, name: &str) -> Vec<String> {
        self.runs
            .lock()
            .unwrap()
            .get(&(env.clone(), name.to_string()))
            .map(|run| run.lines.clone())
            .unwrap_or_default()
    }

    /// The last thing the ad hoc run `name` printed, as a row shows it, or
    /// `None` while it has printed nothing. Asked rather than copying every
    /// line to the window, which would copy a chatty run's whole record for
    /// one row's words.
    pub fn last_line(&self, env: &EnvironmentId, name: &str) -> Option<String> {
        self.runs
            .lock()
            .unwrap()
            .get(&(env.clone(), name.to_string()))
            .and_then(Run::last_line)
    }

    /// Stop a running task: the process running it killed.
    pub fn stop(&self, env: &EnvironmentId, name: &str) {
        let (stop, stopper) = self
            .runs
            .lock()
            .unwrap()
            .get(&(env.clone(), name.to_string()))
            .map_or((None, None), |run| {
                (
                    run.stop.clone(),
                    run.pending.then(|| run.stopper.clone()).flatten(),
                )
            });
        // Held when nothing is waiting on it yet: the wrapper's report,
        // when it comes, picks it up and stops the run.
        if let Some(stop) = stop {
            stop.notify_one();
        }
        // A run its wrapper has not reported is stopped where it runs as
        // well, by its mark, as a direct run is.
        if let Some(stopper) = stopper {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let _in = runtime.enter();
                stopper.interrupt();
                runtime.spawn(async move {
                    tokio::time::sleep(crate::exec::Stopper::GRACE).await;
                    stopper.kill();
                });
            }
        }
    }

    /// Run `name` in `exec`'s container, resolved as the user's command or
    /// — `by_agent` — as an agent's, with the agent's git policy. Refused,
    /// never run on the host, when there is no container to run it in, and
    /// while a run of it is under way. Runs on the tokio runtime the caller
    /// is in (the GTK side enters the app's for the call).
    ///
    /// With `wrapper` — the environment's own `task` wrapper, there while
    /// its channel is up — the run is started through it and detached from
    /// the IDE: it journals itself in the container and reports back as a
    /// terminal's run does, so it goes on when the IDE closes and a
    /// reopened IDE finds it (`begin_external`). Without one it runs as a
    /// child of the IDE and ends with it.
    pub fn start(
        &self,
        env: &EnvironmentId,
        name: &str,
        exec: &ExecContext,
        by_agent: bool,
        wrapper: Option<&std::path::Path>,
    ) -> Result<(), String> {
        self.start_with(env, name, &[], exec, by_agent, wrapper)
    }

    /// [`Self::start`], with variables given as `task` takes them on its
    /// command line (`task fmt FILE=/workspaces/p/src/a.rs`): what the play
    /// asked for, or the file a menu was opened on. The run is still the
    /// task's — one at a time, whatever it was given.
    pub fn start_with(
        &self,
        env: &EnvironmentId,
        name: &str,
        vars: &[(String, String)],
        exec: &ExecContext,
        by_agent: bool,
        wrapper: Option<&std::path::Path>,
    ) -> Result<(), String> {
        if vars.iter().any(|(var, _)| !is_var_name(var)) {
            return Err("a variable's name is not one Task takes".to_string());
        }
        let args: Vec<String> = std::iter::once(name.to_string())
            .chain(vars.iter().map(|(var, value)| format!("{var}={value}")))
            .collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if !exec.has_exec_target() {
            return Err("no container is running to run it in".to_string());
        }
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| "no runtime to run it on (the caller must be in one)".to_string())?;
        let key = (env.clone(), name.to_string());
        if self.state(env, name) == RunState::Running {
            return Err(format!("{name} is already running"));
        }
        if let Some(wrapper) = wrapper {
            return self.start_detached(&runtime, key, &args, exec, by_agent, wrapper, None);
        }
        let (program, argv) = task_command(&args);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let spec = if by_agent {
            exec.resolve_for_agent_in_terminal(program, &argv)
        } else {
            exec.resolve_in_terminal(program, &argv)
        };
        let mut child = {
            let _in = runtime.enter();
            tokio::process::Command::new(&spec.program)
                .args(&spec.args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| format!("could not run task: {e}"))?
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stopper = spec.stopper.clone();
        let stop = Arc::new(tokio::sync::Notify::new());
        let first = format!("$ task {}", shown_args(&args));
        self.runs.lock().unwrap().insert(
            key.clone(),
            Run {
                code: None,
                lines: Vec::new(),
                state: RunState::Running,
                stop: Some(stop.clone()),
                pending: false,
                stopper: None,
                adhoc: None,
                since: std::time::SystemTime::now(),
                started: Some(std::time::SystemTime::now()),
                ended: None,
            },
        );
        self.publish_lines(&key, vec![first]);
        self.events.publish(Event::TaskState {
            env: env.clone(),
            name: name.to_string(),
        });

        let board = self.clone();
        runtime.spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let (Some(stdout), Some(stderr)) = (stdout, stderr) else {
                return;
            };
            let mut out = tokio::io::BufReader::new(stdout).lines();
            let mut err = tokio::io::BufReader::new(stderr).lines();
            let (mut out_done, mut err_done) = (false, false);
            // Lines in batches, a tenth of a second or two hundred at a
            // time: the bus reaches the GTK thread, and a build says a
            // great many lines.
            let mut batch: Vec<String> = Vec::new();
            let mut flush = tokio::time::interval(std::time::Duration::from_millis(100));
            // When a stop's Ctrl+C has had its grace and SIGKILL follows.
            let mut killing: Option<tokio::time::Instant> = None;
            while !(out_done && err_done) {
                tokio::select! {
                    line = out.next_line(), if !out_done => match line {
                        Ok(Some(line)) => batch.push(terminal_line(&line)),
                        _ => out_done = true,
                    },
                    line = err.next_line(), if !err_done => match line {
                        Ok(Some(line)) => batch.push(terminal_line(&line)),
                        _ => err_done = true,
                    },
                    _ = flush.tick() => {
                        if !batch.is_empty() {
                            board.publish_lines(&key, std::mem::take(&mut batch));
                        }
                    }
                    // Stopped where it runs: Ctrl+C to the task and all it
                    // started in the container, as a terminal's would be,
                    // and SIGKILL after the grace (`exec::Stopper`). Killing
                    // only the `podman exec` here left the build running
                    // there, holding its lock. The streams close when it
                    // ends, and the loop ends on its own.
                    _ = stop.notified(), if killing.is_none() => {
                        match &stopper {
                            Some(stopper) => {
                                stopper.interrupt();
                                killing = Some(
                                    tokio::time::Instant::now() + crate::exec::Stopper::GRACE,
                                );
                            }
                            None => {
                                let _ = child.start_kill();
                            }
                        }
                        batch.push("— stopped —".to_string());
                    }
                    _ = tokio::time::sleep_until(killing.unwrap_or_else(tokio::time::Instant::now)),
                        if killing.is_some() =>
                    {
                        if let Some(stopper) = &stopper {
                            stopper.kill();
                        }
                        let _ = child.start_kill();
                        killing = None;
                    }
                }
                if batch.len() >= 200 {
                    board.publish_lines(&key, std::mem::take(&mut batch));
                }
            }
            if !batch.is_empty() {
                board.publish_lines(&key, batch);
            }
            let waited = child.wait().await;
            let code = waited.as_ref().ok().and_then(|status| status.code());
            let (state, last) = match waited {
                Ok(status) if status.success() => (RunState::Succeeded, "— done —".to_string()),
                Ok(status) => (RunState::Failed, format!("— failed: {status} —")),
                Err(e) => (RunState::Failed, format!("— could not run: {e} —")),
            };
            if let Some(run) = board.runs.lock().unwrap().get_mut(&key) {
                run.code = code;
                run.state = state;
                run.stop = None;
                run.ended = Some(std::time::SystemTime::now());
            }
            board.publish_lines(&key, vec![last]);
            board.events.publish(Event::TaskState {
                env: key.0.clone(),
                name: key.1.clone(),
            });
        });
        Ok(())
    }

    /// Run `adhoc` as `name`, an agent's run that is no task of the
    /// Taskfile's ([`Adhoc`]), through the environment's `task` wrapper,
    /// which is required: without the channel up the run would end with
    /// the IDE, and the point of it is a row the user can watch whatever
    /// the IDE does. Refused while a run of that name is under way.
    pub fn start_adhoc(
        &self,
        env: &EnvironmentId,
        name: &str,
        adhoc: Adhoc,
        exec: &ExecContext,
        wrapper: &std::path::Path,
    ) -> Result<(), String> {
        if !adhoc_name_ok(name) {
            return Err(format!(
                "`{name}` is not a task id: up to 64 letters, digits, `.`, `_`, and `-`"
            ));
        }
        if !adhoc_description_ok(adhoc.description()) {
            return Err(
                "its description must be one line of up to 120 characters, saying what it does"
                    .to_string(),
            );
        }
        if !exec.has_exec_target() {
            return Err("no container is running to run it in".to_string());
        }
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| "no runtime to run it on (the caller must be in one)".to_string())?;
        if self.state(env, name) == RunState::Running {
            return Err(format!("{name} is already running"));
        }
        let args = adhoc.wrapper_args(name);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let key = (env.clone(), name.to_string());
        self.start_detached(&runtime, key, &args, exec, true, wrapper, Some(adhoc))
    }

    /// Whether the board's run of `name` is an ad hoc one.
    pub fn is_adhoc(&self, env: &EnvironmentId, name: &str) -> bool {
        self.runs
            .lock()
            .unwrap()
            .get(&(env.clone(), name.to_string()))
            .is_some_and(|run| run.adhoc.is_some())
    }

    /// When the last run of `name` started and ended, where the IDE saw
    /// it start.
    pub fn times(&self, env: &EnvironmentId, name: &str) -> Option<RunTimes> {
        self.runs
            .lock()
            .unwrap()
            .get(&(env.clone(), name.to_string()))
            .and_then(Run::times)
    }

    /// Moves the run of `name` back in time — started `started` ago, and
    /// ended `ended` ago if it has — so a probe's shot says how long a run
    /// took rather than a run begun the moment the shot was set up.
    #[doc(hidden)]
    pub fn backdate_for_probe(
        &self,
        env: &EnvironmentId,
        name: &str,
        started: std::time::Duration,
        ended: Option<std::time::Duration>,
    ) {
        let now = std::time::SystemTime::now();
        if let Some(run) = self
            .runs
            .lock()
            .unwrap()
            .get_mut(&(env.clone(), name.to_string()))
        {
            run.started = now.checked_sub(started);
            if run.ended.is_some() {
                run.ended = ended.and_then(|ago| now.checked_sub(ago));
            }
        }
    }

    /// How the agent described the board's ad hoc run of `name`, or `None`
    /// for a task of the Taskfile's.
    pub fn adhoc_description(&self, env: &EnvironmentId, name: &str) -> Option<String> {
        self.runs
            .lock()
            .unwrap()
            .get(&(env.clone(), name.to_string()))
            .and_then(|run| run.adhoc.as_ref())
            .map(|adhoc| adhoc.description().to_string())
    }

    /// What is running in `env` now, by name, with the agent's description
    /// for an ad hoc run: the list `wait` offers an agent that named a task
    /// that is not there. Sorted by name.
    pub fn running(&self, env: &EnvironmentId) -> Vec<(String, Option<String>)> {
        let runs = self.runs.lock().unwrap();
        let mut found: Vec<(String, Option<String>)> = runs
            .iter()
            .filter(|((at, _), run)| at == env && run.state == RunState::Running)
            .map(|((_, name), run)| {
                (
                    name.clone(),
                    run.adhoc.as_ref().map(|a| a.description().to_string()),
                )
            })
            .collect();
        found.sort();
        found
    }

    /// `env`'s ad hoc runs, the newest first.
    pub fn adhoc_runs(&self, env: &EnvironmentId) -> Vec<AdhocRun> {
        let runs = self.runs.lock().unwrap();
        let mut found: Vec<(std::time::SystemTime, AdhocRun)> = runs
            .iter()
            .filter(|((at, _), _)| at == env)
            .filter_map(|((_, name), run)| {
                Some((
                    run.since,
                    AdhocRun {
                        name: name.clone(),
                        adhoc: run.adhoc.clone()?,
                        state: run.state,
                        times: run.times(),
                        last_line: run.last_line(),
                    },
                ))
            })
            .collect();
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        found.into_iter().map(|(_, run)| run).collect()
    }

    /// Take an ad hoc run that has ended off the list: the user's Remove.
    /// A run still going, or a task's, is left as it is. Its journal in
    /// the container is the caller's to remove (the wrapper's
    /// `--taste-forget`), or a reopened IDE is told of it again.
    pub fn forget(&self, env: &EnvironmentId, name: &str) -> bool {
        let key = (env.clone(), name.to_string());
        let removed = {
            let mut runs = self.runs.lock().unwrap();
            let gone = runs
                .get(&key)
                .is_some_and(|run| run.adhoc.is_some() && run.state != RunState::Running);
            if gone {
                runs.remove(&key);
            }
            gone
        };
        if removed {
            self.events.publish(Event::TaskState {
                env: env.clone(),
                name: name.to_string(),
            });
        }
        removed
    }

    /// A run started somewhere other than this board — the user's terminal,
    /// an agent's shell — as the IDE's `task` wrapper in that environment
    /// reports it (`taste_devcontainer::channel`, `Service::Tasks`): shown
    /// as this board shows its own, its row's light and its output tab, so
    /// a run is seen whoever started it (David, 2026-10-11: "I'd still like
    /// to see when it's kicked off by the agent or CLI"). `header` is its
    /// first line. What comes back is how the board's stop reaches it: the
    /// reporter is told, and stops the task where it runs.
    pub fn begin_external(
        &self,
        env: &EnvironmentId,
        name: &str,
        header: String,
        adhoc: Option<Adhoc>,
    ) -> Arc<tokio::sync::Notify> {
        let key = (env.clone(), name.to_string());
        // The board's own run, reported by the wrapper it was started
        // through: the same run, its stop — pressed already, maybe — kept.
        {
            let mut runs = self.runs.lock().unwrap();
            if let Some(run) = runs.get_mut(&key).filter(|run| run.pending) {
                run.pending = false;
                run.stopper = None;
                if let Some(stop) = run.stop.clone() {
                    return stop;
                }
            }
        }
        let stop = Arc::new(tokio::sync::Notify::new());
        self.runs.lock().unwrap().insert(
            key.clone(),
            Run {
                code: None,
                lines: Vec::new(),
                state: RunState::Running,
                stop: Some(stop.clone()),
                pending: false,
                stopper: None,
                adhoc,
                since: std::time::SystemTime::now(),
                started: Some(std::time::SystemTime::now()),
                ended: None,
            },
        );
        self.publish_lines(&key, vec![header]);
        self.events.publish(Event::TaskState {
            env: env.clone(),
            name: name.to_string(),
        });
        stop
    }

    /// Lines an external run printed.
    pub fn external_lines(&self, env: &EnvironmentId, name: &str, lines: &[String]) {
        let key = (env.clone(), name.to_string());
        self.publish_lines(&key, lines.iter().map(|l| terminal_line(l)).collect());
    }

    /// An external run over: `code` its exit status, `None` when the
    /// reporter went without saying.
    pub fn end_external(&self, env: &EnvironmentId, name: &str, code: Option<i32>) {
        let key = (env.clone(), name.to_string());
        let (state, last) = match code {
            Some(0) => (RunState::Succeeded, "— done —".to_string()),
            Some(code) => (RunState::Failed, format!("— failed: exit status {code} —")),
            None => (
                RunState::Failed,
                "— ended without saying how (its terminal, shell, or container went away) —"
                    .to_string(),
            ),
        };
        if let Some(run) = self.runs.lock().unwrap().get_mut(&key) {
            run.code = code;
            run.state = state;
            run.stop = None;
            run.ended = Some(std::time::SystemTime::now());
        }
        self.publish_lines(&key, vec![last]);
        self.events.publish(Event::TaskState {
            env: env.clone(),
            name: name.to_string(),
        });
    }

    /// [`Self::start`] through the environment's `task` wrapper, detached
    /// from the IDE: `podman exec -d`, the wrapper told whose run it is,
    /// and the run waiting for the wrapper's report to take it over.
    #[allow(clippy::too_many_arguments)]
    fn start_detached(
        &self,
        runtime: &tokio::runtime::Handle,
        key: (EnvironmentId, String),
        args: &[&str],
        exec: &ExecContext,
        by_agent: bool,
        wrapper: &std::path::Path,
        adhoc: Option<Adhoc>,
    ) -> Result<(), String> {
        let origin = if by_agent { "agent" } else { "board" };
        let wrapper = wrapper.display().to_string();
        let spec = exec.resolve_detached(
            &wrapper,
            args,
            by_agent,
            &[("TASTE_TASK_ORIGIN".to_string(), origin.to_string())],
        );
        let child = {
            let _in = runtime.enter();
            tokio::process::Command::new(&spec.program)
                .args(&spec.args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| format!("could not run task: {e}"))?
        };
        self.runs.lock().unwrap().insert(
            key.clone(),
            Run {
                code: None,
                lines: Vec::new(),
                state: RunState::Running,
                stop: Some(Arc::new(tokio::sync::Notify::new())),
                pending: true,
                stopper: spec.stopper.clone(),
                adhoc: adhoc.clone(),
                since: std::time::SystemTime::now(),
                started: Some(std::time::SystemTime::now()),
                ended: None,
            },
        );
        let header = match &adhoc {
            Some(adhoc) => adhoc.header(),
            None => format!("$ task {}", shown_args(args)),
        };
        self.publish_lines(&key, vec![header]);
        self.events.publish(Event::TaskState {
            env: key.0.clone(),
            name: key.1.clone(),
        });
        // `podman exec -d` returns once the run has started; one that could
        // not start says so here, and the run ends with what it said.
        let board = self.clone();
        runtime.spawn(async move {
            let Ok(out) = child.wait_with_output().await else {
                return;
            };
            if out.status.success() {
                tokio::time::sleep(REPORT_GRACE).await;
                board.give_up_unreported(&key);
                return;
            }
            let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let still_pending = board
                .runs
                .lock()
                .unwrap()
                .get(&key)
                .is_some_and(|run| run.pending);
            if still_pending {
                board.end_external(&key.0, &key.1, Some(out.status.code().unwrap_or(1)));
                if !said.is_empty() {
                    board.publish_lines(&key, vec![format!("— could not start: {said} —")]);
                }
            }
        });
        Ok(())
    }

    /// A run started through the wrapper that the wrapper has not reported
    /// by now ([`REPORT_GRACE`]): ended, saying so. `podman exec -d`
    /// succeeds once the wrapper's process starts, so a wrapper that exits
    /// before it reaches the IDE — no Task in the container, a container
    /// that went first — left its row running for good, with nothing
    /// behind it and its play refused as "already running" (2026-10-24).
    /// A wrapper that reports after all is shown running again, as any run
    /// it reports is ([`Self::begin_external`]).
    fn give_up_unreported(&self, key: &(EnvironmentId, String)) {
        let gave_up = match self.runs.lock().unwrap().get_mut(key) {
            Some(run) if run.pending => {
                run.pending = false;
                run.stopper = None;
                run.stop = None;
                run.state = RunState::Failed;
                run.ended = Some(std::time::SystemTime::now());
                true
            }
            _ => false,
        };
        if gave_up {
            self.events.publish(Event::TaskState {
                env: key.0.clone(),
                name: key.1.clone(),
            });
            self.publish_lines(
                key,
                vec![format!(
                    "— its wrapper in the container did not report it within {} seconds: it \
                     did not start, or could not reach the IDE —",
                    REPORT_GRACE.as_secs()
                )],
            );
        }
    }

    /// A run that ended while no IDE was listening, as the wrapper's journal
    /// in its container kept it: shown as its last run, unless the board
    /// already has a run of that task — anything the board knows is newer.
    /// `cut` is a run whose journal has no end, its wrapper gone: the
    /// container stopped under it.
    #[allow(clippy::too_many_arguments)]
    pub fn record_ended(
        &self,
        env: &EnvironmentId,
        name: &str,
        header: String,
        lines: &[String],
        code: Option<i32>,
        cut: bool,
        adhoc: Option<Adhoc>,
    ) {
        let key = (env.clone(), name.to_string());
        let (state, last) = match code {
            _ if cut => (
                RunState::Failed,
                "— cut off: its container stopped while it ran —".to_string(),
            ),
            Some(0) => (RunState::Succeeded, "— done —".to_string()),
            Some(code) => (RunState::Failed, format!("— failed: exit status {code} —")),
            None => (RunState::Failed, "— ended by a signal —".to_string()),
        };
        {
            let mut runs = self.runs.lock().unwrap();
            if runs.contains_key(&key) {
                return;
            }
            runs.insert(
                key.clone(),
                Run {
                    code: if cut { None } else { code },
                    lines: Vec::new(),
                    state,
                    stop: None,
                    pending: false,
                    stopper: None,
                    adhoc,
                    since: std::time::SystemTime::now(),
                    started: None,
                    ended: None,
                },
            );
        }
        let mut all = vec![header];
        all.extend(lines.iter().map(|line| terminal_line(line)));
        all.push(last);
        self.publish_lines(&key, all);
        self.events.publish(Event::TaskState {
            env: env.clone(),
            name: name.to_string(),
        });
    }

    fn publish_lines(&self, key: &(EnvironmentId, String), lines: Vec<String>) {
        if let Some(run) = self.runs.lock().unwrap().get_mut(key) {
            run.lines.extend(lines.iter().cloned());
            if run.lines.len() > KEPT_LINES {
                let over = run.lines.len() - KEPT_LINES;
                run.lines.drain(..over);
            }
        }
        self.events.publish(Event::TaskOutput {
            env: key.0.clone(),
            name: key.1.clone(),
            lines,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row says how long a run has gone, and how long one took.
    #[test]
    fn a_runs_words_say_how_long() {
        use std::time::{Duration, SystemTime};
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let times = |ended: Option<u64>| {
            Some(RunTimes {
                started: start,
                ended: ended.map(|s| start + Duration::from_secs(s)),
            })
        };
        let now = start + Duration::from_secs(12 * 60 + 5);
        assert_eq!(
            run_words(RunState::Running, times(None), now),
            "running 12 min"
        );
        assert_eq!(
            run_words(RunState::Failed, times(Some(3 * 60 + 59)), now),
            "failure @ 3 min"
        );
        assert_eq!(
            run_words(RunState::Succeeded, times(Some(3900)), now),
            "success @ 1 hr 5 min"
        );
        assert_eq!(run_words(RunState::Succeeded, None, now), "succeeded");
        assert_eq!(run_words(RunState::Idle, None, now), "");
        assert_eq!(short_duration(Duration::from_secs(40)), "40 s");
        assert_eq!(short_duration(Duration::from_secs(7200)), "2 hr");
        assert_eq!(
            short_duration(Duration::from_secs(2 * 86_400 + 4 * 3600)),
            "2 d 4 hr"
        );
    }

    /// A command of several lines is one line on its row, its blank lines
    /// and indents gone.
    #[test]
    fn a_commands_summary_is_one_line() {
        let run = Adhoc::Command {
            command: "cd /workspaces/zanjero\n  export A=1\n\necho \"== conformance\"\n".into(),
            description: "Conformance".into(),
        };
        assert_eq!(
            run.summary(),
            "cd /workspaces/zanjero ⏎ export A=1 ⏎ echo \"== conformance\""
        );
        let one = Adhoc::Command {
            command: "cargo build".into(),
            description: "Build".into(),
        };
        assert_eq!(one.summary(), "cargo build");
    }

    /// The devcontainer image carries the Task the IDE brings, which is
    /// the one `taste-taskfile`'s reader is checked against: a bump here
    /// is a bump there.
    #[test]
    fn the_image_carries_the_ides_task() {
        let containerfile = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.devcontainer/Containerfile"),
        )
        .unwrap();
        assert!(
            containerfile.contains(&format!("ARG TASK_VERSION={IDE_TASK_VERSION}\n")),
            "the Containerfile's TASK_VERSION is not {IDE_TASK_VERSION}"
        );
        for sum in [IDE_TASK_SHA256_AMD64, IDE_TASK_SHA256_ARM64] {
            assert!(
                containerfile.contains(sum),
                "the Containerfile does not check {sum}"
            );
        }
    }

    /// A run its wrapper never reports ends instead of standing running,
    /// one the wrapper did report is left alone, and a report that comes
    /// late shows the run running again.
    #[test]
    fn a_run_its_wrapper_never_reports_ends() {
        let board = TaskBoard::new(EventBus::new());
        let env = EnvironmentId::primary();
        let pending = |name: &str| {
            board.runs.lock().unwrap().insert(
                (env.clone(), name.to_string()),
                Run {
                    code: None,
                    lines: vec![format!("$ task {name}")],
                    state: RunState::Running,
                    stop: Some(Arc::new(tokio::sync::Notify::new())),
                    pending: true,
                    stopper: None,
                    adhoc: None,
                    since: std::time::SystemTime::now(),
                    started: Some(std::time::SystemTime::now()),
                    ended: None,
                },
            );
        };
        pending("dev");
        pending("vite");
        board.begin_external(&env, "vite", "$ task vite".into(), None);

        for name in ["dev", "vite"] {
            board.give_up_unreported(&(env.clone(), name.to_string()));
        }
        assert_eq!(board.state(&env, "dev"), RunState::Failed);
        assert!(
            board
                .lines(&env, "dev")
                .last()
                .unwrap()
                .contains("did not report it"),
            "{:?}",
            board.lines(&env, "dev")
        );
        assert_eq!(board.state(&env, "vite"), RunState::Running);

        board.begin_external(&env, "dev", "$ task dev (late)".into(), None);
        assert_eq!(board.state(&env, "dev"), RunState::Running);
    }

    /// A terminal's `task` resolves as the GUI's runs do: the image's
    /// `task`, then its `go-task`, then the IDE's pinned one — and the
    /// terminal is still the interactive bash it was.
    #[test]
    fn a_terminal_resolves_task_as_the_gui_does() {
        let prelude = terminal_prelude(Path::new("/tmp/taste-ide-primary/bin"));
        let wrapper = prelude.find("/tmp/taste-ide-primary/bin/task").unwrap();
        let own = prelude.find("command -v task").unwrap();
        assert!(wrapper < own, "the IDE's wrapper first: {prelude}");
        let go = prelude.find("command -v go-task").unwrap();
        let ide = prelude
            .find(&format!("{IDE_TASK_DIR}/task-v{IDE_TASK_VERSION}-linux-"))
            .unwrap();
        assert!(own < go && go < ide, "{prelude}");
        assert!(prelude.contains("PATH=\"$PATH:$d\""), "the IDE's goes last");
        assert!(prelude.trim_end().ends_with("exec /bin/bash"));
    }

    #[test]
    fn terminal_lines_lose_their_returns_and_keep_what_a_redraw_left() {
        assert_eq!(terminal_line("   Compiling foo\r"), "   Compiling foo");
        assert_eq!(terminal_line(" 10%\r 50%\r100%\r"), "100%");
        assert_eq!(terminal_line("plain"), "plain");
        assert_eq!(terminal_line("\r"), "");
    }

    #[test]
    fn a_plain_line_has_no_escapes() {
        assert_eq!(
            plain_line("\u{1b}[1;32m   Compiling\u{1b}[0m foo v0.1"),
            "   Compiling foo v0.1"
        );
        assert_eq!(
            plain_line("\u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{7}"),
            "link"
        );
        assert_eq!(plain_line("no escapes"), "no escapes");
    }

    /// The line itself, run: an image with only Fedora's `go-task` runs
    /// it with the arguments intact, and one with neither exits 127.
    #[test]
    fn task_runs_under_either_name_and_127_names_neither() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let run = |path: &std::path::Path| {
            let (program, argv) = task_command(&["--list-all", "a b"]);
            assert_eq!(program, "sh");
            std::process::Command::new("/bin/sh")
                .args(&argv)
                .env("PATH", path)
                .output()
                .unwrap()
        };
        let neither = run(dir.path());
        assert_eq!(neither.status.code(), Some(127));
        let go_task = dir.path().join("go-task");
        std::fs::write(&go_task, "#!/bin/sh\nprintf '%s|' \"$@\"\n").unwrap();
        std::fs::set_permissions(&go_task, std::fs::Permissions::from_mode(0o755)).unwrap();
        let found = run(dir.path());
        assert!(found.status.success(), "{found:?}");
        assert_eq!(String::from_utf8_lossy(&found.stdout), "--list-all|a b|");
    }

    /// The IDE's Task is looked for where it is mounted, at the pinned
    /// version, and only after the image's own under either name.
    #[test]
    fn the_ides_task_is_the_last_one_looked_for() {
        let line = locate_task();
        let ide = line
            .find(&format!("{IDE_TASK_DIR}/task-v{IDE_TASK_VERSION}-linux-"))
            .expect(&line);
        assert!(line.find("command -v task").unwrap() < ide);
        assert!(line.find("command -v go-task").unwrap() < ide);
        for sum in [IDE_TASK_SHA256_AMD64, IDE_TASK_SHA256_ARM64] {
            assert_eq!(sum.len(), 64);
            assert!(sum.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn namespaced_tasks_sit_under_their_namespace() {
        let names: Vec<String> = ["build", "dev:init", "dev:serve", "dev", "db:migrate:up"]
            .map(str::to_string)
            .to_vec();
        let outlined = outline(&names);
        let lines: Vec<(usize, &str, Option<usize>)> = outlined
            .iter()
            .map(|e| (e.depth, e.label.as_str(), e.task))
            .collect();
        assert_eq!(
            lines,
            [
                (0, "build", Some(0)),
                (0, "dev", Some(3)),
                (1, "init", Some(1)),
                (1, "serve", Some(2)),
                (0, "db", None),
                (1, "migrate", None),
                (2, "up", Some(4)),
            ]
        );
    }

    #[test]
    fn tasks_own_list_is_read_from_its_json() {
        let json = br#"{"tasks":[{"name":"build","desc":"Build it","summary":"","up_to_date":false},{"name":"docs:serve","desc":""}],"location":"/w/Taskfile.yml"}"#;
        let tasks = parse_list_json(json).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[1].name, "docs:serve");
        assert_eq!(parse_list_json(b"not json"), None);
    }

    #[test]
    fn a_tasks_place_is_read_from_its_json() {
        let json = br#"{"tasks":[{"name":"rs:fmt","desc":"","location":{"line":3,"column":3,"taskfile":"/w/sub/Rust.yml"}}]}"#;
        let tasks = parse_list_json(json).unwrap();
        assert_eq!(
            tasks[0].location,
            Some(TaskLocation {
                taskfile: "/w/sub/Rust.yml".into(),
                line: 3,
                column: 3
            })
        );
        assert_eq!(tasks[0].requires, None);
    }

    /// A task offered on a file's menu or a folder's is given the path in
    /// the variable that names that kind, or the one that names either.
    #[test]
    fn a_path_goes_in_the_variable_that_takes_it() {
        let task = |vars: &[&str]| TaskInfo {
            requires: Some(
                vars.iter()
                    .map(|name| Required {
                        name: name.to_string(),
                        allowed: Allowed::Any,
                    })
                    .collect(),
            ),
            ..TaskInfo::named("t", "")
        };
        let var = |vars: &[&str], name: &str, is_dir: bool| task(vars).path_var(name, is_dir);
        assert_eq!(var(&["FILE"], "a.py", false).as_deref(), Some(FILE_VAR));
        assert_eq!(var(&["FILE"], "src", true), None);
        assert_eq!(var(&["DIR"], "src", true).as_deref(), Some(DIR_VAR));
        assert_eq!(
            var(&["FILE_OR_DIR"], "a.py", false).as_deref(),
            Some(FILE_OR_DIR_VAR)
        );
        assert_eq!(
            var(&["FILE_OR_DIR"], "src", true).as_deref(),
            Some(FILE_OR_DIR_VAR)
        );
        // Both: the one that names the kind.
        assert_eq!(
            var(&["FILE_OR_DIR", "FILE"], "a.py", false).as_deref(),
            Some(FILE_VAR)
        );
        assert_eq!(TaskInfo::named("t", "").path_var("a.py", false), None);
        assert!(is_path_var("FILE_OR_DIR") && !is_path_var("PATH"));
    }

    /// A `FILE_<EXT>` task is offered only on a file with that extension,
    /// whatever its case, and never on a folder.
    #[test]
    fn a_file_ext_variable_is_offered_on_its_extension_alone() {
        let task = |vars: &[&str]| TaskInfo {
            requires: Some(
                vars.iter()
                    .map(|name| Required {
                        name: name.to_string(),
                        allowed: Allowed::Any,
                    })
                    .collect(),
            ),
            ..TaskInfo::named("t", "")
        };
        let rs = task(&["FILE_RS"]);
        assert_eq!(rs.path_var("main.rs", false).as_deref(), Some("FILE_RS"));
        assert_eq!(rs.path_var("MAIN.RS", false).as_deref(), Some("FILE_RS"));
        assert_eq!(rs.path_var("main.py", false), None);
        assert_eq!(rs.path_var("rs", false), None);
        assert_eq!(rs.path_var(".rs", false), None);
        assert_eq!(rs.path_var("src.rs", true), None);
        let both = task(&["FILE_GZ", "FILE_TAR_GZ"]);
        assert_eq!(
            both.path_var("a.tar.gz", false).as_deref(),
            Some("FILE_TAR_GZ")
        );
        assert_eq!(both.path_var("a.gz", false).as_deref(), Some("FILE_GZ"));
        // A typed variable first, then plain FILE.
        let mixed = task(&["FILE", "FILE_RS"]);
        assert_eq!(mixed.path_var("a.rs", false).as_deref(), Some("FILE_RS"));
        assert_eq!(mixed.path_var("a.py", false).as_deref(), Some("FILE"));
        assert_eq!(file_ext("FILE_TAR_GZ").as_deref(), Some(".tar.gz"));
        assert_eq!(file_ext("FILE_OR_DIR"), None);
        assert_eq!(file_ext("FILE_"), None);
        assert_eq!(file_ext("FILE__RS"), None);
        assert_eq!(file_ext("FILE"), None);
        assert!(is_path_var("FILE_RS"));
    }

    /// Variables go on the command line as `NAME=value`, a name Task takes
    /// and a value shown quoted where a shell would need it.
    #[test]
    fn a_runs_variables_are_its_arguments() {
        assert!(is_var_name("FILE") && is_var_name("_x1"));
        assert!(!is_var_name("1X") && !is_var_name("A-B") && !is_var_name(""));
        assert_eq!(
            shown_args(&["fmt", "FILE=/w/src/a.rs"]),
            "fmt FILE=/w/src/a.rs"
        );
        assert_eq!(
            shown_args(&["fmt", "FILE=/w/it's here.rs"]),
            r#"fmt 'FILE=/w/it'\''s here.rs'"#
        );
        let board = TaskBoard::new(EventBus::new());
        let refused = board.start_with(
            &EnvironmentId::primary(),
            "fmt",
            &[("A B".into(), "x".into())],
            &ExecContext::for_tests(true),
            false,
            None,
        );
        assert!(refused.is_err());
    }

    /// An ad hoc run is reported as itself, listed newest first, and
    /// taken off the list only once it has ended; a task's run is never
    /// taken off by it.
    #[test]
    fn an_adhoc_run_is_listed_and_removed_once_ended() {
        let board = TaskBoard::new(EventBus::new());
        let env = EnvironmentId::primary();
        let build = Adhoc::Command {
            command: "cargo build".into(),
            description: "Build the workspace".into(),
        };
        let deploy = Adhoc::Watch {
            output: "tail -f deploy.log".into(),
            wait: Some("tail --pid=7 -f /dev/null".into()),
            description: "Watch the deploy".into(),
            until: None,
            failed_if: None,
        };
        board.begin_external(&env, "build", build.header(), Some(build.clone()));
        std::thread::sleep(std::time::Duration::from_millis(5));
        board.begin_external(&env, "deploy", deploy.header(), Some(deploy.clone()));
        board.begin_external(&env, "lint", "$ task lint".into(), None);
        let runs = board.adhoc_runs(&env);
        let names: Vec<&str> = runs.iter().map(|run| run.name.as_str()).collect();
        assert_eq!(names, ["deploy", "build"]);
        assert_eq!(runs[0].adhoc, deploy);
        assert!(board.is_adhoc(&env, "build") && !board.is_adhoc(&env, "lint"));
        assert_eq!(board.lines(&env, "build")[0], "$ cargo build");

        assert!(!board.forget(&env, "build"), "a running one stays");
        assert_eq!(board.exit_code(&env, "build"), None, "running: no code yet");
        board.end_external(&env, "build", Some(0));
        board.end_external(&env, "lint", Some(2));
        assert_eq!(board.exit_code(&env, "build"), Some(0));
        assert_eq!(board.exit_code(&env, "lint"), Some(2), "the run's own code");
        assert!(!board.forget(&env, "lint"), "a task's run is not ad hoc");
        assert!(board.forget(&env, "build"));
        assert_eq!(board.state(&env, "build"), RunState::Idle);
        assert_eq!(board.adhoc_runs(&env).len(), 1);

        // One that ended while no IDE listened comes back ad hoc too.
        board.record_ended(
            &env,
            "build",
            build.header(),
            &[],
            Some(1),
            false,
            Some(build),
        );
        assert_eq!(board.adhoc_runs(&env).len(), 2);
        assert_eq!(board.exit_code(&env, "build"), Some(1));
    }

    /// A row's words are what the run last said: plain, trimmed, never its
    /// own header, and nothing while it has said nothing.
    #[test]
    fn an_adhoc_runs_last_line_is_what_it_last_said() {
        let board = TaskBoard::new(EventBus::new());
        let env = EnvironmentId::primary();
        let build = Adhoc::Command {
            command: "cargo build".into(),
            description: "Build".into(),
        };
        board.begin_external(&env, "build", build.header(), Some(build));
        assert_eq!(board.last_line(&env, "build"), None, "only its header");
        board.external_lines(
            &env,
            "build",
            &[
                "\u{1b}[1;32m   Compiling\u{1b}[0m foo v0.1  ".into(),
                "   ".into(),
                "".into(),
            ],
        );
        assert_eq!(
            board.last_line(&env, "build").as_deref(),
            Some("Compiling foo v0.1"),
            "blank lines and escapes are not what it said"
        );
        assert_eq!(
            board.adhoc_runs(&env)[0].last_line.as_deref(),
            Some("Compiling foo v0.1")
        );
        board.end_external(&env, "build", Some(0));
        assert_eq!(
            board.last_line(&env, "build").as_deref(),
            Some("Compiling foo v0.1"),
            "the board's \"— done —\" is the caption's to say"
        );
        assert_eq!(board.last_line(&env, "nothing"), None);
    }

    /// The wrapper's report and the tools' names, as the two sides read them.
    #[test]
    fn an_adhoc_run_reads_back_from_its_report() {
        let command = Adhoc::Command {
            command: "make -j8".into(),
            description: "Build".into(),
        };
        let watch = Adhoc::Watch {
            output: "journalctl -fu x".into(),
            wait: Some("sleep 1".into()),
            description: "Watch x".into(),
            until: None,
            failed_if: None,
        };
        let follow = Adhoc::Watch {
            output: "tail -f --pid=9 x.log".into(),
            wait: None,
            description: "Follow x".into(),
            until: None,
            failed_if: None,
        };
        assert_eq!(
            Adhoc::from_report(
                &serde_json::json!({ "command": "make -j8", "description": "Build" })
            ),
            Some(command.clone())
        );
        assert_eq!(
            Adhoc::from_report(&serde_json::json!({
                "output": "journalctl -fu x", "wait": "sleep 1", "description": "Watch x"
            })),
            Some(watch.clone())
        );
        assert_eq!(
            Adhoc::from_report(&serde_json::json!({
                "output": "tail -f --pid=9 x.log", "description": "Follow x"
            })),
            Some(follow.clone())
        );
        assert_eq!(Adhoc::from_report(&serde_json::Value::Null), None);
        assert_eq!(
            command.wrapper_args("b")[..3],
            ["--taste-run", "b", "Build"]
        );
        assert_eq!(watch.wrapper_args("w").len(), 5);
        assert_eq!(follow.wrapper_args("w").len(), 4);
        // Rules ride as flags ahead of the id, whether or not a WAIT follows.
        let polled = Adhoc::Watch {
            output: "while sleep 5; do curl -fsS localhost:3000/jobs/42; done".into(),
            wait: None,
            description: "Job 42".into(),
            until: Some("\"state\":\"done\"".into()),
            failed_if: Some("^failed".into()),
        };
        let args = polled.wrapper_args("j");
        assert_eq!(
            args[..4],
            [
                "--taste-watch",
                "--until=\"state\":\"done\"",
                "--failed-if=^failed",
                "j"
            ]
        );
        assert_eq!(args.len(), 6);
        assert_eq!(
            Adhoc::from_report(&serde_json::json!({
                "output": "while sleep 5; do curl -fsS localhost:3000/jobs/42; done",
                "description": "Job 42",
                "until": "\"state\":\"done\"",
                "failed_if": "^failed",
            })),
            Some(polled.clone())
        );
        assert!(polled.header().contains("until /\"state\":\"done\"/"));
        assert!(polled.header().contains("failed if /^failed/"));
        assert!(!follow.header().contains("until /"));
        assert!(adhoc_description_ok("Run the test suite"));
        assert!(!adhoc_description_ok("  ") && !adhoc_description_ok("two\nlines"));
        for good in ["build", "e2e-tests", "v1.2_rc"] {
            assert!(adhoc_name_ok(good), "{good}");
        }
        for bad in ["", "-x", ".x", "a b", "dev:init", "a/b", &"x".repeat(65)] {
            assert!(!adhoc_name_ok(bad), "{bad}");
        }
    }
}
