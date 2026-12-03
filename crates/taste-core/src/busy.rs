//! **Busy markers**: how something that knows it is working keeps its VM
//! up after the IDE has left.
//!
//! A local VM keeps running once the IDE is gone, and powers itself off
//! when its containers have been quiet for a while or the IDE has been
//! gone for hours, whichever comes first (`taste_devcontainer::provision`,
//! the guest's idle power-off; David, 2026-12-02: "let things continue
//! running while the IDE is detached"). Quiet is judged from the
//! containers' CPU, which is a heuristic, so what knows better says so
//! (David, 2026-12-02: "And 'gone quiet' uses a heuristic? Can we also ask
//! the agent?"): while a fresh marker exists, the VM is busy, whatever its
//! CPU.
//!
//! **A marker** is a regular file, any name, holding one line:
//!
//! ```text
//! <until> <reason>
//! ```
//!
//! `<until>` is a whole number of seconds on the guest's boot clock — the
//! first field of `/proc/uptime`, which a container reads the same as the
//! guest, and which no change of the wall clock moves — after which the
//! marker is stale and ignored, so a writer that crashed holds nothing up.
//! A writer refreshes its marker well inside that (every minute, for a
//! two-and-a-half-minute `until`), and removes it when it is done.
//! `<reason>` is a few words a person reads, the IDE's status of the VM
//! naming them as why it is kept up; it is cut to [`REASON_MAX`] characters
//! of letters, digits, spaces, and `._:/@()-`.
//!
//! **Where**: [`CONTAINER_DIR`] inside any running container of the VM —
//! where an agent and an IDE-started task run — or [`GUEST_DIR`] in the
//! guest itself. Neither holds a VM up past the ceiling after the IDE left;
//! markers bend only the quiet rule.
//!
//! Writers: the IDE's `task` wrapper, for every run it reports, and the
//! agent host (`taste_devcontainer::channel`), for each agent's turn while
//! it runs ([`TURN_PREFIX`]) and for each keep-awake lease an agent asks
//! for ([`LEASE_PREFIX`]), whose `until` is the lease's own end rather than
//! a refreshed one, at most [`LEASE_MAX_MINUTES`] ahead.

/// Where a container's markers are, inside it.
pub const CONTAINER_DIR: &str = "/tmp/taste-busy";

/// Where the guest's own markers are.
pub const GUEST_DIR: &str = "/run/taste-busy";

/// How long a marker a writer refreshes every [`REFRESH_SECS`] stays
/// fresh: two refreshes and a half, so one late refresh does not drop it.
pub const TTL_SECS: u64 = 150;

/// How often a writer refreshes its marker.
pub const REFRESH_SECS: u64 = 60;

/// The longest reason the guest keeps.
pub const REASON_MAX: usize = 80;

/// The longest keep-awake lease an agent may take, in minutes: the
/// shutdown policy's ceiling after the IDE left
/// (`taste_devcontainer::provision::DETACHED_CEILING`, eight hours), past
/// which no marker holds a VM up anyway.
pub const LEASE_MAX_MINUTES: u64 = 8 * 60;

/// The start of an agent turn's marker's name: the agent host writes
/// `<TURN_PREFIX><agent name>` while that agent's turn runs.
pub const TURN_PREFIX: &str = "agent-turn-";

/// The start of a keep-awake lease's marker's name:
/// `<LEASE_PREFIX><lease id>`.
pub const LEASE_PREFIX: &str = "keep-awake-";

/// A marker's line: fresh until `until` on the boot clock, for `reason`.
pub fn marker_line(until: u64, reason: &str) -> String {
    format!("{until} {}\n", clean_reason(reason))
}

/// `reason` as the guest keeps it: the characters it allows, at most
/// [`REASON_MAX`] of them.
pub fn clean_reason(reason: &str) -> String {
    reason
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || " ._:/@()-".contains(*c))
        .take(REASON_MAX)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_is_one_line_of_until_and_a_clean_reason() {
        assert_eq!(
            marker_line(1234, "task build (agent)"),
            "1234 task build (agent)\n"
        );
        assert_eq!(marker_line(5, "a\nb;rm -rf $HOME"), "5 abrm -rf HOME\n");
        assert_eq!(clean_reason(&"x".repeat(200)).len(), REASON_MAX);
    }
}
