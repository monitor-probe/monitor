//! Logging for failures that repeat for as long as their cause lasts.

use std::fmt::{Debug, Display};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

/// How often a failure that keeps repeating is warned of again.
pub const REMINDER: Duration = Duration::from_secs(3600);

/// How long failures must stay away before a success ends their run. With
/// descriptors nearly exhausted, accepts fail and succeed by turns; ended by
/// each success, every run would open with a warning, and the log would gain a
/// warning and an info line for each failure.
pub const SETTLED: Duration = Duration::from_secs(60);

/// One kind of failure that can repeat every second while its cause lasts: a
/// full disk fails every commit, descriptors run out fail every accept, and
/// anyone can send a sign-in callback. A warning each time would be up to
/// 86 400 journal lines a day.
///
/// Warned of when it starts, when the kind of error changes and once every
/// [`REMINDER`] while it lasts, each time with how many failed since it
/// started; the repeats in between go to debug. The first success [`SETTLED`]
/// after the last failure ends the run, logged at info with the same count.
pub struct Recurring {
    /// What failed, as the log names it.
    what: &'static str,
    run: Mutex<Option<Run>>,
}

/// Failures with no settled success between them.
struct Run {
    since: Instant,
    last: Instant,
    failures: u64,
    /// The kind last warned of, and when.
    warned: Option<(String, Instant)>,
}

impl Recurring {
    pub const fn new(what: &'static str) -> Self {
        Self { what, run: Mutex::new(None) }
    }

    /// Logs a failure. `kind` tells failures apart: an error code, not its
    /// text, which can differ from one repeat to the next. Returns whether it
    /// was warned of.
    pub fn failed(&self, kind: impl Debug, error: impl Display) -> bool {
        let now = Instant::now();
        let kind = format!("{kind:?}");
        let mut run = self.run.lock().unwrap_or_else(|e| e.into_inner());
        let run = run.get_or_insert(Run { since: now, last: now, failures: 0, warned: None });
        run.failures += 1;
        run.last = now;
        if run.warned.as_ref().is_some_and(|(last, at)| *last == kind && at.elapsed() < REMINDER) {
            debug!("{} failed: {error:#}", self.what);
            return false;
        }
        warn!(
            "{} failed ({} in a row over {} s): {error:#}; repeats are logged at debug, with a warning each hour",
            self.what,
            run.failures,
            run.since.elapsed().as_secs()
        );
        run.warned = Some((kind, now));
        true
    }

    /// Ends the run of failures, if one is under way and its last failure is
    /// [`SETTLED`] past. Returns whether it ended one.
    pub fn succeeded(&self) -> bool {
        let mut run = self.run.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ended) = run.take_if(|run| run.last.elapsed() >= SETTLED) else {
            return false;
        };
        info!(
            "{} succeeded again, after {} failures over {} s",
            self.what,
            ended.failures,
            ended.last.duration_since(ended.since).as_secs()
        );
        true
    }

    /// Failures in the run under way.
    #[cfg(test)]
    pub fn failures(&self) -> u64 {
        self.run.lock().unwrap().as_ref().map_or(0, |run| run.failures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Moves the run's clocks back by `by`, as if that long had passed.
    fn age(failure: &Recurring, by: Duration) {
        let mut run = failure.run.lock().unwrap();
        let run = run.as_mut().unwrap();
        run.last -= by;
        if let Some((_, at)) = &mut run.warned {
            *at -= by;
        }
    }

    #[test]
    fn a_repeat_is_warned_of_when_its_kind_changes_and_once_an_hour() {
        let failure = Recurring::new("a test");
        assert!(failure.failed(1, "first"), "the first is warned of");
        assert!(!failure.failed(1, "again"), "a repeat is not");
        assert!(failure.failed(2, "another kind"), "nor hidden behind a different one");
        assert!(!failure.failed(2, "again"));
        age(&failure, REMINDER);
        assert!(failure.failed(2, "an hour on"), "an hour on, it is warned of again");
        assert_eq!(failure.failures(), 5);
    }

    #[test]
    fn only_a_settled_success_ends_a_run() {
        let failure = Recurring::new("a test");
        assert!(!failure.succeeded(), "no run, nothing to end");
        assert!(failure.failed(1, "first"));
        assert!(!failure.succeeded(), "a success between failures does not end the run");
        assert!(!failure.failed(1, "again"), "so the next failure is not warned of afresh");
        age(&failure, SETTLED);
        assert!(failure.succeeded(), "a success a while after the last failure ends it");
        assert!(!failure.succeeded(), "once");
        assert_eq!(failure.failures(), 0);
        assert!(failure.failed(1, "first"), "a new run is warned of afresh");
    }
}
