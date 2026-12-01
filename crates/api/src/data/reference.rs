//! Read-only type-ahead search over the `stations`/`tocs` reference
//! tables. See
//! docs/superpowers/specs/2026-07-11-operator-station-autocomplete-design.md.
//!
//! Uses runtime-checked `sqlx::query_as` rather than the `query_as!`
//! macro family, matching `queries.rs`'s established rationale: the
//! macros need a live DB or a checked-in `.sqlx` cache at compile time,
//! which this workspace deliberately doesn't carry.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::Serialize;
use sqlx::PgPool;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, sqlx::FromRow, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct Suggestion {
    pub code: String,
    pub name: String,
    /// Only on a `?stops=true` station search's bus stops and ferry
    /// terminals: `bus` or `ferry`. Absent for a station or operator.
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<crate::ts_values::LocationSuggestionKind>")]
    pub kind: Option<String>,
    /// The stop's parent station, when it has one (same rule as
    /// `JourneyStop.parentCrs`).
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_crs: Option<String>,
    /// Only on a station search result that has no `stations` row: a stop
    /// the timetable calls at (a Tyne and Wear Metro stop, an Underground
    /// stop, a rail replacement bus stop, a rail platform group): `rail`,
    /// `metro`, `underground` or `bus`. Absent for a National Rail station
    /// and for an operator. `GET /public/stations/{crs}/board` serves the
    /// stop's code.
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<crate::ts_values::StationSearchMode>")]
    pub mode: Option<String>,
}

impl Suggestion {
    /// A bus stop or ferry terminal as a planner location suggestion:
    /// `tiploc:KESWICK`, `Keswick (bus)`.
    pub fn from_location(location: &crate::data::tiploc_locations::LocationInfo) -> Self {
        Suggestion {
            code: location.code(),
            name: location.search_label(),
            kind: Some(
                match location.location_type {
                    common::location_naming::LocationType::FerryTerminal => "ferry",
                    _ => "bus",
                }
                .to_string(),
            ),
            parent_crs: location.parent_crs.clone(),
            mode: None,
        }
    }
}

/// A station returned by [`nearest_stations`]: the same `code`/`name` shape
/// as [`Suggestion`] plus the great-circle distance from the caller's point,
/// in kilometres (this app has no other established distance unit anywhere
/// in its schema or docs -- see `docs/superpowers/specs/2026-08-31-other-uk-
/// transit-networks-research.md` and `2026-09-05-ireland-vs-northern-
/// ireland-friction-research.md`, both of which quote UK/Ireland network
/// distances in km -- so km is the default for a UK-facing app rather than
/// miles).
#[derive(Debug, Clone, Serialize, sqlx::FromRow, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct NearbyStation {
    pub code: String,
    pub name: String,
    pub distance_km: f64,
}

/// Matches `q` as a case-insensitive substring of either the CRS code or
/// the station name, ranked in three tiers: exact code match, then
/// name-prefix match, then any other substring match, alphabetical within
/// each tier.
///
/// The ranking exists because plain `ORDER BY name` demonstrably buries
/// the answer to the single most likely query on this dataset: "York"
/// is a substring of ~40 Yorkshire station names, so the unranked query
/// returned Bentley (South Yorkshire), Bramley (West Yorkshire),
/// Chapeltown (South Yorkshire) and Clapham (North Yorkshire) above the
/// 20-row cap while York itself was never visible
/// (docs/superpowers/specs/2026-09-02-frontend-ui-ux-review.md §F1).
///
/// This overrides the autocomplete spec's Non-goal that "plain substring
/// `ILIKE` on code or name is enough for a list this size"
/// (docs/superpowers/specs/2026-07-11-operator-station-autocomplete-design.md:23-24).
/// The substring matching *is* still enough -- the WHERE clause is
/// unchanged and nothing that matched before stops matching -- but the
/// ordering was not. Still no `pg_trgm`, still no index: the CASE is
/// evaluated on rows the existing sequential scan already produced. The
/// route now serves the same answer from memory ([`search_stations_cached`]);
/// this query is the reference it is tested against.
///
/// Two callers depend on this ordering for correctness, not just display:
/// `StationSearchForm`'s "Look up" button navigates to `suggestions[0]`
/// when the typed text isn't an exact match (frontend/app/stations/
/// StationSearchForm.tsx:27), and `getStationName` filters this response
/// for an exact code match (frontend/lib/api.ts:115-121) -- which the
/// 20-row cap could truncate out of the window for a code whose letters
/// are a common name substring (WAT also matches Blackwater, Bridgwater,
/// Waterbeach, Watford Junction...). Exact-code-first makes that row
/// always row 1, so it can never be capped away.
///
/// Escapes `%`, `_`, and the ILIKE escape character `\` itself in a
/// caller-supplied search term, so it can be safely embedded inside a
/// hand-built `ILIKE` pattern (always paired with an explicit
/// `ESCAPE '\'` clause on the query side -- Postgres's default escape
/// character IS already `\`, but relying on the implicit default instead
/// of naming it is exactly what left this un-obvious to begin with).
///
/// Two distinct bugs this fixes:
///   - A caller-supplied term ending in an odd number of backslashes (e.g.
///     a trailing lone `\`) makes Postgres reject the whole query with
///     "ERROR: invalid escape string" -- a runtime error, not a merely
///     wrong result -- which surfaced as an unhandled `500` from
///     `routes::reference::search_stations`/`search_tocs` for any
///     anonymous caller who typed (or a scanner sent) a backslash. See
///     finding "Station search 500s on a trailing-backslash query" (route
///     layer) / "Station search ILIKE doesn't escape % _ \\" (this
///     function, the core layer both callers share -- fixed once, here,
///     rather than duplicated at the route).
///   - Even without a trailing backslash, an unescaped `%`/`_` in the
///     search term is interpreted as an ILIKE wildcard rather than a
///     literal character, silently broadening the match (e.g. searching
///     for a station literally named with a `%` would match everything).
///
/// `q` must already be trimmed and non-empty (callers go through
/// `routes::reference::sanitize_query` first). Wildcard/escape-character
/// handling is this function's own job, not the caller's -- see
/// [`escape_ilike_pattern`].
pub async fn search_stations(pool: &PgPool, q: &str, limit: i64) -> Result<Vec<Suggestion>> {
    let escaped = escape_ilike_pattern(q);
    let contains = format!("%{escaped}%");
    let prefix = format!("{escaped}%");
    let rows: Vec<Suggestion> = sqlx::query_as(
        "SELECT crs AS code, name FROM stations \
         WHERE crs ILIKE $1 ESCAPE '\\' OR name ILIKE $1 ESCAPE '\\' \
         ORDER BY \
           CASE \
             WHEN crs ILIKE $2 ESCAPE '\\' THEN 0 \
             WHEN name ILIKE $3 ESCAPE '\\' THEN 1 \
             ELSE 2 \
           END, \
           name \
         LIMIT $4",
    )
    .bind(&contains)
    .bind(&escaped)
    .bind(&prefix)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// How long [`search_stations_cached`] serves its in-memory list before
/// reading `stations` again: a new or renamed station is found within this.
const STATION_LIST_TTL: Duration = Duration::from_secs(5 * 60);

/// One station of the in-memory list, with its lower-cased match keys.
#[derive(Debug, Clone)]
pub(crate) struct ListedStation {
    code: String,
    name: String,
    code_key: String,
    name_key: String,
    /// `Some` for a stop with no `stations` row ([`load_unlisted_stops`]).
    mode: Option<&'static str>,
}

impl ListedStation {
    fn new(code: String, name: String) -> Self {
        Self {
            mode: None,
            code_key: code.trim().to_lowercase(),
            name_key: name.to_lowercase(),
            code,
            name,
        }
    }
}

struct StationList {
    loaded_at: Instant,
    stations: Arc<[ListedStation]>,
}

static STATION_LIST: LazyLock<Mutex<Option<StationList>>> = LazyLock::new(|| Mutex::new(None));

/// Every station, in the database's own name order (its collation, so the
/// in-memory ranking breaks ties exactly as `ORDER BY name` does).
pub(crate) async fn load_station_list(pool: &PgPool) -> Result<Vec<ListedStation>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT crs, name FROM stations ORDER BY name, crs")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(code, name)| ListedStation::new(code, name))
        .collect())
}

/// How many service dates, from today, [`load_unlisted_stops`] looks across
/// for a timetabled call (a late delivery can leave today empty).
const UNLISTED_STOP_DAYS: u64 = 7;

/// [`load_unlisted_stops`]'s read: `$1` is the dates.
const UNLISTED_STOPS_SQL: &str = "SELECT c.crs, c.name, o.operator_atoc \
         FROM (SELECT UPPER(t.crs) AS crs, MIN(t.station_name) AS name \
                 FROM tiploc_crs t \
                WHERE NOT EXISTS (SELECT 1 FROM stations s \
                                   WHERE UPPER(s.crs::text) = UPPER(t.crs)) \
                GROUP BY UPPER(t.crs)) c \
         CROSS JOIN LATERAL (SELECT d.operator_atoc \
                               FROM schedule_destination_departures d \
                              WHERE d.service_date = ANY($1::date[]) \
                                AND d.origin_crs = c.crs \
                              LIMIT 1) o \
         ORDER BY c.name, c.crs";

/// The mode label of a stop with no `stations` row: its first timetabled
/// operator's (`TW` Tyne and Wear Metro, `LT` London Underground), or the
/// `(BUS)` its CORPUS name carries; else `rail`.
fn stop_mode(operator: Option<&str>, corpus_name: &str) -> &'static str {
    match operator {
        Some("TW") => "metro",
        Some("LT") => "underground",
        _ if corpus_name.to_uppercase().contains("(BUS)") => "bus",
        _ => "rail",
    }
}

