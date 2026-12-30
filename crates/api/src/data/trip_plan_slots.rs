//! How many trip plans run at once (`TRIP_PLAN_SLOTS`), what they are, and how
//! many of them can be `results=departures` (`TRIP_PLAN_DEPARTURES_SLOTS`) or
//! `results=options` with a `count` (`TRIP_PLAN_COMPARE_SLOTS`).
//!
//! This is a per-process concurrency gate, NOT a per-IP rate limit
//! (`crate::rate_limit`): it bounds how much of this box's CPU and memory
//! planning can hold at any instant, and says nothing about how often any
//! single caller may ask.
//!
//! A plain `tokio::sync::Semaphore` with `try_acquire`, rather than a tower
//! layer: `tower::limit::ConcurrencyLimitLayer` QUEUES excess requests
//! (unbounded, since axum awaits readiness through `oneshot`) instead of
//! shedding them, which converts a CPU flood into a memory flood plus
//! ever-growing latency. Shedding with a 503 is the honest behaviour for work
//! this expensive: the caller learns immediately, and every other route --
//! healthcheck included -- keeps its worker threads.
//!
//! **CPU.** A plan is one thread's work, so slots past the free cores make
//! every plan slower instead of refusing some. A page of departures takes
//! several times as long as any other plan, so a few of those at once would
//! have everyone else refused: they get at most
//! `TRIP_PLAN_DEPARTURES_SLOTS` of the slots. So do options with a `count`,
//! which take about twice as long as those without: at most
//! `TRIP_PLAN_COMPARE_SLOTS`.
//!
//! **Memory.** A plan holds its date's graph until it ends, and with
//! `acrossMidnight` the next date's too: about 44 MB each with Metrolink and
//! `TfL`. Most plans share the cached ones (`routes::trips::GRAPH_CACHE`), so
//! the worst case, every slot on two dates nobody else is on, is about 90 MB a
//! slot. More slots don't mean more builds at once: the cache runs one at a
//! time, unless it is off (`TRIP_PLAN_GRAPH_CACHE_DATES=0`), when every plan
//! builds its own.

use std::sync::LazyLock;

use tokio::sync::{Semaphore, SemaphorePermit};

/// Plans at once: users' requests and the graph prewarm. The background
/// sweeps have a slot each of their own.
pub const SLOTS_ENV: &str = "TRIP_PLAN_SLOTS";
/// Enough that ordinary interactive use never sees a 503 (a plan takes well
/// under a second), small enough that the blocking pool keeps ample capacity
/// for the PDF parser.
pub const DEFAULT_SLOTS: usize = 4;
/// How many of [`SLOTS_ENV`]'s slots take `results=departures`.
pub const DEPARTURES_SLOTS_ENV: &str = "TRIP_PLAN_DEPARTURES_SLOTS";
/// Or all of them, with fewer.
pub const DEFAULT_DEPARTURES_SLOTS: usize = 2;
/// How many of [`SLOTS_ENV`]'s slots take `results=options` with a `count`.
pub const COMPARE_SLOTS_ENV: &str = "TRIP_PLAN_COMPARE_SLOTS";
/// Or all of them, with fewer.
pub const DEFAULT_COMPARE_SLOTS: usize = 2;
/// More than any node here has cores for; a larger value is a mistake.
const MAX_SLOTS: usize = 64;

const SLOTS_METRIC: &str = "api_trip_plan_slots";
const DEPARTURES_SLOTS_METRIC: &str = "api_trip_plan_departures_slots";
const COMPARE_SLOTS_METRIC: &str = "api_trip_plan_compare_slots";
const IN_USE_METRIC: &str = "api_trip_plan_slots_in_use";
const BUSY_METRIC: &str = "api_trip_plan_busy_total";

/// What a slot is for: the metrics' `mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// `/Trips/plan?results=fastest`.
    Fastest,
    /// `/Trips/plan?results=options`.
    Options,
    /// `/Trips/plan?results=options&count=`.
    Compare,
    /// `/Trips/plan?results=departures`.
    Departures,
    /// Another plan for a user's journey.
    Journey,
    /// The graph prewarm.
    Prewarm,
}

impl Mode {
    const ALL: [Self; 6] = [
        Self::Fastest,
        Self::Options,
        Self::Compare,
        Self::Departures,
        Self::Journey,
        Self::Prewarm,
    ];

    /// The mode of a valid `?results=`, with or without a `?count=`.
    pub fn of_request(results: &str, counted: bool) -> Self {
        match results {
            "options" if counted => Self::Compare,
            "options" => Self::Options,
            "departures" => Self::Departures,
            _ => Self::Fastest,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Fastest => "fastest",
            Self::Options => "options",
            Self::Compare => "compare",
            Self::Departures => "departures",
            Self::Journey => "journey",
            Self::Prewarm => "prewarm",
        }
    }
}

