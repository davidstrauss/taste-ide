//! taste-ide: opinionated AI-supported IDE.
//!
//! One binary, two modes:
//! - default: the libadwaita application
//! - `--mcp-bridge <socket>`: stdio↔socket bridge, registered as an MCP
//!   stdio server in every agent session so agents can reach the IDE.

// Hook types in this crate are spelled out where they are stored, so the
// reader sees the shape without chasing an alias; clippy would rather
// have the alias. The judgement is ours.
#![allow(clippy::type_complexity)]

mod agent_fetch;
mod ansi;
mod archive_view;
mod askpass;
mod author_bar;
mod backlog;
mod chat;
mod chat_column;
mod chatdoc;
mod chats;
mod closing;
mod cloud_form;
mod command_completion;
mod compose;
mod composer;
mod console;
mod controller;
mod coordinator;
mod copy;
mod devcontainer_ui;
mod doc_select;
mod doc_source;
mod doc_text;
mod editor;
mod elicit;
mod environments;
mod file_drag;
mod file_icons;
mod filetree;
mod fleet;
mod gadget;
mod gauge;
mod gitstream;
mod glycin;
#[cfg(test)]
mod gtk_test;
mod holdbutton;
mod hover;
mod html_view;
mod inset;
mod intervention;
mod kernel;
mod kernels;
mod languages;
mod lock_order;
mod logview;
#[allow(dead_code)] // kept for the style_ranges perf harness
mod markdown;
mod markdown_view;
mod mdx;
mod merged_bar;
mod mermaid;
mod notebook;
mod notify;
mod orchestration;
mod palette;
mod passkey_menu;
mod port_problems;
mod portview;
mod power;
mod presentation;
mod preview_map;
mod rest;
mod results;
mod reveal;
mod runtime;
mod search;
mod semantic;
mod sparkline;
mod spinner;
mod ssh_agent;
mod stall;
mod startup;
mod steady;
mod stripes;
mod submodule_bar;
mod submodule_diff;
mod sync_arrow;
mod sync_card;
mod sync_mark;
mod syncstatus;
mod tabfamily;
mod table;
mod taskfile;
mod tasks;
mod textline;
mod tree_drop;
mod ui_probe;
mod viewer;
mod viewport_matches;
mod voice;
mod widgets;
mod window;

use adw::prelude::*;
use gtk::glib;

/// GNOME convention: development builds run under a .Devel identity with
/// a badged icon, so the shell can tell the IDE-under-test apart from the
/// IDE doing the developing.
pub const APP_ID: &str = if cfg!(debug_assertions) {
    "net.davidstrauss.Taste.Devel"
} else {
    "net.davidstrauss.Taste"
};

/// The host URL-opener channel (dir + token), captured at startup and
/// stripped from the environment so no child — agents included — can
/// drive the host browser without the app's confirm flows.
static HOST_OPEN: std::sync::OnceLock<Option<(std::path::PathBuf, String)>> =
    std::sync::OnceLock::new();

pub(crate) fn host_open_channel() -> Option<(std::path::PathBuf, String)> {
    HOST_OPEN.get().cloned().flatten()
}

/// Once a minute, how many file descriptors this process holds; past
/// half a thousand, what kinds, in the app log. Twice on 2026-10-09 the
/// IDE ran out ("Too many open files", the GPU unable to allocate) and
/// froze, and by the time anyone looked the process was gone; this is
/// what the next time leaves behind to read. Off the main thread, and a
/// directory listing a minute.
fn watch_descriptors() {
    std::thread::Builder::new()
        .name("fd-watch".into())
        .spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
            let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
                return;
            };
            let targets: Vec<String> = entries
                .flatten()
                .filter_map(|entry| std::fs::read_link(entry.path()).ok())
                .map(|target| target.to_string_lossy().into_owned())
                .collect();
            if targets.len() < 512 {
                continue;
            }
            let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
            for target in &targets {
                // `pipe:[123]` and `socket:[456]` by kind; a file by its
                // directory, which says whose it is.
                let kind = match target.split_once(":[") {
                    Some((kind, _)) => kind.to_string(),
                    None => std::path::Path::new(target)
                        .parent()
                        .map(|dir| dir.display().to_string())
                        .unwrap_or_else(|| target.clone()),
                };
                *kinds.entry(kind).or_default() += 1;
            }
            let mut kinds: Vec<_> = kinds.into_iter().collect();
            kinds.sort_by_key(|kind| std::cmp::Reverse(kind.1));
            let top: Vec<String> = kinds
                .iter()
                .take(8)
                .map(|(kind, count)| format!("{count} {kind}"))
                .collect();
            tracing::warn!(
                "this process holds {} file descriptors: {}",
                targets.len(),
                top.join(", ")
            );
        })
        .ok();
}

