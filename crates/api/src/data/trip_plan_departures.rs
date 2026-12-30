//! `/Trips/plan?results=departures` (2026-12-27, DS-1068): the next few
//! sensible departures (`arriveBy`: the last few that arrive in time), as
//! one plan.
//!
//! [`plan_departures`] runs the `results=options` search ([`plan_trip`]) from
//! one departure to the next (`trip_planner::departures` has the rules), so
//! avoid lists, vias, waypoints, operator filters, transit and the live
//! overlay all work as they do there. The whole series is one planning pass:
//! the live overlay and the leg details read its trains once, after it.
//!
//! The plan is aligned like any other (`segments[s].itineraries[j]` is part
//! `s` of journey `j`): the departures in order, then the other routes, up to
//! `MAX_ALTERNATIVES` of them, marked by [`PlannedItinerary::alternative`].
//! The other routes come from the first search only. They are extra: the
//! searches' position ([`Reached`]) takes no account of them.
//!
//! **Off by default**: `TRIP_PLAN_DEPARTURES` turns it on. One request costs
//! several `options` searches, so a page covers four hours of the day
//! (`TRIP_PLAN_DEPARTURES_PAGE_MINUTES`) and the first train after them, if it
//! has been found or there is no other, and a request has one time budget
//! (`TRIP_PLAN_DEPARTURES_BUDGET_MS`) for all its passes, two dates' and a live
//! re-plan's included, and [`max_searches`] bounds each pass. A pass that stops
//! at either serves what it knows ([`Reached::cut_short`]). Only some of the
//! planning slots take these requests (`data::trip_plan_slots`), and a client
//! that goes away frees its slot at the next search ([`CancelOnDrop`]).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use trip_planner::departures::{list_position, walk_step};
use trip_planner::options::{Direction, MAX_ALTERNATIVES, rank};
use trip_planner::{
    BeatsWalk, BeatsWalkOptions, Candidate, Departures, DeparturesOptions, WalkHolds, Within,
};

use super::trip_planning_itinerary::{
    LatestStart, PlannedItinerary, PlannedLeg, Reached, SegmentResult, SegmentSearch, SeriesSearch,
    TimeBound, TripPlanInput, latest_start, plan_trip, set_off_in_time, set_waypoint_deadline_mins,
    set_waypoint_ready_mins,
};

/// Turns `results=departures` on.
pub const ENABLED_ENV: &str = "TRIP_PLAN_DEPARTURES";
/// A request's time budget, in milliseconds.
pub const BUDGET_ENV: &str = "TRIP_PLAN_DEPARTURES_BUDGET_MS";
/// Its default.
pub const DEFAULT_BUDGET_MS: u64 = 2000;
/// How much of the day a page covers, in minutes.
pub const PAGE_MINUTES_ENV: &str = "TRIP_PLAN_DEPARTURES_PAGE_MINUTES";
/// Its default. The searches cost most where trains are few, and stopping
/// after four hours saves the most there.
pub const DEFAULT_PAGE_MINUTES: u32 = 240;
/// The two days a request can ask about.
const MAX_PAGE_MINUTES: u32 = 2 * 1440;
/// The longest a Tube ride's wait is taken for
/// (`tfl_access::MAX_WAIT_MINUTES`), so it is never more than this much longer
/// at another time of the day.
const RIDE_SLACK_MINUTES: u32 = 15;
/// The departures served with no `count`.
pub const DEFAULT_COUNT: u8 = 5;

const PASS_SECONDS_METRIC: &str = "api_trip_plan_departures_pass_seconds";
const SEARCHES_METRIC: &str = "api_trip_plan_departures_searches";
const CUT_SHORT_METRIC: &str = "api_trip_plan_departures_cut_short_total";
/// Every `reason` of [`CUT_SHORT_METRIC`] ([`Page::cut_short_by`]).
const CUT_SHORT_REASONS: [&str; 2] = ["limit", "waits"];
const REPLANS_METRIC: &str = "api_trip_plan_departures_replans_total";

/// The histograms' names and buckets, for the recorder.
pub const HISTOGRAMS: [(&str, &[f64]); 2] = [
    (
        PASS_SECONDS_METRIC,
        &[0.05, 0.1, 0.25, 0.5, 1.0, 1.5, 2.0, 3.0, 5.0],
    ),
    (
        SEARCHES_METRIC,
        &[2.0, 4.0, 6.0, 8.0, 12.0, 16.0, 24.0, 48.0, 100.0, 300.0],
    ),
];

