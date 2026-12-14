//! Asking an agent for a turn without stopping it.
//!
//! ACP's own prompt waits for the turn under way to end (`crate::queued`),
//! and its one way to end one sooner is to cancel it, which throws away the
//! step in hand. An agent that offers the steering extension
//! (`_session/steering`, advertised in its `initialize` as
//! `_meta.steering.supported`) takes a message INTO the running turn
//! instead, at its next step; the pinned Claude Code adapter does, and for
//! it nothing waits and nothing here is needed (`taste_acp::session`'s
//! steer, David, 2026-12-14). For every other agent: agents here do nearly
//! all their work through the IDE's own tools, so the IDE asks through
//! those. The user's Ask for a Turn on a queued message marks the
//! environment, and the next result of one of its tools carries [`NOTE`] —
//! once — asking the agent to finish its step and end the turn (David,
//! 2026-10-11: "is there any way to nudge the agent to let it know I need a
//! turn?").
//!
//! A message for the agent is also what every wait in the IDE's tools wakes
//! for — the `wait` tool, a task's run, a command's output — so an agent
//! waiting on a build hears the user at once rather than at the end of its
//! sleep (David, 2026-10-17: "The user sending a message should implicitly
//! be something the agent waits on and activates for if in any wait
//! loop"). A message waiting behind the turn wakes every wait until the
//! turn ends, since ending the turn is how it arrives; one steered into the
//! turn wakes the waits under way when it went in ([`Nudges::steered`]),
//! once, since it reaches the agent beside the result of the wait it ends.
//!
//! Workspace-wide and a handle, like the standing answers: the chat pane
//! asks on the GTK thread and the MCP server delivers from tokio.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tracing_mutex::stdsync::Mutex;

use crate::environment::EnvironmentId;

/// What a nudged agent's next tool result ends with.
pub const NOTE: &str = "[The user has a message waiting for you. Finish the step you are on, \
                        then end your turn so it can be sent.]";

/// What a wait that a message ended says, in place of what it waited for.
/// Never "end your turn" alone: an agent that steers has the message beside
/// this very result, and Claude Code, told to end its turn, answered the
/// user's question and stopped the work it was waiting on (2026-11-15;
/// David: "This is not good behavior"). A message is something to answer,
/// not an order to stop; the turn ends only for an agent the message has
/// not reached, since ending it is the one way the message can arrive.
pub const WOKEN: &str = "The user sent you a message while you waited. If it is beside this \
                         result, answer it and carry on with your work, unless it asks you to \
                         stop. If it is not, end your turn: it arrives as your next prompt.";

#[derive(Debug, Default)]
struct Inner {
    /// Asked for a turn, and not yet told.
    asked: BTreeSet<EnvironmentId>,
    /// A message waiting behind the running turn.
    waiting: BTreeSet<EnvironmentId>,
    /// How many messages have been steered into each environment's turns.
    steered: BTreeMap<EnvironmentId, u64>,
}

/// The environments whose agent has a message waiting, and those whose
/// agent has been asked for a turn and not yet told.
#[derive(Debug, Clone, Default)]
pub struct Nudges(Arc<Mutex<Inner>>);

impl Nudges {
    /// Ask `env`'s agent for a turn, at its next tool result.
    pub fn ask(&self, env: &EnvironmentId) {
        self.0.lock().unwrap().asked.insert(env.clone());
    }

    /// Take the ask back, told or not, and the message with it: the turn
    /// it was for has ended, and the message has gone.
    pub fn withdraw(&self, env: &EnvironmentId) {
        let mut inner = self.0.lock().unwrap();
        inner.asked.remove(env);
        inner.waiting.remove(env);
    }

    /// Whether `env`'s agent is waiting to be told.
    pub fn is_asked(&self, env: &EnvironmentId) -> bool {
        self.0.lock().unwrap().asked.contains(env)
    }

    /// Whether to tell `env`'s agent now; true once per ask.
    pub fn take(&self, env: &EnvironmentId) -> bool {
        self.0.lock().unwrap().asked.remove(env)
    }

    /// A message is waiting for `env`'s agent behind its turn.
    pub fn message_waiting(&self, env: &EnvironmentId) {
        self.0.lock().unwrap().waiting.insert(env.clone());
    }

    /// Whether a wait of `env`'s agent should end now: a message is
    /// waiting, or the user asked for a turn.
    pub fn should_wake(&self, env: &EnvironmentId) -> bool {
        let inner = self.0.lock().unwrap();
        inner.waiting.contains(env) || inner.asked.contains(env)
    }

    /// A message went into the turn of `env`'s agent (`_session/steering`):
    /// the agent takes it at its next step, which a wait under way now is
    /// holding back, so every such wait ends ([`Self::steers`]). A wait
    /// begun after it is not ended by it.
    pub fn steered(&self, env: &EnvironmentId) {
        *self
            .0
            .lock()
            .unwrap()
            .steered
            .entry(env.clone())
            .or_default() += 1;
    }

    /// How many messages have gone into the turns of `env`'s agent: a wait
    /// notes it as it begins, and ends when it moves.
    pub fn steers(&self, env: &EnvironmentId) -> u64 {
        self.0
            .lock()
            .unwrap()
            .steered
            .get(env)
            .copied()
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ask_is_told_once_and_can_be_taken_back() {
        let nudges = Nudges::default();
        let env = EnvironmentId::parse("i-0004").unwrap();
        let other = EnvironmentId::parse("i-0005").unwrap();
        assert!(!nudges.take(&env));
        nudges.ask(&env);
        assert!(nudges.is_asked(&env));
        assert!(!nudges.take(&other));
        assert!(nudges.take(&env));
        assert!(!nudges.take(&env), "once");
        nudges.ask(&env);
        nudges.clone().withdraw(&env);
        assert!(!nudges.take(&env), "a clone is the same handle");
    }

    /// A waiting message wakes a wait whether or not a turn was asked for,
    /// and goes with the turn it waited behind.
    #[test]
    fn a_message_waiting_wakes_any_wait_until_its_turn_ends() {
        let nudges = Nudges::default();
        let env = EnvironmentId::parse("i-0004").unwrap();
        assert!(!nudges.should_wake(&env));
        nudges.message_waiting(&env);
        assert!(nudges.should_wake(&env));
        assert!(!nudges.take(&env), "a message alone is not an ask");
        nudges.withdraw(&env);
        assert!(!nudges.should_wake(&env));
        nudges.ask(&env);
        assert!(nudges.should_wake(&env));
    }

    /// A steered message is counted per environment, and is not a message
    /// waiting: what wakes on it is a wait that noted the count before.
    #[test]
    fn a_steered_message_moves_its_environments_count_alone() {
        let nudges = Nudges::default();
        let env = EnvironmentId::parse("i-0004").unwrap();
        let other = EnvironmentId::parse("i-0005").unwrap();
        let before = nudges.steers(&env);
        nudges.steered(&env);
        assert_ne!(nudges.steers(&env), before);
        assert_eq!(nudges.steers(&other), 0);
        assert!(!nudges.should_wake(&env), "nothing waits behind the turn");
    }
}
