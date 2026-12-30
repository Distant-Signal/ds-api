//! Trimmed searches (DS-1238, `trip_planner::trim`): a search skips the trains
//! it has no use for, and answers the same in a fraction of the time. Two
//! switches, both off by default, and neither needs the other:
//!
//! - `TRIP_PLAN_TRIM_ENABLED`: `/Trips/plan?results=departures` is answered with
//!   trimmed searches, its re-plans on later live times too. No other plan is
//!   ([`answers`]): `results=options` gains little by it, and some of its short
//!   searches take longer;
//! - `TRIP_PLAN_TRIM_CHECK_SAMPLE`, 0 to 1: that fraction of the
//!   `/Trips/plan` requests they change anything for ([`Kind`]) is planned
//!   twice more in the background, in full and trimmed, to see that the two
//!   are the same and what each took.
//!
//! A search finds the same either way, but a live answer can still differ from
//! the one it would have had: a request has one time budget
//! (`trip_plan_departures`), so quicker passes find more before it ends, and
//! leave time for a re-plan it would have gone without.
//!
//! **The check** starts after the response body is built. On the request's path
//! it costs a random number and a spawn, and it never changes, delays or fails
//! the response. It repeats the first search of the request's first date only,
//! on the graph and the live trains that had: not the re-plans on later live
//! times, nor the next date of `acrossMidnight`. It reads no database.
//!
//! **What it keeps** is counted below, and a log line for each `different`: its
//! [`Shape`], with no station, time or person. A search that panics is logged as
//! any plan's is, though, and that message can name a stop.
//!
//! One runs at a time, and none starts while more than one of the planner's
//! slots (`data::trip_plan_slots`) is taken. It takes no slot itself. The
//! blocking closures of its searches hold its [`gate`], so a check past
//! [`TIMEOUT`] keeps the next from starting until its last search ends; for
//! departures and compared options that is the one then running. It also holds
//! its timetable, about 45 MB, which is one more in memory if the graph cache
//! drops it meanwhile.
//!
//! Metrics, each with the `distant_signal_` prefix:
//!
//! - `api_trip_plan_trim_check_total{kind, outcome}`: checks by [`Kind`] and
//!   [`Outcome`]. One `different` is a bug: turn [`ENABLED_ENV`] off;
//! - `api_trip_plan_trim_check_skipped_total{reason}`: sampled requests with no
//!   check ([`SkipReason`]);
//! - `api_trip_plan_trim_check_seconds{kind, search="full"|"trimmed"}`: how long
//!   each plan took. Which goes first is random, so neither gains by it;
//! - `api_trip_plan_trim_check_ratio{kind}`: the trimmed plan's time over the full
//!   one's.

use std::sync::LazyLock;
use std::time::Duration;

use super::trip_planning_itinerary::SegmentResult;
use super::{trip_plan_live, trip_plan_shadow};

/// Whether departures are answered with trimmed searches; default `false`.
pub const ENABLED_ENV: &str = "TRIP_PLAN_TRIM_ENABLED";
/// The fraction of requests checked, 0 to 1; default 0.
pub const CHECK_SAMPLE_ENV: &str = "TRIP_PLAN_TRIM_CHECK_SAMPLE";

/// A check's time limit. Both plans of nearly all requests take well under it.
pub const TIMEOUT: Duration = Duration::from_secs(10);

const TOTAL_METRIC: &str = "api_trip_plan_trim_check_total";
const SKIPPED_METRIC: &str = "api_trip_plan_trim_check_skipped_total";
const SECONDS_METRIC: &str = "api_trip_plan_trim_check_seconds";
const RATIO_METRIC: &str = "api_trip_plan_trim_check_ratio";

/// The histograms' names and buckets, for the recorder.
pub const HISTOGRAMS: [(&str, &[f64]); 2] = [
    (
        SECONDS_METRIC,
        &[
            0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 5.0,
        ],
    ),
    (
        RATIO_METRIC,
        &[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.8, 1.0, 1.5, 2.0],
    ),
];