/// `raw` if it is a number of minutes from 1 to [`MAX_PAGE_MINUTES`], else the
/// default and a warning.
fn parse_page_minutes(raw: Option<&str>) -> u32 {
    let Some(raw) = raw else {
        return DEFAULT_PAGE_MINUTES;
    };
    match raw.trim().parse() {
        Ok(minutes) if (1..=MAX_PAGE_MINUTES).contains(&minutes) => minutes,
        _ => {
            tracing::warn!(
                name = PAGE_MINUTES_ENV,
                raw,
                default = DEFAULT_PAGE_MINUTES,
                most = MAX_PAGE_MINUTES,
                "not a number of minutes from 1 to the most allowed; using the default"
            );
            DEFAULT_PAGE_MINUTES
        }
    }
}

/// [`PAGE_MINUTES_ENV`], read once.
pub fn page_minutes() -> u32 {
    static MINUTES: LazyLock<u32> =
        LazyLock::new(|| parse_page_minutes(std::env::var(PAGE_MINUTES_ENV).ok().as_deref()));
    *MINUTES
}

/// Checks the settings and registers the counters at 0. Call once the
/// recorder is installed.
pub fn start() {
    page_minutes();
    let name = ds_runtime::metrics::metric_name;
    for reason in CUT_SHORT_REASONS {
        metrics::counter!(name(CUT_SHORT_METRIC), "reason" => reason).increment(0);
    }
    metrics::counter!(name(REPLANS_METRIC)).increment(0);
}

/// The most searches one pass runs, besides those that find a walk. Most find
/// a new departure; some find only one already known, or one too like another
/// to serve, and some are run again.
const fn max_searches(count: usize) -> usize {
    3 * count + 6
}

/// What a request asks for, shared by every pass it takes.
#[derive(Debug)]
pub struct Page {
    pub count: usize,
    /// No search but a pass's first starts after this.
    deadline: Option<Instant>,
    asked: Asked,
    cancelled: AtomicBool,
    /// Searches run, by every pass.
    searches: AtomicUsize,
    /// The longest pass so far, in microseconds.
    longest_pass: AtomicU64,
    /// Whether a pass was cut short by the time or the number of searches.
    ran_out: AtomicBool,
    /// Whether to time its passes for the metrics.
    timed: bool,
}

/// The stretch of the day a page is for.
#[derive(Debug, Clone, Copy)]
pub struct Asked {
    pub date: NaiveDate,
    /// The time asked for, on `date`'s clock.
    pub time: TimeBound,
    /// How far a page goes from there ([`page_minutes`]).
    pub minutes: u32,
    /// How far what the plan was given is right, if not for all the day: the
    /// waits at a `TfL` stop, which the next page has worked out again for its
    /// own time.
    pub waits_hold: Option<u32>,
    /// Whether another date's part is merged in ([`merge_dates`]), so each
    /// keeps the journeys that could give it back.
    pub two_dates: bool,
}

impl Asked {
    /// `minutes` on from the time asked for, on `date`'s clock: its start when
    /// that is before it.
    fn after(&self, minutes: u32, date: NaiveDate) -> u32 {
        let minutes = i64::from(minutes);
        let at = match self.time {
            TimeBound::DepartAfter(from) => i64::from(from) + minutes,
            TimeBound::ArriveBy(by) => i64::from(by) - minutes,
        };
        let days = date.signed_duration_since(self.date).num_days();
        u32::try_from(at - days * 1440).unwrap_or(0)
    }
}

impl Page {
    /// A page asked for now.
    pub fn new(count: usize, budget: Duration, asked: Asked) -> Self {
        Self {
            count,
            deadline: Instant::now().checked_add(budget),
            asked,
            cancelled: AtomicBool::new(false),
            searches: AtomicUsize::new(0),
            longest_pass: AtomicU64::new(0),
            ran_out: AtomicBool::new(false),
            timed: true,
        }
    }

    /// The same page asked for again to check it (`data::trip_plan_trim`), with
    /// no budget: time would make two passes differ.
    #[must_use]
    pub fn for_check(&self) -> Self {
        Self {
            timed: false,
            ..Self::new(self.count, Duration::MAX, self.asked)
        }
    }

    /// Whether the budget has room for another pass as long as the longest so
    /// far. One with less would find less than is already known.
    pub fn time_for_another(&self) -> bool {
        let longest = Duration::from_micros(self.longest_pass.load(Ordering::Relaxed));
        self.deadline
            .is_none_or(|deadline| Instant::now() + longest < deadline)
    }

    /// Notes how long a pass took.
    fn passed(&self, took: Duration) {
        let took_us = u64::try_from(took.as_micros()).unwrap_or(u64::MAX);
        self.longest_pass.fetch_max(took_us, Ordering::Relaxed);
        if self.timed {
            metrics::histogram!(ds_runtime::metrics::metric_name(PASS_SECONDS_METRIC))
                .record(took.as_secs_f64());
        }
    }

