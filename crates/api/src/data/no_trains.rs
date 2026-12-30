//! Which catalogue lines have no trains in the published timetable of a day
//! (DS-1299): a once-a-week service, a closed Sunday, engineering work, an
//! amended strike timetable. The status routes and the line
//! timetable say so (`noTrains`).
//!
//! **Only when the timetable says it.** A line has no trains on a day when
//! all of these hold; anything else is "don't know" and nothing is said:
//!
//! - its trains for the day are published, and worked out for this api's
//!   catalogue (`derivation`) with membership (`has_scope`). A missing day,
//!   a population that didn't decode (no summaries) and a catalogue change
//!   all fail this;
//! - no train of the day is the line's own, and none calls at two of its
//!   stations, whatever its `scope`: `touch` only means that its way along
//!   the line wasn't recognised, as with a diversion or a train that skips
//!   most stops. Trains that only pass, or call at one station (a hub), take
//!   nobody along the line. Buses are not trains, but `buses` says they run.
//!   A ferry between two of its stations counts as a train, so that nothing
//!   is said;
//! - some catalogue line does have services that day, and no more than half
//!   of them are without trains, Christmas aside. `schedule-reference` would
//!   write every line's day empty from a delivery without schedules, and
//!   most of them from an old one past its trains' last dates;
//! - no train of the day before calls at the line after midnight. Those are
//!   trains of that day to a passenger, but not to the timetable;
//! - the planner's calling points of the day are published, and have no
//!   train that calls at two of its stations either ([`check`]). They don't
//!   depend on the catalogue the line's own trains were worked out for,
//!   which an empty day can't tell, and nor can summaries that `ds-migrate
//!   backfill-line-train-summaries` rewrote: it works from the trains that
//!   were stored for the old stations.
//!
//! For today it also waits until the last of yesterday's trains, which may
//! be late, is off the line ([`quiet_from`]). When yesterday isn't known, a
//! day is only spoken of from its [`NOON`]. The status routes say nothing
//! either while the live figures have seen a train ([`seen_live`]): one
//! added after the timetable was published is not in it.
//!
//! **In the background.** The planner's calling points take about half a
//! second to read for each day, so today's are checked in the background,
//! once per timetable delivery and day, and only for the lines that look
//! empty. Until that is done nothing is said, except of a line that was
//! checked for the same day before a new delivery.
//!
//! **The next day with trains** is tomorrow, or else the same search goes on
//! up to [`NEXT_DAYS`] ahead, from tomorrow when its own timetable doesn't
//! have the trains. Until it is done, and when it finds nothing, there is no
//! date.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{Datelike, NaiveDate, Timelike};
use common::{LineStatus, SampleAvailability};
use sqlx::PgPool;

use super::line_train_summaries::{
    DAY, LineStations, RUNNING_DELAY_GRACE_MINUTES, derivation_fingerprint,
};
use crate::app::App;

/// How long one read of a day is used for.
const READ_TTL: Duration = Duration::from_secs(60);
/// How long a failed read is not tried again.
const FAILED_TTL: Duration = Duration::from_secs(10);
/// The routes wait this long at most.
const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a failed search is not tried again.
const SEARCH_RETRY: Duration = Duration::from_secs(600);
/// How far ahead the next day with trains is looked for: two weekends.
const NEXT_DAYS: u64 = 14;
/// How many days other than today are kept.
const KEPT_DAYS: usize = 16;
/// Midday, in minutes after midnight: the previous day's trains, when they
/// aren't known, are taken to be gone.
const NOON: i32 = 12 * 60;

/// CIF train statuses of buses, as SQL: permanent and short-term.
const BUS_STATUSES: &str = "('B', '5')";

/// A line without trains on a day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoTrains {
    pub date: NaiveDate,
    /// The next day with trains, when known.
    pub next_date: Option<NaiveDate>,
    /// Buses call at two or more of the line's stations.
    pub buses: bool,
}

/// What the timetable of one day says about one line. A line that is not
/// known has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineDay {
    Trains,
    None { buses: bool },
}