/// `raw` if it is a number from 1 to `most`, else `default` and a warning.
fn slots(name: &str, raw: Option<&str>, default: usize, most: usize) -> usize {
    let Some(raw) = raw else {
        return default;
    };
    match raw.trim().parse() {
        Ok(slots) if (1..=most).contains(&slots) => slots,
        _ => {
            tracing::warn!(
                name,
                raw,
                default,
                most,
                "not a number of slots from 1 to the most allowed; using the default"
            );
            default
        }
    }
}

/// The slots in all.
pub fn total() -> usize {
    static TOTAL: LazyLock<usize> = LazyLock::new(|| {
        let raw = std::env::var(SLOTS_ENV).ok();
        slots(SLOTS_ENV, raw.as_deref(), DEFAULT_SLOTS, MAX_SLOTS)
    });
    *TOTAL
}

fn departures_slots(raw: Option<&str>, total: usize) -> usize {
    let default = DEFAULT_DEPARTURES_SLOTS.min(total);
    slots(DEPARTURES_SLOTS_ENV, raw, default, total)
}

/// The slots `results=options` with a `count` can take.
pub fn compare_total() -> usize {
    static TOTAL: LazyLock<usize> = LazyLock::new(|| {
        let raw = std::env::var(COMPARE_SLOTS_ENV).ok();
        let default = DEFAULT_COMPARE_SLOTS.min(total());
        slots(COMPARE_SLOTS_ENV, raw.as_deref(), default, total())
    });
    *TOTAL
}

/// The slots `results=departures` can take.
pub fn departures_total() -> usize {
    static TOTAL: LazyLock<usize> = LazyLock::new(|| {
        let raw = std::env::var(DEPARTURES_SLOTS_ENV).ok();
        departures_slots(raw.as_deref(), total())
    });
    *TOTAL
}

/// `mode`'s own limit, if it has one, taken besides one of [`pool`]'s.
pub fn own_pool(mode: Mode) -> Option<&'static Semaphore> {
    static DEPARTURES: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(departures_total()));
    static COMPARE: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(compare_total()));
    match mode {
        Mode::Departures => Some(&DEPARTURES),
        Mode::Compare => Some(&COMPARE),
        _ => None,
    }
}

/// The slots themselves.
pub fn pool() -> &'static Semaphore {
    static POOL: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(total()));
    &POOL
}

/// Counts a slot as in use until dropped.
#[derive(Debug)]
pub struct InUse(Mode);

impl InUse {
    pub fn new(mode: Mode) -> Self {
        in_use(mode).increment(1.0);
        Self(mode)
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        in_use(self.0).decrement(1.0);
    }
}

fn in_use(mode: Mode) -> metrics::Gauge {
    metrics::gauge!(ds_runtime::metrics::metric_name(IN_USE_METRIC), "mode" => mode.label())
}

fn busy(mode: Mode) -> metrics::Counter {
    metrics::counter!(ds_runtime::metrics::metric_name(BUSY_METRIC), "mode" => mode.label())
}

/// A plan's slot, freed on drop: the permit it holds, of [`pool`] or of a
/// background task's own semaphore.
#[derive(Debug)]
pub struct PlanSlot {
    _permit: SemaphorePermit<'static>,
    _own: Option<SemaphorePermit<'static>>,
    _in_use: Option<InUse>,
}

impl From<SemaphorePermit<'static>> for PlanSlot {
    /// A background task's, which the metrics leave out.
    fn from(permit: SemaphorePermit<'static>) -> Self {
        Self {
            _permit: permit,
            _own: None,
            _in_use: None,
        }
    }
}

/// One of [`pool`]'s slots for a user's request; `None`, and counted, when
/// all it can take are busy.
pub fn try_take(mode: Mode) -> Option<PlanSlot> {
    try_take_of(pool(), own_pool(mode), mode)
}

fn try_take_of(
    pool: &'static Semaphore,
    own: Option<&'static Semaphore>,
    mode: Mode,
) -> Option<PlanSlot> {
    let own = own.map(Semaphore::try_acquire);
    let (Ok(own), Ok(permit)) = (own.transpose(), pool.try_acquire()) else {
        busy(mode).increment(1);
        return None;
    };
    Some(PlanSlot {
        _permit: permit,
        _own: own,
        _in_use: Some(InUse::new(mode)),
    })
}