    /// Whether the request is out of time, or cancelled.
    fn stopped(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
            || self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// The page's last minute, on `date`'s clock.
    fn until(&self, date: NaiveDate) -> u32 {
        let asked = &self.asked;
        let minutes = asked
            .waits_hold
            .map_or(asked.minutes, |hold| hold.min(asked.minutes));
        asked.after(minutes, date)
    }

    /// How long the waits hold, on `date`'s clock.
    fn walk_holds(&self, date: NaiveDate) -> Option<WalkHolds> {
        self.asked.waits_hold.map(|minutes| WalkHolds {
            until: self.asked.after(minutes, date),
            slack: RIDE_SLACK_MINUTES,
        })
    }

    /// What cuts it short: a page at a `TfL` stop that reached no limit ended with
    /// its `waits`, as it should, and any other at a `limit`.
    fn cut_short_by(&self) -> &'static str {
        if self.asked.waits_hold.is_some() && !self.ran_out.load(Ordering::Relaxed) {
            "waits"
        } else {
            "limit"
        }
    }

    /// Counts the finished request.
    #[expect(clippy::cast_precision_loss, reason = "a few hundred at most")]
    pub fn record(&self, cut_short: bool, replans: u32) {
        let name = ds_runtime::metrics::metric_name;
        let searches = self.searches.load(Ordering::Relaxed);
        metrics::histogram!(name(SEARCHES_METRIC)).record(searches as f64);
        let why = self.cut_short_by();
        for reason in CUT_SHORT_REASONS {
            metrics::counter!(name(CUT_SHORT_METRIC), "reason" => reason)
                .increment(u64::from(cut_short && reason == why));
        }
        metrics::counter!(name(REPLANS_METRIC)).increment(u64::from(replans));
    }
}

/// Held by the request's handler: once dropped, no pass starts another
/// search.
#[derive(Debug)]
pub struct CancelOnDrop(pub Arc<Page>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
    }
}

/// One whole journey: part `s` is its itinerary for segment `s`.
pub type Journey = Vec<PlannedItinerary>;

fn direction(time: TimeBound) -> Direction {
    match time {
        TimeBound::DepartAfter(_) => Direction::DepartAfter,
        TimeBound::ArriveBy(_) => Direction::ArriveBy,
    }
}

/// The aligned journeys of a plan; none when the segments disagree on the
/// count.
pub fn journeys(segments: &[SegmentResult]) -> Vec<Journey> {
    let Some(count) = segments.first().map(|s| s.itineraries.len()) else {
        return Vec::new();
    };
    if segments.iter().any(|s| s.itineraries.len() != count) {
        return Vec::new();
    }
    (0..count)
        .map(|j| segments.iter().map(|s| s.itineraries[j].clone()).collect())
        .collect()
}

fn is_other_route(journey: &Journey) -> bool {
    journey
        .first()
        .is_some_and(|part| part.alternative.is_some())
}

fn has_ride(journey: &Journey) -> bool {
    journey
        .iter()
        .any(|part| part.legs.iter().any(PlannedLeg::is_ride))
}

/// `journey`, which has to set off by `start` (`None` with no train).
fn candidate(journey: Journey, start: Option<u32>) -> Candidate<Journey> {
    let mut rides: Vec<String> = Vec::new();
    let mut transfers = 0;
    for part in &journey {
        let mut aboard = part.continues_previous_train;
        for leg in &part.legs {
            match leg {
                PlannedLeg::Train { .. } if std::mem::take(&mut aboard) => {}
                PlannedLeg::Train { train_uid, .. } => rides.push(train_uid.clone()),
                PlannedLeg::Transfer { .. } => transfers += 1,
            }
        }
    }
    let arrival = journey.last().map_or(0, |part| part.arrival_min);
    let from = journey.first().map_or(0, |part| part.departure_min);
    Candidate {
        start,
        arrival,
        takes: arrival.saturating_sub(from),
        changes: u32::try_from(rides.len().saturating_sub(1)).unwrap_or(u32::MAX),
        rides,
        transfers,
        journey,
    }
}

/// The best [`MAX_ALTERNATIVES`] of `routes` on trains no listed departure
/// (and no better one of them) is on.
fn other_routes(
    mut routes: Vec<Candidate<Journey>>,
    listed: &[Candidate<Journey>],
    direction: Direction,
) -> Vec<Journey> {
    let mut seen: HashSet<Vec<String>> = listed.iter().map(|c| c.rides.clone()).collect();
    routes.sort_by_key(|c| rank(direction, c.start.unwrap_or(0), c.arrival, c.changes));
    routes
        .into_iter()
        .filter(|c| seen.insert(c.rides.clone()))
        .take(MAX_ALTERNATIVES)
        .map(|c| c.journey)
        .collect()
}