fn main() -> glib::ExitCode {
    let channel = match (
        std::env::var("TASTE_HOST_OPEN_DIR"),
        std::env::var("TASTE_HOST_OPEN_TOKEN"),
    ) {
        (Ok(dir), Ok(token)) => Some((std::path::PathBuf::from(dir), token)),
        _ => None,
    };
    let _ = HOST_OPEN.set(channel);
    std::env::remove_var("TASTE_HOST_OPEN_DIR");
    std::env::remove_var("TASTE_HOST_OPEN_TOKEN");

    // Self-hosting: nothing in here may hold a handle to a container
    // runtime. A runtime socket reachable from inside the IDE's container
    // is host root by another name — `run -v /:/host` needs no exploit —
    // and every child (the agent, terminals, the repo's own build and
    // tests) would inherit it. The bootstrap forwards no socket; stripping
    // the handles as well means a stray one in the launch environment
    // cannot quietly re-open that door. Outside a container these are the
    // user's own settings and are left alone.
    if std::path::Path::new("/run/.containerenv").exists()
        || std::path::Path::new("/.dockerenv").exists()
    {
        for handle in ["CONTAINER_HOST", "DOCKER_HOST", "CONTAINER_CONNECTION"] {
            std::env::remove_var(handle);
        }
    }

    let args: Vec<String> = std::env::args().collect();
    // Git's and ssh's askpass, for a Pull or Push the user pressed: the
    // prompt is the rest of the line, the answer goes to stdout
    // (`askpass.rs`). Before everything else, since it is not the IDE.
    if args.len() >= 2 && args[1] == "--askpass" {
        return askpass::run(&args[2..].join(" "));
    }
    if args.len() == 3 && args[1] == "--mcp-bridge" {
        let socket = std::path::PathBuf::from(&args[2]);
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        return match rt.block_on(taste_mcp_bridge(&socket)) {
            Ok(()) => glib::ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("mcp bridge failed: {e:#}");
                glib::ExitCode::FAILURE
            }
        };
    }

    // Logs go two places: stderr for the developer at a terminal, and the
    // taste_core::app_log ring buffer the MCP server serves as ide_app_log
    // — the agent's answer to "did GTK complain about what I just did".
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "taste=info,warn".into());
        tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .with(AppLogLayer)
            .init();
    }
    // The keeper: this binary as `taste-keep <folder>` (its Flatpak
    // command) or `taste-ide --keep <folder>`, serving the folder's agents
    // while no window is open (`taste_serve::keeper`). No GTK, and its log
    // is the journal's, through stderr.
    let keeper = std::path::Path::new(args.first().map(String::as_str).unwrap_or_default())
        .file_name()
        .is_some_and(|name| name == "taste-keep");
    if let Some(root) = match () {
        () if keeper => args.get(1),
        () if args.get(1).map(String::as_str) == Some("--keep") => args.get(2),
        () => None,
    } {
        let root = std::path::PathBuf::from(root);
        let root = root.canonicalize().unwrap_or(root);
        return glib::ExitCode::from(taste_serve::keeper::main(root) as u8);
    }
    // ...and a third, on disk, for the questions asked after the window
    // has closed. Not from a probe, which leaves no footprint.
    if std::env::var("TASTE_PROBE_CHECK").is_err() {
        keep_app_log_on_disk();
    }
    // A panic goes to the log too, with where it happened. GLib catches a
    // panic in a future spawned on the main loop and keeps it for a join
    // handle nobody holds, so the default hook's line on a terminal was
    // its only trace: a chat pane's event loop died that way on a tool
    // result with a NUL in it, and the pane sat on "streaming" while the
    // agent's answers went nowhere (2026-10-11).
    {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            tracing::error!(
                "panic: {info}\n{}",
                std::backtrace::Backtrace::force_capture()
            );
            default(info);
        }));
    }
    // A lock taken out of order is logged here, not a panic (`lock_order`).
    lock_order::report_cycles();
    // GLib's structured log (GTK CSS parse errors, missing icons,
    // unparented-widget warnings) is mirrored the same way, then handed to
    // the default writer so stderr behaves exactly as before.
    glib::log_set_writer_func(|level, fields| {
        use glib::LogLevel;
        if matches!(
            level,
            LogLevel::Error | LogLevel::Critical | LogLevel::Warning | LogLevel::Message
        ) {
            let field = |key: &str| {
                fields
                    .iter()
                    .find(|f| f.key() == key)
                    .and_then(|f| f.value_str())
            };
            taste_core::app_log::push(
                &format!("{level:?}").to_uppercase(),
                field("GLIB_DOMAIN").unwrap_or("GLib"),
                field("MESSAGE").unwrap_or_default(),
            );
            // ...and `TASTE_LOG_BACKTRACE=1` says WHERE. A GTK assertion
            // names a function in GDK and nothing about the widget that got
            // there — `gdk_popup_present: assertion 'width > 0' failed` is
            // true of every popup, tooltip and popover in the window at
            // once — and there is no gdb in the devcontainer. The Rust
            // unwinder walks the C frames too, so this is how i-0023 was
            // pinned on the slash-command completion rather than guessed at.
            if std::env::var_os("TASTE_LOG_BACKTRACE").is_some() {
                eprintln!(
                    "--- {} ---\n{}",
                    field("MESSAGE").unwrap_or_default(),
                    std::backtrace::Backtrace::force_capture()
                );
            }
            // GTK's "without a current allocation" names a widget by type
            // and address — "GtkGizmo 0x55c1dac91e40", which is a part of
            // every scrollbar, level bar, and progress bar in the window —
            // and a backtrace through the frame clock names nobody either.
            // Where it SITS does: its ancestry, to the window, logged right
            // under the warning.
            if let Some(place) = field("MESSAGE").and_then(unallocated_widget_place) {
                let line = format!("  that widget is {place}");
                eprintln!("{line}");
                taste_core::app_log::push("WARNING", "Gtk", &line);
            }
        }
        glib::log_writer_default(level, fields)
    });

    // The workspace folder comes from the command line (GNOME Files' "Open
    // With", `taste-ide <dir>`). With no argument, a launch from a shell
    // takes the shell's working directory — `cd project && taste-ide`, as
    // every editor with a CLI reads it (David, 2026-09-16: "it should use
    // its working directory (assuming launched from CLI) as the project
    // folder path") — and a launch from the desktop, which has no terminal
    // and a working directory nobody chose, gets the folder chooser
    // (whose Recent list is the desktop's own).
    // `--choose-folder` (`open_new_window`) asks, whatever the terminal.
    let choose = args.get(1).is_some_and(|arg| arg == CHOOSE_FOLDER);
    let root_arg: Option<std::path::PathBuf> = args
        .get(1)
        .filter(|_| !choose)
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir())
        .and_then(|p| p.canonicalize().ok())
        .or_else(|| (!choose).then(project_from_cwd).flatten());

    watch_descriptors();

    // NON_UNIQUE: each `taste-ide <folder>` is its own process/window —
    // otherwise a second workspace would just re-activate the first.
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| {
        // Once per process, on the main thread: what a stall was doing goes
        // in the log (`stall`).
        static WATCHING: std::sync::Once = std::sync::Once::new();
        WATCHING.call_once(stall::start);
        // Icon: installed into hicolor normally; in-repo data/ covers dev
        // runs — found beside the BINARY, not under the working directory,
        // since a dev run opens whatever project the shell is in and the
        // icons went missing the first time that was not this checkout
        // (David, 2026-09-16: "these icons might break when taste's
        // working directory isn't its own").
        if let Some(display) = gtk::gdk::Display::default() {
            for dev_icons in dev_icon_dirs() {
                gtk::IconTheme::for_display(&display).add_search_path(&dev_icons);
            }
        }
        gtk::Window::set_default_icon_name(APP_ID);
        crate::file_icons::init();
        // Before any editor asks for a language (languages.rs).
        crate::languages::register();
        // Whether the connection is metered, kept current for everything
        // below the app that decides whether to download by choice
        // (`taste_core::network`). The desktop's answer, through the
        // portal inside the Flatpak; read before the first reconcile asks.
        {
            let monitor = gtk::gio::NetworkMonitor::default();
            let say = |metered: bool| {
                if taste_core::network::set_metered(metered) || metered {
                    tracing::info!(
                        "the connection is {}",
                        if metered {
                            "metered: downloads by choice wait"
                        } else {
                            "not metered"
                        }
                    );
                }
            };
            say(monitor.is_network_metered());
            monitor.connect_network_metered_notify(move |monitor| {
                say(monitor.is_network_metered());
            });
            // What it reaches, for the auth proxy's word when the API
            // cannot be reached: a captive portal is the user's to sign in
            // to, and the proxy says so (`taste_core::network::Reach`).
            let reach = |monitor: &gtk::gio::NetworkMonitor| {
                use gtk::gio::NetworkConnectivity as C;
                use taste_core::network::Reach;
                let reach = match monitor.connectivity() {
                    C::Portal => Reach::Portal,
                    C::Limited => Reach::Limited,
                    C::Local => Reach::Local,
                    _ => Reach::Full,
                };
                if taste_core::network::set_reach(reach) {
                    tracing::info!("the network reaches: {reach:?}");
                }
            };
            reach(&monitor);
            monitor.connect_connectivity_notify(reach);
        }
        // Battery or mains, likewise (`power.rs`).
        crate::power::watch();
        // App-level styling: the chat prompt entry (transparent TextView in
        // an entry-shaped container, matching GNOME chat apps).
        // The composer wears the same treatment a selected tab gets, and
        // for the same reason: libadwaita styles `tabbar tab:selected` as a
        // 10% currentColor overlay, which resolves to a lighter grey on a
        // dark background and a darker one on a light background without
        // hard-coding either. Its border stays, transparent, purely to hold
        // the geometry still — :focus-within colours it in, so a border is
        // now a focus signal rather than decoration. Horizontal padding is
        // zero on purpose: the TextView's own margins are the single place
        // the composer's inset is stated.
        if let Some(display) = gtk::gdk::Display::default() {
            let css = gtk::CssProvider::new();
            // ---- One radius scale for the chat column. ----
            //
            // Which step a thing gets follows from WHAT IT IS, not from
            // which widget happened to build it:
            //
            //   · 12px — SURFACES. Anything that is a box holding content:
            //     the composer field, the transcript's bubbles, the
            //     permission card, the pinned prompt. 12px is Adwaita's own
            //     `.card`, which the bubbles already wear, so the composer
            //     joins them instead of arguing with them.
            //   · pill — ACTIONS and CHIPS. Free-standing, one-gesture
            //     objects: +, Stop, Send, a permission card's answers, an
            //     attachment chip. Small and discrete, and a pill is what
            //     says so.
            //   · 6px — NESTED inside a surface: a tool's terminal output,
            //     the command on a permission card. Deliberately smaller,
            //     because a concentric inner corner inside a 12px card with
            //     12px of padding is *not* a fourth opinion about roundness.
            //
            // Peers agree; only nesting changes the step. Anything added to
            // this region picks one of the three rather than a fourth.
            css.load_from_string(
                ".prompt-entry { \
                   background-color: color-mix(in srgb, currentColor 10%, \
                   transparent); \
                   border: 1px solid transparent; border-radius: 12px; \
                   padding: 0; min-height: 44px; }\n\
                 .prompt-entry textview, .prompt-entry textview > text { \
                   background: transparent; }\n\
                 .prompt-entry entry.flat-entry { background: transparent; \
                   border: none; box-shadow: none; outline: none; \
                   min-height: 32px; }\n\
                 /* The platform's focus ring, not a hand-drawn one: \
                    `outline` is what Adwaita draws focus with, so this \
                    tracks the theme's ring width, colour and corner \
                    radius — and follows a high-contrast or custom-accent \
                    setting that a hard-coded border cannot see. Inset by \
                    its own width so the ring lands inside the card \
                    instead of over the widget beside it. */\n\
                 .prompt-entry:focus-within { \
                   outline: 2px solid @accent_color; \
                   outline-offset: -2px; }\n\
                 /* Where a drop on the file tree would land (tree_drop.rs): \
                    the row or the open space under the pointer, in the \
                    accent's wash, as GTK marks it :drop(active). */\n\
                 .file-row:drop(active), .tree-drop:drop(active) { \
                   background-color: color-mix(in srgb, @accent_bg_color 25%, \
                   transparent); border-radius: 6px; }\n\
                 /* The same treatment, at the NESTED step of the scale, \
                    for a composer whose fields sit INSIDE a card rather \
                    than being one: same wash, same platform focus ring, \
                    6px because 12px inside a 12px card is a second \
                    opinion about roundness. Two inputs asking for two \
                    halves of one thing are peers, and peers agree — the \
                    backlog composer's title read as the theme's entry \
                    while its body read as a slab, which is two widgets \
                    that happen to be adjacent rather than one form. */\n\
                 .composer-field { background-color: color-mix(in srgb, \
                   currentColor 10%, transparent); \
                   border: 1px solid transparent; border-radius: 6px; }\n\
                 .composer-field:focus-within { \
                   outline: 2px solid @accent_color; \
                   outline-offset: -2px; }\n\
                 /* The field is the surface; whatever draws text inside \
                    it brings none of its own. */\n\
                 entry.composer-field { border: none; box-shadow: none; }\n\
                 .composer-field > text, .composer-field textview, \
                 .composer-field textview > text { \
                   background: transparent; }\n\
                 /* 12 at the sides: the console's column. The environment \
                    tab's header and log stand 12 in, and a terminal tab \
                    beside them is the same region — text that jumped four \
                    pixels between two tabs of one strip was a seam. */\n\
                 vte-terminal { padding: 4px 12px; }\n\
                 /* A review tab's comparison line. Quiet enough to be a \
                    label rather than a banner — it states a fact that is \
                    true for as long as the tab exists, and a banner's \
                    weight would claim something happened. */\n\
                 /* An agent's suggested replies (chat.rs): pills in the \
                    conversation's accent, the likeliest one filled. */\n\
                 button.suggested-reply { padding: 4px 12px; \
                   color: @accent_color; }\n\
                 button.suggested-reply.suggested-reply-first { \
                   background-color: alpha(@accent_bg_color, 0.18); }\n\
                 /* A pill at one line, a rounded box when a long reply \
                    wraps to two — a capsule stretched that tall reads as \
                    a blob. */\n\
                 button.suggested-reply.pill-action { border-radius: 15px; }\n\
                 /* A kept request's Allow Now or Answer… (chat/rows.rs): a \
                    small pill in the accent, as a suggested reply is — an \
                    offer on the rail, not a toolbar's button. */\n\
                 button.kept-answer { padding: 2px 12px; min-height: 24px; \
                   font-weight: normal; color: @accent_color; }\n\
                 .review-bar { padding: 4px 10px; background-color: \
                   color-mix(in srgb, currentColor 5%, transparent); }\n\
                 /* A log bar's one action (a failed task's Prompt Agent): \
                    the bar's own height, not a toolbar button's, so the \
                    bar does not grow when it appears. */\n\
                 .review-bar button.log-bar-action { min-height: 20px; \
                   padding: 0 10px; margin: -2px 0; font-size: 0.85em; \
                   border-radius: 9999px; }\n\
                 /* AdwBanner's own surface. Its `--banner-color` is \
                    stated on the `banner` node alone, and this strip is a \
                    box, so the variable named here came to nothing and the \
                    whole declaration with it: the banner had no surface at \
                    all. The value is libadwaita's. */\n\
                 .taste-banner { background-color: \
                   color-mix(in srgb, #7d7d83 30%, \
                   var(--window-bg-color)); }\n\
                 /* The one face that wants a hand rather than a reading — a \
                    security key waiting for its touch — wears the warning \
                    hue at the same strength, so it is seen from across the \
                    room without shouting (David, 2026-09-16, curious about a \
                    yellow colour to get attention). */\n\
                 .taste-banner.attention { background-color: \
                   color-mix(in srgb, var(--warning-bg-color) 30%, \
                   var(--window-bg-color)); }\n\
                 /* GtkSourceMap paints its slider BENEATH the text layer; \
                    this GSV build leaves the map's text background opaque, \
                    which hides the slider entirely (verified by pixel \
                    probe). Transparent text lets it show through. */\n\
                 textview.GtkSourceMap text { background: transparent; }\n\
                 textview.GtkSourceMap > slider { \
                   background-color: alpha(@accent_bg_color, 0.25); \
                   border-radius: 2px; }\n\
                 textview.GtkSourceMap > slider:hover { \
                   background-color: alpha(@accent_bg_color, 0.4); }\n\
                 /* The markdown preview's map draws its own slider in its \
                    `color`, at the source map's alpha (preview_map.rs). */\n\
                 .preview-map { color: @accent_bg_color; }\n\
                 .changed-bar { background-color: alpha(@accent_bg_color, 0.18); \
                   padding: 6px 12px; }\n\
                 /* A notebook's kernel bar (notebook.rs), over the whole \
                    page as the changed-on-disk bar is: its shape, in the \
                    warning colour. */\n\
                 .changed-bar.notebook-kernel { \
                   background-color: alpha(@warning_bg_color, 0.22); }\n\
                 /* The file tree's submodule banner (submodule_bar.rs): \
                    the same, its edges the tree's own column, which its \
                    children are inset to. */\n\
                 .changed-bar.submodule-setup { \
                   background-color: alpha(@warning_bg_color, 0.22); \
                   padding: 6px 0; }\n\
                 /* The file tree's merged-branch banner (merged_bar.rs): \
                    a nudge, so the accent the bar has, with the submodule \
                    banner's edges. */\n\
                 .changed-bar.merged-branch { padding: 6px 0; }\n\
                 /* The file tree's author banner (author_bar.rs): commits \
                    fail without one, so the submodule banner's warning \
                    colour and edges. */\n\
                 .changed-bar.project-author { \
                   background-color: alpha(@warning_bg_color, 0.22); \
                   padding: 6px 0; }\n\
                 /* The environment's startup page (startup.rs): a card for \
                    the checklist over the construction stripes, the log in \
                    a card of its own below; the strip's other tabs dimmed \
                    while it holds the selection. */\n\
                 /* The startup page's two surfaces over the stripes, one \
                    edge for both: a hairline in the text colour that holds \
                    in either scheme — white on pale yellow had no edge at \
                    all (David, 2026-09-22: \"still lacks a defined \
                    border\") — and the lift beneath it. */\n\
                 .startup-card, .startup-log { border-radius: 12px; \
                   box-shadow: 0 0 0 1px alpha(@window_fg_color, 0.18), \
                     0 1px 3px alpha(black, 0.25); }\n\
                 /* Opaque, the log's own surface: Adwaita's card colour \
                    is translucent, and the stripes read through it under \
                    the checklist's text (David, 2026-09-23: \"Darken the \
                    translucent background\"). */\n\
                 .startup-card { background-color: @view_bg_color; \
                   color: @view_fg_color; padding: 18px 24px; }\n\
                 .startup-log { background-color: @view_bg_color; }\n\
                 .startup-step-done { color: @success_color; }\n\
                 /* What a checked step came to reads as text, not as \
                    more of the check's green. */\n\
                 .startup-step-done .caption { color: @view_fg_color; }\n\
                 .startup-step-failed { color: @error_color; }\n\
                 .startup-step-pending { opacity: 0.7; }\n\
                 .composer-action, .composer-action > button, \
                 button.composer-action, button.composer-action.circular { \
                   min-width: 26px; min-height: 26px; padding: 2px; \
                   margin: 0; }\n\
                 /* The ACTION step of the scale. A MenuButton paints its \
                    background on an inner `button` node, so the class \
                    has to reach both or the + stays square while its \
                    neighbours round. */\n\
                 .pill-action, .pill-action > button, \
                 .composer-action, .composer-action > button { \
                   border-radius: 9999px; }\n\
                 /* Find-in-project's index progress: a hairline along the \
                    entry's bottom edge, with no text of its own (the \
                    count goes in the placeholder — filetree.rs). A stock \
                    trough is tall enough to look like a second widget \
                    stacked in the entry; this is a rule that happens to \
                    move. */\n\
                 progressbar.index-bar > trough, \
                 progressbar.index-bar > trough > progress { \
                   min-height: 3px; border-radius: 9999px; }\n\
                 progressbar.index-bar > trough { \
                   background-color: transparent; }\n\
                 progressbar.index-bar > trough > progress { \
                   background-color: @accent_color; }\n\
                 /* A markdown table: a hairline frame, a rule under the \
                    head, alternate rows tinted a shade. */\n\
                 .markdown-table { border: 1px solid alpha(currentColor, 0.15); \
                   border-radius: 6px; }\n\
                 .markdown-table-cell { padding: 5px 10px; }\n\
                 .markdown-table-head { font-weight: bold; }\n\
                 .markdown-picture { padding: 0; border-radius: 6px; }\n\
                 .markdown-table-alt { background-color: alpha(currentColor, 0.04); }\n\
                 /* The pinned prompt floats OVER the transcript, so it \
                    needs a surface of its own: Adwaita's .card colour is \
                    a translucent overlay and the scrolling text reads \
                    straight through it. Popover colours are the theme's \
                    opaque floating-surface tokens. */\n\
                 .pinned-prompt { background-color: @popover_bg_color; \
                   box-shadow: 0 1px 4px rgba(0, 0, 0, 0.35); }\n\
                 /* ...and the band it floats IN (chat.rs). The plate is \
                    the transcript's own background, so the row the float \
                    covers is HIDDEN rather than cut in half, and the plate \
                    is invisible as an object; the hem is that plate's \
                    bottom edge stated as a fade rather than as an edge, so \
                    a card scrolling up under the float dissolves into the \
                    background instead of being sliced. Opaque for the \
                    first third, or the plate would end in a line anyway \
                    and only the gradient's tail would be soft. \
                    `alpha(bg, 0)` rather than `transparent`, which is \
                    transparent BLACK and drags a grey bloom through the \
                    middle of the gradient on a light theme. */\n\
                 .pinned-plate { background-color: @window_bg_color; }\n\
                 .pinned-hem { background-image: linear-gradient(to bottom, \
                   @window_bg_color 0%, @window_bg_color 30%, \
                   alpha(@window_bg_color, 0) 100%); }\n\
                 /* A tool call's terminal output, set off from the prose \
                    around it. currentColor at a few percent rather than a \
                    fixed grey, so it darkens on light and lightens on dark \
                    without hard-coding either. */\n\
                 .terminal-output { background-color: color-mix(in srgb, \
                   currentColor 7%, transparent); border-radius: 6px; }\n\
                 .terminal-output textview, \
                 .terminal-output textview > text { \
                   background: transparent; }\n\
                 /* An agent's proposed edit. The NESTED step, same as the \
                    output above it: a GtkSourceView brings its own opaque \
                    background, so without this the one block in the \
                    transcript a reader is asked to JUDGE was also the one \
                    with square corners. */\n\
                 .diff-block { border-radius: 6px; }\n\
                 /* An attachment chip: a discrete object, so it gets a \
                    pill. Same currentColor wash as the composer, so the \
                    chips above the prompt and the prompt itself read as \
                    one surface. */\n\
                 button.attachment-chip { border-radius: 9999px; \
                   padding: 2px 8px; min-height: 24px; \
                   background-color: color-mix(in srgb, currentColor 8%, \
                   transparent); }\n\
                 /* The chip's stamp: a picture the size of the words \
                    beside it, with the chip's own corner. */\n\
                 image.attachment-stamp { border-radius: 3px; }\n\
                 button.attachment-chip:hover { \
                   background-color: color-mix(in srgb, currentColor 15%, \
                   transparent); }\n\
                 /* A tool card's header is a button, and Adwaita bolds \
                    button labels. A tool title is a fact, not a heading. */\n\
                 label.tool-title { font-weight: normal; }\n\
                 /* A coordinator's act (chat.rs::act_kind) — filing, \
                    starting, completing, declining, moving, prompting — is \
                    the step the user should see at a glance among the reads \
                    and shells: a typed glyph in the accent, a headline that \
                    keeps the weight a tool title gives up. */\n\
                 label.act-title { font-weight: 600; }\n\
                 /* The transcript is a timeline (chat/rail.rs): \
                    the agent's steps on a rail of connected dots, Claude \
                    Code's shape. The rows carry no padding of their own so \
                    the rail's line runs unbroken from one step into the \
                    next, and no hover or focus of their own: a row is \
                    read, not chosen. */\n\
                 listview.transcript > row { padding: 0; margin: 0; \
                   min-height: 0; background: none; outline: none; }\n\
                 /* The file tree's sync counts — ⇊ ↓ ↑ — in a row beside \
                    the branch name, in a pane whose minimum width decides \
                    whether the window tiles: four pixels a side, well \
                    under a flat button's ten, so the branch name keeps \
                    its room (David, 2026-10-22: \"a little closer \
                    together to give the branch name more room\"). */\n\
                 button.sync-count { padding-left: 4px; padding-right: 4px; }\n\
                 /* A count's warning: a badge on its arrow's shoulder, \
                    ringed in the pane's own ground so the stroke under it \
                    does not run into it (filetree.rs → arrow_button). */\n\
                 .arrow-badge { margin-top: 0; margin-right: -2px; }\n\
                 /* A sync count's hover card (sync_card.rs): a tooltip's \
                    dark ground, drawn in the window so a shared window \
                    shows it. */\n\
                 .sync-card.osd { border-radius: 8px; padding: 8px 10px; \
                   background-color: alpha(black, 0.9); \
                   box-shadow: 0 2px 6px alpha(black, 0.3); }\n\
                 /* Its commits: a row lit under the pointer and while its \
                    detail card is up, the light reaching past the text by \
                    the list's own outset, so the text stays in the card's \
                    column. */\n\
                 .sync-card .commit-list { margin: 2px -6px 0; }\n\
                 .sync-card .commit-row { padding: 2px 6px; border-radius: 6px; }\n\
                 .sync-card .commit-row:hover, .sync-card .commit-row.lit { \
                   background-color: alpha(white, 0.12); }\n\
                 /* The transcript's scrollbar counts rows (chat/rowbar.rs), \
                    so it is a scrollbar of its own rather than the \
                    scrolled window's, and the fading the scrolled window \
                    does for its indicator is done here: up while the view \
                    moves, the pointer is over it, or it is held, and \
                    faded out after. */\n\
                 scrollbar.row-scrollbar.overlay-indicator { opacity: 0; \
                   transition: opacity 400ms ease-out; }\n\
                 scrollbar.row-scrollbar.overlay-indicator.shown, \
                 scrollbar.row-scrollbar.overlay-indicator.hovering, \
                 scrollbar.row-scrollbar.overlay-indicator.dragging { \
                   opacity: 1; transition-duration: 100ms; }\n\
                 /* A prompt the agent refused stays where it was sent, \
                    its words set back and the refusal in the error colour \
                    under them (chat/rows.rs::user_widget). */\n\
                 .card.refused label:not(.error) { opacity: 0.55; }\n\
                 /* The transcript reads at a chat's scale, not a document's \
                    (David, 2026-09-07, beside Claude Code's: the scale and \
                    spacing are still much better there): body text a step down \
                    from the window's, code a step under that. The pinned \
                    prompt floats outside the list and follows it. The sizes \
                    themselves are `whole_font_css`'s, on whole pixels. */\n\
                 .rail-line { min-width: 1px; \
                   background-color: alpha(currentColor, 0.22); }\n\
                 /* The traffic light the environment rows already speak, \
                    for a call: finished, failed, waiting on you — and the \
                    accent while it runs (the spinner stands in for the dot \
                    then). The rail draws its dot in its own colour \
                    (chat/rail.rs); prose keeps the text's, set back, and an \
                    aside or a call that never said how it went is a hollow \
                    ring. */\n\
                 rail.ok { color: @success_color; }\n\
                 rail.fail { color: @error_color; }\n\
                 rail.wait { color: @warning_color; }\n\
                 rail.live { color: @accent_color; }\n\
                 /* THE BLUE. libadwaita's own selected row is the accent at a \
                    quarter, and that is what this window means by it: the \
                    item is open in the editor's strip — or would open there \
                    on a click. One colour, one meaning, wherever the item is \
                    listed (David, 2026-09-07: the blue is the convention for \
                    selectable, or opened in the editor panel area): the file \
                    tree's rows have it from the theme; the \
                    Ports and Logs rows sit in a .navigation-sidebar, whose \
                    selection the theme paints grey, so they take it here; a \
                    transcript step whose document is the tab in front takes \
                    it (chat.rs::highlight_document); and the tab in front \
                    takes it too, to close the loop from the other end \
                    (David: make the active editor tab that same blue to \
                    emphasize the link). */\n\
                 .section-list > row:selected, \
                 listview.files-tree > row:selected, \
                 .change-list > row.doc-open, \
                 .transcript-row.doc-open > .card, \
                 .transcript-row.doc-open .step-content, \
                 tabbar.editor-strip tab:selected { background-color: \
                   color-mix(in srgb, var(--accent-bg-color) 25%, \
                   transparent); }\n\
                 .section-list > row:selected:hover, \
                 listview.files-tree > row:selected:hover, \
                 .change-list > row.doc-open:hover, \
                 tabbar.editor-strip tab:selected:hover { background-color: \
                   color-mix(in srgb, var(--accent-bg-color) 32%, \
                   transparent); }\n\
                 /* On the item's own boundary — the prompt's card, the step's \
                    text column — never the row, whose edge with the rail is \
                    nobody's. */\n\
                 .transcript-row.doc-open .step-content { border-radius: 8px; }\n\
                 /* The F1 reveal (reveal.rs): libadwaita's popover, arrow and \
                    all, in the accent so the map reads as a layer over the \
                    window rather than as more window. */\n\
                 .reveal-bubble { background-color: @accent_bg_color; \
                   color: @accent_fg_color; padding: 6px 12px; \
                   border-radius: 10px; font-weight: bold; \
                   box-shadow: 0 2px 8px rgba(0, 0, 0, 0.35); }\n\
                 .keycap { min-width: 10px; min-height: 20px; padding: 0 6px 2px 6px; \
                   margin: 0 1px; border-radius: 5px; font-size: 0.85em; \
                   font-weight: bold; color: @window_fg_color; \
                   background-color: @window_bg_color; \
                   box-shadow: inset 0 -2px @shade_color, \
                     0 0 0 1px alpha(@window_fg_color, 0.12); }\n\
                 /* A controller button: its letter in a ring. SQUARE, so \
                    999px is a circle rather than whatever oval the box \
                    happened to be — it was 14 by 16 with padding on two \
                    sides only, which is an ellipse, and an ellipse that \
                    grew with its row put the same letter at two heights. \
                    The glyph is centred by the label itself (reveal.rs). */\n\
                 .reveal-bubble .pad { border: 2px solid @accent_fg_color; \
                   border-radius: 999px; min-width: 18px; min-height: 18px; \
                   padding: 0; font-size: 0.8em; margin: 0 1px; }\n\
                 /* The ones whose label is a word, not a letter: a rounded \
                    box, as wide as it needs and the same height. */\n\
                 .reveal-bubble .pad-wide { border-radius: 6px; \
                   min-width: 24px; padding: 0 4px; }\n\
                 .reveal-effect { font-weight: normal; }\n\
                 .reveal-pointer { color: @accent_bg_color; font-size: 0.8em; \
                   margin-top: -3px; margin-bottom: -3px; }\n\
                 .pill-action.hold-hint { box-shadow: 0 0 0 2px @accent_bg_color; }\n\
                 /* The minutes left on the search's meaning button while the \
                    index builds (search.rs): a grey pill, the hit badge's \
                    shape without its hue — this is a wait, not a result. */\n\
                 .index-pill { border-radius: 9999px; padding: 0 5px; \
                   min-height: 14px; font-size: 0.75em; font-weight: bold; \
                   background-color: alpha(currentColor, 0.15); }\n\
                 /* A clipped prompt's box is the click that opens the whole \
                    prompt in the editor; it says so on hover. */\n\
                 .clipped-prompt:hover { background-color: color-mix(in srgb, \
                   currentColor 12%, var(--card-bg-color)); }\n\
                 /* The bar beside what a prompt quotes with `>` (chat/rows.rs): \
                    the preview's quote bar, 3px at a quarter of the ink. */\n\
                 .quote-bar { min-width: 3px; border-radius: 1.5px; \
                   margin: 2px 0; background-color: alpha(currentColor, 0.25); }\n\
                 /* A step's header is a button so the step opens on a \
                    click and from the keyboard; the button's chrome is not \
                    wanted, and its text has to stand on the step column. */\n\
                 button.step-toggle { padding: 0; min-height: 0; \
                   border-radius: 6px; }\n\
                 /* Kill, on the step that is running a command. Sized to \
                    the step's own line rather than to a toolbar, dim \
                    until it is pointed at: it is supervision that is \
                    rarely wanted, and a red button on every running step \
                    would read as an alarm. */\n\
                 /* Sized and placed to land its glyph EXACTLY where the \
                    disclosure arrow's sits — 16 wide with 6 of margin \
                    ahead of it, which is the arrow's 6px header gap, and \
                    4 down, which is the arrow's own offset in the line. \
                    16+6 is also what keeps the title column at 381 in \
                    both states: the two occupants of this slot must not \
                    move anything, including each other. */\n\
                 button.step-kill { min-width: 16px; min-height: 16px; \
                   padding: 0; margin: 4px 0 0 6px; \
                   color: alpha(currentColor, 0.55); }\n\
                 button.step-kill:hover { color: @error_color; }\n\
                 /* The N-more-lines line that opens the whole thing, and \
                    the prompt's opener: a caption that happens to be a \
                    button. Padding \
                    small enough that its text stands on the column above. */\n\
                 button.open-more { padding: 0 4px; min-height: 0; \
                   margin-left: -4px; font-size: 0.8182em; \
                   font-weight: normal; }\n\
                 /* A subagent's line runs the width of its step and \
                    ellipsizes there: its text ends on the column's edge, \
                    as it starts on it. */\n\
                 button.subagent-line { margin-right: -4px; }\n\
                 button.open-whole { min-width: 20px; min-height: 20px; \
                   padding: 0; margin: 0; }\n\
                 /* IN / OUT tags and a hunk head, top-aligned to the first \
                    line of what they tag. */\n\
                 label.io-tag { margin-top: 3px; }\n\
                 label.hunk-head { margin-top: 2px; }\n\
                 /* A diff column's line numbers: the view beside them, its \
                    numbers dimmed by a tag; a touch quieter still. */\n\
                 textview.diff-gutter { opacity: 0.85; }\n\
                 .diff-added { color: @success_color; }\n\
                 .diff-removed { color: @error_color; }\n\
                 image.act-icon { color: @accent_color; }\n\
                 image.act-icon.success { color: @success_color; }\n\
                 image.act-icon.error { color: @error_color; }\n\
                 /* The floating jump (inset.rs): an OSD pill inside the \
                    scrolling area, on the edge it points at — the chat's \
                    jump to latest and to the open item, the backlog's back \
                    to top, a log's jump to latest. Sized for a caption and \
                    a 16px glyph. */\n\
                 button.inset-jump { min-height: 26px; padding: 0 10px 0 8px; }\n\
                 /* The permission card. `.card` gives it the theme's own \
                    surface and radius; the padding is the HIG's 12px step, \
                    and the accent wash over that surface is what separates \
                    a question waiting on the user from the tool cards it \
                    sits under. Mixed rather than fixed, so it lands as a \
                    tint on dark and on light alike. */\n\
                 /* 10, which is what `.card` pads by and therefore where \
                    the prompt cards above it stand their text: two card \
                    insets two pixels apart in one column is the near-miss \
                    `near-miss.py` is for. */\n\
                 .permission-card { padding: 10px; background-color: \
                   color-mix(in srgb, @accent_bg_color 8%, \
                   var(--card-bg-color)); }\n\
                 /* The glyph types the ask — terminal, pencil, trash — and \
                    the accent is what makes it read as the card's subject \
                    rather than decoration beside the title. */\n\
                 .permission-icon { color: @accent_color; margin-top: 1px; }\n\
                 /* The command itself, on the tool cards' own output wash. \
                    Padding inside the wash, so the box hugs one line of \
                    monospace instead of floating around it. */\n\
                 .permission-code { padding: 6px 8px; }\n\
                 /* Environments (backlog.rs): a full-bleed band of rows \
                    at the bottom of the file-tree pane — the user's own \
                    checkout first, then the rest by name. Full-bleed so \
                    its rows keep the pane's edges rather than sitting in \
                    it. */\n\
                 /* The list is a switcher, not a document: tighter than \
                    .navigation-sidebar's default so seven rows fit where \
                    a file tree also has to live. */\n\
                 .backlog-panel .backlog-list > row { min-height: 40px; \
                   padding: 0; margin: 0 4px; border-radius: 6px; }\n\
                 /* The chat's Subagents tab (chat/agents_tab.rs): a \
                    sidebar's rows, each a title and two lines under it, \
                    with a rich list's air between them rather than the \
                    sidebar's single-line pitch, and their content 12 in \
                    from the pane's edges, where the header's tabs and \
                    gauges and every card in the transcript stand, rather \
                    than the sidebar's 14. */\n\
                 .subagent-list > row { padding: 8px 6px; }\n\
                 /* The intervention bar at the panel's foot: a strip \
                    that appears only when it has a subject, so it needs a \
                    top edge to say it is a band and not the last row of \
                    the list. Its buttons are the header cluster's, packed \
                    the same way. */\n\
                 .intervention-bar { border-top: 1px solid \
                   alpha(currentColor, 0.12); }\n\
                 /* Square, not the header's circles — four of them sit \
                    together as a toolbar, and a row of circles reads as \
                    four separate controls — but otherwise the platform's \
                    own button: no size override, because a toolbar of \
                    shrunken buttons reads as a toolbar that does not want \
                    to be pressed (David, 2026-09-09: \"these should \
                    be normal-sized toolbar buttons\"). */\n\
                 button.intervention-button { border-radius: 6px; }\n\
                 /* ...and packed as one cluster: the platform's 34px \
                    each put a button's width of air between glyphs, and \
                    the row read as five scattered controls (David, \
                    2026-09-23: \"Pull these buttons closer together\"). \
                    Narrower, not shorter: the target keeps its height. */\n\
                 button.intervention-button { min-width: 28px; \
                   padding-left: 4px; padding-right: 4px; }\n\
                 /* ...and narrower again on a VM's row in Resources, which \
                    has its graphs to show beside them. */\n\
                 button.intervention-button.resource-control { \
                   min-width: 20px; }\n\
                 /* A section's header, titled by the one part of it the \
                    keyboard reaches: Enter or Space folds the section, as \
                    a click anywhere on the header does (filetree.rs). */\n\
                 .section-title { border-radius: 6px; }\n\
                 .section-title:focus-visible { outline: 2px solid \
                   alpha(@accent_color, 0.5); outline-offset: 3px; }\n\
                 /* The flank's header rows: buttons whose shape is a \
                    list row's (4 from the pane's edge) and whose icon and \
                    text stand in the rows' columns, which takes the \
                    rows' own 10 inside the button (filetree.rs, \
                    `ROW_INSET`). */\n\
                 button.flank-row, menubutton.flank-row > button { \
                   padding-left: 10px; padding-right: 10px; }\n\
                 /* A header's small buttons end where the rows' trailing \
                    glyphs do: the glyph is sixteen pixels in a button of \
                    twenty. */\n\
                 .header-actions { margin-right: -2px; }\n\
                 /* The Logs and Ports sections' rows (filetree.rs) share \
                    the backlog's column and wear its exact row geometry, \
                    so a dot in one list sits over a dot in the other. */\n\
                 .section-list > row { min-height: 40px; \
                   padding: 0; margin: 0 4px; border-radius: 6px; }\n\
                 /* The Logs rows are one line — icon, name, activity — \
                    a short set rather than the two-line rows beside them \
                    (David, 2026-10-20: \"Make each entry much shorter\"). */\n\
                 .section-list.log-list > row { min-height: 28px; }\n\
                 /* The checklists' rows are inset and rounded the same way, \
                    on the same 4 — libadwaita's own navigation-sidebar row \
                    sits at 6, and one pane with two insets four pixels \
                    apart is the near-miss this column keeps being caught \
                    at. Their height is their own: an AdwActionRow lays out \
                    a title, a subtitle and three controls. */\n\
                 .change-list > row { margin: 0 4px; border-radius: 6px; \
                   padding-left: 0; padding-right: 0; }\n\
                 /* The chat's face row is a strip beside two AdwTabBars \
                    and is judged against them: same first-item inset \
                    (chat.rs) and same height. 47px is what AdwTabBar \
                    measures in this theme. */\n\
                 .chat-strip { min-height: 47px; }\n\
                 /* The search box (search.rs) in the title bar: its rule of \
                    progress is the gauges' drawing, in the search hue \
                    (search_css below) because it is the search's. */\n\
                 levelbar.search-rule trough { min-height: 3px; \
                   border-radius: 2px; background: transparent; \
                   border: none; }\n\
                 levelbar.search-rule block { min-height: 3px; \
                   border-radius: 2px; border: none; }\n\
                 /* The guest image's fetch in the backlog header \
                    (backlog.rs): the same rule, in the accent because it \
                    is the environments' own progress, and pulsing when a \
                    phase has no measure. */\n\
                 levelbar.fetch-rule trough { min-height: 3px; \
                   border-radius: 2px; background: alpha(@accent_bg_color, 0.2); \
                   border: none; }\n\
                 levelbar.fetch-rule block { min-height: 3px; \
                   border-radius: 2px; border: none; \
                   background-color: @accent_bg_color; }\n\
                 levelbar.fetch-rule.indeterminate block { \
                   animation: fetch-pulse 1.2s ease-in-out infinite alternate; }\n\
                 @keyframes fetch-pulse { from { opacity: 0.35; } to { opacity: 1; } }\n\
                 /* The filter views' checkboxes (filetree.rs, .change-list): \
                    12px where stock is 14, in the same 26px prefix box, so \
                    the centre the column shares does not move (David, \
                    2026-09-07: \"could they be a bit narrower?\"). */\n\
                 .change-list row checkbutton check { min-width: 12px; \
                   min-height: 12px; -gtk-icon-size: 12px; }\n\
                 /* A row the query did not match, kept for reachability \
                    or by the ghost toggle. */\n\
                 .search-dim { opacity: 0.45; }\n\
                 /* A ghost's words — a file that could exist, a row that \
                    points at the composer, a Ports section with nothing to \
                    list. Italic and fainter than a dim caption, so \"could \
                    be\" reads under \"is\"; the size is its neighbours' — a \
                    file name's in the tree, a state caption's in the \
                    backlog and Ports (David, 2026-09-16: \"ghost items \
                    should be even lower contrast than the text like \
                    'queued' and 'running'\"; \"They should be the size of \
                    the text like 'queued,' just lower contrast\"). */\n\
                 .ghost-text { font-style: italic; opacity: 0.7; }\n\
                 /* The match-count badge (search.rs::hit_badge): one pill \
                    for every flank row that has hits. Its colours are the \
                    search hue's, stated with the rest of that palette in \
                    search_css below. */\n\
                 .hit-badge { font-weight: bold; \
                   border-radius: 9999px; padding: 0 6px; min-height: 16px; }\n\
                 /* An authenticator that holds no key yet, in the port \
                    browser's passkey menu (passkey_menu.rs): what a site \
                    sees as somebody new. */\n\
                 .fresh-badge { font-weight: bold; border-radius: 9999px; \
                   padding: 0 7px; min-height: 18px; \
                   background-color: alpha(@accent_bg_color, 0.15); \
                   color: @accent_color; }\n\
                 /* A results listing (results.rs) at the foot of a pane. */\n\
                 .results-panel .results-list > row { min-height: 26px; \
                   padding: 0; margin: 0 4px; border-radius: 6px; }\n\
                 /* The placeholder in an empty composer field. */\n\
                 .composer-placeholder { opacity: 0.55; }\n\
                 /* The microphone while it listens, and the level beside \
                    it: accent, because it is the one thing on the row \
                    that is happening right now. */\n\
                 button.composer-mic.recording { background-color: \
                   @accent_bg_color; color: @accent_fg_color; }\n\
                 levelbar.voice-level trough { min-height: 4px; \
                   border-radius: 2px; }\n\
                 levelbar.voice-level block { min-height: 4px; \
                   border-radius: 2px; background-color: @accent_color; \
                   border: none; }\n\
                 /* The header's + is an action among a list of work, \
                    and must not shout over it. */\n\
                 button.backlog-new { min-width: 20px; min-height: 20px; \
                   padding: 0; }\n\
                 /* Adwaita's spinner is sized for a dialog. Beside an \
                    8px status dot and a 14px sparkline it reads as the \
                    loudest thing on the row, which inverts the row's own \
                    hierarchy: a turn being in flight is the least \
                    actionable of the three facts. */\n\
                 .backlog-panel spinner, .env-work spinner { min-width: 12px; \
                   min-height: 12px; opacity: 0.7; }\n\
                 .env-dot { min-width: 8px; min-height: 8px; \
                   border-radius: 9999px; }\n\
                 /* Traffic lights (fleet.rs → Light). Green up, amber \
                    wanting the user, red for a fault — and grey for OFF: \
                    stopped or never configured is not a failure, and a \
                    fleet of finished work must not read as one. \
                    `unknown` is the absence of a status, drawn as a ring \
                    rather than a second grey dot, so it cannot be mistaken \
                    for off. */\n\
                 /* The two badges on a stage glyph: attention at the \
                    upper right, health at the lower right. Smaller than \
                    an `.env-dot`, because they sit ON a 13px icon rather \
                    than beside a title, and ringed in the row's own \
                    background so the glyph's strokes do not run into \
                    them. */\n\
                 .env-badge { min-width: 5px; min-height: 5px; \
                   border-radius: 999px; \
                   box-shadow: 0 0 0 1px var(--view-bg-color); }\n\
                 .env-badge.attention { background-color: @accent_bg_color; }\n\
                 /* A folded task heading's lights (filetree.rs → \
                    fold_arrow): stacked, each over the last by two pixels, \
                    its ring keeping the two apart. */\n\
                 .fold-lights > .env-badge + .env-badge { margin-top: -2px; }\n\
                 .env-badge.green { background-color: @success_color; }\n\
                 .env-badge.amber { background-color: @warning_color; }\n\
                 .env-badge.red { background-color: @error_color; }\n\
                 /* The title bar cloud's badge (syncstatus.rs): the \
                    env-badge's shape, a pixel larger because it sits on a \
                    16px glyph, ringed in the header bar's own background. */\n\
                 /* The cloud Start's badge: a small cloud in the play glyph's lower
   right, the corner a play triangle leaves empty, so it needs no ring
   to stand apart from it — and a ring would have to match a bar whose
   colour is a translucent card over the window, which no variable
   names (backlog.rs). */
.play-cloud-badge {
    margin-right: -5px;
    margin-bottom: -3px;
}
/* A paused VM's mark in the Resources list (console.rs): on the screen
   of its glyph's monitor, inside the frame, where no stroke of the glyph
   runs — at a corner the two crossed, and a ring cannot part them, the
   list being a card whose colour is translucent over the window. */
.vm-paused-badge {
    margin-top: 3px;
}
/* The Resources tree's disclosure (console.rs): it takes the glyph's own
   sixteen pixels of the row, so one level of depth is a disclosure and a
   gap and a child's disclosure stands under its parent's glyph — a
   button's padding made it 33, and the VM row's last button went past
   the pane's edge at the narrow rung. What a click finds is larger than
   what the row lays out: the button reaches six pixels into the gap on
   either side and the row's whole height, since sixteen pixels square
   was too small a thing to hit (David, 2026-12-10: This arrow is too
   tiny for clicking). A hover lights the arrow rather than a circle,
   which at that size would be an oval reaching past it. */
button.resource-disclosure {
    min-width: 28px;
    min-height: 16px;
    margin: 0 -6px;
    padding: 0;
    background: none;
    box-shadow: none;
}
button.resource-disclosure image {
    opacity: 0.7;
}
button.resource-disclosure:hover image,
button.resource-disclosure:focus-visible image {
    opacity: 1;
}
.sync-badge { min-width: 6px; min-height: 6px; \
                   border-radius: 999px; \
                   box-shadow: 0 0 0 1.5px var(--headerbar-bg-color); }\n\
                 .sync-badge.green { background-color: @success_color; }\n\
                 .sync-badge.amber { background-color: @warning_color; }\n\
                 .sync-badge.red { background-color: @error_color; }\n\
                 .sync-badge.off { background-color: \
                   color-mix(in srgb, currentColor 40%, transparent); }\n\
                 /* The cloud popover's actions, as a popover menu's items \
                    are (cloud_form.rs): flat, label at the start, a menu \
                    item's weight and padding. */\n\
                 .cloud-action { padding: 6px 8px; font-weight: normal; }\n\
                 .env-dot.green { background-color: @success_color; }\n\
                 .env-dot.amber { background-color: @warning_color; }\n\
                 .env-dot.red { background-color: @error_color; }\n\
                 .env-dot.off { background-color: \
                   color-mix(in srgb, currentColor 40%, transparent); }\n\
                 .env-dot.unknown { background-color: transparent; \
                   box-shadow: inset 0 0 0 1px \
                   color-mix(in srgb, currentColor 35%, transparent); }\n\
                 /* Every circle on a row is 8px — the traffic light's \
                    size. Two badges that almost match read as a mistake, \
                    and colour already carries which is which. */\n\
                 .env-unpublished { min-width: 8px; min-height: 8px; \
                   border-radius: 9999px; \
                   background-color: @accent_color; }\n\
                 /* Waiting on the user: the chat's speech bubble \
                    (backlog.rs), in amber, the one hue this UI reserves \
                    for \"you are the blocker\". */\n\
                 .env-attention { color: @warning_color; }\n\
                 /* The usage gauge (gauge.rs): the chat header's context \
                    window and the subscription window beside it, one \
                    drawing. A level bar at Adwaita's default \
                    height would be a slab beside a caption; at 4px it is \
                    a rule with a filled part, which is all it needs to \
                    be. The colour is the traffic light the rows already \
                    speak — green with room, amber past three fifths, red \
                    only for a window the API has closed, since red is a \
                    failure — stated here rather than left to the \
                    level bar's stock offsets, whose palette (green at \
                    FULL) says the opposite of running out. The class is \
                    set by gauge::set, so the thresholds live in one \
                    place. */\n\
                 levelbar.usage-gauge trough { min-height: 4px; \
                   border-radius: 2px; background-color: \
                   color-mix(in srgb, currentColor 12%, transparent); \
                   border: none; }\n\
                 levelbar.usage-gauge block { min-height: 4px; \
                   border-radius: 2px; border: none; }\n\
                 levelbar.usage-gauge block.empty { \
                   background-color: transparent; }\n\
                 levelbar.usage-gauge.ok block.filled { \
                   background-color: @success_color; }\n\
                 levelbar.usage-gauge.warn block.filled { \
                   background-color: @warning_color; }\n\
                 levelbar.usage-gauge.spent block.filled { \
                   background-color: @error_color; }\n\
                 /* The context window's: a level with no verdict, since \
                    a full window is compacted, not spent \
                    (gauge::set_level). */\n\
                 levelbar.usage-gauge.level block.filled { \
                   background-color: \
                   color-mix(in srgb, currentColor 45%, transparent); }\n\
                 /* An hour-old reading is still true about the past and \
                    nothing about now. Faded rather than hidden: the \
                    level that was last seen is worth keeping on screen, \
                    and the tooltip says how old it is. */\n\
                 levelbar.usage-gauge.stale { opacity: 0.45; }\n\
                 /* Stalled (fleet.rs → FleetRow::is_stalled, i-0009): \
                    holding commits nobody else has a copy of with \
                    nothing at the keyboard for it — a warning, not a \
                    request, so it takes the same colour `.env-attention` \
                    does, as a triangle. */\n\
                 .env-stalled { color: @warning_color; }\n\
                 /* A transcript row a search hit was activated on, lit for \
                    a moment so the eye lands (chat.rs); its tint is the \
                    search hue's (search_css below). */\n\
                 .search-hit { border-radius: 8px; }\n\
                 /* The sidebar style pads its lists 6px top and bottom, which \
                    put a section's first row 10px under its header where the \
                    files tree sits 5 (David, 2026-09-08: too much space below \
                    panel title headers, except the files one). The header's own \
                    margin is the gap. */\n\
                 list.section-list, list.backlog-list { padding-top: 0; padding-bottom: 0; }\n\
                 /* A namespace's heading in the Tasks outline: a line, \
                    not a row's height. */\n\
                 .section-list > row.task-heading { min-height: 28px; }\n\
                 .backlog-composer { padding: 8px; }",
            );
            gtk::style_context_add_provider_for_display(
                &display,
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            theme_conditional_css(&display);
        }
        match &root_arg {
            Some(root) => open_workspace(app, root.clone()),
            None => {
                let hold = app.hold(); // keep the app alive while choosing
                let app = app.clone();
                gtk::FileDialog::builder()
                    .title("Open a project folder")
                    .build()
                    .select_folder(
                        gtk::Window::NONE,
                        gtk::gio::Cancellable::NONE,
                        move |result| {
                            let _hold = hold;
                            if let Ok(folder) = result {
                                if let Some(path) = folder.path() {
                                    open_workspace(&app, path);
                                }
                            }
                        },
                    );
            }
        }
    });
    app.run_with_args::<&str>(&[])
}

