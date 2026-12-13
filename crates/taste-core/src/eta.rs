//! How long is left, said honestly (David, 2026-12-13: "I want progress
//! and a countdown, not just elapsed time. Apply this to other steps as
//! much as reasonable"): an estimate that ticks down with the clock
//! between readings and leans toward each new one rather than jumping to
//! it, and the words for it. A step with no basis for one says nothing
//! here; its caller keeps the elapsed time instead, since a made-up number
//! is worse than none.

use std::time::{Duration, Instant};

/// How quickly a shown estimate leans toward a new one: most of the way in
/// about this long. One reading's noise — a small repository that took a
/// while, a stalled second of a download — moves it a little; a trend
/// moves it all the way.
const SETTLE: Duration = Duration::from_secs(10);

/// The furthest a step measured against the clock is drawn: it is done
/// when it says so, never because the clock says it should be.
pub const HELD_SHORT: f64 = 0.95;

/// A time left, as shown: ticking down with the clock, and pulled toward
/// each new estimate over [`SETTLE`].
#[derive(Debug, Clone, Default)]
pub struct Countdown {
    shown: Option<(Instant, f64)>,
}

impl Countdown {
    /// A new estimate of what is left, taken at `now`; what to show.
    pub fn observe(&mut self, now: Instant, estimate: Duration) -> Duration {
        let raw = estimate.as_secs_f64();
        let next = match self.shown {
            None => raw,
            Some((at, shown)) => {
                let dt = now.saturating_duration_since(at).as_secs_f64();
                let ticked = (shown - dt).max(0.0);
                let lean = 1.0 - (-dt / SETTLE.as_secs_f64()).exp();
                ticked + lean * (raw - ticked)
            }
        };
        self.shown = Some((now, next));
        Duration::from_secs_f64(next.max(0.0))
    }

    /// What was shown last, ticked down to `now`; `None` before any
    /// estimate.
    pub fn left(&self, now: Instant) -> Option<Duration> {
        self.shown.map(|(at, shown)| {
            let dt = now.saturating_duration_since(at).as_secs_f64();
            Duration::from_secs_f64((shown - dt).max(0.0))
        })
    }
}

/// Work that took `last` the last time, `elapsed` into it now: how far
/// along that puts it, held short of done ([`HELD_SHORT`]), and what is
/// left of it — `None` once it has run past the last time, when there is
/// no honest number left to give.
pub fn against_last(elapsed: Duration, last: Duration) -> (f64, Option<Duration>) {
    if last.is_zero() {
        return (0.0, None);
    }
    let fraction = (elapsed.as_secs_f64() / last.as_secs_f64()).min(HELD_SHORT);
    (
        fraction,
        last.checked_sub(elapsed).filter(|left| !left.is_zero()),
    )
}

/// What is left, in words: "about 3 min left", "about 40 s left" — in
/// fives below a minute and a half, since a guess counted down a second at
/// a time reads as more precise than it is — and "a few seconds left".
pub fn left_words(left: Duration) -> String {
    let secs = left.as_secs_f64();
    if secs >= 90.0 {
        format!("about {} min left", (secs / 60.0).ceil() as u64)
    } else if secs >= 10.0 {
        format!("about {} s left", (secs / 5.0).ceil() as u64 * 5)
    } else {
        "a few seconds left".to_string()
    }
}

/// A duration as a step's words say it: `41 s`, `3 min`, `3 min 2 s`.
pub fn duration_words(took: Duration) -> String {
    let secs = took.as_secs().max(1);
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shown time ticks down with the clock, and a new estimate pulls
    /// it over seconds rather than at once.
    #[test]
    fn a_countdown_ticks_and_leans() {
        let start = Instant::now();
        let mut countdown = Countdown::default();
        assert_eq!(countdown.left(start), None);
        let first = countdown.observe(start, Duration::from_secs(100));
        assert_eq!(first.as_secs(), 100);
        let later = start + Duration::from_secs(5);
        assert_eq!(countdown.left(later).unwrap().as_secs(), 95);
        // A reading of twice as long, five seconds on: moved toward it,
        // nowhere near all the way.
        let leaned = countdown.observe(later, Duration::from_secs(200));
        assert!(
            leaned.as_secs() > 95 && leaned.as_secs() < 150,
            "{leaned:?}"
        );
        // Held there — the estimates counting down with the clock, as a
        // true one does — it gets there.
        let mut at = later;
        for second in 1..=60 {
            at += Duration::from_secs(1);
            countdown.observe(at, Duration::from_secs(200 - second));
        }
        let left = countdown.left(at).unwrap().as_secs_f64();
        assert!((left - 140.0).abs() < 2.0, "{left}");
        // Never below nothing.
        assert_eq!(
            countdown.left(at + Duration::from_secs(1000)),
            Some(Duration::ZERO)
        );
    }

    /// Against the last time: held short of done, and no number at all
    /// once past it.
    #[test]
    fn the_last_time_is_a_ceiling_not_a_promise() {
        let (half, left) = against_last(Duration::from_secs(60), Duration::from_secs(120));
        assert!((half - 0.5).abs() < 1e-9);
        assert_eq!(left, Some(Duration::from_secs(60)));
        let (held, left) = against_last(Duration::from_secs(119), Duration::from_secs(120));
        assert!(held <= HELD_SHORT);
        assert_eq!(left, Some(Duration::from_secs(1)));
        let (over, left) = against_last(Duration::from_secs(400), Duration::from_secs(120));
        assert!(over <= HELD_SHORT);
        assert_eq!(left, None);
        assert_eq!(
            against_last(Duration::from_secs(3), Duration::ZERO),
            (0.0, None)
        );
    }

    #[test]
    fn the_words_round_up() {
        assert_eq!(left_words(Duration::from_secs(181)), "about 4 min left");
        assert_eq!(left_words(Duration::from_secs(90)), "about 2 min left");
        assert_eq!(left_words(Duration::from_secs(41)), "about 45 s left");
        assert_eq!(left_words(Duration::from_secs(10)), "about 10 s left");
        assert_eq!(left_words(Duration::from_secs(4)), "a few seconds left");
        assert_eq!(duration_words(Duration::from_secs(41)), "41 s");
        assert_eq!(duration_words(Duration::from_secs(180)), "3 min");
        assert_eq!(duration_words(Duration::from_secs(182)), "3 min 2 s");
    }
}