/// `segments` holding `found`, what it had hidden and then `routes`, with the metadata of an
/// aligned plan. With neither, `segments` as it is, reasons and all.
fn fill(
    mut segments: Vec<SegmentResult>,
    found: Departures<Journey>,
    routes: Vec<Candidate<Journey>>,
    direction: Direction,
) -> Vec<SegmentResult> {
    let routes = other_routes(routes, &found.journeys, direction);
    let journeys: Vec<Journey> = found
        .journeys
        .into_iter()
        .chain(found.hidden)
        .map(|c| c.journey)
        .chain(routes)
        .collect();
    let any = !journeys.is_empty();
    for segment in &mut segments {
        segment.itineraries = Vec::with_capacity(journeys.len());
        segment.reached = None;
        if any {
            segment.no_result_reason = None;
        }
    }
    for journey in journeys {
        for (segment, part) in segments.iter_mut().zip(journey) {
            segment.itineraries.push(part);
        }
    }
    if let Some(first) = segments.first_mut() {
        first.reached = Some(Reached {
            next: found.next,
            cut_short: found.cut_short,
        });
    }
    segments
}

/// When the day's first and last trains leave anywhere, live times included.
/// `None` with no trains.
fn first_and_last_departure(search: &SegmentSearch<'_>) -> Option<(u32, u32)> {
    let live = search
        .overlay
        .map_or(&[][..], trip_planner::ConnectionOverlay::replacements);
    let days = [search.connections, live];
    let departures =
        |train: fn(&[schedule_query::Connection]) -> Option<&schedule_query::Connection>| {
            days.into_iter()
                .filter_map(train)
                .map(|train| train.departure_min)
        };
    Some((
        departures(<[_]>::first).min()?,
        departures(<[_]>::last).max()?,
    ))
}

/// Whether a search at `at` can find no train, whatever its ends: it leaves
/// after the last, or arrives before the first has left.
fn past_the_trains(direction: Direction, at: u32, trains: Option<(u32, u32)>) -> bool {
    trains.is_none_or(|(first, last)| match direction {
        Direction::DepartAfter => at > last,
        Direction::ArriveBy => at < first,
    })
}

fn next_minute(direction: Direction, at: u32) -> Option<u32> {
    match direction {
        Direction::DepartAfter => Some(at + 1),
        Direction::ArriveBy => at.checked_sub(1),
    }
}

/// Where to search next past a walk by a waypoint found at `at`, where nothing
/// tells when a train could beat it. It goes no further than its waits hold:
/// then (`slack`) only the next page can tell whether anything is left.
fn past_a_walk_by_a_waypoint(
    options: &DeparturesOptions,
    at: u32,
    slack: u32,
    trains: Option<(u32, u32)>,
) -> Option<u32> {
    let direction = options.direction;
    match (options.walk_holds, slack) {
        (None, _) => walk_step(direction, at),
        (Some(holds), 0) => walk_step(direction, at).filter(|next| match direction {
            Direction::DepartAfter => *next <= holds.until,
            Direction::ArriveBy => *next >= holds.until,
        }),
        (Some(_), _) => {
            next_minute(direction, at).filter(|next| !past_the_trains(direction, *next, trains))
        }
    }
}

/// When a train could beat a walk between `input`'s ends. `None` once `stop`
/// says so, and when an end is unknown: the first search's error to report.
fn beats_walk(
    input: &TripPlanInput<'_>,
    direction: Direction,
    stop: impl Fn() -> bool,
) -> Option<BeatsWalk> {
    let (from_tiplocs, to_tiplocs) = input
        .segment_tiplocs(input.origin_crs, input.destination_crs)
        .ok()?;
    let options = BeatsWalkOptions {
        connections: input.search.connections,
        overlay: input.search.overlay,
        interchange: input.search.interchange,
        restrictions: input.search.restrictions,
        from_tiplocs: &from_tiplocs,
        to_tiplocs: &to_tiplocs,
        date: input.search.date,
        direction,
    };
    BeatsWalk::new(&options, stop)
}

/// How far `input`'s part of `page` goes.
fn series_options(input: &TripPlanInput<'_>, page: &Page) -> DeparturesOptions {
    let (TimeBound::DepartAfter(bound) | TimeBound::ArriveBy(bound)) = input.time;
    DeparturesOptions {
        direction: direction(input.time),
        bound,
        count: page.count,
        max_searches: max_searches(page.count),
        deadline: page.deadline,
        until: Some(page.until(input.search.date)),
        walk_holds: page.walk_holds(input.search.date),
    }
}