/// A line without trains on a day.
#[derive(Debug, Clone, Copy)]
struct Empty {
    buses: bool,
    /// The minute from which the previous day's trains are gone; `None` when
    /// they aren't known.
    quiet_from: Option<i32>,
}

/// What the planner's calling points say of the lines that look empty.
#[derive(Debug, Default, Clone)]
struct Checked {
    /// Without trains there either.
    none: HashSet<String>,
    /// Without trains the day before, of those whose own timetable didn't
    /// tell.
    none_before: HashSet<String>,
}

impl Checked {
    /// The minute from which nothing runs on the line, when it has no trains.
    fn quiet_from(&self, line_id: &str, empty: &Empty) -> Option<i32> {
        let before = || self.none_before.contains(line_id).then_some(0);
        self.none
            .contains(line_id)
            .then(|| empty.quiet_from.or_else(before).unwrap_or(NOON))
    }
}

/// Today, as read from the database.
#[derive(Debug, Default)]
struct Today {
    lines: HashMap<String, Empty>,
    /// Those of `lines` with trains tomorrow.
    tomorrow: HashSet<String>,
}

struct Cached<T> {
    read_at: Instant,
    ttl: Duration,
    date: NaiveDate,
    value: Arc<T>,
}

impl<T: Default> Cached<T> {
    /// What `read` gives, within [`READ_TIMEOUT`]. A failure is kept as
    /// nothing, for a shorter time.
    async fn read(date: NaiveDate, read: impl Future<Output = Result<T>>) -> Self {
        let read = tokio::time::timeout(READ_TIMEOUT, read)
            .await
            .map_err(anyhow::Error::from)
            .and_then(|read| read);
        let (value, ttl) = match read {
            Ok(value) => (Arc::new(value), READ_TTL),
            Err(error) => {
                tracing::warn!(?error, %date, "could not read which lines have no trains");
                (Arc::default(), FAILED_TTL)
            }
        };
        Self {
            read_at: Instant::now(),
            ttl,
            date,
            value,
        }
    }

    fn fresh(&self) -> bool {
        self.read_at.elapsed() < self.ttl
    }
}

enum SearchState {
    Running,
    Done,
    /// When.
    Failed(Instant),
}

/// The background search, for one delivery and date.
struct Search {
    date: NaiveDate,
    delivery: Option<String>,
    /// The lines it was for.
    asked: HashSet<String>,
    state: SearchState,
    checked: Checked,
    /// The next days with trains.
    dates: HashMap<String, NaiveDate>,
}

/// Held by the app: the lines without trains, and the days they run again.
#[derive(Default)]
pub struct NoTrainsCache {
    /// Held across the read, so requests at the same time share one.
    today: tokio::sync::Mutex<Option<Cached<Today>>>,
    /// Days other than today, for the timetable: the lines without trains.
    others: Mutex<Vec<Cached<HashMap<String, Empty>>>>,
    search: Mutex<Option<Search>>,
}

/// The catalogue lines with what their summaries must be derived from.
fn wanted(lines: &[common::LineDefinition]) -> (Vec<String>, Vec<String>) {
    lines
        .iter()
        .map(|line| {
            let stations = LineStations::from_definition(line);
            (line.id.clone(), derivation_fingerprint(&stations))
        })
        .unzip()
}

/// Whether so many lines without trains can't be right, `empty` of `known`:
/// an old timetable, past the last date of its trains, reads the same.
fn implausible(date: NaiveDate, empty: usize, known: usize) -> bool {
    let christmas = date.month() == 12 && matches!(date.day(), 25 | 26);
    !christmas && empty * 2 > known
}

