//! `/Trips/plan?results=options&count=` (2026-12-29, DS-1223): what keeps
//! such a request within bounds. `trip_planner::compare` finds the options.
//!
//! It runs the searches of a request with no `count`, then up to 24 more. No
//! more start once a pass has run for its budget
//! (`TRIP_PLAN_COMPARE_BUDGET_MS`), so with none to spare the answer is what
//! it would be with no `count`. None at all start once the client is gone
//! ([`CancelOnDrop`]). A pass is one date's plan, or a live re-plan of it.
//! `data::trip_plan_slots` has how many run at once.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::NaiveDate;

use super::trip_planning_itinerary::TimeBound;

/// A pass's time budget, in milliseconds.
pub const BUDGET_ENV: &str = "TRIP_PLAN_COMPARE_BUDGET_MS";
/// Its default. Most passes take under half of it.
pub const DEFAULT_BUDGET_MS: u64 = 1500;

const CUT_SHORT_METRIC: &str = "api_trip_plan_compare_cut_short_total";

fn cut_short() -> metrics::Counter {
    metrics::counter!(ds_runtime::metrics::metric_name(CUT_SHORT_METRIC))
}

/// Registers the counter at 0. Call once the recorder is installed.
pub fn start() {
    cut_short().increment(0);
}

/// What a request asks for, shared by every pass it takes.
#[derive(Debug)]
pub struct Compare {
    pub count: usize,
    budget: Duration,
    /// The date and time the waits at a `TfL` stop were worked out for, and for
    /// how many minutes from there: no train past them fills the list.
    waits: Option<(NaiveDate, TimeBound, u32)>,
    cancelled: AtomicBool,
}

impl Compare {
    pub const fn new(
        count: usize,
        budget: Duration,
        waits: Option<(NaiveDate, TimeBound, u32)>,
    ) -> Self {
        Self {
            count,
            budget,
            waits,
            cancelled: AtomicBool::new(false),
        }
    }

    /// The same asked again to check the answer (`data::trip_plan_trim`), with
    /// no budget: time would make two passes differ.
    #[must_use]
    pub const fn for_check(&self) -> Self {
        Self::new(self.count, Duration::MAX, self.waits)
    }

    /// Starts a pass over `date`.
    pub fn pass(&self, date: NaiveDate) -> Pass<'_> {
        Pass {
            compare: self,
            deadline: Instant::now().checked_add(self.budget),
            until: self.waits_until(date),
        }
    }

    /// The end of the waits (arrive-by: their start), on `date`'s clock.
    fn waits_until(&self, date: NaiveDate) -> Option<u32> {
        let (asked_date, time, minutes) = self.waits?;
        let at = match time {
            TimeBound::DepartAfter(from) => i64::from(from) + i64::from(minutes),
            TimeBound::ArriveBy(by) => i64::from(by) - i64::from(minutes),
        };
        let days = date.signed_duration_since(asked_date).num_days();
        Some(u32::try_from(at - days * 1440).unwrap_or(0))
    }
}

/// One pass of a [`Compare`].
#[derive(Debug, Clone, Copy)]
pub struct Pass<'a> {
    compare: &'a Compare,
    deadline: Option<Instant>,
    /// No train past this fills the list.
    pub until: Option<u32>,
}

impl Pass<'_> {
    pub const fn count(&self) -> usize {
        self.compare.count
    }

    /// Whether the client is gone.
    pub fn cancelled(&self) -> bool {
        self.compare.cancelled.load(Ordering::Relaxed)
    }

    /// Whether to look for no more, asked only while there is room for more.
    pub fn stopped(&self) -> bool {
        self.cancelled() || self.deadline.is_some_and(|at| Instant::now() >= at)
    }

    /// Counts a pass that ended for want of time.
    pub fn finished(&self, found: usize) {
        if found < self.count() && !self.cancelled() && self.stopped() {
            cut_short().increment(1);
        }
    }
}

/// Held by the request's handler: once dropped, no pass starts another search.
#[derive(Debug)]
pub struct CancelOnDrop(pub Arc<Compare>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(3600);

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 29).expect("a date")
    }

    #[test]
    fn a_pass_stops_at_its_budget_or_when_the_client_is_gone() {
        assert!(Compare::new(5, Duration::ZERO, None).pass(date()).stopped());
        let compare = Arc::new(Compare::new(5, LONG, None));
        let pass = compare.pass(date());
        assert!(!pass.stopped() && !pass.cancelled());
        drop(CancelOnDrop(compare.clone()));
        assert!(pass.stopped() && pass.cancelled());
    }

    /// From 23:30, two hours on is 01:30: 25:30 on the 29th's clock.
    #[test]
    fn the_waits_end_on_each_dates_own_clock() {
        let until = |time, date| {
            let compare = Compare::new(5, LONG, Some((self::date(), time, 120)));
            compare.pass(date).until
        };
        let next = date().succ_opt().expect("a date");
        assert_eq!(until(TimeBound::DepartAfter(1410), date()), Some(1530));
        assert_eq!(until(TimeBound::DepartAfter(1410), next), Some(90));
        assert_eq!(until(TimeBound::ArriveBy(1500), date()), Some(1380));
        assert_eq!(until(TimeBound::ArriveBy(1500), next), Some(0));
        assert_eq!(Compare::new(5, LONG, None).pass(date()).until, None);
    }
}