/// The whole `results=departures` plan of `input` (whose own `results` is
/// not read): see the module doc. `input.search.alternatives` asks for the
/// other routes.
///
/// # Errors
///
/// As [`plan_trip`].
pub fn plan_departures(
    input: &TripPlanInput<'_>,
    page: &Page,
) -> Result<Vec<SegmentResult>, String> {
    let started = Instant::now();
    let interchange = input.search.interchange;
    let extra = input.search.change_extra_minutes();
    let direction = direction(input.time);
    let candidates = |segments: &[SegmentResult]| -> Vec<Candidate<Journey>> {
        journeys(segments)
            .into_iter()
            .enumerate()
            .map(|(j, mut journey)| {
                let start = match latest_start(segments, j, interchange, input.search.date, extra) {
                    LatestStart::Anytime => None,
                    LatestStart::By(starts) => starts.first().copied(),
                    // The search found a start, so this is it.
                    LatestStart::Never => journey.first().map(|part| part.departure_min),
                };
                if let ([walk], None) = (journey.as_mut_slice(), start) {
                    set_off_in_time(walk, interchange, input.search.date);
                }
                candidate(journey, start)
            })
            .collect()
    };
    let trains = first_and_last_departure(&input.search);
    let options = series_options(input, page);

    let mut first: Option<Vec<SegmentResult>> = None;
    let mut routes: Vec<Candidate<Journey>> = Vec::new();
    let one_leg = input.waypoints.is_empty() && input.vias.is_empty();
    // Direct trains need no search of their own through a waypoint or via:
    // one that isn't overtaken is found anyway.
    let direct = if one_leg {
        candidates(&plan_trip(&TripPlanInput {
            search: SegmentSearch {
                results: "direct",
                alternatives: false,
                series: Some(SeriesSearch::default()),
                ..input.search
            },
            ..*input
        })?)
    } else {
        Vec::new()
    };
    let stop = || page.stopped();
    // Built only if a walk is found, and not known for a walk by a waypoint.
    let mut beats_walk: Option<Option<BeatsWalk>> = None;
    let beats_walk = |at: u32, slack: u32| {
        if !one_leg {
            return past_a_walk_by_a_waypoint(&options, at, slack, trains);
        }
        match beats_walk.get_or_insert_with(|| self::beats_walk(input, direction, stop)) {
            Some(known) => known.next(at, slack, stop),
            // Out of time: the next page goes on from the next minute.
            None => next_minute(direction, at),
        }
    };
    let search = |at: u32, within: Within| {
        if page.cancelled.load(Ordering::Relaxed) {
            return Err("the request was cancelled".to_string());
        }
        // A walk would be found at any hour.
        if first.is_some() && past_the_trains(direction, at, trains) {
            return Ok(Vec::new());
        }
        page.searches.fetch_add(1, Ordering::Relaxed);
        let segments = plan_trip(&TripPlanInput {
            search: SegmentSearch {
                results: "options",
                alternatives: input.search.alternatives && first.is_none(),
                series: Some(SeriesSearch { within }),
                ..input.search
            },
            time: match input.time {
                TimeBound::DepartAfter(_) => TimeBound::DepartAfter(at),
                TimeBound::ArriveBy(_) => TimeBound::ArriveBy(at),
            },
            ..*input
        })?;
        let (others, journeys): (Vec<_>, Vec<_>) = candidates(&segments)
            .into_iter()
            .partition(|c| is_other_route(&c.journey));
        if first.is_none() {
            routes = others;
            first = Some(segments);
        }
        Ok::<_, String>(journeys)
    };
    let mut found = trip_planner::departures(&options, direct, search, beats_walk)?;
    if !page.asked.two_dates {
        found.hidden.clear();
    }
    if found.at_limit || found.cut_short && page.stopped() {
        page.ran_out.store(true, Ordering::Relaxed);
    }

    let mut segments = fill(first.unwrap_or_default(), found, routes, direction);
    match input.time {
        TimeBound::DepartAfter(_) => set_waypoint_ready_mins(&mut segments, interchange, extra),
        TimeBound::ArriveBy(_) => set_waypoint_deadline_mins(&mut segments, interchange, extra),
    }
    page.passed(started.elapsed());
    Ok(segments)
}

/// Whether a live re-plan, `again`, is no replacement for the page it is of,
/// `known` with its live times: it ran out of time with fewer departures than
/// still work there.
pub fn worse(again: &[SegmentResult], known: &[SegmentResult]) -> bool {
    let working = |segments: &[SegmentResult]| {
        journeys(segments)
            .iter()
            .filter(|journey| {
                !is_other_route(journey)
                    && has_ride(journey)
                    && journey.iter().all(|part| part.live_feasible != Some(false))
            })
            .count()
    };
    reached(again).cut_short && working(again) < working(known)
}