/// Every stop a timetabled train calls at (one of the next
/// [`UNLISTED_STOP_DAYS`] days) that has a `tiploc_crs` row but no
/// `stations` row, so a station search finds it (2026-11-29: Tyne and Wear
/// Metro stops, Underground stops and bus stops were unfindable), named
/// from its CORPUS name ([`crate::data::crs_names::normalise_corpus_name`])
/// and labelled with a mode. A rail platform group of a station that is
/// listed (`RDZ` for Reading, the catalogue's `PDX` and `SPL`) is left out:
/// it is the same place. Costs one scan of `tiploc_crs` (about 3,200 rows)
/// and one index-only probe per code without a station
/// (`schedule_destination_departures_calling_point_idx`), at most once per
/// [`STATION_LIST_TTL`].
pub(crate) async fn load_unlisted_stops(
    pool: &PgPool,
    listed: &[ListedStation],
    today: chrono::NaiveDate,
) -> Result<Vec<ListedStation>> {
    let dates: Vec<chrono::NaiveDate> = (0..UNLISTED_STOP_DAYS)
        .map(|offset| today + chrono::Days::new(offset))
        .collect();
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(UNLISTED_STOPS_SQL)
        .bind(&dates)
        .fetch_all(pool)
        .await?;
    let listed_names: std::collections::HashSet<&str> =
        listed.iter().map(|s| s.name_key.as_str()).collect();
    let aliased = crate::data::crs_names::catalogue_alias_codes();
    let mut stops: Vec<ListedStation> = rows
        .into_iter()
        .filter(|(crs, _, _)| crs.len() == 3 && crs.bytes().all(|b| b.is_ascii_uppercase()))
        .filter_map(|(crs, corpus_name, operator)| {
            let name = crate::data::crs_names::normalise_corpus_name(&corpus_name)?;
            let mode = stop_mode(operator.as_deref(), &corpus_name);
            if mode == "rail" {
                let key = name.to_lowercase();
                if aliased.contains(&crs)
                    || listed_names.contains(key.as_str())
                    || listed_names.contains(key.replace(" and ", " & ").as_str())
                {
                    return None;
                }
            }
            let mut stop = ListedStation::new(crs, name);
            stop.mode = Some(mode);
            Some(stop)
        })
        .collect();
    stops.sort_by(|a, b| a.name_key.cmp(&b.name_key).then(a.code.cmp(&b.code)));
    Ok(stops)
}

/// Every station, then every [`load_unlisted_stops`] stop: what the cached
/// search matches.
async fn load_search_list(pool: &PgPool) -> Result<Vec<ListedStation>> {
    let mut list = load_station_list(pool).await?;
    let stops = load_unlisted_stops(pool, &list, crate::routes::london_today()).await?;
    list.extend(stops);
    Ok(list)
}

/// [`search_stations`]'s answer, from a list of every station kept in
/// memory and read again every [`STATION_LIST_TTL`]: what
/// `GET /public/stations?q=` serves (2026-11-01). `stations` is about 2,600
/// rows (prod, 2026-11-01), so matching them all here takes microseconds,
/// where the query's sequential `ILIKE` scan took about 2.5 ms a keystroke
/// (`pg_stat_statements`, prod). A `pg_trgm` index was the alternative, but
/// on a table this small the planner often prefers the scan anyway, and
/// the migration role can't create the extension (it has no `CREATE` on
/// the database). One load at a time: the lock is held across the read.
pub async fn search_stations_cached(pool: &PgPool, q: &str, limit: i64) -> Result<Vec<Suggestion>> {
    let stations = {
        let mut list = STATION_LIST.lock().await;
        match list.as_ref() {
            Some(loaded) if loaded.loaded_at.elapsed() < STATION_LIST_TTL => {
                Arc::clone(&loaded.stations)
            }
            _ => {
                let stations: Arc<[ListedStation]> = load_search_list(pool).await?.into();
                *list = Some(StationList {
                    loaded_at: Instant::now(),
                    stations: Arc::clone(&stations),
                });
                stations
            }
        }
    };
    Ok(match_stations_with_groups(
        &stations,
        &crate::data::crs_groups::current(),
        q,
        limit,
    ))
}

/// [`match_stations`], and when `q` is exactly the CRS of a member of a
/// platform group (`SPL`, `PDX`: the Thameslink platforms, the Elizabeth
/// line platforms, listed as no station of their own), the group's station
/// first, as the exact code's result, so a person typing the sub-code
/// lands on the station that has its trains (`station_crs_groups`). A
/// group's own CRS is an ordinary exact match already.
pub(crate) fn match_stations_with_groups(
    stations: &[ListedStation],
    groups: &ds_store::station_groups::StationGroups,
    q: &str,
    limit: i64,
) -> Vec<Suggestion> {
    let mut hits = match_stations(stations, q, limit);
    let Some(parent) = groups
        .group_of(q.trim())
        .filter(|p| !p.eq_ignore_ascii_case(q.trim()))
    else {
        return hits;
    };
    let Some(station) = stations
        .iter()
        .find(|s| s.mode.is_none() && s.code.trim().eq_ignore_ascii_case(parent))
    else {
        return hits;
    };
    hits.retain(|hit| !hit.code.trim().eq_ignore_ascii_case(parent));
    hits.insert(
        0,
        Suggestion {
            code: station.code.clone(),
            name: station.name.clone(),
            kind: None,
            parent_crs: None,
            mode: None,
        },
    );
    hits.truncate(usize::try_from(limit).unwrap_or(0));
    hits
}

/// [`search_stations`]'s matching and ranking over `stations` (in name
/// order): `q` as a case-insensitive, literal substring of the code or the
/// name; an exact code first, then a name starting with `q`, then the
/// rest, each tier in name order (a stop with no `stations` row after the
/// stations of its tier); at most `limit`.
pub(crate) fn match_stations(stations: &[ListedStation], q: &str, limit: i64) -> Vec<Suggestion> {
    let key = q.to_lowercase();
    let mut hits: Vec<(u8, bool, usize)> = stations
        .iter()
        .enumerate()
        .filter(|(_, station)| station.code_key.contains(&key) || station.name_key.contains(&key))
        .map(|(position, station)| {
            let tier = if station.code_key == key {
                0
            } else if station.name_key.starts_with(&key) {
                1
            } else {
                2
            };
            // Within a tier a stop with no `stations` row follows every
            // station, so a station's rank never moves for one.
            (tier, station.mode.is_some(), position)
        })
        .collect();
    hits.sort_unstable();
    hits.into_iter()
        .take(usize::try_from(limit).unwrap_or(0))
        .map(|(_, _, position)| {
            let station = &stations[position];
            Suggestion {
                code: station.code.clone(),
                name: station.name.clone(),
                kind: None,
                parent_crs: None,
                mode: station.mode.map(str::to_owned),
            }
        })
        .collect()
}

