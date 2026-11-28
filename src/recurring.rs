//! Logging for failures that repeat for as long as their cause lasts.

use std::fmt::{Debug, Display};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

/// How often a failure that keeps repeating is warned of again.
pub const REMINDER: Duration = Duration::from_secs(3600);

/// One kind of failure that can repeat every second while its cause lasts: a
/// full disk fails every commit, descriptors run out fail every accept, and
/// anyone can send a sign-in callback. A warning each time would be up to
/// 86 400 journal lines a day.
///
/// Warned of when it starts, when the kind of error changes and once every
/// [`REMINDER`] while it lasts, each time with how many failed since it
/// started; the repeats in between go to debug. The first success after it
/// is logged at info with the same count.
pub struct Recurring {
    /// What failed, as the log names it.
    what: &'static str,
    run: Mutex<Option<Run>>,
}

/// Failures one after another, with no success between them.
struct Run {
    since: Instant,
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
        let run = run.get_or_insert(Run { since: now, failures: 0, warned: None });
        run.failures += 1;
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

    /// Ends a run of failures, if one is under way. Returns whether one was.
    pub fn succeeded(&self) -> bool {
        let Some(run) = self.run.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return false;
        };
        info!(
            "{} succeeded again, after {} failures in a row over {} s",
            self.what,
            run.failures,
            run.since.elapsed().as_secs()
        );
        true
    }

    /// Failures since the last success.
    #[cfg(test)]
    pub fn failures(&self) -> u64 {
        self.run.lock().unwrap().as_ref().map_or(0, |run| run.failures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeat_is_warned_of_when_its_kind_changes_and_once_an_hour() {
        let failure = Recurring::new("a test");
        assert!(failure.failed(1, "first"), "the first is warned of");
        assert!(!failure.failed(1, "again"), "a repeat is not");
        assert!(failure.failed(2, "another kind"), "nor hidden behind a different one");
        assert!(!failure.failed(2, "again"));
        // As if the last warning were an hour old.
        if let Some((_, at)) = &mut failure.run.lock().unwrap().as_mut().unwrap().warned {
            *at -= REMINDER;
        }
        assert!(failure.failed(2, "an hour on"), "an hour on, it is warned of again");
        assert_eq!(failure.failures(), 5);

        assert!(failure.succeeded(), "a success ends the run");
        assert!(!failure.succeeded(), "and only one is logged");
        assert_eq!(failure.failures(), 0);
        assert!(failure.failed(1, "first"), "a new run is warned of afresh");
    }
}