/// Two service dates' departures as one plan (`acrossMidnight`; `later` is
/// already on `earlier`'s clock; none if it has no timetable). The other segment metadata is `earlier`'s:
/// the caller merges it.
pub fn merge_dates(
    earlier: Vec<SegmentResult>,
    later: &[SegmentResult],
    page: &Page,
) -> Vec<SegmentResult> {
    let direction = direction(page.asked.time);
    let mut routes: Vec<Candidate<Journey>> = Vec::new();
    let mut found = |segments: &[SegmentResult]| {
        let (others, journeys): (Vec<_>, Vec<_>) = journeys(segments)
            .into_iter()
            .map(|journey| {
                // Finished plans leave just in time.
                let start = has_ride(&journey).then(|| journey[0].departure_min);
                candidate(journey, start)
            })
            .partition(|c| is_other_route(&c.journey));
        routes.extend(others);
        let reached = segments.first().and_then(|segment| segment.reached);
        Departures {
            journeys,
            // Among them, as `fill` has it.
            hidden: Vec::new(),
            at_limit: false,
            next: reached.and_then(|reached| reached.next),
            cut_short: reached.is_some_and(|reached| reached.cut_short),
            searches: 0,
        }
    };
    let (one, other) = (found(&earlier), found(later));
    let merged = trip_planner::departures::merge(
        direction,
        page.count,
        Some(page.until(page.asked.date)),
        page.asked.waits_hold.is_none(),
        one,
        other,
    );
    fill(earlier, merged, routes, direction)
}

/// Puts a finished plan's departures back in order: the live overlay can
/// move one past the next. A walk with no train stays first (arrive-by: last)
/// and the other routes after them all.
pub fn arrange(segments: &mut [SegmentResult], time: TimeBound) {
    let direction = direction(time);
    let mut order: Vec<(Journey, (bool, u32, u32))> = journeys(segments)
        .into_iter()
        .map(|journey| {
            let key = (
                is_other_route(&journey),
                list_position(
                    direction,
                    has_ride(&journey)
                        .then(|| journey.first().map_or(0, |part| part.departure_min)),
                ),
                journey.last().map_or(0, |part| part.arrival_min),
            );
            (journey, key)
        })
        .collect();
    if order.is_empty() {
        return;
    }
    order.sort_by_key(|(_, key)| *key);
    for segment in segments.iter_mut() {
        segment.itineraries.clear();
    }
    for (journey, _) in order {
        for (segment, part) in segments.iter_mut().zip(journey) {
            segment.itineraries.push(part);
        }
    }
}

/// Where a finished plan's searches stopped, as `resumeFrom` and
/// `searchCutShort` serve it.
pub fn reached(segments: &[SegmentResult]) -> Reached {
    /// `dayOffset` can ask for no later time.
    const TWO_DAYS_MIN: u32 = 2 * 1440;
    let reached = segments.first().and_then(|segment| segment.reached);
    Reached {
        next: reached
            .and_then(|reached| reached.next)
            .filter(|at| *at < TWO_DAYS_MIN),
        cut_short: reached.is_some_and(|reached| reached.cut_short),
    }
}

#[cfg(test)]
mod tests {
    use super::super::trip_planning_itinerary::AlternativeRoute;
    use super::*;

    const DATE: NaiveDate = NaiveDate::from_ymd_opt(2099, 6, 26).unwrap();

    fn whole_day(budget: Duration) -> Page {
        Page::new(
            5,
            budget,
            Asked {
                date: DATE,
                time: TimeBound::DepartAfter(480),
                minutes: 1440,
                waits_hold: None,
                two_dates: false,
            },
        )
    }

    /// `page`'s answer for a network with one train, A to B at 09:00.
    fn plan(page: &Page) -> Result<Vec<SegmentResult>, String> {
        let mut interchange = schedule_query::InterchangeData::default();
        for (crs, tiploc) in [("AAA", "A"), ("BBB", "B")] {
            interchange
                .tiploc_to_crs
                .insert(tiploc.to_string(), crs.to_string());
            interchange
                .crs_to_tiplocs
                .insert(crs.to_string(), vec![tiploc.to_string()]);
        }
        let connections = [schedule_query::Connection {
            operator: schedule_query::OperatorId::UNKNOWN,
            uid: "T1".into(),
            from_tiploc: "A".into(),
            to_tiploc: "B".into(),
            departure_min: 540,
            arrival_min: 600,
            working_departure_min: 540,
            working_arrival_min: 600,
            can_board: true,
            can_alight: true,
        }];
        let input = TripPlanInput {
            search: SegmentSearch {
                connections: &connections,
                interchange: &interchange,
                date: DATE,
                results: "options",
                max_changes: 4,
                overlay: None,
                restrictions: None,
                alternatives: false,
                prefer: None,
                series: None,
                count: None,
            },
            passes: None,
            avoid: &super::super::trip_planning_itinerary::AvoidLists::default(),
            origin_crs: "AAA",
            waypoints: &[],
            waypoint_codes: None,
            destination_crs: "BBB",
            vias: &[],
            via_search: None,
            time: TimeBound::DepartAfter(480),
        };
        plan_departures(&input, page)
    }