/// What `date`'s own timetable says about each line, by the rules in the
/// module doc that are about the day alone. An empty day is taken as it is:
/// [`check`] tells whether it was for the line's present stations. Empty when no line has any service, or
/// too many have no trains. `lines` must be the whole catalogue.
async fn line_days(
    pool: &PgPool,
    lines: &[common::LineDefinition],
    date: NaiveDate,
) -> Result<HashMap<String, LineDay>> {
    let (ids, derivations) = wanted(lines);
    // A line's own trains are looked for first, in the index: most lines
    // have some, and then little else about them is read. `population` is
    // only read (and decompressed) for a line without summaries: an empty
    // one, or one that didn't decode.
    let rows: Vec<(String, bool, bool, bool, bool)> = sqlx::query_as(&format!(
        r"
        WITH facts AS (
            SELECT w.line_id, w.derivation,
                   EXISTS (
                       SELECT 1 FROM line_train_summaries t
                       WHERE t.line_id = w.line_id AND t.service_date = $1 AND t.scope = 'line'
                   ) OR EXISTS (
                       SELECT 1 FROM line_train_summaries t
                       WHERE t.line_id = w.line_id AND t.service_date = $1
                         AND COALESCE(t.train_status, '') NOT IN {BUS_STATUSES}
                         AND jsonb_array_length(t.on_line_stops) >= 2
                   ) AS trains
            FROM unnest($2::text[], $3::text[]) AS w(line_id, derivation)
        )
        SELECT f.line_id, f.trains, s.derivation IS NOT NULL AS present,
               CASE WHEN s.derivation IS NULL THEN
                        p.population = '[]'::jsonb
                    WHEN f.trains THEN s.derivation = f.derivation
                    ELSE NOT EXISTS (
                        SELECT 1 FROM line_train_summaries t
                        WHERE t.line_id = f.line_id AND t.service_date = $1
                          AND (t.derivation <> f.derivation OR NOT t.has_scope OR t.scope IS NULL)
                    ) END AS known,
               CASE WHEN f.trains THEN false ELSE EXISTS (
                   SELECT 1 FROM line_train_summaries t
                   WHERE t.line_id = f.line_id AND t.service_date = $1
                     AND t.train_status IN {BUS_STATUSES}
                     AND jsonb_array_length(t.on_line_stops) >= 2
               ) END AS buses
        FROM facts f
        JOIN schedule_line_population p ON p.line_id = f.line_id AND p.service_date = $1
        LEFT JOIN LATERAL (
            -- The same on every row of a line's day.
            SELECT t.derivation FROM line_train_summaries t
            WHERE t.line_id = f.line_id AND t.service_date = $1
            LIMIT 1
        ) s ON true
        "
    ))
    .bind(date)
    .bind(&ids)
    .bind(&derivations)
    .fetch_all(pool)
    .await?;
    if !rows.iter().any(|(_, _, present, ..)| *present) {
        return Ok(HashMap::new());
    }
    let days: HashMap<String, LineDay> = rows
        .into_iter()
        .filter(|(_, _, _, known, _)| *known)
        .map(|(id, trains, _, _, buses)| {
            let day = if trains {
                LineDay::Trains
            } else {
                LineDay::None { buses }
            };
            (id, day)
        })
        .collect();
    let empty = days.values().filter(|day| **day != LineDay::Trains).count();
    if implausible(date, empty, days.len()) {
        tracing::warn!(%date, empty, known = days.len(), "too many lines without trains to be true");
        return Ok(HashMap::new());
    }
    Ok(days)
}

/// The minute of the day from which a line is clear of yesterday's trains,
/// given when the last of them is due off it, in minutes after yesterday's
/// midnight. It may run late.
fn quiet_from(last_end: i32) -> i32 {
    (last_end + RUNNING_DELAY_GRACE_MINUTES - DAY).max(0)
}