/// The checkout's own `data/icons`, for a binary run out of its build
/// tree: `target/<profile>/taste-ide` is three levels under the root, and
/// the working directory is tried too for the older habit of running from
/// the checkout. Empty for an installed binary, whose icons are in hicolor.
///
/// The path the program was started by is tried as well as the one the
/// kernel resolved it to: a `target/` that is a symlink to another disk
/// puts the resolved path three levels under that disk, not the checkout,
/// and every one of the IDE's own icons came out as GTK's missing one
/// (2026-12-07).
fn dev_icon_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    let started = std::env::args_os()
        .next()
        .map(std::path::PathBuf::from)
        .filter(|path| path.components().count() > 1)
        .and_then(|path| std::env::current_dir().ok().map(|cwd| cwd.join(path)));
    for exe in started.into_iter().chain(std::env::current_exe().ok()) {
        if let Some(root) = exe.ancestors().nth(3) {
            dirs.push(root.join("data/icons"));
        }
    }
    dirs.push(std::path::PathBuf::from("data/icons"));
    dirs.retain(|dir| dir.is_dir());
    dirs.dedup();
    dirs
}

/// Where the widget in GTK's "Trying to snapshot <Type> <address> without
/// a current allocation" sits: its type, CSS name, and classes, then each
/// ancestor's, nearest first. `None` for any other message.
///
/// The address is followed only for this one message, and only on the main
/// thread, because GTK logs it from inside `gtk_widget_snapshot` on that
/// widget: it is alive and in the middle of being drawn while this runs.
fn unallocated_widget_place(message: &str) -> Option<String> {
    use gtk::prelude::*;
    let rest = message.strip_prefix("Trying to snapshot ")?;
    let rest = rest.strip_suffix(" without a current allocation")?;
    let (_, address) = rest.rsplit_once(' ')?;
    let address = usize::from_str_radix(address.strip_prefix("0x")?, 16).ok()?;
    if address == 0 || !glib::MainContext::default().is_owner() {
        return None;
    }
    // SAFETY: see above — GTK holds this widget, mid-snapshot, on this
    // thread, for as long as its log call (and so this function) runs.
    let widget: gtk::Widget =
        unsafe { glib::translate::from_glib_none(address as *mut gtk::ffi::GtkWidget) };
    let describe = |widget: &gtk::Widget| {
        let mut out = format!("{}[{}]", widget.type_().name(), widget.css_name());
        for class in widget.css_classes() {
            out.push('.');
            out.push_str(&class);
        }
        let name = widget.widget_name();
        if name != widget.type_().name() {
            out.push_str(&format!(" #{name}"));
        }
        out
    };
    let mut path = vec![describe(&widget)];
    let mut parent = widget.parent();
    while let Some(ancestor) = parent {
        path.push(describe(&ancestor));
        parent = ancestor.parent();
    }
    Some(path.join(" < "))
}