/// Escapes the three characters `ILIKE` treats specially -- `%`, `_`, and
/// the escape character itself, `\` -- in a raw caller-supplied search
/// term, so the term can be embedded inside a `%…%`/`…%` pattern and
/// still only ever match itself literally rather than being reinterpreted
/// as pattern syntax the caller didn't intend.
///
/// Without this, a search term containing `%` or `_` silently matches
/// more than the caller typed (e.g. `"A_B"` matching `"AxB"`), and a term
/// ending in a lone `\` makes Postgres reject the query outright: `\` is
/// ILIKE's default escape character, so a trailing unescaped `\` leaves
/// the pattern's last escape sequence incomplete, which is a syntax
/// error, not merely a semantic surprise
/// (`ERROR: LIKE pattern must not end with escape character`).
///
/// Every `ILIKE` pattern built from caller input in this module goes
/// through this function -- both [`search_stations`] and [`search_tocs`]
/// share it, one fix instead of two copies that could drift -- and every
/// `ILIKE` clause built from its output must also carry an explicit
/// `ESCAPE '\'` so Postgres agrees `\` is the escape character (it
/// already defaults to `\` for `ILIKE`, but spelling it out ties the SQL
/// text to this function's contract instead of leaving the pairing
/// implicit).
pub(crate) fn escape_ilike_pattern(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '%' => escaped.push_str("\\%"),
            '_' => escaped.push_str("\\_"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Returns the `limit` stations nearest to (`lat`, `lon`), nearest first,
/// using the standard Haversine great-circle formula evaluated directly in
/// SQL -- no PostGIS/geo extension is installed anywhere in this codebase,
/// and at ~2,500 UK stations a full-table scan with `ORDER BY distance
/// LIMIT n` is well within budget without a bounding box or spatial index.
///
/// Stations with a `NULL` `latitude` or `longitude` (not every RDM/NRE
/// reference row carries coordinates) are excluded via the `WHERE` clause
/// rather than surfaced with a nonsense distance.
///
/// `lat`/`lon` are the caller's position in degrees; validating they're
/// finite and within the plausible [-90, 90]/[-180, 180] ranges is the
/// route layer's job (`routes::reference::normalize_coordinate`), not
/// this function's -- this function trusts its callers, matching
/// `search_stations`'s trust of its own already-sanitized `q`.
pub async fn nearest_stations(
    pool: &PgPool,
    lat: f64,
    lon: f64,
    limit: i64,
) -> Result<Vec<NearbyStation>> {
    // Haversine distance in km, Earth radius 6371 km. `LEAST` clamps the
    // `asin` argument to <= 1: without this, floating-point rounding on a
    // point very close to (or exactly at) a station's own coordinates can
    // push the intermediate value fractionally past 1, and `asin` of an
    // out-of-domain input is a Postgres runtime error, not a
    // merely-inaccurate result. No lower-bound clamp is needed: the
    // argument is `sqrt(sin(..)^2 + cos(..)*cos(..)*sin(..)^2)`, a sum of
    // squares under a square root, which is always >= 0.
    let rows: Vec<NearbyStation> = sqlx::query_as(
        "SELECT crs AS code, name, \
           2 * 6371 * asin(LEAST(1.0, sqrt( \
             sin(radians(($1::double precision - latitude) / 2)) ^ 2 + \
             cos(radians(latitude)) * cos(radians($1::double precision)) * \
             sin(radians(($2::double precision - longitude) / 2)) ^ 2 \
           ))) AS distance_km \
         FROM stations \
         WHERE latitude IS NOT NULL AND longitude IS NOT NULL \
         ORDER BY distance_km ASC \
         LIMIT $3",
    )
    .bind(lat)
    .bind(lon)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Matches `q` as a case-insensitive substring of either the ATOC code or
/// the operator name, ranked with the same three-tier `CASE` as
/// [`search_stations`] (exact code, then name prefix, then substring):
/// the two functions are the same query shape over the same kind of
/// table, and leaving this one unranked would make the operator field
/// rank e.g. "SW" below whatever sorts first alphabetically among the
/// ~30 operator names, and would make the two functions diverge for no
/// reason. Same trimmed/non-empty contract as [`search_stations`], and the
/// same [`escape_ilike_pattern`] treatment for the same reasons.
pub async fn search_tocs(pool: &PgPool, q: &str, limit: i64) -> Result<Vec<Suggestion>> {
    let escaped = escape_ilike_pattern(q);
    let contains = format!("%{escaped}%");
    let prefix = format!("{escaped}%");
    let rows: Vec<Suggestion> = sqlx::query_as(
        "SELECT atoc_code AS code, name FROM tocs \
         WHERE atoc_code ILIKE $1 ESCAPE '\\' OR name ILIKE $1 ESCAPE '\\' \
         ORDER BY \
           CASE \
             WHEN atoc_code ILIKE $2 ESCAPE '\\' THEN 0 \
             WHEN name ILIKE $3 ESCAPE '\\' THEN 1 \
             ELSE 2 \
           END, \
           name \
         LIMIT $4",
    )
    .bind(&contains)
    .bind(&escaped)
    .bind(&prefix)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Returns every TOC, ordered by name -- used where the full reference
/// set is needed up front (e.g. resolving every operator code present
/// in a table) rather than type-ahead search.
pub async fn get_all_tocs(pool: &PgPool) -> Result<Vec<Suggestion>> {
    let rows: Vec<Suggestion> =
        sqlx::query_as("SELECT atoc_code AS code, name FROM tocs ORDER BY name")
            .fetch_all(pool)
            .await?;
    Ok(rows)
}

/// Every station's CRS code, sorted: the `/stations/{crs}` pages a
/// sitemap lists (`GET /public/stations/codes`). About 2,600 rows, read
/// from the primary key alone.
pub async fn all_station_codes(pool: &PgPool) -> Result<Vec<String>> {
    let codes: Vec<String> = sqlx::query_scalar("SELECT crs::text FROM stations ORDER BY crs")
        .fetch_all(pool)
        .await?;
    Ok(codes)
}

/// How many service dates, from today, [`load_station_index`] looks across
/// for a timetabled train. `schedule-reference` publishes up to 8 days
/// ahead of `schedule_destination_departures`, and a late delivery can leave
/// today's date empty for a while, so one date would flap; a week does not.
pub(crate) const STATION_INDEX_DAYS: u64 = 7;

/// How long [`StationIndexCache`] serves one answer before reading the
/// database again (the same bound as the station list the type-ahead keeps).
const STATION_INDEX_TTL: Duration = Duration::from_secs(5 * 60);

/// One station of `GET /public/stations/index`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
pub struct StationIndexEntry {
    /// The three-letter CRS code, upper case.
    pub crs: String,
    pub name: String,
    /// Whether the station's page has real content: a catalogue line lists
    /// the station (line-status coverage), or a train in the published
    /// timetable calls there on one of the next [`STATION_INDEX_DAYS`] days.
    pub served: bool,
}

/// Every station with its name and whether it is served, sorted by CRS
/// (`GET /public/stations/index`). `covered` says whether a catalogue line
/// lists a CRS (the line catalogue is in memory, never the database; custom lines
/// are never in it). The timetable side is one `EXISTS` per station against
/// `schedule_destination_departures_calling_point_idx` (`(service_date,
/// origin_crs, ...)`, where `origin_crs` is the row's own calling point), so
/// about 2,600 index probes per date, not a scan of the table.
///
/// Not `schedule_network_departures`, which is published once a day for that
/// day's date alone: for most of each day it holds no row for today.
pub async fn load_station_index(
    pool: &PgPool,
    covered: &(dyn Fn(&str) -> bool + Sync),
    today: chrono::NaiveDate,
) -> Result<Vec<StationIndexEntry>> {
    let dates: Vec<chrono::NaiveDate> = (0..STATION_INDEX_DAYS)
        .map(|offset| today + chrono::Days::new(offset))
        .collect();
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT s.crs::text, s.name, \
                EXISTS (SELECT 1 FROM schedule_destination_departures d \
                         WHERE d.service_date = ANY($1::date[]) \
                           AND d.origin_crs = s.crs::text) \
         FROM stations s ORDER BY s.crs",
    )
    .bind(&dates)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(crs, name, timetabled)| StationIndexEntry {
            served: timetabled || covered(crs.as_str()),
            crs,
            name,
        })
        .collect())
}

/// How long [`StationIndexCache`] waits after a failed load before trying
/// again. Meanwhile it serves the last answer if it has one, else the
/// failure itself.
const STATION_INDEX_RETRY_AFTER: Duration = Duration::from_secs(10);

/// One cached [`load_station_index`] answer, shared by every request for
/// [`STATION_INDEX_TTL`]. The route is anonymous and not rate limited, and
/// the load is ~2,600 index probes, so (review finding, 2026-11):
///
/// - one load at a time (`refresh`); once there is an answer, a request
///   arriving while it is being refreshed gets the stale answer at once
///   instead of queueing behind the refresh;
/// - a failed load is remembered for [`STATION_INDEX_RETRY_AFTER`]: until
///   then requests get the stale answer, or with none the same failure,
///   without querying again. Before this a slow or failing database made
///   every queued request re-run the whole load, one after another.
pub(crate) struct StationIndexCache {
    state: std::sync::Mutex<StationIndexState>,
    refresh: Mutex<()>,
}

struct StationIndexState {
    loaded: Option<(Instant, Arc<Vec<StationIndexEntry>>)>,
    failed: Option<(Instant, Arc<anyhow::Error>)>,
}

/// What [`StationIndexCache`] can answer without loading.
enum StationIndexCached {
    Fresh(Arc<Vec<StationIndexEntry>>),
    /// Expired, or a refresh failed lately: serve it unless a refresh is due.
    Stale(Arc<Vec<StationIndexEntry>>, bool),
    /// No answer yet, and the last load failed lately.
    Failed(Arc<anyhow::Error>),
    Empty,
}

/// A remembered load failure handed to a later request. Its `source` is
/// the original error, so `unavailable::response_for` still finds a
/// connection failure in the chain and answers 503, not 500.
#[derive(Debug)]
struct RecentStationIndexFailure(Arc<anyhow::Error>);

impl std::fmt::Display for RecentStationIndexFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the station index failed to load moments ago")
    }
}

impl std::error::Error for RecentStationIndexFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        let inner: &(dyn std::error::Error + Send + Sync + 'static) = self.0.as_ref().as_ref();
        Some(inner)
    }
}

impl StationIndexCache {
    pub(crate) const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(StationIndexState {
                loaded: None,
                failed: None,
            }),
            refresh: Mutex::const_new(()),
        }
    }

    pub(crate) async fn get(
        &self,
        pool: &PgPool,
        covered: &(dyn Fn(&str) -> bool + Sync),
        today: chrono::NaiveDate,
    ) -> Result<Arc<Vec<StationIndexEntry>>> {
        self.get_with(|| load_station_index(pool, covered, today))
            .await
    }

    fn cached(&self) -> StationIndexCached {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failed_lately = state
            .failed
            .as_ref()
            .filter(|(at, _)| at.elapsed() < STATION_INDEX_RETRY_AFTER);
        match (&state.loaded, failed_lately) {
            (Some((at, entries)), _) if at.elapsed() < STATION_INDEX_TTL => {
                StationIndexCached::Fresh(Arc::clone(entries))
            }
            (Some((_, entries)), failed) => {
                StationIndexCached::Stale(Arc::clone(entries), failed.is_none())
            }
            (None, Some((_, err))) => StationIndexCached::Failed(Arc::clone(err)),
            (None, None) => StationIndexCached::Empty,
        }
    }

    /// [`Self::get`] with the load passed in (tests count and fail it).
    async fn get_with<F, Fut>(&self, load: F) -> Result<Arc<Vec<StationIndexEntry>>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<StationIndexEntry>>>,
    {
        let _refreshing = match self.cached() {
            StationIndexCached::Fresh(entries) | StationIndexCached::Stale(entries, false) => {
                return Ok(entries);
            }
            StationIndexCached::Failed(err) => {
                return Err(RecentStationIndexFailure(err).into());
            }
            StationIndexCached::Stale(entries, true) => match self.refresh.try_lock() {
                Ok(guard) => guard,
                // Someone else is refreshing: don't wait for them.
                Err(_) => return Ok(entries),
            },
            StationIndexCached::Empty => self.refresh.lock().await,
        };
        // Whoever held `refresh` before may have just loaded, or failed.
        let stale = match self.cached() {
            StationIndexCached::Fresh(entries) | StationIndexCached::Stale(entries, false) => {
                return Ok(entries);
            }
            StationIndexCached::Failed(err) => {
                return Err(RecentStationIndexFailure(err).into());
            }
            StationIndexCached::Stale(entries, true) => Some(entries),
            StationIndexCached::Empty => None,
        };
        let loaded = load().await;
        let mut cache = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match loaded {
            Ok(entries) => {
                let entries = Arc::new(entries);
                cache.loaded = Some((Instant::now(), Arc::clone(&entries)));
                cache.failed = None;
                Ok(entries)
            }
            Err(err) => {
                let err = Arc::new(err);
                cache.failed = Some((Instant::now(), Arc::clone(&err)));
                match stale {
                    Some(entries) => {
                        tracing::warn!(
                            error = ?err,
                            "station index refresh failed; serving the last answer"
                        );
                        Ok(entries)
                    }
                    None => Err(RecentStationIndexFailure(err).into()),
                }
            }
        }
    }
}