/// [`ENABLED_ENV`], read once, or a test's [`set_enabled_for_tests`].
pub fn enabled() -> bool {
    static ENABLED: LazyLock<bool> = LazyLock::new(|| trip_plan_live::env_bool(ENABLED_ENV, false));
    #[cfg(test)]
    if let Some(enabled) = ENABLED_OVERRIDE.with(std::cell::Cell::get) {
        return enabled;
    }
    *ENABLED
}

#[cfg(test)]
thread_local! {
    static ENABLED_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Switches trimmed answers on the current thread until the returned guard is
/// dropped.
#[cfg(test)]
#[must_use = "the override is lifted as soon as the guard is dropped"]
pub fn set_enabled_for_tests(enabled: bool) -> EnabledOverride {
    ENABLED_OVERRIDE.with(|cell| cell.set(Some(enabled)));
    EnabledOverride(())
}

#[cfg(test)]
pub struct EnabledOverride(());

#[cfg(test)]
impl Drop for EnabledOverride {
    fn drop(&mut self) {
        ENABLED_OVERRIDE.with(|cell| cell.set(None));
    }
}

/// [`CHECK_SAMPLE_ENV`], read once.
pub fn check_sample() -> f64 {
    static SAMPLE: LazyLock<f64> = LazyLock::new(|| {
        let raw = std::env::var(CHECK_SAMPLE_ENV).ok();
        trip_plan_shadow::parse_sample(CHECK_SAMPLE_ENV, raw.as_deref())
    });
    *SAMPLE
}

/// Lets one check run at a time.
pub fn gate() -> &'static tokio::sync::Semaphore {
    static GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    &GATE
}

/// The requests trimming changes the searches of. `results=fastest` has none
/// of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `results=options`.
    Options,
    /// `results=options` with a `count`.
    Compare,
    /// `results=departures`.
    Departures,
}

impl Kind {
    pub const ALL: [Self; 3] = [Self::Options, Self::Compare, Self::Departures];

    const fn label(self) -> &'static str {
        match self {
            Self::Options => "options",
            Self::Compare => "compare",
            Self::Departures => "departures",
        }
    }
}

/// Whether a plan is answered with trimmed searches, the switch being
/// `enabled`. `kind` is `None` for one trimming changes nothing of.
pub fn answers(enabled: bool, kind: Option<Kind>) -> bool {
    enabled && kind == Some(Kind::Departures)
}

/// What the log says of a request whose two plans differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "separate facts, each a field of the log line"
)]
pub struct Shape {
    pub kind: Kind,
    pub arrive_by: bool,
    /// Planned with live trains.
    pub live: bool,
    pub waypoints: bool,
    pub vias: bool,
    /// Avoided stations, operators or more time to change.
    pub rules: bool,
}

/// How a check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The two plans are the same to the last leg, in the same order.
    Same,
    /// They are not, or only the trimmed one failed.
    Different,
    /// The full plan failed.
    Error,
    /// It was past [`TIMEOUT`].
    Timeout,
}

impl Outcome {
    pub const ALL: [Self; 4] = [Self::Same, Self::Different, Self::Error, Self::Timeout];

    const fn label(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Different => "different",
            Self::Error => "error",
            Self::Timeout => "timeout",
        }
    }
}

/// Why a sampled request was not checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// A check is running.
    Busy,
    /// The planner is ([`trip_plan_shadow::min_free_slots`]).
    Load,
}

impl SkipReason {
    pub const ALL: [Self; 2] = [Self::Busy, Self::Load];

    const fn label(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Load => "load",
        }
    }
}

/// A plan and how long it took.
pub type Planned = (Result<Vec<SegmentResult>, String>, Duration);