/// The project a bare `taste-ide` at a shell prompt means: the working
/// directory, when there IS a shell. A terminal on stdin or stderr is what
/// says so; a desktop launcher has neither, and its working directory is
/// whatever the session started in, so it gets the chooser instead. The
/// home directory and the filesystem root are not projects either — a
/// shell that has not cd'd anywhere asked for the chooser, not for a
/// workspace keyed to `$HOME` — so they fall through the same way.
fn project_from_cwd() -> Option<std::path::PathBuf> {
    use std::io::IsTerminal;
    if !(std::io::stdin().is_terminal() || std::io::stderr().is_terminal()) {
        return None;
    }
    let cwd = std::env::current_dir().ok()?.canonicalize().ok()?;
    if cwd == std::path::Path::new("/") {
        return None;
    }
    if let Some(home) = std::env::var_os("HOME") {
        if let Ok(home) = std::path::PathBuf::from(home).canonicalize() {
            if cwd == home {
                return None;
            }
        }
    }
    Some(cwd)
}

/// The rules whose VALUE has to differ between light and dark, in a
/// provider reloaded whenever the style manager flips.
///
/// GTK CSS has no media queries, so a mix stated once is a mix judged in
/// one theme and inherited by the other. `.env-panel.away` was exactly
/// that: 17% of `@purple_3` is a wash on a dark window and a lilac stripe
/// on a light one, because the two backgrounds are not equidistant from
/// the tint — the same recipe moves the surface 4.6 L\* on dark and 9.5 on
/// light. What the eye reads as "how strong is this tint" is that
/// lightness step, not the recipe that produced it, so the two
/// percentages are picked to land on the same step (measured: +4.6 L\*
/// dark, −5.0 light) rather than to be the same number. That is the only
/// sense in which they are the same colour.
///
/// One provider for the whole display rather than a `.dark`/`.light` class
/// on a widget: nothing about the answer is per-window, and a class has to
/// be put on every window that ever exists and taken off again.
///
/// The search's palette rides in the same provider (`search_css`): its
/// ink is a different shade per scheme, and its values are `palette.rs`
/// constants the literal sheet above cannot name.
fn theme_conditional_css(display: &gtk::gdk::Display) {
    let provider = gtk::CssProvider::new();
    // Above the sheet beside it, so a rule may be stated in both places
    // and the theme-conditional one is the one that lands.
    gtk::style_context_add_provider_for_display(
        display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
    );
    // The file listing's own type. A long column of names is read by
    // shape, so it is set smaller and softer than the panels around it,
    // and the height the smaller face gives back is spent on leading
    // rather than pocketed: the row pitch is what it was, and the names
    // have more air around them (David, 2026-09-08: "the final density
    // should be approximately what it is now, just airier").
    //
    // The colour is dark-only, like the panels' own: the light scheme's
    // foreground is already soft, and the editor's plain text there is a
    // near-black this would only muddy.
    let tree_dark = format!(
        ".file-row label {{ color: {}; }}\n",
        crate::palette::TREE_FG_DARK
    );
    // Measured: 14px gives back about a pixel of row height, and 1px
    // either side spends it, so the pitch stays where it was (23px) while
    // the glyphs inside it are smaller — which is the whole of "the same
    // density, just airier". 2px either side put the pitch at 25 and made
    // the column longer than it was.
    //
    // Its size is `whole_font_css`'s: the desktop's, scaled, on a whole
    // pixel.
    // The row itself carries the geometry: the theme's `navigation-sidebar`
    // gives the tree the lozenge the sections have — inset from the list's
    // edge, rounded, filled when selected — and brings a 36px row with it,
    // where this listing's density is settled at 23. So the margin is
    // matched to the sections' own 4 (`filetree::SIDEBAR_ROW_MARGIN`,
    // which is what the pane's chrome is aligned to), the padding is what
    // keeps the glyph at the head and the git letter at the tail INSIDE
    // the rounded edge rather than against its corners (David,
    // 2026-09-08: "be sure the indicators like 'M' fit nicely into the new
    // highlight borders").
    //
    // That padding is `ROW_INSET`, not a smaller number that would have
    // been enough for the corners: 4 + 10 is the column the whole pane
    // stands in — the chrome, the section rows' glyphs, their trailing
    // widgets — so the tree's glyph and its git letter land on it too
    // instead of four pixels inside it, which is the near-miss this pane
    // keeps being caught at. `min-height` is released so the row is as
    // tall as what is in it. Measured: the content is 17px, so 3px either
    // side is the 23px pitch this listing already had — the smaller face
    // buys the air rather than a shorter column.
    //
    // The expander's own gap is 2 rather than the theme's 4, and the row's
    // between icon and name 4 rather than 6 (`filetree::build_row`), which
    // lands a top-level name at 52 with the arrow still at 14: the column
    // every other row's text in this pane starts in.
    const TREE_TYPE: &str = "listview.files-tree > row { margin: 0 4px; \
                               padding: 3px 10px; min-height: 0; }\n\
                             listview.files-tree treeexpander { \
                               border-spacing: 2px; }\n";
    // The panels' softer text (`palette::PANEL_FG_DARK`). Set on each pane's
    // root and inherited, so anything that states no colour of its own
    // takes it and anything that does — an accent, a traffic light, a
    // markdown span — still wins.
    let panels = format!(
        ".panel-text {{ color: {}; }}\n",
        crate::palette::PANEL_FG_DARK
    );
    let apply = move |style: &adw::StyleManager, provider: &gtk::CssProvider| {
        let dark = style.is_dark();
        let panels = if dark { panels.as_str() } else { "" };
        let tree = if dark { tree_dark.as_str() } else { "" };
        provider.load_from_string(&format!("{panels}{TREE_TYPE}{tree}{}", search_css(dark)));
    };
    let style = adw::StyleManager::default();
    apply(&style, &provider);
    style.connect_dark_notify(move |style| apply(style, &provider));

    // The listing's and the transcript's sizes, followed: the desktop's
    // font or its text scaling changing is a new size to round.
    let font = gtk::CssProvider::new();
    gtk::style_context_add_provider_for_display(
        display,
        &font,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
    );
    let settings = gtk::Settings::for_display(display);
    // A label given the keyboard does not select all of itself. GTK's
    // default does, so a preview handed the keyboard on opening showed its
    // first section selected, and a transcript the same (David,
    // 2026-11-09: "Whenever I preview a markdown file, the first section
    // is always selected as text").
    settings.set_gtk_label_select_on_focus(false);
    font.load_from_string(&whole_font_css(&settings));
    for property in ["gtk-font-name", "gtk-xft-dpi"] {
        let font = font.clone();
        settings.connect_notify_local(Some(property), move |settings, _| {
            font.load_from_string(&whole_font_css(settings));
        });
    }
}

