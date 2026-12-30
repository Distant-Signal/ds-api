//! The api's read queries, plus re-exports of the `ds_store` writes its
//! tests seed fixtures with. The ingest write paths that backed the
//! `/private` routes went in release B (ingest phase 5): the producers
//! write through `ds_store` themselves. Deliberately uses
//! runtime-checked `sqlx::query`/`sqlx::query_as` rather than the `query!`
//! macro family: the macros need either a live database or a checked-in
//! `.sqlx` query cache available at *compile* time, and pinning this crate
//! to that is more machinery than a handful of straightforward upserts
//! warrant.

use std::collections::HashMap;

use anyhow::Result;
#[cfg(test)]
use common::IncidentMessage;
use common::{StationFullCoverageSample, StationSample};
use ds_store::station_groups::StationGroups;
use sqlx::PgPool;

// Moved to `ds_store::freshness` (ingest architecture plan 1A.3).
pub use ds_store::freshness::normalize_code;

// Moved to ds_store::incidents (ingest architecture plan 1A.8)
#[cfg(test)]
pub use ds_store::incidents::{IncidentSnapshotOutcome, RowHeartbeat};

/// Test fixture (release B removed the api's `POST /private/incidents`):
/// [`upsert_incident_snapshot`] as an INCOMPLETE snapshot (it resets the
/// "no longer listed" state of every incident it names, but never infers
/// that an absent one has left the feed), with the row heartbeat on.
#[cfg(test)]
pub async fn upsert_incidents(
    pool: &PgPool,
    line_matcher: &common::matcher::LineMatcher,
    incidents: &[IncidentMessage],
) -> Result<u64> {
    let outcome =
        upsert_incident_snapshot(pool, line_matcher, incidents, false, RowHeartbeat::On).await?;
    Ok(outcome.upserted)
}

/// Test fixture: one incident snapshot, the way the api's
/// `POST /private/incidents` wrote it until release B (ingest phase 5):
/// [`ds_store::incidents::apply_snapshot`], then
/// [`ds_store::incidents::removal::infer_removals`]. The api published the
/// text changes to Redis (`XADD incident-text-changed`) in between; it has
/// no Redis client since phase 5 step 5.4, so this fixture publishes
/// nothing. poller-incidents' DB sink publishes them now, and its tests
/// cover that. The order is pinned by [`upsert_incident_snapshot_with`].
#[cfg(test)]
pub async fn upsert_incident_snapshot(
    pool: &PgPool,
    line_matcher: &common::matcher::LineMatcher,
    incidents: &[IncidentMessage],
    complete: bool,
    heartbeat: RowHeartbeat,
) -> Result<IncidentSnapshotOutcome> {
    upsert_incident_snapshot_with(
        pool,
        line_matcher,
        incidents,
        complete,
        heartbeat,
        |_| async {},
    )
    .await
}

/// [`upsert_incident_snapshot`] with the publisher as a parameter, for the
/// order test. The three steps of `ds_store::incidents`' module docs:
///
/// - publish only after every chunk has committed: a publish before commit
///   could announce an incident that a later failure in this same batch
///   rolls back. `publish_text_changed` must be best effort (log, do not
///   fail); the enricher's hourly sweep is the backstop for a missed one;
/// - before the inference, so an inference failure (a 500, and a retried
///   POST that finds no text change left to publish) cannot drop these;
/// - only a fully written snapshot may say what is absent from it, so the
///   inference runs last (`apply_snapshot` returns an error on any chunk
///   failure, before it).
#[cfg(test)]
async fn upsert_incident_snapshot_with<F, Fut>(
    pool: &PgPool,
    line_matcher: &common::matcher::LineMatcher,
    incidents: &[IncidentMessage],
    complete: bool,
    heartbeat: RowHeartbeat,
    publish_text_changed: F,
) -> Result<IncidentSnapshotOutcome>
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = ()>,
{
    let applied =
        ds_store::incidents::apply_snapshot(pool, line_matcher, incidents, heartbeat).await?;
    if !applied.text_changed_ids.is_empty() {
        publish_text_changed(applied.text_changed_ids).await;
    }
    let present_ids: Vec<&str> = incidents.iter().map(|i| i.incident_id.as_str()).collect();
    let inference =
        ds_store::incidents::removal::infer_removals(pool, &present_ids, complete, heartbeat)
            .await?;
    Ok(IncidentSnapshotOutcome {
        upserted: applied.upserted,
        inference,
    })
}

// Moved to `ds_store::reference` (ingest architecture plan 1A.6).
pub use ds_store::reference::upsert_stations;

// Moved to `ds_store::samples` (ingest architecture plan 1A.5).
pub use ds_store::samples::upsert_station_samples;

/// One `station_samples` row for the per-stop board overlay, with the
/// TIPLOCs its board covers (`tiplocs`; empty when the row predates that
/// column).
#[derive(Debug, Clone)]
pub struct BoardSampleRow {
    pub sample: StationSample,
    pub tiplocs: Vec<String>,
}

/// Every `station_samples` row whose CRS is in `crs_codes` OR whose board
/// covers one of `tiplocs` -- the latter finds the main station's board for
/// a sub-CRS stop (see `ds_store::samples`'s `board_tiplocs`). One query; backs
/// `journey::build_journey_stops_batch`'s platform and board overlays.
/// `tiplocs` must be upper-case, as stored.
pub async fn station_samples_for_crs_or_tiplocs(
    pool: &PgPool,
    crs_codes: &[String],
    tiplocs: &[String],
) -> Result<Vec<BoardSampleRow>> {
    use sqlx::Row;
    if crs_codes.is_empty() && tiplocs.is_empty() {
        return Ok(Vec::new());
    }
    let upper: Vec<String> = crs_codes.iter().map(|c| normalize_code(c)).collect();
    let rows = sqlx::query(
        "SELECT crs, polled_at, departures, COALESCE(tiplocs, '{}') AS tiplocs \
         FROM station_samples WHERE crs = ANY($1::bpchar[]) OR tiplocs && $2::text[]",
    )
    .bind(&upper)
    .bind(tiplocs)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            let departures_json: serde_json::Value = row.try_get("departures")?;
            Ok(BoardSampleRow {
                sample: StationSample {
                    truncated_to: None,
                    crs: row.try_get::<String, _>("crs")?.trim().to_string(),
                    polled_at: row.try_get("polled_at")?,
                    departures: serde_json::from_value(departures_json)?,
                },
                tiplocs: row.try_get("tiplocs")?,
            })
        })
        .collect()
}

// Moved to `ds_store::samples` (ingest architecture plan 1A.5).
pub use ds_store::samples::{upsert_station_full_coverage_samples, upsert_tfl_line_status};

/// The identity of one `TfL` line, for the `/public/lines` catalogue.
pub struct TflLineSummaryRow {
    pub id: String,
    pub name: String,
    pub mode_name: String,
}

/// `TfL` lines, derived from the rows `crates/poller-tfl` wrote rather than
/// from a hand-curated `lines/*.toml` entry.
///
/// A TOML entry would be wrong three ways: the aggregator loads that
/// directory and would overwrite each ingested `TfL` status with a
/// Good-Service fallback on its next cycle; a `LineDefinition` is mostly
/// route topology (ordered CRS stations, segments, sample stations,
/// keywords, thresholds) that a finished-status feed has no use for; and it
/// would drift out of date — `TfL` split "London Overground" into six named
/// lines in 2024. These rows are the feed's own answer, and
/// `upsert_tfl_line_status` prunes the ones that leave it.
pub async fn tfl_line_summaries(pool: &PgPool) -> Result<Vec<TflLineSummaryRow>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT line_id, name, mode_name FROM line_status WHERE source = 'tfl' ORDER BY name",
    )
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok(TflLineSummaryRow {
                id: row.try_get("line_id")?,
                name: row.try_get("name")?,
                mode_name: row.try_get("mode_name")?,
            })
        })
        .collect()
}

// Moved to `ds_store::freshness` (ingest architecture plan 1A.3).
pub use ds_store::freshness::data_freshness;

// Moved to `ds_store::freshness` (ingest architecture plan 1A.3).
pub use ds_store::freshness::{last_incidents_fetch, last_station_full_coverage_samples_fetch};

// Moved to `ds_store::reference` (ingest architecture plan 1A.6).
pub use ds_store::reference::{
    list_stanox_crs, list_stanox_crs_for_crs, list_stanox_crs_for_crs_with, list_stanox_crs_with,
    list_tiploc_crs, list_tiploc_crs_with, upsert_fixed_links, upsert_stanox_crs,
};

/// Every `fixed_links` row whose `from_crs` matches `crs` -- Phase 2's own
/// read-side lookup shape (mirrors `list_stanox_crs_for_crs`'s own
/// `WHERE crs = $1` pattern). Case-insensitive and trim-insensitive via
/// [`normalize_code`] on the input (the column is stored normalised, so
/// `fixed_links_from_crs` serves it), matching this file's single
/// normalization convention for every TIPLOC/CRS lookup (see `list_stanox_crs_for_crs`'s
/// doc comment for the regression this convention closes).
pub async fn list_fixed_links_from_crs(
    executor: impl sqlx::PgExecutor<'_>,
    crs: &str,
) -> Result<Vec<common::FixedLinkRecord>> {
    let rows = sqlx::query_as::<_, FixedLinkRow>(
        "SELECT mode, from_crs, to_crs, minutes, valid_from, valid_to, days_mask, source_sequence \
         FROM fixed_links WHERE from_crs = $1",
    )
    .bind(normalize_code(crs))
    .fetch_all(executor)
    .await?;
    Ok(rows
        .into_iter()
        .map(common::FixedLinkRecord::from)
        .collect())
}

#[derive(Debug, sqlx::FromRow)]
struct FixedLinkRow {
    mode: String,
    from_crs: String,
    to_crs: String,
    minutes: i32,
    valid_from: String,
    valid_to: String,
    days_mask: String,
    source_sequence: i32,
}

impl From<FixedLinkRow> for common::FixedLinkRecord {
    fn from(row: FixedLinkRow) -> Self {
        Self {
            mode: row.mode,
            from_crs: row.from_crs,
            to_crs: row.to_crs,
            minutes: row.minutes,
            valid_from: row.valid_from,
            valid_to: row.valid_to,
            days_mask: row.days_mask,
            source_sequence: row.source_sequence,
        }
    }
}

// Moved to `ds_store::reference` (ingest architecture plan 1A.6).
pub use ds_store::reference::{
    crs_for_tiploc, crs_for_tiploc_with, crs_for_tiplocs_batch, crs_for_tiplocs_batch_with,
};

// Moved to ds_store::reference (ingest architecture plan 1A.10).
pub use ds_store::reference::is_bookable_crs;

// Moved to ds_store::schedule (ingest architecture plan 1A.7).
pub use ds_store::schedule::{get_schedule_line_population, upsert_schedule_line_population};

// Moved to ds_store::schedule (ingest architecture plan 1A.10).
pub use ds_store::schedule::get_overnight_schedule_line_population_entries;

/// One element of a line's population as `GET /public/lines/{id}/trains`
/// needs it, projected by [`list_line_train_entries`].
#[derive(Debug)]
pub struct LineTrainEntryRow {
    /// The entry's `uid` as raw JSON text (`"C10001"`), or `None` when
    /// absent -- passed through verbatim, same as the old
    /// `entry.get("uid").cloned()`.
    pub uid_json: Option<String>,
    /// The entry's `uid` when it is a JSON string -- what the live-state
    /// lookup keys on.
    pub uid: Option<String>,
    /// The entry's `calling_points` as raw JSON text, `None` when absent.
    pub calling_points_json: Option<String>,
    /// The entry's CIF `train_status` (one character), when present -- the
    /// service-mode fallback when `schedule_services` has no row.
    pub train_status: Option<String>,
    /// `tiploc` of the first/last element of `calling_points`, when
    /// `calling_points` is an array and that element's `tiploc` is a string
    /// -- exactly `routes::lines::first_and_last_tiploc`'s old contract.
    pub first_tiploc: Option<String>,
    pub last_tiploc: Option<String>,
    /// The entry's train membership of the line (`line`/`shared`/`touch`),
    /// its run's first/last line station and direction, and its first
    /// public call on the line (`line_due`, split into time and day
    /// offset) -- `None` on a population published before
    /// `schedule-reference` added them (2026-10-06, see
    /// docs/superpowers/specs/2026-10-06-line-membership-design.md).
    pub scope: Option<String>,
    pub direction: Option<String>,
    pub run_first_crs: Option<String>,
    pub run_last_crs: Option<String>,
    pub line_due_time: Option<String>,
    pub line_due_day_offset: Option<i32>,
}

/// [`list_line_train_entries`]' result for a population that exists.
#[derive(Debug)]
pub struct LineTrainEntries {
    pub entries: Vec<LineTrainEntryRow>,
    /// Does the population carry train membership (`scope`)? `false` for
    /// one published before it existed: then a requested scope filter was
    /// NOT applied, and every entry came back.
    pub has_scope: bool,
}

/// The SQL test for "this population carries train membership": its first
/// entry has a `scope` key (`schedule-reference` sets it on every entry or
/// on none). An empty array counts as carrying it (there is nothing to
/// filter); anything but an array does not.
const POPULATION_HAS_SCOPE_SQL: &str = "(jsonb_typeof(p.population) = 'array' \
     AND COALESCE((p.population -> 0) ? 'scope', true))";

/// One decoded row of [`list_line_train_entries`]'s SQL, column for column.
type LineTrainEntryTuple = (
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i32>,
    Option<String>,
);

/// [`LineTrainEntryTuple`] as a [`LineTrainEntryRow`] (the ordinal and the
/// population-wide `has_scope` flag dropped).
fn line_train_entry_row(
    (
        _,
        uid_json,
        uid,
        calling_points_json,
        first_tiploc,
        last_tiploc,
        _,
        scope,
        direction,
        run_first_crs,
        run_last_crs,
        line_due_time,
        line_due_day_offset,
        train_status,
    ): LineTrainEntryTuple,
) -> LineTrainEntryRow {
    LineTrainEntryRow {
        uid_json,
        uid,
        calling_points_json,
        train_status,
        first_tiploc,
        last_tiploc,
        scope,
        direction,
        run_first_crs,
        run_last_crs,
        line_due_time,
        line_due_day_offset,
    }
}

/// A CTE `pop` holding one line's population row for `($1, $2)`: the
/// population as an array (`'[]'` for anything else) and
/// [`POPULATION_HAS_SCOPE_SQL`] -- both worked out ONCE.
///
/// A per-element expression (a select-list column, a `LATERAL` join
/// condition) that names `p.population` itself detoasts the whole
/// population again for every element: about 26 ms per element for the
/// South West Main Line's 1.7 MB (compressed) population, so the 2,890
/// entries of `/trains` took minutes and timed out (measured 2026-10-06
/// on a production-shaped local copy). Through this CTE the per-element
/// expressions read `pop.has_scope`, a plain boolean, and the population
/// is expanded once.
const POPULATION_CTE_SQL: &str = "pop AS MATERIALIZED ( \
         SELECT CASE WHEN jsonb_typeof(p.population) = 'array' \
                     THEN p.population ELSE '[]'::jsonb END AS population, \
                (jsonb_typeof(p.population) = 'array' \
                 AND COALESCE((p.population -> 0) ? 'scope', true)) AS has_scope \
         FROM schedule_line_population p \
         WHERE p.line_id = $1 AND p.service_date = $2)";

/// Every element of one line's population, projected in SQL to what
/// `GET /public/lines/{id}/trains` actually reads (see
/// [`LineTrainEntryRow`]), in published array order.
///
/// That route used to load the whole population into a
/// `serde_json::Value` and then walk it. The projection keeps `api` from
/// materialising any `Value` tree for the population: the calling points it
/// has to echo back come through as raw JSON text and are embedded in the
/// response verbatim (`serde_json::value::RawValue`), and the first/last
/// TIPLOC it needs for route endpoints come out of Postgres as plain
/// strings.
///
/// `None` when no row exists (the route's 404); `Some(vec![])` for a row
/// whose population is an empty array -- or not an array at all, which
/// the old code also treated as "no entries".
pub async fn list_line_train_entries(
    pool: &PgPool,
    line_id: &str,
    service_date: chrono::NaiveDate,
    scopes: Option<&[String]>,
) -> Result<Option<LineTrainEntries>> {
    let rows: Vec<LineTrainEntryTuple> = sqlx::query_as(&format!(
        r"
        WITH {POPULATION_CTE_SQL}
        SELECT x.ord,
               (x.e -> 'uid')::text,
               CASE WHEN jsonb_typeof(x.e -> 'uid') = 'string' THEN x.e ->> 'uid' END,
               (x.e -> 'calling_points')::text,
               CASE WHEN jsonb_typeof(x.e -> 'calling_points') = 'array'
                     AND jsonb_typeof(x.e -> 'calling_points' -> 0 -> 'tiploc') = 'string'
                    THEN x.e -> 'calling_points' -> 0 ->> 'tiploc' END,
               CASE WHEN jsonb_typeof(x.e -> 'calling_points') = 'array'
                     AND jsonb_typeof(x.e -> 'calling_points' -> -1 -> 'tiploc') = 'string'
                    THEN x.e -> 'calling_points' -> -1 ->> 'tiploc' END,
               pop.has_scope,
               x.e ->> 'scope',
               x.e ->> 'direction',
               x.e ->> 'run_first_crs',
               x.e ->> 'run_last_crs',
               x.e -> 'line_due' ->> 'time',
               CASE WHEN jsonb_typeof(x.e -> 'line_due' -> 'day_offset') = 'number'
                    THEN (x.e -> 'line_due' ->> 'day_offset')::int END,
               CASE WHEN jsonb_typeof(x.e -> 'train_status') = 'string'
                    THEN x.e ->> 'train_status' END
        FROM pop
        LEFT JOIN LATERAL jsonb_array_elements(pop.population) WITH ORDINALITY AS x(e, ord)
          -- The scope filter lives in the join, not the WHERE, so a filter
          -- that keeps nothing still yields the one all-NULL row (an
          -- existing population, empty after filtering -- not a 404). A
          -- population without `scope` is never filtered.
          ON ($3::text[] IS NULL
              OR NOT pop.has_scope
              OR x.e ->> 'scope' = ANY($3::text[]))
        ORDER BY x.ord
        "
    ))
    .bind(line_id)
    .bind(service_date)
    .bind(scopes)
    .fetch_all(pool)
    .await?;
    let Some(has_scope) = rows.first().map(|row| row.6) else {
        return Ok(None);
    };
    let entries = rows
        .into_iter()
        // The LEFT JOIN's one all-NULL row for an empty population.
        .filter(|row| row.0.is_some())
        .map(line_train_entry_row)
        .collect();
    Ok(Some(LineTrainEntries { entries, has_scope }))
}

/// One element of a line's population as the slim
/// `GET /public/lines/{id}/trains?view=summary` needs it, projected by
/// [`list_line_train_summary_rows`]. Only `calling_points_json` is large,
/// and it is only filled for the entries the caller asked about.
#[derive(Debug, Clone, Default)]
pub struct LineTrainSummaryRow {
    pub uid: Option<String>,
    pub operator_atoc: Option<String>,
    /// CIF Train Status (one character), see
    /// `schedule_query::LinePopulationEntry::train_status`.
    pub train_status: Option<String>,
    pub scope: Option<String>,
    pub direction: Option<String>,
    pub run_first_crs: Option<String>,
    pub run_last_crs: Option<String>,
    /// `line_due.time` as stored (`"HH:MM:SS"`).
    pub line_due_time: Option<String>,
    pub line_due_day_offset: Option<i32>,
    /// The entry's calling points as raw JSON text: only for the entries
    /// the caller's `ShipRule` asks for (see
    /// [`list_line_train_summary_rows`]), or every entry when the
    /// population predates `line_due` (the caller then works the due time
    /// out itself).
    pub calling_points_json: Option<String>,
}

/// [`list_line_train_summary_rows`]' result for a population that exists.
#[derive(Debug)]
pub struct LineTrainSummaryRows {
    pub rows: Vec<LineTrainSummaryRow>,
    /// As [`LineTrainEntries::has_scope`].
    pub has_scope: bool,
}

/// Every element of one line's population (narrowed to `scopes` like
/// [`list_line_train_entries`]), projected to its small fields, with the
/// calling points only for the entries `ship` names: with no window,
/// every entry; otherwise entries due on the line in the window (minutes
/// after the service date's midnight, `line_due.day_offset * 1440` + its
/// time), and with `at` the running candidates -- due at or before `at`
/// and whose LAST calling point (an upper bound of the last on-line call:
/// calling points are in time order) is no more than the delay grace
/// before `at`, or has no time at all. The caller decides exactly with the
/// on-line stops, as `line_train_summaries::ShipRule::ships` does on the
/// table. Published array order.
///
/// The small fields of every entry come back so the caller can count
/// trains per scope and direction without shipping the calling points of
/// trains it will not show -- those are nearly all of a population's
/// bytes.
#[expect(
    clippy::too_many_lines,
    reason = "one SQL statement and its row decode; splitting would only scatter the column list"
)]
pub async fn list_line_train_summary_rows(
    pool: &PgPool,
    line_id: &str,
    service_date: chrono::NaiveDate,
    scopes: Option<&[String]>,
    ship: crate::data::line_train_summaries::ShipRule,
) -> Result<Option<LineTrainSummaryRows>> {
    #[expect(
        clippy::type_complexity,
        reason = "the tuple mirrors the columns of the SQL row it decodes"
    )]
    let rows: Vec<(
        Option<i64>,
        bool,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i32>,
        Option<String>,
    )> = sqlx::query_as(&format!(
        r"
        WITH {POPULATION_CTE_SQL},
        entries AS (
            SELECT x.ord, x.e, pop.has_scope,
                   CASE WHEN jsonb_typeof(x.e -> 'line_due' -> 'day_offset') = 'number'
                        THEN (x.e -> 'line_due' ->> 'day_offset')::int ELSE 0 END AS due_offset,
                   CASE WHEN x.e -> 'line_due' ->> 'time' ~ '^\d{{2}}:\d{{2}}'
                        THEN substr(x.e -> 'line_due' ->> 'time', 1, 2)::int * 60
                             + substr(x.e -> 'line_due' ->> 'time', 4, 2)::int END AS due_minute,
                   -- The last calling point's time (an upper bound of the
                   -- run's end on the line), NULL when it has none.
                   x.e -> 'calling_points' -> -1 AS last_cp
            FROM pop
            LEFT JOIN LATERAL jsonb_array_elements(pop.population) WITH ORDINALITY AS x(e, ord)
              ON ($3::text[] IS NULL
                  OR NOT pop.has_scope
                  OR x.e ->> 'scope' = ANY($3::text[]))
        )
        SELECT ord, has_scope,
               CASE WHEN jsonb_typeof(e -> 'uid') = 'string' THEN e ->> 'uid' END,
               e ->> 'operator_atoc',
               e ->> 'train_status',
               e ->> 'scope',
               e ->> 'direction',
               e ->> 'run_first_crs',
               e ->> 'run_last_crs',
               e -> 'line_due' ->> 'time',
               CASE WHEN due_minute IS NOT NULL THEN due_offset END,
               CASE WHEN $4::int IS NULL
                      OR NOT has_scope
                      OR (due_minute IS NOT NULL
                          AND due_offset * 1440 + due_minute >= $4::int
                          AND due_offset * 1440 + due_minute < $5::int)
                      OR ($6::int IS NOT NULL
                          AND due_minute IS NOT NULL
                          AND due_offset * 1440 + due_minute <= $6::int
                          AND (last_minute IS NULL OR last_minute + $7::int >= $6::int))
                    THEN (e -> 'calling_points')::text END
        FROM (
            SELECT entries.*,
                   CASE WHEN last_time ~ '^\d{{2}}:\d{{2}}'
                        THEN substr(last_time, 1, 2)::int * 60 + substr(last_time, 4, 2)::int
                             + CASE WHEN jsonb_typeof(last_cp -> 'day_offset') = 'number'
                                    THEN (last_cp ->> 'day_offset')::int * 1440 ELSE 0 END
                   END AS last_minute
            FROM entries,
                 LATERAL (SELECT COALESCE(last_cp ->> 'public_arrival', last_cp ->> 'booked_arrival',
                                          last_cp ->> 'public_departure', last_cp ->> 'booked_departure',
                                          last_cp ->> 'booked_pass') AS last_time) lt
        ) entries
        ORDER BY ord
        "
    ))
    .bind(line_id)
    .bind(service_date)
    .bind(scopes)
    .bind(ship.window.map(|(from, _)| from))
    .bind(ship.window.map(|(_, to)| to))
    .bind(ship.at)
    .bind(crate::data::line_train_summaries::RUNNING_DELAY_GRACE_MINUTES)
    .fetch_all(pool)
    .await?;
    let Some(has_scope) = rows.first().map(|row| row.1) else {
        return Ok(None);
    };
    let rows = rows
        .into_iter()
        .filter(|row| row.0.is_some())
        .map(
            |(
                _,
                _,
                uid,
                operator_atoc,
                train_status,
                scope,
                direction,
                run_first_crs,
                run_last_crs,
                line_due_time,
                line_due_day_offset,
                calling_points_json,
            )| LineTrainSummaryRow {
                uid,
                operator_atoc,
                train_status,
                scope,
                direction,
                run_first_crs,
                run_last_crs,
                line_due_time,
                line_due_day_offset,
                calling_points_json,
            },
        )
        .collect();
    Ok(Some(LineTrainSummaryRows { rows, has_scope }))
}

/// [`get_schedule_line_population`] narrowed IN SQL to the entries whose
/// `scope` is one of `scopes` (published array order kept), plus whether
/// the population carries `scope` at all. A population published before
/// train membership existed comes back whole, with `false`: the caller
/// reports the filter as not applied rather than returning nothing.
pub async fn get_schedule_line_population_scoped(
    pool: &PgPool,
    line_id: &str,
    service_date: chrono::NaiveDate,
    scopes: &[String],
) -> Result<Option<(String, bool)>> {
    let row: Option<(String, bool)> = sqlx::query_as(&format!(
        "SELECT CASE WHEN {POPULATION_HAS_SCOPE_SQL} THEN \
                    COALESCE( \
                        (SELECT jsonb_agg(x.e ORDER BY x.ord) \
                         FROM jsonb_array_elements(p.population) WITH ORDINALITY AS x(e, ord) \
                         WHERE x.e ->> 'scope' = ANY($3::text[])), \
                        '[]'::jsonb)::text \
                ELSE p.population::text END, \
                {POPULATION_HAS_SCOPE_SQL} \
         FROM schedule_line_population p \
         WHERE p.line_id = $1 AND p.service_date = $2"
    ))
    .bind(line_id)
    .bind(service_date)
    .bind(scopes)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

// Moved to ds_store::schedule (ingest architecture plan 1A.10).
pub use ds_store::schedule::list_line_ids_with_uid_in_population;

// Moved to ds_store::schedule (ingest architecture plan 1A.7).
pub use ds_store::schedule::{ScheduleNetworkDeparturesRow, upsert_schedule_network_departures};

/// Reads one station's CIF-derived departures for one service date, if
/// published. `None` when no `schedule-reference` cycle has published for
/// this `(crs, service_date)` yet -- either the station never appears in
/// `stanox_crs` at all, or (far more likely in practice) the current
/// service date's cycle just hasn't run yet. The caller
/// (`routes::departures::get_station_schedule_departures`) maps this to a
/// `404`, the same honesty split `get_station_departures` already uses for
/// `station_samples`.
///
/// Input normalised with [`normalize_code`], not bound raw: `crs` here comes straight off
/// the URL path (`Path<String>` in `routes::departures`, no normalization
/// applied), and this file's other CRS lookups --
/// `list_stanox_crs_for_crs`, `list_fixed_links_from_crs`,
/// `station_names_for_crs_batch` -- all case-fold before comparing. A raw
/// `=` here made this function the odd one out: a caller hitting
/// `/stations/kgx/schedule-departures` (lowercase) would silently 404
/// even though `/stations/KGX/schedule-departures` resolves, purely
/// because this one comparison never normalized case.
pub async fn latest_schedule_network_departures(
    pool: &PgPool,
    crs: &str,
    service_date: chrono::NaiveDate,
) -> Result<Option<serde_json::Value>> {
    use sqlx::Row;
    let row = sqlx::query(
        "SELECT departures FROM schedule_network_departures \
         WHERE crs = $1 AND service_date = $2",
    )
    .bind(normalize_code(crs))
    .bind(service_date)
    .fetch_optional(pool)
    .await?;
    row.map(|r| r.try_get("departures"))
        .transpose()
        .map_err(Into::into)
}

// Moved to ds_store::schedule (ingest architecture plan 1A.7).
pub use ds_store::schedule::ScheduleDestinationDeparturesRow;

/// An opaque-to-the-caller position in one station's ordered results: the
/// last row of the page just returned. The next page is everything
/// strictly after it under `ORDER BY day_offset, scheduled, train_uid`
/// (the train-day order, 2026-10-22: a service date's after-midnight
/// departures sort after its evening ones, not before its first ones).
/// The journey-leg candidate search still orders by `scheduled, train_uid`
/// alone and ignores `day_offset`.
///
/// Two components, not three like the destination-keyed predecessor this
/// replaces: `origin_crs` (the calling point / station being searched) is
/// now the FIXED equality filter for the whole query, constant across
/// every row of one response, so it carries no ordering information and
/// would be a redundant cursor component. `train_uid` alone is a
/// sufficient tiebreaker on `scheduled` because a schedule's `train_uid`
/// is unique per `(service_date, origin_crs)` under normal CIF data (see
/// the calling-point-search design doc's Open Question 2 for the one
/// theoretical exception this doesn't try to rule out).
///
/// `routes::trains` encodes this onto the wire and parses it back; nothing
/// outside that module should construct one from user input without going
/// through that parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallingPointDepartureCursor {
    /// The row's working `day_offset` (0 for a cursor written before
    /// 2026-10-22, which carried none), counted from the row's own service
    /// date.
    pub day_offset: i16,
    pub scheduled: chrono::NaiveTime,
    pub train_uid: String,
    /// The row is of the service date BEFORE the searched one: a train
    /// still running after that date's midnight, which only an
    /// `across_midnight` train search returns (2026-10-22). Always `false`
    /// for the journey-leg candidates.
    pub previous_service_date: bool,
}

/// One page of calling-point-search results.
///
/// `departures` elements are `serde_json::Value` in the
/// `{"uid", "destination_crs", "true_origin_crs", "scheduled": "HH:MM:SS"}`
/// shape -- the exact element shape `crate::render::calling_point_departure_json`
/// reads. `next_cursor` is `Some` only when there is genuinely at least one
/// more row (the query fetches `limit + 1` to know that).
#[derive(Debug, Clone)]
pub struct CallingPointDeparturePage {
    pub departures: Vec<serde_json::Value>,
    pub next_cursor: Option<CallingPointDepartureCursor>,
}

// Moved to ds_store::schedule (ingest architecture plan 1A.7).
pub use ds_store::schedule::ScheduleCallingPointsFullRow;

/// Test fixtures: `ds_store::schedule::upsert_schedule_calling_points_full`
/// through [`ds_store::test_support::schedule_fixture_pool`]. The publish
/// path's staging tables are schedule-reference's (and the owner's) only
/// since release B, so a run as the api's own role seeds as the owner.
#[cfg(test)]
pub async fn upsert_schedule_calling_points_full(
    pool: &PgPool,
    rows: &[ScheduleCallingPointsFullRow],
) -> Result<u64> {
    let fixtures = ds_store::test_support::schedule_fixture_pool(pool).await;
    ds_store::schedule::upsert_schedule_calling_points_full(&fixtures, rows).await
}

/// Test fixtures: `ds_store::schedule::upsert_schedule_destination_departures`,
/// seeded as [`upsert_schedule_calling_points_full`] is.
#[cfg(test)]
pub async fn upsert_schedule_destination_departures(
    pool: &PgPool,
    rows: &[ScheduleDestinationDeparturesRow],
) -> Result<u64> {
    let fixtures = ds_store::test_support::schedule_fixture_pool(pool).await;
    ds_store::schedule::upsert_schedule_destination_departures(&fixtures, rows).await
}

/// One `schedule_destination_departures` row for one `train_uid/service_date`,
/// used to reconstruct a scheduled stop list when `trains.calling_points`
/// hasn't been populated by schedule-matching (`crates/api/src/data/journey.rs`'s
/// fallback source -- see
/// docs/superpowers/specs/2026-09-08-journey-timetable-overlay-design.md §0.2).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CallingPointDepartureRow {
    pub origin_crs: String,
    pub scheduled: chrono::NaiveTime,
    /// How many calendar days past `service_date` `scheduled` actually
    /// falls on -- mirrors `schedule_query::CallingPoint::day_offset` /
    /// `ScheduleDestinationDeparturesRow::day_offset` (see that struct's own
    /// doc comment for the live-confirmed overnight-service example this
    /// exists for). `journey::build_journey_stops`'s fallback branch adds
    /// this many days to `service_date` before pairing it with `scheduled`.
    pub day_offset: i16,
    pub true_origin_crs: Option<String>,
    pub destination_crs: Option<String>,
    /// The schedule's own booked arrival at ITS terminus (not this row's
    /// calling point) -- same column `queries::CallingPointDepartureRow`'s
    /// sibling rows in the departure-board/search paths already select
    /// (e.g. `schedule_departures_between`, `search_journey_leg_candidates`).
    /// Every row for the same `train_uid`/`service_date` carries the same
    /// value (`schedule_destination_departures` denormalizes the terminus
    /// arrival onto every one of the schedule's own departure rows), so any
    /// row -- in practice `journey::build_journey_stops`'s fallback branch
    /// reads it off the LAST one -- gives the same answer.
    /// `journey::build_journey_stops`'s fallback branch (2026-09-22 UX
    /// review finding I16/2.7) uses this to populate the synthetic
    /// `Terminate` stop's `scheduled_arrival`, which was previously always
    /// hardcoded to `None` -- the one time this table's own booked-terminus
    /// arrival went uncollected. Genuinely `NULL` in real published CIF data
    /// for the rare schedule whose public timetable has no booked arrival at
    /// its own terminus (see this struct's sibling doc comments elsewhere in
    /// this file) -- not a bug when it happens, just nothing to show.
    pub destination_arrival: Option<chrono::NaiveTime>,
    /// `destination_arrival`'s own day offset past `service_date` -- mirrors
    /// `day_offset` above for the SAME overnight-service reason, but
    /// computed independently: the terminus arrival can fall on a different
    /// calendar day than this particular calling point's own departure.
    pub destination_arrival_day_offset: i16,
}

/// Every departure-bearing calling point of `train_uid`'s schedule on
/// `service_date`, in true schedule order. See `CallingPointDepartureRow`'s
/// doc comment for why this exists; see the design doc §0.2 for why the
/// schedule's own terminus is NOT among these rows (no `booked_departure`
/// for a `Terminate` calling point) -- the caller appends it separately.
///
/// `ORDER BY day_offset, scheduled`, NOT bare `ORDER BY scheduled` -- a bare
/// `NaiveTime` sort would put a real overnight service's post-midnight
/// calling points (small `scheduled` values, e.g. `00:07`) BEFORE its
/// pre-midnight ones (large values, e.g. `23:48`), inverting the journey
/// timeline for exactly the schedules this whole fix targets. `day_offset`
/// as the leading sort key restores true chronological order; this table's
/// per-train row count is small enough (one schedule's worth of calling
/// points) that no index change is needed for it.
///
/// **No longer `journey::build_journey_stops`'s own fallback source** (see
/// [`list_schedule_calling_points_full_for_train`], below, which replaced it
/// there 2026-09-23) -- `schedule_destination_departures` is built by
/// `schedule_query::resolve::departures_by_destination_crs`, which silently
/// `continue`s (drops the row entirely) whenever a calling point's own
/// TIPLOC doesn't resolve to a CRS via that cycle's `tiploc_to_crs` map.
/// That is the right call for THIS table's actual job (the calling-point
/// search index needs a real CRS to search by, and a station nobody can
/// name can't be searched for), but it made a real, booked calling point
/// whose TIPLOC happened not to resolve vanish ENTIRELY from a single
/// train's pre-tracking calling-point list, while the exact same
/// resolution gap on the post-tracking path (`journey::stops_from_calling_points`,
/// fed from `trains.calling_points`) instead kept the row with a blank
/// identity -- one symptom read as "a real stop is missing", the other as
/// "the same stop shows up unresolved", for what was really one shared
/// root cause. Confirmed against live production data for train `Y80908`
/// on 2026-09-23: its calling point at Northampton (`NMPTN`, booked
/// 17:08/17:18) has both a real booked arrival AND departure -- unlike this
/// function's own `WHERE`-clause siblings, a genuine passenger stop, not a
/// junction -- yet came back with `crs: None`/`name: None` on the
/// post-tracking path. This function is kept (and still exercised by its
/// own tests below) purely because `schedule_destination_departures` still
/// backs `GET /public/trains/search`'s calling-point index, which is
/// unrelated to and unaffected by this change.
pub async fn list_calling_point_departures_for_train(
    pool: &PgPool,
    train_uid: &str,
    service_date: chrono::NaiveDate,
) -> Result<Vec<CallingPointDepartureRow>> {
    let rows = sqlx::query_as::<_, CallingPointDepartureRow>(
        "SELECT origin_crs, scheduled, day_offset, true_origin_crs, destination_crs, \
                destination_arrival, destination_arrival_day_offset \
         FROM schedule_destination_departures \
         WHERE train_uid = $1 AND service_date = $2 \
         ORDER BY day_offset, scheduled",
    )
    .bind(train_uid)
    .bind(service_date)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// One `schedule_calling_points_full` row as read back for a single train's
/// journey view -- deliberately narrower than `ScheduleCallingPointsFullRow`
/// above (no `service_date`/`uid`/`seq`: the caller already knows the first
/// two, having supplied them as the query's own `WHERE` filter, and `seq` is
/// consumed entirely by the `ORDER BY` below, never read back into Rust --
/// same "ordering is SQL's job, not re-sorted in Rust" posture
/// `trip_planning::CallingPointRow` already has for the identical column).
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct ScheduleCallingPointFullRowForTrain {
    pub tiploc: String,
    /// `"origin"`/`"intermediate"`/`"terminate"` -- see
    /// `ScheduleCallingPointsFullRow::kind`'s own doc comment; the caller
    /// (`journey::build_journey_stops`) parses this back into
    /// `schedule_query::CallingPointKind`.
    pub kind: String,
    pub booked_arrival: Option<chrono::NaiveTime>,
    pub booked_departure: Option<chrono::NaiveTime>,
    pub day_offset: i16,
    /// CIF booked platform, NULL when blank or not yet published -- see the
    /// `20260926170000_schedule_calling_points_full_platform` migration.
    pub platform: Option<String>,
    /// Public times, exact working times and direction -- see
    /// `ScheduleCallingPointsFullRow`. NULL on a row published before
    /// migration `20261001160000` until the next publish.
    pub public_arrival: Option<chrono::NaiveTime>,
    pub public_departure: Option<chrono::NaiveTime>,
    pub working_arrival: Option<chrono::NaiveTime>,
    pub working_departure: Option<chrono::NaiveTime>,
    pub working_pass: Option<chrono::NaiveTime>,
    pub can_board: Option<bool>,
    pub can_alight: Option<bool>,
    pub request_stop: Option<bool>,
}

/// Every calling point of `train_uid`'s resolved (non-cancelled) schedule on
/// `service_date`, in true schedule order, straight off
/// `schedule_calling_points_full` -- `journey::build_journey_stops`'s
/// fallback source when `trains.calling_points` hasn't been populated by
/// schedule-matching yet (see `list_calling_point_departures_for_train`'s
/// own doc comment, above, for why this replaced
/// `schedule_destination_departures` there). Unlike that predecessor:
///
/// * every calling point comes back, INCLUDING one whose TIPLOC never
///   resolves to a CRS -- resolution happens later, in
///   `journey::stops_from_calling_points`, via the same
///   `crs_for_tiplocs_batch` batch join the primary (`trains.calling_points`)
///   path already uses, so a resolution gap now degrades identically on
///   both paths instead of "missing" on one and "unresolved" on the other;
/// * the schedule's own terminating calling point is already one of these
///   rows (`kind = 'terminate'`), so the caller no longer needs to
///   separately reconstruct a synthetic `Terminate` stop from a
///   denormalized `destination_crs`/`destination_arrival` pair.
///
/// `ORDER BY seq` alone (not `day_offset, scheduled` like its predecessor):
/// `seq` is assigned at publish time by walking the schedule's own resolved
/// `calling_points` in order (`schedule-reference`'s
/// `publish_schedule_calling_points_full`), so it is already true
/// chronological order -- including across a midnight crossing -- with no
/// separate day-offset leading key needed to recover it.
pub async fn list_schedule_calling_points_full_for_train(
    pool: &PgPool,
    train_uid: &str,
    service_date: chrono::NaiveDate,
) -> Result<Vec<ScheduleCallingPointFullRowForTrain>> {
    let rows = sqlx::query_as::<_, ScheduleCallingPointFullRowForTrain>(
        "SELECT tiploc, kind, booked_arrival, booked_departure, day_offset, platform, \
                public_arrival, public_departure, working_arrival, working_departure, working_pass, \
                can_board, can_alight, request_stop \
         FROM schedule_calling_points_full \
         WHERE service_date = $1 AND uid = $2 \
         ORDER BY seq",
    )
    .bind(service_date)
    .bind(train_uid)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Cheap, day-scoped existence probe backing the 404-versus-`200 []` split.
///
/// **Scoped to the DAY, not to the destination**, and that is a deliberate
/// semantic change from the bucket shape this replaces. Under a flat table
/// an empty result set is empty whether the destination is unknown or the
/// timetable is missing, so the only honest thing left to probe is whether
/// today's CIF publish landed at all. Consequently `404` now means "we do
/// not have today's timetable" and an unknown or train-less destination CRS
/// returns an empty `200`. See
/// docs/superpowers/specs/2026-09-07-train-listing-destination-search-sizing-design.md
/// §3 and §7 item 3 -- this diverges from
/// `routes::departures::get_station_schedule_departures`' own split, which
/// is unchanged.
///
/// One indexed lookup: `service_date` is the primary key's leading column.
pub(crate) async fn schedule_destination_departures_published_for(
    pool: &PgPool,
    service_date: chrono::NaiveDate,
) -> Result<bool> {
    let probe: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM schedule_destination_departures WHERE service_date = $1 LIMIT 1",
    )
    .bind(service_date)
    .fetch_optional(pool)
    .await?;
    Ok(probe.is_some())
}

/// Whether `schedule_destination_departures` has any row for the calling
/// point `crs` on `service_date`: the station is on that day's published
/// timetable. `GET /public/stations/{crs}/schedule-departures` uses it to
/// tell a station whose departures have all gone (`200 []`) from one with
/// no timetable at all (`404`).
///
/// `crs` is normalised with [`normalize_code`]. One probe on
/// `schedule_destination_departures_calling_point_idx`
/// (`service_date, origin_crs, ...`).
pub(crate) async fn schedule_destination_departures_has_station(
    pool: &PgPool,
    crs: &str,
    service_date: chrono::NaiveDate,
) -> Result<bool> {
    let probe: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM schedule_destination_departures \
         WHERE service_date = $1 AND origin_crs = $2 LIMIT 1",
    )
    .bind(service_date)
    .bind(normalize_code(crs))
    .fetch_optional(pool)
    .await?;
    Ok(probe.is_some())
}

/// The earliest and latest `service_date` with any
/// `schedule_destination_departures` rows, or `None` when the table is
/// empty. This is the timetable `GET /public/trains/search` can actually
/// answer from: `schedule-reference` publishes today plus its forward
/// window, and the aggregator prunes behind its retention window, so the
/// range follows both settings without either being copied here.
///
/// Two index endpoint probes (the primary key and the calling-point index
/// both lead with `service_date`), not a scan.
pub async fn schedule_destination_departures_date_range(
    pool: &PgPool,
) -> Result<Option<(chrono::NaiveDate, chrono::NaiveDate)>> {
    let (earliest, latest): (Option<chrono::NaiveDate>, Option<chrono::NaiveDate>) =
        sqlx::query_as(
            "SELECT min(service_date), max(service_date) FROM schedule_destination_departures",
        )
        .fetch_one(pool)
        .await?;
    Ok(earliest.zip(latest))
}

/// The inputs of [`search_schedule_calling_point_departures`].
#[derive(Debug, Clone, Copy)]
pub struct CallingPointSearch<'a> {
    /// The searched calling point (`origin_crs`).
    pub station_crs: &'a str,
    pub service_date: chrono::NaiveDate,
    /// Inclusive lower bound on the departure from `station_crs`, in
    /// train-day minutes (see [`train_day_minutes`]).
    pub depart_from: i32,
    /// Inclusive upper bound on that departure, in train-day minutes.
    pub depart_to: Option<i32>,
    pub true_origin_crs: Option<&'a str>,
    /// The train's true terminus (`destination_crs`), exactly
    /// (2026-10-30, DS-213: the `/trains` search's `terminates_at`).
    pub terminates_at: Option<&'a str>,
    pub stops_at: Option<&'a str>,
    /// Inclusive bounds on the arrival at `stops_at`, in train-day minutes.
    pub arrive_from: Option<i32>,
    pub arrive_to: Option<i32>,
    /// ATOC codes: the row's `operator_atoc` must be one of them. `None` is
    /// no filter; an empty slice matches nothing.
    pub operators: Option<&'a [String]>,
    /// The advanced stop filters (2026-10-30): `calls_at`, `via`, `avoid`
    /// and `avoid_stop` over the part of the train ridden. `None` is no
    /// filter (and no extra read). See
    /// [`search_schedule_calling_point_departures`].
    pub stop_filter: Option<&'a crate::data::stop_filters::SearchStopFilter>,
    /// Also the PREVIOUS service date's trains still running after its
    /// midnight (2026-10-22): its `day_offset >= 1` rows whose departure,
    /// on `service_date`'s clock, falls inside the bounds. See
    /// [`search_schedule_calling_point_departures`].
    pub across_midnight: bool,
    pub after: Option<&'a CallingPointDepartureCursor>,
    pub limit: i64,
}

/// Minutes past the service date's midnight, `day_offset * 1440` plus the
/// clock time's minutes: "train-day minutes", over 1440 after midnight.
/// The same scale as the trip planner's minutes (`/Trips/plan`'s
/// `dayOffset`).
#[must_use]
pub fn train_day_minutes(time: chrono::NaiveTime, day_offset: u32) -> i32 {
    use chrono::Timelike as _;
    // At most 1 * 1440 + 1439: no truncation.
    #[expect(
        clippy::cast_possible_wrap,
        reason = "a day offset of 0 or 1 and a clock minute fit an i32"
    )]
    let minutes = (day_offset * 1440 + time.hour() * 60 + time.minute()) as i32;
    minutes
}

/// How far a call's public (GBTT) time may sit from its working (WTT) one
/// for [`search_schedule_calling_point_departures`]' index range to still
/// reach it, in minutes. The range is on the working `scheduled` (the
/// index column) and the filter on the public time, so the range is
/// widened by this much either side. Measured on production on 2026-10-22
/// over every row with a public departure (9.15M, service dates 2026-10-14
/// to 2026-11-19): the public time is never LATER than the working one, at
/// most 28 minutes earlier, and only 32 rows differ by more than 15. An
/// hour leaves twice the worst gap seen; a gap past it would hide that one
/// call from a window ending within the hour after its working time.
const PUBLIC_WORKING_SLACK_MINUTES: i32 = 60;

/// The SQL of [`search_schedule_calling_point_departures`], for one of its
/// two day bands: the rows whose working departure is on the service date
/// itself (`later_days == false`), or after its midnight. See that
/// function for why there are two.
#[expect(
    clippy::too_many_lines,
    reason = "one SQL statement, most of it the query text itself"
)]
fn calling_point_search_sql(later_days: bool) -> String {
    // `MOD(a - b + 36h, 24h) - 12h`: the signed gap from clock time `b` to
    // clock time `a`, taken the short way round midnight (the rule
    // `render::public_else_working` and `nearest_day_offset` date a time
    // by). In seconds.
    let gap = |a: &str, b: &str| {
        format!("(MOD(EXTRACT(EPOCH FROM {a}) - EXTRACT(EPOCH FROM {b}) + 129600, 86400) - 43200)")
    };
    // A call's departure in train-day seconds: its working one, moved to
    // its public one when it has one. Floored to train-day minutes, as
    // `scheduled` (`HH:MM`) is shown.
    let departure_min = |t: &str| {
        format!(
            "FLOOR(({t}.day_offset * 86400 + EXTRACT(EPOCH FROM {t}.scheduled) \
             + COALESCE({gap}, 0)) / 60)",
            gap = gap(&format!("{t}.public_departure"), &format!("{t}.scheduled")),
        )
    };
    // An intermediate call's arrival: the working one dated from the
    // call's own departure, moved to the public one when there is one;
    // NULL when the call has neither.
    let stop_arrival_min = |s: &str| {
        let working = format!("COALESCE({s}.calling_point_arrival, {s}.scheduled)");
        format!(
            "CASE WHEN {s}.calling_point_arrival IS NULL \
                   AND {s}.public_calling_point_arrival IS NULL THEN NULL \
             ELSE FLOOR(({s}.day_offset * 86400 + EXTRACT(EPOCH FROM {s}.scheduled) \
                  + {to_working} + COALESCE({to_public}, 0)) / 60) END",
            to_working = gap(&working, &format!("{s}.scheduled")),
            to_public = gap(&format!("{s}.public_calling_point_arrival"), &working),
        )
    };
    // The terminus's arrival, likewise (its day offset is stored).
    let terminus_arrival_min = format!(
        "CASE WHEN main.destination_arrival IS NULL AND main.public_destination_arrival IS NULL \
              THEN NULL \
         ELSE FLOOR((main.destination_arrival_day_offset * 86400 \
              + EXTRACT(EPOCH FROM COALESCE(main.destination_arrival, main.public_destination_arrival)) \
              + COALESCE({to_public}, 0)) / 60) END",
        to_public = gap(
            "main.public_destination_arrival",
            "main.destination_arrival"
        ),
    );
    // The outer `LEFT JOIN LATERAL` runs only on the page's rows (at most
    // `limit + 1`), and only when `stops_at` is set (`$5 IS NOT NULL` is a
    // one-time filter): it picks the EARLIEST call at `stops_at` that
    // satisfies the SAME predicate as the second `EXISTS` -- later in the
    // journey by `(day_offset, scheduled)`, alightable, inside the optional
    // arrival bounds. That predicate is the one the filter accepted the row
    // on, so the arrival reported is always of a call the filter matched.
    // When it finds none, the row matched on the true terminus (which has
    // no row of its own here), and the caller reports the terminus arrival.
    // Keep the lateral's predicate and the second `EXISTS` identical. (A
    // single-level `LEFT JOIN LATERAL` with the filter folded into it was
    // tried first: equivalent results, but Postgres's generic plan for it
    // drops the ordered index scan for a bitmap scan plus a sort of every
    // row at the station, even with no `stops_at`.)
    let main_departure = departure_min("main");
    let stop_arrival = stop_arrival_min("stop");
    let lateral_arrival = stop_arrival_min("s");
    // The day band. The same-day band keeps the plan this query has always
    // had: an ordered range scan of `schedule_destination_departures_
    // calling_point_idx` (service_date, origin_crs, scheduled, train_uid)
    // that stops at `LIMIT` -- `day_offset = 0` is a constant, so ordering
    // by it costs nothing -- narrowed to the working times that can hold a
    // public time inside the window ($13, $14). The later band sorts its
    // (few) rows.
    let (band, keyset) = if later_days {
        (
            "main.day_offset >= 1",
            "($9::time IS NULL \
              OR (main.day_offset, main.scheduled, main.train_uid) > ($12::int2, $9, $10))",
        )
    } else {
        (
            "main.day_offset = 0 \
              AND main.scheduled >= $13::time \
              AND ($14::time IS NULL OR main.scheduled < $14)",
            "($9::time IS NULL OR (main.scheduled, main.train_uid) > ($9, $10))",
        )
    };
    format!(
        r"
            SELECT page.*,
                   stop.scheduled AS stop_scheduled, stop.day_offset AS stop_day_offset,
                   stop.calling_point_arrival AS stop_arrival,
                   stop.public_calling_point_arrival AS stop_public_arrival
            FROM (
            SELECT main.train_uid, main.destination_crs, main.true_origin_crs, main.scheduled, main.destination_arrival, main.destination_arrival_day_offset, main.operator_atoc,
                   main.headcode, main.public_departure, main.public_destination_arrival, main.day_offset
            FROM schedule_destination_departures main
            WHERE main.service_date = $1
              AND main.origin_crs = $2
              -- A set-down-only row is somewhere to get off, never a train
              -- to catch (migration 20261001170000; NULL = older row).
              AND main.can_board IS NOT FALSE
              AND {band}
              AND {main_departure} >= $3::int4
              AND ($6::int4 IS NULL OR {main_departure} <= $6)
              AND ($4::text[] IS NULL OR main.true_origin_crs = ANY($4))
              AND ($16::text[] IS NULL OR main.destination_crs = ANY($16))
              AND ($15::text[] IS NULL OR main.operator_atoc = ANY($15))
              AND (
                    $5::text[] IS NULL
                    -- The true terminus: arrival-only, so it has no row of
                    -- its own here and is reachable ONLY as this column.
                    -- (`$5` holds the CRS codes of one station: a platform
                    -- group's public CRS stands for every member.)
                    OR main.destination_crs = ANY($5)
                    OR EXISTS (
                        SELECT 1
                        FROM schedule_destination_departures stop
                        WHERE stop.service_date = $1
                          AND stop.train_uid = main.train_uid
                          AND stop.origin_crs = ANY($5)
                          AND stop.can_alight IS NOT FALSE
                          -- A call at the calling point `stops_at` named --
                          -- same station this result row is anchored at, or
                          -- a different one -- counts only if it comes
                          -- LATER: otherwise it is not reachable from the
                          -- searched calling point at all (2026-09-22:
                          -- this used to be gated to the same-station case
                          -- only -- see the design doc's superseded
                          -- 2026-09-17 addendum -- but `stops at X` now
                          -- means `later than the search origin` for every
                          -- X, not just a same-station loop match).
                          AND (stop.day_offset, stop.scheduled)
                              > (main.day_offset, main.scheduled)
                    )
              )
              AND (
                    ($7::int4 IS NULL AND $8::int4 IS NULL)
                    OR (
                        main.destination_crs = ANY($5)
                        AND ($7::int4 IS NULL OR {terminus_arrival_min} >= $7)
                        AND ($8::int4 IS NULL OR {terminus_arrival_min} <= $8)
                    )
                    OR EXISTS (
                        SELECT 1
                        FROM schedule_destination_departures stop
                        WHERE stop.service_date = $1
                          AND stop.train_uid = main.train_uid
                          AND stop.origin_crs = ANY($5)
                          AND stop.can_alight IS NOT FALSE
                          AND (stop.day_offset, stop.scheduled)
                              > (main.day_offset, main.scheduled)
                          AND ($7::int4 IS NULL OR {stop_arrival} >= $7)
                          AND ($8::int4 IS NULL OR {stop_arrival} <= $8)
                    )
              )
              AND {keyset}
            ORDER BY main.day_offset, main.scheduled, main.train_uid
            LIMIT $11
            ) page
            LEFT JOIN LATERAL (
                SELECT s.scheduled, s.day_offset, s.calling_point_arrival, s.public_calling_point_arrival
                FROM schedule_destination_departures s
                WHERE $5::text[] IS NOT NULL
                  AND s.service_date = $1
                  AND s.train_uid = page.train_uid
                  AND s.origin_crs = ANY($5)
                  AND s.can_alight IS NOT FALSE
                  AND (s.day_offset, s.scheduled) > (page.day_offset, page.scheduled)
                  AND ($7::int4 IS NULL OR {lateral_arrival} >= $7)
                  AND ($8::int4 IS NULL OR {lateral_arrival} <= $8)
                ORDER BY s.day_offset, s.scheduled
                LIMIT 1
            ) stop ON TRUE
            ORDER BY page.day_offset, page.scheduled, page.train_uid
            "
    )
}

/// [`calling_point_search_sql`] for each band, built once.
static SAME_DAY_SEARCH_SQL: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| calling_point_search_sql(false));
static LATER_DAYS_SEARCH_SQL: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| calling_point_search_sql(true));

/// The clock time `minutes` past midnight names, for a minute in a day.
fn minute_of_day(minutes: i32) -> chrono::NaiveTime {
    let minutes = u32::try_from(minutes.clamp(0, 1439)).unwrap_or(0);
    chrono::NaiveTime::from_hms_opt(minutes / 60, minutes % 60, 0).unwrap_or(chrono::NaiveTime::MIN)
}

/// One result row. The `stop_*` columns describe the intermediate call
/// `stops_at` matched on; all `None` when `stops_at` is unset or
/// matched the true terminus instead.
#[derive(sqlx::FromRow)]
struct CallingPointRow {
    train_uid: String,
    destination_crs: String,
    true_origin_crs: Option<String>,
    scheduled: chrono::NaiveTime,
    destination_arrival: Option<chrono::NaiveTime>,
    destination_arrival_day_offset: i16,
    operator_atoc: Option<String>,
    /// The CIF Train Identity (`BS` headcode, e.g. `"1S00"`); NULL for
    /// a blank one and for rows published before the column.
    headcode: Option<String>,
    public_departure: Option<chrono::NaiveTime>,
    public_destination_arrival: Option<chrono::NaiveTime>,
    day_offset: i16,
    stop_scheduled: Option<chrono::NaiveTime>,
    stop_day_offset: Option<i16>,
    stop_arrival: Option<chrono::NaiveTime>,
    stop_public_arrival: Option<chrono::NaiveTime>,
    /// The calling point the row was read at (`origin_crs`): the searched
    /// CRS, or one member of a platform group. Set after the read.
    #[sqlx(skip)]
    station_crs: String,
}

/// A keyset position in one service date's stream of
/// [`search_schedule_calling_point_departures`]: rows strictly after
/// `(day_offset, scheduled, train_uid)`, in that stream's own day offsets.
#[derive(Debug, Clone)]
struct StreamKeyset {
    day_offset: i16,
    scheduled: chrono::NaiveTime,
    train_uid: String,
}

/// Where a page cursor puts each stream of an `across_midnight` search.
/// The merged order is `(day offset on the searched date's clock, working
/// time, previous date first, train_uid)` ([`merge_key`]). In the stream
/// the cursor's row came from, it is that row's own position. In the other
/// one it is a whole `(day, time)` boundary: with an empty `train_uid`
/// (every uid sorts after it) the searched date's rows at the cursor's
/// time all still follow a previous-date cursor; one second later (times
/// are whole seconds) the previous date's rows at that time all precede a
/// searched-date cursor.
fn stream_keyset(cursor: &CallingPointDepartureCursor, previous_stream: bool) -> StreamKeyset {
    if cursor.previous_service_date == previous_stream {
        return StreamKeyset {
            day_offset: cursor.day_offset,
            scheduled: cursor.scheduled,
            train_uid: cursor.train_uid.clone(),
        };
    }
    if previous_stream {
        // A searched-date cursor, in the previous date's stream: just
        // after its `(day, time)`, a day later on that date's clock.
        let next_second = cursor.scheduled + chrono::Duration::seconds(1);
        let wrapped = next_second < cursor.scheduled;
        StreamKeyset {
            day_offset: cursor.day_offset + 1 + i16::from(wrapped),
            scheduled: next_second,
            train_uid: String::new(),
        }
    } else {
        // A previous-date cursor, in the searched date's stream: at its
        // `(day, time)`, a day earlier on this date's clock.
        StreamKeyset {
            day_offset: cursor.day_offset - 1,
            scheduled: cursor.scheduled,
            train_uid: String::new(),
        }
    }
}

/// A row's place in the merged order, before its `train_uid`: see
/// [`stream_keyset`].
fn merge_key(previous: bool, row: &CallingPointRow) -> (i16, chrono::NaiveTime, bool) {
    (
        row.day_offset - i16::from(previous),
        row.scheduled,
        !previous,
    )
}

/// One service date's part of [`search_schedule_calling_point_departures`]:
/// its bounds already on that date's own train-day clock.
struct DateSearch<'a> {
    /// The one calling point read (a platform group is read one member at
    /// a time, see [`search_schedule_calling_point_departures_in`]).
    station_crs: &'a str,
    service_date: chrono::NaiveDate,
    /// The CRS codes of the train's true origin, terminus and `stops_at`
    /// station: one code each, or a platform group's every member.
    true_origin_crs: Option<&'a [String]>,
    terminates_at: Option<&'a [String]>,
    stops_at: Option<&'a [String]>,
    operators: Option<&'a [String]>,
    stop_filter: Option<&'a crate::data::stop_filters::SearchStopFilter>,
    depart_from: i32,
    depart_to: Option<i32>,
    arrive_from: Option<i32>,
    arrive_to: Option<i32>,
    keyset: Option<StreamKeyset>,
    /// Whether to read the rows before the date's midnight at all.
    same_day_band: bool,
    fetch: i64,
}

/// The first `fetch` rows of one service date after `keyset`, in train-day
/// order: its same-day band, then its later one (see
/// [`calling_point_search_sql`]).
#[expect(
    clippy::cast_possible_wrap,
    reason = "a band holds at most `fetch` rows, an i64 page size"
)]
async fn search_one_service_date(
    pool: &PgPool,
    search: &DateSearch<'_>,
) -> Result<Vec<CallingPointRow>> {
    // Two bands, in train-day order: the departures on the service date
    // itself, then those after its midnight (`day_offset >= 1`). The same-
    // day band is the cheap one (see `calling_point_search_sql`) and fills
    // almost every page; the later band only runs once it runs out, on a
    // search's last page, or for a window that starts after midnight. A
    // band no departure in the window can fall in is skipped: the public
    // time sits within `PUBLIC_WORKING_SLACK_MINUTES` of the working one.
    let slack = PUBLIC_WORKING_SLACK_MINUTES;
    let keyset = search.keyset.as_ref();
    let cursor_day = keyset.map_or(0, |cursor| cursor.day_offset);
    let mut rows: Vec<CallingPointRow> = Vec::new();
    for later_days in [false, true] {
        let wanted = search.fetch - rows.len() as i64;
        if wanted <= 0 {
            break;
        }
        let in_window = if later_days {
            search.depart_to.is_none_or(|to| to + slack >= 1440)
        } else {
            search.same_day_band && cursor_day == 0 && search.depart_from - slack < 1440
        };
        if !in_window {
            continue;
        }
        // The same-day band's working-time range (`$13`, `$14`).
        let range_start = minute_of_day(search.depart_from - slack);
        let range_end = search
            .depart_to
            .map(|to| to + slack + 1)
            .filter(|end| *end < 1440)
            .map(minute_of_day);
        let sql: &str = if later_days {
            &LATER_DAYS_SEARCH_SQL
        } else {
            &SAME_DAY_SEARCH_SQL
        };
        // With stop filters, the band is read in batches until enough rows
        // pass them (or it runs out), each batch continuing after the last
        // row read; without, one read of exactly what is wanted.
        let mut position = keyset.cloned();
        loop {
            let wanted = search.fetch - rows.len() as i64;
            if wanted <= 0 {
                break;
            }
            let batch = if search.stop_filter.is_some() {
                (wanted * 2).clamp(STOP_FILTER_MIN_BATCH, STOP_FILTER_MAX_BATCH)
            } else {
                wanted
            };
            let mut band: Vec<CallingPointRow> = sqlx::query_as(sql)
                .bind(search.service_date)
                .bind(search.station_crs)
                .bind(search.depart_from)
                .bind(search.true_origin_crs)
                .bind(search.stops_at)
                .bind(search.depart_to)
                .bind(search.arrive_from)
                .bind(search.arrive_to)
                .bind(position.as_ref().map(|c| c.scheduled))
                .bind(position.as_ref().map(|c| c.train_uid.as_str()))
                .bind(batch)
                .bind(position.as_ref().map(|c| c.day_offset))
                .bind(range_start)
                .bind(range_end)
                .bind(search.operators)
                .bind(search.terminates_at)
                .fetch_all(pool)
                .await?;
            for row in &mut band {
                row.station_crs = search.station_crs.to_string();
            }
            let Some(filter) = search.stop_filter else {
                rows.extend(band);
                break;
            };
            let exhausted = (band.len() as i64) < batch;
            position = band.last().map(|row| StreamKeyset {
                day_offset: row.day_offset,
                scheduled: row.scheduled,
                train_uid: row.train_uid.clone(),
            });
            rows.extend(retain_stop_filtered(pool, search.service_date, filter, band).await?);
            if exhausted {
                break;
            }
        }
    }
    Ok(rows)
}

/// The batch [`search_one_service_date`] reads with stop filters set:
/// twice the rows still wanted, within these bounds. Most filters keep
/// most trains, so the first batch usually fills the page; a rare one
/// reads a station's whole day in a few batches of the larger size.
const STOP_FILTER_MIN_BATCH: i64 = 100;
const STOP_FILTER_MAX_BATCH: i64 = 400;

/// The rows of `band` whose train passes `filter`, in order: one read of
/// every row's train's calling points (`schedule_calling_points_full`'s
/// primary key), then [`crate::data::stop_filters::SearchStopFilter::accepts`].
async fn retain_stop_filtered(
    pool: &PgPool,
    service_date: chrono::NaiveDate,
    filter: &crate::data::stop_filters::SearchStopFilter,
    band: Vec<CallingPointRow>,
) -> Result<Vec<CallingPointRow>> {
    let mut uids: Vec<String> = band.iter().map(|row| row.train_uid.clone()).collect();
    uids.sort_unstable();
    uids.dedup();
    let calls = crate::data::stop_filters::fetch_calls(pool, service_date, &uids).await?;
    Ok(band
        .into_iter()
        .filter(|row| {
            let stop = row.stop_scheduled.zip(row.stop_day_offset);
            calls
                .get(&row.train_uid)
                .is_some_and(|calls| filter.accepts(calls, row.scheduled, row.day_offset, stop))
        })
        .collect())
}

/// The calling-point-first train search's one read: a bounded index range
/// scan over `schedule_destination_departures_calling_point_idx`, with a
/// keyset cursor. Replaces `search_schedule_destination_departures`
/// (destination-first) in place -- see
/// docs/superpowers/specs/2026-09-08-calling-point-train-search-design.md.
///
/// `station_crs` is REQUIRED and matches the `origin_crs` column -- already
/// "the calling point of this row" (`schedule_query::DestinationDeparture`'s
/// own doc comment), so no data-model change was needed for the primary
/// key, only a new leading index. `true_origin_crs` is an optional filter
/// layered on top, independent of `station_crs`.
///
/// **Times are train-day minutes on the public basis** (2026-10-22).
/// `depart_from` (inclusive) is the caller's explicit lower bound, or its
/// own `now`-forward default (see `crates/api/src/routes/trains.rs`'s own
/// doc comment for that default's rules), already resolved; `depart_to` is
/// an inclusive upper bound. Each is minutes past `service_date`'s midnight
/// ([`train_day_minutes`]), so 01:30 after midnight is 1530 and a window
/// from 22:00 to 01:30 is `1320..=1530`. A row is compared by the time it
/// is shown at -- its public departure, else its working one, floored to
/// the minute and dated by its own `day_offset` -- and the results run in
/// train-day order, `(day_offset, scheduled, train_uid)` on the working
/// time (the index's key, and the cursor's), so a service date's
/// after-midnight departures come last instead of first. Every row is of
/// `service_date`'s own services: the search covers that whole train day,
/// and never the previous date's trains still running after midnight --
/// unless `across_midnight` asks for them.
///
/// **`across_midnight`** (2026-10-22) adds the previous service date's
/// rows after its midnight (`day_offset >= 1`) whose departure, read on
/// `service_date`'s clock (train-day minutes less 1440), falls inside the
/// same bounds -- the trains still running in the small hours of
/// `service_date` that belong to the day before, as `/Trips/plan`'s
/// `acrossMidnight` merges two dates' trains. Each date is read on its own
/// (the same bands, the same plan) and the two merged in train-day order
/// on `service_date`'s clock; each row's `service_date` key says which
/// date it is of, and its day offsets count from that date. The cursor
/// records which date its row came from, so a page boundary falls cleanly
/// between the two (see `stream_keyset`).
///
/// `operators`, when given, keeps the rows whose `operator_atoc` is one
/// of those ATOC codes ("any of"; a row with no operator never matches).
///
/// **`stops_at`: "calls at this station LATER in the journey than the
/// searched calling point" (a plain membership test with an ordering
/// constraint, not relational division).** `None` means "no filter" (every
/// row matches). `Some(crs)` means the schedule must call at that CRS on
/// the SAME `service_date`, strictly after the calling point this result
/// row is itself anchored at -- either
///
/// * some other departure-bearing row of the same `train_uid` carries it
///   (a correlated `EXISTS` on `origin_crs`, the same column `station_crs`
///   matches against) -- departure-BEARING, so an arrival-only call that
///   is not the terminus would fall through both branches; CIF's `LI`
///   records carry both times, making that case theoretical rather than
///   real; or
/// * it is the schedule's TRUE terminating calling point
///   (`main.destination_crs`), which has no `booked_departure` and so
///   never gets a row of its own in this table at all (see the table's own
///   migration comment).
///
/// Both halves changed in the "loop service" fix (2026-09-17), and both for
/// the same reason -- a CRS does not identify one PLACE IN A JOURNEY,
/// exactly the mistake `journey::assign_events_to_stops` was fixed for. The
/// ordering rule below was then widened (2026-09-22, superseding part of
/// the 2026-09-17 fix -- see this function's own history and
/// docs/superpowers/specs/2026-09-09-stops-at-search-filter-design.md's
/// "Addendum (2026-09-22)") from applying only when `stops_at` repeats
/// `station_crs` to applying unconditionally, on the product decision that
/// "stops at X" should always mean "you can actually get there from where
/// you searched" -- no special-cased exception for a `stops_at` value that
/// differs from `station_crs`.
///
/// 1. EVERY call this branch matches -- same station as the search anchor
///    or a different one -- counts only if it comes LATER in the journey,
///    by `(day_offset, scheduled)`. This is what makes `stops_at ==
///    station_crs` a real question instead of a tautology: a row is a
///    member of its own calling-point list by construction, so an
///    unrestricted `EXISTS` made "departing from WAT AND stopping at WAT"
///    match every single train out of Waterloo -- byte-for-byte the same
///    result set as supplying no `stops_at` at all (live-confirmed against
///    a real Postgres before the 2026-09-17 fix). What a caller typing the
///    same station twice means is "come BACK here": a loop/circular
///    working such as South Western Railway's Kingston Loop (train
///    L82877, 2026-09-14 -- Waterloo 07:27 round via Clapham Junction,
///    Kingston and Richmond, terminating back at Waterloo 08:46). The same
///    reasoning now extends to any other named station too: a rider typing
///    "stops at Reading" wants trains that genuinely go on to reach
///    Reading from where they searched, not ones that already passed
///    through Reading before reaching the search origin.
///
///    LATER, not merely OTHER, and the difference is not academic. A
///    working that passes back through its own origin and carries on
///    (`WAT -> ... -> WAT -> ... -> SOU`) offers two WAT departures, and
///    only the FIRST of them comes back; a bare "some other row at this
///    CRS" test would return both, half of them being trains the caller
///    would board expecting a return that never happens. The same logic
///    applies across two different stations: a working that calls at X
///    AFTER the searched station is exactly what a caller wants, but one
///    that called at X BEFORE ever reaching the searched station is not
///    reachable from there at all.
///
///    The comparison is `(day_offset, scheduled)`, not `scheduled` alone:
///    a real overnight schedule crosses midnight and its later calls carry
///    a smaller clock time (see `day_offset`'s own migration). Two
///    same-station calls can never TIE under it, and the guarantee is
///    structural rather than a fact about timetabling: this table's
///    primary key covers `(service_date, destination_crs, scheduled,
///    train_uid, origin_crs)`, `destination_crs` is constant per
///    `(service_date, train_uid)` (`schedule_query::resolve::
///    departures_by_destination_crs` computes it once from the schedule's
///    last calling point), and the ingest is `ON CONFLICT DO NOTHING`, so
///    two same-station calls sharing a `scheduled` cannot BOTH be rows
///    here -- they collapse to one at insert. (Note the boundary: the key
///    does not carry `day_offset`, so a revisit at the same clock minute
///    exactly a day later loses its row at ingest and is then correctly,
///    but vacuously, excluded here. Pre-existing, and vanishingly rare.)
///    Two DIFFERENT stations, by contrast, genuinely can share a booked
///    minute -- the ordering comparison still resolves it (neither ties
///    the other under `>`), it just is not backed by the same uniqueness
///    guarantee.
///
///    The ordering test is not the only place `day_offset` is read: the
///    time bounds, the `ORDER BY` and the keyset cursor are all in
///    train-day order too (2026-10-22).
///
/// 2. ADMITTING the true terminus closes the gap this filter shipped with
///    and its design note flagged ("a `stops_at` value naming a schedule's
///    true TERMINATING calling point never matches"). That gap contradicts
///    the filter's own stated purpose -- "does this train call at Reading,
///    regardless of whether Reading is where the schedule actually ends"
///    -- and, more sharply, it makes the loop case above unanswerable: the
///    Kingston Loop's second Waterloo call IS its terminus, so without
///    this branch item 1's `EXISTS` finds nothing. The terminus needs no
///    ordering test of its own: it is downstream of every departure-
///    bearing row by construction. This branch is a widening for ordinary
///    searches too (`stops_at` naming any schedule's true destination now
///    matches it), which is deliberate.
///
/// Deliberately single-valued: an earlier version of this filter accepted
/// zero or more stations and matched ALL-of-N (relational division via
/// `COUNT(DISTINCT origin_crs)`); that was scoped back down to exactly one
/// station. See
/// docs/superpowers/specs/2026-09-09-stops-at-search-filter-design.md.
///
/// **`stop_arrival_from`/`stop_arrival_to`: a SEPARATE inclusive bound pair
/// on the arrival at the calling point `stops_at` named** -- NOT on
/// `main`'s own `scheduled`/`origin_crs` (`station_crs` and the
/// arrival-bound calling point are frequently two different rows of the
/// same schedule). It mirrors `stops_at`'s own two branches above, same
/// unconditional ordering rule and all, so that these bounds are asked
/// about the very calling point `stops_at` matched on:
///
/// * against `calling_point_arrival` on the correlated `EXISTS` branch,
///   for a genuine intermediate call. Not `destination_arrival`: that
///   column is the schedule's TRUE destination's arrival, a different,
///   schedule-level value that need not have anything to do with which
///   calling point `stops_at` named (see `calling_point_arrival`'s own
///   column comment); and
/// * against `destination_arrival` when -- and only when -- `stops_at` is
///   matching via the terminus branch, where it is not a schedule-level
///   stand-in but literally the arrival at the named calling point.
///
/// A NULL arrival never satisfies a bound, on either branch. Both columns
/// are genuinely nullable in real published data (`destination_arrival`'s
/// own migration says as much), so setting an arrival bound drops
/// schedules whose named calling point has no booked arrival at all --
/// pre-existing behavior on the `calling_point_arrival` branch, and the
/// terminus branch matches it deliberately rather than inventing a
/// "NULL passes" rule for one branch only.
///
/// Both are compared in train-day minutes on the public basis, like the
/// departure bounds: the public arrival, else the working one, dated from
/// the call's own departure (an intermediate call) or the stored
/// `destination_arrival_day_offset` (the terminus). Until 2026-10-22 they
/// were wall-clock bounds on the working `TIME`, so a bound could not
/// reach an arrival after midnight.
///
/// The route layer (not this function) rejects either bound being set
/// without `stops_at` also being set -- this function applies whatever it
/// is given, filter-shaped, with no cross-field validation of its own,
/// matching how it already treats every other Option argument here.
///
/// `Ok(None)` means no CIF publish has landed for `service_date` at all
/// (maps to a 404). `Ok(Some(page))` with an empty `page.departures` means
/// the day IS published and the filters matched nothing (a 200 with an
/// empty `results` array). Reuses
/// `schedule_destination_departures_published_for` unchanged -- that probe
/// was already day-scoped, not destination-scoped, so it needs no change
/// for the new leading column.
///
/// **With `stops_at` set, every row also carries the arrival at the call
/// `stops_at` matched on** (2026-10-08): `stops_at_arrival` (public,
/// `"HH:MM:SS"`; the arrival bounds compare it, or the WTT one where it is
/// missing) and `stops_at_working_arrival` (WTT), each with a `*_day_offset` counted from
/// `service_date`; a time and its offset are `null` together when the call
/// has no such time stored. The call is the EARLIEST one the filter
/// accepts -- see `calling_point_search_sql`. Without `stops_at` the keys
/// are absent.
pub async fn search_schedule_calling_point_departures(
    pool: &PgPool,
    search: &CallingPointSearch<'_>,
) -> Result<Option<CallingPointDeparturePage>> {
    search_schedule_calling_point_departures_in(pool, &StationGroups::default(), search).await
}

/// [`search_schedule_calling_point_departures`] where a platform group's
/// public CRS (`station_crs_groups`; `STP` over `SPL` and `SPX`) stands for
/// every member (DS-638). Each CRS the search names expands by `groups`
/// (`expand`: a group's public CRS to every member, public first; a member
/// or a CRS in no group to itself):
///
/// * `station_crs` reads every member's calls, each over the same index
///   range and SQL as a single station, one member at a time; the members'
///   rows merge in train-day order (with the two dates' streams) and a
///   page is cut from the merge, so the keyset cursor needs no new field.
///   A call read at two members with one `(day offset, working time, uid)`
///   key is one row, the first member's. Every row carries `station_crs`,
///   the member it was read at.
/// * `true_origin_crs`, `terminates_at` and `stops_at` match any member
///   (`= ANY(...)`): a filter over the train's own columns or a
///   correlated `EXISTS`, never the ordered scan, so the plan is the
///   single station's.
///
/// With no groups (`StationGroups::default()`) this is the exact-code
/// search it was.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    reason = "limit is a validated page size, far below usize::MAX and i64::MAX; long but linear; splitting it would scatter its shared state across helpers"
)]
pub async fn search_schedule_calling_point_departures_in(
    pool: &PgPool,
    groups: &StationGroups,
    search: &CallingPointSearch<'_>,
) -> Result<Option<CallingPointDeparturePage>> {
    let CallingPointSearch {
        station_crs,
        service_date,
        depart_from,
        depart_to,
        true_origin_crs,
        terminates_at,
        stops_at,
        arrive_from,
        arrive_to,
        operators,
        stop_filter,
        across_midnight,
        after,
        limit,
    } = *search;
    let fetch = limit.saturating_add(1);
    let members = groups.expand(station_crs);
    // The CRS codes each station filter matches.
    let expanded = |crs: Option<&str>| crs.map(|crs| groups.expand(crs));
    let true_origins = expanded(true_origin_crs);
    let terminuses = expanded(terminates_at);
    let stops = expanded(stops_at);

    // One stream of rows per service date and member searched, each in its
    // own train-day order, merged below.
    let previous_date = service_date.pred_opt().filter(|_| across_midnight);
    let mut rows: Vec<(bool, CallingPointRow)> = Vec::new();
    let mut streams: Vec<(bool, &String)> = Vec::new();
    for previous in [false, true] {
        for member in &members {
            streams.push((previous, member));
        }
    }
    for (previous, member) in streams {
        let date = match (previous, previous_date) {
            (false, _) => service_date,
            (true, Some(previous_date)) => previous_date,
            (true, None) => continue,
        };
        // The previous date's clock runs a day ahead of the searched
        // date's: its train-day minute 1440 + m is the searched date's m.
        let shift = if previous { 1440 } else { 0 };
        let stream = search_one_service_date(
            pool,
            &DateSearch {
                station_crs: member,
                service_date: date,
                true_origin_crs: true_origins.as_deref(),
                terminates_at: terminuses.as_deref(),
                stops_at: stops.as_deref(),
                operators,
                stop_filter,
                depart_from: depart_from + shift,
                depart_to: depart_to.map(|to| to + shift),
                arrive_from: arrive_from.map(|from| from + shift),
                arrive_to: arrive_to.map(|to| to + shift),
                keyset: after.map(|cursor| stream_keyset(cursor, previous)),
                // The previous date contributes only its rows after its
                // midnight: a working departure before it is never after
                // the searched date's midnight, since a public time is
                // never later than its working one (measured 2026-10-22).
                same_day_band: !previous,
                fetch,
            },
        )
        .await?;
        rows.extend(stream.into_iter().map(|row| (previous, row)));
    }

    // Merged in train-day order on the searched date's clock: a previous-
    // date row's day offset counts one day less, and at the same working
    // time the previous date's train comes first. Each stream is already
    // in this order (`stream_keyset` relies on it).
    rows.sort_by(|(a_previous, a), (b_previous, b)| {
        merge_key(*a_previous, a)
            .cmp(&merge_key(*b_previous, b))
            .then_with(|| a.train_uid.cmp(&b.train_uid))
    });
    // A call read at two members of a group with one key is one row: the
    // cursor is that key, so a second would be lost at a page boundary.
    rows.dedup_by(|(b_previous, b), (a_previous, a)| {
        a_previous == b_previous
            && a.day_offset == b.day_offset
            && a.scheduled == b.scheduled
            && a.train_uid == b.train_uid
    });
    rows.truncate(usize::try_from(fetch).unwrap_or(usize::MAX));

    if rows.is_empty() {
        if !schedule_destination_departures_published_for(pool, service_date).await? {
            return Ok(None);
        }
        return Ok(Some(CallingPointDeparturePage {
            departures: Vec::new(),
            next_cursor: None,
        }));
    }

    let has_more = rows.len() as i64 > limit;
    let page_rows = if has_more {
        &rows[..limit as usize]
    } else {
        &rows[..]
    };

    let next_cursor = if has_more {
        page_rows
            .last()
            .map(|(previous, row)| CallingPointDepartureCursor {
                day_offset: row.day_offset,
                scheduled: row.scheduled,
                train_uid: row.train_uid.clone(),
                previous_service_date: *previous,
            })
    } else {
        None
    };

    let hms = |t: chrono::NaiveTime| t.format("%H:%M:%S").to_string();
    let departures = page_rows
        .iter()
        .map(|(previous, row)| {
            let mut json = serde_json::json!({
                "uid": row.train_uid,
                // The row's own service date: the searched one, or the day
                // before for an `across_midnight` row. Every day offset on
                // the row counts from it.
                "service_date": if *previous {
                    previous_date.unwrap_or(service_date)
                } else {
                    service_date
                },
                "day_offset": row.day_offset,
                "station_crs": row.station_crs,
                "destination_crs": row.destination_crs,
                "true_origin_crs": row.true_origin_crs,
                "scheduled": hms(row.scheduled),
                "destination_arrival": row.destination_arrival.map(hms),
                "destination_arrival_day_offset": row.destination_arrival_day_offset,
                "operator_atoc": row.operator_atoc,
                "headcode": row.headcode,
                "public_departure": row.public_departure.map(hms),
                "public_destination_arrival": row.public_destination_arrival.map(hms),
            });
            if stops_at.is_some() {
                // An intermediate call. Its stored `day_offset` is its
                // DEPARTURE's, so its arrival is dated from that, and the
                // public arrival from the working one.
                let (working, public) = if let (Some(stop_scheduled), Some(stop_day_offset)) =
                    (row.stop_scheduled, row.stop_day_offset)
                {
                    let working = row.stop_arrival.map(|t| {
                        (
                            t,
                            nearest_day_offset(stop_scheduled, i64::from(stop_day_offset), t),
                        )
                    });
                    let reference = working.unwrap_or((stop_scheduled, i64::from(stop_day_offset)));
                    let public = row
                        .stop_public_arrival
                        .map(|t| (t, nearest_day_offset(reference.0, reference.1, t)));
                    (working, public)
                } else {
                    // Otherwise the row matched on the true terminus.
                    let offset = i64::from(row.destination_arrival_day_offset);
                    let working = row.destination_arrival.map(|t| (t, offset));
                    let public = row.public_destination_arrival.map(|t| match working {
                        Some((reference, _)) => (t, nearest_day_offset(reference, offset, t)),
                        None => (t, offset),
                    });
                    (working, public)
                };
                if let Some(object) = json.as_object_mut() {
                    object.insert(
                        "stops_at_arrival".to_string(),
                        serde_json::json!(public.map(|(t, _)| hms(t))),
                    );
                    object.insert(
                        "stops_at_arrival_day_offset".to_string(),
                        serde_json::json!(public.map(|(_, d)| d)),
                    );
                    object.insert(
                        "stops_at_working_arrival".to_string(),
                        serde_json::json!(working.map(|(t, _)| hms(t))),
                    );
                    object.insert(
                        "stops_at_working_arrival_day_offset".to_string(),
                        serde_json::json!(working.map(|(_, d)| d)),
                    );
                }
            }
            json
        })
        .collect();

    Ok(Some(CallingPointDeparturePage {
        departures,
        next_cursor,
    }))
}

/// The day offset of clock time `time`, given that it lies within twelve
/// hours of `reference` (which falls on day `reference_offset`). Dates an
/// arrival from its own call's departure (a dwell never nears twelve hours)
/// and a public time from its working one (they differ by minutes). A time
/// more than twelve clock hours "after" its reference is really before the
/// previous midnight (a 23:58 arrival for a 00:02 departure); one more than
/// twelve hours "before" it is really after the next midnight (a 23:59H
/// working arrival rounded to a 00:00 public one). Never negative.
fn nearest_day_offset(
    reference: chrono::NaiveTime,
    reference_offset: i64,
    time: chrono::NaiveTime,
) -> i64 {
    const HALF_DAY_SECONDS: i64 = 12 * 60 * 60;
    let delta = (time - reference).num_seconds();
    if delta > HALF_DAY_SECONDS {
        (reference_offset - 1).max(0)
    } else if delta < -HALF_DAY_SECONDS {
        reference_offset + 1
    } else {
        reference_offset
    }
}

/// The time-window candidate search behind journey-leg matching (`GET
/// /Journeys/{journeyId}/legs/{legId}/candidates`,
/// `crates/api/src/routes/journeys.rs`) --
/// docs/superpowers/specs/2026-09-22-journey-tracking-design.md §2.1.
///
/// A deliberate SIBLING of `search_schedule_calling_point_departures`
/// above, not an extension of it, even though the design doc names
/// extending that function as one option. Two reasons:
///
/// 1. **Required-vs-optional shape, not a behavioral difference in
///    ordering.** A journey leg's "depart X, arrive Y" is meaningless
///    unless Y is reached strictly AFTER departing X (§0.5's own named
///    gap) -- so this function's `EXISTS` branches enforce that ordering
///    UNCONDITIONALLY, for every origin/destination pair, with BOTH
///    `origin_crs` and `destination_crs` required parameters.
///    **Correction (Signal Box Audit, Low finding):** this doc comment
///    used to claim `search_schedule_calling_point_departures` above
///    still only enforced that ordering for the SAME-station case and
///    deliberately not for two different stations -- true when this
///    function was first written, but stale even at the time this
///    comment shipped: that function's own doc comment (point 1,
///    directly above) documents the 2026-09-22 widening that made it
///    enforce the identical unconditional "later in the journey, by
///    `(day_offset, scheduled)`" ordering for its own OPTIONAL `stops_at`
///    parameter, same-station or not. The genuine, still-true reason
///    this stays a sibling rather than folding into that function is the
///    required-vs-optional shape: a journey leg always names both ends
///    (`origin_crs`/`destination_crs` both mandatory here), while
///    `search_schedule_calling_point_departures` backs the general-purpose
///    `/trains` search page, where `stops_at` is one optional filter among
///    several on a single-station-anchored search, not a second mandatory
///    endpoint. Forcing that shape to also carry a mandatory second
///    endpoint would be a real, separate API-shape change to an
///    already-shipped public endpoint, not something to fold in silently
///    here.
/// 2. **Merge safety.** At the time this function was introduced, other
///    in-flight, unmerged branches independently modified
///    `search_schedule_calling_point_departures`'s own `stops_at`/
///    ordering logic (see this plan's own staleness note) -- since landed
///    as the 2026-09-22 widening point 1 references above. A sibling
///    function with zero line overlap could not collide with that
///    in-flight work.
///
/// Consequently this duplicates ~25 lines of row-to-JSON mapping logic
/// from `search_schedule_calling_point_departures` rather than factoring
/// out a shared helper -- deliberately, for the same merge-safety reason.
/// Worth doing once the in-flight `stops_at` work above has landed and
/// this function's own shape has proven stable; not attempted here.
///
/// No `true_origin_crs`/`stops_at` params, unlike the function above: a
/// journey leg always names both ends explicitly (`origin_crs`,
/// `destination_crs`, both required), so there is no "optional filter"
/// shape to carry over. `depart_after`/`depart_before` bound
/// `main.scheduled` (the departure at `origin_crs`, both now genuinely
/// optional, unlike `search_schedule_calling_point_departures`'s
/// mandatory `depart_from` -- that function's caller always supplies a
/// concrete floor, either an explicit `from` or a `now`-forward default;
/// a journey-leg window search has no such default to fall back on).
/// `arrive_after`/`arrive_before` bound the arrival at `destination_crs`,
/// mirroring `stop_arrival_from`/`stop_arrival_to`'s own two-branch shape
/// above (the `EXISTS` branch for an intermediate call, `main.destination_crs
/// = $5` for the true-terminus case) -- same NULL-never-satisfies-a-bound
/// contract.
///
/// `Ok(None)` means no CIF publish has landed for `service_date` at all
/// (maps to a 404, mirroring the function above). `Ok(Some(page))` with an
/// empty `page.departures` means the day IS published and the window
/// matched nothing.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is an independent input; the route uses the struct form, `search_journey_leg_candidates_filtered`"
)]
pub async fn search_journey_leg_candidates(
    pool: &PgPool,
    origin_crs: &str,
    destination_crs: &str,
    service_date: chrono::NaiveDate,
    depart_after: Option<chrono::NaiveTime>,
    depart_before: Option<chrono::NaiveTime>,
    arrive_after: Option<chrono::NaiveTime>,
    arrive_before: Option<chrono::NaiveTime>,
    // Optional ATOC-code allowlist, same "comma-split, empty means no
    // filter" shape `search_incidents`'s own `operators` param establishes
    // (`routes::incidents::search_incidents`) -- an "any of" filter. `None`
    // correctly means "no filter": the bound SQL parameter is NULL and the
    // `$8::text[] IS NULL OR ...` predicate short-circuits to true for
    // every row. `Some(vec![])` does NOT also mean "no filter", though --
    // an empty-but-present list still binds an empty array, and
    // `operator_atoc = ANY('{}')` is false for every row, so it would
    // filter out everything. The route
    // (`routes::journeys::get_leg_candidates`) can never actually produce
    // `Some(vec![])` (its own comma-split collapses an empty result back
    // to `None`).
    operators: Option<Vec<String>>,
    after: Option<&CallingPointDepartureCursor>,
    limit: i64,
) -> Result<Option<CallingPointDeparturePage>> {
    search_journey_leg_candidates_filtered(
        pool,
        &LegCandidateSearch {
            origin_crs,
            destination_crs,
            service_date,
            depart_after,
            depart_before,
            arrive_after,
            arrive_before,
            operators: operators.as_deref(),
            starts_at: None,
            terminates_at: None,
            stop_filter: None,
            after,
            newest_first: false,
            limit,
        },
    )
    .await
}

/// One window search for [`search_journey_leg_candidates_filtered`]: the
/// leg's stations, date and four optional bounds, and its filters
/// (DS-215; `routes::trains::leg_filters`).
#[derive(Clone, Copy)]
pub struct LegCandidateSearch<'a> {
    pub origin_crs: &'a str,
    pub destination_crs: &'a str,
    pub service_date: chrono::NaiveDate,
    pub depart_after: Option<chrono::NaiveTime>,
    pub depart_before: Option<chrono::NaiveTime>,
    pub arrive_after: Option<chrono::NaiveTime>,
    pub arrive_before: Option<chrono::NaiveTime>,
    /// An ATOC-code allowlist: see [`search_journey_leg_candidates`]'s
    /// `operators`.
    pub operators: Option<&'a [String]>,
    /// Only trains whose true origin is this station.
    pub starts_at: Option<&'a str>,
    /// Only trains whose true terminus is this station.
    pub terminates_at: Option<&'a str>,
    /// The stop filters, over the part of the train ridden between the
    /// leg's two stations (and before its origin for the `previously_*`
    /// ones), as `/public/trains/search` applies them with `stops_at`.
    pub stop_filter: Option<&'a crate::data::stop_filters::SearchStopFilter>,
    pub after: Option<&'a CallingPointDepartureCursor>,
    /// Read the rows latest departure first (the keyset `after` then runs
    /// backwards, to earlier departures). The returned page is still in
    /// departure order, and its cursor is never set: this is how the
    /// trains just before a window are read (`earlier_leg_candidates`).
    pub newest_first: bool,
    pub limit: i64,
}

/// One [`search_journey_leg_candidates_filtered`] row.
#[derive(sqlx::FromRow)]
struct LegCandidateRow {
    train_uid: String,
    destination_crs: String,
    true_origin_crs: Option<String>,
    scheduled: chrono::NaiveTime,
    destination_arrival: Option<chrono::NaiveTime>,
    destination_arrival_day_offset: i16,
    operator_atoc: Option<String>,
    leg_destination_arrival: Option<chrono::NaiveTime>,
    leg_destination_arrival_day_offset: Option<i16>,
    public_departure: Option<chrono::NaiveTime>,
    public_destination_arrival: Option<chrono::NaiveTime>,
    leg_public_destination_arrival: Option<chrono::NaiveTime>,
    headcode: Option<String>,
    day_offset: i16,
    stop_scheduled: Option<chrono::NaiveTime>,
    stop_day_offset: Option<i16>,
}

/// [`search_journey_leg_candidates`] with a leg's filters (DS-215). With
/// stop filters the rows are read in batches, each continuing after the
/// last row read, until a page's worth pass them (or the window runs
/// out), as `/public/trains/search` reads them; the cursor is the page's
/// last row, so the next page carries on after it.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    reason = "limit is a validated page size, far below usize::MAX and i64::MAX; long but linear: the reads, then the row mapping"
)]
pub async fn search_journey_leg_candidates_filtered(
    pool: &PgPool,
    search: &LegCandidateSearch<'_>,
) -> Result<Option<CallingPointDeparturePage>> {
    let limit = search.limit;
    let fetch = limit.saturating_add(1);
    let mut rows: Vec<LegCandidateRow> = Vec::new();
    let mut position: Option<(i16, chrono::NaiveTime, String)> = search.after.map(|cursor| {
        (
            cursor.day_offset,
            cursor.scheduled,
            cursor.train_uid.clone(),
        )
    });
    loop {
        let wanted = fetch - rows.len() as i64;
        if wanted <= 0 {
            break;
        }
        let batch = if search.stop_filter.is_some() {
            (wanted * 2).clamp(STOP_FILTER_MIN_BATCH, STOP_FILTER_MAX_BATCH)
        } else {
            wanted
        };
        let band: Vec<LegCandidateRow> = sqlx::query_as(LEG_CANDIDATES_SQL)
            .bind(search.service_date)
            .bind(search.origin_crs)
            .bind(search.depart_after)
            .bind(search.depart_before)
            .bind(search.destination_crs)
            .bind(search.arrive_after)
            .bind(search.arrive_before)
            .bind(search.operators)
            .bind(position.as_ref().map(|(_, scheduled, _)| *scheduled))
            .bind(position.as_ref().map(|(_, _, uid)| uid.as_str()))
            .bind(batch)
            .bind(search.starts_at)
            .bind(search.terminates_at)
            .bind(search.newest_first)
            .bind(position.as_ref().map_or(0_i16, |(offset, _, _)| *offset))
            .fetch_all(pool)
            .await?;
        let Some(filter) = search.stop_filter else {
            rows.extend(band);
            break;
        };
        let exhausted = (band.len() as i64) < batch;
        position = band
            .last()
            .map(|row| (row.day_offset, row.scheduled, row.train_uid.clone()));
        let mut uids: Vec<String> = band.iter().map(|row| row.train_uid.clone()).collect();
        uids.sort_unstable();
        uids.dedup();
        let calls =
            crate::data::stop_filters::fetch_calls(pool, search.service_date, &uids).await?;
        rows.extend(band.into_iter().filter(|row| {
            let stop = row.stop_scheduled.zip(row.stop_day_offset);
            calls
                .get(&row.train_uid)
                .is_some_and(|calls| filter.accepts(calls, row.scheduled, row.day_offset, stop))
        }));
        if exhausted {
            break;
        }
    }

    if rows.is_empty() {
        if !schedule_destination_departures_published_for(pool, search.service_date).await? {
            return Ok(None);
        }
        return Ok(Some(CallingPointDeparturePage {
            departures: Vec::new(),
            next_cursor: None,
        }));
    }

    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    if search.newest_first {
        // Read latest first so the cut keeps the trains nearest the
        // window; served in departure order like every other page.
        rows.reverse();
    }

    let next_cursor = if has_more && !search.newest_first {
        rows.last().map(|row| CallingPointDepartureCursor {
            day_offset: row.day_offset,
            scheduled: row.scheduled,
            train_uid: row.train_uid.clone(),
            previous_service_date: false,
        })
    } else {
        None
    };

    let time = |t: Option<chrono::NaiveTime>| t.map(|t| t.format("%H:%M:%S").to_string());
    let departures = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "uid": row.train_uid,
                "destination_crs": row.destination_crs,
                "true_origin_crs": row.true_origin_crs,
                "scheduled": row.scheduled.format("%H:%M:%S").to_string(),
                "destination_arrival": time(row.destination_arrival),
                "destination_arrival_day_offset": row.destination_arrival_day_offset,
                "operator_atoc": row.operator_atoc,
                // Two EXTRA keys this sibling emits and
                // `search_schedule_calling_point_departures` does not:
                // the arrival at the LEG's own destination. Carried on
                // the same opaque row `Value` the shared
                // `render::calling_point_departure_json` already
                // consumes, so `/public/trains/search` (which has no
                // leg, and no destination to scope to) is untouched --
                // the journeys route picks these two off the row
                // itself. `null` is a real, expected value: a
                // candidate whose schedule has no arrival or departure
                // recorded at the leg's destination renders no arrival
                // rather than a guessed one.
                "leg_destination_arrival": time(row.leg_destination_arrival),
                "leg_destination_arrival_day_offset": row.leg_destination_arrival_day_offset,
                // Public (GBTT) times, as `/public/trains/search` rows
                // carry them, plus the one at the leg's destination.
                "public_departure": time(row.public_departure),
                "public_destination_arrival": time(row.public_destination_arrival),
                "leg_public_destination_arrival": time(row.leg_public_destination_arrival),
                "headcode": row.headcode,
                // The departure's working day offset from the service date
                // (1 after its midnight): the train day's order and the
                // "after midnight" note read it.
                "day_offset": row.day_offset,
            })
        })
        .collect();

    Ok(Some(CallingPointDeparturePage {
        departures,
        next_cursor,
    }))
}

/// [`search_journey_leg_candidates_filtered`]'s query. `$1` date, `$2`
/// origin, `$3`/`$4` departure bounds, `$5` destination, `$6`/`$7`
/// arrival bounds, `$8` operators, `$9`/`$10` keyset, `$11` limit, `$12`
/// starts at, `$13` terminates at, `$14` latest departure first, `$15` the
/// keyset's day offset. Rows run in train-day order, `(day_offset,
/// scheduled, train_uid)`, as `/public/trains/search` does: a departure
/// after the service date's midnight (`day_offset >= 1`) comes after every
/// departure on its own day, and a time bound is a bound on the day itself
/// (`departAfter` is passed by any later day, `departBefore` ends the day
/// at that time).
const LEG_CANDIDATES_SQL: &str = r"
            SELECT main.train_uid, main.destination_crs, main.true_origin_crs, main.scheduled, main.destination_arrival, main.destination_arrival_day_offset, main.operator_atoc,
                   -- The arrival at the LEG's own destination, which is
                   -- what the traveller is actually choosing between --
                   -- NOT `destination_arrival`, the arrival at the
                   -- schedule's TERMINUS, which for a York->Newcastle leg
                   -- on a London->Edinburgh service names a station the
                   -- traveller never reaches. It is the leg's call there
                   -- (`own`): the first after boarding where passengers
                   -- can get off, the one its arrival is later judged at
                   -- (`data::leg_visit`), even when the train ends at that
                   -- station too. Only a leg with no such call ends at the
                   -- terminus, which has no departure row of its own, so
                   -- its values are on `main`.
                   -- `own.arrival` falls back to the departure because
                   -- `calling_point_arrival` is NULL by design for a
                   -- schedule's own true origin and for rows published
                   -- before that column existed: the booked DEPARTURE at
                   -- that calling point is an honest, real scheduled time
                   -- for that station rather than a fabricated one, and
                   -- it is the same departure-or-arrival precedence
                   -- `JourneyTimeline` already displays per stop. NULL
                   -- stays NULL when neither is known -- the caller
                   -- renders nothing rather than guessing.
                   CASE WHEN own.scheduled IS NULL THEN main.destination_arrival
                        ELSE own.arrival
                   END AS leg_destination_arrival,
                   -- A stop's `day_offset` is its departure's. An arrival
                   -- later on the clock than that departure was the day
                   -- before: a train that waits there over midnight.
                   CASE WHEN own.scheduled IS NULL THEN main.destination_arrival_day_offset
                        WHEN own.arrival > own.scheduled THEN GREATEST(own.day_offset - 1, 0)::int2
                        ELSE own.day_offset
                   END AS leg_destination_arrival_day_offset,
                   -- The public (GBTT) times the traveller is shown: the
                   -- departure at the leg's origin, the terminus arrival,
                   -- and the arrival at the leg's own destination (NULL
                   -- when the call has no public arrival, e.g. a row
                   -- published before the column).
                   main.public_departure, main.public_destination_arrival,
                   CASE WHEN own.scheduled IS NULL THEN main.public_destination_arrival
                        ELSE own.public_calling_point_arrival
                   END AS leg_public_destination_arrival,
                   -- The CIF Train Identity, as `/public/trains/search`
                   -- rows carry it (`identity`).
                   main.headcode,
                   -- For the stop filters (DS-215): the train's day
                   -- offset at the leg's origin, and its departure from
                   -- the leg's destination call (NULL at the terminus),
                   -- with that departure's own day.
                   main.day_offset,
                   own.scheduled AS stop_scheduled,
                   own.day_offset AS stop_day_offset
            FROM schedule_destination_departures main
            LEFT JOIN LATERAL (
                SELECT stop.day_offset, stop.scheduled,
                       COALESCE(stop.calling_point_arrival, stop.scheduled) AS arrival,
                       stop.public_calling_point_arrival
                FROM schedule_destination_departures stop
                WHERE stop.service_date = $1
                  AND stop.train_uid = main.train_uid
                  AND stop.origin_crs = $5
                  -- The leg may END at a set-down-only call (published
                  -- since 20261001170000), never at a pick-up-only one.
                  AND stop.can_alight IS NOT FALSE
                  -- Unconditional, unlike
                  -- search_schedule_calling_point_departures'
                  -- same-station-only ordering check -- a journey leg's
                  -- destination must be reached AFTER its origin
                  -- regardless of which two stations they are. See this
                  -- function's own doc comment.
                  AND (stop.day_offset, stop.scheduled) > (main.day_offset, main.scheduled)
                ORDER BY stop.day_offset, stop.scheduled
                LIMIT 1
            ) own ON TRUE
            WHERE main.service_date = $1
              AND main.origin_crs = $2
              -- Boarding at a set-down-only call is never offered.
              AND main.can_board IS NOT FALSE
              AND ($3::time IS NULL OR main.day_offset >= 1 OR main.scheduled >= $3)
              AND ($4::time IS NULL OR (main.day_offset = 0 AND main.scheduled <= $4))
              AND (own.scheduled IS NOT NULL OR main.destination_crs = $5)
              -- The arrival bounds are on the leg's own call too, on
              -- the same arrival the row shows.
              AND ($6::time IS NULL
                   OR CASE WHEN own.scheduled IS NULL THEN main.destination_arrival
                           ELSE own.arrival END >= $6)
              AND ($7::time IS NULL
                   OR CASE WHEN own.scheduled IS NULL THEN main.destination_arrival
                           ELSE own.arrival END <= $7)
              AND ($8::text[] IS NULL OR main.operator_atoc = ANY($8))
              -- The leg's Starts at and Terminates at (DS-215): the
              -- train's true origin and terminus, exactly.
              AND ($12::text IS NULL OR main.true_origin_crs = $12)
              AND ($13::text IS NULL OR main.destination_crs = $13)
              AND ($9::time IS NULL
                   OR (NOT $14::bool
                       AND (main.day_offset, main.scheduled, main.train_uid) > ($15::int2, $9, $10))
                   OR ($14::bool
                       AND (main.day_offset, main.scheduled, main.train_uid) < ($15::int2, $9, $10)))
            ORDER BY (CASE WHEN $14::bool THEN main.day_offset END) DESC NULLS LAST,
                     (CASE WHEN $14::bool THEN main.scheduled END) DESC NULLS LAST,
                     main.day_offset, main.scheduled, main.train_uid
            LIMIT $11
            ";

const FULL_COVERAGE_LINE_STATS_COLUMNS: &str = "line_id, service_date, availability, total, delayed, cancelled, skipped, avg_delay_minutes, partial, cancelled_explicit, cancelled_presumed, pending, unobserved, stats_version";

#[expect(
    clippy::cast_sign_loss,
    reason = "database counts are non-negative and far below u32::MAX"
)]
fn full_coverage_line_stats_row(
    row: &sqlx::postgres::PgRow,
) -> Result<common::FullCoverageLineStatsRow> {
    use sqlx::Row;
    let stats_version: i16 = row.try_get("stats_version")?;
    Ok(common::FullCoverageLineStatsRow {
        line_id: row.try_get("line_id")?,
        service_date: row.try_get("service_date")?,
        availability: row.try_get("availability")?,
        stats: common::SampleStats {
            total: row.try_get::<i32, _>("total")? as usize,
            delayed: row.try_get::<i32, _>("delayed")? as usize,
            cancelled: row.try_get::<i32, _>("cancelled")? as usize,
            skipped: row.try_get::<i32, _>("skipped")? as usize,
            avg_delay_minutes: row.try_get("avg_delay_minutes")?,
        },
        partial: row.try_get("partial")?,
        breakdown: (stats_version >= 2)
            .then(|| -> Result<common::FullCoverageWindowCounts> {
                let int =
                    |name: &str| -> Result<u32> { Ok(row.try_get::<i32, _>(name)?.max(0) as u32) };
                let total = int("total")?;
                let delayed = int("delayed")?;
                let cancelled_explicit = int("cancelled_explicit")?;
                let cancelled_presumed = int("cancelled_presumed")?;
                Ok(common::FullCoverageWindowCounts {
                    total,
                    on_time: total
                        .saturating_sub(delayed + cancelled_explicit + cancelled_presumed),
                    delayed,
                    cancelled_explicit,
                    cancelled_presumed,
                    skipped: int("skipped")?,
                    pending: int("pending")?,
                    unobserved: int("unobserved")?,
                    avg_delay_minutes: row.try_get("avg_delay_minutes")?,
                    // Only the windows store it (it annotates a sparse
                    // window's reason); the closed day has no use for it.
                    cancelled_in_advance: 0,
                })
            })
            .transpose()?,
        stats_version: Some(stats_version as u16),
    })
}

/// One line's `full_coverage_line_stats` row for `service_date`, or -- with
/// `service_date: None` -- its most recent one (the day
/// `full-coverage-consumer` is currently writing, or the last it wrote).
/// `None` if there is no such row.
///
/// Added for `data::full_coverage_comparison`'s own "live snapshot" section
/// (this crate had no full-row reader for this table at all before that --
/// every other caller either upserts it or only needs the freshness
/// timestamp). Takes the date since 2026-09-27: the table keeps one row per
/// line per day, so "the line's row" is no longer unique.
pub async fn get_full_coverage_line_stats(
    pool: &PgPool,
    line_id: &str,
    service_date: Option<chrono::NaiveDate>,
) -> Result<Option<common::FullCoverageLineStatsRow>> {
    let row = sqlx::query(&format!(
        "SELECT {FULL_COVERAGE_LINE_STATS_COLUMNS} FROM full_coverage_line_stats
         WHERE line_id = $1 AND ($2::date IS NULL OR service_date = $2)
         ORDER BY service_date DESC LIMIT 1"
    ))
    .bind(line_id)
    .bind(service_date)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(full_coverage_line_stats_row).transpose()
}

/// Every `full_coverage_line_stats` row for `line_id` with a `service_date`
/// in `[from, to]`, oldest first -- the per-day history the table has kept
/// since 2026-09-27.
pub async fn full_coverage_line_stats_for_range(
    pool: &PgPool,
    line_id: &str,
    from: chrono::NaiveDate,
    to: chrono::NaiveDate,
) -> Result<Vec<common::FullCoverageLineStatsRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {FULL_COVERAGE_LINE_STATS_COLUMNS} FROM full_coverage_line_stats
         WHERE line_id = $1 AND service_date BETWEEN $2 AND $3
         ORDER BY service_date"
    ))
    .bind(line_id)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    rows.iter().map(full_coverage_line_stats_row).collect()
}

/// The latest `StationSample` polled for a single station, or `None` if
/// `station_samples` has no row for that CRS yet. `station_samples` is
/// wholesale-replaced per poll (one row per station, no history -- see
/// `upsert_station_samples`), so "latest" here just means "the current
/// row", not a query over a time range. Backs `crates/api/src/data/eta_blend.rs`'s
/// read-time Darwin/TRUST correlation (`routes/train.rs`'s
/// `blend_darwin_eta`), which needs one station's current departure board
/// to look up against a tracked train's pin/next-calling-point.
///
/// Input normalised with [`normalize_code`] and compared as `bpchar` (the
/// column is `CHAR(3)`; a `text` parameter would cast the column instead and
/// defeat `station_samples_pkey`). This is the exact odd-one-out this doc
/// comment used to warn about -- every sibling CRS lookup in this file
/// (`list_stanox_crs_for_crs`, `list_fixed_links_from_crs`,
/// `station_names_for_crs_batch`) case-folds before comparing, but this
/// one used to compare with a raw `=`. That silently broke two real
/// callers: `routes::departures::get_station_departures`, which binds
/// `crs` straight off the URL path with no normalization, would 404 for
/// a lowercase path segment even though the uppercase form resolved; and
/// `station_skip::leg_skip_status_from_samples` (the "origin-skip detection" this
/// backs -- §5.2 of the journey-tracking design), which would silently
/// treat a leg as "no sample, not skipped" instead of actually checking,
/// for any `journey_legs.origin_crs`/`destination_crs` that wasn't stored
/// upper-case.
pub async fn latest_station_sample(pool: &PgPool, crs: &str) -> Result<Option<StationSample>> {
    use sqlx::Row;
    let row = sqlx::query(
        "SELECT crs, polled_at, departures FROM station_samples WHERE crs = $1::bpchar",
    )
    .bind(normalize_code(crs))
    .fetch_optional(pool)
    .await?;

    row.map(|row| {
        let departures_json: serde_json::Value = row.try_get("departures")?;
        // `truncated_to` is not selected: production has no such column until
        // the next migrate pin, and the live board reads it with the failure
        // state through `station_gaps::board_gaps`, tolerantly.
        Ok(StationSample {
            truncated_to: None,
            crs: row.try_get("crs")?,
            polled_at: row.try_get("polled_at")?,
            departures: serde_json::from_value(departures_json)?,
        })
    })
    .transpose()
}

/// [`latest_station_sample`]'s batched sibling: the current
/// `station_samples` row for every CRS in `crs_codes` that has one, keyed
/// by the [`normalize_code`]d CRS (the same key normalization as
/// [`station_names_for_crs_batch`]). A CRS with no row is simply absent
/// from the map. One query regardless of how many calling points a train
/// has -- backs `routes::journeys`' per-leg Darwin ETA blend and skip
/// flags. (Journey stops use [`station_samples_for_crs_or_tiplocs`].)
pub async fn latest_station_samples_for_crs_batch(
    pool: &PgPool,
    crs_codes: &[String],
) -> Result<HashMap<String, StationSample>> {
    use sqlx::Row;
    if crs_codes.is_empty() {
        return Ok(HashMap::new());
    }
    let upper: Vec<String> = crs_codes.iter().map(|c| normalize_code(c)).collect();
    let rows = sqlx::query(
        "SELECT TRIM(crs) AS key, crs, polled_at, departures FROM station_samples \
         WHERE crs = ANY($1::bpchar[])",
    )
    .bind(&upper)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            let departures_json: serde_json::Value = row.try_get("departures")?;
            Ok((
                row.try_get("key")?,
                StationSample {
                    truncated_to: None,
                    crs: row.try_get("crs")?,
                    polled_at: row.try_get("polled_at")?,
                    departures: serde_json::from_value(departures_json)?,
                },
            ))
        })
        .collect()
}

/// Every `station_full_coverage_samples` row for one CRS, one per
/// operator that has resolved this cycle. Full-coverage analog of
/// `latest_station_sample`, one level finer -- design doc Decision 2.
/// Empty `Vec` for every station today: no producer writes this table yet.
///
/// Normalised input compared as `bpchar`, matching `latest_station_sample`'s own fix
/// directly above (same table family, same `routes::station_stats`
/// caller passing an un-normalized path segment) -- kept consistent
/// rather than letting this sibling drift back into the same raw-`=` bug.
///
/// `resolved_at` is the derived age (ingest architecture plan 3a.9,
/// `ds_store::samples::STATION_FULL_COVERAGE_RESOLVED_AT_SQL`): no older
/// than the feed's observed time, since the ingest-writer may skip a row
/// whose stats are unchanged.
pub async fn latest_station_full_coverage_samples(
    pool: &PgPool,
    crs: &str,
) -> Result<Vec<StationFullCoverageSample>> {
    use sqlx::Row;
    let rows = sqlx::query(&format!(
        "SELECT crs, operator, {} AS resolved_at, stats FROM station_full_coverage_samples \
         WHERE crs = $1::bpchar",
        ds_store::samples::STATION_FULL_COVERAGE_RESOLVED_AT_SQL
    ))
    .bind(normalize_code(crs))
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            let stats_json: serde_json::Value = row.try_get("stats")?;
            Ok(StationFullCoverageSample {
                crs: row.try_get("crs")?,
                operator: row.try_get("operator")?,
                resolved_at: row.try_get("resolved_at")?,
                stats: serde_json::from_value(stats_json)?,
            })
        })
        .collect()
}

/// One row from `line_status`, deserialized into the shape `render.rs`
/// consumes.
pub struct LineStatusRow {
    pub id: String,
    pub name: String,
    pub mode_name: String,
    pub operators: Vec<String>,
    pub statuses: Vec<common::LineStatus>,
    pub computed_at: chrono::DateTime<chrono::Utc>,
    /// `line_status.upcoming` (2026-10-06): future disruption notes beside
    /// the statuses, soonest first. Empty for a `TfL` row.
    pub upcoming: Vec<common::UpcomingDisruption>,
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "callers hand over values they no longer need"
)]
fn row_to_report(row: sqlx::postgres::PgRow) -> Result<LineStatusRow> {
    use sqlx::Row;
    let statuses_json: serde_json::Value = row.try_get("statuses")?;
    let upcoming_json: serde_json::Value = row.try_get("upcoming")?;
    let id: String = row.try_get("line_id")?;
    // A note, not the status: a shape this build cannot read is logged and
    // dropped rather than failing the whole line-status response.
    let upcoming = serde_json::from_value(upcoming_json).unwrap_or_else(|err| {
        tracing::warn!(error = %err, line_id = %id, "unreadable line_status.upcoming; omitting it");
        Vec::new()
    });
    Ok(LineStatusRow {
        id,
        name: row.try_get("name")?,
        mode_name: row.try_get("mode_name")?,
        operators: row.try_get("operators")?,
        statuses: serde_json::from_value(statuses_json)?,
        computed_at: row.try_get("computed_at")?,
        upcoming,
    })
}

/// Every line whose `mode_name` is in `modes`. Plural because `TfL`'s
/// `/Line/Mode/{modes}/Status` takes a comma-separated list and this API
/// mimics its URL scheme — and because the frontend's list pages want
/// National Rail and the five `TfL` modes in one round trip.
///
/// Never a transit row (transit spec §10.5): those are served by
/// `/public/transit` only. A transit `mode_name` is its network, which
/// `SUPPORTED_MODES` never lists; the filter keeps that true if one ever
/// shared a name with a mode.
pub async fn line_status_for_modes(pool: &PgPool, modes: &[String]) -> Result<Vec<LineStatusRow>> {
    let rows = sqlx::query(
        "SELECT line_id, name, mode_name, operators, statuses, computed_at, upcoming \
         FROM line_status WHERE mode_name = ANY($1) AND source <> 'transit'",
    )
    .bind(modes)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(row_to_report).collect()
}

/// Which of `candidates` are transit lines (`<network>:<line>`) of the
/// `networks` this api serves: a line of the network's active timetable, or
/// one with a `source = 'transit'` status row (transit spec §12.2). The
/// pinned-lines read keeps exactly these.
pub async fn transit_line_ids(
    pool: &PgPool,
    candidates: &[String],
    networks: &[String],
) -> Result<Vec<String>> {
    let candidates: Vec<&str> = candidates
        .iter()
        .filter(|id| {
            common::transit::QualifiedLineId::parse(id)
                .is_ok_and(|q| networks.iter().any(|n| n.trim() == q.network().as_str()))
        })
        .map(String::as_str)
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_scalar(
        "SELECT l.network || ':' || l.line_id FROM transit_lines l \
           JOIN transit_networks n \
             ON n.network = l.network AND n.active_feed_version = l.feed_version \
          WHERE l.network || ':' || l.line_id = ANY($1) \
         UNION \
         SELECT line_id FROM line_status WHERE source = 'transit' AND line_id = ANY($1)",
    )
    .bind(&candidates)
    .fetch_all(pool)
    .await?)
}

/// The rows of `ids`, National Rail, `TfL` and custom lines only: a transit
/// row (`source = 'transit'`, `<network>:<line>`) is served by
/// `/public/transit` alone, never by the `TfL`-shaped `/Line/{ids}/Status`
/// or the operator pages (transit spec §10.5).
pub async fn line_status_for_ids(pool: &PgPool, ids: &[String]) -> Result<Vec<LineStatusRow>> {
    let rows = sqlx::query(
        "SELECT line_id, name, mode_name, operators, statuses, computed_at, upcoming \
         FROM line_status WHERE line_id = ANY($1) AND source <> 'transit'",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(row_to_report).collect()
}

pub async fn line_status_history_for_range(
    pool: &PgPool,
    line_id: &str,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<(chrono::DateTime<chrono::Utc>, Vec<common::LineStatus>)>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT statuses, computed_at FROM line_status_history \
         WHERE line_id = $1 AND computed_at BETWEEN $2 AND $3 ORDER BY computed_at",
    )
    .bind(line_id)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            let statuses_json: serde_json::Value = row.try_get("statuses")?;
            let computed_at: chrono::DateTime<chrono::Utc> = row.try_get("computed_at")?;
            Ok((computed_at, serde_json::from_value(statuses_json)?))
        })
        .collect()
}

pub struct DailyStatsRow {
    pub day: chrono::NaiveDate,
    pub sample_cycles: i64,
    pub total: i64,
    pub delayed: i64,
    pub cancelled: i64,
    pub skipped: i64,
    pub running_count: i64,
    pub delay_minutes_sum: f64,
}

/// Reads the `line_status_daily_stats` rollup for one line over
/// `[from, to]` (inclusive both ends, matching the DATE column's own
/// semantics -- unlike the sibling `line_status_history_for_range`'s
/// timestamp `BETWEEN`, there is no time-of-day component to reason
/// about). Returns an empty vec for an unknown `line_id` -- no error, no
/// special-casing -- matching `line_status_history_for_range`'s existing
/// behavior for the same case (see
/// docs/superpowers/specs/2026-08-31-line-history-graphics-design.md,
/// Error handling).
pub async fn daily_stats_for_range(
    pool: &PgPool,
    line_id: &str,
    from: chrono::NaiveDate,
    to: chrono::NaiveDate,
) -> Result<Vec<DailyStatsRow>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT day, sample_cycles, total, delayed, cancelled, skipped, running_count, delay_minutes_sum
         FROM line_status_daily_stats
         WHERE line_id = $1 AND day BETWEEN $2 AND $3
         ORDER BY day",
    )
    .bind(line_id)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok(DailyStatsRow {
                day: row.try_get("day")?,
                sample_cycles: row.try_get("sample_cycles")?,
                total: row.try_get("total")?,
                delayed: row.try_get("delayed")?,
                cancelled: row.try_get("cancelled")?,
                skipped: row.try_get("skipped")?,
                running_count: row.try_get("running_count")?,
                delay_minutes_sum: row.try_get("delay_minutes_sum")?,
            })
        })
        .collect()
}

/// Cross-line sibling of `daily_stats_for_range` -- sums the same
/// `line_status_daily_stats` rows across every id in `line_ids` instead of
/// reading one line. Used for an operator's or the whole network's Trends
/// rollup (docs/superpowers/plans/2026-09-22-operator-overview-phase4-historical-views-plan.md).
///
/// Every column here is ALREADY a running sum-per-line-per-day (see that
/// table's own migration comment) -- summing a sum across several lines
/// for the same day is exactly as lossless as summing a sum across
/// several poll cycles for one line, which `sub_daily_stats_for_range`
/// already relies on (that function's own doc comment: "summing sums is
/// lossless per [Decision 2's] Correction 4"). Rates are still derived at
/// READ time from the summed numerator/denominator columns, never
/// pre-averaged across lines.
///
/// An empty `line_ids` slice is valid and returns an empty vec (Postgres'
/// `= ANY('{}')` is always false, never an error) -- the caller (an
/// unknown operator code, or a network with zero catalogue lines) needs
/// no special-case branch for this.
///
/// **`sample_cycles` is the one exception to "every column here is a plain
/// sum"**: it is normalized to the AVERAGE per contributing line
/// (`SUM(sample_cycles) / COUNT(*)`, `COUNT(*)` here counting the number of
/// per-line rows -- i.e. lines with a row -- that fed this day) rather than
/// summed outright. `SPARSE_FLOOR` in the frontend's `toChartPoints` is
/// calibrated against one line's poll-cycle count; a raw cross-line sum
/// would scale with however many lines are in `line_ids` (~125 at network
/// scope) and make the sparse-data gap check effectively never fire. See
/// Finding 1 of the Phase 4 final-review pass for the full reasoning.
pub async fn daily_stats_for_range_multi(
    pool: &PgPool,
    line_ids: &[String],
    from: chrono::NaiveDate,
    to: chrono::NaiveDate,
) -> Result<Vec<DailyStatsRow>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT day,
                (SUM(sample_cycles) / GREATEST(COUNT(*), 1))::bigint AS sample_cycles,
                SUM(total)::bigint AS total,
                SUM(delayed)::bigint AS delayed,
                SUM(cancelled)::bigint AS cancelled,
                SUM(skipped)::bigint AS skipped,
                SUM(running_count)::bigint AS running_count,
                SUM(delay_minutes_sum)::double precision AS delay_minutes_sum
         FROM line_status_daily_stats
         WHERE line_id = ANY($1) AND day BETWEEN $2 AND $3
         GROUP BY day
         ORDER BY day",
    )
    .bind(line_ids)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok(DailyStatsRow {
                day: row.try_get("day")?,
                sample_cycles: row.try_get("sample_cycles")?,
                total: row.try_get("total")?,
                delayed: row.try_get("delayed")?,
                cancelled: row.try_get("cancelled")?,
                skipped: row.try_get("skipped")?,
                running_count: row.try_get("running_count")?,
                delay_minutes_sum: row.try_get("delay_minutes_sum")?,
            })
        })
        .collect()
}

pub struct HalfHourlyStatsRow {
    pub half_hour_start: chrono::DateTime<chrono::Utc>,
    pub sample_cycles: i64,
    pub total: i64,
    pub delayed: i64,
    pub cancelled: i64,
    pub skipped: i64,
    pub running_count: i64,
    pub delay_minutes_sum: f64,
}

/// Half-hourly-granularity sibling of `daily_stats_for_range` -- same
/// shape, same "empty vec for an unknown `line_id`, no error" behavior, same
/// read-time rate derivation posture (never stored pre-divided). `from`/
/// `to` are real instants (`DateTime<Utc>`), not calendar dates -- a
/// 30-minute bucket has no calendar-day analog to round-trip through,
/// unlike the daily route (Decision 6 of
/// docs/superpowers/specs/2026-09-02-trend-chart-granularity-design.md,
/// written when this was still an hourly bucket -- the reasoning is
/// unchanged at 30 minutes). Originally `hourly_stats_for_range` reading
/// `line_status_hourly_stats`; renamed alongside that table when the
/// bucket size was halved -- see git history for the hourly-era version.
pub async fn half_hourly_stats_for_range(
    pool: &PgPool,
    line_id: &str,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<HalfHourlyStatsRow>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT half_hour_start, sample_cycles, total, delayed, cancelled, skipped, running_count, delay_minutes_sum
         FROM line_status_half_hourly_stats
         WHERE line_id = $1 AND half_hour_start BETWEEN $2 AND $3
         ORDER BY half_hour_start",
    )
    .bind(line_id)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok(HalfHourlyStatsRow {
                half_hour_start: row.try_get("half_hour_start")?,
                sample_cycles: row.try_get("sample_cycles")?,
                total: row.try_get("total")?,
                delayed: row.try_get("delayed")?,
                cancelled: row.try_get("cancelled")?,
                skipped: row.try_get("skipped")?,
                running_count: row.try_get("running_count")?,
                delay_minutes_sum: row.try_get("delay_minutes_sum")?,
            })
        })
        .collect()
}

/// Cross-line sibling of `half_hourly_stats_for_range` -- same relationship
/// `daily_stats_for_range_multi` has to `daily_stats_for_range`, including
/// the same `sample_cycles` normalization: `SUM(sample_cycles) / COUNT(*)`
/// (average per contributing line for this bucket, `COUNT(*)` counting the
/// per-line rows that fed it), not a raw sum -- see
/// `daily_stats_for_range_multi`'s doc comment for why.
pub async fn half_hourly_stats_for_range_multi(
    pool: &PgPool,
    line_ids: &[String],
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<HalfHourlyStatsRow>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT half_hour_start,
                (SUM(sample_cycles) / GREATEST(COUNT(*), 1))::bigint AS sample_cycles,
                SUM(total)::bigint AS total,
                SUM(delayed)::bigint AS delayed,
                SUM(cancelled)::bigint AS cancelled,
                SUM(skipped)::bigint AS skipped,
                SUM(running_count)::bigint AS running_count,
                SUM(delay_minutes_sum)::double precision AS delay_minutes_sum
         FROM line_status_half_hourly_stats
         WHERE line_id = ANY($1) AND half_hour_start BETWEEN $2 AND $3
         GROUP BY half_hour_start
         ORDER BY half_hour_start",
    )
    .bind(line_ids)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok(HalfHourlyStatsRow {
                half_hour_start: row.try_get("half_hour_start")?,
                sample_cycles: row.try_get("sample_cycles")?,
                total: row.try_get("total")?,
                delayed: row.try_get("delayed")?,
                cancelled: row.try_get("cancelled")?,
                skipped: row.try_get("skipped")?,
                running_count: row.try_get("running_count")?,
                delay_minutes_sum: row.try_get("delay_minutes_sum")?,
            })
        })
        .collect()
}

/// Sub-daily sibling of `half_hourly_stats_for_range`, for the two
/// intermediate granularities (Decision 1 of
/// docs/superpowers/specs/2026-09-05-configurable-trend-granularity-design.md):
/// 1-hour and 6-hour buckets, derived at READ time by grouping
/// `line_status_half_hourly_stats` rows via `date_bin` -- no new table, no
/// new aggregator write path (Decision 2; every column here is a SUM, and
/// summing sums is lossless per that decision's Correction 4).
///
/// `bucket_minutes` is NEVER taken from raw request input: it is a plain
/// bound parameter, always one of exactly two caller-supplied literals (60
/// or 360) from this crate's two thin route handlers
/// (`routes::line_status::get_line_hourly_stats`/`get_line_six_hourly_stats`)
/// -- never string-interpolated into the query text, so there is no
/// SQL-injection surface despite selecting the bucket width dynamically.
///
/// The `date_bin` origin (`2000-01-01T00:00:00Z`, a UTC midnight) is
/// arbitrary but load-bearing: `utc_half_hour_start`
/// (`crates/aggregator/src/queries.rs`) only ever produces `:00`/`:30` UTC
/// timestamps, and any UTC midnight divides evenly into 30-minute, 1-hour,
/// AND 6-hour buckets alike, so this origin aligns every bucket boundary
/// to whole hours regardless of which `bucket_minutes` value is requested
/// -- no origin-dependent edge case to get wrong. `date_bin` requires
/// `PostgreSQL` 14+; this deployment runs Postgres 16
/// (`docker-compose.yml`'s `postgres:16` image), confirmed, not assumed.
///
/// Returns the same `HalfHourlyStatsRow` shape `half_hourly_stats_for_range`
/// does (Decision 2's own sketch: "reuses the existing row shape
/// verbatim") -- its `half_hour_start` field here is the START OF
/// WHATEVER BUCKET WIDTH WAS REQUESTED, not literally a half hour.
/// Callers must not re-expose this field name to JSON unchanged for this
/// function's results -- see `routes::line_status::sub_daily_stats_to_json`,
/// which renames it to `bucketStart` for exactly this reason.
pub async fn sub_daily_stats_for_range(
    pool: &PgPool,
    line_id: &str,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
    bucket_minutes: i64,
) -> Result<Vec<HalfHourlyStatsRow>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT
            date_bin($4 * INTERVAL '1 minute', half_hour_start, TIMESTAMPTZ '2000-01-01T00:00:00Z') AS half_hour_start,
            SUM(sample_cycles)::bigint AS sample_cycles,
            SUM(total)::bigint AS total,
            SUM(delayed)::bigint AS delayed,
            SUM(cancelled)::bigint AS cancelled,
            SUM(skipped)::bigint AS skipped,
            SUM(running_count)::bigint AS running_count,
            SUM(delay_minutes_sum)::double precision AS delay_minutes_sum
         FROM line_status_half_hourly_stats
         WHERE line_id = $1 AND half_hour_start BETWEEN $2 AND $3
         GROUP BY 1
         ORDER BY 1",
    )
    .bind(line_id)
    .bind(from)
    .bind(to)
    .bind(bucket_minutes)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok(HalfHourlyStatsRow {
                half_hour_start: row.try_get("half_hour_start")?,
                sample_cycles: row.try_get("sample_cycles")?,
                total: row.try_get("total")?,
                delayed: row.try_get("delayed")?,
                cancelled: row.try_get("cancelled")?,
                skipped: row.try_get("skipped")?,
                running_count: row.try_get("running_count")?,
                delay_minutes_sum: row.try_get("delay_minutes_sum")?,
            })
        })
        .collect()
}

/// Cross-line sibling of `sub_daily_stats_for_range` -- same `date_bin`
/// re-bucketing (1-hour or 6-hour, selected by `bucket_minutes`, always a
/// literal `60`/`360` from this crate's own route handlers, never raw
/// request input -- see that function's own doc comment for the full
/// injection-safety/origin-alignment reasoning, unchanged here), but
/// summed across every id in `line_ids` in the SAME `GROUP BY` pass rather
/// than as a separate step -- there is no correctness difference between
/// "sum across lines, then re-bucket" and "re-bucket, then sum across
/// lines" for a plain SUM aggregate, so the single combined query is
/// preferred for one round trip instead of two.
///
/// **`sample_cycles` is normalized here too, but by a different
/// denominator than its two siblings above**: `SUM(sample_cycles) /
/// COUNT(DISTINCT line_id)`, not `/ COUNT(*)`. This query's `GROUP BY` can
/// combine BOTH several half-hourly sub-buckets from one line AND several
/// lines into a single output row, so `COUNT(*)` here would count
/// half-hour rows, not lines, and would under-count the true per-line
/// average whenever a bucket legitimately aggregates several half-hours of
/// real coverage from one line. Dividing by the number of distinct lines
/// keeps the same "average coverage per contributing line" meaning
/// `daily_stats_for_range_multi`'s doc comment describes, without
/// double-penalizing wider sub-daily buckets.
pub async fn sub_daily_stats_for_range_multi(
    pool: &PgPool,
    line_ids: &[String],
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
    bucket_minutes: i64,
) -> Result<Vec<HalfHourlyStatsRow>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT
            date_bin($4 * INTERVAL '1 minute', half_hour_start, TIMESTAMPTZ '2000-01-01T00:00:00Z') AS half_hour_start,
            (SUM(sample_cycles) / GREATEST(COUNT(DISTINCT line_id), 1))::bigint AS sample_cycles,
            SUM(total)::bigint AS total,
            SUM(delayed)::bigint AS delayed,
            SUM(cancelled)::bigint AS cancelled,
            SUM(skipped)::bigint AS skipped,
            SUM(running_count)::bigint AS running_count,
            SUM(delay_minutes_sum)::double precision AS delay_minutes_sum
         FROM line_status_half_hourly_stats
         WHERE line_id = ANY($1) AND half_hour_start BETWEEN $2 AND $3
         GROUP BY 1
         ORDER BY 1",
    )
    .bind(line_ids)
    .bind(from)
    .bind(to)
    .bind(bucket_minutes)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok(HalfHourlyStatsRow {
                half_hour_start: row.try_get("half_hour_start")?,
                sample_cycles: row.try_get("sample_cycles")?,
                total: row.try_get("total")?,
                delayed: row.try_get("delayed")?,
                cancelled: row.try_get("cancelled")?,
                skipped: row.try_get("skipped")?,
                running_count: row.try_get("running_count")?,
                delay_minutes_sum: row.try_get("delay_minutes_sum")?,
            })
        })
        .collect()
}

// --- Decision 4 scaffolding: line_status_{daily,half_hourly}_coverage_stats reads ---

pub struct DailyCoverageStatsRow {
    pub day: chrono::NaiveDate,
    pub resolved_windows: i64,
    pub total: i64,
    pub delayed: i64,
    pub cancelled: i64,
    pub skipped: i64,
    pub running_count: i64,
    pub delay_minutes_sum: f64,
}

/// Full-coverage sibling of `daily_stats_for_range` -- identical shape and
/// "empty vec for an unknown `line_id`, no error" contract, reading
/// `line_status_daily_coverage_stats` instead (`resolved_windows` in place
/// of `sample_cycles`). See
/// docs/superpowers/specs/2026-09-03-full-coverage-metrics-transition-design.md
/// Decision 4.
pub async fn daily_coverage_stats_for_range(
    pool: &PgPool,
    line_id: &str,
    from: chrono::NaiveDate,
    to: chrono::NaiveDate,
) -> Result<Vec<DailyCoverageStatsRow>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT day, resolved_windows, total, delayed, cancelled, skipped, running_count, delay_minutes_sum
         FROM line_status_daily_coverage_stats
         WHERE line_id = $1 AND day BETWEEN $2 AND $3
         ORDER BY day",
    )
    .bind(line_id)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok(DailyCoverageStatsRow {
                day: row.try_get("day")?,
                resolved_windows: row.try_get("resolved_windows")?,
                total: row.try_get("total")?,
                delayed: row.try_get("delayed")?,
                cancelled: row.try_get("cancelled")?,
                skipped: row.try_get("skipped")?,
                running_count: row.try_get("running_count")?,
                delay_minutes_sum: row.try_get("delay_minutes_sum")?,
            })
        })
        .collect()
}

pub struct HalfHourlyCoverageStatsRow {
    pub half_hour_start: chrono::DateTime<chrono::Utc>,
    pub resolved_windows: i64,
    pub total: i64,
    pub delayed: i64,
    pub cancelled: i64,
    pub skipped: i64,
    pub running_count: i64,
    pub delay_minutes_sum: f64,
}

/// Half-hourly-granularity sibling of `daily_coverage_stats_for_range` --
/// same relationship `half_hourly_stats_for_range` already has to
/// `daily_stats_for_range`.
pub async fn half_hourly_coverage_stats_for_range(
    pool: &PgPool,
    line_id: &str,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<HalfHourlyCoverageStatsRow>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT half_hour_start, resolved_windows, total, delayed, cancelled, skipped, running_count, delay_minutes_sum
         FROM line_status_half_hourly_coverage_stats
         WHERE line_id = $1 AND half_hour_start BETWEEN $2 AND $3
         ORDER BY half_hour_start",
    )
    .bind(line_id)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok(HalfHourlyCoverageStatsRow {
                half_hour_start: row.try_get("half_hour_start")?,
                resolved_windows: row.try_get("resolved_windows")?,
                total: row.try_get("total")?,
                delayed: row.try_get("delayed")?,
                cancelled: row.try_get("cancelled")?,
                skipped: row.try_get("skipped")?,
                running_count: row.try_get("running_count")?,
                delay_minutes_sum: row.try_get("delay_minutes_sum")?,
            })
        })
        .collect()
}

/// One row from `incidents`, by primary key. `validity_periods` is kept as
/// raw `serde_json::Value` here (not deserialized into
/// `Vec<common::ValidityPeriod>`) because the route layer needs to
/// re-render each period as camelCase JSON by hand anyway (see
/// `routes/incidents.rs`'s `to_incident_detail_json` and this plan's
/// Global Constraints) -- deserializing into the Rust struct and then
/// re-serializing through `serde_json::json!()` field-by-field would just
/// add a round trip with no benefit.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct IncidentRow {
    pub incident_id: String,
    pub summary: String,
    pub description: String,
    pub operators: Vec<String>,
    pub affected_stations: Vec<String>,
    pub priority: i32,
    pub validity_periods: serde_json::Value,
    pub is_planned: bool,
    pub is_cleared: bool,
    pub first_seen_at: chrono::DateTime<chrono::Utc>,
    pub fetched_at: chrono::DateTime<chrono::Utc>,
    /// When the Knowledgebase feed last listed an incident it has since
    /// stopped listing without clearing it ("Ended (no longer listed)"),
    /// see `data::incident_removal`. `None` while it is still listed.
    pub source_removed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The stored cause, raw: see `incident_cause::served`.
    pub extracted_category: Option<String>,
}

/// `incident_id` is this table's primary key (see `upsert_incidents`'s own
/// `INSERT ... ON CONFLICT (incident_id)`), so this is a direct index
/// lookup -- no new index needed. Deliberately does not filter on
/// `is_cleared`: a cleared incident is still a real, fully valid detail
/// page (Decision 2 of the design spec).
///
/// `fetched_at` is the display time, `ds_store::incidents::FETCHED_AT_SQL`
/// (plan 2c.4): the row's own while the row heartbeat runs.
pub async fn incident_by_id(pool: &PgPool, incident_id: &str) -> Result<Option<IncidentRow>> {
    let sql = format!(
        "SELECT incident_id, summary, description, operators, affected_stations, priority, \
                validity_periods, is_planned, is_cleared, first_seen_at, \
                {fetched_at} AS fetched_at, source_removed_at, extracted_category \
         FROM incidents WHERE incident_id = $1",
        fetched_at = ds_store::incidents::FETCHED_AT_SQL,
    );
    let row = sqlx::query_as::<_, IncidentRow>(&sql)
        .bind(incident_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// One append-only snapshot from `incident_history`, per the same
/// raw-JSONB rationale as `IncidentRow` above.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct IncidentHistoryRow {
    pub summary: String,
    pub description: String,
    pub operators: Vec<String>,
    pub affected_stations: Vec<String>,
    pub priority: i32,
    pub validity_periods: serde_json::Value,
    pub is_planned: bool,
    pub is_cleared: bool,
    pub recorded_at: chrono::DateTime<chrono::Utc>,
}

/// Newest-first, matching the `incident_history_id_time` index
/// (`(incident_id, recorded_at DESC)`, created in the initial migration)
/// exactly -- no new index needed.
pub async fn incident_history_for_id(
    pool: &PgPool,
    incident_id: &str,
) -> Result<Vec<IncidentHistoryRow>> {
    let rows = sqlx::query_as::<_, IncidentHistoryRow>(
        "SELECT summary, description, operators, affected_stations, priority, validity_periods, \
                is_planned, is_cleared, recorded_at \
         FROM incident_history WHERE incident_id = $1 ORDER BY recorded_at DESC",
    )
    .bind(incident_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct IncidentLineRefRow {
    pub line_id: String,
    pub name: String,
}

/// Which lines currently carry a status whose `disruption.source` equals
/// `source` exactly (the full `knowledgebase-incident-{id}` string, not
/// the bare id -- that's the literal value stored in the JSONB, see
/// Decision 3 of the design spec). `jsonb_array_elements` unnests
/// `line_status.statuses` (one row per line, one array element per
/// simultaneous status) so each element's `disruption.source` can be
/// compared with a plain path expression. Deliberately NOT JSONB
/// containment (`s @> '{"disruption": {"source": "..."}}'`): Postgres
/// array/object containment requires a full structural match of every
/// key in the compared object, and a real stored status object also
/// carries `severity`/`reason`/`validity`/`dataQuality`, so `@>` would
/// silently match nothing -- see the design spec's Correction 2. Also NOT
/// `line_status.source` (a same-named, unrelated top-level column:
/// `'aggregator' | 'tfl'`, which *service* wrote the row -- added by
/// `20260822120000_line_status_source.sql`). No new index: this table is
/// tens of rows total, matching this repo's own stated rationale for
/// leaving `line_status.source` itself unindexed.
///
/// PRIVACY: this returns EVERY matching `line_status` row, private
/// custom-line rows included -- it is deliberately an ungated read, like
/// every other query in this module. Any caller that renders these rows to
/// an HTTP client MUST first put them through
/// [`crate::data::custom_lines::retain_readable_custom_rows`]; shipping
/// this result straight to a response is exactly the disclosure described
/// in
/// docs/superpowers/specs/2026-09-16-custom-lines-in-incident-archive-filter-research.md
/// §5c.
pub async fn lines_currently_reporting_incident(
    pool: &PgPool,
    source: &str,
) -> Result<Vec<IncidentLineRefRow>> {
    let rows = sqlx::query_as::<_, IncidentLineRefRow>(
        "SELECT DISTINCT line_status.line_id, line_status.name \
         FROM line_status, jsonb_array_elements(statuses) AS s \
         WHERE s -> 'disruption' ->> 'source' = $1 \
         ORDER BY line_status.name",
    )
    .bind(source)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Deliberately lighter than `IncidentRow` -- no `description`, no
/// `validity_periods`. See
/// docs/superpowers/specs/2026-09-12-incident-archive-design.md Decision 7:
/// a list row that may render dozens per page has no use for either field,
/// and `description`'s raw HTML would otherwise force every list-rendering
/// call site to sanitize it for nothing.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct IncidentSummaryRow {
    pub incident_id: String,
    pub summary: String,
    pub operators: Vec<String>,
    pub affected_stations: Vec<String>,
    /// Catalogue line ids this incident matched, per `common::matcher`.
    /// Returned alongside the row (not just filtered on) so the archive's
    /// list can show *why* a row came back for a given Line filter.
    ///
    /// The column is nullable ("never computed" -- see the migration) but
    /// this field is not: the query coalesces, since a *reader* has nothing
    /// useful to do with the distinction and every consumer would otherwise
    /// have to unwrap it. Operational checks query the column directly.
    pub affected_lines: Vec<String>,
    pub priority: i32,
    pub is_planned: bool,
    pub is_cleared: bool,
    pub first_seen_at: chrono::DateTime<chrono::Utc>,
    pub fetched_at: chrono::DateTime<chrono::Utc>,
    /// See `IncidentRow::source_removed_at`.
    pub source_removed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Raw, as `IncidentRow::validity_periods`. Not rendered on a list row
    /// (Decision 7 above still holds), only read for the row's state
    /// (`IncidentTiming`, 2026-10-20).
    pub validity_periods: serde_json::Value,
    /// The stored cause, raw: see `incident_cause::served`.
    pub extracted_category: Option<String>,
}

/// An incident's state, as the archive shows and filters on it
/// (2026-10-06, docs/superpowers/specs/2026-10-06-incident-source-removal-design.md;
/// the validity windows since 2026-10-20,
/// docs/superpowers/specs/2026-10-20-incident-validity-state-design.md).
/// Exactly one applies, first match wins:
///
/// 1. `Cleared`: RDM set `ClearedIncident` (`is_cleared`). A reopen clears
///    the flag, and the incident is placed by its windows again.
/// 2. `Ended`: the feed stopped listing it without clearing it
///    (`source_removed_at`), whatever its windows say.
/// 3. Its feed validity windows (`common::incident_validity::ValidityPhase`):
///    `Active` while one covers now (or there are none), `Upcoming` while
///    none does and one starts later, `Ended` once all have finished.
///
/// [`IncidentState::derive`] is the rule; [`incident_state_sql`] is the
/// same rule in SQL for the archive's filter and count, and
/// `incident_search_query_tests` checks the two agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncidentState {
    /// Not cleared, still listed, and a validity window covers now.
    Active,
    /// Not cleared, still listed, and no window has started yet (or now is
    /// between two windows): planned work that isn't in effect yet.
    Upcoming,
    /// RDM set `ClearedIncident` (`is_cleared`).
    Cleared,
    /// Left the feed without RDM clearing it (`source_removed_at` set), or
    /// still listed but every validity window has finished.
    Ended,
}

impl IncidentState {
    /// The wire value, also what `search_incidents` binds.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Upcoming => "upcoming",
            Self::Cleared => "cleared",
            Self::Ended => "ended",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "active" => Some(Self::Active),
            "upcoming" => Some(Self::Upcoming),
            "cleared" => Some(Self::Cleared),
            "ended" => Some(Self::Ended),
            _ => None,
        }
    }

    /// The rule (type docs). `periods` are the feed's validity windows.
    pub fn derive(
        is_cleared: bool,
        source_removed_at: Option<chrono::DateTime<chrono::Utc>>,
        periods: &[common::ValidityPeriod],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        use common::incident_validity::ValidityPhase;
        if is_cleared {
            return Self::Cleared;
        }
        if source_removed_at.is_some() {
            return Self::Ended;
        }
        match ValidityPhase::of(periods, now) {
            ValidityPhase::Active => Self::Active,
            ValidityPhase::Upcoming => Self::Upcoming,
            ValidityPhase::Ended => Self::Ended,
        }
    }
}

/// An incident's state with the times that explain it, as the api serves
/// them (`state`, `startsAt`, `validityEndedAt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncidentTiming {
    pub state: IncidentState,
    /// When the next validity window starts, for an `Upcoming` incident.
    pub starts_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the last validity window finished, for an incident whose every
    /// window has (`Ended`, or `Cleared` after its windows ran out).
    pub validity_ended_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Parses a stored `validity_periods` JSONB. A malformed value reads as
/// no windows (and so `Active`, as `incident_state_sql` reads a non-array),
/// with a warning, rather than failing the request.
pub fn parse_validity_periods(raw: &serde_json::Value) -> Vec<common::ValidityPeriod> {
    match serde_json::from_value(raw.clone()) {
        Ok(periods) => periods,
        Err(err) => {
            tracing::warn!(error = ?err, "failed to deserialize validity_periods JSONB, reading it as empty");
            Vec::new()
        }
    }
}

impl IncidentTiming {
    pub fn derive(
        is_cleared: bool,
        source_removed_at: Option<chrono::DateTime<chrono::Utc>>,
        periods: &[common::ValidityPeriod],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let state = IncidentState::derive(is_cleared, source_removed_at, periods, now);
        Self {
            state,
            starts_at: (state == IncidentState::Upcoming)
                .then(|| common::incident_validity::next_start(periods, now))
                .flatten(),
            validity_ended_at: common::incident_validity::ended_at(periods, now),
        }
    }
}

/// [`IncidentState::derive`] as a SQL expression over an `incidents` row,
/// evaluated at the `timestamptz` parameter `now_param` (e.g. `"$10"`),
/// yielding [`IncidentState::as_str`]. `validity_periods` holds
/// `common::ValidityPeriod`s as serde writes them: `from_date`, `to_date`
/// (JSON `null` when open-ended) and `is_now`. The `WHEN`s run in order, so
/// the array functions only ever see an array.
pub fn incident_state_sql(now_param: &str) -> String {
    format!(
        r"(CASE
            WHEN is_cleared THEN 'cleared'
            WHEN source_removed_at IS NOT NULL THEN 'ended'
            WHEN jsonb_typeof(validity_periods) IS DISTINCT FROM 'array' THEN 'active'
            WHEN jsonb_array_length(validity_periods) = 0 THEN 'active'
            WHEN EXISTS (SELECT 1 FROM jsonb_array_elements(validity_periods) AS vp
                         WHERE (vp ->> 'from_date')::timestamptz <= {now_param}
                           AND (vp ->> 'to_date' IS NULL
                                OR (vp ->> 'to_date')::timestamptz > {now_param}))
              THEN 'active'
            WHEN EXISTS (SELECT 1 FROM jsonb_array_elements(validity_periods) AS vp
                         WHERE (vp ->> 'from_date')::timestamptz > {now_param})
              THEN 'upcoming'
            ELSE 'ended'
          END)"
    )
}

/// Keyset cursor for `search_incidents`, matching
/// `CallingPointDepartureCursor`'s own shape and rationale exactly (see
/// that struct's doc comment) but over `(first_seen_at DESC, incident_id
/// DESC)` instead of `(scheduled, train_uid)`. `routes::incidents` encodes
/// this onto the wire and parses it back; nothing outside that module
/// should construct one from user input directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncidentSearchCursor {
    pub first_seen_at: chrono::DateTime<chrono::Utc>,
    pub incident_id: String,
}

/// One page of incident-archive search results. `next_cursor` is `Some`
/// only when there is genuinely at least one more row (the query fetches
/// `limit + 1` to know that) -- same convention as
/// `CallingPointDeparturePage`.
#[derive(Debug, Clone)]
pub struct IncidentSearchPage {
    pub results: Vec<IncidentSummaryRow>,
    pub next_cursor: Option<IncidentSearchCursor>,
    /// How many incidents match the filters in all, across every page.
    /// Counted for the first page only (`after` is `None`): a later page
    /// belongs to a search whose total the caller already has, and
    /// recounting it on every "Load more" would cost a second scan per
    /// page for nothing.
    pub total: Option<i64>,
    /// With a cause filter, how many incidents match every other filter but
    /// have no known cause, so a caller can say what the filter leaves out.
    /// Counted with `total`; `None` without a cause filter, or when the
    /// filter asks for those too.
    pub without_cause: Option<i64>,
}

/// The document `search_incidents`' free-text filter matches: an incident's
/// summary and its (HTML) description, in the english configuration. Must
/// stay byte for byte the expression of the `incidents_search_document`
/// index (`20261014230000_incidents_search_document_index.sql`), or the
/// planner can't use it; `incident_search_document_matches_its_index`
/// checks that. The regconfig is explicit because the one-argument
/// `to_tsvector` is not immutable and so can't be indexed.
pub const INCIDENT_SEARCH_DOCUMENT_SQL: &str =
    "to_tsvector('english'::regconfig, summary || ' ' || description)";

/// At most this many words of a free-text incident search are used; the
/// rest are ignored. Each word is one more index probe, and no real
/// search needs more.
pub const MAX_INCIDENT_SEARCH_TERMS: usize = 8;

/// Turns a visitor's free text ("signal fail woking") into a `to_tsquery`
/// string where every word is a prefix match and all must match
/// (`signal:* & fail:* & woking:*`), so results narrow as they type and a
/// half-typed word ("Wok") already finds "Woking". `None` when there are
/// no words at all.
///
/// Only letters and digits survive: every other character splits words.
/// That keeps tsquery's own syntax (`&`, `|`, `!`, `:`, `(`, quotes) out of
/// the query entirely, so no input can make `to_tsquery` raise a syntax
/// error. Stop words ("the", "at") are dropped by `to_tsquery` itself; a
/// query of only stop words matches everything (`search_incidents` checks
/// `numnode`), which reads better than nothing while someone types.
pub fn incident_search_tsquery(raw: &str) -> Option<String> {
    let terms: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(MAX_INCIDENT_SEARCH_TERMS)
        .map(|word| format!("{}:*", word.to_lowercase()))
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" & "))
    }
}

/// The incident archive's one read: a keyset-paginated, dynamically
/// filtered scan of `incidents`, ordered newest-`first_seen_at`-first with
/// ties broken by `incident_id` descending -- see
/// docs/superpowers/specs/2026-09-12-incident-archive-design.md Decision 4.
/// Modelled directly on `search_schedule_calling_point_departures`'s
/// "`fetch = limit + 1`, one extra row to detect `has_more`,
/// `($n::type IS NULL OR condition)` per optional filter, keyset tuple
/// comparison in `WHERE`, matching `ORDER BY`" shape.
///
/// **Unlike that function, this one never returns `Ok(None)`.** There is
/// no "has this day been published yet" concept for `incidents` -- an
/// unfiltered request that matches nothing (or a filter combination that
/// matches nothing) is `Ok` with an empty `results` Vec, always a `200`
/// with an empty array at the route layer, never a `404`.
///
/// `line` is a catalogue line id, already validated against the catalogue
/// by `routes::incidents` (this function has no knowledge of line
/// catalogues), or `None` for "no line filter". It is matched against
/// `incidents.affected_lines`, which `upsert_incidents` fills from
/// `common::matcher` -- the same matcher that decides which lines report
/// the incident on the live status pages.
///
/// It used to be a *station* list instead (the line's own CRS codes,
/// overlap-matched against `incidents.affected_stations`). That filter
/// returned zero rows for every line in production, because nothing ever
/// writes `affected_stations`: RDM's Incidents XML carries no CRS field,
/// only free-text `RoutesAffected`. See
/// docs/superpowers/specs/2026-09-16-tfl-incident-archive-design.md 1c.
/// Line ids are also a strictly better filter than station overlap would
/// have been even if the column were populated, since the matcher's
/// `KeywordOnly`/`OperatorOnly` tiers -- which station overlap could never
/// see -- are how most real incidents are attributed to a line.
///
/// `state` is judged at `now` ([`incident_state_sql`]); the caller derives
/// each returned row's state ([`IncidentTiming`]) at the same instant, so a
/// row never comes back from `state=active` labelled anything else.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::too_many_arguments,
    reason = "each argument is an independent input from the single caller; a struct would only wrap them; limit is a validated page size, far below usize::MAX and i64::MAX"
)]
pub async fn search_incidents_at(
    pool: &PgPool,
    operators: Option<Vec<String>>,
    line: Option<String>,
    is_planned: Option<bool>,
    state: Option<IncidentState>,
    priority_min: Option<i32>,
    priority_max: Option<i32>,
    first_seen_from: Option<chrono::DateTime<chrono::Utc>>,
    first_seen_to: Option<chrono::DateTime<chrono::Utc>>,
    text: Option<&str>,
    causes: Option<&[&str]>,
    after: Option<&IncidentSearchCursor>,
    limit: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<IncidentSearchPage> {
    let fetch = limit.saturating_add(1);

    // Shared by the page and the total, so the two can't disagree about
    // what matches. `$9` is `incident_search_tsquery`'s output (letters,
    // digits, `:*` and ` & ` only); `numnode = 0` is a query of nothing but
    // stop words, which filters nothing rather than everything. `$10` is
    // `now`, the instant the state is judged at (`incident_state_sql`); the
    // route derives each row's state at the same instant.
    let state_sql = incident_state_sql("$10");
    let filters = format!(
        r"
              ($1::text[]      IS NULL OR operators && $1)
              AND ($2::text        IS NULL OR affected_lines @> ARRAY[$2::text])
              AND ($3::boolean     IS NULL OR is_planned = $3)
              AND ($4::text        IS NULL OR {state_sql} = $4)
              AND ($5::integer     IS NULL OR priority >= $5)
              AND ($6::integer     IS NULL OR priority <= $6)
              AND ($7::timestamptz IS NULL OR first_seen_at >= $7)
              AND ($8::timestamptz IS NULL OR first_seen_at <= $8)
              AND ($9::text        IS NULL
                   OR numnode(to_tsquery('english'::regconfig, $9)) = 0
                   OR {INCIDENT_SEARCH_DOCUMENT_SQL} @@ to_tsquery('english'::regconfig, $9))
            "
    );

    let cause_sql = super::incident_cause::cause_sql();

    // `fetched_at`: the display time (plan 2c.4), as in `incident_by_id`.
    let sql = format!(
        r"
            SELECT incident_id, summary, operators, affected_stations,
                   COALESCE(affected_lines, '{{}}') AS affected_lines,
                   priority, is_planned, is_cleared, first_seen_at,
                   {fetched_at} AS fetched_at,
                   source_removed_at, validity_periods, extracted_category
            FROM incidents
            WHERE {filters}
              AND ($11::text[] IS NULL OR {cause_sql} = ANY($11))
              AND ($12::timestamptz IS NULL
                   OR (first_seen_at, incident_id) < ($12, $13))
            ORDER BY first_seen_at DESC, incident_id DESC
            LIMIT $14
            ",
        fetched_at = ds_store::incidents::FETCHED_AT_SQL,
    );
    let rows: Vec<IncidentSummaryRow> = sqlx::query_as(&sql)
        .bind(operators.as_deref())
        .bind(line.as_deref())
        .bind(is_planned)
        .bind(state.map(IncidentState::as_str))
        .bind(priority_min)
        .bind(priority_max)
        .bind(first_seen_from)
        .bind(first_seen_to)
        .bind(text)
        .bind(now)
        .bind(causes)
        .bind(after.map(|c| c.first_seen_at))
        .bind(after.map(|c| c.incident_id.as_str()))
        .bind(fetch)
        .fetch_all(pool)
        .await?;

    let (total, without_cause) = if after.is_none() {
        let count_sql = super::incident_cause::count_sql(&filters);
        let (total, without_cause): (i64, i64) = sqlx::query_as(&count_sql)
            .bind(operators.as_deref())
            .bind(line.as_deref())
            .bind(is_planned)
            .bind(state.map(IncidentState::as_str))
            .bind(priority_min)
            .bind(priority_max)
            .bind(first_seen_from)
            .bind(first_seen_to)
            .bind(text)
            .bind(now)
            .bind(causes)
            .fetch_one(pool)
            .await?;
        (
            Some(total),
            causes
                .filter(|causes| !causes.contains(&super::incident_cause::NO_CAUSE))
                .map(|_| without_cause),
        )
    } else {
        (None, None)
    };

    let has_more = rows.len() as i64 > limit;
    let mut page_rows = rows;
    if has_more {
        page_rows.truncate(limit as usize);
    }

    let next_cursor = if has_more {
        page_rows.last().map(|r| IncidentSearchCursor {
            first_seen_at: r.first_seen_at,
            incident_id: r.incident_id.clone(),
        })
    } else {
        None
    };

    Ok(IncidentSearchPage {
        results: page_rows,
        next_cursor,
        total,
        without_cause,
    })
}

/// [`search_incidents_at`] now, for tests that don't care about the instant.
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors search_incidents_at's arguments"
)]
pub async fn search_incidents(
    pool: &PgPool,
    operators: Option<Vec<String>>,
    line: Option<String>,
    is_planned: Option<bool>,
    state: Option<IncidentState>,
    priority_min: Option<i32>,
    priority_max: Option<i32>,
    first_seen_from: Option<chrono::DateTime<chrono::Utc>>,
    first_seen_to: Option<chrono::DateTime<chrono::Utc>>,
    text: Option<&str>,
    after: Option<&IncidentSearchCursor>,
    limit: i64,
) -> Result<IncidentSearchPage> {
    search_incidents_at(
        pool,
        operators,
        line,
        is_planned,
        state,
        priority_min,
        priority_max,
        first_seen_from,
        first_seen_to,
        text,
        None,
        after,
        limit,
        chrono::Utc::now(),
    )
    .await
}

/// Every fixture `incident_id` in this module is prefixed `archive-test-`
/// and cleaned up by prefix, rather than day-scoped like the calling-point
/// search tests (`incidents` has no natural per-test partition key the way
/// `schedule_destination_departures` has `service_date`).
#[cfg(test)]
#[expect(
    clippy::too_many_lines,
    reason = "test code: scenario tests read top to bottom"
)]
mod incident_search_query_tests {
    use super::*;
    use chrono::TimeZone;
    use sqlx::postgres::PgPoolOptions;

    async fn test_pool() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    async fn delete_fixtures(pool: &PgPool) {
        sqlx::query("DELETE FROM incident_history WHERE incident_id LIKE 'archive-test-%'")
            .execute(pool)
            .await
            .expect("cleanup fixture incident_history rows");
        sqlx::query("DELETE FROM incidents WHERE incident_id LIKE 'archive-test-%'")
            .execute(pool)
            .await
            .expect("cleanup fixture incidents rows");
    }

    /// Seeds a row with an explicit `affected_lines` array, bypassing the
    /// matcher -- for tests about the *filter*, as distinct from
    /// `line_filter_finds_an_incident_ingested_the_way_the_poller_ingests_one`
    /// below, which is about the filter and the write path agreeing.
    async fn seed_incident_with_lines(
        pool: &PgPool,
        incident_id: &str,
        operators: &[&str],
        affected_lines: &[&str],
        first_seen_at: chrono::DateTime<chrono::Utc>,
    ) {
        sqlx::query(
            "INSERT INTO incidents \
                (incident_id, summary, description, operators, affected_stations, \
                 affected_lines, priority, is_planned, is_cleared, first_seen_at) \
             VALUES ($1, $2, '', $3, '{}', $4, 1, false, false, $5)",
        )
        .bind(incident_id)
        .bind(format!("Fixture incident {incident_id}"))
        .bind(operators)
        .bind(affected_lines)
        .bind(first_seen_at)
        .execute(pool)
        .await
        .expect("seed fixture incidents row");
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "test fixture: one positional argument per column it seeds"
    )]
    async fn seed_incident(
        pool: &PgPool,
        incident_id: &str,
        operators: &[&str],
        affected_stations: &[&str],
        priority: i32,
        is_planned: bool,
        is_cleared: bool,
        first_seen_at: chrono::DateTime<chrono::Utc>,
    ) {
        sqlx::query(
            "INSERT INTO incidents \
                (incident_id, summary, description, operators, affected_stations, priority, \
                 is_planned, is_cleared, first_seen_at) \
             VALUES ($1, $2, '', $3, $4, $5, $6, $7, $8)",
        )
        .bind(incident_id)
        .bind(format!("Fixture incident {incident_id}"))
        .bind(operators)
        .bind(affected_stations)
        .bind(priority)
        .bind(is_planned)
        .bind(is_cleared)
        .bind(first_seen_at)
        .execute(pool)
        .await
        .expect("seed fixture incidents row");
    }

    /// The cause filter: one, several, or `none` for no known cause, which
    /// takes in `other`, nothing stored and a value this api doesn't know.
    /// The first page says how many the other filters match without a cause.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_cause_filter_counts_what_it_leaves_out() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        for (hour, stored) in (1..).zip([
            Some("signal_failure"),
            Some("flooding"),
            Some("other"),
            None,
            Some("Signalling Fault"),
            Some("signal_failure"),
        ]) {
            let id = format!("archive-test-cause-{hour}");
            // The last one is another operator's.
            let operator = if hour == 6 { "ZY" } else { "ZX" };
            seed_incident(&pool, &id, &[operator], &[], 1, false, false, at(hour)).await;
            sqlx::query("UPDATE incidents SET extracted_category = $2 WHERE incident_id = $1")
                .bind(&id)
                .bind(stored)
                .execute(&pool)
                .await
                .expect("store the cause");
        }
        let search = async |causes: Option<&[&str]>, after: Option<&IncidentSearchCursor>| {
            let page = search_incidents_at(
                &pool,
                Some(vec!["ZX".to_string()]),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                causes,
                after,
                2,
                at(12),
            )
            .await
            .expect("search");
            let hours: Vec<String> = page
                .results
                .iter()
                .map(|row| row.incident_id.replace("archive-test-cause-", ""))
                .collect();
            (
                hours.join(","),
                page.total,
                page.without_cause,
                page.next_cursor,
            )
        };

        let (rows, total, without, _) = search(Some(&["signal_failure"]), None).await;
        assert_eq!((rows.as_str(), total, without), ("1", Some(1), Some(3)));
        let (rows, total, without, _) = search(Some(&["signal_failure", "flooding"]), None).await;
        assert_eq!((rows.as_str(), total, without), ("2,1", Some(2), Some(3)));
        let (rows, total, without, cursor) = search(Some(&["none"]), None).await;
        assert_eq!((rows.as_str(), total, without), ("5,4", Some(3), None));
        let (rows, total, without, _) = search(Some(&["none"]), cursor.as_ref()).await;
        assert_eq!((rows.as_str(), total, without), ("3", None, None));
        let (rows, total, without, _) = search(None, None).await;
        assert_eq!((rows.as_str(), total, without), ("5,4", Some(5), None));

        delete_fixtures(&pool).await;
    }

    fn at(hour: u32) -> chrono::DateTime<chrono::Utc> {
        // Every fixture timestamp lands on a fixed far-future day so ties
        // and ordering are exact and reproducible, mirroring
        // `schedule_destination_departures_query_tests::fixture_date`'s own
        // "far future, deterministic" rationale.
        chrono::Utc
            .with_ymd_and_hms(2099, 1, 1, hour, 0, 0)
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_with_no_filters_returns_every_row_newest_first_ties_broken_by_incident_id_desc()
     {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        seed_incident(
            &pool,
            "archive-test-1",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(9),
        )
        .await;
        // Two incidents sharing the SAME first_seen_at -- the tiebreak this
        // test exists to prove.
        seed_incident(
            &pool,
            "archive-test-2",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(10),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-3",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(10),
        )
        .await;

        let page = search_incidents(
            &pool, None, None, None, None, None, None, None, None, None, None, 100,
        )
        .await
        .expect("search");

        let ids: Vec<&str> = page
            .results
            .iter()
            .map(|r| r.incident_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["archive-test-3", "archive-test-2", "archive-test-1"],
            "newest first_seen_at first; a tie at the same first_seen_at breaks on \
             incident_id descending: {ids:?}"
        );
        assert!(page.next_cursor.is_none());
        delete_fixtures(&pool).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_operator_filter_matches_on_overlap_not_exact_match() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        seed_incident(
            &pool,
            "archive-test-a",
            &["VT", "SW"],
            &["WAT"],
            1,
            false,
            false,
            at(9),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-b",
            &["GW"],
            &["PAD"],
            1,
            false,
            false,
            at(9),
        )
        .await;

        let page = search_incidents(
            &pool,
            Some(vec!["SW".to_string()]),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");

        let ids: Vec<&str> = page
            .results
            .iter()
            .map(|r| r.incident_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["archive-test-a"],
            "an incident with operators {{VT, SW}} matches a request for SW alone: {ids:?}"
        );
        delete_fixtures(&pool).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_line_filter_matches_affected_lines_and_excludes_other_lines() {
        // The filter primitive, in both directions. `archive-test-d` is the
        // false-positive guard: same operator, different line, must not
        // come back -- the operator and line filters stay independent.
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        seed_incident_with_lines(
            &pool,
            "archive-test-c",
            &["XR"],
            &["elizabeth-line", "elizabeth-shenfield"],
            at(9),
        )
        .await;
        seed_incident_with_lines(
            &pool,
            "archive-test-d",
            &["XR"],
            &["elizabeth-heathrow"],
            at(9),
        )
        .await;
        // The shape every production row had before this column existed.
        seed_incident_with_lines(&pool, "archive-test-e", &["XR"], &[], at(9)).await;

        let page = search_incidents(
            &pool,
            None,
            Some("elizabeth-line".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");

        let ids: Vec<&str> = page
            .results
            .iter()
            .map(|r| r.incident_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["archive-test-c"],
            "only the incident whose affected_lines contains the filtered line comes back -- \
             not a sibling line on the same operator, and not an unattributed row: {ids:?}"
        );
        assert_eq!(
            page.results[0].affected_lines,
            vec![
                "elizabeth-line".to_string(),
                "elizabeth-shenfield".to_string()
            ],
            "the row carries its full line list back out, not just the filtered one"
        );
        delete_fixtures(&pool).await;
    }

    /// **The regression test for the reported defect.** Not a filter unit
    /// test: it drives the real write path (`upsert_incidents`, what
    /// `poller-incidents` POSTs into) with a real Knowledgebase incident --
    /// free-text route description, `operators = ["XR"]`, and no station
    /// codes, because RDM's Incidents XML has no field to carry any -- and
    /// then asks the archive's Line filter for it. Before the fix this
    /// returned zero rows for every line on the network. See
    /// docs/superpowers/specs/2026-09-16-tfl-incident-archive-design.md 1c.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn line_filter_finds_an_incident_ingested_the_way_the_poller_ingests_one() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;

        let lines = ds_lines::embedded().expect("the embedded catalogue loads");
        let matcher = common::matcher::LineMatcher::new(&lines);

        let incident = IncidentMessage {
            incident_id: "archive-test-elizabeth".to_string(),
            summary: "Residual disruption to Elizabeth line services between Shenfield and \
                      Romford"
                .to_string(),
            description: "Following an earlier fault with the signalling system between \
                          Shenfield and Romford, all lines have now reopened."
                .to_string(),
            operators: vec!["XR".to_string()],
            affected_stations: vec![],
            priority: 2,
            validity: vec![],
            is_planned: false,
            is_cleared: true,
        };

        let upserted = upsert_incidents(&pool, &matcher, std::slice::from_ref(&incident))
            .await
            .expect("upsert the incident the way the poller does");
        assert_eq!(upserted, 1);

        let page = search_incidents(
            &pool,
            None,
            Some("elizabeth-line".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");

        let ids: Vec<&str> = page
            .results
            .iter()
            .map(|r| r.incident_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["archive-test-elizabeth"],
            "an Elizabeth line incident ingested through the real write path must be findable \
             through the archive's Line filter: {ids:?}"
        );

        // And it must not leak into an unrelated line's archive.
        let other = search_incidents(
            &pool,
            None,
            Some("wcml".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");
        assert!(
            other
                .results
                .iter()
                .all(|r| r.incident_id != "archive-test-elizabeth"),
            "an Elizabeth line incident must not appear under the West Coast Main Line"
        );

        // The ON CONFLICT DO UPDATE half of the write path, which the first
        // upsert above cannot reach. The poller re-sends the whole feed
        // every cycle and an incident's text is routinely edited in place,
        // so a stale `affected_lines` here would mean the archive keeps
        // filing an incident under a line it no longer describes -- the
        // same class of wrong answer this whole change is fixing.
        let mut edited = incident.clone();
        edited.summary =
            "Delays to Avanti West Coast services between Euston and Crewe".to_string();
        edited.description =
            "A fault with the signalling system on the West Coast Main Line.".to_string();
        edited.operators = vec!["VT".to_string()];
        upsert_incidents(&pool, &matcher, std::slice::from_ref(&edited))
            .await
            .expect("re-upsert the edited incident");

        let after_edit = search_incidents(
            &pool,
            None,
            Some("elizabeth-line".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");
        assert!(
            after_edit
                .results
                .iter()
                .all(|r| r.incident_id != "archive-test-elizabeth"),
            "after the text was edited to describe a different railway, the row must no longer \
             be filed under the Elizabeth line"
        );

        let moved = search_incidents(
            &pool,
            None,
            Some("wcml".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");
        assert!(
            moved
                .results
                .iter()
                .any(|r| r.incident_id == "archive-test-elizabeth"),
            "...and must now be filed under the line its new text describes"
        );

        delete_fixtures(&pool).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn backfill_fills_affected_lines_for_a_row_written_before_the_column_existed() {
        // The other half of the fix: rows already in the table. Seeded with
        // affected_lines left NULL -- exactly the state the migration leaves
        // all 1507 production rows in -- then recomputed.
        //
        // NOTE: `run_backfill` is deliberately whole-table, so this test
        // rewrites `affected_lines` on every row in the target database,
        // not just its own `archive-test-%` fixtures, and `delete_fixtures`
        // cannot undo that. Harmless against a throwaway CI database (the
        // values it writes are the correct ones); do not point DATABASE_URL
        // at a copy of production and expect it untouched.
        let pool = test_pool().await;
        delete_fixtures(&pool).await;

        sqlx::query(
            "INSERT INTO incidents \
                (incident_id, summary, description, operators, affected_stations, \
                 priority, validity_periods, is_planned, is_cleared, \
                 first_seen_at) \
             VALUES ($1, $2, $3, $4, '{}', 2, '[]'::jsonb, false, true, $5)",
        )
        .bind("archive-test-backfill")
        .bind("Residual disruption to Elizabeth line services between Shenfield and Romford")
        .bind("Following an earlier fault with the signalling system, all lines have reopened.")
        .bind(vec!["XR".to_string()])
        .bind(at(9))
        .execute(&pool)
        .await
        .expect("seed a pre-column row");

        let lines = ds_lines::embedded().expect("the embedded catalogue loads");
        let matcher = common::matcher::LineMatcher::new(&lines);

        let report = ds_store::incidents::line_backfill::run_backfill(&pool, &matcher)
            .await
            .expect("backfill");
        assert!(
            report.rows_updated >= 1,
            "the seeded row should have been updated: {report:?}"
        );
        assert!(
            report.rows_never_computed >= 1,
            "the seeded row had a NULL affected_lines and must be counted as never computed, \
             which is how an operator tells an outstanding backfill from a completed one: \
             {report:?}"
        );

        let page = search_incidents(
            &pool,
            None,
            Some("elizabeth-line".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");
        assert!(
            page.results
                .iter()
                .any(|r| r.incident_id == "archive-test-backfill"),
            "the backfilled row must now be reachable through the Line filter"
        );

        // Idempotence: a second run finds nothing to do at all, and now
        // sees no never-computed rows, since the first run left every row
        // with a non-NULL array.
        let second = ds_store::incidents::line_backfill::run_backfill(&pool, &matcher)
            .await
            .expect("second backfill");
        assert_eq!(
            second.rows_updated, 0,
            "re-running the backfill must be a no-op: {second:?}"
        );
        assert_eq!(
            second.rows_never_computed, 0,
            "after a completed run nothing is left uncomputed: {second:?}"
        );

        delete_fixtures(&pool).await;
    }

    /// The guard that stops a mis-set `LINES_DIR` turning the backfill into
    /// a mass-erase. It lives in `run_backfill` itself, not only in the
    /// binary, so this can assert it without going near the binary's
    /// argument handling.
    ///
    /// Deliberately NOT `#[ignore]`d, unlike every other test in this
    /// module: the guard returns before the pool is ever touched, so
    /// `connect_lazy` (which opens no socket -- the same trick `auth.rs`'s
    /// tests use) is enough, and a guard against erasing a column is worth
    /// having run on every `cargo test`, not only on the rare live-database
    /// pass. If this ever starts needing a real connection, that means the
    /// guard has moved after the first query and the test has caught a
    /// regression.
    #[tokio::test]
    async fn backfill_refuses_to_run_against_an_empty_line_catalogue() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://placeholder@127.0.0.1:0/placeholder")
            .expect("parse placeholder database url");
        let empty = common::matcher::LineMatcher::new(&[]);

        let err = ds_store::incidents::line_backfill::run_backfill(&pool, &empty)
            .await
            .expect_err("an empty catalogue must be refused, not silently applied");
        assert!(
            err.to_string().contains("empty line catalogue"),
            "the error must say why: {err}"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_from_to_bounds_are_inclusive() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        seed_incident(
            &pool,
            "archive-test-e",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(8),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-f",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(9),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-g",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(10),
        )
        .await;

        let page = search_incidents(
            &pool,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(at(8)),
            Some(at(9)),
            None,
            None,
            100,
        )
        .await
        .expect("search");

        let ids: Vec<&str> = page
            .results
            .iter()
            .map(|r| r.incident_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["archive-test-f", "archive-test-e"],
            "both bounds are inclusive; archive-test-g (hour 10) must be excluded: {ids:?}"
        );
        delete_fixtures(&pool).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_planned_and_cleared_filters() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        seed_incident(
            &pool,
            "archive-test-h",
            &["VT"],
            &["WAT"],
            1,
            true,
            false,
            at(9),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-i",
            &["VT"],
            &["WAT"],
            1,
            false,
            true,
            at(9),
        )
        .await;

        let planned_only = search_incidents(
            &pool,
            None,
            None,
            Some(true),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");
        assert_eq!(
            planned_only
                .results
                .iter()
                .map(|r| r.incident_id.as_str())
                .collect::<Vec<_>>(),
            vec!["archive-test-h"]
        );

        let cleared_only = search_incidents(
            &pool,
            None,
            None,
            None,
            Some(IncidentState::Cleared),
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");
        assert_eq!(
            cleared_only
                .results
                .iter()
                .map(|r| r.incident_id.as_str())
                .collect::<Vec<_>>(),
            vec!["archive-test-i"]
        );
        delete_fixtures(&pool).await;
    }

    /// 2026-10-06: active / cleared / ended are disjoint. "Active" no longer
    /// means just `NOT is_cleared`: a row the feed stopped listing is
    /// "ended", not active, whether planned or not.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_state_filter_separates_active_cleared_and_ended() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        for (id, planned, cleared) in [
            ("archive-test-active", false, false),
            ("archive-test-cleared", false, true),
            ("archive-test-ended-u", false, false),
            ("archive-test-ended-p", true, false),
        ] {
            seed_incident(&pool, id, &["VT"], &[], 1, planned, cleared, at(9)).await;
        }
        sqlx::query(
            "UPDATE incidents SET source_removed_at = fetched_at, source_missing_polls = 2 \
             WHERE incident_id LIKE 'archive-test-ended-%'",
        )
        .execute(&pool)
        .await
        .expect("mark ended");

        let ids_for = |state: Option<IncidentState>| {
            let pool = pool.clone();
            async move {
                let page = search_incidents(
                    &pool,
                    None,
                    None,
                    None,
                    state,
                    None,
                    None,
                    Some(at(0)),
                    Some(at(23)),
                    None,
                    None,
                    100,
                )
                .await
                .expect("search");
                let mut ids: Vec<String> =
                    page.results.into_iter().map(|r| r.incident_id).collect();
                ids.sort();
                ids
            }
        };

        assert_eq!(
            ids_for(Some(IncidentState::Active)).await,
            vec!["archive-test-active"]
        );
        assert_eq!(
            ids_for(Some(IncidentState::Cleared)).await,
            vec!["archive-test-cleared"]
        );
        assert_eq!(
            ids_for(Some(IncidentState::Ended)).await,
            vec!["archive-test-ended-p", "archive-test-ended-u"]
        );
        assert_eq!(
            ids_for(None).await.len(),
            4,
            "no filter returns every state"
        );

        let page = search_incidents(
            &pool,
            None,
            None,
            None,
            Some(IncidentState::Ended),
            None,
            None,
            Some(at(0)),
            Some(at(23)),
            None,
            None,
            100,
        )
        .await
        .expect("search");
        assert!(
            page.results.iter().all(|r| r.source_removed_at.is_some()),
            "an ended row carries when the feed last listed it"
        );
        delete_fixtures(&pool).await;
    }

    /// 2026-10-20: a listed, uncleared incident is placed by its feed
    /// validity windows (`IncidentState`), so planned work next Sunday is
    /// `upcoming`, not `active` (2D8C8B610B654F93BEC3A7B377A9B2A0). The
    /// filter, the total and every row's own derived state agree: the SQL
    /// twin (`incident_state_sql`) and `IncidentTiming::derive` give the
    /// same answer for every fixture.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_state_follows_the_validity_windows() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 10, 20, 12, 0, 0)
            .unwrap();
        let ts = |hours: i64| (now + chrono::Duration::hours(hours)).to_rfc3339();
        let window = |from: i64, to: Option<i64>| {
            serde_json::json!({
                "from_date": ts(from),
                "to_date": to.map(ts),
                "is_now": to.is_none(),
            })
        };
        // (id, validity_periods, is_cleared, removed, expected state)
        let fixtures: Vec<(&str, serde_json::Value, bool, bool, IncidentState)> = vec![
            (
                "archive-test-v-future",
                serde_json::json!([window(108, Some(132))]),
                false,
                false,
                IncidentState::Upcoming,
            ),
            (
                "archive-test-v-current",
                serde_json::json!([window(-2, Some(2))]),
                false,
                false,
                IncidentState::Active,
            ),
            (
                "archive-test-v-open",
                serde_json::json!([window(-48, None)]),
                false,
                false,
                IncidentState::Active,
            ),
            (
                "archive-test-v-open-future",
                serde_json::json!([window(24, None)]),
                false,
                false,
                IncidentState::Upcoming,
            ),
            (
                "archive-test-v-past",
                serde_json::json!([window(-48, Some(-24))]),
                false,
                false,
                IncidentState::Ended,
            ),
            (
                "archive-test-v-straddle",
                serde_json::json!([
                    window(-48, Some(-24)),
                    window(-1, Some(1)),
                    window(24, Some(48))
                ]),
                false,
                false,
                IncidentState::Active,
            ),
            (
                "archive-test-v-gap",
                serde_json::json!([window(-48, Some(-24)), window(24, Some(48))]),
                false,
                false,
                IncidentState::Upcoming,
            ),
            (
                "archive-test-v-none",
                serde_json::json!([]),
                false,
                false,
                IncidentState::Active,
            ),
            (
                "archive-test-v-cleared-future",
                serde_json::json!([window(24, Some(48))]),
                true,
                false,
                IncidentState::Cleared,
            ),
            (
                "archive-test-v-removed-future",
                serde_json::json!([window(24, Some(48))]),
                false,
                true,
                IncidentState::Ended,
            ),
        ];
        for (id, periods, cleared, removed, _) in &fixtures {
            seed_incident(&pool, id, &["QV"], &[], 1, true, *cleared, at(9)).await;
            sqlx::query(
                "UPDATE incidents SET validity_periods = $2, \
                    source_removed_at = CASE WHEN $3 THEN fetched_at END \
                 WHERE incident_id = $1",
            )
            .bind(id)
            .bind(periods)
            .bind(removed)
            .execute(&pool)
            .await
            .expect("set validity");
        }

        let search = |state: Option<IncidentState>| {
            let pool = pool.clone();
            async move {
                search_incidents_at(
                    &pool,
                    Some(vec!["QV".to_string()]),
                    None,
                    None,
                    state,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    100,
                    now,
                )
                .await
                .expect("search")
            }
        };

        for state in [
            IncidentState::Active,
            IncidentState::Upcoming,
            IncidentState::Ended,
            IncidentState::Cleared,
        ] {
            let page = search(Some(state)).await;
            let mut ids: Vec<&str> = page
                .results
                .iter()
                .map(|r| r.incident_id.as_str())
                .collect();
            ids.sort_unstable();
            let mut expected: Vec<&str> = fixtures
                .iter()
                .filter(|f| f.4 == state)
                .map(|f| f.0)
                .collect();
            expected.sort_unstable();
            assert_eq!(ids, expected, "state={}", state.as_str());
            assert_eq!(
                page.total,
                Some(i64::try_from(expected.len()).unwrap()),
                "state={} total",
                state.as_str()
            );
        }

        // Every row, unfiltered: the Rust rule gives the same state.
        let all = search(None).await;
        assert_eq!(all.total, Some(i64::try_from(fixtures.len()).unwrap()));
        for row in &all.results {
            let expected = fixtures.iter().find(|f| f.0 == row.incident_id).unwrap().4;
            let timing = IncidentTiming::derive(
                row.is_cleared,
                row.source_removed_at,
                &parse_validity_periods(&row.validity_periods),
                now,
            );
            assert_eq!(timing.state, expected, "{}", row.incident_id);
            match row.incident_id.as_str() {
                "archive-test-v-future" => {
                    assert_eq!(timing.starts_at, Some(now + chrono::Duration::hours(108)));
                }
                "archive-test-v-gap" => {
                    assert_eq!(timing.starts_at, Some(now + chrono::Duration::hours(24)));
                }
                "archive-test-v-past" => {
                    assert_eq!(
                        timing.validity_ended_at,
                        Some(now - chrono::Duration::hours(24))
                    );
                }
                _ => {}
            }
        }

        // Two hours on, the straddling row's current window has finished
        // and its next one is still to come.
        let later = search_incidents_at(
            &pool,
            Some(vec!["QV".to_string()]),
            None,
            None,
            Some(IncidentState::Upcoming),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            100,
            now + chrono::Duration::hours(2),
        )
        .await
        .expect("search later");
        assert!(
            later
                .results
                .iter()
                .any(|r| r.incident_id == "archive-test-v-straddle"),
            "between two windows is upcoming"
        );
        delete_fixtures(&pool).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_priority_range_is_inclusive() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        seed_incident(
            &pool,
            "archive-test-j",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(9),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-k",
            &["VT"],
            &["WAT"],
            2,
            false,
            false,
            at(9),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-l",
            &["VT"],
            &["WAT"],
            3,
            false,
            false,
            at(9),
        )
        .await;

        let page = search_incidents(
            &pool,
            None,
            None,
            None,
            None,
            Some(2),
            Some(2),
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");

        assert_eq!(
            page.results
                .iter()
                .map(|r| r.incident_id.as_str())
                .collect::<Vec<_>>(),
            vec!["archive-test-k"]
        );
        delete_fixtures(&pool).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_combines_filters_with_and_semantics() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        // Matches operator AND planned AND priority range:
        seed_incident(
            &pool,
            "archive-test-m",
            &["VT"],
            &["WAT"],
            5,
            true,
            false,
            at(9),
        )
        .await;
        // Fails on operator only:
        seed_incident(
            &pool,
            "archive-test-n",
            &["GW"],
            &["WAT"],
            5,
            true,
            false,
            at(9),
        )
        .await;
        // Fails on planned only:
        seed_incident(
            &pool,
            "archive-test-o",
            &["VT"],
            &["WAT"],
            5,
            false,
            false,
            at(9),
        )
        .await;
        // Fails on priority range only:
        seed_incident(
            &pool,
            "archive-test-p",
            &["VT"],
            &["WAT"],
            1,
            true,
            false,
            at(9),
        )
        .await;

        let page = search_incidents(
            &pool,
            Some(vec!["VT".to_string()]),
            None,
            Some(true),
            None,
            Some(4),
            Some(6),
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");

        assert_eq!(
            page.results
                .iter()
                .map(|r| r.incident_id.as_str())
                .collect::<Vec<_>>(),
            vec!["archive-test-m"],
            "only the row matching every filter simultaneously must be returned"
        );
        delete_fixtures(&pool).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_keyset_pagination_pages_without_gaps_or_repeats_and_breaks_ties_on_incident_id_desc()
     {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        // Five incidents, three of them sharing one first_seen_at, forcing
        // the tiebreak to matter mid-pagination.
        seed_incident(
            &pool,
            "archive-test-q1",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(9),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-q2",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(9),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-q3",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(9),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-r",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(8),
        )
        .await;
        seed_incident(
            &pool,
            "archive-test-s",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(10),
        )
        .await;

        let mut cursor: Option<IncidentSearchCursor> = None;
        let mut collected: Vec<String> = Vec::new();
        loop {
            let page = search_incidents(
                &pool,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                cursor.as_ref(),
                1,
            )
            .await
            .expect("search");
            assert_eq!(
                page.results.len(),
                1,
                "limit=1 must return exactly one row per page"
            );
            collected.push(page.results[0].incident_id.clone());
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }

        assert_eq!(
            collected,
            vec![
                "archive-test-s",
                "archive-test-q3",
                "archive-test-q2",
                "archive-test-q1",
                "archive-test-r",
            ],
            "no gaps, no repeats, tie broken by incident_id descending: {collected:?}"
        );
        delete_fixtures(&pool).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn search_incidents_with_no_matches_returns_ok_with_an_empty_vec_never_none() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        seed_incident(
            &pool,
            "archive-test-t",
            &["VT"],
            &["WAT"],
            1,
            false,
            false,
            at(9),
        )
        .await;

        let page = search_incidents(
            &pool,
            Some(vec!["ZZ".to_string()]),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search never fails on an unmatched filter -- there is no 404 concept here");

        assert!(page.results.is_empty());
        assert!(page.next_cursor.is_none());
        delete_fixtures(&pool).await;
    }

    async fn seed_text_incident(
        pool: &PgPool,
        incident_id: &str,
        summary: &str,
        description: &str,
        first_seen_at: chrono::DateTime<chrono::Utc>,
    ) {
        sqlx::query(
            "INSERT INTO incidents \
                (incident_id, summary, description, operators, affected_stations, priority, \
                 is_planned, is_cleared, first_seen_at) \
             VALUES ($1, $2, $3, '{ZT}', '{}', 1, false, false, $4)",
        )
        .bind(incident_id)
        .bind(summary)
        .bind(description)
        .bind(first_seen_at)
        .execute(pool)
        .await
        .expect("seed fixture incidents row");
    }

    /// Ids of the `ZT` fixtures matching `q`, newest first, and the total.
    async fn text_search(pool: &PgPool, q: &str) -> (Vec<String>, Option<i64>) {
        let tsquery = incident_search_tsquery(q);
        let page = search_incidents(
            pool,
            Some(vec!["ZT".to_string()]),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            tsquery.as_deref(),
            None,
            100,
        )
        .await
        .expect("search");
        (
            page.results.into_iter().map(|r| r.incident_id).collect(),
            page.total,
        )
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn free_text_matches_summary_and_description_by_word_prefix_with_stemming() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        seed_text_incident(
            &pool,
            "archive-test-text-1",
            "Signalling failure at Woking",
            "<p>Trains between <b>Woking</b> and London Waterloo may be delayed.</p>",
            at(1),
        )
        .await;
        seed_text_incident(
            &pool,
            "archive-test-text-2",
            "Disruption at Clapham Junction",
            "<p>A broken down train is blocking some lines &amp; signals.</p>",
            at(2),
        )
        .await;
        seed_text_incident(
            &pool,
            "archive-test-text-3",
            "Engineering works",
            "<p>Buses replace trains between Reading and Basingstoke.</p>",
            at(3),
        )
        .await;

        // A half-typed word is a prefix match, in the summary.
        assert_eq!(
            text_search(&pool, "Wok").await,
            (vec!["archive-test-text-1".to_string()], Some(1))
        );
        // Stemming: "signals" in one description and "Signalling" in the
        // other summary both stem to "signal".
        assert_eq!(
            text_search(&pool, "signal").await,
            (
                vec![
                    "archive-test-text-2".to_string(),
                    "archive-test-text-1".to_string()
                ],
                Some(2)
            )
        );
        // Every word must match, in any order, across summary and
        // description; case and punctuation don't matter.
        assert_eq!(
            text_search(&pool, "waterloo, SIGNAL!").await,
            (vec!["archive-test-text-1".to_string()], Some(1))
        );
        // Words only in the description's HTML markup are not text.
        assert_eq!(text_search(&pool, "amp").await, (vec![], Some(0)));
        // Nothing matches: an empty page, not an error.
        assert_eq!(text_search(&pool, "Glasgow").await, (vec![], Some(0)));
        // Only stop words: no filter, rather than no results while typing.
        assert_eq!(text_search(&pool, "the").await.1, Some(3));
        // tsquery operators are just separators, never syntax.
        assert_eq!(text_search(&pool, "woking & | ! ( :* '").await.1, Some(1));
        delete_fixtures(&pool).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn the_total_counts_every_page_and_is_only_on_the_first() {
        let pool = test_pool().await;
        delete_fixtures(&pool).await;
        for hour in 1..=5 {
            seed_text_incident(
                &pool,
                &format!("archive-test-total-{hour}"),
                "Signal failure",
                "",
                at(hour),
            )
            .await;
        }
        seed_text_incident(&pool, "archive-test-total-x", "Flooding", "", at(6)).await;
        let tsquery = incident_search_tsquery("signal");
        let first = search_incidents(
            &pool,
            Some(vec!["ZT".to_string()]),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            tsquery.as_deref(),
            None,
            2,
        )
        .await
        .expect("search");
        assert_eq!(first.results.len(), 2);
        assert_eq!(first.total, Some(5), "every matching row, not one page");
        let second = search_incidents(
            &pool,
            Some(vec!["ZT".to_string()]),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            tsquery.as_deref(),
            first.next_cursor.as_ref(),
            2,
        )
        .await
        .expect("search");
        assert_eq!(second.results.len(), 2);
        assert_eq!(second.total, None, "not recounted for a later page");
        delete_fixtures(&pool).await;
    }

    /// The free-text filter's expression must be the index's, or the
    /// planner silently falls back to a sequential scan. With sequential
    /// scans priced out, a plan that still doesn't name the index means the
    /// expressions differ.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_search_query_tests -- --ignored --test-threads=1`"]
    async fn the_free_text_filter_can_use_its_index() {
        let pool = test_pool().await;
        let mut tx = pool.begin().await.expect("begin");
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await
            .expect("set enable_seqscan");
        let plan: Vec<String> = sqlx::query_scalar(&format!(
            "EXPLAIN SELECT incident_id FROM incidents \
             WHERE {INCIDENT_SEARCH_DOCUMENT_SQL} @@ to_tsquery('english'::regconfig, 'signal:*')"
        ))
        .fetch_all(&mut *tx)
        .await
        .expect("explain");
        assert!(
            plan.iter()
                .any(|line| line.contains("incidents_search_document")),
            "plan: {plan:#?}"
        );
        let valid: bool = sqlx::query_scalar(
            "SELECT indisvalid FROM pg_index WHERE indexrelid = 'incidents_search_document'::regclass",
        )
        .fetch_one(&mut *tx)
        .await
        .expect("index exists");
        assert!(valid);
    }
}

#[cfg(test)]
mod incident_search_text_tests {
    use super::{INCIDENT_SEARCH_DOCUMENT_SQL, MAX_INCIDENT_SEARCH_TERMS, incident_search_tsquery};

    #[test]
    fn every_word_becomes_a_lowercase_prefix_term_and_all_must_match() {
        assert_eq!(
            incident_search_tsquery("Signal FAIL woking").as_deref(),
            Some("signal:* & fail:* & woking:*")
        );
    }

    #[test]
    fn punctuation_and_tsquery_syntax_only_separate_words() {
        assert_eq!(
            incident_search_tsquery("a&b|!c:*(d)'e\"f <-> g").as_deref(),
            Some("a:* & b:* & c:* & d:* & e:* & f:* & g:*")
        );
        assert_eq!(incident_search_tsquery("  !&|:*  "), None);
        assert_eq!(incident_search_tsquery(""), None);
    }

    #[test]
    fn letters_and_digits_beyond_ascii_are_kept() {
        assert_eq!(
            incident_search_tsquery("Llanfair 1S00 Café").as_deref(),
            Some("llanfair:* & 1s00:* & café:*")
        );
    }

    #[test]
    fn only_the_first_few_words_are_used() {
        let many = (0..20)
            .map(|n| format!("w{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        let query = incident_search_tsquery(&many).expect("words");
        assert_eq!(query.split(" & ").count(), MAX_INCIDENT_SEARCH_TERMS);
    }

    /// `incidents_search_document`'s expression, as its migration builds
    /// it, is exactly the document the query matches (see
    /// `INCIDENT_SEARCH_DOCUMENT_SQL`).
    #[test]
    fn incident_search_document_matches_its_index() {
        let migration = ds_store::migrate::migration_sql(20_261_014_230_000);
        assert!(
            migration.contains(&format!("USING GIN ({INCIDENT_SEARCH_DOCUMENT_SQL})")),
            "the migration's index expression must be INCIDENT_SEARCH_DOCUMENT_SQL"
        );
    }
}

// --- Movement Events Queries ---

/// One `train_movement_events` row for one `trains_id` -- the per-stop live
/// overlay source
/// (docs/superpowers/specs/2026-09-08-journey-timetable-overlay-design.md
/// §0.4/§3.3). `loc_crs` is never `NULL` here (`WHERE loc_crs IS NOT NULL`
/// below) -- a message whose STANOX never translated to a CRS has nothing
/// to key an overlay row on and is dropped, same "degrade, don't attach to
/// the wrong stop" posture as everywhere else in this data model.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MovementEventRow {
    pub loc_crs: String,
    pub event_type: Option<String>,
    pub planned_timestamp: Option<chrono::DateTime<chrono::Utc>>,
    pub actual_timestamp: Option<chrono::DateTime<chrono::Utc>>,
    pub variation_status: Option<String>,
    /// TRUST's public-timetable time for the movement; `None` for a pass,
    /// a backlog-matched movement, or one stored before the column was.
    pub gbtt_timestamp: Option<chrono::DateTime<chrono::Utc>>,
    /// The platform an automatic (berth-derived) arrival or departure
    /// reported (DS-180); `None` for any other report, or one stored
    /// before the column was.
    pub platform: Option<String>,
}

/// EVERY retained movement event for one train, oldest-`received_at` first
/// -- deliberately NOT collapsed to one row per location.
///
/// This used to be `latest_movement_event_per_location`, a `DISTINCT ON
/// (UPPER(loc_crs)) ... ORDER BY received_at DESC` that kept exactly one
/// event per CRS. That collapse silently corrupted every journey which
/// visits one station more than once -- the design doc's own §5 Decision 2
/// named it ("a location visited twice in one journey ... collapses to its
/// single latest-reported event. Not solved here") and wrote it off as "a
/// real but rare CIF anomaly". It is neither rare nor an anomaly: every
/// circular service is shaped that way. South Western Railway's Kingston
/// Loop (`lines/swr-kingston-loop.toml`) departs London Waterloo and
/// terminates back at London Waterloo, calling at Vauxhall and Clapham
/// Junction twice each on the way round -- and the collapse smeared the
/// TERMINUS's arrival back onto the ORIGIN row, so the train's first stop
/// claimed an actual arrival 80 minutes after it left.
///
/// Splitting the rows back out into per-visit groups needs every event, in
/// a stable order, so that is what this returns;
/// `journey::assign_events_to_stops` owns the (now sequence-aware)
/// assignment. `received_at ASC, id ASC` -- `id` breaks ties
/// deterministically, because two events of one batch can share a
/// `received_at` to the microsecond and the old query's "latest received
/// wins" rule (preserved per visit group, see that function) needs a total
/// order to be reproducible.
pub async fn movement_events_for_train(
    pool: &PgPool,
    trains_id: i64,
) -> Result<Vec<MovementEventRow>> {
    let rows = sqlx::query_as::<_, MovementEventRow>(
        "SELECT UPPER(loc_crs) AS loc_crs, event_type, \
                planned_timestamp, actual_timestamp, variation_status, gbtt_timestamp, platform \
         FROM train_movement_events \
         WHERE trains_id = $1 AND loc_crs IS NOT NULL \
         ORDER BY received_at ASC, id ASC",
    )
    .bind(trains_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// `crs -> name` for every code in `crs_codes` that has a `stations` row --
/// batched sibling of the `LEFT JOIN stations` pattern used everywhere else
/// in this data model (`pin_origin_name`, etc.), for a stop list built from
/// several separate CRS codes rather than one join target. A code with no
/// reference row is simply absent from the map, except a platform or other
/// pseudo-CRS code (`RDZ`), which takes its CORPUS name or its catalogue
/// alias's station name (`data::crs_names`).
///
/// Keys are [`normalize_code`]d CRS codes (the stored form), matching
/// this file's single TIPLOC/CRS normalization convention (see
/// `list_stanox_crs_for_crs`'s doc comment).
pub async fn station_names_for_crs_batch(
    pool: &PgPool,
    crs_codes: &[String],
) -> Result<HashMap<String, String>> {
    if crs_codes.is_empty() {
        return Ok(HashMap::new());
    }
    let upper: Vec<String> = crs_codes.iter().map(|c| normalize_code(c)).collect();
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT TRIM(crs), name FROM stations WHERE crs = ANY($1::bpchar[])")
            .bind(&upper)
            .fetch_all(pool)
            .await?;
    let mut names: HashMap<String, String> = rows.into_iter().collect();

    // A destination with no CRS is keyed by its terminus TIPLOC instead
    // (`schedule_query`'s `unresolved_destination_key`): `tiploc:HTRBUS3`,
    // or `~HTRBUS3` in rows published before 2026-10-07. Those get their
    // `tiploc_locations` display name, under the key as given and its
    // upper-cased form, so every caller's lookup finds it.
    let by_tiploc: Vec<(&String, String)> = crs_codes
        .iter()
        .filter_map(|code| tiploc_of_destination_key(code).map(|tiploc| (code, tiploc)))
        .collect();
    if !by_tiploc.is_empty() {
        let tiplocs: Vec<String> = by_tiploc.iter().map(|(_, t)| t.clone()).collect();
        let locations =
            crate::data::tiploc_locations::locations_for_tiplocs(pool, &tiplocs).await?;
        for (code, tiploc) in by_tiploc {
            if let Some(location) = locations.get(&tiploc) {
                names.insert(code.clone(), location.display_name.clone());
                names.insert(normalize_code(code), location.display_name.clone());
            }
        }
    }
    // Platform and other pseudo-CRS codes with no `stations` row: the
    // CORPUS name, or the catalogue alias's station (`data::crs_names`).
    crate::data::crs_names::fill_missing_names(pool, crs_codes, &mut names).await?;
    Ok(names)
}

/// The TIPLOC in a TIPLOC-keyed destination (`tiploc:HTRBUS3`, or the
/// pre-2026-10-07 `~HTRBUS3`); `None` for a CRS.
pub fn tiploc_of_destination_key(code: &str) -> Option<String> {
    let code = code.trim();
    if let Some(tiploc) = code.strip_prefix('~') {
        let tiploc = tiploc.trim().to_ascii_uppercase();
        return (!tiploc.is_empty()).then_some(tiploc);
    }
    common::location_naming::tiploc_from_code(code)
}

#[cfg(test)]
#[expect(
    clippy::items_after_statements,
    reason = "test code: fixtures sit next to their use"
)]
mod tests {
    use super::*;

    /// Transit spec §10.5 (plan 4.4): a transit row is never served as a
    /// National Rail or `TfL` line, by id or by mode, even one whose
    /// `mode_name` is a supported mode; `tfl_line_summaries` ignores it.
    #[tokio::test]
    #[ignore = "requires a live database (DATABASE_URL)"]
    async fn transit_rows_are_left_out_of_the_line_status_readers() {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");
        let cleanup = "DELETE FROM line_status WHERE line_id IN ('TEST-AGG-TR', 'test-tr:blue')";
        sqlx::query(cleanup).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO line_status (line_id, name, mode_name, operators, statuses, source) \
             VALUES \
                ('TEST-AGG-TR', 'aggregator line', 'national-rail', '{NT}', '[]', 'aggregator'), \
                ('test-tr:blue', 'Blue Line', 'national-rail', '{}', '[]', 'transit')",
        )
        .execute(&pool)
        .await
        .expect("seed fixture rows");

        let ids = vec!["TEST-AGG-TR".to_owned(), "test-tr:blue".to_owned()];
        let by_id: Vec<String> = line_status_for_ids(&pool, &ids)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        let by_mode: Vec<String> = line_status_for_modes(&pool, &["national-rail".to_owned()])
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .filter(|id| ids.contains(id))
            .collect();
        let tfl: Vec<String> = tfl_line_summaries(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        sqlx::query(cleanup).execute(&pool).await.unwrap();

        assert_eq!(by_id, ["TEST-AGG-TR"]);
        assert_eq!(by_mode, ["TEST-AGG-TR"]);
        assert!(!tfl.contains(&"test-tr:blue".to_owned()));
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                tfl_line_summaries_lists_only_tfl_owned_rows -- --ignored --test-threads=1`"]
    async fn tfl_line_summaries_lists_only_tfl_owned_rows() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        sqlx::query(
            "INSERT INTO line_status (line_id, name, mode_name, operators, statuses, source) \
             VALUES \
                ('TEST-AGG', 'test aggregator line', 'national-rail', '{NT}', '[]', 'aggregator'), \
                ('TEST-TFL', 'test tfl line', 'tube', '{TfL}', '[]', 'tfl') \
             ON CONFLICT (line_id) DO UPDATE SET source = EXCLUDED.source",
        )
        .execute(&pool)
        .await
        .expect("seed fixture rows");

        let summaries = tfl_line_summaries(&pool).await.expect("tfl_line_summaries");

        sqlx::query("DELETE FROM line_status WHERE line_id IN ('TEST-AGG', 'TEST-TFL')")
            .execute(&pool)
            .await
            .expect("cleanup fixture rows");

        let ids: Vec<&str> = summaries.iter().map(|row| row.id.as_str()).collect();
        assert!(
            ids.contains(&"TEST-TFL"),
            "a TfL-owned row should be listed"
        );
        assert!(
            !ids.contains(&"TEST-AGG"),
            "the catalogue already lists aggregator lines"
        );

        let tfl = summaries.iter().find(|row| row.id == "TEST-TFL").unwrap();
        assert_eq!(tfl.mode_name, "tube");
        assert_eq!(tfl.name, "test tfl line");
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                daily_stats_for_range -- --ignored --test-threads=1`"]
    async fn daily_stats_for_range_filters_orders_and_handles_unknown_lines() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        sqlx::query(
            "INSERT INTO line_status_daily_stats \
                (line_id, day, sample_cycles, total, delayed, cancelled, skipped, running_count, delay_minutes_sum) \
             VALUES \
                ('TEST-STATS', '2026-08-01', 10, 100, 5, 1, 2, 97, 120.0), \
                ('TEST-STATS', '2026-08-03', 12, 110, 6, 0, 1, 109, 90.0), \
                ('TEST-STATS', '2026-08-02', 8, 90, 4, 2, 0, 88, 60.0), \
                ('TEST-STATS', '2026-07-31', 5, 50, 1, 0, 0, 50, 10.0) \
             ON CONFLICT (line_id, day) DO UPDATE SET total = EXCLUDED.total",
        )
        .execute(&pool)
        .await
        .expect("seed fixture rows");

        let from = chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let to = chrono::NaiveDate::from_ymd_opt(2026, 8, 3).unwrap();
        let rows = daily_stats_for_range(&pool, "TEST-STATS", from, to)
            .await
            .expect("daily_stats_for_range");

        sqlx::query("DELETE FROM line_status_daily_stats WHERE line_id = 'TEST-STATS'")
            .execute(&pool)
            .await
            .expect("cleanup fixture rows");

        // 2026-07-31 falls outside [from, to] and must be excluded.
        assert_eq!(rows.len(), 3, "row outside the range should be excluded");
        let days: Vec<chrono::NaiveDate> = rows.iter().map(|r| r.day).collect();
        assert_eq!(
            days,
            vec![
                chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap(),
                chrono::NaiveDate::from_ymd_opt(2026, 8, 2).unwrap(),
                chrono::NaiveDate::from_ymd_opt(2026, 8, 3).unwrap(),
            ],
            "rows should be ordered ascending by day"
        );

        let unknown = daily_stats_for_range(&pool, "TEST-STATS-UNKNOWN", from, to)
            .await
            .expect("daily_stats_for_range for an unknown line_id");
        assert!(
            unknown.is_empty(),
            "unknown line_id should return an empty vec, not an error"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                half_hourly_stats_for_range_filters_orders_and_handles_unknown_lines -- --ignored --test-threads=1` \
                against docker compose's postgres"]
    async fn half_hourly_stats_for_range_filters_orders_and_handles_unknown_lines() {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");
        const LINE_ID: &str = "TEST-HALF-HOURLY-RANGE";

        sqlx::query("DELETE FROM line_status_half_hourly_stats WHERE line_id = $1")
            .bind(LINE_ID)
            .execute(&pool)
            .await
            .unwrap();

        let h1: chrono::DateTime<chrono::Utc> = "2026-08-31T12:00:00Z".parse().unwrap();
        let h2: chrono::DateTime<chrono::Utc> = "2026-08-31T14:30:00Z".parse().unwrap();
        let out_of_range: chrono::DateTime<chrono::Utc> = "2026-08-28T00:00:00Z".parse().unwrap();

        sqlx::query(
            "INSERT INTO line_status_half_hourly_stats (line_id, half_hour_start, sample_cycles, total) VALUES \
                ($1, $2, 1, 5), ($1, $3, 1, 3), ($1, $4, 1, 99)",
        )
        .bind(LINE_ID).bind(h2).bind(h1).bind(out_of_range) // inserted out of order on purpose
        .execute(&pool).await.expect("seed rows");

        let rows = half_hourly_stats_for_range(
            &pool,
            LINE_ID,
            "2026-08-31T00:00:00Z".parse().unwrap(),
            "2026-09-01T00:00:00Z".parse().unwrap(),
        )
        .await
        .expect("half_hourly_stats_for_range");

        sqlx::query("DELETE FROM line_status_half_hourly_stats WHERE line_id = $1")
            .bind(LINE_ID)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(rows.len(), 2, "the out-of-range row must be excluded");
        assert_eq!(
            rows[0].half_hour_start, h1,
            "results must be ordered ascending by half_hour_start"
        );
        assert_eq!(rows[1].half_hour_start, h2);

        let unknown = half_hourly_stats_for_range(
            &pool,
            "TEST-HALF-HOURLY-RANGE-UNKNOWN",
            "2026-08-31T00:00:00Z".parse().unwrap(),
            "2026-09-01T00:00:00Z".parse().unwrap(),
        )
        .await
        .expect("half_hourly_stats_for_range for an unknown line_id");
        assert!(unknown.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                sub_daily_stats_for_range_groups_half_hourly_rows_into_hourly_buckets -- --ignored --test-threads=1` \
                against docker compose's postgres"]
    // `allow`, not `expect`: clippy 1.99's `float_cmp` no longer fires
    // here, but older toolchains' does (workspace Cargo.toml).
    #[allow(
        clippy::float_cmp,
        reason = "sums of whole-number minutes are exact in f64"
    )]
    async fn sub_daily_stats_for_range_groups_half_hourly_rows_into_hourly_buckets() {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");
        const LINE_ID: &str = "TEST-SUB-DAILY-HOURLY";

        sqlx::query("DELETE FROM line_status_half_hourly_stats WHERE line_id = $1")
            .bind(LINE_ID)
            .execute(&pool)
            .await
            .unwrap();

        // Two half-hourly rows in the same 1-hour bucket (12:00, 12:30), one in
        // the next hour (13:00) -- summed columns must add losslessly
        // (Correction 4 of the design spec).
        sqlx::query(
            "INSERT INTO line_status_half_hourly_stats
                (line_id, half_hour_start, sample_cycles, total, delayed, cancelled, skipped, running_count, delay_minutes_sum)
             VALUES
                ($1, '2026-08-31T12:00:00Z', 10, 100, 10, 2, 1, 98, 50.0),
                ($1, '2026-08-31T12:30:00Z', 12, 120, 12, 0, 2, 118, 60.0),
                ($1, '2026-08-31T13:00:00Z', 5, 50, 5, 1, 0, 49, 20.0)",
        )
        .bind(LINE_ID)
        .execute(&pool)
        .await
        .expect("seed fixture rows");

        let rows = sub_daily_stats_for_range(
            &pool,
            LINE_ID,
            "2026-08-31T00:00:00Z".parse().unwrap(),
            "2026-09-01T00:00:00Z".parse().unwrap(),
            60,
        )
        .await
        .expect("sub_daily_stats_for_range");

        sqlx::query("DELETE FROM line_status_half_hourly_stats WHERE line_id = $1")
            .bind(LINE_ID)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(
            rows.len(),
            2,
            "two hourly buckets: 12:00-13:00 and 13:00-14:00"
        );
        assert_eq!(
            rows[0].half_hour_start,
            "2026-08-31T12:00:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
        assert_eq!(
            rows[0].sample_cycles, 22,
            "10 + 12, the two half-hour rows binned into the same hour"
        );
        assert_eq!(rows[0].total, 220);
        assert_eq!(rows[0].delayed, 22);
        assert_eq!(rows[0].delay_minutes_sum, 110.0);
        assert_eq!(
            rows[1].half_hour_start,
            "2026-08-31T13:00:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
        assert_eq!(rows[1].sample_cycles, 5);
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                sub_daily_stats_for_range_with_360_minute_buckets_groups_six_hours_together -- --ignored --test-threads=1` \
                against docker compose's postgres"]
    async fn sub_daily_stats_for_range_with_360_minute_buckets_groups_six_hours_together() {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");
        const LINE_ID: &str = "TEST-SUB-DAILY-SIX-HOURLY";

        sqlx::query("DELETE FROM line_status_half_hourly_stats WHERE line_id = $1")
            .bind(LINE_ID)
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO line_status_half_hourly_stats (line_id, half_hour_start, sample_cycles, total) VALUES
                ($1, '2026-08-31T00:00:00Z', 1, 10),
                ($1, '2026-08-31T05:30:00Z', 1, 10),
                ($1, '2026-08-31T06:00:00Z', 1, 10)",
        )
        .bind(LINE_ID)
        .execute(&pool)
        .await
        .expect("seed fixture rows");

        let rows = sub_daily_stats_for_range(
            &pool,
            LINE_ID,
            "2026-08-31T00:00:00Z".parse().unwrap(),
            "2026-09-01T00:00:00Z".parse().unwrap(),
            360,
        )
        .await
        .expect("sub_daily_stats_for_range");

        sqlx::query("DELETE FROM line_status_half_hourly_stats WHERE line_id = $1")
            .bind(LINE_ID)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(
            rows.len(),
            2,
            "00:00-06:00 and 06:00-12:00 six-hour buckets"
        );
        assert_eq!(
            rows[0].sample_cycles, 2,
            "the 00:00 and 05:30 rows both fall in the first six-hour bucket"
        );
        assert_eq!(rows[1].sample_cycles, 1);
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                daily_stats_for_range_multi -- --ignored --test-threads=1`"]
    // `allow`, not `expect`: clippy 1.99's `float_cmp` no longer fires
    // here, but older toolchains' does (workspace Cargo.toml).
    #[allow(
        clippy::float_cmp,
        reason = "sums of whole-number minutes are exact in f64"
    )]
    async fn daily_stats_for_range_multi_sums_across_lines_and_excludes_others() {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        sqlx::query(
            "INSERT INTO line_status_daily_stats \
                (line_id, day, sample_cycles, total, delayed, cancelled, skipped, running_count, delay_minutes_sum) \
             VALUES \
                ('TEST-MULTI-A', '2026-08-01', 10, 100, 5, 1, 2, 97, 120.0), \
                ('TEST-MULTI-B', '2026-08-01', 8, 80, 3, 0, 1, 79, 60.0), \
                ('TEST-MULTI-OTHER', '2026-08-01', 20, 200, 20, 20, 20, 160, 500.0) \
             ON CONFLICT (line_id, day) DO UPDATE SET total = EXCLUDED.total",
        )
        .execute(&pool)
        .await
        .expect("seed fixture rows");

        let from = chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let to = chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let line_ids = vec!["TEST-MULTI-A".to_string(), "TEST-MULTI-B".to_string()];
        let rows = daily_stats_for_range_multi(&pool, &line_ids, from, to)
            .await
            .expect("daily_stats_for_range_multi");

        sqlx::query("DELETE FROM line_status_daily_stats WHERE line_id LIKE 'TEST-MULTI-%'")
            .execute(&pool)
            .await
            .expect("cleanup fixture rows");

        assert_eq!(
            rows.len(),
            1,
            "one row per day, not one per contributing line"
        );
        let row = &rows[0];
        assert_eq!(row.total, 180, "100 + 80, TEST-MULTI-OTHER excluded");
        assert_eq!(row.delayed, 8);
        // sample_cycles is normalized to the average per contributing line,
        // not a raw sum (Finding 1 of the Phase 4 final-review pass): both
        // TEST-MULTI-A and TEST-MULTI-B have a row for this day, so
        // COUNT(*) = 2, and (10 + 8) / 2 = 9 -- not the raw sum, 18.
        assert_eq!(row.sample_cycles, 9);
        assert_eq!(row.delay_minutes_sum, 180.0);
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                daily_stats_for_range_multi_an_empty_line_id_set -- --ignored --test-threads=1`"]
    async fn daily_stats_for_range_multi_an_empty_line_id_set_returns_empty_not_an_error() {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let from = chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let to = chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        let rows = daily_stats_for_range_multi(&pool, &[], from, to)
            .await
            .expect("daily_stats_for_range_multi with no line ids");
        assert!(rows.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                half_hourly_stats_for_range_multi -- --ignored --test-threads=1`"]
    async fn half_hourly_stats_for_range_multi_sums_across_lines() {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let bucket: chrono::DateTime<chrono::Utc> = "2026-08-01T12:00:00Z".parse().unwrap();
        sqlx::query(
            "INSERT INTO line_status_half_hourly_stats \
                (line_id, half_hour_start, sample_cycles, total, delayed, cancelled, skipped, running_count, delay_minutes_sum) \
             VALUES \
                ('TEST-HH-MULTI-A', $1, 5, 50, 2, 0, 1, 49, 30.0), \
                ('TEST-HH-MULTI-B', $1, 4, 40, 1, 0, 0, 40, 10.0) \
             ON CONFLICT (line_id, half_hour_start) DO UPDATE SET total = EXCLUDED.total",
        )
        .bind(bucket)
        .execute(&pool)
        .await
        .expect("seed fixture rows");

        let line_ids = vec!["TEST-HH-MULTI-A".to_string(), "TEST-HH-MULTI-B".to_string()];
        let rows = half_hourly_stats_for_range_multi(
            &pool,
            &line_ids,
            bucket - chrono::Duration::minutes(30),
            bucket + chrono::Duration::minutes(30),
        )
        .await
        .expect("half_hourly_stats_for_range_multi");

        sqlx::query(
            "DELETE FROM line_status_half_hourly_stats WHERE line_id LIKE 'TEST-HH-MULTI-%'",
        )
        .execute(&pool)
        .await
        .expect("cleanup fixture rows");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].total, 90);
        assert_eq!(rows[0].delayed, 3);
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                sub_daily_stats_for_range_multi -- --ignored --test-threads=1`"]
    async fn sub_daily_stats_for_range_multi_groups_by_bucket_and_sums_across_lines() {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let first: chrono::DateTime<chrono::Utc> = "2026-08-01T12:00:00Z".parse().unwrap();
        let second: chrono::DateTime<chrono::Utc> = "2026-08-01T12:30:00Z".parse().unwrap();
        sqlx::query(
            "INSERT INTO line_status_half_hourly_stats \
                (line_id, half_hour_start, sample_cycles, total, delayed, cancelled, skipped, running_count, delay_minutes_sum) \
             VALUES \
                ('TEST-SUBDAY-MULTI-A', $1, 5, 50, 2, 0, 1, 49, 30.0), \
                ('TEST-SUBDAY-MULTI-B', $2, 4, 40, 1, 0, 0, 40, 10.0) \
             ON CONFLICT (line_id, half_hour_start) DO UPDATE SET total = EXCLUDED.total",
        )
        .bind(first)
        .bind(second)
        .execute(&pool)
        .await
        .expect("seed fixture rows");

        let line_ids = vec![
            "TEST-SUBDAY-MULTI-A".to_string(),
            "TEST-SUBDAY-MULTI-B".to_string(),
        ];
        let rows = sub_daily_stats_for_range_multi(
            &pool,
            &line_ids,
            first - chrono::Duration::minutes(30),
            second + chrono::Duration::minutes(30),
            60,
        )
        .await
        .expect("sub_daily_stats_for_range_multi");

        sqlx::query(
            "DELETE FROM line_status_half_hourly_stats WHERE line_id LIKE 'TEST-SUBDAY-MULTI-%'",
        )
        .execute(&pool)
        .await
        .expect("cleanup fixture rows");

        // Both half-hourly rows fall in the same 1-hour bucket (12:00-13:00) --
        // one combined row, both lines' contributions summed together.
        assert_eq!(rows.len(), 1, "both rows fall in the same 1-hour bucket");
        assert_eq!(rows[0].total, 90);
        assert_eq!(rows[0].delayed, 3);
    }
}

#[cfg(test)]
mod incident_query_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    async fn test_pool() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api incident_by_id -- --ignored --test-threads=1`"]
    async fn incident_by_id_finds_a_seeded_row_and_none_for_an_unknown_id() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO incidents (incident_id, summary, description, operators, affected_stations, priority) \
             VALUES ('TEST-INC-1', 'Signal failure', 'Delays expected', '{VT}', '{WOK}', 3) \
             ON CONFLICT (incident_id) DO UPDATE SET summary = EXCLUDED.summary",
        )
        .execute(&pool)
        .await
        .expect("seed fixture row");

        let found = incident_by_id(&pool, "TEST-INC-1")
            .await
            .expect("query")
            .expect("row should exist");
        assert_eq!(found.summary, "Signal failure");
        assert_eq!(found.affected_stations, vec!["WOK".to_string()]);

        let missing = incident_by_id(&pool, "TEST-INC-DOES-NOT-EXIST")
            .await
            .expect("query");
        assert!(missing.is_none());

        sqlx::query("DELETE FROM incidents WHERE incident_id = 'TEST-INC-1'")
            .execute(&pool)
            .await
            .expect("cleanup");
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api incident_history_for_id -- --ignored --test-threads=1`"]
    async fn incident_history_for_id_is_ordered_newest_first_and_empty_for_an_unknown_id() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO incident_history (incident_id, summary, description, operators, affected_stations, \
                                             priority, is_planned, recorded_at) \
             VALUES \
                ('TEST-INC-2', 'v1', 'd', '{}', '{}', 1, false, NOW() - INTERVAL '1 hour'), \
                ('TEST-INC-2', 'v2', 'd', '{}', '{}', 2, false, NOW())",
        )
        .execute(&pool)
        .await
        .expect("seed fixture rows");

        let history = incident_history_for_id(&pool, "TEST-INC-2")
            .await
            .expect("query");
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].summary, "v2", "newest snapshot should be first");
        assert_eq!(history[1].summary, "v1");

        let empty = incident_history_for_id(&pool, "TEST-INC-DOES-NOT-EXIST")
            .await
            .expect("query");
        assert!(empty.is_empty());

        sqlx::query("DELETE FROM incident_history WHERE incident_id = 'TEST-INC-2'")
            .execute(&pool)
            .await
            .expect("cleanup");
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api lines_currently_reporting_incident -- --ignored --test-threads=1`"]
    async fn lines_currently_reporting_incident_matches_only_the_exact_jsonb_source_string() {
        // The concrete regression test for Correction 2: this must match a
        // real `knowledgebase-incident-*` source and must NOT false-positive
        // against an `ldbws-sampling`/`tfl-line-status-*` row, nor against
        // the unrelated `line_status.source` COLUMN (set to 'tfl' on the
        // second fixture row here, deliberately, to prove the query reaches
        // into the JSONB and not that column).
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO line_status (line_id, name, mode_name, operators, statuses, source) VALUES \
                ('TEST-LINE-A', 'Test Line A', 'national-rail', '{VT}', \
                 '[{\"severity\":9,\"reason\":\"x\",\"validity\":{\"from_date\":\"2026-01-01T00:00:00Z\",\"to_date\":null,\"is_now\":true}, \
                    \"data_quality\":\"knowledgebase\",\"disruption\":{\"category\":\"RealTime\",\"description\":\"x\", \
                    \"affected_stops\":[],\"affected_routes\":[],\"source\":\"knowledgebase-incident-TEST-INC-3\"}}]', \
                 'aggregator'), \
                ('TEST-LINE-B', 'Test Line B', 'tube', '{TfL}', \
                 '[{\"severity\":9,\"reason\":\"x\",\"validity\":{\"from_date\":\"2026-01-01T00:00:00Z\",\"to_date\":null,\"is_now\":true}, \
                    \"data_quality\":\"tfl\",\"disruption\":{\"category\":\"RealTime\",\"description\":\"x\", \
                    \"affected_stops\":[],\"affected_routes\":[],\"source\":\"tfl-line-status-TEST-LINE-B\"}}]', \
                 'tfl') \
             ON CONFLICT (line_id) DO UPDATE SET statuses = EXCLUDED.statuses, source = EXCLUDED.source",
        )
        .execute(&pool)
        .await
        .expect("seed fixture rows");

        let matches =
            lines_currently_reporting_incident(&pool, "knowledgebase-incident-TEST-INC-3")
                .await
                .expect("query");
        let ids: Vec<&str> = matches.iter().map(|r| r.line_id.as_str()).collect();
        assert!(ids.contains(&"TEST-LINE-A"));
        assert!(
            !ids.contains(&"TEST-LINE-B"),
            "must not match the unrelated tfl-line-status-* source"
        );

        let no_match = lines_currently_reporting_incident(&pool, "ldbws-sampling")
            .await
            .expect("query");
        assert!(
            no_match
                .iter()
                .all(|r| r.line_id != "TEST-LINE-A" && r.line_id != "TEST-LINE-B"),
            "the shared 'ldbws-sampling' literal must never match a real incident lookup"
        );

        sqlx::query("DELETE FROM line_status WHERE line_id IN ('TEST-LINE-A', 'TEST-LINE-B')")
            .execute(&pool)
            .await
            .expect("cleanup");
    }
}

/// DB-gated tests for `list_stanox_crs_for_crs`/`crs_for_tiploc` (Task 5 of
/// docs/superpowers/plans/2026-09-05-schedule-first-train-tracking-plan.md).
/// Named and shaped like `schedule_feed_ingest_query_tests` above --
/// this file's own local convention for grouping one query area's
/// DB-gated tests, rather than `train_tracking.rs`'s `db_tests` shape --
/// so this file's own test-module naming stays internally consistent.
#[cfg(test)]
mod stanox_crs_lookup_query_tests {
    use super::*;
    use ds_store::test_support::connect as test_pool;

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                upsert_fixed_links -- --ignored --test-threads=1`"]
    async fn upsert_fixed_links_replaces_the_whole_table_each_call() {
        let pool = test_pool().await;
        // `upsert_fixed_links` diffs against the WHOLE table, so everything
        // runs inside one transaction that is rolled back: real fixed links
        // in the database this runs against are never touched.
        let mut tx = pool.begin().await.expect("begin");
        let first = vec![common::FixedLinkRecord {
            mode: "TUBE".to_string(),
            from_crs: "9EU".to_string(),
            to_crs: "9KG".to_string(),
            minutes: 5,
            valid_from: "0500".to_string(),
            valid_to: "2359".to_string(),
            days_mask: "1111100".to_string(),
            source_sequence: 1,
        }];
        upsert_fixed_links(&mut *tx, &first)
            .await
            .expect("first publish");
        let after_first = list_fixed_links_from_crs(&mut *tx, "9EU")
            .await
            .expect("read back");
        assert_eq!(after_first.len(), 1);

        let second = vec![common::FixedLinkRecord {
            mode: "TRANSFER".to_string(),
            from_crs: "9EU".to_string(),
            to_crs: "9ST".to_string(),
            minutes: 15,
            valid_from: "0000".to_string(),
            valid_to: "2359".to_string(),
            days_mask: "1111111".to_string(),
            source_sequence: 2,
        }];
        upsert_fixed_links(&mut *tx, &second)
            .await
            .expect("second publish replaces");
        let after_second = list_fixed_links_from_crs(&mut *tx, "9EU")
            .await
            .expect("read back");
        assert_eq!(
            after_second.len(),
            1,
            "the first cycle's 9EU->9KG row must be gone -- this is a full replace, not an upsert"
        );
        assert_eq!(after_second[0].to_crs, "9ST");
        tx.rollback().await.expect("rollback");
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                upsert_fixed_links -- --ignored --test-threads=1`"]
    async fn upsert_fixed_links_with_an_empty_batch_does_not_wipe_the_table() {
        // Guards the one way a DELETE-then-INSERT upsert can destroy real
        // data that a per-row ON CONFLICT loop never could: a call that
        // carries no rows at all must be a no-op, NOT "delete every fixed
        // link this app knows about" -- same posture and same reason as
        // `upsert_with_an_empty_batch_does_not_wipe_the_day` (schedule_destination_departures)
        // and `upsert_schedule_calling_points_full`'s own guard.
        let pool = test_pool().await;
        // `upsert_fixed_links` diffs against the WHOLE table, so everything
        // runs inside one transaction that is rolled back: real fixed links
        // in the database this runs against are never touched.
        let mut tx = pool.begin().await.expect("begin");
        let seeded = vec![common::FixedLinkRecord {
            mode: "TUBE".to_string(),
            from_crs: "9EU".to_string(),
            to_crs: "9KG".to_string(),
            minutes: 5,
            valid_from: "0500".to_string(),
            valid_to: "2359".to_string(),
            days_mask: "1111100".to_string(),
            source_sequence: 1,
        }];
        upsert_fixed_links(&mut *tx, &seeded)
            .await
            .expect("seed a real row");

        let upserted = upsert_fixed_links(&mut *tx, &[])
            .await
            .expect("an empty batch must not error");
        assert_eq!(upserted, 0);

        let after_empty = list_fixed_links_from_crs(&mut *tx, "9EU")
            .await
            .expect("read back");
        assert_eq!(
            after_empty.len(),
            1,
            "an empty batch must leave the previously-published row in place, never clear it"
        );
        tx.rollback().await.expect("rollback");
    }
}

/// Regression coverage for a Signal Box Audit Low finding: this file's
/// TIPLOC/CRS equality lookups used to disagree on case/whitespace
/// normalization -- some compared raw values, some `UPPER`-only, and
/// `crs_for_tiploc`/`crs_for_tiplocs_batch` already did `UPPER`+`TRIM` --
/// so two functions that both claimed to resolve "the same" CRS could
/// silently return different answers for the identical lowercase input
/// depending on which one a caller happened to call. Every lookup in this
/// file now normalizes its input with `normalize_code` (see
/// `list_stanox_crs_for_crs`'s doc comment for the full list); these
/// tests seed one row and prove that two lookups which previously
/// disagreed -- `latest_station_sample` (used to compare with a raw `=`)
/// and `list_stanox_crs_for_crs` (already `UPPER`-only) -- now both
/// resolve the same lowercase/whitespace-padded input.
#[cfg(test)]
mod crs_tiploc_normalization_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    async fn test_pool() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                latest_station_sample_and_list_stanox_crs_for_crs_agree_on_a_lowercase_query \
                -- --ignored --test-threads=1`"]
    async fn latest_station_sample_and_list_stanox_crs_for_crs_agree_on_a_lowercase_query() {
        let pool = test_pool().await;

        sqlx::query(
            "INSERT INTO stanox_crs (stanox, crs, tiploc, station_name, source_sequence, change_time_minutes, updated_at) \
             VALUES ('TEST-NORM-STANOX', 'ZNM', 'TESTNORM', 'TEST NORMALIZATION STATION', 1, NULL, NOW()) \
             ON CONFLICT (stanox) DO UPDATE SET crs = EXCLUDED.crs, tiploc = EXCLUDED.tiploc",
        )
        .execute(&pool)
        .await
        .expect("seed stanox_crs");

        sqlx::query(
            "INSERT INTO station_samples (crs, polled_at, departures) \
             VALUES ('ZNM', NOW(), '[]'::jsonb) \
             ON CONFLICT (crs) DO UPDATE SET departures = EXCLUDED.departures",
        )
        .execute(&pool)
        .await
        .expect("seed station_samples");

        // Before this fix, `latest_station_sample` compared with a raw
        // `=` while `list_stanox_crs_for_crs` already normalized with
        // `UPPER(...)` -- so a lowercase, whitespace-padded query like
        // this one would resolve through one lookup and silently miss
        // through the other. Both must now agree.
        let sample = latest_station_sample(&pool, "  znm  ")
            .await
            .expect("latest_station_sample");
        assert!(
            sample.is_some(),
            "latest_station_sample must resolve a lowercase, whitespace-padded CRS"
        );

        let stanox_rows = list_stanox_crs_for_crs(&pool, "  znm  ")
            .await
            .expect("list_stanox_crs_for_crs");
        assert!(
            stanox_rows.iter().any(|r| r.tiploc == "TESTNORM"),
            "list_stanox_crs_for_crs must resolve the same lowercase, whitespace-padded CRS"
        );

        sqlx::query("DELETE FROM station_samples WHERE crs = 'ZNM'")
            .execute(&pool)
            .await
            .expect("cleanup station_samples");
        sqlx::query("DELETE FROM stanox_crs WHERE stanox = 'TEST-NORM-STANOX'")
            .execute(&pool)
            .await
            .expect("cleanup stanox_crs");
    }
}

/// Tested at the query level rather than through a route harness -- same
/// posture as this file's other `*_query_tests` modules. The real SQL here
/// (an indexed range scan over the destination table's own primary key,
/// three optional predicates, a keyset cursor, and the day-scoped existence
/// probe that keeps "no publish today" and "published but nothing matched"
/// distinguishable) is exactly what needs live-database coverage;
/// `routes/trains.rs`'s handler is a thin parse/render wrapper over it.
///
/// Every test here owns a distinct `service_date` in 2099, because the
/// existence probe is day-scoped: sharing a date between tests would let
/// one test's fixture answer another's "is anything published?" question,
/// and a real service date could let PRODUCTION data answer it.
#[cfg(test)]
mod schedule_destination_departures_query_tests {
    use super::*;
    use common::time::compat::option;
    use ds_store::test_support::connect as test_pool;
    use ds_store::test_support::destination_departures::{
        delete_day, fixture_date, row, row_with_calling_point_arrival, time,
    };

    /// `fixture_date`'s sibling for once January's 31 days of distinct
    /// fixture dates run out.
    fn fixture_date_feb(day: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(2099, 2, day).expect("valid fixture date")
    }

    /// Midnight -- the lower bound that admits everything, used wherever a
    /// test is not itself about the `now`-forward boundary.
    fn any_time() -> chrono::NaiveTime {
        chrono::NaiveTime::MIN
    }

    /// [`search_schedule_calling_point_departures`] with every time bound a
    /// clock time on the service date itself (day offset 0), positionally:
    /// the shape these tests were written against.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the positional shape the tests were written against"
    )]
    async fn search_same_day(
        pool: &PgPool,
        station_crs: &str,
        service_date: chrono::NaiveDate,
        depart_from: chrono::NaiveTime,
        true_origin_crs: Option<&str>,
        stops_at: Option<&str>,
        depart_to: Option<chrono::NaiveTime>,
        arrive_from: Option<chrono::NaiveTime>,
        arrive_to: Option<chrono::NaiveTime>,
        after: Option<&CallingPointDepartureCursor>,
        limit: i64,
    ) -> Result<Option<CallingPointDeparturePage>> {
        let minutes = |time: chrono::NaiveTime| train_day_minutes(time, 0);
        search_schedule_calling_point_departures(
            pool,
            &CallingPointSearch {
                station_crs,
                service_date,
                depart_from: minutes(depart_from),
                depart_to: depart_to.map(minutes),
                true_origin_crs,
                terminates_at: None,
                stops_at,
                arrive_from: arrive_from.map(minutes),
                arrive_to: arrive_to.map(minutes),
                operators: None,
                stop_filter: None,
                across_midnight: false,
                after,
                limit,
            },
        )
        .await
    }

    /// Three trains all callable-at "RDG" (the new required search key),
    /// to two different destinations, from two different true origins --
    /// exactly what's needed to prove `origin`/`destination` are
    /// independent optional filters layered on a FIXED station, not the
    /// primary key.
    fn calling_point_fixture_rows(
        service_date: chrono::NaiveDate,
    ) -> Vec<ScheduleDestinationDeparturesRow> {
        vec![
            ScheduleDestinationDeparturesRow {
                // The one fixture row with a CIF Train Identity.
                headcode: Some("1A23".to_string()),
                ..row(
                    service_date,
                    "WAT",
                    time(8, 22),
                    "C40001",
                    "RDG",
                    Some("PAD"),
                    None,
                )
            },
            row(
                service_date,
                "WAT",
                time(10, 5),
                "C40002",
                "RDG",
                Some("SWA"),
                None,
            ),
            row(
                service_date,
                "BRI",
                time(18, 40),
                "C40003",
                "RDG",
                Some("PAD"),
                None,
            ),
        ]
    }

    async fn seed_calling_point(pool: &PgPool, service_date: chrono::NaiveDate) {
        delete_day(pool, service_date).await;
        upsert_schedule_destination_departures(pool, &calling_point_fixture_rows(service_date))
            .await
            .expect("seed calling-point fixture rows");
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_with_nothing_published_for_the_day_is_none() {
        let pool = test_pool().await;
        let date = fixture_date(21);
        delete_day(&pool, date).await;

        let result = search_same_day(
            &pool,
            "RDG",
            date,
            any_time(),
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");
        assert!(result.is_none());
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_with_no_filters_returns_every_row_for_that_station() {
        let pool = test_pool().await;
        let date = fixture_date(22);
        seed_calling_point(&pool, date).await;

        let page = search_same_day(
            &pool,
            "RDG",
            date,
            any_time(),
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search")
        .expect("the day is published");

        assert_eq!(page.departures.len(), 3);
        assert_eq!(
            page.departures[0],
            serde_json::json!({
                "uid": "C40001",
                "station_crs": "RDG",
                "destination_crs": "WAT",
                "true_origin_crs": "PAD",
                "scheduled": "08:22:00",
                "destination_arrival": null,
                "destination_arrival_day_offset": 0,
                "operator_atoc": null,
                "headcode": "1A23",
                "public_departure": null,
                "public_destination_arrival": null,
                "day_offset": 0,
                "service_date": date,
            }),
            "element shape is exactly what render::calling_point_departure_json reads"
        );
        assert_eq!(page.departures[1]["uid"], "C40002");
        // No Train Identity: an explicit null, not a missing key.
        assert!(page.departures[1]["headcode"].is_null());
        assert!(page.departures[1].get("headcode").is_some());
        assert_eq!(page.departures[2]["uid"], "C40003");

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_only_returns_rows_for_the_requested_station() {
        let pool = test_pool().await;
        let date = fixture_date(23);
        delete_day(&pool, date).await;
        upsert_schedule_destination_departures(
            &pool,
            &[
                row(date, "WAT", time(8, 0), "C50001", "RDG", None, None),
                row(date, "WAT", time(8, 5), "C50002", "SLO", None, None),
            ],
        )
        .await
        .expect("seed two-station fixture");

        let page = search_same_day(
            &pool,
            "RDG",
            date,
            any_time(),
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search")
        .expect("the day is published");

        assert_eq!(page.departures.len(), 1);
        assert_eq!(page.departures[0]["uid"], "C50001");

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_filters_by_true_origin_independent_of_stops_at() {
        let pool = test_pool().await;
        let date = fixture_date(24);
        seed_calling_point(&pool, date).await;

        let page = search_same_day(
            &pool,
            "RDG",
            date,
            any_time(),
            Some("PAD"),
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search")
        .expect("the day is published");

        let uids: Vec<&str> = page
            .departures
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect();
        assert_eq!(
            uids,
            vec!["C40001", "C40003"],
            "PAD-origin filter matches trains to TWO different destinations"
        );

        delete_day(&pool, date).await;
    }

    /// Four trains, each contributing MULTIPLE rows (one per
    /// departure-bearing calling point) sharing one `train_uid`, unlike
    /// `calling_point_fixture_rows` above (one row per schedule, only ever
    /// useful for `origin`/time-range coverage). C41001 calls RDG, OXF and
    /// DID; C41002 calls RDG only (discriminates a plain "calls at OXF"
    /// membership test from a bare "shares a `train_uid`" one); C41003 calls
    /// RDG and OXF but not DID; C41004 calls RDG and OXF too, but from a
    /// DIFFERENT true origin (PAD, not RDG), to prove `stops_at` and
    /// `origin` are independent filters.
    fn stops_at_fixture_rows(
        service_date: chrono::NaiveDate,
    ) -> Vec<ScheduleDestinationDeparturesRow> {
        vec![
            row(
                service_date,
                "BHM",
                time(8, 0),
                "C41001",
                "RDG",
                Some("RDG"),
                None,
            ),
            row(
                service_date,
                "BHM",
                time(8, 20),
                "C41001",
                "OXF",
                Some("RDG"),
                None,
            ),
            row(
                service_date,
                "BHM",
                time(8, 40),
                "C41001",
                "DID",
                Some("RDG"),
                None,
            ),
            row(
                service_date,
                "BHM",
                time(9, 0),
                "C41002",
                "RDG",
                Some("RDG"),
                None,
            ),
            row(
                service_date,
                "BHM",
                time(10, 0),
                "C41003",
                "RDG",
                Some("RDG"),
                None,
            ),
            row(
                service_date,
                "BHM",
                time(10, 20),
                "C41003",
                "OXF",
                Some("RDG"),
                None,
            ),
            row(
                service_date,
                "BHM",
                time(11, 0),
                "C41004",
                "RDG",
                Some("PAD"),
                None,
            ),
            row(
                service_date,
                "BHM",
                time(11, 20),
                "C41004",
                "OXF",
                Some("PAD"),
                None,
            ),
        ]
    }

    async fn seed_stops_at(pool: &PgPool, service_date: chrono::NaiveDate) {
        delete_day(pool, service_date).await;
        upsert_schedule_destination_departures(pool, &stops_at_fixture_rows(service_date))
            .await
            .expect("seed stops_at fixture rows");
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stops_at_matches_any_train_calling_there() {
        let pool = test_pool().await;
        let date = fixture_date(26);
        seed_stops_at(&pool, date).await;

        let page = search_same_day(
            &pool,
            "RDG",
            date,
            any_time(),
            None,
            Some("OXF"),
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search")
        .expect("the day is published");

        let mut uids: Vec<&str> = page
            .departures
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect();
        uids.sort_unstable();
        assert_eq!(
            uids,
            vec!["C41001", "C41003", "C41004"],
            "stops_at matches every train calling there, regardless of true origin"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_combines_true_origin_and_stops_at_filters() {
        let pool = test_pool().await;
        let date = fixture_date_feb(3);
        seed_stops_at(&pool, date).await;

        let page = search_same_day(
            &pool,
            "RDG",
            date,
            any_time(),
            Some("RDG"),
            Some("OXF"),
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search")
        .expect("the day is published");

        let mut uids: Vec<&str> = page
            .departures
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect();
        uids.sort_unstable();
        assert_eq!(
            uids,
            vec!["C41001", "C41003"],
            "true_origin=RDG excludes C41004 (true origin PAD) even though it also calls OXF"
        );

        delete_day(&pool, date).await;
    }

    /// Six WAT-departing schedules built to pull "calls at WAT again"
    /// apart from "departs WAT", which the unfixed `stops_at` could not
    /// tell apart at all:
    ///
    /// * `L82877` -- the loop. Waterloo 07:27 round via Clapham Junction,
    ///   Kingston and Richmond, TERMINATING back at Waterloo 08:46. Its
    ///   second Waterloo call is arrival-only and therefore has NO row of
    ///   its own here; `destination_crs` is the only place it exists. The
    ///   real shape of South Western Railway train L82877/2026-09-14.
    /// * `P00001` -- the ordinary point-to-point control. Waterloo 07:30
    ///   to Southampton via Clapham Junction and Woking; never returns.
    /// * `L99999` -- the THROUGH-loop, and the sharpest fixture here. It
    ///   departs Waterloo three times (09:00, 09:45, 10:30) and then
    ///   carries on to Southampton, so its first two Waterloo departures
    ///   come back and its LAST one does not. A rule that merely excluded
    ///   the searched row itself would wrongly return all three.
    /// * `O11111` -- an overnight loop: Waterloo 23:40, Surbiton 00:10 and
    ///   back at Waterloo 00:50, the last two after midnight
    ///   (`day_offset` 1). Its return call carries a SMALLER clock time
    ///   than its departure, so only an ordering that reads
    ///   `(day_offset, scheduled)` rather than `scheduled` alone finds it.
    /// * `X50000` -- a schedule with exactly ONE departure-bearing calling
    ///   point (Waterloo 06:00, terminating Southampton): the degenerate
    ///   case where the searched row is the schedule's whole presence in
    ///   this table, so the `EXISTS` has nothing left to consider at all.
    /// * `N00000` -- Waterloo 05:00 to Southampton via Fleet, with NO
    ///   booked arrival at its terminus (`destination_arrival` NULL): the
    ///   row a terminus-matched `stops_at` matches but an arrival bound
    ///   cannot keep.
    ///
    /// Clapham Junction appears in two schedules and is the true origin of
    /// neither -- it is what proves the ordering rule is keyed on the
    /// calling point the SEARCH is anchored at, not on the schedule's true
    /// origin. It also doubles (2026-09-22) as the fixture for the ordering
    /// rule's other direction: both schedules call WAT BEFORE CLJ, so
    /// `station=CLJ&stops_at=WAT` now has to exclude them, exactly as
    /// `station=WAT&stops_at=WAT` already excluded a WAT call that never
    /// comes back.
    fn loop_fixture_rows(service_date: chrono::NaiveDate) -> Vec<ScheduleDestinationDeparturesRow> {
        // Each call is (crs, booked departure, day_offset, this call's own
        // booked arrival).
        type Call = (&'static str, (u32, u32), i16, Option<(u32, u32)>);
        // Each schedule is (train_uid, true_origin_crs, destination_arrival,
        // calls).
        type Schedule = (
            &'static str,
            &'static str,
            Option<(u32, u32)>,
            &'static [Call],
        );
        let schedules: &[Schedule] = &[
            (
                "L82877",
                "WAT",
                Some((8, 46)),
                &[
                    ("WAT", (7, 27), 0, None),
                    ("CLJ", (7, 40), 0, Some((7, 38))),
                    ("KNG", (7, 58), 0, Some((7, 56))),
                    ("RMD", (8, 20), 0, Some((8, 18))),
                ],
            ),
            (
                "P00001",
                "SOU",
                Some((8, 50)),
                &[
                    ("WAT", (7, 30), 0, None),
                    ("CLJ", (7, 55), 0, Some((7, 53))),
                    ("WOK", (8, 10), 0, Some((8, 8))),
                ],
            ),
            (
                "L99999",
                "SOU",
                Some((11, 0)),
                &[
                    ("WAT", (9, 0), 0, None),
                    ("SUR", (9, 20), 0, Some((9, 18))),
                    ("WAT", (9, 45), 0, Some((9, 43))),
                    ("RMD", (10, 5), 0, Some((10, 3))),
                    ("WAT", (10, 30), 0, Some((10, 28))),
                ],
            ),
            (
                "O11111",
                "SOU",
                Some((1, 30)),
                &[
                    ("WAT", (23, 40), 0, None),
                    ("SUR", (0, 10), 1, Some((0, 8))),
                    ("WAT", (0, 50), 1, Some((0, 48))),
                ],
            ),
            ("X50000", "SOU", Some((6, 40)), &[("WAT", (6, 0), 0, None)]),
            (
                "N00000",
                "SOU",
                None,
                &[("WAT", (5, 0), 0, None), ("FLE", (5, 30), 0, Some((5, 28)))],
            ),
        ];

        schedules
            .iter()
            .flat_map(|(train_uid, destination_crs, destination_arrival, calls)| {
                calls.iter().map(
                    move |(origin_crs, (hour, minute), day_offset, calling_point_arrival)| {
                        ScheduleDestinationDeparturesRow {
                            service_date,
                            destination_crs: (*destination_crs).to_string(),
                            scheduled: time(*hour, *minute),
                            day_offset: *day_offset,
                            train_uid: (*train_uid).to_string(),
                            origin_crs: (*origin_crs).to_string(),
                            destination_arrival: destination_arrival.map(|(h, m)| time(h, m)),
                            // Every fixture schedule terminates on the rail
                            // day it started, except the overnight one.
                            destination_arrival_day_offset: i16::from(*train_uid == "O11111"),
                            true_origin_crs: Some("WAT".to_string()),
                            calling_point_arrival: calling_point_arrival.map(|(h, m)| time(h, m)),
                            operator_atoc: None,
                            headcode: None,
                            rsid: None,
                            ..Default::default()
                        }
                    },
                )
            })
            .collect()
    }

    async fn seed_loop(pool: &PgPool, service_date: chrono::NaiveDate) {
        delete_day(pool, service_date).await;
        upsert_schedule_destination_departures(pool, &loop_fixture_rows(service_date))
            .await
            .expect("seed loop fixture rows");
    }

    /// `(uid, HH:MM)` for every returned row, in the order the query
    /// returned them -- `uid` alone cannot express "this train matched
    /// three times, once per departure".
    fn uids_and_times(page: &CallingPointDeparturePage) -> Vec<(String, String)> {
        page.departures
            .iter()
            .map(|d| {
                (
                    d["uid"].as_str().unwrap().to_string(),
                    d["scheduled"].as_str().unwrap()[..5].to_string(),
                )
            })
            .collect()
    }

    async fn loop_search(
        pool: &PgPool,
        date: chrono::NaiveDate,
        station_crs: &str,
        stops_at: Option<&str>,
        stop_arrival_from: Option<chrono::NaiveTime>,
        stop_arrival_to: Option<chrono::NaiveTime>,
    ) -> CallingPointDeparturePage {
        search_same_day(
            pool,
            station_crs,
            date,
            any_time(),
            None,
            stops_at,
            None,
            stop_arrival_from,
            stop_arrival_to,
            None,
            100,
        )
        .await
        .expect("search")
        .expect("the day is published")
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stops_at_the_searched_station_finds_only_loop_services() {
        // THE BUG. `station=WAT&stops_at=WAT` used to return every train
        // out of Waterloo -- the searched row is a member of its own
        // calling-point list, so the `EXISTS` was true by construction and
        // the result set was byte-identical to supplying no `stops_at` at
        // all. It must instead mean "comes back to Waterloo".
        //
        // What must match, and why each one is here:
        //   L82877 07:27 -- the loop, whose return call is its TERMINUS
        //                   and so reachable only as `destination_crs`.
        //   L99999 09:00 -- a later WAT call exists (09:45, and 10:30).
        //   L99999 09:45 -- a later WAT call exists (10:30).
        //   O11111 23:40 -- its later WAT call is at 00:50 the NEXT day,
        //                   an EARLIER clock time; only a
        //                   (day_offset, scheduled) ordering sees it.
        // What must not, and why:
        //   L99999 10:30 -- three WAT departures, but this last one never
        //                   comes back. "Some OTHER WAT row exists" would
        //                   wrongly keep it.
        //   O11111 00:50 -- likewise the overnight loop's final WAT call.
        //   P00001 07:30 -- the ordinary point-to-point control.
        //   X50000 06:00 -- one calling point in total.
        //   N00000 05:00 -- calls WAT once, terminates elsewhere.
        // Ordered by clock time, as this query has always ordered.
        let pool = test_pool().await;
        let date = fixture_date_feb(4);
        seed_loop(&pool, date).await;

        let page = loop_search(&pool, date, "WAT", Some("WAT"), None, None).await;

        assert_eq!(
            uids_and_times(&page),
            vec![
                ("L82877".to_string(), "07:27".to_string()),
                ("L99999".to_string(), "09:00".to_string()),
                ("L99999".to_string(), "09:45".to_string()),
                ("O11111".to_string(), "23:40".to_string()),
            ],
            "only departures the working actually comes BACK from may match"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stops_at_pages_a_loop_match_yielding_several_rows_per_train() {
        // The loop filter is the first thing that routinely returns several
        // rows for ONE train_uid, so the keyset cursor is worth re-pinning
        // under it: `(scheduled, train_uid)` stays a total order because
        // `origin_crs` is fixed per query, and L99999's two matching
        // departures must land on different pages without repeating or
        // dropping either.
        let pool = test_pool().await;
        let date = fixture_date_feb(10);
        seed_loop(&pool, date).await;

        let first = search_same_day(
            &pool,
            "WAT",
            date,
            any_time(),
            None,
            Some("WAT"),
            None,
            None,
            None,
            None,
            2,
        )
        .await
        .expect("search")
        .expect("the day is published");
        assert_eq!(
            uids_and_times(&first),
            vec![
                ("L82877".to_string(), "07:27".to_string()),
                ("L99999".to_string(), "09:00".to_string()),
            ]
        );
        let cursor = first.next_cursor.expect("a second page exists");

        let second = search_same_day(
            &pool,
            "WAT",
            date,
            any_time(),
            None,
            Some("WAT"),
            None,
            None,
            None,
            Some(&cursor),
            2,
        )
        .await
        .expect("search")
        .expect("the day is published");
        assert_eq!(
            uids_and_times(&second),
            vec![
                ("L99999".to_string(), "09:45".to_string()),
                ("O11111".to_string(), "23:40".to_string()),
            ],
            "the cursor resumes mid-train without repeating L99999's first matching departure"
        );
        assert!(
            second.next_cursor.is_none(),
            "four matches over two pages of two is exactly the last page"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stops_at_never_matches_on_the_searched_calling_point_itself() {
        // The same "must come later" rule, checked where the searched
        // station is NOT the schedule's true origin: CLJ is an intermediate
        // call of both L82877 and P00001 and the true origin of neither,
        // and neither calls there twice, so `station=CLJ&stops_at=CLJ` must
        // be empty. Pins that the rule is keyed on the SEARCHED calling
        // point, not on `true_origin_crs`.
        let pool = test_pool().await;
        let date = fixture_date_feb(5);
        seed_loop(&pool, date).await;

        let page = loop_search(&pool, date, "CLJ", Some("CLJ"), None, None).await;

        assert_eq!(
            uids_and_times(&page),
            Vec::<(String, String)>::new(),
            "a schedule calling at CLJ exactly once must not satisfy stops_at=CLJ from its own \
             CLJ row"
        );

        // ... and the day really is published, so the empty result above is
        // the filter's doing and not a missing-day artifact.
        let unfiltered = loop_search(&pool, date, "CLJ", None, None, None).await;
        assert_eq!(
            uids_and_times(&unfiltered),
            vec![
                ("L82877".to_string(), "07:40".to_string()),
                ("P00001".to_string(), "07:55".to_string()),
            ],
            "both CLJ departures exist; only the stops_at filter removed them"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stops_at_still_matches_a_genuine_intermediate_stop() {
        // The ordinary case: a different station from the one searched,
        // matched on its own departure-bearing row, which falls LATER in
        // the journey than the search station. KNG is called at by the
        // loop only, so this also proves the ordering rule (see the test
        // below for the case where it excludes instead) does not depend on
        // the two CRS codes being equal.
        let pool = test_pool().await;
        let date = fixture_date_feb(6);
        seed_loop(&pool, date).await;

        let page = loop_search(&pool, date, "WAT", Some("KNG"), None, None).await;

        assert_eq!(
            uids_and_times(&page),
            vec![("L82877".to_string(), "07:27".to_string())],
            "stops_at naming a genuine LATER intermediate call still matches"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stops_at_excludes_a_different_station_reached_before_the_searched_one()
     {
        // The reversed half of the ordering rule (2026-09-22): `stops_at`
        // now means "comes later in the journey than the searched
        // station" for EVERY named station, not only when `stops_at`
        // repeats `station_crs`. WAT is EARLIER in the journey than CLJ for
        // both L82877 (WAT 07:27, CLJ 07:40) and P00001 (WAT 07:30, CLJ
        // 07:55) in their ORIGIN role -- before this change, that role
        // alone was enough to match both (see the design doc's superseded
        // 2026-09-17 addendum).
        //
        // But L82877's true TERMINUS (`destination_crs`) is ALSO WAT: it
        // loops back there at 08:46 (see `loop_fixture_rows`), and the
        // terminus branch has no ordering test of its own -- a terminus is
        // definitionally later than every departure-bearing calling point.
        // So `station=CLJ&stops_at=WAT` still matches L82877, through that
        // branch rather than the ordering rule this test targets. Only
        // P00001, whose true destination is SOU and not WAT, is excluded
        // purely by the ordering rule: its own WAT call precedes CLJ and it
        // never returns to WAT at all.
        let pool = test_pool().await;
        let date = fixture_date_feb(13);
        seed_loop(&pool, date).await;

        let page = loop_search(&pool, date, "CLJ", Some("WAT"), None, None).await;

        assert_eq!(
            uids_and_times(&page),
            vec![("L82877".to_string(), "07:40".to_string())],
            "P00001's own WAT call BEFORE CLJ no longer satisfies stops_at, and it never returns \
             to WAT; L82877 still matches, but only through its true TERMINUS at WAT, not \
             through its earlier origin-role WAT call"
        );

        // ... and the day really is published, so the empty result above is
        // the filter's doing and not a missing-day artifact.
        let unfiltered = loop_search(&pool, date, "CLJ", None, None, None).await;
        assert_eq!(
            uids_and_times(&unfiltered),
            vec![
                ("L82877".to_string(), "07:40".to_string()),
                ("P00001".to_string(), "07:55".to_string()),
            ],
            "both CLJ departures exist; only the stops_at filter removed them"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stops_at_matches_the_true_terminating_calling_point() {
        // The terminus has no departure and so no row of its own in this
        // table; it is reachable only as `destination_crs`. Before the
        // loop fix `stops_at` could not match it at all, which is both the
        // gap the design note flagged and the reason L82877's return to
        // Waterloo was invisible.
        let pool = test_pool().await;
        let date = fixture_date_feb(7);
        seed_loop(&pool, date).await;

        let page = loop_search(&pool, date, "WOK", Some("SOU"), None, None).await;

        assert_eq!(
            uids_and_times(&page),
            vec![("P00001".to_string(), "08:10".to_string())],
            "SOU is P00001's TRUE destination, with no calling-point row of its own"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stop_arrival_bounds_a_terminus_matched_stops_at() {
        // A terminus-matched `stops_at` has no `calling_point_arrival` to
        // bound, so the arrival pair is asked of that terminus's own
        // `destination_arrival` (08:50 for P00001) rather than being
        // evaluated against a column the matched calling point does not
        // have and dropping the row whatever the bound said.
        let pool = test_pool().await;
        let date = fixture_date_feb(8);
        seed_loop(&pool, date).await;

        let inside = loop_search(
            &pool,
            date,
            "WOK",
            Some("SOU"),
            Some(time(8, 45)),
            Some(time(8, 55)),
        )
        .await;
        assert_eq!(
            uids_and_times(&inside),
            vec![("P00001".to_string(), "08:10".to_string())],
            "08:50 is inside 08:45..=08:55"
        );

        let outside = loop_search(
            &pool,
            date,
            "WOK",
            Some("SOU"),
            Some(time(9, 0)),
            Some(time(9, 30)),
        )
        .await;
        assert_eq!(
            uids_and_times(&outside),
            Vec::<(String, String)>::new(),
            "08:50 is outside 09:00..=09:30 -- the bound really is applied, not ignored"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stop_arrival_bounds_a_revisited_stops_at() {
        // The mirror of the test above on the `EXISTS` branch: WAT is
        // L99999's own searched station AND revisited twice, so the bound
        // must be read off the OTHER WAT rows' `calling_point_arrival`
        // (09:43 and 10:28), never off the anchor row (NULL at its true
        // origin) and never off `destination_arrival` (11:00).
        let pool = test_pool().await;
        let date = fixture_date_feb(9);
        seed_loop(&pool, date).await;

        let page = loop_search(
            &pool,
            date,
            "WAT",
            Some("WAT"),
            Some(time(10, 0)),
            Some(time(11, 0)),
        )
        .await;

        assert_eq!(
            uids_and_times(&page),
            vec![
                ("L99999".to_string(), "09:00".to_string()),
                ("L99999".to_string(), "09:45".to_string()),
            ],
            "only the 10:28 revisit is in range, so the two departures that precede it match; \
             the 10:30 departure has no later WAT call to arrive at"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stop_arrival_bounds_a_loop_whose_return_call_is_its_terminus() {
        // The headline case with the arrival pair on top of it: the loop
        // L82877 matched `station=WAT&stops_at=WAT` through its TERMINUS,
        // so "when does it get back to Waterloo" is `destination_arrival`
        // (08:46) and nothing else. Both branches are live in this query
        // at once -- L99999's revisits go through the `EXISTS` -- and the
        // bound must pick them apart rather than letting either rescue the
        // other.
        let pool = test_pool().await;
        let date = fixture_date_feb(11);
        seed_loop(&pool, date).await;

        let page = loop_search(
            &pool,
            date,
            "WAT",
            Some("WAT"),
            Some(time(8, 40)),
            Some(time(8, 50)),
        )
        .await;

        assert_eq!(
            uids_and_times(&page),
            vec![("L82877".to_string(), "07:27".to_string())],
            "08:46 back at Waterloo is inside 08:40..=08:50; L99999's revisits (09:43, 10:28) \
             and O11111's (00:48) are not"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stop_arrival_drops_a_terminus_with_no_booked_arrival() {
        // `destination_arrival` is genuinely nullable in published data (see
        // its own migration), and a NULL never satisfies a bound. So a
        // schedule `stops_at` matched ONLY through its terminus disappears
        // the moment an arrival bound is set, however wide -- the same way
        // a NULL `calling_point_arrival` has always behaved on the other
        // branch. Pinned rather than left to be discovered: it is the one
        // place the arrival pair narrows what `stops_at` matched.
        let pool = test_pool().await;
        let date = fixture_date_feb(12);
        seed_loop(&pool, date).await;

        let unbounded = loop_search(&pool, date, "FLE", Some("SOU"), None, None).await;
        assert_eq!(
            uids_and_times(&unbounded),
            vec![("N00000".to_string(), "05:30".to_string())],
            "with no bound the terminus match stands, NULL arrival and all"
        );

        let bounded = loop_search(
            &pool,
            date,
            "FLE",
            Some("SOU"),
            Some(chrono::NaiveTime::MIN),
            Some(
                chrono::NaiveTime::from_hms_opt(23, 59, 59).expect("valid end-of-day fixture time"),
            ),
        )
        .await;
        assert_eq!(
            uids_and_times(&bounded),
            Vec::<(String, String)>::new(),
            "a whole-day bound still drops it: there is no arrival to compare against"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_published_day_with_no_matching_filters_is_some_and_empty() {
        // Pins the deliberate 404-vs-empty-200 split this function's own doc
        // comment documents: the day IS published, but the filters simply
        // matched nothing, so the result must be `Some(page)` with an empty
        // `departures`, never `None`. Ported coverage for the branch the
        // deleted destination-first equivalent
        // (`search_with_the_day_published_but_no_matching_rows_is_some_and_empty`)
        // used to pin.
        let pool = test_pool().await;
        let date = fixture_date(30);
        seed_calling_point(&pool, date).await;

        // No fixture row calls at this station.
        let page = search_same_day(
            &pool,
            "RDG",
            date,
            any_time(),
            None,
            Some("ZZZ"),
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search")
        .expect("the day IS published");

        assert!(
            page.departures.is_empty(),
            "a published-but-unmatched day is Some(empty), never None"
        );
        assert!(page.next_cursor.is_none());

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_is_scoped_to_the_requested_service_date_only() {
        // Ported from the deleted search_is_scoped_to_the_requested_service_date_only
        // (destination-first predecessor) -- this coverage must not be lost
        // just because the old test block was deleted wholesale. Proves the
        // "always today, server-side" scoping: a stale day's rows must
        // never leak through, and must not even make the existence probe
        // say "published".
        let pool = test_pool().await;
        let date = fixture_date(29);
        let yesterday = date - chrono::Duration::days(1);
        delete_day(&pool, date).await;
        delete_day(&pool, yesterday).await;

        upsert_schedule_destination_departures(
            &pool,
            &[row(
                yesterday,
                "WAT",
                time(8, 0),
                "STALE",
                "RDG",
                None,
                None,
            )],
        )
        .await
        .expect("seed a stale day");

        let result = search_same_day(
            &pool,
            "RDG",
            date,
            any_time(),
            None,
            None,
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search");
        assert!(
            result.is_none(),
            "yesterday's rows must not answer today's query, nor satisfy today's existence probe"
        );

        delete_day(&pool, yesterday).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_filters_by_an_inclusive_time_range_and_excludes_before_now() {
        let pool = test_pool().await;
        let date = fixture_date(27);
        seed_calling_point(&pool, date).await;

        // Lower bound 10:05 is inclusive and matches exactly; upper bound
        // 12:00 excludes the 18:40 row.
        let page = search_same_day(
            &pool,
            "RDG",
            date,
            time(10, 5),
            None,
            None,
            Some(time(12, 0)),
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search")
        .expect("the day is published");

        assert_eq!(page.departures.len(), 1);
        assert_eq!(page.departures[0]["uid"], "C40002");

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_stop_arrival_filters_by_the_named_calling_points_own_arrival_not_the_true_destinations()
     {
        // The load-bearing distinction from the deleted destination_from/
        // destination_to: OXF is NOT either train's true destination (BHM
        // is), and its own `calling_point_arrival` is a DIFFERENT value
        // from `destination_arrival` for both trains -- only the former
        // must be what arrival_from/arrival_to bounds.
        let pool = test_pool().await;
        let date = fixture_date_feb(1);
        delete_day(&pool, date).await;
        upsert_schedule_destination_departures(
            &pool,
            &[
                // C81001: calls RDG (required station, true origin, no
                // arrival) then OXF (intermediate, arrives 08:40) then
                // terminates at BHM (destination_arrival 10:00, deliberately
                // OUTSIDE the 09:00-09:30 window this test searches, to
                // prove that column is NOT what gets checked).
                row(
                    date,
                    "BHM",
                    time(8, 0),
                    "C81001",
                    "RDG",
                    Some("RDG"),
                    Some(time(10, 0)),
                ),
                row_with_calling_point_arrival(
                    date,
                    "BHM",
                    time(8, 20),
                    "C81001",
                    "OXF",
                    Some("RDG"),
                    Some(time(10, 0)),
                    Some(time(8, 40)),
                ),
                // C81002: same shape, but its OXF arrival (09:20) falls
                // inside the search window.
                row(
                    date,
                    "BHM",
                    time(8, 5),
                    "C81002",
                    "RDG",
                    Some("RDG"),
                    Some(time(10, 5)),
                ),
                row_with_calling_point_arrival(
                    date,
                    "BHM",
                    time(8, 25),
                    "C81002",
                    "OXF",
                    Some("RDG"),
                    Some(time(10, 5)),
                    Some(time(9, 20)),
                ),
                // C81003: also calls OXF, but that calling point's own
                // arrival was never recorded (None) -- must be excluded
                // once an arrival bound is applied, same NULL-is-not-a-match
                // posture the deleted destination_arrival filter had.
                row(date, "BHM", time(8, 10), "C81003", "RDG", Some("RDG"), None),
                row(date, "BHM", time(8, 30), "C81003", "OXF", Some("RDG"), None),
            ],
        )
        .await
        .expect("seed fixture");

        let page = search_same_day(
            &pool,
            "RDG",
            date,
            any_time(),
            None,
            Some("OXF"),
            None,
            Some(time(9, 0)),
            Some(time(9, 30)),
            None,
            100,
        )
        .await
        .expect("search")
        .expect("the day is published");

        let uids: Vec<&str> = page
            .departures
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect();
        assert_eq!(
            uids,
            vec!["C81002"],
            "only C81002's OWN OXF arrival (09:20) falls in the window -- C81001's OXF arrival \
             (08:40) doesn't, and C81003's OXF arrival is NULL, even though both trains' \
             destination_arrival columns would have matched or been irrelevant"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_with_no_stop_arrival_bounds_ignores_a_null_calling_point_arrival()
    {
        // `stops_at` deliberately names a DIFFERENT station from the one
        // searched: since the loop fix a `stops_at` equal to the searched
        // station asks "does this working come back here", which is a real
        // question and not the "any row at all, to switch the filter on"
        // this test wants. The NULL under test is OXF's own
        // `calling_point_arrival`.
        let pool = test_pool().await;
        let date = fixture_date_feb(2);
        delete_day(&pool, date).await;
        upsert_schedule_destination_departures(
            &pool,
            &[
                row(date, "WAT", time(8, 0), "C80003", "RDG", None, None),
                row(date, "WAT", time(8, 20), "C80003", "OXF", None, None),
            ],
        )
        .await
        .expect("seed fixture");

        let page = search_same_day(
            &pool,
            "RDG",
            date,
            any_time(),
            None,
            Some("OXF"),
            None,
            None,
            None,
            None,
            100,
        )
        .await
        .expect("search")
        .expect("the day is published");

        assert_eq!(
            page.departures.len(),
            1,
            "no arrival_from/to means the NULL calling_point_arrival row is still returned"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_calling_point -- --ignored --test-threads=1`"]
    async fn search_calling_point_keyset_cursor_pages_without_gaps_or_repeats_and_breaks_ties_on_train_uid()
     {
        // Two rows share one `scheduled` (09:00) at the SAME station, to
        // prove train_uid alone is a sufficient tiebreaker now that
        // origin_crs is fixed per query, not part of the ordering.
        let pool = test_pool().await;
        let date = fixture_date(28);
        delete_day(&pool, date).await;
        upsert_schedule_destination_departures(
            &pool,
            &[
                row(date, "WAT", time(9, 0), "C60002", "RDG", None, None),
                row(date, "WAT", time(9, 0), "C60001", "RDG", None, None),
                row(date, "BRI", time(11, 0), "C60003", "RDG", None, None),
            ],
        )
        .await
        .expect("seed tied-time fixture");

        let mut seen: Vec<String> = Vec::new();
        let mut cursor: Option<CallingPointDepartureCursor> = None;
        for _ in 0..5 {
            let page = search_same_day(
                &pool,
                "RDG",
                date,
                any_time(),
                None,
                None,
                None,
                None,
                None,
                cursor.as_ref(),
                1,
            )
            .await
            .expect("search")
            .expect("the day is published");
            for departure in &page.departures {
                seen.push(departure["uid"].as_str().unwrap().to_string());
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }

        assert_eq!(
            seen,
            vec!["C60001", "C60002", "C60003"],
            "the 09:00 tie is broken by train_uid, and every row appears exactly once"
        );
        assert!(
            cursor.is_none(),
            "the last page must not hand back a cursor"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                list_calling_point_departures_for_train_returns_rows_ordered_by_scheduled_time \
                -- --ignored --test-threads=1`"]
    async fn list_calling_point_departures_for_train_returns_rows_ordered_by_scheduled_time() {
        let pool = test_pool().await;
        let service_date: chrono::NaiveDate = "2026-09-08".parse().unwrap();
        sqlx::query("DELETE FROM schedule_destination_departures WHERE train_uid = 'TEST-JS-CPD'")
            .execute(&pool)
            .await
            .ok();

        upsert_schedule_destination_departures(
            &pool,
            &[
                ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "WAT".to_string(),
                    scheduled: "10:15:00".parse().unwrap(),
                    day_offset: 0,
                    train_uid: "TEST-JS-CPD".to_string(),
                    origin_crs: "RDG".to_string(),
                    true_origin_crs: Some("RDG".to_string()),
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    calling_point_arrival: None,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                },
                ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "WAT".to_string(),
                    scheduled: "10:32:00".parse().unwrap(),
                    day_offset: 0,
                    train_uid: "TEST-JS-CPD".to_string(),
                    origin_crs: "SLO".to_string(),
                    true_origin_crs: Some("RDG".to_string()),
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    calling_point_arrival: None,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                },
            ],
        )
        .await
        .expect("seed schedule_destination_departures");

        let rows = list_calling_point_departures_for_train(&pool, "TEST-JS-CPD", service_date)
            .await
            .expect("list_calling_point_departures_for_train");

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].origin_crs, "RDG");
        assert_eq!(rows[0].true_origin_crs.as_deref(), Some("RDG"));
        assert_eq!(rows[0].destination_crs.as_deref(), Some("WAT"));
        assert_eq!(rows[1].origin_crs, "SLO");

        sqlx::query("DELETE FROM schedule_destination_departures WHERE train_uid = 'TEST-JS-CPD'")
            .execute(&pool)
            .await
            .ok();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                list_schedule_calling_points_full_for_train_returns_every_row_in_seq_order \
                -- --ignored --test-threads=1`"]
    async fn list_schedule_calling_points_full_for_train_returns_every_row_in_seq_order() {
        // `journey::build_journey_stops`'s fallback source since the
        // 2026-09-23 fix (see `list_calling_point_departures_for_train`'s
        // own doc comment) -- unlike that predecessor, EVERY calling point
        // comes back regardless of whether its TIPLOC resolves to a CRS
        // (there is no CRS column on this table at all), and the
        // terminating calling point is one of these rows too, not appended
        // separately.
        let pool = test_pool().await;
        let service_date: chrono::NaiveDate = "2026-09-08".parse().unwrap();
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JS-SCPF'")
            .execute(&pool)
            .await
            .ok();

        upsert_schedule_calling_points_full(
            &pool,
            &[
                ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JS-SCPF".to_string(),
                    seq: 0,
                    tiploc: "RDG    ".to_string(),
                    kind: "origin".to_string(),
                    booked_arrival: None,
                    booked_departure: "10:15:00".parse().ok(),
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
                ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JS-SCPF".to_string(),
                    seq: 1,
                    // A TIPLOC with no CRS at all -- unlike
                    // `schedule_destination_departures`, this table has no
                    // CRS column to fail to resolve, so a genuine junction
                    // still comes back as a real row.
                    tiploc: "TESTJCTJ".to_string(),
                    kind: "intermediate".to_string(),
                    booked_arrival: None,
                    booked_departure: None,
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
                ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JS-SCPF".to_string(),
                    seq: 2,
                    tiploc: "WAT    ".to_string(),
                    kind: "terminate".to_string(),
                    booked_arrival: "10:32:00".parse().ok(),
                    booked_departure: None,
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
            ],
        )
        .await
        .expect("seed schedule_calling_points_full");

        let rows = list_schedule_calling_points_full_for_train(&pool, "TEST-JS-SCPF", service_date)
            .await
            .expect("list_schedule_calling_points_full_for_train");

        assert_eq!(
            rows.len(),
            3,
            "every calling point, including the junction and the terminus"
        );
        assert_eq!(rows[0].tiploc, "RDG    ");
        assert_eq!(rows[0].kind, "origin");
        assert_eq!(rows[1].tiploc, "TESTJCTJ");
        assert_eq!(rows[1].kind, "intermediate");
        assert_eq!(rows[2].tiploc, "WAT    ");
        assert_eq!(rows[2].kind, "terminate");
        assert_eq!(rows[2].booked_arrival, "10:32:00".parse().ok());

        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JS-SCPF'")
            .execute(&pool)
            .await
            .ok();
    }

    /// The midnight-crossing regression this whole fix targets, at the
    /// query layer: a real overnight service's post-midnight calling point
    /// (small `scheduled`, e.g. `00:07`, but `day_offset = 1`) must still
    /// sort AFTER its pre-midnight calling points (large `scheduled`, e.g.
    /// `23:48`, `day_offset = 0`) -- a bare `ORDER BY scheduled` would put
    /// it first, inverting the journey timeline. Named after the real
    /// live-confirmed c2c UID F49687 case (2026-09-09 investigation).
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                list_calling_point_departures_for_train_orders_a_midnight_crossing_schedule_correctly \
                -- --ignored --test-threads=1`"]
    async fn list_calling_point_departures_for_train_orders_a_midnight_crossing_schedule_correctly()
    {
        let pool = test_pool().await;
        let service_date: chrono::NaiveDate = "2026-09-05".parse().unwrap();
        sqlx::query("DELETE FROM schedule_destination_departures WHERE train_uid = 'TEST-F49687'")
            .execute(&pool)
            .await
            .ok();

        upsert_schedule_destination_departures(
            &pool,
            &[
                ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "SHENFLD".to_string(),
                    scheduled: "23:48:00".parse().unwrap(),
                    day_offset: 0,
                    train_uid: "TEST-F49687".to_string(),
                    origin_crs: "LIVST".to_string(),
                    true_origin_crs: Some("LIVST".to_string()),
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    calling_point_arrival: None,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                },
                ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "SHENFLD".to_string(),
                    scheduled: "00:07:00".parse().unwrap(),
                    day_offset: 1,
                    train_uid: "TEST-F49687".to_string(),
                    origin_crs: "BARKING".to_string(),
                    true_origin_crs: Some("LIVST".to_string()),
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    calling_point_arrival: None,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                },
            ],
        )
        .await
        .expect("seed schedule_destination_departures");

        let rows = list_calling_point_departures_for_train(&pool, "TEST-F49687", service_date)
            .await
            .expect("list_calling_point_departures_for_train");

        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].origin_crs, "LIVST",
            "23:48 (day_offset 0) must sort FIRST, even though its own naive time is numerically \
             LARGER than Barking's 00:07 -- a bare ORDER BY scheduled would get this backwards"
        );
        assert_eq!(rows[0].day_offset, 0);
        assert_eq!(rows[1].origin_crs, "BARKING");
        assert_eq!(rows[1].day_offset, 1);

        sqlx::query("DELETE FROM schedule_destination_departures WHERE train_uid = 'TEST-F49687'")
            .execute(&pool)
            .await
            .ok();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_journey_leg_candidates -- --ignored --test-threads=1`"]
    async fn search_journey_leg_candidates_enforces_ordering_for_different_stations() {
        let pool = test_pool().await;
        let date = fixture_date_feb(13);
        delete_day(&pool, date).await;

        upsert_schedule_destination_departures(
            &pool,
            &[
                // A train that calls at RDG BEFORE WAT on this diagram --
                // the "loops back the wrong way" case this function must
                // exclude for a WAT -> RDG leg search, unlike the
                // general-purpose search_schedule_calling_point_departures
                // (see this function's own doc comment).
                row(date, "SOU", time(8, 0), "T00001", "RDG", None, None),
                row(date, "SOU", time(8, 30), "T00001", "WAT", None, None),
                // A genuinely valid candidate: WAT then RDG, in order.
                row(date, "RDG", time(9, 0), "T00002", "WAT", None, None),
                row(date, "RDG", time(9, 30), "T00002", "RDG", None, None),
            ],
        )
        .await
        .expect("seed fixture rows");

        let page = search_journey_leg_candidates(
            &pool, "WAT", "RDG", date, None, None, None, None, None, None, 50,
        )
        .await
        .expect("search candidates")
        .expect("service date is published");

        let uids: Vec<&str> = page
            .departures
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect();
        assert_eq!(
            uids,
            vec!["T00002"],
            "T00001 calls at RDG before WAT and must be excluded"
        );

        delete_day(&pool, date).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_journey_leg_candidates -- --ignored --test-threads=1`"]
    async fn search_journey_leg_candidates_applies_depart_and_arrive_windows() {
        let pool = test_pool().await;
        let date = fixture_date_feb(14);
        delete_day(&pool, date).await;

        upsert_schedule_destination_departures(
            &pool,
            &[
                row(
                    date,
                    "RDG",
                    time(7, 0),
                    "T00003",
                    "WAT",
                    None,
                    Some(time(7, 30)),
                ),
                row(
                    date,
                    "RDG",
                    time(7, 30),
                    "T00003",
                    "RDG",
                    None,
                    Some(time(7, 30)),
                ),
                row(
                    date,
                    "RDG",
                    time(9, 0),
                    "T00004",
                    "WAT",
                    None,
                    Some(time(9, 30)),
                ),
                row(
                    date,
                    "RDG",
                    time(9, 30),
                    "T00004",
                    "RDG",
                    None,
                    Some(time(9, 30)),
                ),
            ],
        )
        .await
        .expect("seed fixture rows");

        let page = search_journey_leg_candidates(
            &pool,
            "WAT",
            "RDG",
            date,
            Some(time(8, 0)),
            None,
            None,
            Some(time(9, 35)),
            None,
            None,
            50,
        )
        .await
        .expect("search candidates")
        .expect("service date is published");

        let uids: Vec<&str> = page
            .departures
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect();
        assert_eq!(uids, vec!["T00004"]);

        delete_day(&pool, date).await;
    }

    /// Design doc §10, "Journeys leg search": a leg may END at a
    /// set-down-only call (Avanti 9S65 at Motherwell, published flagged
    /// `can_board: false` since migration 20261001170000), never at a
    /// pick-up-only one, and never BOARD at a set-down-only one. The
    /// candidates carry the public times.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_journey_leg_candidates -- --ignored --test-threads=1`"]
    async fn search_journey_leg_candidates_ends_at_set_down_only_never_at_pick_up_only() {
        let pool = test_pool().await;
        let date = fixture_date_feb(21);
        delete_day(&pool, date).await;

        let mut origin = row(
            date,
            "GLC",
            time(15, 40),
            "T00005",
            "EUS",
            None,
            Some(time(18, 0)),
        );
        origin.public_departure = Some(time(15, 39));
        origin.public_destination_arrival = Some(time(18, 1));
        origin.can_board = Some(true);
        origin.can_alight = Some(false);
        let mut set_down_only = row_with_calling_point_arrival(
            date,
            "GLC",
            time(17, 2),
            "T00005",
            "MTH",
            None,
            Some(time(18, 0)),
            Some(time(17, 0)),
        );
        set_down_only.public_calling_point_arrival = Some(time(17, 1));
        set_down_only.can_board = Some(false);
        set_down_only.can_alight = Some(true);
        let other_origin = row(
            date,
            "GLC",
            time(16, 0),
            "T00006",
            "EUS",
            None,
            Some(time(18, 30)),
        );
        let mut pick_up_only = row_with_calling_point_arrival(
            date,
            "GLC",
            time(17, 20),
            "T00006",
            "MTH",
            None,
            Some(time(18, 30)),
            Some(time(17, 19)),
        );
        pick_up_only.can_board = Some(true);
        pick_up_only.can_alight = Some(false);
        upsert_schedule_destination_departures(
            &pool,
            &[origin, set_down_only, other_origin, pick_up_only],
        )
        .await
        .expect("seed fixture rows");

        let page = search_journey_leg_candidates(
            &pool, "EUS", "MTH", date, None, None, None, None, None, None, 50,
        )
        .await
        .expect("search candidates")
        .expect("service date is published");
        // The set-down-only end is found, with its public arrival; the
        // pick-up-only one is not.
        assert_eq!(page.departures.len(), 1, "{:?}", page.departures);
        let found = &page.departures[0];
        assert_eq!(found["uid"], "T00005");
        assert_eq!(found["public_departure"], "15:39:00");
        assert_eq!(found["leg_destination_arrival"], "17:00:00");
        assert_eq!(found["leg_public_destination_arrival"], "17:01:00");

        // Boarding at the set-down-only call is never offered; the
        // pick-up-only one is.
        let page = search_journey_leg_candidates(
            &pool, "MTH", "GLC", date, None, None, None, None, None, None, 50,
        )
        .await
        .expect("search candidates")
        .expect("service date is published");
        let uids: Vec<&str> = page
            .departures
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect();
        assert_eq!(uids, vec!["T00006"]);

        delete_day(&pool, date).await;
    }

    /// Real-world regression: EUS -> MKC window search silently missing one
    /// operator's real services (the reported bug this test exists for).
    ///
    /// Runs the FULL production ingestion pipeline this function's own doc
    /// comment says `schedule-reference` performs each CIF delivery --
    /// `schedule_query::ScheduleIndex::from_text` -> `departures_by_destination_crs`
    /// -- against two REAL CIF schedules, not hand-typed `row()` fixtures,
    /// to rule the parser/resolver layer in or out as the root cause, not
    /// just the SQL:
    ///
    /// * `C17798` (Avanti West Coast, WCML): real byte-for-byte block
    ///   already quoted verbatim in
    ///   `crates/schedule-query/tests/real_cif_fixtures.rs`'s
    ///   `WCML_MULTI_STATION_SCHEDULES` -- `EUS@0756 -> MKC@0837`
    ///   (terminus), reconstructed from
    ///   docs/superpowers/specs/2026-08-29-trust-schedule-delay-validation-findings.md
    ///   line 515's real quote.
    /// * `C18017` (a real `lnwr-birmingham-crewe` UID -- London Northwestern
    ///   Railway's own EUS-Crewe corridor line in this app's own monitoring,
    ///   same doc, "Pin 46 -- `C18017`, Euston->Crewe" section, lines
    ///   1890-1899): real UID/TIPLOC/time values quoted directly --
    ///   `EUSTON dep 14:46 -> MILTON KEYNES CENTRAL arr/dep 15:18/15:19 ->
    ///   STAFFORD arr 16:30`. The real schedule continues past Stafford to
    ///   Crewe per the quote's own "Euston->Crewe" label, but no further
    ///   real time is quoted anywhere in that doc, so this reconstruction
    ///   stops at Stafford (STA) -- same "leave it open, don't fabricate a
    ///   terminus" posture `real_cif_fixtures.rs`'s own `F26094_BANK_HOLIDAY_BODY`
    ///   documents for an identical gap. Critically, MKC here is a genuine
    ///   `LI` (Intermediate) calling point with its own booked arrival AND
    ///   departure -- MKC is NOT this schedule's terminus, so
    ///   `search_journey_leg_candidates`'s `EXISTS` branch (not its
    ///   `main.destination_crs = $5` branch) is what must find it, exactly
    ///   the branch the general-purpose sibling function historically
    ///   didn't check unconditionally (see this function's own doc comment,
    ///   point 1).
    ///
    /// Both real UIDs run a real WCML corridor through the real MKNSCEN
    /// TIPLOC (Milton Keynes Central's real TIPLOC, confirmed by
    /// `WCML_MULTI_STATION_SCHEDULES`'s own doc comment) -- two different,
    /// real operators' schedules calling at the exact same real station,
    /// the precondition the reported bug needed and every other fixture in
    /// this file (synthetic CRS codes like "ZRD"/"RDG") never exercised.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_journey_leg_candidates_includes_every_real_operator_calling_at_a_shared_station -- --ignored --test-threads=1`"]
    async fn search_journey_leg_candidates_includes_every_real_operator_calling_at_a_shared_station()
     {
        // Real byte-verbatim BS/LO/LT block, quoted directly from
        // `crates/schedule-query/tests/real_cif_fixtures.rs`'s own
        // `WCML_MULTI_STATION_SCHEDULES` -- Avanti West Coast's C17798,
        // EUS@0756 terminating at MKC@0837. `date_from`/`date_to` are the
        // ONE deliberate deviation from that real quote (real range
        // 260523..261212): this module's own doc comment requires every DB
        // fixture to own a distant-future `service_date`, uncontaminated by
        // real production data -- but real CIF `YYMMDD` is a genuinely
        // 2-digit year, and `chrono`'s own `%y` pivot (verified directly:
        // `"68" -> 2068`, `"69" -> 1969`) caps how far "distant future" can
        // go through this crate's own real parser at 2068-12-31, short of
        // this file's usual 2099 sentinel. `670101..671231` (2067) is used
        // here instead -- still decades past any real delivery this app
        // will ever ingest, just inside the format's own real ceiling.
        //
        // **The BS line below is padded out to the real CIF fixed width of
        // 80 bytes** (51 spaces between the days-of-week bitmask and the
        // trailing STP indicator `P`), exactly like `WCML_MULTI_STATION_SCHEDULES`'s
        // own `BSNC17798...P` line it was quoted from. This one byte-count
        // detail was lost when this block was first written (2026-09-24,
        // commit 92dc5c2c859263df2b990d75d2404bcba7d192d5): it shipped as a
        // 40-byte line (only 11 padding spaces), which still parsed under
        // the THEN-current `parse_basic_schedule`, which read the STP
        // indicator from "the line's last significant character" rather
        // than its fixed column. The next day's commit 7f5fd2e2 (2026-09-25,
        // "close 5 Low-severity sched-area findings") correctly fixed that
        // -- a truncated real BS line could otherwise decode a
        // bogus-but-plausible STP value -- by requiring the STP indicator
        // at CIF's real fixed column 80 (`STP_INDICATOR_COL` = 79, 0-based),
        // which means `parse_basic_schedule` now rejects any BS line short
        // of 80 bytes outright (see that function's own `line.len() <=
        // STP_INDICATOR_COL` guard). This 40-byte fixture line was never
        // valid CIF to begin with -- no real feed produces a short BS line,
        // the format is fixed-width by specification -- so it only ever
        // "worked" by accident, against the OLD, less-correct parser
        // behaviour. Once the parser was correctly tightened, this
        // under-padded fixture silently produced zero rows instead of
        // exercising the real regression it was written for. Restoring the
        // real 80-byte width (verified against `WCML_MULTI_STATION_SCHEDULES`
        // byte-for-byte, save for the `date_from`/`date_to` digits) is the
        // fix: it makes this line the byte-verbatim CIF record the doc
        // comment above already claimed it was.
        const AVANTI_EUS_MKC: &str = "\
BSNC177986701016712311111111                                                   P
LOEUSTON  0756         TB
LTMKNSCEN 0837         TF";

        // Reconstructed from the real, directly-quoted UID/TIPLOC/time
        // values in docs/superpowers/specs/2026-08-29-trust-schedule-delay-validation-findings.md's
        // "Pin 46 -- `C18017`, Euston->Crewe (`lnwr-birmingham-crewe`)"
        // section (lines 1890-1899) -- a real London Northwestern Railway
        // EUS-Crewe-corridor working. date_from/date_to/days_of_week are
        // not given by that quote (only that it ran on 2026-09-11), so
        // this reconstruction runs it daily across a wide real-shaped
        // range (2067, same "%y`-ceiling" reasoning as `AVANTI_EUS_MKC`
        // above). Same 80-byte-width fix as `AVANTI_EUS_MKC` above, for the
        // same reason -- this BS line was also only 40 bytes.
        const LNR_EUS_MKC_INTERMEDIATE: &str = "\
BSNC180176701016712311111111                                                   P
LOEUSTON  1446         TB
LIMKNSCEN 1518 1519         T
LTSTAFFRD 1630         TF";

        let index = schedule_query::ScheduleIndex::from_text(&format!(
            "{AVANTI_EUS_MKC}\n{LNR_EUS_MKC_INTERMEDIATE}"
        ));

        let tiploc_to_crs: HashMap<String, String> =
            [("EUSTON", "EUS"), ("MKNSCEN", "MKC"), ("STAFFRD", "STA")]
                .into_iter()
                .map(|(tiploc, crs)| (tiploc.to_string(), crs.to_string()))
                .collect();

        // 2067, not this module's usual 2099 sentinel -- see
        // `AVANTI_EUS_MKC`'s own doc comment for why real CIF's 2-digit
        // year caps how far into the future a date parsed by the real
        // parser under test can go. Still decades clear of any real
        // service date this app will ever ingest.
        let date = chrono::NaiveDate::from_ymd_opt(2067, 2, 15).expect("valid fixture date");
        // Midnight -- the real `now` `publish_schedule_destination_departures`
        // uses (see that function's own doc comment, point 1): publishes
        // the whole rail day, uncapped, exactly like production.
        let by_destination = schedule_query::departures_by_destination_crs(
            &index,
            date.into(),
            common::time::ClockTime::MIN,
            &tiploc_to_crs,
        );

        // The exact same one-row-per-departure flatten
        // `crates/schedule-reference/src/main.rs::schedule_destination_departures_rows`
        // performs, rebuilt here as `ScheduleDestinationDeparturesRow`
        // instead of `serde_json::Value` purely so it can go straight into
        // `upsert_schedule_destination_departures` without a
        // serialize/deserialize round trip -- the ingest route
        // (`routes::ingest::post_schedule_destination_departures`)
        // deserializes the wire JSON into this exact same struct, so this
        // is a faithful stand-in for "the batch `schedule-reference` would
        // have POSTed this cycle."
        let rows: Vec<ScheduleDestinationDeparturesRow> = by_destination
            .into_iter()
            .flat_map(|(destination_crs, departures)| {
                departures
                    .into_iter()
                    .map(move |d| ScheduleDestinationDeparturesRow {
                        service_date: date,
                        destination_crs: destination_crs.clone(),
                        scheduled: d.scheduled.into(),
                        day_offset: i16::from(d.day_offset),
                        train_uid: d.uid,
                        origin_crs: d.origin_crs,
                        true_origin_crs: d.true_origin_crs,
                        calling_point_arrival: option(d.calling_point_arrival),
                        destination_arrival: option(d.destination_arrival),
                        destination_arrival_day_offset: i16::from(d.destination_arrival_day_offset),
                        operator_atoc: d.operator_atoc,
                        headcode: d.headcode,
                        rsid: d.rsid,
                        ..Default::default()
                    })
            })
            .collect();

        assert!(
            !rows.is_empty(),
            "the real ingestion pipeline must have produced at least one row from two real, \
             non-cancelled, correctly-TIPLOC-resolved schedules"
        );

        let pool = test_pool().await;
        delete_day(&pool, date).await;
        upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed real-pipeline-derived fixture rows");

        let page = search_journey_leg_candidates(
            &pool, "EUS", "MKC", date, None, None, None, None, None, None, 50,
        )
        .await
        .expect("search candidates")
        .expect("service date is published");

        let uids: std::collections::BTreeSet<&str> = page
            .departures
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect();
        assert_eq!(
            uids,
            std::collections::BTreeSet::from(["C17798", "C18017"]),
            "both real operators' EUS -> MKC services must appear in the candidate list -- \
             C17798 (Avanti, MKC as its terminus) AND C18017 (London Northwestern, MKC as a \
             genuine intermediate calling point on the way to Crewe). Got: {uids:?}"
        );

        delete_day(&pool, date).await;
    }

    /// Sibling of
    /// `search_journey_leg_candidates_includes_every_real_operator_calling_at_a_shared_station`
    /// above -- proves the NEW `operators` filter parameter this task
    /// adds, not the already-fixed ordering bug that test exists for. Not
    /// a mutation of that test: the two are proving two different things,
    /// and that test's own two fixture blocks deliberately carry no `BX`
    /// line at all (both currently resolve to `operator_atoc: None`),
    /// which would make them useless for this.
    ///
    /// Same real byte-verbatim `BS`/`LO`/`LI`/`LT` bodies as the sibling
    /// test above, with one addition: a `BX` line inserted between each
    /// `BS` line and its first `LO` line (the real CIF record order -- a
    /// `BX` line always immediately follows its own `BS`), following this
    /// crate's own established "synthetic value, real byte layout" fixture
    /// convention -- see
    /// `crates/schedule-query/tests/real_cif_fixtures.rs`'s own
    /// `SYNTHETIC_MINIMAL_BLOCK`'s `BX         SRYSR000000` line for the
    /// precedent of exactly this shape (the ATOC Code is decoded from the
    /// real, parser-verified `11..13` byte offset -- see
    /// `schedule_query::parse::parse_bx_operator`'s own doc comment).
    /// `"XX"`/`"ZZ"` are fully synthetic two-letter codes here -- just
    /// structurally valid and clearly distinct from each other, no
    /// real-world ATOC meaning claimed for either.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_journey_leg_candidates_operator_filter -- --ignored --test-threads=1`"]
    async fn search_journey_leg_candidates_operator_filter_matches_only_the_requested_atoc_code() {
        // Same real CIF fixed-width-80-byte BS line fix as the sibling test
        // above (`search_journey_leg_candidates_includes_every_real_operator_calling_at_a_shared_station`'s
        // own doc comment has the full root-cause explanation): a BS line
        // short of 80 bytes fails `parse_basic_schedule`'s STP-indicator
        // fixed-column check outright, so no block ever opens for the BX/LO/LI/LT
        // lines that follow it to attach to.
        const AVANTI_EUS_MKC_XX: &str = "\
BSNC177986701016712311111111                                                   P
BX         XXY000000
LOEUSTON  0756         TB
LTMKNSCEN 0837         TF";

        const LNR_EUS_MKC_INTERMEDIATE_ZZ: &str = "\
BSNC180176701016712311111111                                                   P
BX         ZZY000000
LOEUSTON  1446         TB
LIMKNSCEN 1518 1519         T
LTSTAFFRD 1630         TF";

        let index = schedule_query::ScheduleIndex::from_text(&format!(
            "{AVANTI_EUS_MKC_XX}\n{LNR_EUS_MKC_INTERMEDIATE_ZZ}"
        ));

        let tiploc_to_crs: HashMap<String, String> =
            [("EUSTON", "EUS"), ("MKNSCEN", "MKC"), ("STAFFRD", "STA")]
                .into_iter()
                .map(|(tiploc, crs)| (tiploc.to_string(), crs.to_string()))
                .collect();

        // A different day than the sibling test above -- not load-bearing
        // (each test's own `delete_day` bracket makes reuse safe even
        // under `--test-threads=1`), just avoids any doubt about
        // cross-test interference.
        let date = chrono::NaiveDate::from_ymd_opt(2067, 2, 16).expect("valid fixture date");
        let by_destination = schedule_query::departures_by_destination_crs(
            &index,
            date.into(),
            common::time::ClockTime::MIN,
            &tiploc_to_crs,
        );

        let rows: Vec<ScheduleDestinationDeparturesRow> = by_destination
            .into_iter()
            .flat_map(|(destination_crs, departures)| {
                departures
                    .into_iter()
                    .map(move |d| ScheduleDestinationDeparturesRow {
                        service_date: date,
                        destination_crs: destination_crs.clone(),
                        scheduled: d.scheduled.into(),
                        day_offset: i16::from(d.day_offset),
                        train_uid: d.uid,
                        origin_crs: d.origin_crs,
                        true_origin_crs: d.true_origin_crs,
                        calling_point_arrival: option(d.calling_point_arrival),
                        destination_arrival: option(d.destination_arrival),
                        destination_arrival_day_offset: i16::from(d.destination_arrival_day_offset),
                        operator_atoc: d.operator_atoc,
                        headcode: d.headcode,
                        rsid: d.rsid,
                        ..Default::default()
                    })
            })
            .collect();

        assert!(
            rows.iter()
                .any(|r| r.operator_atoc.as_deref() == Some("XX")),
            "C17798's synthetic BX line must have decoded to operator_atoc \"XX\" -- got: {:?}",
            rows.iter()
                .map(|r| (&r.train_uid, &r.operator_atoc))
                .collect::<Vec<_>>()
        );
        assert!(
            rows.iter()
                .any(|r| r.operator_atoc.as_deref() == Some("ZZ")),
            "C18017's synthetic BX line must have decoded to operator_atoc \"ZZ\" -- got: {:?}",
            rows.iter()
                .map(|r| (&r.train_uid, &r.operator_atoc))
                .collect::<Vec<_>>()
        );

        let pool = test_pool().await;
        delete_day(&pool, date).await;
        upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed real-pipeline-derived fixture rows");

        let page = search_journey_leg_candidates(
            &pool,
            "EUS",
            "MKC",
            date,
            None,
            None,
            None,
            None,
            Some(vec!["XX".to_string()]),
            None,
            50,
        )
        .await
        .expect("search candidates")
        .expect("service date is published");

        let uids: std::collections::BTreeSet<&str> = page
            .departures
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect();
        assert_eq!(
            uids,
            std::collections::BTreeSet::from(["C17798"]),
            "operators: Some([\"XX\"]) must match only C17798 (operator_atoc \"XX\"), \
             excluding C18017 (operator_atoc \"ZZ\") even though both call at EUS/MKC in the \
             requested window. Got: {uids:?}"
        );

        delete_day(&pool, date).await;
    }

    /// A train that calls at the leg's destination and later ends there: the
    /// leg's arrival is the first call after boarding, the one it is later
    /// judged at (`data::leg_visit`), not the terminus.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_journey_leg_candidates_ends_a_leg -- --ignored --test-threads=1`"]
    async fn search_journey_leg_candidates_ends_a_leg_at_its_first_call_not_the_terminus() {
        let time = |text: &str| text.parse::<chrono::NaiveTime>().unwrap();
        let date = chrono::NaiveDate::from_ymd_opt(2067, 2, 17).expect("valid fixture date");
        // EUS 10:00, MKC 10:30, NMP 10:50, MKC 11:10 (ends).
        let rows: Vec<ScheduleDestinationDeparturesRow> = [
            ("EUS", "10:00:00", None),
            ("MKC", "10:31:00", Some("10:30:00")),
            ("NMP", "10:51:00", Some("10:50:00")),
        ]
        .into_iter()
        .map(|(crs, departs, arrives)| ScheduleDestinationDeparturesRow {
            service_date: date,
            destination_crs: "MKC".to_string(),
            scheduled: time(departs),
            train_uid: "TWICE1".to_string(),
            origin_crs: crs.to_string(),
            true_origin_crs: Some("EUS".to_string()),
            calling_point_arrival: arrives.map(time),
            public_calling_point_arrival: arrives.map(time),
            destination_arrival: Some(time("11:10:00")),
            public_destination_arrival: Some(time("11:10:00")),
            ..Default::default()
        })
        .collect();
        let pool = test_pool().await;
        delete_day(&pool, date).await;
        upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed rows");
        let arrivals = async |from: &str, arrive_after: Option<&str>| -> Vec<String> {
            search_journey_leg_candidates(
                &pool,
                from,
                "MKC",
                date,
                None,
                None,
                arrive_after.map(time),
                None,
                None,
                None,
                50,
            )
            .await
            .expect("search candidates")
            .expect("service date is published")
            .departures
            .iter()
            .map(|row| {
                let public = &row["leg_public_destination_arrival"];
                assert!(public.is_null() || *public == row["leg_destination_arrival"]);
                row["leg_destination_arrival"].as_str().unwrap().to_string()
            })
            .collect()
        };
        assert_eq!(arrivals("EUS", None).await, ["10:30:00"]);
        assert_eq!(arrivals("NMP", None).await, ["11:10:00"]);
        // The arrival bounds are on that call too.
        assert_eq!(arrivals("EUS", Some("11:00")).await, Vec::<String>::new());
        assert_eq!(arrivals("NMP", Some("11:00")).await, ["11:10:00"]);

        // A row published without an arrival shows its departure, and the
        // bounds are on what it shows.
        let mut rows = rows;
        for row in &mut rows {
            row.calling_point_arrival = None;
            row.public_calling_point_arrival = None;
        }
        delete_day(&pool, date).await;
        upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed rows with no arrivals");
        assert_eq!(arrivals("EUS", None).await, ["10:31:00"]);
        assert_eq!(arrivals("EUS", Some("10:31")).await, ["10:31:00"]);
        assert_eq!(arrivals("EUS", Some("10:32")).await, Vec::<String>::new());
        delete_day(&pool, date).await;
    }

    /// A train that waits over midnight at the leg's destination arrives the
    /// day before it leaves, and a stop filter still finds it by its
    /// departure. One that arrives and leaves after midnight does both on the
    /// next day.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                search_journey_leg_candidates_dates_an_arrival -- --ignored --test-threads=1`"]
    #[expect(
        clippy::too_many_lines,
        reason = "one fixture, read with and without a stop filter"
    )]
    async fn search_journey_leg_candidates_dates_an_arrival_by_its_own_day() {
        use crate::data::stop_filters::{SearchStopFilter, StopFilters};
        let time = |text: &str| text.parse::<chrono::NaiveTime>().unwrap();
        let date = chrono::NaiveDate::from_ymd_opt(2067, 2, 18).expect("valid fixture date");
        let calls = [
            // Arrives 23:58, leaves 00:02.
            ("WAITS1", "EUS", "23:00:00", None, 0),
            ("WAITS1", "MKC", "00:02:00", Some("23:58:00"), 1),
            // Arrives 00:20, leaves 00:22.
            ("AFTER1", "EUS", "23:30:00", None, 0),
            ("AFTER1", "MKC", "00:22:00", Some("00:20:00"), 1),
        ];
        let rows: Vec<ScheduleDestinationDeparturesRow> = calls
            .into_iter()
            .map(
                |(uid, crs, departs, arrives, day_offset)| ScheduleDestinationDeparturesRow {
                    service_date: date,
                    destination_crs: "NMP".to_string(),
                    scheduled: time(departs),
                    day_offset,
                    train_uid: uid.to_string(),
                    origin_crs: crs.to_string(),
                    true_origin_crs: Some("EUS".to_string()),
                    calling_point_arrival: arrives.map(time),
                    public_calling_point_arrival: arrives.map(time),
                    destination_arrival: Some(time("00:50:00")),
                    destination_arrival_day_offset: 1,
                    ..Default::default()
                },
            )
            .collect();
        let pool = test_pool().await;
        delete_day(&pool, date).await;
        upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed rows");
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE service_date = $1")
            .bind(date)
            .execute(&pool)
            .await
            .expect("clear calling points");
        // Here `day_offset` is the arrival's.
        sqlx::query(
            "INSERT INTO schedule_calling_points_full \
                (service_date, uid, seq, tiploc, kind, booked_arrival, booked_departure, day_offset) \
             VALUES ($1, 'WAITS1', 0, 'EUSTON', 'origin', NULL, '23:00', 0), \
                    ($1, 'WAITS1', 1, 'MKNSCEN', 'intermediate', '23:58', '00:02', 0), \
                    ($1, 'WAITS1', 2, 'NMPTN', 'terminate', '00:50', NULL, 1), \
                    ($1, 'AFTER1', 0, 'EUSTON', 'origin', NULL, '23:30', 0), \
                    ($1, 'AFTER1', 1, 'MKNSCEN', 'intermediate', '00:20', '00:22', 1), \
                    ($1, 'AFTER1', 2, 'NMPTN', 'terminate', '00:50', NULL, 1)",
        )
        .bind(date)
        .execute(&pool)
        .await
        .expect("seed calling points");

        let set = |tiploc: &str| std::collections::HashSet::from([tiploc.to_string()]);
        let filter = SearchStopFilter {
            filters: StopFilters {
                avoid: set("WATFDJ"),
                ..StopFilters::default()
            },
            station_tiplocs: set("EUSTON"),
            stops_at_tiplocs: Some(set("MKNSCEN")),
        };
        for stop_filter in [None, Some(&filter)] {
            let page = search_journey_leg_candidates_filtered(
                &pool,
                &LegCandidateSearch {
                    origin_crs: "EUS",
                    destination_crs: "MKC",
                    service_date: date,
                    depart_after: None,
                    depart_before: None,
                    arrive_after: None,
                    arrive_before: None,
                    operators: None,
                    starts_at: None,
                    terminates_at: None,
                    stop_filter,
                    after: None,
                    newest_first: false,
                    limit: 50,
                },
            )
            .await
            .expect("search candidates")
            .expect("service date is published");
            let arrivals: Vec<_> = page
                .departures
                .iter()
                .map(|row| {
                    (
                        row["uid"].as_str().unwrap(),
                        row["leg_destination_arrival"].as_str().unwrap(),
                        row["leg_destination_arrival_day_offset"].as_i64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(
                arrivals,
                [("WAITS1", "23:58:00", 0), ("AFTER1", "00:20:00", 1)],
                "with a stop filter: {}",
                stop_filter.is_some()
            );
        }

        sqlx::query("DELETE FROM schedule_calling_points_full WHERE service_date = $1")
            .bind(date)
            .execute(&pool)
            .await
            .expect("clear calling points");
        delete_day(&pool, date).await;
    }
}

#[cfg(test)]
mod journey_timetable_overlay_query_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    async fn test_pool() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                movement_events_for_train_returns_every_event_oldest_first \
                -- --ignored --test-threads=1`"]
    async fn movement_events_for_train_returns_every_event_oldest_first() {
        let pool = test_pool().await;
        let trains_id = crate::data::trains::find_or_create_train(
            &pool,
            "TEST-JS-MOVE",
            "2026-09-08".parse().unwrap(),
        )
        .await
        .expect("find_or_create_train");

        sqlx::query(
            "INSERT INTO train_movement_events \
                (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
                 actual_timestamp, variation_status, raw_body, received_at) \
             VALUES \
                ($1, 'k1', '0003', 'ARRIVAL', 'rdg', '2026-09-08T09:15:00Z', '2026-09-08T09:17:00Z', \
                 'LATE', '{}'::jsonb, NOW() - interval '2 minutes'), \
                ($1, 'k2', '0003', 'DEPARTURE', 'RDG', '2026-09-08T09:20:00Z', '2026-09-08T09:23:00Z', \
                 'LATE', '{}'::jsonb, NOW())",
        )
        .bind(trains_id)
        .execute(&pool)
        .await
        .expect("seed train_movement_events");

        let rows = movement_events_for_train(&pool, trains_id)
            .await
            .expect("movement_events_for_train");

        // BOTH events come back now, oldest-received first, and both carry
        // an upper-cased `loc_crs` even though one was stored lower-cased.
        // Collapsing a location to its single latest event is no longer
        // this query's job -- `journey::assign_events_to_stops` does it per
        // VISIT instead, which is the only way a circular service's two
        // separate calls at one station can be told apart.
        assert_eq!(rows.len(), 2, "every retained event, not one per location");
        assert_eq!(rows[0].loc_crs, "RDG");
        assert_eq!(rows[0].event_type.as_deref(), Some("ARRIVAL"));
        assert_eq!(rows[1].loc_crs, "RDG");
        assert_eq!(rows[1].event_type.as_deref(), Some("DEPARTURE"));

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                station_names_for_crs_batch_resolves_known_codes_and_omits_unknown_ones \
                -- --ignored --test-threads=1`"]
    async fn station_names_for_crs_batch_resolves_known_codes_and_omits_unknown_ones() {
        let pool = test_pool().await;

        sqlx::query("INSERT INTO stations (crs, name) VALUES ('JTO', 'TEST STATION') ON CONFLICT (crs) DO NOTHING")
            .execute(&pool)
            .await
            .expect("seed test station");

        let names = station_names_for_crs_batch(&pool, &["jto".to_string(), "ZZZ".to_string()])
            .await
            .expect("station_names_for_crs_batch");

        assert!(
            names.contains_key("JTO"),
            "JTO test station should be found"
        );
        assert!(!names.contains_key("ZZZ"));

        sqlx::query("DELETE FROM stations WHERE crs = 'JTO'")
            .execute(&pool)
            .await
            .ok();
    }
}

/// DB review 2026-09-27 (F1/F2/F3/F10, part 2 DB2-7/DB2-14): the no-op
/// guards leave an unchanged row physically untouched (same `xmin`), the
/// batched upserts still write real changes, lookups normalise their input
/// so lowercase/padded codes still match, and those lookups can use the
/// tables' own indexes.
#[cfg(test)]
#[expect(
    clippy::items_after_statements,
    reason = "test code: fixtures sit next to their use"
)]
mod db_review_guard_and_normalisation_tests {
    use super::*;
    use ds_store::test_support::{connect as test_pool, station_reference as station, xmin};

    /// `EXPLAIN` with sequential scans disabled: shows whether a predicate
    /// can use `index` at all (tiny test tables would always seq-scan).
    async fn assert_can_use_index(pool: &PgPool, sql: &str, index: &str) {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await
            .unwrap();
        let plan: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {sql}"))
            .fetch_all(&mut *tx)
            .await
            .unwrap_or_else(|err| panic!("EXPLAIN {sql}: {err}"));
        tx.rollback().await.unwrap();
        let plan = plan.join("\n");
        assert!(
            plan.contains(index),
            "expected {index} in the plan for {sql}:\n{plan}"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                db_review_guard_and_normalisation_tests -- --ignored --test-threads=1`"]
    async fn station_sample_upserts_fill_tiplocs_and_the_board_read_finds_a_sub_crs_tiploc() {
        let pool = test_pool().await;
        sqlx::query("DELETE FROM station_samples WHERE crs IN ('ZQC', 'ZQD')")
            .execute(&pool)
            .await
            .unwrap();
        let row = |service_id: &str| common::StationDeparture {
            service_id: service_id.to_string(),
            operator: "XR".to_string(),
            destination_crs: "ABW".to_string(),
            scheduled: "10:00".to_string(),
            estimated: "On time".to_string(),
            is_cancelled: false,
            delay_minutes: 0,
            cancel_reason: None,
            delay_reason: None,
            headcode: None,
            skipped_stations: vec![],
            platform: None,
            planned_platform: None,
            rsid: None,
            calling_points: vec![],
            mode: None,
        };
        let polled_at = chrono::Utc::now();
        // Main-line and low-level TIPLOCs on one board, plus an opaque ID.
        let sample = StationSample {
            truncated_to: None,
            crs: "ZQC".to_string(),
            polled_at,
            departures: vec![
                row("9100001ZQCMAIN1"),
                row("9100002ZQCLL__2"),
                row("9100003ZQCMAIN_"),
                row("opaque=="),
            ],
        };
        upsert_station_samples(&pool, std::slice::from_ref(&sample))
            .await
            .unwrap();
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT tiplocs FROM station_samples WHERE crs = 'ZQC'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, vec!["ZQCLL".to_string(), "ZQCMAIN".to_string()]);

        // A row written before the column existed (NULL) is backfilled by
        // the next ingest even though the board itself is unchanged.
        sqlx::query("UPDATE station_samples SET tiplocs = NULL WHERE crs = 'ZQC'")
            .execute(&pool)
            .await
            .unwrap();
        upsert_station_samples(&pool, std::slice::from_ref(&sample))
            .await
            .unwrap();
        let stored: Option<Vec<String>> =
            sqlx::query_scalar("SELECT tiplocs FROM station_samples WHERE crs = 'ZQC'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored.map(|t| t.len()), Some(2));

        // An unrelated board, and a sub-CRS stop (ZQD has no board of its
        // own) whose TIPLOC is on ZQC's board.
        upsert_station_samples(
            &pool,
            &[StationSample {
                truncated_to: None,
                crs: "ZQD".to_string(),
                polled_at,
                departures: vec![row("9100009ZQDX___1")],
            }],
        )
        .await
        .unwrap();
        let found =
            station_samples_for_crs_or_tiplocs(&pool, &["ZQX".to_string()], &["ZQCLL".to_string()])
                .await
                .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].sample.crs, "ZQC");
        assert_eq!(found[0].sample.departures.len(), 4);
        assert!(found[0].tiplocs.contains(&"ZQCLL".to_string()));
        let found = station_samples_for_crs_or_tiplocs(&pool, &[" zqd".to_string()], &[])
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].sample.crs, "ZQD");

        // The board changes: the stored set follows it.
        upsert_station_samples(
            &pool,
            &[StationSample {
                departures: vec![row("9100001ZQCMAIN1")],
                ..sample
            }],
        )
        .await
        .unwrap();
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT tiplocs FROM station_samples WHERE crs = 'ZQC'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, vec!["ZQCMAIN".to_string()]);

        sqlx::query("DELETE FROM station_samples WHERE crs IN ('ZQC', 'ZQD')")
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                db_review_guard_and_normalisation_tests -- --ignored --test-threads=1`"]
    async fn station_sample_upserts_skip_identical_rows_and_keep_polled_at_advancing() {
        let pool = test_pool().await;
        let polled_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        let sample = |polled_at| StationSample {
            truncated_to: None,
            crs: "zqb".to_string(),
            polled_at,
            departures: vec![],
        };
        upsert_station_samples(&pool, &[sample(polled_at)])
            .await
            .unwrap();
        let first = xmin(
            &pool,
            "SELECT xmin::text FROM station_samples WHERE crs = 'ZQB'",
        )
        .await;
        upsert_station_samples(&pool, &[sample(polled_at)])
            .await
            .unwrap();
        assert_eq!(
            xmin(
                &pool,
                "SELECT xmin::text FROM station_samples WHERE crs = 'ZQB'"
            )
            .await,
            first,
            "an identical sample must not be rewritten"
        );
        let later = polled_at + chrono::Duration::minutes(1);
        upsert_station_samples(&pool, &[sample(later)])
            .await
            .unwrap();
        let stored = latest_station_sample(&pool, " zqb ")
            .await
            .unwrap()
            .expect("padded lowercase CRS must match");
        assert_eq!(
            stored.polled_at.timestamp_micros(),
            later.timestamp_micros(),
            "polled_at must still advance when the board is unchanged"
        );
        let batch = latest_station_samples_for_crs_batch(&pool, &[" zqb".to_string()])
            .await
            .unwrap();
        assert!(batch.contains_key("ZQB"), "{:?}", batch.keys());

        let stats = |total| common::SampleStats {
            total,
            delayed: 0,
            cancelled: 0,
            skipped: 0,
            avg_delay_minutes: 0.0,
        };
        let full = |total, resolved_at| StationFullCoverageSample {
            crs: "ZQB".to_string(),
            operator: "ZZ".to_string(),
            resolved_at,
            stats: stats(total),
        };
        upsert_station_full_coverage_samples(&pool, &[full(3, polled_at)])
            .await
            .unwrap();
        let first = xmin(
            &pool,
            "SELECT xmin::text FROM station_full_coverage_samples WHERE crs = 'ZQB'",
        )
        .await;
        upsert_station_full_coverage_samples(&pool, &[full(3, polled_at)])
            .await
            .unwrap();
        assert_eq!(
            xmin(
                &pool,
                "SELECT xmin::text FROM station_full_coverage_samples WHERE crs = 'ZQB'"
            )
            .await,
            first
        );
        upsert_station_full_coverage_samples(&pool, &[full(4, later)])
            .await
            .unwrap();
        let rows = latest_station_full_coverage_samples(&pool, "zqb ")
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].stats.total, 4);

        sqlx::query("DELETE FROM station_samples WHERE crs = 'ZQB'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM station_full_coverage_samples WHERE crs = 'ZQB'")
            .execute(&pool)
            .await
            .unwrap();
    }

    /// Plan 3a.9 (readers first): a full-coverage station row the writer
    /// stopped bumping (changed rows only) reads as fresh as its feed.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                db_review_guard_and_normalisation_tests -- --ignored --test-threads=1`"]
    async fn station_full_coverage_readers_derive_resolved_at_from_the_feed() {
        let pool = test_pool().await;
        let old = chrono::Utc::now() - chrono::Duration::hours(2);
        let sample = StationFullCoverageSample {
            crs: "ZQH".to_string(),
            operator: "ZZ".to_string(),
            resolved_at: old,
            stats: common::SampleStats {
                total: 3,
                delayed: 0,
                cancelled: 0,
                skipped: 0,
                avg_delay_minutes: 0.0,
            },
        };
        upsert_station_full_coverage_samples(&pool, &[sample])
            .await
            .unwrap();
        let feed =
            chrono::DateTime::from_timestamp_micros(chrono::Utc::now().timestamp_micros()).unwrap();
        let mut conn = pool.acquire().await.unwrap();
        ds_store::freshness::record_ingest(
            &mut conn,
            ds_store::samples::sources::STATION_FULL_COVERAGE_SAMPLES,
            Some(feed),
        )
        .await
        .unwrap();
        drop(conn);

        let rows = latest_station_full_coverage_samples(&pool, "zqh")
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].resolved_at >= feed, "{}", rows[0].resolved_at);
        let fetched = last_station_full_coverage_samples_fetch(&pool)
            .await
            .unwrap()
            .unwrap();
        assert!(fetched >= feed, "{fetched}");
        // The row's own time is untouched; only the reads derive.
        let own: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
            "SELECT resolved_at FROM station_full_coverage_samples WHERE crs = 'ZQH'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(own.timestamp_micros(), old.timestamp_micros());

        sqlx::query("DELETE FROM station_full_coverage_samples WHERE crs = 'ZQH'")
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                db_review_guard_and_normalisation_tests -- --ignored --test-threads=1`"]
    async fn schedule_network_departures_upsert_skips_identical_boards() {
        let pool = test_pool().await;
        let date = chrono::NaiveDate::from_ymd_opt(2099, 3, 1).unwrap();
        let row = |departures: serde_json::Value| ScheduleNetworkDeparturesRow {
            crs: "zqe ".to_string(),
            service_date: date,
            departures,
        };
        upsert_schedule_network_departures(&pool, &[row(serde_json::json!([{"a": 1}]))])
            .await
            .unwrap();
        let sql = "SELECT xmin::text FROM schedule_network_departures \
                   WHERE crs = 'ZQE' AND service_date = '2099-03-01'";
        let first = xmin(&pool, sql).await;
        upsert_schedule_network_departures(&pool, &[row(serde_json::json!([{"a": 1}]))])
            .await
            .unwrap();
        assert_eq!(xmin(&pool, sql).await, first);
        upsert_schedule_network_departures(&pool, &[row(serde_json::json!([{"a": 2}]))])
            .await
            .unwrap();
        assert_ne!(xmin(&pool, sql).await, first);
        assert_eq!(
            latest_schedule_network_departures(&pool, " zqe", date)
                .await
                .unwrap(),
            Some(serde_json::json!([{"a": 2}]))
        );
        sqlx::query("DELETE FROM schedule_network_departures WHERE crs = 'ZQE'")
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                db_review_guard_and_normalisation_tests -- --ignored --test-threads=1`"]
    async fn fixed_links_upsert_is_a_diff_that_keeps_unchanged_rows() {
        let pool = test_pool().await;
        // `upsert_fixed_links` diffs against the WHOLE table, so everything
        // runs inside one transaction that is rolled back: real fixed links
        // in the database this runs against are never touched.
        let mut tx = pool.begin().await.expect("begin");
        let link = |from: &str, minutes| common::FixedLinkRecord {
            mode: "WALK".to_string(),
            from_crs: from.to_string(),
            to_crs: "ZQG".to_string(),
            minutes,
            valid_from: "0000".to_string(),
            valid_to: "2359".to_string(),
            days_mask: "1111111".to_string(),
            source_sequence: 1,
        };
        // Two identical rows (a real ALF shape) plus one other.
        let first_set = vec![link("zqf", 5), link("ZQF", 5), link("ZQH", 7)];
        upsert_fixed_links(&mut *tx, &first_set).await.unwrap();
        async fn snapshot(conn: &mut sqlx::PgConnection) -> Vec<(i64, String, String, i32)> {
            sqlx::query_as::<_, (i64, String, String, i32)>(
                "SELECT id, xmin::text, from_crs, minutes FROM fixed_links ORDER BY id",
            )
            .fetch_all(conn)
            .await
            .unwrap()
        }
        let before = snapshot(&mut tx).await;
        assert_eq!(before.len(), 3, "{before:?}");

        upsert_fixed_links(&mut *tx, &first_set).await.unwrap();
        assert_eq!(
            snapshot(&mut tx).await,
            before,
            "an identical delivery must write nothing"
        );

        // One duplicate dropped, one row changed: exactly those change.
        upsert_fixed_links(&mut *tx, &[link("ZQF", 5), link("ZQH", 8)])
            .await
            .unwrap();
        let after = snapshot(&mut tx).await;
        assert_eq!(after.len(), 2, "{after:?}");
        assert_eq!(after[0], before[0], "the kept ZQF row is untouched");
        assert_eq!((after[1].2.as_str(), after[1].3), ("ZQH", 8));

        let from = list_fixed_links_from_crs(&mut *tx, " zqf ").await.unwrap();
        assert_eq!(from.len(), 1);

        tx.rollback().await.expect("rollback");
    }

    /// F2: the per-chunk batched upsert keeps every array column, records
    /// history only for new or changed incidents, and keeps the LAST copy of
    /// an incident repeated inside one chunk.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incidents_batch_upsert -- --ignored --test-threads=1`"]
    async fn incidents_batch_upsert_records_history_only_for_changes() {
        let pool = test_pool().await;
        let cleanup = |pool: PgPool| async move {
            sqlx::query("DELETE FROM incident_history WHERE incident_id LIKE 'TEST-F2-INC-%'")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("DELETE FROM incidents WHERE incident_id LIKE 'TEST-F2-INC-%'")
                .execute(&pool)
                .await
                .unwrap();
        };
        cleanup(pool.clone()).await;
        let matcher = common::matcher::LineMatcher::new(&[]);
        let incident = |id: &str, description: &str, stations: &[&str]| IncidentMessage {
            incident_id: id.to_string(),
            summary: format!("{id} summary"),
            description: description.to_string(),
            operators: vec!["ZZ".to_string(), "YY".to_string()],
            affected_stations: stations.iter().map(ToString::to_string).collect(),
            priority: 3,
            validity: vec![],
            is_planned: true,
            is_cleared: false,
        };
        let history = |pool: PgPool, id: &'static str| async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM incident_history WHERE incident_id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        };

        let first = vec![
            incident("TEST-F2-INC-A", "a", &["EUS"]),
            incident("TEST-F2-INC-B", "b", &[]),
        ];
        assert_eq!(upsert_incidents(&pool, &matcher, &first).await.unwrap(), 2);
        assert_eq!(history(pool.clone(), "TEST-F2-INC-A").await, 1);
        assert_eq!(history(pool.clone(), "TEST-F2-INC-B").await, 1);

        let second = vec![
            incident("TEST-F2-INC-A", "a", &["EUS"]),
            incident("TEST-F2-INC-B", "b", &[]),
            incident("TEST-F2-INC-B", "b changed", &["KGX", "FPK"]),
            incident("TEST-F2-INC-C", "c", &[]),
        ];
        upsert_incidents(&pool, &matcher, &second).await.unwrap();
        assert_eq!(history(pool.clone(), "TEST-F2-INC-A").await, 1, "unchanged");
        assert_eq!(
            history(pool.clone(), "TEST-F2-INC-B").await,
            2,
            "changed once"
        );
        assert_eq!(history(pool.clone(), "TEST-F2-INC-C").await, 1, "new");

        let (description, operators, stations, priority, planned): (
            String,
            Vec<String>,
            Vec<String>,
            i32,
            bool,
        ) = sqlx::query_as(
            "SELECT description, operators, affected_stations, priority, is_planned \
             FROM incidents WHERE incident_id = 'TEST-F2-INC-B'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(description, "b changed");
        assert_eq!(operators, vec!["ZZ", "YY"]);
        assert_eq!(stations, vec!["KGX", "FPK"]);
        assert_eq!((priority, planned), (3, true));
        let history_stations: Vec<String> = sqlx::query_scalar(
            "SELECT affected_stations FROM incident_history \
             WHERE incident_id = 'TEST-F2-INC-B' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(history_stations, vec!["KGX", "FPK"]);

        cleanup(pool.clone()).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                db_review_guard_and_normalisation_tests -- --ignored --test-threads=1`"]
    async fn incidents_upsert_skips_unchanged_content_but_advances_fetched_at() {
        let pool = test_pool().await;
        let matcher = common::matcher::LineMatcher::new(&[]);
        let incident = IncidentMessage {
            incident_id: "TEST-GUARD-INCIDENT".to_string(),
            summary: "Guard test".to_string(),
            description: "Unchanged description".to_string(),
            operators: vec!["ZZ".to_string()],
            affected_stations: vec![],
            priority: 2,
            validity: vec![],
            is_planned: false,
            is_cleared: false,
        };
        upsert_incidents(&pool, &matcher, std::slice::from_ref(&incident))
            .await
            .unwrap();
        let (fetched_1, history_1): (chrono::DateTime<chrono::Utc>, i64) = sqlx::query_as(
            "SELECT fetched_at, (SELECT COUNT(*) FROM incident_history \
                                 WHERE incident_id = 'TEST-GUARD-INCIDENT') \
             FROM incidents WHERE incident_id = 'TEST-GUARD-INCIDENT'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        upsert_incidents(&pool, &matcher, std::slice::from_ref(&incident))
            .await
            .unwrap();
        let (fetched_2, history_2, description): (chrono::DateTime<chrono::Utc>, i64, String) =
            sqlx::query_as(
                "SELECT fetched_at, (SELECT COUNT(*) FROM incident_history \
                                     WHERE incident_id = 'TEST-GUARD-INCIDENT'), description \
                 FROM incidents WHERE incident_id = 'TEST-GUARD-INCIDENT'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(fetched_2 > fetched_1, "fetched_at must still advance");
        assert_eq!(
            history_1, history_2,
            "no history row for an unchanged incident"
        );
        assert_eq!(description, "Unchanged description");
        assert!(last_incidents_fetch(&pool).await.unwrap() >= Some(fetched_2));

        sqlx::query("DELETE FROM incident_history WHERE incident_id = 'TEST-GUARD-INCIDENT'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM incidents WHERE incident_id = 'TEST-GUARD-INCIDENT'")
            .execute(&pool)
            .await
            .unwrap();
    }

    /// `active_since`, the rail-day cutoff's anchor (2026-10-06): stamped on
    /// insert, kept by an unchanged or validity-only re-post and by a clear,
    /// and re-armed by a text change while uncleared and by a reopen
    /// (the B852BEF3 shape: cleared, then listed uncleared days later).
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                db_review_guard_and_normalisation_tests -- --ignored --test-threads=1`"]
    async fn incidents_upsert_maintains_active_since() {
        const ID: &str = "TEST-ACTIVE-SINCE";
        let pool = test_pool().await;
        let matcher = common::matcher::LineMatcher::new(&[]);
        let mut incident = IncidentMessage {
            incident_id: ID.to_string(),
            summary: "Disruption between Purley and Gatwick Airport".to_string(),
            description: "Delays expected until 09:30".to_string(),
            operators: vec!["SN".to_string()],
            affected_stations: vec![],
            priority: 2,
            validity: vec![],
            is_planned: false,
            is_cleared: false,
        };
        let active_since = |pool: PgPool| async move {
            sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
                "SELECT active_since FROM incidents WHERE incident_id = $1",
            )
            .bind(ID)
            .fetch_one(&pool)
            .await
            .unwrap()
            .expect("active_since is set on every upsert path")
        };
        // Backdate the anchor so every re-arm is visible as a move forward.
        let backdate = |pool: PgPool| async move {
            sqlx::query(
                "UPDATE incidents SET active_since = NOW() - INTERVAL '3 days' \
                 WHERE incident_id = $1",
            )
            .bind(ID)
            .execute(&pool)
            .await
            .unwrap();
        };
        let post = |incident: IncidentMessage| {
            let (pool, matcher) = (pool.clone(), &matcher);
            async move {
                upsert_incidents(&pool, matcher, std::slice::from_ref(&incident))
                    .await
                    .unwrap();
            }
        };

        post(incident.clone()).await;
        let inserted = active_since(pool.clone()).await;
        assert!(inserted > chrono::Utc::now() - chrono::Duration::minutes(5));

        // Unchanged, then a validity-only change: the anchor stays.
        backdate(pool.clone()).await;
        let old = active_since(pool.clone()).await;
        post(incident.clone()).await;
        assert_eq!(active_since(pool.clone()).await, old, "unchanged re-post");
        incident.validity = vec![common::ValidityPeriod {
            from_date: chrono::Utc::now(),
            to_date: None,
            is_now: true,
        }];
        post(incident.clone()).await;
        assert_eq!(active_since(pool.clone()).await, old, "validity-only edit");

        // New text while uncleared: re-armed.
        incident.description = "Delays expected until 11:30".to_string();
        post(incident.clone()).await;
        assert!(active_since(pool.clone()).await > old, "text edit re-arms");

        // Cleared (with new text): kept.
        backdate(pool.clone()).await;
        let old = active_since(pool.clone()).await;
        incident.is_cleared = true;
        incident.summary = "Disruption between Purley and Gatwick Airport cleared".to_string();
        post(incident.clone()).await;
        assert_eq!(active_since(pool.clone()).await, old, "a clear keeps it");

        // Reopened with the SAME text as when it was cleared: re-armed.
        incident.is_cleared = false;
        post(incident.clone()).await;
        assert!(active_since(pool.clone()).await > old, "a reopen re-arms");

        sqlx::query("DELETE FROM incident_history WHERE incident_id = $1")
            .bind(ID)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM incidents WHERE incident_id = $1")
            .bind(ID)
            .execute(&pool)
            .await
            .unwrap();
    }

    /// `20261006130100_incidents_active_since_backfill.sql`, re-run over
    /// seeded rows: a live unplanned incident takes its latest reopen or
    /// text change from `incident_history`; a planned one, a cleared one and
    /// one without history keep NULL (read as `first_seen_at`).
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                db_review_guard_and_normalisation_tests -- --ignored --test-threads=1`"]
    #[expect(
        clippy::too_many_lines,
        reason = "a seed-run-assert scenario reads top to bottom"
    )]
    async fn active_since_backfill_takes_the_latest_reopen_or_text_change() {
        let pool = test_pool().await;
        let ids = [
            "TEST-AS-BF-LIVE",
            "TEST-AS-BF-PLANNED",
            "TEST-AS-BF-CLEARED",
            "TEST-AS-BF-NOHIST",
        ];
        for id in ids {
            sqlx::query("DELETE FROM incident_history WHERE incident_id = $1")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("DELETE FROM incidents WHERE incident_id = $1")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        let base = chrono::Utc::now() - chrono::Duration::days(5);
        for (id, planned, cleared) in [
            (ids[0], false, false),
            (ids[1], true, false),
            (ids[2], false, true),
            (ids[3], false, false),
        ] {
            sqlx::query(
                "INSERT INTO incidents (incident_id, summary, description, operators, \
                     affected_stations, priority, validity_periods, is_planned, is_cleared, \
                     first_seen_at) \
                 VALUES ($1, 'B', 'b', '{SN}', '{}', 0, '[]', $2, $3, $4)",
            )
            .bind(id)
            .bind(planned)
            .bind(cleared)
            .bind(base)
            .execute(&pool)
            .await
            .unwrap();
        }
        // LIVE: first seen (A), cleared, reopened (A), text change to B, then
        // a validity-only snapshot. The text change is the latest arming.
        // PLANNED and CLEARED get the same history; NOHIST none.
        let history = [
            (0, "A", false),
            (24, "A", true),
            (72, "A", false),
            (96, "B", false),
            (108, "B", false),
        ];
        for id in &ids[..3] {
            for (hours, text, cleared) in history {
                sqlx::query(
                    "INSERT INTO incident_history (incident_id, summary, description, operators, \
                         affected_stations, priority, is_planned, is_cleared, recorded_at) \
                     VALUES ($1, $2, lower($2), '{SN}', '{}', 0, false, $3, $4)",
                )
                .bind(*id)
                .bind(text)
                .bind(cleared)
                .bind(base + chrono::Duration::hours(hours))
                .execute(&pool)
                .await
                .unwrap();
            }
        }

        let mut tx = pool.begin().await.unwrap();
        sqlx::raw_sql(ds_store::migrate::migration_sql(20_261_006_130_100))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let read = |id: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
                    "SELECT active_since FROM incidents WHERE incident_id = $1",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        let live = read("TEST-AS-BF-LIVE").await.expect("backfilled");
        let expected = base + chrono::Duration::days(4);
        assert!(
            (live - expected).num_milliseconds().abs() < 1000,
            "{live} should be the text change at {expected}"
        );
        assert_eq!(read("TEST-AS-BF-PLANNED").await, None);
        assert_eq!(read("TEST-AS-BF-CLEARED").await, None);
        assert_eq!(read("TEST-AS-BF-NOHIST").await, None);

        for id in ids {
            sqlx::query("DELETE FROM incident_history WHERE incident_id = $1")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("DELETE FROM incidents WHERE incident_id = $1")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                db_review_guard_and_normalisation_tests -- --ignored --test-threads=1`"]
    async fn station_names_batch_normalises_input() {
        let pool = test_pool().await;
        upsert_stations(&pool, &[station("ZQI", "Test Names I")])
            .await
            .unwrap();
        let names = station_names_for_crs_batch(&pool, &[" zqi ".to_string()])
            .await
            .unwrap();
        assert_eq!(names.get("ZQI").map(String::as_str), Some("Test Names I"));
        sqlx::query("DELETE FROM stations WHERE crs = 'ZQI'")
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                db_review_guard_and_normalisation_tests -- --ignored --test-threads=1`"]
    async fn code_lookups_can_use_their_indexes() {
        let pool = test_pool().await;
        for (sql, index) in [
            (
                "SELECT 1 FROM station_samples WHERE crs = 'KGX'::text::bpchar",
                "station_samples_pkey",
            ),
            (
                "SELECT 1 FROM station_samples WHERE crs = ANY(ARRAY['KGX']::text[]::bpchar[])",
                "station_samples_pkey",
            ),
            (
                "SELECT 1 FROM station_full_coverage_samples WHERE crs = 'KGX'::text::bpchar",
                "station_full_coverage_samples_pkey",
            ),
            (
                "SELECT 1 FROM stations WHERE crs = ANY(ARRAY['KGX']::text[]::bpchar[])",
                "stations_pkey",
            ),
            (
                "SELECT 1 FROM schedule_network_departures \
                 WHERE crs = 'KGX'::text AND service_date = '2026-09-27'",
                "schedule_network_departures_pkey",
            ),
            (
                "SELECT 1 FROM fixed_links WHERE from_crs = 'KGX'::text",
                "fixed_links_from_crs",
            ),
            (
                "SELECT 1 FROM tiploc_crs WHERE UPPER(crs) = 'KGX'::text",
                "tiploc_crs_crs_idx",
            ),
            (
                "SELECT 1 FROM stanox_crs WHERE crs = 'KGX'::text",
                "stanox_crs_crs",
            ),
            (
                "SELECT 1 FROM tiploc_crs WHERE tiploc = ANY(ARRAY['KNGX']::text[])",
                "tiploc_crs_pkey",
            ),
            (
                "SELECT 1 FROM stanox_crs WHERE tiploc = ANY(ARRAY['KNGX']::text[])",
                "stanox_crs_tiploc",
            ),
            (
                "SELECT so.name FROM train_subscriptions tt \
                 LEFT JOIN stations so ON so.crs = UPPER(tt.pin_origin_crs)::bpchar \
                 WHERE tt.id = 1",
                "stations_pkey",
            ),
        ] {
            assert_can_use_index(&pool, sql, index).await;
        }
    }
}

/// The publish-order contract of [`upsert_incident_snapshot`] (plan task
/// 1A.8; moved here from `ds_store::incidents` by 2c.1, with the order),
/// against a real database: the publisher runs once, after every chunk has
/// committed (another connection already sees the rows) and before the
/// removal inference (no feed-state baseline yet), and is not called when
/// no text changed. In both row-heartbeat modes. Resets
/// `incident_feed_state`, like the `incident_removal` DB tests, so needs
/// `--test-threads=1`.
#[cfg(test)]
mod incident_snapshot_db_tests {
    use std::sync::Mutex;

    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::data::incident_removal::Inference;

    const PREFIX: &str = "TEST-PUBLISH-ORDER-";

    async fn test_pool() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    async fn reset(pool: &PgPool) {
        for sql in [
            "DELETE FROM incident_history WHERE incident_id LIKE 'TEST-PUBLISH-ORDER-%'",
            "DELETE FROM incidents WHERE incident_id LIKE 'TEST-PUBLISH-ORDER-%'",
            "DELETE FROM incident_feed_state",
        ] {
            sqlx::query(sql).execute(pool).await.expect(sql);
        }
    }

    fn incident(suffix: &str, summary: &str) -> IncidentMessage {
        IncidentMessage {
            incident_id: format!("{PREFIX}{suffix}"),
            summary: summary.to_string(),
            description: format!("{suffix} description"),
            operators: vec!["ZZ".to_string()],
            affected_stations: vec![],
            priority: 2,
            validity: vec![],
            is_planned: false,
            is_cleared: false,
        }
    }

    /// What the publisher saw when it ran.
    #[derive(Debug, PartialEq, Eq)]
    struct AtPublish {
        ids: Vec<String>,
        /// This test's rows visible to ANOTHER connection: committed ones.
        committed_rows: i64,
        /// `incident_feed_state` rows: 0 until the inference has run.
        feed_state_rows: i64,
    }

    async fn feed_state_rows(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM incident_feed_state")
            .fetch_one(pool)
            .await
            .expect("count feed state")
    }

    /// One complete snapshot; returns what the publisher saw, if it ran.
    async fn snapshot(
        pool: &PgPool,
        batch: &[IncidentMessage],
        heartbeat: RowHeartbeat,
    ) -> (Option<AtPublish>, IncidentSnapshotOutcome) {
        let seen: Mutex<Vec<AtPublish>> = Mutex::new(Vec::new());
        let matcher = common::matcher::LineMatcher::new(&[]);
        let outcome =
            upsert_incident_snapshot_with(pool, &matcher, batch, true, heartbeat, |ids| async {
                let committed_rows: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM incidents WHERE incident_id LIKE 'TEST-PUBLISH-ORDER-%'",
                )
                .fetch_one(pool)
                .await
                .expect("count committed rows");
                let feed_state_rows = feed_state_rows(pool).await;
                seen.lock().expect("not poisoned").push(AtPublish {
                    ids,
                    committed_rows,
                    feed_state_rows,
                });
            })
            .await
            .expect("upsert snapshot");
        let mut seen = seen.into_inner().expect("not poisoned");
        assert!(
            seen.len() <= 1,
            "published at most once per snapshot: {seen:?}"
        );
        (seen.pop(), outcome)
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_snapshot_db_tests -- --ignored --test-threads=1`"]
    async fn text_changes_are_published_after_commit_and_before_inference() {
        let pool = test_pool().await;
        for heartbeat in [RowHeartbeat::On, RowHeartbeat::Off] {
            reset(&pool).await;

            // More than one chunk, so "after commit" means after the LAST chunk.
            let batch: Vec<IncidentMessage> = (0..=ds_store::incidents::UPSERT_CHUNK_SIZE)
                .map(|n| incident(&format!("{n:03}"), "Signal failure"))
                .collect();
            let (published, outcome) = snapshot(&pool, &batch, heartbeat).await;
            let expected_ids: Vec<String> = batch.iter().map(|i| i.incident_id.clone()).collect();
            assert_eq!(
                published,
                Some(AtPublish {
                    ids: expected_ids,
                    committed_rows: i64::try_from(batch.len()).expect("small"),
                    feed_state_rows: 0,
                }),
                "{heartbeat:?}: every chunk committed, inference not yet run"
            );
            assert_eq!(outcome.inference, Inference::NoBaseline);
            assert_eq!(
                feed_state_rows(&pool).await,
                1,
                "{heartbeat:?}: the inference ran after the publish"
            );

            // Unchanged text: no publish at all.
            let (published, _) = snapshot(&pool, &batch, heartbeat).await;
            assert_eq!(published, None, "{heartbeat:?}");

            // One summary edited: only that id.
            let mut edited = batch.clone();
            edited[1].summary = "Signal failure (updated)".to_string();
            let (published, _) = snapshot(&pool, &edited, heartbeat).await;
            assert_eq!(
                published.map(|at| at.ids),
                Some(vec![edited[1].incident_id.clone()]),
                "{heartbeat:?}"
            );
        }
        reset(&pool).await;
    }

    /// 2026-10-12: a reopen (cleared to uncleared) is published even with
    /// no text change. RDM sometimes publishes the live text while the
    /// incident is still flagged cleared (the enricher skips it then), and
    /// flips the flag one poll later; without this publish the reopened
    /// incident waited for the enricher's hourly sweep.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_snapshot_db_tests -- --ignored --test-threads=1`"]
    async fn a_reopen_with_unchanged_text_is_published() {
        let pool = test_pool().await;
        for heartbeat in [RowHeartbeat::On, RowHeartbeat::Off] {
            reset(&pool).await;
            let live = incident("REOPEN", "Disruption between Woking and Guildford");
            let cleared = IncidentMessage {
                is_cleared: true,
                ..live.clone()
            };
            let (published, _) = snapshot(&pool, std::slice::from_ref(&cleared), heartbeat).await;
            assert!(published.is_some(), "{heartbeat:?}: new, so published");
            let (published, _) = snapshot(&pool, std::slice::from_ref(&cleared), heartbeat).await;
            assert_eq!(
                published, None,
                "{heartbeat:?}: unchanged and still cleared"
            );

            let (published, _) = snapshot(&pool, std::slice::from_ref(&live), heartbeat).await;
            assert_eq!(
                published.map(|at| at.ids),
                Some(vec![live.incident_id.clone()]),
                "{heartbeat:?}: the flag-only reopen is published"
            );

            let (published, _) = snapshot(&pool, std::slice::from_ref(&cleared), heartbeat).await;
            assert_eq!(
                published, None,
                "{heartbeat:?}: a flag-only clear is not (the enricher skips cleared incidents)"
            );
        }
        reset(&pool).await;
    }

    /// `(raw incidents.fetched_at, incident_by_id's, search_incidents')`
    /// for one of this module's rows.
    async fn fetched_ats(
        pool: &PgPool,
        id: &str,
    ) -> (
        chrono::DateTime<chrono::Utc>,
        chrono::DateTime<chrono::Utc>,
        chrono::DateTime<chrono::Utc>,
    ) {
        let raw: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT fetched_at FROM incidents WHERE incident_id = $1")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("raw fetched_at");
        let by_id = incident_by_id(pool, id)
            .await
            .expect("incident_by_id")
            .expect("exists")
            .fetched_at;
        let page = search_incidents(
            pool,
            Some(vec!["ZZ".to_string()]),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            500,
        )
        .await
        .expect("search_incidents");
        let searched = page
            .results
            .iter()
            .find(|row| row.incident_id == id)
            .expect("found by the archive search")
            .fetched_at;
        (raw, by_id, searched)
    }

    /// Plan 2c.4: the readers (`incident_by_id`, `search_incidents`) return
    /// exactly `incidents.fetched_at` while the per-row bump runs, and the
    /// feed's time for an unchanged listed incident once it is off.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                incident_snapshot_db_tests -- --ignored --test-threads=1`"]
    async fn the_readers_show_the_display_time() {
        let pool = test_pool().await;
        reset(&pool).await;
        let batch = vec![incident("R1", "Signal failure")];
        let id = batch[0].incident_id.clone();

        // Heartbeat on: identical to the column, snapshot after snapshot.
        for _ in 0..2 {
            snapshot(&pool, &batch, RowHeartbeat::On).await;
            let (raw, by_id, searched) = fetched_ats(&pool, &id).await;
            assert_eq!((by_id, searched), (raw, raw));
        }

        // Heartbeat off: the row is not touched, the feed time is shown.
        sqlx::query(
            "UPDATE incident_feed_state SET last_complete_at = now() - interval '10 minutes'",
        )
        .execute(&pool)
        .await
        .expect("backdate the baseline");
        snapshot(&pool, &batch, RowHeartbeat::Off).await;
        let (raw, by_id, searched) = fetched_ats(&pool, &id).await;
        let feed: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT last_snapshot_at FROM incident_feed_state WHERE singleton")
                .fetch_one(&pool)
                .await
                .expect("feed time");
        assert!(feed > raw, "the row kept its older time");
        assert_eq!((by_id, searched), (feed, feed));
        reset(&pool).await;
    }
}

/// `#[sqlx::test]` tests of the platform-group search
/// ([`search_schedule_calling_point_departures_in`], DS-638): each creates
/// its own database, so the runtime roles skip them
/// (`scripts/db-tests.py`'s `SQLX_TEST_SKIPS`). `ZHA` is a group's public
/// CRS over the members `ZHB` and `ZHC`; `ZHD` and `ZHX` are in no group.
#[cfg(test)]
mod group_search_sqlx_tests {
    use super::*;

    const DATE: &str = "2099-11-04";

    fn date() -> chrono::NaiveDate {
        chrono::NaiveDate::parse_from_str(DATE, "%Y-%m-%d").unwrap()
    }

    fn time(raw: &str) -> chrono::NaiveTime {
        chrono::NaiveTime::parse_from_str(raw, "%H:%M:%S").unwrap()
    }

    fn zed_groups() -> StationGroups {
        StationGroups::from_rows([
            ("ZHA", "ZHA", "public"),
            ("ZHA", "ZHB", "member"),
            ("ZHA", "ZHC", "member"),
        ])
        .unwrap()
    }

    /// One call: `uid`'s departure from `at` at `scheduled`, on a train to
    /// `destination` that began at `true_origin`.
    async fn call(
        pool: &PgPool,
        uid: &str,
        at: &str,
        scheduled: &str,
        destination: &str,
        true_origin: &str,
    ) {
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                 true_origin_crs, day_offset, public_departure) \
             VALUES ($1, $2, $3, $4, $5, $6, 0, $3)",
        )
        .bind(date())
        .bind(destination)
        .bind(time(scheduled))
        .bind(uid)
        .bind(at)
        .bind(true_origin)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed(pool: &PgPool) {
        for (uid, at, scheduled) in [
            ("ZS0001", "ZHA", "09:10:00"),
            ("ZS0002", "ZHB", "09:05:00"),
            ("ZS0003", "ZHC", "09:20:00"),
            // In no group.
            ("ZS0004", "ZHD", "09:07:00"),
            // One train read at two members with one key: one row.
            ("ZS0005", "ZHB", "09:30:00"),
            ("ZS0005", "ZHC", "09:30:00"),
        ] {
            call(pool, uid, at, scheduled, "ZHZ", "ZHX").await;
        }
    }

    /// What one search names; the rest of [`CallingPointSearch`] is open.
    #[derive(Default, Clone, Copy)]
    struct Ask<'a> {
        station: &'a str,
        true_origin: Option<&'a str>,
        terminates_at: Option<&'a str>,
        stops_at: Option<&'a str>,
        limit: i64,
    }

    async fn search(
        pool: &PgPool,
        groups: &StationGroups,
        ask: Ask<'_>,
        after: Option<&CallingPointDepartureCursor>,
    ) -> CallingPointDeparturePage {
        search_schedule_calling_point_departures_in(
            pool,
            groups,
            &CallingPointSearch {
                station_crs: ask.station,
                service_date: date(),
                depart_from: 0,
                depart_to: None,
                true_origin_crs: ask.true_origin,
                terminates_at: ask.terminates_at,
                stops_at: ask.stops_at,
                arrive_from: None,
                arrive_to: None,
                operators: None,
                stop_filter: None,
                across_midnight: false,
                after,
                limit: ask.limit,
            },
        )
        .await
        .unwrap()
        .expect("the day is published")
    }

    fn rows(page: &CallingPointDeparturePage) -> Vec<(String, String)> {
        page.departures
            .iter()
            .map(|row| {
                (
                    row["uid"].as_str().unwrap().to_string(),
                    row["station_crs"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    fn pair(uid: &str, crs: &str) -> (String, String) {
        (uid.to_string(), crs.to_string())
    }

    fn ask(station: &str) -> Ask<'_> {
        Ask {
            station,
            limit: 20,
            ..Ask::default()
        }
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_groups_code_reads_every_member_in_order_without_duplicates(pool: PgPool) {
        seed(&pool).await;
        let page = search(&pool, &zed_groups(), ask("ZHA"), None).await;
        assert_eq!(
            rows(&page),
            [
                pair("ZS0002", "ZHB"),
                pair("ZS0001", "ZHA"),
                pair("ZS0003", "ZHC"),
                pair("ZS0005", "ZHB"),
            ]
        );
        assert!(page.next_cursor.is_none());
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_member_and_a_station_in_no_group_stay_narrow(pool: PgPool) {
        seed(&pool).await;
        let groups = zed_groups();
        let page = search(&pool, &groups, ask("ZHB"), None).await;
        assert_eq!(rows(&page), [pair("ZS0002", "ZHB"), pair("ZS0005", "ZHB")]);
        let page = search(&pool, &groups, ask("ZHD"), None).await;
        assert_eq!(rows(&page), [pair("ZS0004", "ZHD")]);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn without_groups_a_search_is_the_exact_code(pool: PgPool) {
        seed(&pool).await;
        let page = search(&pool, &StationGroups::default(), ask("ZHA"), None).await;
        assert_eq!(rows(&page), [pair("ZS0001", "ZHA")]);
        // The unchanged entry point is the same search.
        let narrow = search_schedule_calling_point_departures(
            &pool,
            &CallingPointSearch {
                station_crs: "ZHA",
                service_date: date(),
                depart_from: 0,
                depart_to: None,
                true_origin_crs: None,
                terminates_at: None,
                stops_at: None,
                arrive_from: None,
                arrive_to: None,
                operators: None,
                stop_filter: None,
                across_midnight: false,
                after: None,
                limit: 20,
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(rows(&narrow), [pair("ZS0001", "ZHA")]);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn pages_cross_members_without_a_gap_or_a_repeat(pool: PgPool) {
        seed(&pool).await;
        let groups = zed_groups();
        for limit in [1, 2, 3] {
            let mut seen: Vec<(String, String)> = Vec::new();
            let mut after: Option<CallingPointDepartureCursor> = None;
            for _ in 0..10 {
                let page = search(
                    &pool,
                    &groups,
                    Ask {
                        limit,
                        ..ask("ZHA")
                    },
                    after.as_ref(),
                )
                .await;
                seen.extend(rows(&page));
                after = page.next_cursor;
                if after.is_none() {
                    break;
                }
            }
            assert_eq!(
                seen,
                [
                    pair("ZS0002", "ZHB"),
                    pair("ZS0001", "ZHA"),
                    pair("ZS0003", "ZHC"),
                    pair("ZS0005", "ZHB"),
                ],
                "page size {limit}"
            );
        }
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_groups_code_matches_every_member_as_the_stop_the_terminus_and_the_origin(
        pool: PgPool,
    ) {
        // Calls later at a member (`ZHB`) of the group.
        call(&pool, "ZT0001", "ZHX", "08:00:00", "ZHZ", "ZHX").await;
        call(&pool, "ZT0001", "ZHB", "08:30:00", "ZHZ", "ZHX").await;
        // Ends at a member (`ZHC`).
        call(&pool, "ZT0002", "ZHX", "08:10:00", "ZHC", "ZHX").await;
        // Began at a member (`ZHB`).
        call(&pool, "ZT0003", "ZHX", "08:20:00", "ZHZ", "ZHB").await;
        let groups = zed_groups();
        let uids = |page: &CallingPointDeparturePage| -> Vec<String> {
            rows(page).into_iter().map(|(uid, _)| uid).collect()
        };
        let station = ask("ZHX");

        let stops = |code| Ask {
            stops_at: Some(code),
            ..station
        };
        for (code, expected) in [
            // The group's code covers the member the train calls at
            // (`ZHB`) and the one it ends at (`ZHC`).
            ("ZHA", vec!["ZT0001", "ZT0002"]),
            // A member is narrow: only its own call, or its own terminus.
            ("ZHB", vec!["ZT0001"]),
            ("ZHC", vec!["ZT0002"]),
        ] {
            let page = search(&pool, &groups, stops(code), None).await;
            assert_eq!(uids(&page), expected, "stops at {code}");
        }
        let page = search(&pool, &StationGroups::default(), stops("ZHA"), None).await;
        assert!(uids(&page).is_empty(), "no groups: the exact code only");

        let terminates = |code| Ask {
            terminates_at: Some(code),
            ..station
        };
        for (code, expected) in [
            ("ZHA", vec!["ZT0002"]),
            ("ZHC", vec!["ZT0002"]),
            ("ZHB", vec![]),
        ] {
            let page = search(&pool, &groups, terminates(code), None).await;
            assert_eq!(uids(&page), expected, "terminates at {code}");
        }

        let starts = |code| Ask {
            true_origin: Some(code),
            ..station
        };
        for (code, expected) in [
            ("ZHA", vec!["ZT0003"]),
            ("ZHB", vec!["ZT0003"]),
            ("ZHC", vec![]),
        ] {
            let page = search(&pool, &groups, starts(code), None).await;
            assert_eq!(uids(&page), expected, "starts at {code}");
        }
    }

    /// The search's reads use the index the module docs name for every
    /// shape of station filter, a group's `= ANY(...)` included: `EXPLAIN`
    /// with sequential scans disabled, so a predicate that could not use an
    /// index would show a `Seq Scan` on the big table.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_search_reads_use_the_calling_point_index_for_a_group(pool: PgPool) {
        async fn plan(pool: &PgPool, sql: &str) -> String {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL enable_seqscan = off")
                .execute(&mut *tx)
                .await
                .unwrap();
            let lines: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {sql}"))
                .fetch_all(&mut *tx)
                .await
                .unwrap_or_else(|err| panic!("EXPLAIN {sql}: {err}"));
            tx.rollback().await.unwrap();
            lines.join("\n")
        }
        // Planner statistics from a table shaped like the real one.
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                 true_origin_crs, calling_point_arrival, destination_arrival) \
             SELECT '2099-11-04', 'D' || (i % 60), make_time(i % 24, i % 60, 0), 'U' || i, \
                    'O' || (i % 400), 'T' || (i % 90), make_time(i % 24, i % 60, 0), \
                    make_time(i % 24, i % 60, 0) \
             FROM generate_series(1, 20000) AS i",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("ANALYZE schedule_destination_departures")
            .execute(&pool)
            .await
            .unwrap();
        // The parameters in order: date, station, from, true origin,
        // stops_at, to, arrival from, arrival to, cursor time, cursor uid,
        // fetch, cursor day, range start, range end, operators, terminus.
        let literal = |sql: &str, origins: &str, stops: &str, terminus: &str| {
            let values = [
                "'2099-11-04'::date",
                "'O1'::text",
                "0::int4",
                origins,
                stops,
                "NULL::int4",
                "NULL::int4",
                "NULL::int4",
                "NULL::time",
                "NULL::text",
                "11::int8",
                "NULL::int2",
                "'00:00:00'::time",
                "NULL::time",
                "NULL::text[]",
                terminus,
            ];
            let mut sql = sql.to_string();
            // Highest first, so `$1` never eats the front of `$10`.
            for (index, value) in values.iter().enumerate().rev() {
                sql = sql.replace(&format!("${}", index + 1), value);
            }
            sql
        };
        let none = "NULL::text[]";
        let group = "ARRAY['ZHB', 'ZHC']::text[]";
        for (name, sql) in [
            ("same day", SAME_DAY_SEARCH_SQL.as_str()),
            ("later days", LATER_DAYS_SEARCH_SQL.as_str()),
        ] {
            for (shape, origins, stops, terminus) in [
                ("no filter", none, none, none),
                ("stops at a group", none, group, none),
                ("every filter a group", group, group, group),
            ] {
                let plan = plan(&pool, &literal(sql, origins, stops, terminus)).await;
                // A group as the terminus gives the planner the primary key's
                // `destination_crs` prefix too; either is an index read.
                assert!(
                    plan.contains("schedule_destination_departures_calling_point_idx")
                        || (shape == "every filter a group"
                            && plan
                                .contains("Index Scan using schedule_destination_departures_pkey")),
                    "{name}, {shape}: {plan}"
                );
                assert!(
                    !plan.contains("Seq Scan on schedule_destination_departures"),
                    "{name}, {shape}: {plan}"
                );
            }
        }
    }
}