    #[test]
    fn nothing_more_is_searched_once_the_request_is_gone() {
        let page = Arc::new(whole_day(Duration::from_secs(60)));
        let held = CancelOnDrop(page.clone());
        assert_eq!(plan(&page).expect("a plan")[0].itineraries.len(), 1);
        let searches = page.searches.load(Ordering::Relaxed);
        assert!(searches > 0);
        drop(held);
        assert_eq!(plan(&page).unwrap_err(), "the request was cancelled");
        assert_eq!(page.searches.load(Ordering::Relaxed), searches);
    }

    #[test]
    fn a_request_has_one_budget_for_every_pass() {
        let page = whole_day(Duration::ZERO);
        for searches in [1, 2] {
            // Late already, each pass still finds something to serve.
            assert_eq!(plan(&page).expect("a plan")[0].itineraries.len(), 1);
            assert_eq!(page.searches.load(Ordering::Relaxed), searches);
        }
        assert!(!page.time_for_another());
    }

    #[test]
    fn another_pass_has_as_long_as_the_last() {
        let page = whole_day(Duration::from_secs(60));
        assert!(page.time_for_another());
        page.passed(Duration::from_secs(20));
        page.passed(Duration::from_secs(1));
        assert!(page.time_for_another());
        // Most of the minute would be gone by now.
        page.passed(Duration::from_secs(61));
        assert!(!page.time_for_another());
    }

    #[test]
    fn a_page_that_ends_with_its_waits_is_not_counted_as_out_of_time() {
        let by = |waits_hold, ran_out| {
            let mut page = whole_day(Duration::from_secs(60));
            page.asked.waits_hold = waits_hold;
            page.ran_out = AtomicBool::new(ran_out);
            page.cut_short_by()
        };
        // Out of time before the waits end.
        let mut page = whole_day(Duration::ZERO);
        page.asked.waits_hold = Some(120);
        assert!(reached(&plan(&page).expect("a plan")).cut_short);
        assert_eq!(page.cut_short_by(), "limit");
        assert_eq!(by(Some(120), false), "waits");
        assert_eq!(by(Some(120), true), "limit");
        assert_eq!(by(None, false), "limit");
    }

    #[test]
    fn a_page_is_not_replaced_by_a_shorter_one() {
        let page = |journeys: usize, works: usize, cut_short| {
            let mut segments = plan(&whole_day(Duration::from_secs(60))).expect("a plan");
            let one = segments[0].itineraries[0].clone();
            segments[0].itineraries = (0..journeys)
                .map(|n| PlannedItinerary {
                    live_feasible: Some(n < works),
                    ..one.clone()
                })
                .collect();
            segments[0].reached = Some(Reached {
                next: None,
                cut_short,
            });
            segments
        };
        // Four of the five still work.
        let known = page(5, 4, false);
        assert!(worse(&page(3, 3, true), &known));
        assert!(!worse(&page(4, 4, true), &known));
        // Three are all there are now.
        assert!(!worse(&page(3, 3, false), &known));
        assert!(!worse(&page(1, 1, true), &page(5, 0, false)));
    }

    #[test]
    fn two_dates_list_the_first_after_the_page_unless_its_waits_end() {
        let date = |departs, next| {
            let mut segments = plan(&whole_day(Duration::from_secs(60))).expect("a plan");
            let journey = &mut segments[0].itineraries[0];
            (journey.departure_min, journey.arrival_min) = (departs, departs + 60);
            segments[0].reached = Some(Reached {
                next,
                cut_short: false,
            });
            segments
        };
        for (waits_hold, departures, next) in
            [(None, &[540, 650][..], 651), (Some(120), &[540], 601)]
        {
            let page = Page::new(
                5,
                Duration::ZERO,
                Asked {
                    date: DATE,
                    time: TimeBound::DepartAfter(480),
                    minutes: 120,
                    waits_hold,
                    two_dates: true,
                },
            );
            let merged = merge_dates(date(540, None), &date(650, Some(651)), &page);
            let listed: Vec<u32> = merged[0]
                .itineraries
                .iter()
                .map(|journey| journey.departure_min)
                .collect();
            assert_eq!(listed, departures);
            assert_eq!(reached(&merged).next, Some(next));
        }
    }