/// The font sizes that were fractions of the window's, on whole pixels:
/// the file listing's, and the transcript's body, captions, and code.
///
/// Whole, because at the 13.49px that 0.92em came to by default GTK drew
/// the file listing's names with the tops of their capitals cut off after
/// any resize of the window — every renderer, a full redraw, and labels
/// made fresh alike, while the layout under them measured whole (David,
/// 2026-09-28). At 14px it does not. The transcript was at the same 0.92em
/// and its steps' one-line summaries, captions at 82% of that (11.06px),
/// were cut the same way (2026-10-02). Worked out here rather than stated
/// in px, so both still follow the desktop's font and its text scaling.
/// A command step's summary is a caption in the code face, and keeps the
/// caption's size: the code rule is the more specific of the two, and
/// would have grown it.
fn whole_font_css(settings: &gtk::Settings) -> String {
    let px = settings
        .gtk_font_name()
        .map(|name| gtk::pango::FontDescription::from_string(&name))
        .filter(|desc| desc.size() > 0)
        .map(|desc| {
            let size = desc.size() as f64 / gtk::pango::SCALE as f64;
            if desc.is_size_absolute() {
                size
            } else {
                // `gtk-xft-dpi` is 1024 × the DPI, text scaling included.
                let dpi = match settings.gtk_xft_dpi() {
                    dpi if dpi > 0 => dpi as f64 / 1024.0,
                    _ => 96.0,
                };
                size * dpi / 72.0
            }
        });
    let Some(px) = px else {
        return ".file-row { font-size: 0.92em; }\n\
                listview.transcript, .pinned-prompt { font-size: 0.92em; }\n\
                listview.transcript label.monospace, .permission-card label.monospace, \
                .permission-card textview.diff-side, \
                listview.transcript textview.diff-side { font-size: 0.9em; }\n\
                listview.transcript label.step-summary.monospace { font-size: 0.82em; }\n"
            .to_string();
    };
    let body = tree_font_px(px);
    let (caption, code) = transcript_font_px(px);
    format!(
        ".file-row {{ font-size: {body}px; }}\n\
         listview.transcript, .pinned-prompt {{ font-size: {body}px; }}\n\
         listview.transcript .caption, .pinned-prompt .caption {{ font-size: {caption}px; }}\n\
         listview.transcript label.monospace, .permission-card label.monospace, \
         .permission-card textview.diff-side, \
         listview.transcript textview.diff-side {{ font-size: {code}px; }}\n\
         listview.transcript label.step-summary.monospace {{ font-size: {caption}px; }}\n"
    )
}