#[cfg(test)]
mod station_index_cache_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn entries(crs: &str) -> Vec<StationIndexEntry> {
        vec![StationIndexEntry {
            crs: crs.to_string(),
            name: crs.to_string(),
            served: true,
        }]
    }

    /// A cache holding `crs`'s answer, loaded longer ago than the TTL.
    fn expired(crs: &str) -> StationIndexCache {
        let cache = StationIndexCache::new();
        let long_ago = Instant::now()
            .checked_sub(STATION_INDEX_TTL + Duration::from_secs(1))
            .expect("the monotonic clock is past the TTL");
        cache.state.lock().expect("state").loaded = Some((long_ago, Arc::new(entries(crs))));
        cache
    }

    #[tokio::test]
    async fn a_cold_failure_is_loaded_once_and_remembered() {
        let cache = Arc::new(StationIndexCache::new());
        let loads = Arc::new(AtomicUsize::new(0));
        let mut waiters = Vec::new();
        for _ in 0..8 {
            let (cache, loads) = (Arc::clone(&cache), Arc::clone(&loads));
            waiters.push(tokio::spawn(async move {
                cache
                    .get_with(|| async {
                        loads.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        Err(sqlx::Error::PoolTimedOut.into())
                    })
                    .await
            }));
        }
        for waiter in waiters {
            let err = waiter.await.expect("task").expect_err("the load failed");
            assert!(
                crate::unavailable::is_dependency_unavailable(&err),
                "a remembered failure keeps its cause, so the route still answers 503: {err:?}"
            );
        }
        assert_eq!(
            loads.load(Ordering::SeqCst),
            1,
            "queued requests reuse the failure"
        );

        let again = cache
            .get_with(|| async {
                loads.fetch_add(1, Ordering::SeqCst);
                Ok(entries("NEW"))
            })
            .await;
        assert!(
            again.is_err(),
            "inside the retry window the failure is served"
        );
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_stale_answer_is_served_while_another_request_refreshes() {
        let cache = Arc::new(expired("OLD"));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let refresher = {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move {
                cache
                    .get_with(|| async move {
                        started_tx.send(()).expect("signal");
                        release_rx.await.expect("release");
                        Ok(entries("NEW"))
                    })
                    .await
            })
        };
        started_rx.await.expect("the refresh started");

        let during = tokio::time::timeout(
            Duration::from_secs(1),
            cache.get_with(|| async { panic!("a second refresh must not start") }),
        )
        .await
        .expect("a request during a refresh does not wait for it")
        .expect("stale answer");
        assert_eq!(during[0].crs, "OLD");

        release_tx.send(()).expect("release");
        let new_answer = refresher.await.expect("task").expect("refresh");
        assert_eq!(new_answer[0].crs, "NEW");
        let after = cache
            .get_with(|| async { panic!("fresh: no load") })
            .await
            .expect("fresh answer");
        assert_eq!(after[0].crs, "NEW");
    }

    #[tokio::test]
    async fn a_failed_refresh_serves_the_stale_answer_without_retrying() {
        let cache = expired("OLD");
        let failed = cache
            .get_with(|| async { Err(anyhow::anyhow!("slow database")) })
            .await
            .expect("the stale answer, not the error");
        assert_eq!(failed[0].crs, "OLD");
        let next = cache
            .get_with(|| async { panic!("inside the retry window there is no new load") })
            .await
            .expect("stale answer");
        assert_eq!(next[0].crs, "OLD");
    }
}

/// Which of `codes` are a known operator for a train search over
/// `service_dates`: a `tocs` row's ATOC code, or the `BX` operator of a
/// schedule running on one of those dates (2026-10-22: the timetable
/// carries codes `tocs` lacks, and their trains must stay filterable).
///
/// The timetable side reads `schedule_services` (one row per schedule and
/// date, under its `(service_date, uid)` key: a date is ~25,000 rows,
/// 12 ms on production on 2026-10-22). Only for dates it holds no rows for
/// at all does it fall back to `schedule_destination_departures`, whose
/// date is ~270,000 rows with no operator index (~0.4 s for a code that
/// is absent there).
pub async fn known_operator_codes(
    pool: &PgPool,
    codes: &[String],
    service_dates: &[chrono::NaiveDate],
) -> Result<std::collections::HashSet<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT code FROM unnest($1::text[]) AS code \
         WHERE EXISTS (SELECT 1 FROM tocs WHERE atoc_code::text = code) \
            OR EXISTS (SELECT 1 FROM schedule_services \
                        WHERE service_date = ANY($2::date[]) AND operator_atoc = code) \
            OR EXISTS (SELECT 1 FROM schedule_destination_departures d \
                        WHERE d.operator_atoc = code \
                          AND d.service_date = ANY(ARRAY( \
                              SELECT day FROM unnest($2::date[]) AS day \
                               WHERE NOT EXISTS (SELECT 1 FROM schedule_services s \
                                                  WHERE s.service_date = day))))",
    )
    .bind(codes)
    .bind(service_dates)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(code,)| code).collect())
}

/// Every operator a train search can filter on: each `tocs` ATOC code with
/// its name, and each `BX` operator code of the published timetable
/// (`schedule_services`, every date it holds) that `tocs` lacks, named by
/// `operator_groups::operator_display_name` when DS has a name for it. Sorted
/// by code. Backs `GET /public/trains/search/operators`.
pub async fn train_search_operators(pool: &PgPool) -> Result<Vec<(String, Option<String>)>> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT atoc_code::text AS code, name FROM tocs \
         UNION \
         SELECT DISTINCT s.operator_atoc, NULL::text FROM schedule_services s \
          WHERE s.operator_atoc IS NOT NULL \
            AND NOT EXISTS (SELECT 1 FROM tocs t WHERE t.atoc_code::text = s.operator_atoc) \
         ORDER BY code",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(code, name)| {
            let name = crate::data::operator_groups::operator_display_name(&code, name.as_deref());
            (code, name)
        })
        .collect())
}

/// Top-level `stations.accessibility` keys considered "accessibility or
/// amenities" data for the station page's facilities section -- see
/// docs/superpowers/specs/2026-09-12-station-accessibility-design.md
/// Decision 1 for why this list and not the full RDM `Station` object.
/// Each value is forwarded completely unexamined by
/// [`filter_accessibility_fields`]: this only filters by key name, it does
/// not decompose or validate what's inside (Global Constraint 7,
/// docs/superpowers/plans/01-poller-microservices.md:40-42).
pub const ACCESSIBILITY_KEYS: &[&str] = &[
    "stationAccessibility",
    "staffAssistance",
    "toiletsAndChanging",
    "lifts",
    "transportLinks",
    "cycling",
    "carParks",
    "dropOffPickUp",
    "platformFacilities",
    "stationFacilities",
    "helpAndSupport",
    "loungesAndWaiting",
];

#[cfg(test)]
mod ilike_escape_tests {
    use super::*;

    /// A `%` in the raw search term must not turn into an ILIKE wildcard --
    /// otherwise a term like `"A%B"` would match any station whose code or
    /// name has any text between "A" and "B", not just the literal string
    /// "A%B".
    #[test]
    fn escapes_percent() {
        assert_eq!(escape_ilike_pattern("A%B"), "A\\%B");
    }

    /// Same reasoning as `%`, for the single-character wildcard `_`.
    #[test]
    fn escapes_underscore() {
        assert_eq!(escape_ilike_pattern("A_B"), "A\\_B");
    }

    /// The escape character itself must be doubled, both so a literal `\`
    /// in the search term is matched literally and so a term ending in a
    /// lone `\` can't leave the surrounding `%…%`/`…%` pattern with a
    /// dangling, unterminated escape sequence -- which is exactly the
    /// input that made Postgres reject the query outright before this fix.
    #[test]
    fn escapes_backslash() {
        assert_eq!(escape_ilike_pattern("A\\B"), "A\\\\B");
    }

    /// A trailing lone backslash is the input that used to make Postgres
    /// reject the query outright (`LIKE pattern must not end with escape
    /// character`). After escaping, the pattern ends in `\\`, a complete
    /// escaped-backslash sequence, so it's valid ILIKE syntax again.
    #[test]
    fn escapes_a_trailing_lone_backslash() {
        assert_eq!(escape_ilike_pattern("A\\"), "A\\\\");
    }

    /// A term with none of the three special characters passes through
    /// unchanged.
    #[test]
    fn leaves_ordinary_text_unchanged() {
        assert_eq!(escape_ilike_pattern("York"), "York");
    }
}

/// The in-memory filter step, pulled out as its own pure function so it can
/// be unit-tested without a database (see `accessibility_filter_tests`
/// below). Drops every key not in [`ACCESSIBILITY_KEYS`] and every
/// allowlisted key whose value is JSON `null`. `full` is not required to be
/// a JSON object -- a non-object input (which should never happen for this
/// column, but is not asserted against) produces an empty object, the same
/// as an object with no allowlisted keys present.
pub(crate) fn filter_accessibility_fields(full: &serde_json::Value) -> serde_json::Value {
    let mut filtered = serde_json::Map::new();
    if let Some(obj) = full.as_object() {
        for key in ACCESSIBILITY_KEYS {
            if let Some(value) = obj.get(*key).filter(|value| !value.is_null()) {
                filtered.insert((*key).to_string(), value.clone());
            }
        }
    }
    serde_json::Value::Object(filtered)
}