/// `date`'s lines that look empty, from what [`line_days`] says of it and
/// from the trains of the day before. [`check`] has the last word. One of those that calls after midnight
/// counts whatever catalogue it was worked out for.
async fn without_trains(
    pool: &PgPool,
    lines: &[common::LineDefinition],
    date: NaiveDate,
) -> Result<HashMap<String, Empty>> {
    let none: HashMap<String, bool> = line_days(pool, lines, date)
        .await?
        .into_iter()
        .filter_map(|(id, day)| match day {
            LineDay::Trains => None,
            LineDay::None { buses } => Some((id, buses)),
        })
        .collect();
    if none.is_empty() {
        return Ok(HashMap::new());
    }
    let (ids, derivations) = wanted(&pick(lines, |id| none.contains_key(id)));
    let rows: Vec<(String, bool, Option<i32>)> = sqlx::query_as(&format!(
        r"
        SELECT f.line_id,
               COALESCE(s.derivation = f.derivation, false) AS known,
               (SELECT max(t.end_minute) FROM line_train_summaries t
                WHERE t.line_id = f.line_id AND t.service_date = $1
                  AND (t.scope = 'line' OR jsonb_array_length(t.on_line_stops) >= 2)
                  AND COALESCE(t.train_status, '') NOT IN {BUS_STATUSES}) AS last_end
        FROM unnest($2::text[], $3::text[]) AS f(line_id, derivation)
        LEFT JOIN LATERAL (
            SELECT t.derivation FROM line_train_summaries t
            WHERE t.line_id = f.line_id AND t.service_date = $1
            LIMIT 1
        ) s ON true
        "
    ))
    .bind(date - chrono::Days::new(1))
    .bind(&ids)
    .bind(&derivations)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, _, last_end)| last_end.is_none_or(|end| end < DAY))
        .filter_map(|(id, known, last_end)| {
            let empty = Empty {
                buses: *none.get(&id)?,
                quiet_from: last_end.map(quiet_from).or(known.then_some(0)),
            };
            Some((id, empty))
        })
        .collect())
}

/// The lines of `lines` that look empty on `date`, and which run tomorrow.
async fn read_today(
    pool: &PgPool,
    lines: &[common::LineDefinition],
    date: NaiveDate,
) -> Result<Today> {
    let none = without_trains(pool, lines, date).await?;
    if none.is_empty() {
        return Ok(Today::default());
    }
    let tomorrow = line_days(pool, lines, date + chrono::Days::new(1))
        .await?
        .into_iter()
        .filter(|(id, day)| none.contains_key(id) && *day == LineDay::Trains)
        .map(|(id, _)| id)
        .collect();
    Ok(Today {
        lines: none,
        tomorrow,
    })
}

fn pick(
    lines: &[common::LineDefinition],
    keep: impl Fn(&str) -> bool,
) -> Vec<common::LineDefinition> {
    lines
        .iter()
        .filter(|line| keep(&line.id))
        .cloned()
        .collect()
}

/// The lines of `lines` with a train calling at two of their stations on
/// `date`, from the planner's calling points. `None` when the day isn't
/// published.
async fn lines_calling(
    pool: &PgPool,
    lines: &[common::LineDefinition],
    date: NaiveDate,
) -> Result<Option<HashSet<String>>> {
    let (mut ids, mut codes, mut stations) = (Vec::new(), Vec::new(), Vec::new());
    for line in lines {
        let LineStations {
            stations: own,
            aliases,
        } = LineStations::from_definition(line);
        let aliased = aliases.into_iter().filter(|(_, to)| own.contains(to));
        for (code, station) in own
            .iter()
            .map(|crs| (crs.clone(), crs.clone()))
            .chain(aliased)
        {
            ids.push(line.id.clone());
            codes.push(code);
            stations.push(station);
        }
    }
    let (published, calling): (bool, Vec<String>) = sqlx::query_as(
        r"
        WITH places AS (
            SELECT tiploc, UPPER(crs) AS crs FROM tiploc_crs
            UNION
            SELECT s.tiploc, UPPER(s.crs) FROM stanox_crs s
            WHERE NOT EXISTS (SELECT 1 FROM tiploc_crs t WHERE t.tiploc = s.tiploc)
        ),
        stops AS (
            SELECT DISTINCT p.tiploc, w.line_id, w.station
            FROM unnest($2::text[], $3::text[], $4::text[]) AS w(line_id, crs, station)
            JOIN places p ON p.crs = w.crs
        ),
        runs AS (
            SELECT c.uid, s.line_id
            FROM schedule_calling_points_full c
            JOIN stops s ON s.tiploc = c.tiploc
            WHERE c.service_date = $1
              AND (c.public_arrival IS NOT NULL OR c.public_departure IS NOT NULL)
            GROUP BY c.uid, s.line_id
            HAVING count(DISTINCT s.station) >= 2
        )
        SELECT EXISTS (SELECT 1 FROM schedule_calling_points_full WHERE service_date = $1),
               ARRAY(
                   SELECT DISTINCT r.line_id
                   FROM runs r
                   LEFT JOIN schedule_services v ON v.service_date = $1 AND v.uid = r.uid
                   WHERE COALESCE(v.mode, 'train') NOT IN ('bus', 'replacement_bus')
               )
        ",
    )
    .bind(date)
    .bind(&ids)
    .bind(&codes)
    .bind(&stations)
    .fetch_one(pool)
    .await?;
    Ok(published.then(|| calling.into_iter().collect()))
}