/// The transcript's caption and code sizes, from the desktop's: the 82% a
/// libadwaita caption is and the 90% code is, of the body's 92%, each to
/// the NEAREST whole pixel — they were 11.06px and 12.14px by default, so
/// the nearest is the size they already looked; only the body rounds up,
/// for the line its pitch is built on.
fn transcript_font_px(desktop_px: f64) -> (i32, i32) {
    let body = desktop_px * 0.92;
    ((body * 0.82).round() as i32, (body * 0.9).round() as i32)
}

/// The file listing's and the transcript's body size: 92% of the
/// desktop's, rounded UP to a whole pixel, so the listing keeps the 17px
/// line its 23px pitch is built on; 13px gave a 16px line.
fn tree_font_px(desktop_px: f64) -> i32 {
    // The epsilon keeps a size that is whole already from rounding up past
    // itself on a float's last digit.
    (desktop_px * 0.92 - 1e-6).ceil() as i32
}

/// The search's colours (SEARCH.md): one hue, `palette::SEARCH_FILL`, in
/// the shades `palette.rs` names — the wash under a results listing, the
/// tint behind a count badge and a lit transcript row, the ink the count
/// and the progress rules are drawn in. The wash is 11% in both schemes:
/// measured the way the away wash was, that is +4.6 L* on the dark window
/// and −4.9 on the light, the same step the purple takes, so only the ink
/// changes with the scheme. Solid fills (the selected hit, a tab's badge)
/// are handed to widgets by `palette::hit_background`.
///
/// The search box itself wears the hue always, query or none — the field
/// is the hue's source, and the colour is seen to flow from it to the
/// answers (David, 2026-09-06: "Make the search box always have the
/// search color scheme, as if saying, 'Typing here makes this color flow
/// to other parts of the IDE in the form of results'"). Its fill is the
/// hue at the strength that makes it as much a field as a stock entry is
/// (a stock entry is currentColor at 10%, +9.3 L* on the dark header bar
/// and −8.9 on the light; teal at 26% and 20% land on the same steps),
/// and its glyphs and focus ring are the ink.
fn search_css(dark: bool) -> String {
    let fill = crate::palette::SEARCH_FILL;
    let ink = crate::palette::search_ink(dark);
    let bg = crate::palette::hit_background(dark);
    let fg = crate::palette::hit_foreground(dark);
    // Every alpha and mix below is a way of asking for a quantity of
    // COLOUR, and each is measured against what the teal it replaced was
    // doing — but on CHROMA, not on lightness.
    //
    // Matching lightness was the first attempt and it was wrong. Purple is
    // both darker and far more saturated than teal, so an alpha that put
    // the box on teal's lightness step gave it three times teal's
    // colourfulness: the fill's chroma jumped +29.8 where teal's was +9.0,
    // and the box read as a slab of purple (David, 2026-09-08: "the purple
    // for the search bar needs to be way more muted"). Lightness is how
    // strong a tint looks against its ground; chroma is how LOUD it looks,
    // and a hue's loudness is what "muted" is about.
    //
    // So each of these lands on the chroma step its teal produced,
    // measured in CIELAB against the ground it sits on — the header bar for
    // the box, the window for the rest.
    // The one that comes out the same in both schemes: purple's chroma
    // step per unit alpha happens to be close enough on the header bar's
    // two grounds that the match lands on one number. Stated once rather
    // than as a branch whose arms agree.
    let field = "0.12";
    let listening = if dark { "0.23" } else { "0.32" };
    let wash = if dark { "5%" } else { "7%" };
    let hit = if dark { "0.12" } else { "0.15" };
    let badge = if dark { "0.09" } else { "0.12" };
    format!(
        ".search-box entry.search {{ background-color: alpha({fill}, {field}); }}\n\
         .search-box entry.search image {{ color: {ink}; }}\n\
         /* The two toggles before the box shape its query, so they wear \
            its hue: pressed, the field's own fill and ink; released, \
            the ink alone (David, 2026-09-23: \"These buttons should use \
            the search purple color scheme\"). */\n\
         .search-box button.search-toggle {{ color: {ink}; }}\n\
         .search-box button.search-toggle:checked {{ \
           background-color: alpha({fill}, {field}); }}\n\
         .search-box button.search-toggle:checked:hover {{ \
           background-color: alpha({fill}, {listening}); }}\n\
         .search-box entry.search:focus-within {{ outline-color: {ink}; }}\n\
         /* Ctrl+F (or Start) held: the box is listening, and says so in \
            the hue's solid shade until the words replace the query. */\n\
         .search-box entry.search.listening {{ background-color: alpha({fill}, {listening}); \
           outline: 2px solid {ink}; outline-offset: -2px; }}\n\
         .results-panel {{ background-color: \
           color-mix(in srgb, {fill} {wash}, @window_bg_color); }}\n\
         .hit-badge {{ background-color: alpha({fill}, {badge}); color: {ink}; }}\n\
         .search-summary, .tab-key {{ color: {ink}; }}\n\
         /* The Tab strip's row under the title bar (search.rs): the \
            search's own wash, so it reads as the search's and not as a \
            notice, and a hairline under it where the window begins. */\n\
         .search-stops-bar {{ padding: 5px 12px; background-color: \
           color-mix(in srgb, {fill} {wash}, @window_bg_color); \
           box-shadow: inset 0 -1px alpha(@window_fg_color, 0.08); }}\n\
         /* The Tab strip (search.rs): the stop the search is on wears the \
            hue solid, as the one selected hit does; a stop with nothing \
            fades but keeps its place. An empty section's banner title \
            wears the same solid while the stop is on it. */\n\
         .tab-stop.tab-stop-current {{ background-color: {bg}; color: {fg}; }}\n\
         .tab-stop.tab-stop-empty {{ opacity: 0.55; }}\n\
         .tab-stop.tab-stop-empty.tab-stop-current {{ opacity: 1; }}\n\
         .results-title {{ border-radius: 6px; padding: 1px 6px; margin-left: -6px; }}\n\
         .results-current {{ background-color: {bg}; color: {fg}; }}\n\
         /* The row the listing is ON wears the same solid the lit banner \
            does, rather than the theme's own selection: one hue for here \
            is your answer, whether that answer is a row or a section with \
            none of them (David, 2026-09-08 — use the same pink that \
            highlights the files-by-meaning banner to highlight results in \
            listings when they are focused). */\n\
         .results-list > row:selected {{ background-color: {bg}; color: {fg}; }}\n\
         .results-list > row:selected label {{ color: {fg}; opacity: 1; }}\n\
         .search-hit {{ background-color: alpha({fill}, {hit}); }}\n\
         levelbar.search-rule block {{ background-color: {ink}; }}"
    )
}