/// Returns `None` when `stations` has no row for `crs` at all (this app has
/// never captured reference data for it) -- distinct from `Some` of an
/// empty object, which means the row exists but none of
/// [`ACCESSIBILITY_KEYS`] were present (or all were null) in its
/// `accessibility` JSONB. Those are two genuinely different, separately
/// representable database states (the column is `NOT NULL DEFAULT '{}'`),
/// and the route above them keeps them apart as `404` vs `200 {}`.
///
/// Exact `crs = $1` match, no case normalization -- same convention
/// `latest_station_sample` (`crates/api/src/data/queries.rs`) already uses
/// for a single-CRS lookup; this function does not introduce or fix
/// case-sensitivity handling either way (see the design spec's Open
/// questions/risks).
pub async fn station_accessibility(pool: &PgPool, crs: &str) -> Result<Option<serde_json::Value>> {
    use sqlx::Row;
    // `::bpchar` so `stations_pkey` (a `CHAR(3)` key) serves the lookup; a
    // bare `text` parameter would cast the column instead.
    let row = sqlx::query("SELECT accessibility FROM stations WHERE crs = $1::bpchar")
        .bind(crs)
        .fetch_optional(pool)
        .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    let full: serde_json::Value = row.try_get("accessibility")?;
    Ok(Some(filter_accessibility_fields(&full)))
}

/// The in-memory station match ([`match_stations`]) ranks and matches as
/// [`search_stations`]'s SQL does; `db_tests` checks the two agree on a
/// real table.
#[cfg(test)]
mod station_match_tests {
    use super::*;

    fn stop(code: &str, name: &str, mode: &'static str) -> ListedStation {
        let mut stop = ListedStation::new(code.to_owned(), name.to_owned());
        stop.mode = Some(mode);
        stop
    }

    #[test]
    fn a_stop_follows_the_stations_of_its_tier_and_carries_its_mode() {
        let mut stations = list(&[("NCL", "Newcastle"), ("NCE", "Newcastle Airport Road")]);
        stations.push(stop("NCZ", "Newcastle (Metro)", "metro"));
        stations.push(stop("SGH", "South Gosforth", "metro"));
        let found = match_stations(&stations, "newcastle", 20);
        assert_eq!(codes(&found), ["NCL", "NCE", "NCZ"]);
        assert_eq!(found[0].mode, None);
        assert_eq!(found[2].mode.as_deref(), Some("metro"));
        // An exact code is first, stop or station.
        assert_eq!(codes(&match_stations(&stations, "sgh", 20)), ["SGH"]);
        // A stop is matched by name and its code.
        assert_eq!(codes(&match_stations(&stations, "gosforth", 20)), ["SGH"]);
    }

    #[test]
    fn a_stops_mode_comes_from_its_operator_or_its_bus_tag() {
        assert_eq!(stop_mode(Some("TW"), "PELAW TYNE & WEAR METRO"), "metro");
        assert_eq!(stop_mode(Some("LT"), "TOWER HILL L.T."), "underground");
        assert_eq!(stop_mode(Some("GW"), "WATCHET (BUS)"), "bus");
        assert_eq!(stop_mode(Some("GW"), "READING"), "rail");
        assert_eq!(stop_mode(None, "READING"), "rail");
    }

    /// In name order, as `load_station_list` reads them.
    fn list(rows: &[(&str, &str)]) -> Vec<ListedStation> {
        rows.iter()
            .map(|(code, name)| ListedStation::new((*code).to_owned(), (*name).to_owned()))
            .collect()
    }

    fn codes(found: &[Suggestion]) -> Vec<&str> {
        found.iter().map(|s| s.code.as_str()).collect()
    }

    #[test]
    fn exact_code_then_name_prefix_then_substring_each_in_name_order() {
        let stations = list(&[
            ("BTY", "Bentley (South Yorkshire)"),
            ("CLP", "Clapham (North Yorkshire)"),
            ("YRK", "York"),
            ("YRM", "Yarm"),
            ("YRT", "Yorton"),
        ]);
        assert_eq!(
            codes(&match_stations(&stations, "york", 20)),
            ["YRK", "BTY", "CLP"]
        );
        // A code, any case, is first however its name sorts.
        assert_eq!(codes(&match_stations(&stations, "yrt", 20)), ["YRT"]);
        assert_eq!(
            codes(&match_stations(&stations, "YR", 20)),
            ["YRK", "YRM", "YRT"]
        );
    }

    #[test]
    fn matches_literally_and_caps_at_the_limit() {
        let stations = list(&[
            ("9PA", "Zeta 100% Fixture"),
            ("9PB", "Zeta 1000 Fixture"),
            ("9UA", "Z_YZ Sidings"),
            ("9UB", "ZXYZ Sidings"),
        ]);
        assert_eq!(codes(&match_stations(&stations, "100%", 20)), ["9PA"]);
        assert_eq!(codes(&match_stations(&stations, "z_yz", 20)), ["9UA"]);
        assert!(match_stations(&stations, "9UA\\", 20).is_empty());
        assert_eq!(codes(&match_stations(&stations, "zeta", 1)), ["9PA"]);
        assert!(match_stations(&stations, "zeta", 0).is_empty());
    }

    fn seeded_groups() -> ds_store::station_groups::StationGroups {
        ds_store::station_groups::StationGroups::from_csv(
            ds_store::station_groups::STATION_CRS_GROUPS_CSV,
        )
        .unwrap()
    }

    #[test]
    fn a_members_code_finds_the_groups_station_first() {
        let stations = list(&[
            ("PAD", "London Paddington"),
            ("SPX", "London St Pancras (Eurostar)"),
            ("STP", "London St Pancras International"),
        ]);
        let groups = seeded_groups();
        // PDX and SPL are listed as no station of their own.
        assert_eq!(
            codes(&match_stations_with_groups(&stations, &groups, "pdx", 20)),
            ["PAD"]
        );
        assert_eq!(
            codes(&match_stations_with_groups(&stations, &groups, "SPL", 20)),
            ["STP"]
        );
        // SPX is also a station of its own: the group's station leads.
        assert_eq!(
            codes(&match_stations_with_groups(&stations, &groups, "SPX", 20)),
            ["STP", "SPX"]
        );
        // Respects the limit; a group's own code and a name are as before.
        assert_eq!(
            codes(&match_stations_with_groups(&stations, &groups, "SPX", 1)),
            ["STP"]
        );
        assert_eq!(
            codes(&match_stations_with_groups(&stations, &groups, "PAD", 20)),
            ["PAD"]
        );
        assert_eq!(
            codes(&match_stations_with_groups(
                &stations, &groups, "pancras", 20
            )),
            codes(&match_stations(&stations, "pancras", 20))
        );
    }

    #[test]
    fn with_no_groups_a_members_code_finds_what_it_always_did() {
        let stations = list(&[("PAD", "London Paddington")]);
        let none = ds_store::station_groups::StationGroups::default();
        assert!(match_stations_with_groups(&stations, &none, "PDX", 20).is_empty());
        // A group whose station is not listed adds nothing.
        let groups = seeded_groups();
        assert!(match_stations_with_groups(&stations, &groups, "SPL", 20).is_empty());
    }
}

/// Pure, no-database coverage of the [`ACCESSIBILITY_KEYS`] filter --
/// deliberately not in `db_tests` below, so the allowlist's behaviour is
/// asserted on every ordinary `cargo test -p api` run rather than only
/// under `--ignored` with a live Postgres.
#[cfg(test)]
mod accessibility_filter_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn forwards_an_allowlisted_key_that_is_present() {
        let full = json!({ "lifts": { "count": 2 }, "somethingElse": "ignored" });
        let filtered = filter_accessibility_fields(&full);
        assert_eq!(filtered, json!({ "lifts": { "count": 2 } }));
    }

    #[test]
    fn drops_a_non_allowlisted_key_even_though_it_is_present() {
        let full = json!({ "ticketBuying": { "open": true } });
        let filtered = filter_accessibility_fields(&full);
        assert_eq!(filtered, json!({}));
    }

    #[test]
    fn drops_a_null_valued_allowlisted_key() {
        let full = json!({ "carParks": null, "lifts": { "count": 1 } });
        let filtered = filter_accessibility_fields(&full);
        assert_eq!(filtered, json!({ "lifts": { "count": 1 } }));
    }

    #[test]
    fn an_empty_accessibility_object_produces_an_empty_object() {
        let full = json!({});
        let filtered = filter_accessibility_fields(&full);
        assert_eq!(filtered, json!({}));
    }

    /// The column is `NOT NULL DEFAULT '{}'` so this should be unreachable,
    /// but the filter is documented as total over any `Value` -- a
    /// non-object must degrade to `{}`, never panic.
    #[test]
    fn a_non_object_accessibility_value_produces_an_empty_object() {
        assert_eq!(filter_accessibility_fields(&json!(null)), json!({}));
        assert_eq!(filter_accessibility_fields(&json!("nonsense")), json!({}));
        assert_eq!(filter_accessibility_fields(&json!([1, 2, 3])), json!({}));
    }

    #[test]
    fn forwards_every_allowlisted_key_present_and_drops_everything_else_in_one_pass() {
        let full = json!({
            "stationAccessibility": { "stepFree": true },
            "staffAssistance": "Available 06:00-23:00",
            "toiletsAndChanging": null,
            "lifts": [{ "location": "Platform 1" }],
            "transportLinks": ["Bus", "Underground"],
            "cycling": {},
            "carParks": [{ "spaces": 120 }],
            "dropOffPickUp": null,
            "platformFacilities": { "seating": true },
            "stationFacilities": { "wifi": true },
            "helpAndSupport": "0800 123 4567",
            "loungesAndWaiting": { "firstClass": false },
            "ticketBuying": { "open": true },
            "staffingLevel": "Full",
            "informationServices": {},
            "address": { "line1": "1 Station Rd" },
            "stationMap": "https://example.invalid/map.png",
            "stationAlerts": [],
            "slug": "example-station",
            "sixteenCharacterName": "EXAMPLE STN",
            "nationalLocationCode": "1234",
            "minimumConnectionTime": 5,
            "changeHistory": { "changedBy": "AAP2" }
        });
        let filtered = filter_accessibility_fields(&full);
        assert_eq!(
            filtered,
            json!({
                "stationAccessibility": { "stepFree": true },
                "staffAssistance": "Available 06:00-23:00",
                "lifts": [{ "location": "Platform 1" }],
                "transportLinks": ["Bus", "Underground"],
                "cycling": {},
                "carParks": [{ "spaces": 120 }],
                "platformFacilities": { "seating": true },
                "stationFacilities": { "wifi": true },
                "helpAndSupport": "0800 123 4567",
                "loungesAndWaiting": { "firstClass": false }
            }),
            "every non-allowlisted key dropped, every null-valued allowlisted key dropped, \
             every present-and-non-null allowlisted key forwarded verbatim"
        );
    }

    /// Guards the one thing the spec fixes by name (Decision 1): the
    /// allowlist is exactly these twelve keys. A thirteenth key silently
    /// added here would start shipping unvetted RDM data to every visitor.
    #[test]
    fn the_allowlist_is_exactly_the_twelve_spec_named_keys() {
        assert_eq!(
            ACCESSIBILITY_KEYS,
            &[
                "stationAccessibility",
                "staffAssistance",
                "toiletsAndChanging",
                "lifts",
                "transportLinks",
                "cycling",
                "carParks",
                "dropOffPickUp",
                "platformFacilities",
                "stationFacilities",
                "helpAndSupport",
                "loungesAndWaiting",
            ]
        );
    }
}