/// Compares the two plans, and records their times when both were made.
pub fn compare(
    kind: Kind,
    (full, full_took): Planned,
    (trimmed, trimmed_took): Planned,
) -> Outcome {
    let Ok(full) = full else {
        return Outcome::Error;
    };
    let Ok(trimmed) = trimmed else {
        return Outcome::Different;
    };
    let name = ds_runtime::metrics::metric_name;
    let kind = kind.label();
    let (full_s, trimmed_s) = (full_took.as_secs_f64(), trimmed_took.as_secs_f64());
    metrics::histogram!(name(SECONDS_METRIC), "kind" => kind, "search" => "full").record(full_s);
    metrics::histogram!(name(SECONDS_METRIC), "kind" => kind, "search" => "trimmed")
        .record(trimmed_s);
    if full_s > 0.0 {
        metrics::histogram!(name(RATIO_METRIC), "kind" => kind).record(trimmed_s / full_s);
    }
    // All there is of them, the times and reasons beside the journeys too.
    if format!("{full:?}") == format!("{trimmed:?}") {
        Outcome::Same
    } else {
        Outcome::Different
    }
}

/// Counts a finished check, and logs one that found a difference.
pub fn record(shape: Shape, outcome: Outcome) {
    count(shape.kind, outcome).increment(1);
    if outcome == Outcome::Different {
        tracing::warn!(
            kind = shape.kind.label(),
            arrive_by = shape.arrive_by,
            live = shape.live,
            waypoints = shape.waypoints,
            vias = shape.vias,
            rules = shape.rules,
            "a trimmed trip plan differs from the full one"
        );
    }
}

/// Counts a sampled request that was not checked.
pub fn record_skip(reason: SkipReason) {
    skipped(reason).increment(1);
}

fn count(kind: Kind, outcome: Outcome) -> metrics::Counter {
    metrics::counter!(
        ds_runtime::metrics::metric_name(TOTAL_METRIC),
        "kind" => kind.label(),
        "outcome" => outcome.label()
    )
}

fn skipped(reason: SkipReason) -> metrics::Counter {
    metrics::counter!(
        ds_runtime::metrics::metric_name(SKIPPED_METRIC),
        "reason" => reason.label()
    )
}

/// Reads the settings, and registers the counters at 0. Call once the recorder
/// is installed.
pub fn start() {
    tracing::info!(
        enabled = enabled(),
        check_sample = check_sample(),
        "trimmed trip plan searches"
    );
    for kind in Kind::ALL {
        for outcome in Outcome::ALL {
            count(kind, outcome).increment(0);
        }
    }
    for reason in SkipReason::ALL {
        skipped(reason).increment(0);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_trimmed_plan_that_fails_alone_is_different() {
        let failed = || (Err("failed".to_string()), SECOND);
        let planned = || (Ok(Vec::new()), SECOND);
        for kind in Kind::ALL {
            assert_eq!(compare(kind, planned(), planned()), Outcome::Same);
            assert_eq!(compare(kind, planned(), failed()), Outcome::Different);
            assert_eq!(compare(kind, failed(), planned()), Outcome::Error);
            assert_eq!(compare(kind, failed(), failed()), Outcome::Error);
        }
    }

    #[test]
    fn only_departures_are_answered_trimmed() {
        assert!(answers(true, Some(Kind::Departures)));
        for kind in [None, Some(Kind::Options), Some(Kind::Compare)] {
            assert!(!answers(true, kind), "{kind:?}");
        }
        assert!(!answers(false, Some(Kind::Departures)));
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Ignored so it runs in the serial pass: a scoped subscriber races other
    /// tests over tracing's process-wide callsite cache.
    #[test]
    #[ignore = "reads the log output; run with `cargo test -p api \
                only_a_difference_is_logged -- --ignored --test-threads=1`"]
    fn only_a_difference_is_logged_and_only_by_its_shape() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .without_time()
            .finish();
        let shape = Shape {
            kind: Kind::Departures,
            arrive_by: true,
            live: false,
            waypoints: true,
            vias: false,
            rules: true,
        };
        tracing::subscriber::with_default(subscriber, || {
            for outcome in Outcome::ALL {
                record(shape, outcome);
            }
        });
        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let (_, line) = log.split_once("trip_plan_trim: ").unwrap();
        assert_eq!(
            line,
            "a trimmed trip plan differs from the full one kind=\"departures\" \
             arrive_by=true live=false waypoints=true vias=false rules=true\n"
        );
    }
}