/// The release the probe's guest image indicator names: the pinned one,
/// so the shot reads as this build would.
pub const GUEST_RELEASE_FOR_PROBE: &str = taste_devcontainer::guest::RELEASE;

fn open_workspace(app: &adw::Application, root: std::path::PathBuf) {
    // Recent folders are the desktop's recents — no custom list. Proper URI
    // escaping matters (spaces, unicode) so the entry stays clickable.
    // Probe instances (TASTE_PROBE_CHECK) leave no footprint, recents
    // included.
    if std::env::var("TASTE_PROBE_CHECK").is_err() {
        if let Ok(uri) = glib::filename_to_uri(&root, None) {
            gtk::RecentManager::default().add_item(&uri);
        }
    }
    // The auth proxy comes up here, before anything can ask about it.
    //
    // It has to be started from the runtime, and almost every *reader* of
    // it is on this thread instead — the console's spend and quota gauges,
    // the channel's hosting probe, a chat composing a spawn. Starting it at
    // the one place that owns the runtime, once per workspace, is what
    // keeps those readers pure reads.
    //
    // The root goes with it because the credential is this project's: the
    // proxy reads a file keyed by the folder being opened and falls back
    // to no machine-wide one, so opening a second project authenticates
    // nothing (`taste_authproxy::credentials`).
    //
    // A keeper serving this folder while no window was open
    // (`taste_serve::keeper`) is asked to stand down first, through its
    // request file: it lets the folder's lock go at once, so this window
    // supervises, and drains while this window attaches — its agents' next
    // requests come here. Only one that does not let go is stopped through
    // systemd.
    // Off this thread, the application held meanwhile; a probe leaves
    // every keeper alone.
    if std::env::var("TASTE_PROBE_CHECK").is_ok() {
        taste_serve::start_auth_proxy(runtime::runtime().handle(), &root);
        window::build_window(app, root).present();
        return;
    }
    let hold = app.hold();
    let app = app.clone();
    glib::spawn_future_local(async move {
        let asked = root.clone();
        let stood = runtime::runtime()
            .spawn_blocking(move || {
                taste_serve::keeper::stand_down(&asked, std::time::Duration::from_secs(15))
            })
            .await
            .unwrap_or_default();
        if !stood.units.is_empty() {
            tracing::info!(
                "asked the keeper to stand down: {}{}",
                stood.units.join(", "),
                if stood.stopped {
                    " (it did not let the folder go, and was stopped)"
                } else {
                    ""
                }
            );
        }
        taste_serve::start_auth_proxy(runtime::runtime().handle(), &root);
        window::build_window(&app, root).present();
        drop(hold);
    });
}