/// Those of `lines` that have no train by [`lines_calling`]. None, when the
/// day isn't published there.
async fn without_calling(
    pool: &PgPool,
    lines: Vec<common::LineDefinition>,
    date: NaiveDate,
) -> Result<HashSet<String>> {
    if lines.is_empty() {
        return Ok(HashSet::new());
    }
    let Some(calling) = lines_calling(pool, &lines, date).await? else {
        return Ok(HashSet::new());
    };
    let ids = lines.into_iter().map(|line| line.id);
    Ok(ids.filter(|id| !calling.contains(id)).collect())
}

/// Which of `empty`, the lines that look empty on `date`, have no trains in
/// the planner's calling points either. None, when the day isn't published
/// there.
async fn check(
    pool: &PgPool,
    lines: &[common::LineDefinition],
    empty: &HashMap<String, Empty>,
    date: NaiveDate,
) -> Result<Checked> {
    let none = without_calling(pool, pick(lines, |id| empty.contains_key(id)), date).await?;
    let unsure = pick(lines, |id| {
        none.contains(id)
            && empty
                .get(id)
                .is_some_and(|empty| empty.quiet_from.is_none())
    });
    let none_before = without_calling(pool, unsure, date - chrono::Days::new(1)).await?;
    Ok(Checked { none, none_before })
}

/// The next day with trains after `today`, for each of `lines`. A day that
/// isn't published could have been the next one, so nothing after it counts.
async fn search_next(
    pool: &PgPool,
    lines: Vec<common::LineDefinition>,
    today: NaiveDate,
) -> Result<HashMap<String, NaiveDate>> {
    let mut found = HashMap::new();
    let mut left = lines;
    for ahead in 1..=NEXT_DAYS {
        if left.is_empty() {
            break;
        }
        let date = today + chrono::Days::new(ahead);
        let Some(calling) = lines_calling(pool, &left, date).await? else {
            break;
        };
        left.retain(|line| !calling.contains(&line.id));
        found.extend(calling.into_iter().map(|id| (id, date)));
    }
    Ok(found)
}

/// Whether the live figures of a line have seen a train.
pub fn seen_live(statuses: &[LineStatus]) -> bool {
    statuses.iter().any(|status| {
        let seen =
            |stats: &Option<common::SampleStats>| stats.as_ref().is_some_and(|s| s.total > 0);
        seen(&status.sample_stats)
            || seen(&status.full_coverage_stats)
            || match &status.sample_availability {
                SampleAvailability::NoCoverage => false,
                SampleAvailability::BelowThreshold { observed, .. } => *observed > 0,
                SampleAvailability::Available(stats) => stats.total > 0,
            }
    })
}

impl NoTrainsCache {
    async fn today(&self, app: &App, date: NaiveDate) -> Arc<Today> {
        let mut cached = self.today.lock().await;
        if let Some(entry) = &*cached
            && entry.date == date
            && entry.fresh()
        {
            return Arc::clone(&entry.value);
        }
        let read = read_today(&app.database, &app.config.lines, date);
        let entry = Cached::read(date, read).await;
        let today = Arc::clone(&entry.value);
        *cached = Some(entry);
        drop(cached);
        Self::start_search(app, date, &today);
        today
    }