// These tests seed and delete their own rows under DIGIT-BEARING CRS/ATOC
// codes (`9…`, `Y01`) with invented names, rather than reusing real
// reference data or the old `Z…` codes: every real CRS and ATOC code is
// letters only, so a digit-bearing code can never collide with (and a
// cleanup can never delete) a real row -- `Z…` offered no such guarantee
// (ZFD is Farringdon). The CI database is freshly migrated and empty, but a
// developer's local database may hold real reference data, so:
//
// * every test uses its own codes and its own search term, so no two tests
//   (or a leftover from an earlier crashed run) can perturb each other;
// * cleanup runs BEFORE seeding and again on drop (`FixtureCleanup`), so a
//   failed assertion no longer leaks fixtures into later runs;
// * the nearest-station tests sit in the Southern Ocean / South Pacific,
//   thousands of kilometres from any real station, so the real table never
//   ranks ahead of the fixtures.
//
// Each fixture below stands in for a real-world case named in its comment.
// These share one database: run with
// `DATABASE_URL=... cargo test -p api data::reference::db_tests -- --ignored --test-threads=1`.
#[cfg(test)]
#[expect(
    clippy::items_after_statements,
    reason = "test code: fixtures sit next to their use"
)]
mod db_tests {
    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::test_support::FixtureCleanup;

    async fn connect() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    /// Deletes the given fixture station codes now and again on drop.
    async fn station_cleanup(pool: &PgPool, codes: &[&str]) -> FixtureCleanup {
        let list = codes
            .iter()
            .map(|code| {
                assert!(
                    code.bytes().any(|b| b.is_ascii_digit()),
                    "fixture CRS {code} must contain a digit so it can never be a real station"
                );
                format!("'{code}'")
            })
            .collect::<Vec<_>>()
            .join(", ");
        FixtureCleanup::new(
            pool,
            [format!("DELETE FROM stations WHERE crs IN ({list})")],
        )
        .await
    }