    #[test]
    fn two_dates_other_routes_come_last_and_are_no_departure() {
        type Trains<'a> = &'a [(&'a str, u32)];
        let date = |departures: Trains<'_>, routes: Trains<'_>| {
            let mut segments = plan(&whole_day(Duration::from_secs(60))).expect("a plan");
            let one = segments[0].itineraries.remove(0);
            let on = |&(uid, departs): &(&str, u32), route: bool| {
                let mut journey = one.clone();
                (journey.departure_min, journey.arrival_min) = (departs, departs + 60);
                journey.alternative = route.then_some(AlternativeRoute::default());
                for leg in &mut journey.legs {
                    if let PlannedLeg::Train { train_uid, .. } = leg {
                        *train_uid = uid.to_string();
                    }
                }
                journey
            };
            segments[0].itineraries = departures
                .iter()
                .map(|train| on(train, false))
                .chain(routes.iter().map(|train| on(train, true)))
                .collect();
            segments[0].reached = Some(Reached::default());
            segments
        };
        let page = whole_day(Duration::ZERO);
        // The first date's B leaves before the other's, which is a departure.
        let earlier = date(&[("A", 540)], &[("B", 530), ("C", 535)]);
        let later = date(&[("B", 650)], &[("C", 535), ("D", 545), ("E", 555)]);
        for (one, other) in [(&earlier, &later), (&later, &earlier)] {
            let merged = merge_dates(one.clone(), other, &page);
            let listed: Vec<(String, bool)> = merged[0]
                .itineraries
                .iter()
                .map(|journey| {
                    let ride = candidate(vec![journey.clone()], None).rides.concat();
                    (ride, journey.alternative.is_some())
                })
                .collect();
            let expected = [("A", false), ("B", false), ("C", true), ("D", true)];
            assert_eq!(
                listed,
                expected.map(|(uid, route)| (uid.to_string(), route))
            );
        }
    }

    #[test]
    fn a_page_covers_so_much_of_the_day_and_no_more_than_its_waits() {
        let next = DATE.succ_opt().expect("a date");
        let until = |time, minutes, waits_hold, date| {
            let page = Page::new(
                5,
                Duration::ZERO,
                Asked {
                    date: DATE,
                    time,
                    minutes,
                    waits_hold,
                    two_dates: false,
                },
            );
            (
                page.until(date),
                page.walk_holds(date).map(|holds| holds.until),
            )
        };
        let after = TimeBound::DepartAfter;
        let by = TimeBound::ArriveBy;
        assert_eq!(until(after(480), 240, None, DATE), (720, None));
        assert_eq!(until(after(480), 240, Some(120), DATE), (600, Some(600)));
        assert_eq!(until(after(480), 60, Some(120), DATE), (540, Some(600)));
        assert_eq!(until(by(480), 240, None, DATE), (240, None));
        assert_eq!(until(by(60), 240, Some(120), DATE), (0, Some(0)));
        // The next date's part of the same page.
        assert_eq!(until(after(1320), 240, Some(60), next), (0, Some(0)));
        assert_eq!(until(after(1320), 240, None, next), (120, None));
        assert_eq!(until(after(600), 240, None, next), (0, None));
        assert_eq!(until(by(1500), 240, None, next), (0, None));
    }

    #[test]
    fn a_bad_page_length_is_the_default() {
        for (raw, minutes) in [
            (None, 240),
            (Some("90"), 90),
            (Some(" 2880 "), 2880),
            (Some("2881"), 240),
            (Some("0"), 240),
            (Some("4h"), 240),
        ] {
            assert_eq!(parse_page_minutes(raw), minutes, "{raw:?}");
        }
    }

    #[test]
    fn a_ride_is_never_longer_by_more_than_the_longest_wait() {
        assert!(f64::from(RIDE_SLACK_MINUTES) >= super::super::tfl_access::MAX_WAIT_MINUTES);
    }

    #[test]
    fn a_search_past_the_trains_is_not_run() {
        let trains = Some((300, 1400));
        assert!(past_the_trains(Direction::DepartAfter, 1401, trains));
        assert!(!past_the_trains(Direction::DepartAfter, 1400, trains));
        // Trains that have all left can still arrive in time.
        assert!(!past_the_trains(Direction::ArriveBy, 1500, trains));
        assert!(past_the_trains(Direction::ArriveBy, 299, trains));
        assert!(past_the_trains(Direction::ArriveBy, 600, None));
    }
}