    /// The lines without trains on a day other than today. Requests at the
    /// same time may each read it.
    async fn other_day(&self, app: &App, date: NaiveDate) -> Arc<HashMap<String, Empty>> {
        {
            let others = self.others.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = others.iter().find(|e| e.date == date && e.fresh()) {
                return Arc::clone(&entry.value);
            }
        }
        let read = async {
            let (pool, lines) = (&app.database, &app.config.lines);
            let mut day = without_trains(pool, lines, date).await?;
            let checked = check(pool, lines, &day, date).await?;
            day.retain(|id, empty| {
                empty.quiet_from = checked.quiet_from(id, empty);
                empty.quiet_from.is_some()
            });
            Ok(day)
        };
        let entry = Cached::read(date, read).await;
        let day = Arc::clone(&entry.value);
        let mut others = self.others.lock().unwrap_or_else(PoisonError::into_inner);
        others.retain(|e| e.date != date && e.fresh());
        if others.len() >= KEPT_DAYS {
            others.remove(0);
        }
        others.push(entry);
        day
    }

    /// Starts the search in the background, unless no line needs it. The
    /// search itself ends early when it was done (or is running) for this
    /// date and delivery.
    fn start_search(app: &App, date: NaiveDate, today: &Arc<Today>) {
        if today.lines.is_empty() {
            return;
        }
        let (app, today) = (Arc::clone(app), Arc::clone(today));
        tokio::spawn(async move {
            app.no_trains
                .search(&app.database, &app.config.lines, date, &today)
                .await;
        });
    }

    async fn search(
        &self,
        pool: &PgPool,
        lines: &[common::LineDefinition],
        date: NaiveDate,
        today: &Today,
    ) {
        let delivery =
            match ds_store::schedule::last_completed_schedule_reference_publish(pool).await {
                Ok(delivery) => delivery,
                Err(error) => {
                    tracing::warn!(?error, "could not read the last timetable publish");
                    return;
                }
            };
        {
            let mut search = self.search.lock().unwrap_or_else(PoisonError::into_inner);
            let before = search.take_if(|entry| {
                entry.date != date
                    || entry.delivery != delivery
                    || match entry.state {
                        SearchState::Running => false,
                        SearchState::Done => today.lines.keys().any(|id| !entry.asked.contains(id)),
                        SearchState::Failed(at) => at.elapsed() >= SEARCH_RETRY,
                    }
            });
            if search.is_some() {
                return;
            }
            // The day's lines without trains are read again every minute, so
            // what was checked before still holds for the same day.
            let checked = before
                .filter(|entry| entry.date == date)
                .map(|entry| entry.checked)
                .unwrap_or_default();
            *search = Some(Search {
                date,
                delivery: delivery.clone(),
                asked: today.lines.keys().cloned().collect(),
                state: SearchState::Running,
                checked,
                dates: HashMap::new(),
            });
        }
        // Nothing when another search has started since.
        let update = |change: &dyn Fn(&mut Search)| {
            let mut search = self.search.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = search
                .as_mut()
                .filter(|entry| entry.date == date && entry.delivery == delivery)
            {
                change(entry);
            }
        };
        let found = async {
            let checked = check(pool, lines, &today.lines, date).await?;
            update(&|entry| entry.checked = checked.clone());
            let lines = pick(lines, |id| {
                checked.none.contains(id) && !today.tomorrow.contains(id)
            });
            search_next(pool, lines, date).await
        };
        match found.await {
            Ok(dates) => update(&|entry| {
                entry.dates.clone_from(&dates);
                entry.state = SearchState::Done;
            }),
            Err(error) => {
                tracing::warn!(?error, %date, "could not search the timetable for the lines' trains");
                update(&|entry| entry.state = SearchState::Failed(Instant::now()));
            }
        }
    }

    /// What is said of the lines without trains on `date`, today: each with
    /// the minute from which nothing runs on it.
    fn searched(&self, today: &Today, date: NaiveDate) -> HashMap<String, (i32, NoTrains)> {
        let search = self.search.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(search) = search.as_ref().filter(|entry| entry.date == date) else {
            return HashMap::new();
        };
        let lines = today.lines.iter().filter_map(|(id, empty)| {
            let next_date = if today.tomorrow.contains(id) {
                date.succ_opt()
            } else {
                search.dates.get(id).copied()
            };
            let none = NoTrains {
                date,
                next_date,
                buses: empty.buses,
            };
            Some((id.clone(), (search.checked.quiet_from(id, empty)?, none)))
        });
        lines.collect()
    }
}