    /// The in-memory search (`search_stations_cached`, what the route
    /// serves) answers as the SQL search does, on this database's own
    /// collation, for a spread of queries over the fixtures and whatever
    /// stations the database already holds.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                in_memory_station_search_matches_the_sql_search \
                -- --ignored --test-threads=1`"]
    async fn in_memory_station_search_matches_the_sql_search() {
        let pool = connect().await;
        let fixtures: [(&str, &str); 6] = [
            ("9MA", "Zm St. Fixture"),
            ("9MB", "Zm st Fixture"),
            ("9MC", "zm Fixture (Lower)"),
            ("9MD", "Fixture Zm"),
            ("9ME", "Zm 100% Fixture"),
            ("9MF", "Zm_Fixture"),
        ];
        let _cleanup = station_cleanup(&pool, &fixtures.map(|(crs, _)| crs)).await;
        for (crs, name) in fixtures {
            sqlx::query(
                "INSERT INTO stations (crs, name) VALUES ($1, $2) \
                 ON CONFLICT (crs) DO UPDATE SET name = EXCLUDED.name",
            )
            .bind(crs)
            .bind(name)
            .execute(&pool)
            .await
            .expect("seed fixture station");
        }
        let stations = load_station_list(&pool).await.expect("load stations");
        for q in [
            "zm", "ZM", "9m", "9ma", "fixture", "zm st", "100%", "zm_", "st.", "a", "lon", "york",
            "cross", "-on-", "'s", "&", "(", "upon", "WAT", "é",
        ] {
            let sql: Vec<(String, String)> = search_stations(&pool, q, 20)
                .await
                .expect("sql search")
                .into_iter()
                .map(|s| (s.code, s.name))
                .collect();
            let memory: Vec<(String, String)> = match_stations(&stations, q, 20)
                .into_iter()
                .map(|s| (s.code, s.name))
                .collect();
            assert_eq!(memory, sql, "{q}");
        }
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_stations_ranks_exact_code_then_name_prefix_then_substring \
                -- --ignored --test-threads=1`"]
    async fn search_stations_ranks_exact_code_then_name_prefix_then_substring() {
        let pool = connect().await;

        // Stands in for "York": Z9R is the exact-code match (tier 0) even
        // though its own name doesn't contain "z9r". 9BU/9AA/9RK are
        // name-prefix matches (tier 1) standing in for names that start
        // with the query; they land in 9BU, 9AA, 9RK order because
        // alphabetical-within-tier puts the shortest prefix match first
        // ("Z9rbury" < "Z9rk" < "Z9rkton Parkway"), which is why no
        // separate exact-name tier is needed (Decision 1). 9ZR/9BY/9BL are
        // substring-only matches (tier 2) standing in for Bentley (South
        // Yorkshire) / Bramley (West Yorkshire) style buried results.
        let fixtures: [(&str, &str); 7] = [
            ("Z9R", "Somewhere Else"),
            ("9BU", "Z9rbury"),
            ("9AA", "Z9rk"),
            ("9RK", "Z9rkton Parkway"),
            ("9ZR", "Ashby-de-la-Z9rk"),
            ("9BY", "Bentley (South Z9rkshire)"),
            ("9BL", "Bramley (West Z9rkshire)"),
        ];
        let _cleanup = station_cleanup(&pool, &fixtures.map(|(crs, _)| crs)).await;
        for (crs, name) in fixtures {
            sqlx::query(
                "INSERT INTO stations (crs, name) VALUES ($1, $2) \
                 ON CONFLICT (crs) DO UPDATE SET name = EXCLUDED.name",
            )
            .bind(crs)
            .bind(name)
            .execute(&pool)
            .await
            .expect("seed fixture station");
        }

        // Lowercase query: exercises case-insensitivity and all three
        // tiers in a single call.
        let results = search_stations(&pool, "z9r", 20).await.expect("search");
        let codes: Vec<&str> = results.iter().map(|r| r.code.as_str()).collect();
        assert_eq!(
            codes,
            vec!["Z9R", "9BU", "9AA", "9RK", "9ZR", "9BY", "9BL"],
            "full sequence, not just membership -- the defect being fixed is ordering"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_stations_does_not_truncate_the_exact_code_match_out_of_the_limit \
                -- --ignored --test-threads=1`"]
    async fn search_stations_does_not_truncate_the_exact_code_match_out_of_the_limit() {
        let pool = connect().await;

        // Under the old `ORDER BY name`, all 22 fillers below sort ahead
        // of "Somewhere Else" alphabetically, so the exact-code row falls
        // outside `LIMIT 20` entirely and `getStationName`
        // (frontend/lib/api.ts:115-121), which filters this response for
        // an exact code match, silently returns `null` -- making the UI
        // fall back to a bare code, which is the very thing Tasks 8-9
        // exist to remove. Under the tiered ordering the exact-code row is
        // always row 1 and can never be capped away. Uses its own search
        // term ("z8r", not the ranking test's "z9r") so the two tests'
        // fixtures can never show up in each other's results.
        let filler_codes: Vec<String> = (1..=22).map(|i| format!("Y{i:02}")).collect();
        let mut all_codes: Vec<&str> = filler_codes.iter().map(String::as_str).collect();
        all_codes.push("Z8R");
        let _cleanup = station_cleanup(&pool, &all_codes).await;

        sqlx::query(
            "INSERT INTO stations (crs, name) VALUES ('Z8R', 'Somewhere Else') \
             ON CONFLICT (crs) DO UPDATE SET name = EXCLUDED.name",
        )
        .execute(&pool)
        .await
        .expect("seed exact-match station");

        for (i, code) in filler_codes.iter().enumerate() {
            let name = format!("A-Z8r Filler {:02}", i + 1);
            sqlx::query(
                "INSERT INTO stations (crs, name) VALUES ($1, $2) \
                 ON CONFLICT (crs) DO UPDATE SET name = EXCLUDED.name",
            )
            .bind(code)
            .bind(&name)
            .execute(&pool)
            .await
            .expect("seed filler station");
        }

        let results = search_stations(&pool, "z8r", 20).await.expect("search");
        assert_eq!(
            results.first().map(|r| r.code.as_str()),
            Some("Z8R"),
            "the exact-code match must be row 1, not capped out by 22 alphabetically-earlier \
             substring matches"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                nearest_stations_orders_nearest_first_and_excludes_null_coordinates \
                -- --ignored --test-threads=1`"]
    async fn nearest_stations_orders_nearest_first_and_excludes_null_coordinates() {
        let pool = connect().await;

        // A reference point in the Southern Ocean, thousands of km from any
        // real station, so the fixtures are the nearest rows whatever else
        // the table holds. 9NA is a few hundred metres away, 9NB a few km
        // away, 9NC much further, and 9ND has no coordinates at all --
        // standing in for the real-world case where an RDM reference row
        // simply never got a lat/lon populated.
        // crs, name, (latitude, longitude).
        type StationFixture = (&'static str, &'static str, Option<(f64, f64)>);
        let fixtures: [StationFixture; 4] = [
            ("9NA", "Near Fixture Station", Some((-60.0010, -30.0050))),
            (
                "9NB",
                "Middling Fixture Station",
                Some((-60.0400, -30.0400)),
            ),
            ("9NC", "Far Fixture Station", Some((-61.1600, -31.3400))),
            ("9ND", "No Coordinates Fixture Station", None),
        ];
        let _cleanup = station_cleanup(&pool, &fixtures.map(|(crs, _, _)| crs)).await;
        for (crs, name, coords) in fixtures {
            let (lat, lon) = coords.map_or((None, None), |(lat, lon)| (Some(lat), Some(lon)));
            sqlx::query(
                "INSERT INTO stations (crs, name, latitude, longitude) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (crs) DO UPDATE SET name = EXCLUDED.name, \
                 latitude = EXCLUDED.latitude, longitude = EXCLUDED.longitude",
            )
            .bind(crs)
            .bind(name)
            .bind(lat)
            .bind(lon)
            .execute(&pool)
            .await
            .expect("seed fixture station");
        }

        let results = nearest_stations(&pool, -60.0, -30.0, 20)
            .await
            .expect("nearest_stations query");
        let codes: Vec<&str> = results.iter().take(3).map(|r| r.code.as_str()).collect();
        assert_eq!(
            codes,
            vec!["9NA", "9NB", "9NC"],
            "nearest first -- and, sitting nowhere near a real station, the fixtures are the \
             three nearest rows outright"
        );
        assert!(
            results.iter().all(|r| r.code != "9ND"),
            "a station with null lat/lon must be excluded entirely, not returned with a bogus \
             distance"
        );
        let distances: Vec<f64> = results.iter().take(3).map(|r| r.distance_km).collect();
        assert!(
            distances.windows(2).all(|w| w[0] <= w[1]),
            "distances must be non-decreasing: {distances:?}"
        );
        assert!(
            distances[0] < 1.0,
            "9NA is a few hundred metres from the reference point: {distances:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                nearest_stations_respects_the_limit \
                -- --ignored --test-threads=1`"]
    async fn nearest_stations_respects_the_limit() {
        let pool = connect().await;

        // South Pacific, away from both real stations and the test above.
        let fixtures: [(&str, &str, f64, f64); 3] = [
            ("9LA", "Limit Fixture A", -50.00, -140.00),
            ("9LB", "Limit Fixture B", -50.01, -140.01),
            ("9LC", "Limit Fixture C", -50.02, -140.02),
        ];
        let _cleanup = station_cleanup(&pool, &fixtures.map(|(crs, _, _, _)| crs)).await;
        for (crs, name, lat, lon) in fixtures {
            sqlx::query(
                "INSERT INTO stations (crs, name, latitude, longitude) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (crs) DO UPDATE SET name = EXCLUDED.name, \
                 latitude = EXCLUDED.latitude, longitude = EXCLUDED.longitude",
            )
            .bind(crs)
            .bind(name)
            .bind(lat)
            .bind(lon)
            .execute(&pool)
            .await
            .expect("seed fixture station");
        }

        let results = nearest_stations(&pool, -50.00, -140.00, 2)
            .await
            .expect("nearest_stations query");
        let codes: Vec<&str> = results.iter().map(|r| r.code.as_str()).collect();
        assert_eq!(
            codes,
            vec!["9LA", "9LB"],
            "limit=2 must return exactly the 2 nearest rows"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_stations_does_not_500_on_a_trailing_backslash_query \
                -- --ignored --test-threads=1`"]
    async fn search_stations_does_not_500_on_a_trailing_backslash_query() {
        // Before the ESCAPE fix, Postgres rejected this query outright
        // ("ERROR: invalid escape string") because an unescaped trailing
        // backslash is not a valid ILIKE escape sequence -- surfacing as an
        // unhandled 500 for any anonymous caller who searched for
        // literally this string. The fix makes it a normal (empty) result,
        // never an error.
        let pool = connect().await;
        let result = search_stations(&pool, "wat\\", 20).await;
        assert!(
            result.is_ok(),
            "a trailing-backslash query must not error: {result:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_stations_treats_percent_and_underscore_as_literal_characters \
                -- --ignored --test-threads=1`"]
    async fn search_stations_treats_percent_and_underscore_as_literal_characters() {
        // Regression for the wildcard half of the same bug: before
        // escaping, a station literally named with a `%` would have its
        // own name act as a wildcard against every other row instead of
        // matching only itself.
        let pool = connect().await;
        let _cleanup = station_cleanup(&pool, &["9PC"]).await;
        sqlx::query(
            "INSERT INTO stations (crs, name) VALUES ('9PC', 'Zeta 100% Fixture') \
             ON CONFLICT (crs) DO UPDATE SET name = EXCLUDED.name",
        )
        .execute(&pool)
        .await
        .expect("seed percent-named fixture station");

        let results = search_stations(&pool, "100%", 20)
            .await
            .expect("search for a literal percent sign");
        let codes: Vec<&str> = results.iter().map(|r| r.code.as_str()).collect();
        assert_eq!(
            codes,
            vec!["9PC"],
            "a literal '%' in the query must match only the row containing it, not act as a \
             wildcard over the whole table: {codes:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_tocs_ranks_exact_code_then_name_prefix_then_substring \
                -- --ignored --test-threads=1`"]
    async fn search_tocs_ranks_exact_code_then_name_prefix_then_substring() {
        let pool = connect().await;

        // `atoc_code` is CHAR(2), so the exact-code tier needs a 2-char
        // query: "9z" against 9Z (tier 0, code is an exact case-insensitive
        // match), a name starting with "9z" (tier 1, name-prefix match),
        // and a name that only contains "9z" as a substring (tier 2). Real
        // ATOC codes are letters only, so these digit-bearing codes can
        // never be a real operator. `legal_name` is `NOT NULL`, so it is
        // supplied even though `search_tocs` never selects it.
        let fixtures: [(&str, &str, &str); 3] = [
            ("9Z", "Somewhere Else Rail", "Somewhere Else Rail Ltd"),
            ("9Y", "9zebra Trains", "9zebra Trains Ltd"),
            (
                "9A",
                "Amalgamated 9zebra Holdings",
                "Amalgamated 9zebra Holdings Ltd",
            ),
        ];
        let _cleanup = FixtureCleanup::new(
            &pool,
            ["DELETE FROM tocs WHERE atoc_code IN ('9Z', '9Y', '9A')"],
        )
        .await;
        for (code, name, legal_name) in fixtures {
            sqlx::query(
                "INSERT INTO tocs (atoc_code, name, legal_name) VALUES ($1, $2, $3) \
                 ON CONFLICT (atoc_code) DO UPDATE SET name = EXCLUDED.name, \
                 legal_name = EXCLUDED.legal_name",
            )
            .bind(code)
            .bind(name)
            .bind(legal_name)
            .execute(&pool)
            .await
            .expect("seed fixture toc");
        }

        let results = search_tocs(&pool, "9z", 20).await.expect("search");
        // 9Z's code is an exact case-insensitive match for "9z" (tier 0);
        // 9Y's name "9zebra Trains" starts with "9z" (tier 1); 9A's name
        // "Amalgamated 9zebra Holdings" only contains "9z" as a substring
        // (tier 2).
        let codes: Vec<&str> = results.iter().map(|r| r.code.as_str()).collect();
        assert_eq!(codes, vec!["9Z", "9Y", "9A"]);
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_stations_handles_percent_underscore_and_trailing_backslash \
                -- --ignored --test-threads=1`"]
    async fn search_stations_handles_percent_underscore_and_trailing_backslash() {
        let pool = connect().await;

        // Two fixtures that would be confused by unescaped ILIKE wildcards:
        // a name containing a literal `_` and one containing a literal `%`.
        // If `_`/`%` in the query term are not escaped, a search for
        // "Z_YZ" would match "ZXYZ" too (since `_` matches any one
        // character), and a search for "Z%YZ" would match any station
        // whose name contains "Z" then "YZ" anywhere after it.
        let fixtures: [(&str, &str); 2] = [("9UA", "Z_YZ Sidings"), ("9UB", "Z%YZ Junction")];
        let _cleanup = station_cleanup(&pool, &fixtures.map(|(crs, _)| crs)).await;
        for (crs, name) in fixtures {
            sqlx::query(
                "INSERT INTO stations (crs, name) VALUES ($1, $2) \
                 ON CONFLICT (crs) DO UPDATE SET name = EXCLUDED.name",
            )
            .bind(crs)
            .bind(name)
            .execute(&pool)
            .await
            .expect("seed fixture station");
        }

        let underscore_results = search_stations(&pool, "Z_YZ", 20).await.expect("search");
        let underscore_names: Vec<&str> =
            underscore_results.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            underscore_names,
            vec!["Z_YZ Sidings"],
            "a literal `_` in the query must not act as a single-character wildcard"
        );

        let percent_results = search_stations(&pool, "Z%YZ", 20).await.expect("search");
        let percent_names: Vec<&str> = percent_results.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            percent_names,
            vec!["Z%YZ Junction"],
            "a literal `%` in the query must not act as a wildcard"
        );

        // The bug this whole test guards: before escaping, a query ending
        // in a lone `\` made Postgres reject the query outright with
        // "ERROR: LIKE pattern must not end with escape character". This
        // must now return an empty (not error) result, since no fixture
        // contains a literal trailing backslash.
        let backslash_results = search_stations(&pool, "9UA\\", 20)
            .await
            .expect("a trailing backslash in the query must not make Postgres reject the query");
        assert!(
            backslash_results.is_empty(),
            "no fixture contains a literal trailing backslash, so this should be a clean empty \
             result, not an error"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                station_accessibility_returns_the_filtered_set_for_an_existing_row \
                -- --ignored --test-threads=1`"]
    async fn station_accessibility_returns_the_filtered_set_for_an_existing_row() {
        let pool = connect().await;
        let _cleanup = station_cleanup(&pool, &["9FA"]).await;

        sqlx::query(
            "INSERT INTO stations (crs, name, accessibility) VALUES ($1, $2, $3) \
             ON CONFLICT (crs) DO UPDATE SET accessibility = EXCLUDED.accessibility",
        )
        .bind("9FA")
        .bind("Fixture Facilities Station")
        .bind(serde_json::json!({
            "lifts": { "count": 2 },
            "carParks": null,
            "ticketBuying": { "open": true }
        }))
        .execute(&pool)
        .await
        .expect("seed fixture station");

        let result = station_accessibility(&pool, "9FA").await.expect("query");
        assert_eq!(
            result,
            Some(serde_json::json!({ "lifts": { "count": 2 } })),
            "carParks (null) and ticketBuying (non-allowlisted) must both be absent"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                station_accessibility_returns_some_empty_object_for_a_row_with_no_allowlisted_keys \
                -- --ignored --test-threads=1`"]
    async fn station_accessibility_returns_some_empty_object_for_a_row_with_no_allowlisted_keys() {
        let pool = connect().await;
        let _cleanup = station_cleanup(&pool, &["9FF"]).await;

        sqlx::query(
            "INSERT INTO stations (crs, name, accessibility) VALUES ($1, $2, $3) \
             ON CONFLICT (crs) DO UPDATE SET accessibility = EXCLUDED.accessibility",
        )
        .bind("9FF")
        .bind("Fixture Quiet Reference Station")
        .bind(serde_json::json!({ "ticketBuying": { "open": true } }))
        .execute(&pool)
        .await
        .expect("seed fixture station");

        let result = station_accessibility(&pool, "9FF").await.expect("query");
        assert_eq!(
            result,
            Some(serde_json::json!({})),
            "a row that exists but has no allowlisted keys is Some({{}}), never None -- the \
             404-vs-200-{{}} split above this depends on the two staying distinct"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                station_accessibility_returns_none_when_no_row_exists_for_the_crs \
                -- --ignored --test-threads=1`"]
    async fn station_accessibility_returns_none_when_no_row_exists_for_the_crs() {
        let pool = connect().await;
        let _cleanup = station_cleanup(&pool, &["9FB"]).await;

        let result = station_accessibility(&pool, "9FB").await.expect("query");
        assert_eq!(
            result, None,
            "no stations row at all must be None, not Some({{}})"
        );
    }

    /// `#[sqlx::test]` tests (a throwaway database each, so the empty-database
    /// case never touches a shared one): `scripts/db-tests.py` runs this
    /// module as the superuser only (`SQLX_TEST_SKIPS`).
    mod station_index_sqlx_tests {
        use super::*;

        #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
        #[ignore = "needs DATABASE_URL (a role that can create databases)"]
        async fn station_index_is_empty_on_an_empty_database(pool: PgPool) {
            let covered = |_: &str| false;
            let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 12).unwrap();
            let index = load_station_index(&pool, &covered, today)
                .await
                .expect("query");
            assert_eq!(index, Vec::<StationIndexEntry>::new());
        }

        #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
        #[ignore = "needs DATABASE_URL (a role that can create databases)"]
        async fn station_index_marks_timetabled_and_line_covered_stations_served(pool: PgPool) {
            let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 12).unwrap();
            for (crs, name) in [
                ("ZZC", "Zed Covered"),
                ("ZZA", "Zed Aaa"),
                ("ZZL", "Zed Late"),
                ("ZZO", "Zed Old"),
                ("ZZN", "Zed Nothing"),
            ] {
                sqlx::query("INSERT INTO stations (crs, name) VALUES ($1, $2)")
                    .bind(crs)
                    .bind(name)
                    .execute(&pool)
                    .await
                    .expect("seed station");
            }
            // ZZA: a train calls on today; ZZL: only on day 7 (outside the
            // window); ZZO: only yesterday (outside it).
            for (crs, offset) in [("ZZA", 0_i64), ("ZZL", 7), ("ZZO", -1)] {
                sqlx::query(
                    "INSERT INTO schedule_destination_departures \
                     (service_date, destination_crs, scheduled, train_uid, origin_crs) \
                     VALUES ($1, 'ZZN', '08:00', 'Z00001', $2)",
                )
                .bind(today + chrono::TimeDelta::days(offset))
                .bind(crs)
                .execute(&pool)
                .await
                .expect("seed departure");
            }
            let covered = |crs: &str| crs == "ZZC";

            let index = load_station_index(&pool, &covered, today)
                .await
                .expect("query");

            let got: Vec<(&str, &str, bool)> = index
                .iter()
                .map(|e| (e.crs.as_str(), e.name.as_str(), e.served))
                .collect();
            assert_eq!(
                got,
                vec![
                    ("ZZA", "Zed Aaa", true),
                    ("ZZC", "Zed Covered", true),
                    ("ZZL", "Zed Late", false),
                    ("ZZN", "Zed Nothing", false),
                    ("ZZO", "Zed Old", false),
                ],
                "sorted by CRS; served = line-covered or timetabled in the next 7 days"
            );

            // Day 6 is inside the window.
            let later = load_station_index(&pool, &covered, today + chrono::TimeDelta::days(1))
                .await
                .expect("query");
            assert!(later.iter().any(|e| e.crs == "ZZL" && e.served));
        }
    }

    /// `#[sqlx::test]` tests of [`load_unlisted_stops`]: `scripts/db-tests.py`
    /// runs this module as the superuser only (`SQLX_TEST_SKIPS`).
    mod unlisted_stop_sqlx_tests {
        use super::*;

        const TODAY: &str = "2026-11-30";

        fn today() -> chrono::NaiveDate {
            TODAY.parse().unwrap()
        }

        async fn corpus(pool: &PgPool, tiploc: &str, crs: &str, name: &str) {
            sqlx::query(
                "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
                 VALUES ($1, $2, $3, '99901', 1)",
            )
            .bind(tiploc)
            .bind(crs)
            .bind(name)
            .execute(pool)
            .await
            .unwrap();
        }

        async fn calls(pool: &PgPool, crs: &str, operator: &str, offset: i64) {
            sqlx::query(
                "INSERT INTO schedule_destination_departures \
                 (service_date, destination_crs, scheduled, train_uid, origin_crs, operator_atoc) \
                 VALUES ($1, 'ZZN', '08:00', 'Z00001', $2, $3)",
            )
            .bind(today() + chrono::TimeDelta::days(offset))
            .bind(crs)
            .bind(operator)
            .execute(pool)
            .await
            .unwrap();
        }

        #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
        #[ignore = "needs DATABASE_URL (a role that can create databases)"]
        async fn timetabled_stops_with_no_station_row_are_found_and_labelled(pool: PgPool) {
            sqlx::query(
                "INSERT INTO stations (crs, name) VALUES ('RDG', 'Reading'), ('NCL', 'Newcastle')",
            )
            .execute(&pool)
            .await
            .unwrap();
            // A metro stop, an Underground stop, a bus stop, a platform
            // group of a listed station, a stop nothing calls at, a stop
            // outside the window, and a station with its own row.
            for (tiploc, crs, name) in [
                ("PELAWTW", "PAW", "PELAW TYNE & WEAR METRO"),
                ("MLLF", "MIF", "MILLFIELD STN T&WM"),
                ("TOWERHL", "ZTH", "TOWER HILL L.T."),
                ("WATCHET", "WCT", "WATCHET (BUS)"),
                ("RDNG4AB", "RDZ", "READING"),
                ("NOCALLS", "NOC", "NOTHING CALLS"),
                ("LATE", "LAT", "LATE STOP"),
                ("NEWCSTL", "NCL", "NEWCASTLE"),
            ] {
                corpus(&pool, tiploc, crs, name).await;
            }
            calls(&pool, "PAW", "TW", 0).await;
            calls(&pool, "MIF", "TW", 3).await;
            calls(&pool, "ZTH", "LT", 0).await;
            calls(&pool, "WCT", "GW", 0).await;
            calls(&pool, "RDZ", "GW", 0).await;
            calls(&pool, "LAT", "GW", 7).await;
            calls(&pool, "NCL", "GR", 0).await;

            let listed = load_station_list(&pool).await.unwrap();
            let stops = load_unlisted_stops(&pool, &listed, today()).await.unwrap();
            let got: Vec<(&str, &str, Option<&str>)> = stops
                .iter()
                .map(|s| (s.code.as_str(), s.name.as_str(), s.mode))
                .collect();
            assert_eq!(
                got,
                vec![
                    ("MIF", "Millfield", Some("metro")),
                    ("PAW", "Pelaw Tyne & Wear Metro", Some("metro")),
                    ("ZTH", "Tower Hill", Some("underground")),
                    ("WCT", "Watchet (Bus)", Some("bus")),
                ]
            );

            // The search finds them, and NR results are as before.
            let mut all = listed;
            all.extend(stops);
            let found = match_stations(&all, "paw", 20);
            assert_eq!(found[0].code, "PAW");
            assert_eq!(found[0].mode.as_deref(), Some("metro"));
            assert_eq!(match_stations(&all, "ncl", 20)[0].mode, None);
        }

        #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
        #[ignore = "needs DATABASE_URL (a role that can create databases)"]
        async fn the_unlisted_stops_read_probes_the_timetable_by_index(pool: PgPool) {
            let literal = UNLISTED_STOPS_SQL.replace("$1::date[]", "ARRAY['2026-11-30']::date[]");
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL enable_seqscan = off")
                .execute(&mut *tx)
                .await
                .unwrap();
            let lines: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {literal}"))
                .fetch_all(&mut *tx)
                .await
                .unwrap();
            let plan = lines.join("\n");
            assert!(
                plan.contains("schedule_destination_departures_calling_point_idx"),
                "{plan}"
            );
            assert!(
                !plan.contains("Seq Scan on schedule_destination_departures"),
                "{plan}"
            );
        }
    }
}