/// The title bar's new-window button and Ctrl+O: another window, at
/// once, which asks for its folder with the desktop's chooser — the one a
/// launch from the desktop gets (David, 2026-10-20: "immediately open a new
/// IDE that — in the new IDE — asks what folder to open"). It replaces the
/// chooser this window opened first and a window started on its answer
/// (2026-10-06). A window on a folder is a PROCESS of its own, as every
/// folder is (`NON_UNIQUE`, in `main`): its log, its auth proxy, and its
/// pool are the process's.
pub(crate) fn open_new_window(toasts: &adw::ToastOverlay) {
    let toasts = toasts.clone();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("new-window".into())
        .spawn(move || match launch_window(None) {
            Ok(mut child) => {
                let _ = sender.send(Ok(()));
                // Waited on so it is reaped when it closes; this thread
                // is all this window keeps of it.
                let _ = child.wait();
            }
            Err(e) => {
                let _ = sender.send(Err(e));
            }
        })
        .ok();
    glib::spawn_future_local(async move {
        if let Ok(Err(e)) = receiver.await {
            toasts.add_toast(adw::Toast::new(&format!(
                "Could not open a new window: {e}"
            )));
        }
    });
}

/// Asks the window it starts for its folder, whatever terminal it has:
/// the chooser rather than the working directory.
const CHOOSE_FOLDER: &str = "--choose-folder";

/// `taste-ide <folder>` — or, with no folder, `taste-ide --choose-folder`,
/// which asks — this same binary, as a process the user's terminal does
/// not own: its own process group, so a Ctrl+C meant for the window that
/// was started from a shell does not take this one with it. The
/// bootstrap's host-side opener goes along, since `main` took it out of
/// the environment the child would otherwise inherit it from.
fn launch_window(folder: Option<&std::path::Path>) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new(taste_core::program::own_program()?);
    match folder {
        Some(folder) => command.arg(folder),
        None => command.arg(CHOOSE_FOLDER),
    };
    command.stdin(std::process::Stdio::null()).process_group(0);
    if let Some((dir, token)) = host_open_channel() {
        command
            .env("TASTE_HOST_OPEN_DIR", dir)
            .env("TASTE_HOST_OPEN_TOKEN", token);
    }
    command.spawn()
}

/// How many runs' app logs are kept: the newest, by the start time in
/// their names.
const APP_LOGS_KEPT: usize = 10;

/// This process's app log, at `$XDG_STATE_HOME/taste-ide/logs/
/// app-<start>-<pid>.log` — one file per run, since every window on every
/// folder is a process of its own and one shared file would interleave
/// them. Older runs past [`APP_LOGS_KEPT`] are removed, off this thread.
fn keep_app_log_on_disk() {
    let Some(dir) = taste_core::environment::environments_base()
        .parent()
        .map(|base| base.join("logs"))
    else {
        return;
    };
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let path = dir.join(format!("app-{started}-{}.log", std::process::id()));
    let Some(file) = taste_core::logfile::LogFile::open(&path) else {
        return;
    };
    file.line(&format!(
        "--- taste-ide {} (pid {})",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    ));
    taste_core::app_log::keep_on_disk(file);
    std::thread::spawn(move || {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut runs: Vec<std::path::PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("app-") && name.contains(".log"))
            })
            .collect();
        // Same-width seconds, so the names sort as the starts do; a
        // rotated `.log.1` sorts beside its own run.
        runs.sort();
        let mut starts: Vec<String> = runs
            .iter()
            .filter_map(|path| {
                path.file_name()?
                    .to_str()?
                    .split('.')
                    .next()
                    .map(String::from)
            })
            .collect();
        starts.dedup();
        let keep = starts.len().saturating_sub(APP_LOGS_KEPT);
        let old: std::collections::HashSet<&String> = starts[..keep].iter().collect();
        for path in &runs {
            let run = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.split('.').next())
                .map(String::from);
            if run.is_some_and(|run| old.contains(&run)) {
                let _ = std::fs::remove_file(path);
            }
        }
    });
}

async fn taste_mcp_bridge(socket: &std::path::Path) -> anyhow::Result<()> {
    taste_mcp::stdio_bridge(socket).await
}

/// Mirrors every tracing event into `taste_core::app_log`, next to the
/// GLib messages, so `ide_app_log` is the one place an agent looks.
struct AppLogLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for AppLogLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        use std::fmt::Write;
        struct Collector(String);
        impl tracing::field::Visit for Collector {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    let _ = write!(self.0, "{value:?}");
                } else {
                    let _ = write!(self.0, " {}={:?}", field.name(), value);
                }
            }
        }
        let mut collector = Collector(String::new());
        event.record(&mut collector);
        taste_core::app_log::push(
            event.metadata().level().as_str(),
            event.metadata().target(),
            &collector.0,
        );
    }
}

#[cfg(test)]
mod tree_font_tests {
    #[test]
    fn the_listing_size_is_the_desktops_on_a_whole_pixel() {
        // Adwaita Sans 11 at 96 DPI: 14.67px, of which 92% is 13.49.
        assert_eq!(super::tree_font_px(11.0 * 96.0 / 72.0), 14);
        // The same at 125% text scaling.
        assert_eq!(super::tree_font_px(11.0 * 120.0 / 72.0), 17);
        // Whole already stays whole.
        assert_eq!(super::tree_font_px(25.0), 23);
    }

    #[test]
    fn the_transcripts_captions_and_code_are_their_nearest_whole_pixel() {
        // 11.06px and 12.14px at Adwaita Sans 11 and 96 DPI.
        assert_eq!(super::transcript_font_px(11.0 * 96.0 / 72.0), (11, 12));
        // 13.83px and 15.18px at 125% text scaling.
        assert_eq!(super::transcript_font_px(11.0 * 120.0 / 72.0), (14, 15));
    }
}

#[cfg(test)]
mod unallocated_widget_tests {
    use gtk::prelude::*;

    #[test]
    fn the_warning_is_placed_in_the_widget_tree() {
        crate::gtk_test::on_gtk_thread("unallocated widget: no display — skipped", || {
            let bar = gtk::LevelBar::new();
            bar.add_css_class("gauge");
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            row.set_widget_name("quota");
            row.append(&bar);
            let message = format!(
                "Trying to snapshot GtkLevelBar {:p} without a current allocation",
                bar.upcast_ref::<gtk::Widget>().as_ptr()
            );
            assert_eq!(
                super::unallocated_widget_place(&message).as_deref(),
                Some("GtkLevelBar[levelbar].horizontal.continuous.gauge < GtkBox[box].horizontal #quota")
            );
            assert_eq!(
                super::unallocated_widget_place("Trying to snapshot a thing"),
                None
            );
        });
    }
}