/// Logs the settings and registers the metrics, at 0. Call once the recorder
/// is installed.
pub fn start() {
    tracing::info!(
        slots = total(),
        departures = departures_total(),
        compare = compare_total(),
        "trip plans at once ({SLOTS_ENV}), and of them results=departures \
         ({DEPARTURES_SLOTS_ENV}) and results=options with a count ({COMPARE_SLOTS_ENV})"
    );
    for (name, slots) in [
        (SLOTS_METRIC, total()),
        (DEPARTURES_SLOTS_METRIC, departures_total()),
        (COMPARE_SLOTS_METRIC, compare_total()),
    ] {
        #[expect(clippy::cast_precision_loss, reason = "at most 64")]
        metrics::gauge!(ds_runtime::metrics::metric_name(name)).set(slots as f64);
    }
    for mode in Mode::ALL {
        in_use(mode).increment(0.0);
        // The prewarm waits for its next turn instead: that isn't a refusal.
        if mode != Mode::Prewarm {
            busy(mode).increment(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_out_of_range_falls_back_to_the_default() {
        let total = |raw| slots(SLOTS_ENV, raw, DEFAULT_SLOTS, MAX_SLOTS);
        assert_eq!(total(None), 4);
        assert_eq!(total(Some("6")), 6);
        assert_eq!(total(Some(" 1 ")), 1);
        for bad in ["0", "", "-1", "six", "65", "99999999999999999999"] {
            assert_eq!(total(Some(bad)), 4, "{bad:?}");
        }
    }

    #[test]
    fn departures_take_at_most_every_slot() {
        let cap = |raw, total| departures_slots(raw, total);
        assert_eq!(cap(None, 4), 2);
        assert_eq!(cap(None, 1), 1);
        assert_eq!(cap(Some("3"), 4), 3);
        for bad in ["0", "5", "two"] {
            assert_eq!(cap(Some(bad), 4), 2, "{bad:?}");
        }
        assert_eq!(cap(Some("2"), 1), 1);
    }

    #[test]
    fn departures_leave_slots_for_every_other_plan() {
        let semaphore = |n| -> &'static Semaphore { Box::leak(Box::new(Semaphore::new(n))) };
        let (pool, own) = (semaphore(3), semaphore(2));
        let take = |mode| try_take_of(pool, (mode == Mode::Departures).then_some(own), mode);
        let first = take(Mode::Departures).expect("a slot");
        let _second = take(Mode::Departures).expect("a slot");
        assert!(take(Mode::Departures).is_none());
        // Refused, it keeps nothing.
        assert_eq!(pool.available_permits(), 1);
        let other = take(Mode::Fastest).expect("the slot left for it");
        drop(first);
        assert!(take(Mode::Departures).is_some());
        // Its own free, the rest busy: refused, and it keeps neither.
        let _another = take(Mode::Options).expect("a slot");
        assert!(take(Mode::Departures).is_none());
        assert_eq!(own.available_permits(), 1);
        drop(other);
        assert!(take(Mode::Departures).is_some());
    }

    #[test]
    fn only_the_long_plans_have_a_limit_of_their_own() {
        assert_eq!(Mode::of_request("options", true), Mode::Compare);
        assert_eq!(Mode::of_request("options", false), Mode::Options);
        assert_eq!(Mode::of_request("departures", true), Mode::Departures);
        assert_eq!(Mode::of_request("fastest", true), Mode::Fastest);
        let own: Vec<Mode> = Mode::ALL
            .into_iter()
            .filter(|mode| own_pool(*mode).is_some())
            .collect();
        assert_eq!(own, [Mode::Compare, Mode::Departures]);
        assert!(compare_total() < total());
    }

    #[test]
    fn slots_in_use_and_refusals_are_counted_by_mode() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let pool: &'static Semaphore = Box::leak(Box::new(Semaphore::new(2)));
        let take = |mode| try_take_of(pool, None, mode);
        metrics::with_local_recorder(&recorder, || {
            let value = |name: &str, mode: &str| -> Option<String> {
                let line = format!(
                    "{}{{mode=\"{mode}\"}} ",
                    ds_runtime::metrics::metric_name(name)
                );
                handle
                    .render()
                    .lines()
                    .find_map(|l| l.strip_prefix(&line).map(str::to_string))
            };
            let first = take(Mode::Options).expect("a free slot");
            let second = take(Mode::Fastest).expect("a free slot");
            assert!(take(Mode::Journey).is_none());
            assert_eq!(value(IN_USE_METRIC, "options").as_deref(), Some("1"));
            assert_eq!(value(IN_USE_METRIC, "fastest").as_deref(), Some("1"));
            assert_eq!(value(BUSY_METRIC, "journey").as_deref(), Some("1"));
            assert_eq!(value(IN_USE_METRIC, "journey"), None);
            drop(first);
            assert_eq!(value(IN_USE_METRIC, "options").as_deref(), Some("0"));
            assert!(take(Mode::Journey).is_some());
            drop(second);
            assert_eq!(pool.available_permits(), 2);
        });
    }
}