fn catalogued(app: &App, line_id: &str) -> bool {
    app.config.lines.iter().any(|line| line.id == line_id)
}

/// Which of `line_ids` have no trains today, at the current time in London.
/// Never fails: what can't be read is not said. Nothing is read unless one
/// of them is in the catalogue (`TfL`'s own lines aren't).
pub async fn today<'a>(
    app: &App,
    line_ids: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, NoTrains> {
    if !line_ids.into_iter().any(|id| catalogued(app, id)) {
        return HashMap::new();
    }
    let now = crate::routes::london_now();
    let date = now.date_naive();
    let minute = i32::try_from(now.hour() * 60 + now.minute()).unwrap_or(0);
    let today = app.no_trains.today(app, date).await;
    app.no_trains
        .searched(&today, date)
        .into_iter()
        .filter(|(_, (quiet_from, _))| minute >= *quiet_from)
        .map(|(id, (_, none))| (id, none))
        .collect()
}

/// Whether `date`'s timetable has no trains for one line, with the next day
/// only for today. Never fails, as [`today`]. It doesn't wait for late
/// trains of the day before, only for noon when they aren't known.
pub async fn on_date(app: &App, line_id: &str, date: NaiveDate) -> Option<NoTrains> {
    if !catalogued(app, line_id) {
        return None;
    }
    let now = crate::routes::london_now().naive_local();
    let (quiet_from, none) = if date == now.date() {
        let today = app.no_trains.today(app, date).await;
        app.no_trains.searched(&today, date).remove(line_id)?
    } else {
        let day = app.no_trains.other_day(app, date).await;
        let empty = day.get(line_id)?;
        let none = NoTrains {
            date,
            next_date: None,
            buses: empty.buses,
        };
        (empty.quiet_from?, none)
    };
    let noon = date.and_hms_opt(12, 0, 0)?;
    (quiet_from < NOON || now >= noon).then_some(none)
}

#[cfg(test)]
mod db_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_quiet_once_yesterdays_last_train_and_its_delay_are_over() {
        assert_eq!(quiet_from(20 * 60), 0);
        assert_eq!(quiet_from(23 * 60), 2 * 60);
    }

    #[test]
    fn most_lines_are_only_without_trains_at_christmas() {
        let date = |month, day| NaiveDate::from_ymd_opt(2026, month, day).expect("date");
        assert!(!implausible(date(1, 7), 125, 250));
        assert!(implausible(date(1, 7), 126, 250));
        assert!(!implausible(date(12, 25), 249, 250));
        assert!(!implausible(date(12, 26), 200, 250));
        assert!(implausible(date(12, 27), 200, 250));
    }

    #[test]
    fn a_live_train_is_one_seen_by_either_source() {
        let status = |availability: &str, extra: &str| -> LineStatus {
            serde_json::from_str(&format!(
                r#"{{"severity": 10, "reason": "Good Service",
                    "validity": {{"from_date": "2026-12-30T00:00:00Z", "to_date": null,
                                  "is_now": true}},
                    "sample_availability": {availability}{extra}}}"#
            ))
            .expect("status")
        };
        let coverage = |total: usize| {
            format!(
                r#", "full_coverage_stats": {{"total": {total}, "delayed": 0, "cancelled": 0,
                     "skipped": 0, "avg_delay_minutes": 0.0}}"#
            )
        };
        let below =
            |n: usize| format!(r#"{{"state": "below-threshold", "observed": {n}, "required": 3}}"#);
        assert!(!seen_live(&[]));
        assert!(!seen_live(&[status(r#"{"state": "no-coverage"}"#, "")]));
        assert!(!seen_live(&[status(&below(0), &coverage(0))]));
        assert!(seen_live(&[status(&below(1), "")]));
        assert!(seen_live(&[status(&below(0), &coverage(1))]));
    }
}
