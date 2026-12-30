//! Render `common::LineStatusReport`/`LineStatus` as TfL-shaped JSON.
//! Ported from `src/render.py`. Deliberately independent of any
//! `#[serde(rename)]` on the stored types — the internal storage
//! representation (however `LineStatus` happens to serialize by default)
//! and the public `TfL` response shape are different concerns; this module
//! is the only place that knows the public shape, exactly like the
//! Python original builds its response dict by hand rather than relying
//! on dataclass field names.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use common::transit::TransitAttribution;
use common::{LineStatus, LineStatusReport, Severity};
use serde::Serialize;
use serde_json::Value;

use crate::data::queries;

/// SPDX-style `LicenseRef` for the Rail Data Marketplace data sharing
/// agreements (Darwin and the Knowledgebase feeds), an adapted Open
/// Government Licence v3.0; `/attribution` has the details.
pub const RDM_LICENCE: &str = "LicenseRef-RDM-Data-Sharing-Agreement";

/// SPDX-style `LicenseRef` for `TfL`'s transport data service terms, a
/// modified Open Government Licence v2.0.
pub const TFL_LICENCE: &str = "LicenseRef-TfL-Transport-Data-Service";

/// The Darwin and Knowledgebase Stations credits, joined as the site
/// footer joins them (`frontend/components/OpenDataAttribution.tsx` has
/// why): both prescribed strings stay intact. Do not paraphrase.
pub const NATIONAL_RAIL_CREDIT: &str = "powered by NationalRail (Train Information Services Ltd)";

/// Knowledgebase incidents carry no prescribed wording; their publisher is
/// credited by name, as on `/attribution`.
pub const KNOWLEDGEBASE_INCIDENTS_CREDIT: &str =
    "Incidents from the Knowledgebase, published by Rail Delivery Group";

/// `TfL`'s licence makes this exact wording a condition of use.
pub const TFL_CREDIT: &str = "Powered by TfL Open Data";

/// SPDX-style `LicenseRef` for Iarnród Éireann's realtime service: it
/// publishes no licence, the data is "provided as is" (`/attribution`,
/// `irish-rail-realtime`).
pub const IRISH_RAIL_REALTIME_LICENCE: &str = "LicenseRef-Irish-Rail-Realtime";

/// Iarnród Éireann's realtime credit, as the personal-token routes carry it
/// (`personal_tokens::IRISH_RAIL_REALTIME`).
pub const IRISH_RAIL_REALTIME_CREDIT: &str =
    "Live Irish Rail data from Iarnród Éireann, provided \"as is\".";

/// The National Transport Authority's GTFS timetable (Iarnród Éireann's
/// stations and lines), CC BY 4.0. The website's `/attribution` page
/// (`nta-gtfs`) has the same wording: do not paraphrase.
pub const NTA_GTFS_LICENCE: &str = "CC-BY-4.0";
pub const NTA_GTFS_CREDIT: &str = "Irish Rail timetable data © National Transport Authority, licensed under CC BY 4.0 (https://creativecommons.org/licenses/by/4.0/). The GTFS data is provided \"as is\", without warranty of any kind";

/// Translink's data via `OpenDataNI` (NI Railways' stations and lines), under
/// the Open Government Licence v3.0 (`/attribution`, `opendatani`).
pub const OPENDATANI_LICENCE: &str = "OGL-UK-3.0";
pub const OPENDATANI_CREDIT: &str = "Contains public sector information licensed under the Open Government Licence v3.0 (https://www.nationalarchives.gov.uk/doc/open-government-licence/version/3/). Translink data from OpenDataNI";

/// The credits an island of Ireland response needs: the timetable
/// catalogue's, for each network the answer draws on, then Iarnród
/// Éireann's realtime credit when it carries live board data.
pub fn island_of_ireland_attribution(
    republic: bool,
    northern: bool,
    live: bool,
) -> Vec<TransitAttribution> {
    let mut credits = Vec::new();
    if republic {
        credits.push(credit(NTA_GTFS_LICENCE, NTA_GTFS_CREDIT));
    }
    if northern {
        credits.push(credit(OPENDATANI_LICENCE, OPENDATANI_CREDIT));
    }
    if live {
        credits.push(credit(
            IRISH_RAIL_REALTIME_LICENCE,
            IRISH_RAIL_REALTIME_CREDIT,
        ));
    }
    credits
}

/// Which data a response element is built from, for its `attribution`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributionScope {
    /// A line's status: incidents and live samples.
    Status,
    /// A line's sample statistics: live samples only.
    Stats,
}

fn credit(licence: &str, text: &str) -> TransitAttribution {
    TransitAttribution {
        licence: licence.to_string(),
        text: text.to_string(),
    }
}

/// The credits a line's data needs, by where the line comes from: a
/// `TfL`-sourced line (`common::TFL_LINE_ID_PREFIX`) gets `TfL`'s; every
/// other line these routes serve (catalogue and custom lines) is built
/// from Darwin samples, plus Knowledgebase incidents for a status. Transit
/// lines never reach these routes (`source <> 'transit'`).
pub fn line_attribution(line_id: &str, scope: AttributionScope) -> Vec<TransitAttribution> {
    if line_id.starts_with(common::TFL_LINE_ID_PREFIX) {
        return vec![credit(TFL_LICENCE, TFL_CREDIT)];
    }
    let mut credits = vec![credit(RDM_LICENCE, NATIONAL_RAIL_CREDIT)];
    if scope == AttributionScope::Status {
        credits.push(credit(RDM_LICENCE, KNOWLEDGEBASE_INCIDENTS_CREDIT));
    }
    credits
}

/// Adds `attribution` for `line_id` to one stats row.
pub(crate) fn with_stats_attribution<T: HasAttribution>(mut row: T, line_id: &str) -> T {
    row.set_attribution(line_attribution(line_id, AttributionScope::Stats));
    row
}

/// A stats row that carries `attribution` on the line routes.
pub(crate) trait HasAttribution {
    fn set_attribution(&mut self, credits: Vec<TransitAttribution>);
}

/// A line's status report, TfL-shaped: `GET /Line/Mode/{mode}/Status`,
/// `GET /Line/{ids}/Status`, `GET /StopPoint/{crs}/Disruption` and the
/// status history.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "LineStatusReport")]
pub struct LineStatusReportJson {
    #[serde(rename = "$type")]
    #[ts(type = "\"DistantSignal.LineStatusReport\"")]
    pub type_: &'static str,
    pub id: String,
    pub name: String,
    pub mode_name: String,
    pub operators: Vec<String>,
    /// RFC 3339, `+00:00`.
    pub computed_at: String,
    pub line_statuses: Vec<LineStatusJson>,
    /// A line with a `TfL` counterpart merged away from `/public/lines`:
    /// the counterpart's current statuses (see
    /// [`to_tfl_shape_with_overlay`]). Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tfl_status: Option<Vec<LineStatusJson>>,
    /// The current-status routes' disruptions announced for the line that
    /// have not started yet ([`upcoming_json`]). Absent from the history
    /// and `StopPoint` routes.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub upcoming: Option<Vec<UpcomingDisruptionJson>>,
    /// The published timetable has no trains for the line today. Absent
    /// when it has some, and when that isn't known: no timetable for the
    /// day, one that couldn't be read, or a live train. Not part of
    /// `lineStatuses`, which can still have a disruption. Absent from the
    /// history routes.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub no_trains: Option<NoTrainsJson>,
    /// The credits the line's data needs ([`line_attribution`]), plus
    /// `TfL`'s with a `tflStatus` overlay.
    pub attribution: Vec<TransitAttribution>,
}

/// A day on which the published timetable has no trains for a line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "NoTrains")]
pub struct NoTrainsJson {
    /// The day, `YYYY-MM-DD` in London.
    pub date: chrono::NaiveDate,
    /// The next day with trains. Absent when it isn't known.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub next_date: Option<chrono::NaiveDate>,
    /// Buses run along at least part of the line that day.
    pub buses: bool,
}

impl From<crate::data::no_trains::NoTrains> for NoTrainsJson {
    fn from(none: crate::data::no_trains::NoTrains) -> Self {
        Self {
            date: none.date,
            next_date: none.next_date,
            buses: none.buses,
        }
    }
}

/// One status of a [`LineStatusReportJson`].
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "LineStatus")]
pub struct LineStatusJson {
    pub status_severity: i32,
    pub status_severity_description: &'static str,
    pub reason: String,
    pub data_quality: common::DataQuality,
    pub validity_periods: Vec<ValidityPeriodJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sample_stats: Option<SampleStatsJson>,
    pub sample_availability: SampleAvailabilityJson,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub full_coverage_stats: Option<SampleStatsJson>,
    pub full_coverage_availability: FullCoverageAvailabilityJson,
    /// Only with `?detail=true` (and always on `StopPoint`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub disruption: Option<DisruptionJson>,
}

/// A status's validity window, times RFC 3339 (`+00:00`).
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "ValidityPeriod")]
pub struct ValidityPeriodJson {
    pub from_date: String,
    pub to_date: Option<String>,
    pub is_now: bool,
}

/// A status's disruption detail.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "Disruption")]
pub struct DisruptionJson {
    pub category: String,
    pub description: String,
    pub affected_stops: Vec<String>,
    pub affected_routes: Vec<AffectedRouteJson>,
    pub source: Option<String>,
    pub impact_type: Option<String>,
}

/// One affected route of a [`DisruptionJson`], by CRS.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[ts(rename = "AffectedRoute")]
pub struct AffectedRouteJson {
    pub from: String,
    pub to: String,
}

/// One of a line's `upcoming` notes (2026-10-06): a disruption announced
/// for the line that has not started yet. `to` is exclusive and may be
/// `null` (no stated end); both RFC 3339 (`+00:00`).
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "UpcomingDisruption")]
pub struct UpcomingDisruptionJson {
    pub from: String,
    pub to: Option<String>,
    pub summary: String,
    pub incident_id: String,
}

/// A status's sample: `common::SampleStats` on the wire.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "SampleStats")]
pub struct SampleStatsJson {
    pub total: usize,
    pub delayed: usize,
    pub cancelled: usize,
    pub skipped: usize,
    pub avg_delay_minutes: f64,
}

/// Why `sampleStats` is (or isn't) there: `common::SampleAvailability`
/// without its stats, which `sampleStats` already carries.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(tag = "state", rename_all = "kebab-case")]
#[ts(rename = "SampleAvailability")]
pub enum SampleAvailabilityJson {
    NoCoverage,
    BelowThreshold { observed: usize, required: i64 },
    Available,
}

/// Why `fullCoverageStats` is (or isn't) there:
/// `common::FullCoverageAvailability` without its stats.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(tag = "state", rename_all = "kebab-case")]
#[ts(rename = "FullCoverageAvailability")]
pub enum FullCoverageAvailabilityJson {
    NotEnabled,
    Pending,
    Available,
}

pub fn to_tfl_shape(
    report: &LineStatusReport,
    computed_at: DateTime<Utc>,
    detail: bool,
) -> LineStatusReportJson {
    LineStatusReportJson {
        type_: "DistantSignal.LineStatusReport",
        id: report.id.clone(),
        name: report.name.clone(),
        mode_name: report.mode_name.clone(),
        operators: report.operators.clone(),
        computed_at: computed_at.to_rfc3339(),
        line_statuses: report
            .statuses
            .iter()
            .map(|s| status_to_json(s, detail))
            .collect(),
        tfl_status: None,
        upcoming: None,
        no_trains: None,
        attribution: line_attribution(&report.id, AttributionScope::Status),
    }
}

/// Like `to_tfl_shape`, but attaches a second line's current statuses under
/// a `tflStatus` field when `tfl_overlay` is `Some`. Used only by the
/// single-line detail endpoint (`routes/line_status.rs::get_line_status`)
/// for lines with a `TfL` counterpart merged away from `/public/lines` --
/// see `docs/superpowers/specs/2026-08-22-tfl-service-metrics-v2-design.md`
/// Area 1. `tfl_overlay`'s statuses are rendered through the same
/// `status_to_json` as the primary line, unchanged, so this never
/// constructs new `reason` text -- see that spec's hard constraint.
pub fn to_tfl_shape_with_overlay(
    report: &LineStatusReport,
    computed_at: DateTime<Utc>,
    detail: bool,
    tfl_overlay: Option<&[LineStatus]>,
) -> LineStatusReportJson {
    let mut out = to_tfl_shape(report, computed_at, detail);
    if let Some(statuses) = tfl_overlay {
        out.tfl_status = Some(statuses.iter().map(|s| status_to_json(s, detail)).collect());
        // The overlay is the `TfL` counterpart's own status.
        out.attribution.push(credit(TFL_LICENCE, TFL_CREDIT));
    }
    out
}

/// `upcoming` on a line-status report (2026-10-06): disruptions announced
/// for the line that have not started yet, soonest first. A note beside
/// `lineStatuses`, never part of a severity. `to` is exclusive and may be
/// `null` (no stated end).
pub fn upcoming_json(upcoming: &[common::UpcomingDisruption]) -> Vec<UpcomingDisruptionJson> {
    upcoming
        .iter()
        .map(|note| UpcomingDisruptionJson {
            from: note.from.to_rfc3339(),
            to: note.to.map(|to| to.to_rfc3339()),
            summary: note.summary.clone(),
            incident_id: note.incident_id.clone(),
        })
        .collect()
}

fn status_to_json(status: &LineStatus, detail: bool) -> LineStatusJson {
    LineStatusJson {
        status_severity: status.severity as i32,
        status_severity_description: severity_description(status.severity),
        reason: status.reason.clone(),
        data_quality: status.data_quality.clone(),
        validity_periods: vec![ValidityPeriodJson {
            from_date: status.validity.from_date.to_rfc3339(),
            to_date: status.validity.to_date.map(|d| d.to_rfc3339()),
            is_now: status.validity.is_now,
        }],
        sample_stats: status.sample_stats.as_ref().map(sample_stats_json),
        sample_availability: sample_availability_json(&status.sample_availability),
        full_coverage_stats: status.full_coverage_stats.as_ref().map(sample_stats_json),
        full_coverage_availability: full_coverage_availability_json(
            &status.full_coverage_availability,
        ),
        disruption: status
            .disruption
            .as_ref()
            .filter(|_| detail)
            .map(|disruption| DisruptionJson {
                category: disruption.category.clone(),
                description: disruption.description.clone(),
                affected_stops: disruption.affected_stops.clone(),
                affected_routes: disruption
                    .affected_routes
                    .iter()
                    .map(|r| AffectedRouteJson {
                        from: r.from_crs.clone(),
                        to: r.to_crs.clone(),
                    })
                    .collect(),
                source: disruption.source.clone(),
                impact_type: disruption.impact_type.clone(),
            }),
    }
}

fn severity_description(severity: Severity) -> &'static str {
    severity.description()
}

pub(crate) fn sample_stats_json(stats: &common::SampleStats) -> SampleStatsJson {
    SampleStatsJson {
        total: stats.total,
        delayed: stats.delayed,
        cancelled: stats.cancelled,
        skipped: stats.skipped,
        avg_delay_minutes: stats.avg_delay_minutes,
    }
}

pub(crate) fn sample_availability_json(
    availability: &common::SampleAvailability,
) -> SampleAvailabilityJson {
    match availability {
        common::SampleAvailability::NoCoverage => SampleAvailabilityJson::NoCoverage,
        common::SampleAvailability::BelowThreshold { observed, required } => {
            SampleAvailabilityJson::BelowThreshold {
                observed: *observed,
                required: *required,
            }
        }
        common::SampleAvailability::Available(_) => SampleAvailabilityJson::Available,
    }
}

/// Full-coverage analog of `sample_availability_json` -- same "never
/// duplicate the `SampleStats` payload a second time on the wire" posture
/// (`full_coverage_stats` above already carries it when present).
pub(crate) fn full_coverage_availability_json(
    availability: &common::FullCoverageAvailability,
) -> FullCoverageAvailabilityJson {
    match availability {
        common::FullCoverageAvailability::NotEnabled => FullCoverageAvailabilityJson::NotEnabled,
        common::FullCoverageAvailability::Pending => FullCoverageAvailabilityJson::Pending,
        common::FullCoverageAvailability::Available(_) => FullCoverageAvailabilityJson::Available,
    }
}

/// Hand-built camelCase JSON for one `common::StationDeparture` row, backing
/// `GET /public/stations/{crs}/departures`
/// (`docs/superpowers/specs/2026-09-03-trip-search-design.md` Decision 2).
/// Same rationale as `sample_stats_json`/`sample_availability_json` above:
/// a `#[serde(rename_all = "camelCase")]` wrapper around `StationDeparture`
/// directly would still emit its own un-renamed field names one level down
/// (`incidents.rs:53-59`'s documented pitfall). `headcode` is deliberately
/// omitted -- always `None` at the source
/// (`poller-ldbws/src/schema.rs:104-105`), and `TrackPinRequest` has no
/// field for it anyway.
/// `destination_names` is a `crs -> name` lookup (see
/// `queries::station_names_for_crs_batch`, the same batched
/// `LEFT JOIN stations` stand-in `routes::lines.rs`'s own multi-CRS
/// callers already use) -- `station_samples.departures` is a JSONB array,
/// not individual rows, so there is no per-row SQL join target the way
/// `TRACKED_TRAIN_STATE_SELECT` has for `train_tracking`'s single-row
/// reads; the caller (`routes::departures::get_station_departures`)
/// collects every row's `destination_crs`, resolves them all in one query,
/// and passes the resulting map in here. A code with no reference row is
/// simply absent from the map, and `destinationName` renders `null` --
/// the frontend's `stationLabel` falls back to the bare code, the same
/// convention this app uses everywhere else a name might not resolve.
pub(crate) fn station_departure_json(
    d: &common::StationDeparture,
    destination_names: &HashMap<String, String>,
) -> StationDepartureJson {
    // `true` only when BOTH a planned and a current platform are known AND
    // they differ -- a platform seen for the first time (`planned_platform:
    // None`, see `common::StationDeparture`'s own doc comment) is not a
    // "change", it's simply the first fact we have. Computed here, at
    // serialization time, rather than stored: it's a pure function of the
    // two persisted fields, so storing a third redundant value risks it
    // drifting out of sync with them.
    let platform_changed =
        d.platform.is_some() && d.planned_platform.is_some() && d.platform != d.planned_platform;
    StationDepartureJson {
        service_id: d.service_id.clone(),
        operator: d.operator.clone(),
        destination_crs: d.destination_crs.clone(),
        destination_name: destination_names
            .get(&d.destination_crs.to_uppercase())
            .cloned(),
        scheduled: d.scheduled.clone(),
        estimated: d.estimated.clone(),
        is_cancelled: d.is_cancelled,
        delay_minutes: d.delay_minutes,
        cancel_reason: d.cancel_reason.clone(),
        delay_reason: d.delay_reason.clone(),
        skipped_stations: d.skipped_stations.clone(),
        platform: d.platform.clone(),
        planned_platform: d.planned_platform.clone(),
        platform_changed,
        rsid: d.rsid.clone(),
        calling_points: d
            .calling_points
            .iter()
            .map(board_calling_point_json)
            .collect(),
        mode: d.mode.map(|mode| match mode {
            common::ServiceMode::Bus => BoardModeJson::Bus,
            common::ServiceMode::Ferry => BoardModeJson::Ferry,
            common::ServiceMode::Other => BoardModeJson::Other,
        }),
    }
}

/// One row of `GET /public/stations/{crs}/departures`: a live board row,
/// every absent value a present `null`, except `mode`, which is absent for
/// a train. `scheduled`/`estimated` are LDBWS's own strings.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "StationDeparture")]
pub(crate) struct StationDepartureJson {
    service_id: String,
    operator: String,
    destination_crs: String,
    destination_name: Option<String>,
    scheduled: String,
    estimated: String,
    is_cancelled: bool,
    delay_minutes: i32,
    cancel_reason: Option<String>,
    delay_reason: Option<String>,
    skipped_stations: Vec<String>,
    platform: Option<String>,
    planned_platform: Option<String>,
    platform_changed: bool,
    rsid: Option<String>,
    calling_points: Vec<BoardCallingPointJson>,
    // Absent for a train; `bus`, `ferry` or `other` (a mode newer than the
    // api) for the rest. Such a row is shown as the board has it, and is
    // never matched to a train.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    mode: Option<BoardModeJson>,
}

/// How a live board row travels when it is not a train.
#[derive(Debug, Clone, Copy, Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(rename = "BoardMode")]
pub(crate) enum BoardModeJson {
    Bus,
    Ferry,
    Other,
}

/// One `callingPoints` entry of [`StationDepartureJson`]. `st`/`et`/`at`
/// are LDBWS's own strings: `"HH:MM"` London local time, or for `et` a
/// status word ("On time", "Delayed", "Cancelled").
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "BoardCallingPoint")]
pub(crate) struct BoardCallingPointJson {
    crs: String,
    location_name: Option<String>,
    st: Option<String>,
    et: Option<String>,
    at: Option<String>,
    is_cancelled: bool,
}

/// One `callingPoints` entry of [`station_departure_json`]: the compact
/// stored `common::BoardCallingPoint` re-expanded to explicit camelCase
/// keys, every absent value a present `null` (same "never omitted" rule as
/// the row itself).
fn board_calling_point_json(cp: &common::BoardCallingPoint) -> BoardCallingPointJson {
    BoardCallingPointJson {
        crs: cp.crs.clone(),
        location_name: cp.location_name.clone(),
        st: cp.st.clone(),
        et: cp.et.clone(),
        at: cp.at.clone(),
        is_cancelled: cp.is_cancelled,
    }
}

/// Hand-built camelCase JSON for one CIF-derived schedule departure entry,
/// backing `GET /public/stations/{crs}/schedule-departures`. Operates on
/// the already-opaque `serde_json::Value` this table stores rather than
/// `schedule_query::ScheduleDeparture` -- `crates/api` deliberately does
/// NOT depend on `schedule-query` (a leaf parsing crate), the same
/// "opaque JSONB, never deserialized into the producer's own Rust type"
/// posture `schedule_line_population` already established (see this
/// plan's own Corrections section for why this departs from the design
/// doc's `&schedule_query::ScheduleDeparture` sketch). Missing/mistyped
/// fields fall back to `Value::Null`/`None` rather than panicking --
/// defensive against this table's producer and this function ever
/// silently drifting out of sync, matching this module's general
/// avoidance of `.unwrap()` on data that crossed a process boundary.
/// `scheduled` is stored as chrono's default `NaiveTime` JSON
/// serialization (`"HH:MM:SS"`); this trims it to `"HH:MM"`, matching the
/// design doc's own documented wire shape for this field.
///
/// `dayOffset` mirrors `calling_point_departure_json`'s own `originCrs`/
/// `destinationArrival` null-tolerance posture, but for a plain number
/// rather than a nullable one: `d`'s `day_offset` key is read with
/// `unwrap_or(0)`, not `Value::Null`, both when the key is missing (a
/// `schedule_network_departures` row published before
/// `schedule_query::ScheduleDeparture::day_offset` existed -- the same
/// rolling-deploy gap that field's own `#[serde(default)]` documents) and
/// when it is present but not a number. `0` is the correct fallback in
/// both cases: it is exactly the pre-existing "assume same day as the
/// search" behavior this field's addition is fixing forward from, not a
/// new failure mode. This is the field `TrackTrainForm.tsx::pickCifDeparture`
/// reads to combine the picked departure's bare `"HH:MM"` with the correct
/// calendar date -- see that function's own doc comment.
/// `destination_names` -- same batched `crs -> name` lookup and same
/// "absent from the map renders `null`" contract as
/// `station_departure_json`'s identical parameter; see its own doc
/// comment.
///
/// No `operator` field here, unlike `calling_point_departure_json` below
/// (added by the 2026-09-24 journey-leg-operator-filter plan). It is no
/// longer accurate to say the CIF SCHEDULE feed genuinely has none of
/// that -- a schedule's `BX` record now decodes an ATOC operator code
/// (`schedule_query::records::BasicSchedule::operator_atoc`) -- but
/// `schedule_network_departures`, the product this function reads, was
/// never extended to carry it through the resolution/ingest pipeline that
/// populates it; doing so was out of scope for that plan (only
/// `schedule_destination_departures`-backed products gained an `operator`
/// field). This function's own behavior is unchanged; this paragraph only
/// corrects that stale claim.
/// `d[key]`, a stored `"HH:MM:SS"`, trimmed to `"HH:MM"`; `null` when
/// absent (a row published before the field existed, or no public time).
fn hh_mm(d: &Value, key: &str) -> Option<String> {
    d.get(key)
        .and_then(Value::as_str)
        .map(|s| s.chars().take(5).collect::<String>())
}

/// The served time of a stored row: `"HH:MM"` of the public time at
/// `public_key`, else of the working time at `working_key` when the call has
/// no public time in that direction (or the row predates public times), with
/// the day offset of whichever is served. `working_offset` is the stored
/// working time's own day offset; the public one is the same day unless
/// rounding straddles midnight (a 23:59H working arrival is a 00:00 public
/// one), the same rule as `trip_leg_details::public_day_offset`.
pub(crate) fn public_else_working(
    d: &Value,
    public_key: &str,
    working_key: &str,
    working_offset: u64,
) -> (Option<String>, u64) {
    let time = |key: &str| {
        d.get(key)
            .and_then(Value::as_str)
            .and_then(|s| chrono::NaiveTime::parse_from_str(s, "%H:%M:%S").ok())
    };
    let working = time(working_key);
    let Some(public) = time(public_key) else {
        return (hh_mm(d, working_key), working_offset);
    };
    let offset = match working.map(|working| public.signed_duration_since(working)) {
        Some(gap) if gap < -chrono::Duration::hours(12) => working_offset + 1,
        Some(gap) if gap > chrono::Duration::hours(12) => working_offset.saturating_sub(1),
        _ => working_offset,
    };
    (Some(public.format("%H:%M").to_string()), offset)
}

/// `scheduled` is the public (GBTT) departure the station screens show,
/// else the working (WTT) one, truncated to the minute, where the call has no
/// public departure or the row predates public times; `dayOffset` is
/// `scheduled`'s. `publicDeparture` is the public time alone (`null` when
/// there is none) and `workingDeparture` (with its own `workingDayOffset`)
/// the working one: `scheduled`/`dayOffset` were the working time until
/// 2026-10-20, and a pin made from a row should still use it, as
/// schedule matching keys on the working time. See
/// docs/superpowers/specs/2026-10-01-working-vs-public-times-design.md §9.
pub(crate) fn schedule_departure_json(
    d: &Value,
    destination_names: &HashMap<String, String>,
) -> ScheduleDepartureJson {
    let working_day_offset = d.get("day_offset").and_then(Value::as_u64).unwrap_or(0);
    let (scheduled, day_offset) =
        public_else_working(d, "public_departure", "scheduled", working_day_offset);
    // `.filter(...)`: `schedule_network_departures` is published by
    // `schedule-reference` (`crates/schedule-query::resolve`'s
    // `departures_by_crs`), which resolves a destination TIPLOC to
    // whatever CRS it has -- X-prefixed Network Rail pseudo-codes for a
    // junction/depot included, see `queries::is_bookable_crs`'s own doc
    // comment. `api` never re-checks that at write time (this table is
    // stored opaquely, see this function's own doc comment), so this read
    // site is where it must be filtered before it reaches the wire --
    // otherwise a service whose true destination is really a non-station
    // pseudo-CRS (e.g. `VICTRCR` -> `XVR`) would render `destinationCrs`
    // as if it were a real station.
    let destination_crs = d
        .get("destination_crs")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|crs| queries::is_bookable_crs(crs));
    let destination_name = destination_crs
        .as_deref()
        .and_then(|crs| destination_names.get(&crs.to_uppercase()))
        .cloned();
    ScheduleDepartureJson {
        uid: row_uid(d),
        scheduled,
        public_departure: hh_mm(d, "public_departure"),
        working_departure: hh_mm(d, "scheduled"),
        working_day_offset,
        day_offset,
        station_crs: None,
        station_label: None,
        destination_crs,
        destination_name,
        origin_crs: None,
        origin_name: None,
        live: None,
        service: crate::data::schedule_services::ServiceModeFields::default(),
    }
}

/// A stored row's `uid`.
fn row_uid(d: &Value) -> Option<String> {
    d.get("uid").and_then(Value::as_str).map(str::to_string)
}

/// One row of `GET /public/stations/{crs}/schedule-departures`
/// ([`schedule_departure_json`]): the timetabled departure, the train's true
/// origin and its live state and service mode, which the route fills in.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "ScheduleDepartureRow")]
pub(crate) struct ScheduleDepartureJson {
    /// `null` only for a stored row without one, which `schedule-reference`
    /// never writes: typed as always set.
    #[ts(type = "string")]
    pub uid: Option<String>,
    /// `null` only for a stored row with no departure time, which a
    /// departure row always has: typed as always set.
    #[ts(type = "string")]
    pub scheduled: Option<String>,
    pub public_departure: Option<String>,
    pub working_departure: Option<String>,
    pub working_day_offset: u64,
    pub day_offset: u64,
    /// The CRS of the station the departure is from: the station asked
    /// for, or on a platform group's board (St Pancras `STP`) the member
    /// the train departs from (`SPL`, `SPX`). The route fills it in:
    /// typed as always set.
    #[ts(type = "string")]
    pub station_crs: Option<String>,
    /// A short label for a member's departures on its group's board
    /// ("Eurostar", "Crossrail platforms"), read from the member's name;
    /// `null` for the group's own departures, on a station that is not a
    /// group's, and for a member whose name says nothing to tell it apart.
    pub station_label: Option<String>,
    pub destination_crs: Option<String>,
    pub destination_name: Option<String>,
    pub origin_crs: Option<String>,
    pub origin_name: Option<String>,
    pub live: Option<crate::routes::line_trains_summary::LiveSummary>,
    #[serde(flatten)]
    pub service: crate::data::schedule_services::ServiceModeFields,
}

/// One `GET /public/trains/search` result row. Sibling of
/// `schedule_departure_json` above, same "hand-built camelCase over an
/// opaque JSONB element" convention. Replaces `destination_departure_json`
/// (destination-first search) in place -- see
/// docs/superpowers/specs/2026-09-08-calling-point-train-search-design.md.
///
/// * `stationCrs` is the calling point each row was read at: the
///   caller-supplied, normalized required search parameter, or when that
///   is a platform group's public CRS (`station_crs_groups`, DS-638) the
///   member the row was read at, so it can differ between rows of one
///   response. `stationLabel` (set by the route, `null` here) names a
///   member.
/// * `originCrs` is read from `d`'s `true_origin_crs` field (nullable --
///   `null` when the schedule's own true origin TIPLOC never resolved).
///   This is a BREAKING rename in meaning from the old `originCrs`, which
///   used to mean "the calling point of this row" -- that role moves to
///   `stationCrs`. There is exactly one consumer of this route in this
///   repository (`TrainSearchForm.tsx`), updated in lockstep, so this is
///   not a compatibility concern.
/// * `destinationCrs` keeps its name and meaning (the schedule's true
///   destination) but is no longer caller-supplied and fixed -- it now
///   varies per row and is read out of `d`, the same shape switch
///   `schedule_departure_json` already uses for its own destination field.
///
/// `scheduled` and `destinationArrival` are the public times, else the
/// working ones where the call has none in that direction, trimmed from the
/// stored `"HH:MM:SS"` to `"HH:MM"`, like `schedule_departure_json`'s
/// `scheduled`; `destinationArrivalDayOffset` is `destinationArrival`'s.
/// `workingDeparture`/`workingDestinationArrival` are the working times
/// (what `scheduled`/`destinationArrival` were until 2026-10-20).
///
/// `destinationArrivalDayOffset` mirrors `schedule_departure_json`'s own
/// `dayOffset` null-tolerance posture (a plain number, `unwrap_or(0)`, not
/// `Value::Null`): it is read as `0` both when the key is missing (a
/// `schedule_destination_departures` row published before
/// `schedule_query::DestinationDeparture::destination_arrival_day_offset`
/// existed) and when it is present but not a number. `0` is the correct
/// fallback in both cases -- "assume same day as the departure", the
/// previous behavior this field's addition is fixing forward from, not a
/// new failure mode.
///
/// **`originCrs`/`destinationCrs` are filtered through
/// `queries::is_bookable_crs`, blanking an X-prefixed Network Rail
/// pseudo-code to `null`.** `d`'s `true_origin_crs`/`destination_crs` are
/// resolved by `schedule_query::resolve::departures_by_destination_crs`
/// via `parser::resolve_tiploc_crs`, which -- unlike `resolve` -- applies
/// NO X-prefixed exclusion (see `resolve.rs`'s own `unresolved_destination_key`
/// doc comment). This function used to pass both fields straight through
/// unfiltered, the same gap `is_bookable_crs`'s own doc comment cites real
/// production evidence for at three OTHER display-bound call sites
/// (`schedule_matching::find_schedule_match`, `routes::lines::get_line_trains`,
/// `schedule_departure_json` above) but had not yet been closed here --
/// this function's own opaque-JSONB read site is exactly where that filter
/// has to apply, the same reasoning `schedule_departure_json`'s own doc
/// comment gives for its own `destination_crs`.
///
/// **`destinationName` resolves `destinationCrs` (after the filter above)
/// through `destination_names`, the same batched `crs -> name` lookup and
/// "absent from the map renders `null`" contract as
/// `station_departure_json`/`schedule_departure_json`'s identical
/// parameter.** This function did not have this field at all before: `GET
/// /public/trains/search` and `GET /Journeys/{id}/legs/{id}/candidates`
/// (this function's two real callers) rendered a bare `destinationCrs`
/// code with no name, unlike every other departure board this crate
/// serves -- see `resolve.rs`'s own `unresolved_destination_key` doc
/// comment, which used to cite this exact gap ("does not look up a
/// display name for `destinationCrs` today, for any value").
/// `TrainSearchForm.tsx`'s results table rendered
/// `originCrs ?? '?' → stationCrs → destinationCrs ?? '?'` -- bare CRS
/// codes only -- as a direct consequence.
///
/// **`identity` is the CIF Train Identity** (the `BS` record's headcode,
/// e.g. `"1S00"`; `d`'s `headcode`, `schedule_query::records::BasicSchedule::headcode`),
/// a string or an explicit `null`: `null` for a blank one, or for a row
/// published before `schedule_destination_departures.headcode` existed
/// (filled at that day's next publish). Added 2026-10-09.
pub(crate) fn calling_point_departure_json(
    d: &Value,
    station_crs: &str,
    destination_names: &HashMap<String, String>,
) -> CallingPointDepartureJson {
    let (scheduled, _) = public_else_working(d, "public_departure", "scheduled", 0);
    let origin_crs = d
        .get("true_origin_crs")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|crs| queries::is_bookable_crs(crs));
    let destination_crs = d
        .get("destination_crs")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|crs| queries::is_bookable_crs(crs));
    let destination_name = destination_crs
        .as_deref()
        .and_then(|crs| destination_names.get(&crs.to_uppercase()));
    // `destination_arrival` is absent from `d` both when the key is
    // missing and when it is JSON `null` -- either way this ends up
    // `None` (unless there is a public one), and `json!`'s `None::<String>`
    // still serializes as an explicit `null` below, matching `originCrs`'s
    // own null handling.
    let working_destination_arrival_day_offset = d
        .get("destination_arrival_day_offset")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let (destination_arrival, destination_arrival_day_offset) = public_else_working(
        d,
        "public_destination_arrival",
        "destination_arrival",
        working_destination_arrival_day_offset,
    );
    CallingPointDepartureJson {
        uid: row_uid(d),
        scheduled,
        station_crs: station_crs.to_string(),
        station_label: None,
        origin_crs,
        destination_crs,
        destination_name: destination_name.cloned(),
        destination_arrival,
        destination_arrival_day_offset,
        // The public (GBTT) and working (WTT) times alone; `scheduled`/
        // `destinationArrival` are the public ones, else the working ones.
        public_departure: hh_mm(d, "public_departure"),
        public_destination_arrival: hh_mm(d, "public_destination_arrival"),
        working_departure: hh_mm(d, "scheduled"),
        working_destination_arrival: hh_mm(d, "destination_arrival"),
        operator: d
            .get("operator_atoc")
            .and_then(Value::as_str)
            .map(str::to_string),
        identity: d
            .get("headcode")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

/// One calling-point departure ([`calling_point_departure_json`]): the
/// fields every train-search row starts from.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CallingPointDepartureJson {
    /// `null` only for a stored row without one, which `schedule-reference`
    /// never writes: typed as always set.
    #[ts(type = "string")]
    pub uid: Option<String>,
    pub scheduled: Option<String>,
    /// The CRS of the station the call is at: the station asked for, or
    /// on a platform group's search (St Pancras `STP`, Paddington `PAD`)
    /// the member the train calls at (`SPL`, `SPX`, `PDX`).
    pub station_crs: String,
    /// A short label for a member's calls on its group's search
    /// ("Eurostar", "Crossrail platforms", "High level"), read from the
    /// member's name; `null` for the group's own calls, on a station that
    /// is not a group's, and for a member whose name says nothing to tell
    /// it apart (then `stationCrs` is all there is).
    pub station_label: Option<String>,
    pub origin_crs: Option<String>,
    pub destination_crs: Option<String>,
    pub destination_name: Option<String>,
    pub destination_arrival: Option<String>,
    pub destination_arrival_day_offset: u64,
    pub public_departure: Option<String>,
    pub public_destination_arrival: Option<String>,
    pub working_departure: Option<String>,
    pub working_destination_arrival: Option<String>,
    /// The operator's ATOC code.
    pub operator: Option<String>,
    /// The CIF Train Identity (headcode, e.g. `1S00`).
    pub identity: Option<String>,
}

/// One `GET /public/lines/{id}/trains?date=` result entry -- an
/// unprocessed `schedule_line_population` entry (`entry`, the exact same
/// opaque-JSONB pass-through `get_line_schedule` already returns for the
/// whole population, unchanged shape) paired with live status from the
/// shared `trains`/`train_current_state` tables, when a row already
/// exists for that `train_uid/date`. See
/// docs/superpowers/specs/2026-09-09-mcp-schedule-data-follow-up-design.md
/// §5.3.
///
/// `live` is `None` for a train nobody has ever tracked, searched via
/// `GET /Train/by-uid`, or that TRUST hasn't activated yet -- an honest,
/// expected, common gap (this function never fabricates a status), not an
/// error. Deliberately does NOT surface `PublicTrainState::calling_points`
/// or `::journey_stops` inside `liveStatus` -- `callingPoints` at the top
/// level always comes from `entry` (the population's own calling points),
/// and per-stop journey overlays are out of scope for this batched route
/// (spec §5.3, Decision point 3); a caller wanting a specific train's full
/// overlay still calls `GET /Train/by-uid/{uid}/{date}` for that one
/// train.
///
/// The schedule side's own origin/destination, resolved from the first and
/// last entries of `entry`'s `calling_points` (TIPLOC -> CRS -> name, the
/// same chain `data::journey::apply_station_names` already runs for the
/// single-train journey view) by `routes::lines::get_line_trains` before
/// calling [`line_train_json`]. Added so a line's "Trains running today"
/// panel (`frontend/app/lines/[id]/LineTrainsResults.tsx`) can name a
/// route from the schedule alone when `live` is `None` or itself has no
/// resolved origin/destination -- previously the row's ENTIRE label came
/// from `live.originCrs`/`live.destinationCrs`, so any live record with no
/// schedule match rendered as a bare "Unknown station" (2026-09-22 UX
/// review §4.1). All four fields are independently optional: a TIPLOC with
/// no `stanox_crs` row, or a CRS with no `stations` row, degrades that one
/// end rather than the whole entry.
#[derive(Debug, Default, Clone)]
pub(crate) struct ScheduleRouteEndpoints {
    pub origin_crs: Option<String>,
    pub origin_name: Option<String>,
    pub destination_crs: Option<String>,
    pub destination_name: Option<String>,
}

/// Maintenance note: `liveStatus`'s field list is hand-picked from
/// `PublicTrainState`, not a serialization of the whole struct (a plain
/// `Json(state)` can't drop `calling_points`/`journey_stops` the way this
/// function deliberately does) -- a future field added to
/// `PublicTrainState` will NOT automatically appear here. Update this
/// function's own `json!` block too if that ever matters for this route.
///
/// `uid` and `calling_points` are the population entry's own fields as raw
/// JSON (projected by `queries::list_line_train_entries`), embedded in the
/// response verbatim -- the calling points are nearly the whole of a
/// population, which reaches 31 MB of JSON text for one line, so decoding
/// them into a `Value` just to re-encode them was pure heap churn.
pub(crate) fn line_train_json(
    uid: Box<serde_json::value::RawValue>,
    calling_points: Box<serde_json::value::RawValue>,
    live: Option<&crate::data::trains::PublicTrainState>,
    schedule_route: &ScheduleRouteEndpoints,
    membership: LineMembershipJson,
    service_mode: crate::data::schedule_services::ServiceMode,
) -> LineTrainJson {
    LineTrainJson {
        service: crate::data::schedule_services::ServiceModeFields(service_mode),
        uid,
        calling_points,
        membership,
        schedule_origin_crs: schedule_route.origin_crs.clone(),
        schedule_origin_name: schedule_route.origin_name.clone(),
        schedule_destination_crs: schedule_route.destination_crs.clone(),
        schedule_destination_name: schedule_route.destination_name.clone(),
        live_status: live.map(|s| LineTrainLiveStatusJson {
            // Deprecated (DS-534): always `0`; see `PublicTrainState::trains_id`.
            trains_id: 0,
            train_id: s.train_id.clone(),
            origin_crs: s.origin_crs.clone(),
            origin_name: s.origin_name.clone(),
            destination_crs: s.destination_crs.clone(),
            destination_name: s.destination_name.clone(),
            scheduled_departure: s.scheduled_departure,
            status: s.status.clone(),
            last_reported_location: s.last_reported_location.clone(),
            last_event_type: s.last_event_type.clone(),
            delay_minutes: s.delay_minutes,
            delay_basis: s.delay_basis,
            delay_provisional: s.delay_provisional,
            next_calling_point: s.next_calling_point.clone(),
            eta_next: s.eta_next,
            eta_source: s.eta_source.clone(),
            operator_code: s.operator_code.clone(),
            operator_name: s.operator_name.clone(),
            cancelled: s.cancelled,
            cancel_reason_code: s.cancel_reason_code.clone(),
            cancel_reason: s.cancel_reason.clone(),
            change_of_origin_reason_code: s.change_of_origin_reason_code.clone(),
            change_of_origin_reason: s.change_of_origin_reason.clone(),
        }),
    }
}

/// One `GET /public/lines/{id}/trains` result entry, as built by
/// [`line_train_json`]. Same wire shape the route has always had (it used
/// to be a `json!` object with exactly these keys).
#[derive(Debug, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "LineTrainEntry")]
pub(crate) struct LineTrainJson {
    #[ts(type = "string")]
    uid: Box<serde_json::value::RawValue>,
    /// The population entry's own calling points, verbatim.
    #[ts(as = "Option<Vec<crate::ts_values::LineTrainCallingPoint>>")]
    calling_points: Box<serde_json::value::RawValue>,
    schedule_origin_crs: Option<String>,
    schedule_origin_name: Option<String>,
    schedule_destination_crs: Option<String>,
    schedule_destination_name: Option<String>,
    live_status: Option<LineTrainLiveStatusJson>,
    #[serde(flatten)]
    membership: LineMembershipJson,
    /// `serviceMode`/`liveTracking` for the entry itself, so a bus with no
    /// `liveStatus` (it never has one) is still labelled.
    #[serde(flatten)]
    service: crate::data::schedule_services::ServiceModeFields,
}

/// A line train's membership of the line, from its population entry
/// (docs/superpowers/specs/2026-10-06-line-membership-design.md): `scope`
/// (`line`/`shared`/`touch`), `direction` (`up`/`down`/`loop`, by the
/// line's catalogue order), the run's first/last line station
/// (`runFirstCrs`/`runLastCrs`) and `lineDue`, the first public call on
/// the line. Each field is omitted when absent -- every one of them on a
/// population published before membership existed, and the run fields
/// for a `touch` train -- so an old response is byte-for-byte unchanged.
#[derive(Debug, Default, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LineMembershipJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<crate::ts_values::LineTrainScope>")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<crate::ts_values::LineDirection>")]
    pub direction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub run_first_crs: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub run_last_crs: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub line_due: Option<LineDueJson>,
}

/// `lineDue`: Europe/London local `HH:MM:SS`, `dayOffset` days after the
/// service date.
#[derive(Debug, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "LineDue")]
pub(crate) struct LineDueJson {
    pub time: String,
    pub day_offset: i32,
}

/// A line train's live state, when a `trains` row exists for it: a
/// hand-picked subset of `PublicTrainState` (no calling points or journey
/// stops).
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "LineTrainLiveStatus")]
pub(crate) struct LineTrainLiveStatusJson {
    trains_id: i64,
    train_id: Option<String>,
    origin_crs: Option<String>,
    origin_name: Option<String>,
    destination_crs: Option<String>,
    destination_name: Option<String>,
    scheduled_departure: Option<DateTime<Utc>>,
    #[ts(as = "Option<crate::ts_values::JourneyStatus>")]
    status: Option<String>,
    last_reported_location: Option<String>,
    last_event_type: Option<String>,
    delay_minutes: Option<i32>,
    delay_basis: Option<crate::data::stop_delay::DelayBasis>,
    delay_provisional: bool,
    next_calling_point: Option<String>,
    eta_next: Option<DateTime<Utc>>,
    #[ts(as = "Option<crate::ts_values::EtaSource>")]
    eta_source: Option<String>,
    operator_code: Option<String>,
    operator_name: Option<String>,
    cancelled: bool,
    cancel_reason_code: Option<String>,
    cancel_reason: Option<String>,
    change_of_origin_reason_code: Option<String>,
    change_of_origin_reason: Option<String>,
}

/// The `json!` renderers before these bodies were typed, verbatim, so
/// the typed bodies are checked against them.
#[cfg(test)]
pub(crate) mod legacy {
    use std::collections::HashMap;

    use chrono::{DateTime, Utc};
    use common::{LineStatus, LineStatusReport, Severity};
    use serde_json::{Value, json};

    use crate::data::queries;

    pub(crate) fn attribution_json(credits: &[crate::render::TransitAttribution]) -> Value {
        Value::Array(
            credits
                .iter()
                .map(|c| json!({ "licence": c.licence, "text": c.text }))
                .collect(),
        )
    }

    pub(crate) fn to_tfl_shape(
        report: &LineStatusReport,
        computed_at: DateTime<Utc>,
        detail: bool,
    ) -> Value {
        json!({
            "$type": "DistantSignal.LineStatusReport",
            "id": report.id,
            "name": report.name,
            "modeName": report.mode_name,
            "operators": report.operators,
            "computedAt": computed_at.to_rfc3339(),
            "lineStatuses": report.statuses.iter().map(|s| status_to_json(s, detail)).collect::<Vec<_>>(),
            "attribution": attribution_json(&crate::render::line_attribution(&report.id, crate::render::AttributionScope::Status)),
        })
    }

    pub(crate) fn to_tfl_shape_with_overlay(
        report: &LineStatusReport,
        computed_at: DateTime<Utc>,
        detail: bool,
        tfl_overlay: Option<&[LineStatus]>,
    ) -> Value {
        let mut out = to_tfl_shape(report, computed_at, detail);
        if let Some(statuses) = tfl_overlay {
            out["tflStatus"] =
                Value::Array(statuses.iter().map(|s| status_to_json(s, detail)).collect());
            let mut credits = crate::render::line_attribution(
                &report.id,
                crate::render::AttributionScope::Status,
            );
            // The overlay is the `TfL` counterpart's own status.
            credits.push(crate::render::TransitAttribution {
                licence: crate::render::TFL_LICENCE.to_string(),
                text: crate::render::TFL_CREDIT.to_string(),
            });
            out["attribution"] = attribution_json(&credits);
        }
        out
    }

    pub(crate) fn upcoming_json(upcoming: &[common::UpcomingDisruption]) -> Value {
        Value::Array(
            upcoming
                .iter()
                .map(|note| {
                    json!({
                        "from": note.from.to_rfc3339(),
                        "to": note.to.map(|to| to.to_rfc3339()),
                        "summary": note.summary,
                        "incidentId": note.incident_id,
                    })
                })
                .collect(),
        )
    }

    pub(crate) fn status_to_json(status: &LineStatus, detail: bool) -> Value {
        let mut out = json!({
            "statusSeverity": status.severity as i32,
            "statusSeverityDescription": severity_description(status.severity),
            "reason": status.reason,
            "dataQuality": status.data_quality,
            "validityPeriods": [
                {
                    "fromDate": status.validity.from_date.to_rfc3339(),
                    "toDate": status.validity.to_date.map(|d| d.to_rfc3339()),
                    "isNow": status.validity.is_now,
                }
            ],
        });

        if let Some(stats) = &status.sample_stats {
            out["sampleStats"] = sample_stats_json(stats);
        }

        out["sampleAvailability"] = sample_availability_json(&status.sample_availability);

        if let Some(stats) = &status.full_coverage_stats {
            out["fullCoverageStats"] = sample_stats_json(stats);
        }

        out["fullCoverageAvailability"] =
            full_coverage_availability_json(&status.full_coverage_availability);

        if detail && let Some(disruption) = &status.disruption {
            out["disruption"] = json!({
                "category": disruption.category,
                "description": disruption.description,
                "affectedStops": disruption.affected_stops,
                "affectedRoutes": disruption.affected_routes.iter().map(|r| json!({
                    "from": r.from_crs,
                    "to": r.to_crs,
                })).collect::<Vec<_>>(),
                "source": disruption.source,
                "impactType": disruption.impact_type,
            });
        }

        out
    }

    pub(crate) fn severity_description(severity: Severity) -> &'static str {
        severity.description()
    }

    pub(crate) fn sample_stats_json(stats: &common::SampleStats) -> Value {
        json!({
            "total": stats.total,
            "delayed": stats.delayed,
            "cancelled": stats.cancelled,
            "skipped": stats.skipped,
            "avgDelayMinutes": stats.avg_delay_minutes,
        })
    }

    pub(crate) fn sample_availability_json(availability: &common::SampleAvailability) -> Value {
        match availability {
            common::SampleAvailability::NoCoverage => json!({ "state": "no-coverage" }),
            common::SampleAvailability::BelowThreshold { observed, required } => {
                json!({ "state": "below-threshold", "observed": observed, "required": required })
            }
            common::SampleAvailability::Available(_) => json!({ "state": "available" }),
        }
    }

    pub(crate) fn full_coverage_availability_json(
        availability: &common::FullCoverageAvailability,
    ) -> Value {
        match availability {
            common::FullCoverageAvailability::NotEnabled => json!({ "state": "not-enabled" }),
            common::FullCoverageAvailability::Pending => json!({ "state": "pending" }),
            common::FullCoverageAvailability::Available(_) => json!({ "state": "available" }),
        }
    }

    pub(crate) fn station_departure_json(
        d: &common::StationDeparture,
        destination_names: &HashMap<String, String>,
    ) -> Value {
        // `true` only when BOTH a planned and a current platform are known AND
        // they differ -- a platform seen for the first time (`planned_platform:
        // None`, see `common::StationDeparture`'s own doc comment) is not a
        // "change", it's simply the first fact we have. Computed here, at
        // serialization time, rather than stored: it's a pure function of the
        // two persisted fields, so storing a third redundant value risks it
        // drifting out of sync with them.
        let platform_changed = d.platform.is_some()
            && d.planned_platform.is_some()
            && d.platform != d.planned_platform;
        json!({
            "serviceId": d.service_id,
            "operator": d.operator,
            "destinationCrs": d.destination_crs,
            "destinationName": destination_names.get(&d.destination_crs.to_uppercase()),
            "scheduled": d.scheduled,
            "estimated": d.estimated,
            "isCancelled": d.is_cancelled,
            "delayMinutes": d.delay_minutes,
            "cancelReason": d.cancel_reason,
            "delayReason": d.delay_reason,
            "skippedStations": d.skipped_stations,
            "platform": d.platform,
            "plannedPlatform": d.planned_platform,
            "platformChanged": platform_changed,
            "rsid": d.rsid,
            "callingPoints": d.calling_points.iter().map(board_calling_point_json).collect::<Vec<_>>(),
        })
    }

    pub(crate) fn board_calling_point_json(cp: &common::BoardCallingPoint) -> Value {
        json!({
            "crs": cp.crs,
            "locationName": cp.location_name,
            "st": cp.st,
            "et": cp.et,
            "at": cp.at,
            "isCancelled": cp.is_cancelled,
        })
    }

    pub(crate) fn hh_mm(d: &Value, key: &str) -> Option<String> {
        d.get(key)
            .and_then(Value::as_str)
            .map(|s| s.chars().take(5).collect::<String>())
    }

    pub(crate) fn schedule_departure_json(
        d: &Value,
        destination_names: &HashMap<String, String>,
    ) -> Value {
        let working_day_offset = d.get("day_offset").and_then(Value::as_u64).unwrap_or(0);
        let (scheduled, day_offset) = crate::render::public_else_working(
            d,
            "public_departure",
            "scheduled",
            working_day_offset,
        );
        // `.filter(...)`: `schedule_network_departures` is published by
        // `schedule-reference` (`crates/schedule-query::resolve`'s
        // `departures_by_crs`), which resolves a destination TIPLOC to
        // whatever CRS it has -- X-prefixed Network Rail pseudo-codes for a
        // junction/depot included, see `queries::is_bookable_crs`'s own doc
        // comment. `api` never re-checks that at write time (this table is
        // stored opaquely, see this function's own doc comment), so this read
        // site is where it must be filtered before it reaches the wire --
        // otherwise a service whose true destination is really a non-station
        // pseudo-CRS (e.g. `VICTRCR` -> `XVR`) would render `destinationCrs`
        // as if it were a real station.
        let destination_crs = d
            .get("destination_crs")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|crs| queries::is_bookable_crs(crs));
        let destination_name = destination_crs
            .as_deref()
            .and_then(|crs| destination_names.get(&crs.to_uppercase()));
        json!({
            "uid": d.get("uid").cloned().unwrap_or(Value::Null),
            "scheduled": scheduled,
            "publicDeparture": hh_mm(d, "public_departure"),
            "workingDeparture": hh_mm(d, "scheduled"),
            "workingDayOffset": working_day_offset,
            "dayOffset": day_offset,
            "destinationCrs": destination_crs,
            "destinationName": destination_name,
        })
    }

    pub(crate) fn calling_point_departure_json(
        d: &Value,
        station_crs: &str,
        destination_names: &HashMap<String, String>,
    ) -> Value {
        let (scheduled, _) =
            crate::render::public_else_working(d, "public_departure", "scheduled", 0);
        let origin_crs = d
            .get("true_origin_crs")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|crs| queries::is_bookable_crs(crs));
        let destination_crs = d
            .get("destination_crs")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|crs| queries::is_bookable_crs(crs));
        let destination_name = destination_crs
            .as_deref()
            .and_then(|crs| destination_names.get(&crs.to_uppercase()));
        // `destination_arrival` is absent from `d` both when the key is
        // missing and when it is JSON `null` -- either way this ends up
        // `None` (unless there is a public one), and `json!`'s `None::<String>`
        // still serializes as an explicit `null` below, matching `originCrs`'s
        // own null handling.
        let working_destination_arrival_day_offset = d
            .get("destination_arrival_day_offset")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let (destination_arrival, destination_arrival_day_offset) =
            crate::render::public_else_working(
                d,
                "public_destination_arrival",
                "destination_arrival",
                working_destination_arrival_day_offset,
            );
        json!({
            "uid": d.get("uid").cloned().unwrap_or(Value::Null),
            "scheduled": scheduled,
            "stationCrs": station_crs,
            "originCrs": origin_crs,
            "destinationCrs": destination_crs,
            "destinationName": destination_name,
            "destinationArrival": destination_arrival,
            "destinationArrivalDayOffset": destination_arrival_day_offset,
            // The public (GBTT) and working (WTT) times alone; `scheduled`/
            // `destinationArrival` are the public ones, else the working ones.
            "publicDeparture": hh_mm(d, "public_departure"),
            "publicDestinationArrival": hh_mm(d, "public_destination_arrival"),
            "workingDeparture": hh_mm(d, "scheduled"),
            "workingDestinationArrival": hh_mm(d, "destination_arrival"),
            "operator": d.get("operator_atoc").cloned().unwrap_or(Value::Null),
            "identity": d.get("headcode").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
        })
    }

    pub(crate) fn live_status(s: &crate::data::trains::PublicTrainState) -> Value {
        json!({
            "trainsId": 0,
            "trainId": s.train_id,
            "originCrs": s.origin_crs,
            "originName": s.origin_name,
            "destinationCrs": s.destination_crs,
            "destinationName": s.destination_name,
            "scheduledDeparture": s.scheduled_departure,
            "status": s.status,
            "lastReportedLocation": s.last_reported_location,
            "lastEventType": s.last_event_type,
            "delayMinutes": s.delay_minutes,
            "delayBasis": s.delay_basis,
            "delayProvisional": s.delay_provisional,
            "nextCallingPoint": s.next_calling_point,
            "etaNext": s.eta_next,
            "etaSource": s.eta_source,
            "operatorCode": s.operator_code,
            "operatorName": s.operator_name,
            "cancelled": s.cancelled,
            "cancelReasonCode": s.cancel_reason_code,
            "cancelReason": s.cancel_reason,
            "changeOfOriginReasonCode": s.change_of_origin_reason_code,
            "changeOfOriginReason": s.change_of_origin_reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v<T: Serialize>(body: T) -> Value {
        serde_json::to_value(body).unwrap()
    }
    use chrono::{DateTime, TimeZone, Utc};
    use common::{DataQuality, Disruption, SampleAvailability, SampleStats, ValidityPeriod};

    /// Every line-status shape serves what its `json!` renderer did:
    /// detail on and off, an overlay, stats, both availabilities and
    /// upcoming notes.
    #[test]
    fn typed_line_status_matches_the_json_renderer() {
        let disruption = Disruption {
            category: "Signalling".to_string(),
            description: "<p>Signal failure</p>".to_string(),
            affected_stops: vec!["WOK".to_string()],
            affected_routes: vec![common::AffectedRoute {
                from_crs: "WOK".to_string(),
                to_crs: "WAT".to_string(),
            }],
            source: Some("knowledgebase-incident-1".to_string()),
            impact_type: None,
        };
        let mut report = sample_report(Some(disruption));
        let stats = SampleStats {
            total: 10,
            delayed: 4,
            cancelled: 1,
            skipped: 2,
            avg_delay_minutes: 6.5,
        };
        report.statuses.push(LineStatus {
            sample_stats: Some(stats.clone()),
            sample_availability: SampleAvailability::Available(stats.clone()),
            full_coverage_stats: Some(stats.clone()),
            full_coverage_availability: common::FullCoverageAvailability::Available(stats),
            ..overlay_status("Trains are running")
        });
        report.statuses.push(LineStatus {
            sample_availability: SampleAvailability::BelowThreshold {
                observed: 1,
                required: 3,
            },
            full_coverage_availability: common::FullCoverageAvailability::Pending,
            validity: ValidityPeriod {
                from_date: sample_computed_at(),
                to_date: Some(sample_computed_at()),
                is_now: false,
            },
            ..overlay_status("Later")
        });
        let overlay = vec![overlay_status("TfL says")];
        for detail in [false, true] {
            assert_eq!(
                v(to_tfl_shape(&report, sample_computed_at(), detail)),
                legacy::to_tfl_shape(&report, sample_computed_at(), detail),
            );
            for overlay in [None, Some(overlay.as_slice())] {
                assert_eq!(
                    v(to_tfl_shape_with_overlay(
                        &report,
                        sample_computed_at(),
                        detail,
                        overlay
                    )),
                    legacy::to_tfl_shape_with_overlay(
                        &report,
                        sample_computed_at(),
                        detail,
                        overlay
                    ),
                );
            }
        }
        let upcoming = vec![
            common::UpcomingDisruption {
                from: sample_computed_at(),
                to: None,
                summary: "Engineering works".to_string(),
                incident_id: "1".to_string(),
            },
            common::UpcomingDisruption {
                from: sample_computed_at(),
                to: Some(sample_computed_at()),
                summary: "More works".to_string(),
                incident_id: "2".to_string(),
            },
        ];
        assert_eq!(
            v(upcoming_json(&upcoming)),
            legacy::upcoming_json(&upcoming)
        );
    }

    /// The board and search rows serve what their `json!` renderers did,
    /// across the shapes the stored rows take: public times or none, a
    /// pseudo-CRS, names known or not, a missing day offset, an
    /// across-midnight public time.
    #[test]
    fn typed_departure_rows_match_the_json_renderers() {
        let names = HashMap::from([
            ("CRE".to_string(), "Crewe".to_string()),
            ("EUS".to_string(), "London Euston".to_string()),
        ]);
        let rows = [
            serde_json::json!({"uid": "C1", "scheduled": "08:22:00", "day_offset": 0, "destination_crs": "CRE"}),
            serde_json::json!({
                "uid": "C2", "scheduled": "23:59:30", "public_departure": "00:00:00", "day_offset": 1,
                "destination_crs": "eus", "true_origin_crs": "XVR",
                "destination_arrival": "02:10:00", "destination_arrival_day_offset": 2,
                "public_destination_arrival": "02:10:00", "operator_atoc": "LM", "headcode": "1A11",
            }),
            serde_json::json!({
                "uid": "C3", "scheduled": "10:00:00", "destination_crs": "XVR",
                "true_origin_crs": "CRE", "destination_arrival": null, "operator_atoc": null,
                "headcode": null,
            }),
            serde_json::json!({}),
        ];
        for row in &rows {
            for names in [&names, &HashMap::new()] {
                let new = v(schedule_departure_json(row, names));
                let mut old = legacy::schedule_departure_json(row, names);
                // The fields the schedule-departures route adds after it.
                for key in [
                    "stationCrs",
                    "stationLabel",
                    "originCrs",
                    "originName",
                    "live",
                    "serviceMode",
                    "liveTracking",
                ] {
                    old[key] = new[key].clone();
                }
                assert_eq!(new, old);
                let mut new = v(calling_point_departure_json(row, "RDG", names));
                // Added after the legacy renderer was frozen.
                new.as_object_mut().unwrap().remove("stationLabel");
                assert_eq!(new, legacy::calling_point_departure_json(row, "RDG", names),);
            }
        }

        let departure = common::StationDeparture {
            service_id: "svc-1".to_string(),
            operator: "SW".to_string(),
            destination_crs: "cre".to_string(),
            scheduled: "14:40".to_string(),
            estimated: "Delayed".to_string(),
            is_cancelled: true,
            delay_minutes: 7,
            cancel_reason: Some("a fault".to_string()),
            delay_reason: None,
            headcode: Some("1A11".to_string()),
            skipped_stations: vec!["ZQT".to_string()],
            platform: Some("6".to_string()),
            planned_platform: Some("5".to_string()),
            rsid: None,
            calling_points: vec![common::BoardCallingPoint {
                crs: "WIM".to_string(),
                location_name: None,
                st: Some("14:48".to_string()),
                et: Some("Cancelled".to_string()),
                at: None,
                is_cancelled: true,
            }],
            mode: None,
        };
        assert_eq!(
            v(station_departure_json(&departure, &names)),
            legacy::station_departure_json(&departure, &names),
        );
    }

    /// A line train's live status serves what its `json!` block did.
    #[test]
    fn typed_line_train_live_status_matches_the_json_renderer() {
        let live = sample_live_state();
        let entry = serde_json::json!({"uid": "C10002", "calling_points": []});
        let json = render_line_train(&entry, Some(&live), &ScheduleRouteEndpoints::default());
        assert_eq!(json["liveStatus"], legacy::live_status(&live));
    }

    fn sample_report(disruption: Option<Disruption>) -> LineStatusReport {
        LineStatusReport {
            id: "wcml".to_string(),
            name: "West Coast Main Line".to_string(),
            mode_name: "national-rail".to_string(),
            operators: vec!["VT".to_string()],
            statuses: vec![LineStatus {
                severity: Severity::MinorDelays,
                reason: "Signal failure".to_string(),
                validity: ValidityPeriod {
                    from_date: Utc::now(),
                    to_date: None,
                    is_now: true,
                },
                disruption,
                data_quality: DataQuality::Knowledgebase,
                sample_stats: None,
                sample_availability: SampleAvailability::NoCoverage,
                full_coverage_stats: None,
                full_coverage_availability: common::FullCoverageAvailability::NotEnabled,
            }],
        }
    }

    fn sample_computed_at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 15, 9, 0, 0).unwrap()
    }

    #[test]
    fn renders_computed_at() {
        let report = sample_report(None);
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert_eq!(json["computedAt"], "2026-07-15T09:00:00+00:00");
    }

    #[test]
    fn renders_top_level_fields() {
        let report = sample_report(None);
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert_eq!(json["$type"], "DistantSignal.LineStatusReport");
        assert_eq!(json["id"], "wcml");
        assert_eq!(json["name"], "West Coast Main Line");
        assert_eq!(json["modeName"], "national-rail");
        assert_eq!(json["operators"][0], "VT");
    }

    #[test]
    fn renders_status_fields() {
        let report = sample_report(None);
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        let status = &json["lineStatuses"][0];
        assert_eq!(status["statusSeverity"], 9);
        assert_eq!(status["statusSeverityDescription"], "Minor Delays");
        assert_eq!(status["reason"], "Signal failure");
        assert_eq!(status["dataQuality"], "knowledgebase");
        assert_eq!(status["validityPeriods"][0]["isNow"], true);
        assert!(status["validityPeriods"][0]["toDate"].is_null());
    }

    #[test]
    fn disruption_omitted_without_detail_flag() {
        let disruption = Disruption {
            category: "RealTime".to_string(),
            description: "Signal failure at Woking".to_string(),
            affected_stops: vec!["WOK".to_string()],
            affected_routes: vec![],
            source: Some("knowledgebase-incident-1".to_string()),
            impact_type: None,
        };
        let report = sample_report(Some(disruption));
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert!(json["lineStatuses"][0].get("disruption").is_none());
    }

    #[test]
    fn disruption_included_with_detail_flag() {
        let disruption = Disruption {
            category: "RealTime".to_string(),
            description: "Signal failure at Woking".to_string(),
            affected_stops: vec!["WOK".to_string()],
            affected_routes: vec![common::AffectedRoute {
                from_crs: "WAT".to_string(),
                to_crs: "WOK".to_string(),
            }],
            source: Some("knowledgebase-incident-1".to_string()),
            impact_type: Some("rail_replacement_bus".to_string()),
        };
        let report = sample_report(Some(disruption));
        let json = v(to_tfl_shape(&report, sample_computed_at(), true));
        let d = &json["lineStatuses"][0]["disruption"];
        assert_eq!(d["category"], "RealTime");
        assert_eq!(d["description"], "Signal failure at Woking");
        assert_eq!(d["affectedStops"][0], "WOK");
        assert_eq!(d["affectedRoutes"][0]["from"], "WAT");
        assert_eq!(d["affectedRoutes"][0]["to"], "WOK");
        assert_eq!(d["source"], "knowledgebase-incident-1");
        assert_eq!(d["impactType"], "rail_replacement_bus");
    }

    #[test]
    fn impact_type_renders_as_json_null_when_absent() {
        let disruption = Disruption {
            category: "RealTime".to_string(),
            description: "Signal failure".to_string(),
            affected_stops: vec![],
            affected_routes: vec![],
            source: None,
            impact_type: None,
        };
        let report = sample_report(Some(disruption));
        let json = v(to_tfl_shape(&report, sample_computed_at(), true));
        assert!(json["lineStatuses"][0]["disruption"]["impactType"].is_null());
    }

    #[test]
    fn no_disruption_present_even_with_detail_flag() {
        let report = sample_report(None);
        let json = v(to_tfl_shape(&report, sample_computed_at(), true));
        assert!(json["lineStatuses"][0].get("disruption").is_none());
    }

    #[test]
    fn sample_stats_included_when_present() {
        let mut report = sample_report(None);
        report.statuses[0].sample_stats = Some(SampleStats {
            total: 10,
            delayed: 4,
            cancelled: 1,
            skipped: 2,
            avg_delay_minutes: 6.5,
        });
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        let stats = &json["lineStatuses"][0]["sampleStats"];
        assert_eq!(stats["total"], 10);
        assert_eq!(stats["delayed"], 4);
        assert_eq!(stats["cancelled"], 1);
        assert_eq!(stats["skipped"], 2);
        assert_eq!(stats["avgDelayMinutes"], 6.5);
    }

    #[test]
    fn sample_stats_omitted_when_absent() {
        let report = sample_report(None);
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert!(json["lineStatuses"][0].get("sampleStats").is_none());
    }

    #[test]
    fn sample_availability_is_always_present_unlike_sample_stats() {
        let report = sample_report(None); // sample_stats is None
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert_eq!(
            json["lineStatuses"][0]["sampleAvailability"],
            serde_json::json!({"state": "no-coverage"})
        );
    }

    #[test]
    fn sample_availability_below_threshold_shape() {
        let mut report = sample_report(None);
        report.statuses[0].sample_availability = SampleAvailability::BelowThreshold {
            observed: 2,
            required: 3,
        };
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert_eq!(
            json["lineStatuses"][0]["sampleAvailability"],
            serde_json::json!({"state": "below-threshold", "observed": 2, "required": 3})
        );
    }

    #[test]
    fn sample_availability_available_case_does_not_duplicate_sample_stats_fields() {
        let mut report = sample_report(None);
        let stats = SampleStats {
            total: 10,
            delayed: 4,
            cancelled: 1,
            skipped: 2,
            avg_delay_minutes: 6.5,
        };
        report.statuses[0].sample_stats = Some(stats.clone());
        report.statuses[0].sample_availability = SampleAvailability::Available(stats);
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert_eq!(
            json["lineStatuses"][0]["sampleAvailability"],
            serde_json::json!({"state": "available"})
        );
        assert!(
            json["lineStatuses"][0]["sampleAvailability"]
                .get("total")
                .is_none(),
            "Available must not re-embed SampleStats fields"
        );
    }

    #[test]
    fn full_coverage_stats_included_when_present() {
        let mut report = sample_report(None);
        report.statuses[0].full_coverage_stats = Some(SampleStats {
            total: 20,
            delayed: 3,
            cancelled: 0,
            skipped: 1,
            avg_delay_minutes: 2.5,
        });
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        let stats = &json["lineStatuses"][0]["fullCoverageStats"];
        assert_eq!(stats["total"], 20);
        assert_eq!(stats["delayed"], 3);
        assert_eq!(stats["cancelled"], 0);
        assert_eq!(stats["skipped"], 1);
        assert_eq!(stats["avgDelayMinutes"], 2.5);
    }

    #[test]
    fn full_coverage_stats_omitted_when_absent() {
        let report = sample_report(None);
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert!(json["lineStatuses"][0].get("fullCoverageStats").is_none());
    }

    #[test]
    fn full_coverage_availability_is_always_present_unlike_full_coverage_stats() {
        let report = sample_report(None); // full_coverage_stats is None
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert_eq!(
            json["lineStatuses"][0]["fullCoverageAvailability"],
            serde_json::json!({"state": "not-enabled"})
        );
    }

    #[test]
    fn full_coverage_availability_pending_shape() {
        let mut report = sample_report(None);
        report.statuses[0].full_coverage_availability = common::FullCoverageAvailability::Pending;
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert_eq!(
            json["lineStatuses"][0]["fullCoverageAvailability"],
            serde_json::json!({"state": "pending"})
        );
    }

    #[test]
    fn full_coverage_availability_available_case_does_not_duplicate_stats_fields() {
        let mut report = sample_report(None);
        let stats = SampleStats {
            total: 20,
            delayed: 3,
            cancelled: 0,
            skipped: 1,
            avg_delay_minutes: 2.5,
        };
        report.statuses[0].full_coverage_stats = Some(stats.clone());
        report.statuses[0].full_coverage_availability =
            common::FullCoverageAvailability::Available(stats);
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert_eq!(
            json["lineStatuses"][0]["fullCoverageAvailability"],
            serde_json::json!({"state": "available"})
        );
        assert!(
            json["lineStatuses"][0]["fullCoverageAvailability"]
                .get("total")
                .is_none(),
            "Available must not re-embed SampleStats fields"
        );
    }

    fn overlay_status(reason: &str) -> LineStatus {
        LineStatus {
            severity: Severity::MinorDelays,
            reason: reason.to_string(),
            validity: ValidityPeriod {
                from_date: Utc::now(),
                to_date: None,
                is_now: true,
            },
            disruption: None,
            data_quality: DataQuality::Tfl,
            sample_stats: None,
            sample_availability: SampleAvailability::NoCoverage,
            full_coverage_stats: None,
            full_coverage_availability: common::FullCoverageAvailability::NotEnabled,
        }
    }

    #[test]
    fn tfl_status_included_when_overlay_present() {
        let report = sample_report(None);
        let overlay = vec![overlay_status("Minor delays due to signalling")];
        let json = v(to_tfl_shape_with_overlay(
            &report,
            sample_computed_at(),
            false,
            Some(&overlay),
        ));
        assert_eq!(
            json["tflStatus"][0]["reason"],
            "Minor delays due to signalling"
        );
        assert_eq!(json["tflStatus"][0]["dataQuality"], "tfl");
    }

    #[test]
    fn tfl_status_omitted_when_overlay_absent() {
        let report = sample_report(None);
        let json = v(to_tfl_shape_with_overlay(
            &report,
            sample_computed_at(),
            false,
            None,
        ));
        assert!(json.get("tflStatus").is_none());
    }

    #[test]
    fn overlay_does_not_alter_the_primary_line_statuses_field() {
        // The NR row's own statuses must render identically with or without an
        // overlay present -- the overlay is additive, never a merge into the
        // primary field.
        let report = sample_report(None);
        let without = v(to_tfl_shape(&report, sample_computed_at(), false));
        let overlay = vec![overlay_status("Some TfL text")];
        let with = v(to_tfl_shape_with_overlay(
            &report,
            sample_computed_at(),
            false,
            Some(&overlay),
        ));
        assert_eq!(without["lineStatuses"], with["lineStatuses"]);
    }

    fn credit_texts(json: &Value) -> Vec<(String, String)> {
        json.as_array()
            .expect("attribution is an array")
            .iter()
            .map(|c| {
                (
                    c["licence"].as_str().unwrap().to_string(),
                    c["text"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn national_rail_status_credits_darwin_and_knowledgebase() {
        let json = v(to_tfl_shape(
            &sample_report(None),
            sample_computed_at(),
            false,
        ));
        assert_eq!(
            credit_texts(&json["attribution"]),
            vec![
                (RDM_LICENCE.to_string(), NATIONAL_RAIL_CREDIT.to_string()),
                (
                    RDM_LICENCE.to_string(),
                    KNOWLEDGEBASE_INCIDENTS_CREDIT.to_string()
                ),
            ]
        );
        // The prescribed strings, verbatim.
        assert_eq!(
            NATIONAL_RAIL_CREDIT,
            "powered by NationalRail (Train Information Services Ltd)"
        );
        assert!(KNOWLEDGEBASE_INCIDENTS_CREDIT.contains("Rail Delivery Group"));
    }

    #[test]
    fn tfl_line_status_credits_tfl_only() {
        let mut report = sample_report(None);
        report.id = "tfl-victoria".to_string();
        report.mode_name = "tube".to_string();
        let json = v(to_tfl_shape(&report, sample_computed_at(), false));
        assert_eq!(
            credit_texts(&json["attribution"]),
            vec![(
                TFL_LICENCE.to_string(),
                "Powered by TfL Open Data".to_string()
            )]
        );
    }

    #[test]
    fn overlay_adds_the_tfl_credit() {
        let report = sample_report(None);
        let overlay = vec![overlay_status("Some TfL text")];
        let json = v(to_tfl_shape_with_overlay(
            &report,
            sample_computed_at(),
            false,
            Some(&overlay),
        ));
        let credits = credit_texts(&json["attribution"]);
        assert_eq!(credits.len(), 3);
        assert_eq!(credits[0].1, NATIONAL_RAIL_CREDIT);
        assert_eq!(
            credits[2],
            (TFL_LICENCE.to_string(), TFL_CREDIT.to_string())
        );
        let without = v(to_tfl_shape_with_overlay(
            &report,
            sample_computed_at(),
            false,
            None,
        ));
        assert_eq!(credit_texts(&without["attribution"]).len(), 2);
    }

    #[test]
    fn stats_rows_credit_darwin_only_for_national_rail() {
        #[derive(Serialize)]
        struct Row {
            day: &'static str,
            attribution: Option<Vec<TransitAttribution>>,
        }
        impl HasAttribution for Row {
            fn set_attribution(&mut self, credits: Vec<TransitAttribution>) {
                self.attribution = Some(credits);
            }
        }
        let row = || Row {
            day: "2026-07-15",
            attribution: None,
        };
        let national_rail = v(with_stats_attribution(row(), "wcml"));
        assert_eq!(national_rail["day"], "2026-07-15");
        assert_eq!(
            credit_texts(&national_rail["attribution"]),
            vec![(RDM_LICENCE.to_string(), NATIONAL_RAIL_CREDIT.to_string())]
        );
        let tfl = v(with_stats_attribution(row(), "tfl-elizabeth"));
        assert_eq!(
            credit_texts(&tfl["attribution"]),
            vec![(TFL_LICENCE.to_string(), TFL_CREDIT.to_string())]
        );
    }

    #[test]
    fn overlay_reason_text_is_stable_across_identical_calls() {
        // Regression guard for the hard constraint in
        // docs/superpowers/specs/2026-08-22-tfl-service-metrics-v2-design.md
        // Area 1: this function must never synthesize or annotate `reason`
        // text -- it passes the source LineStatus through verbatim. Two calls
        // with byte-identical input must produce byte-identical output,
        // unlike the aggregator's volatile sample-stats annotation pattern
        // that caused a separate line-history duplication bug.
        let report = sample_report(None);
        let overlay = vec![overlay_status(
            "Severe delays between Paddington and Heathrow",
        )];
        let first = v(to_tfl_shape_with_overlay(
            &report,
            sample_computed_at(),
            false,
            Some(&overlay),
        ));
        let second = v(to_tfl_shape_with_overlay(
            &report,
            sample_computed_at(),
            false,
            Some(&overlay),
        ));
        assert_eq!(first["tflStatus"], second["tflStatus"]);
        assert_eq!(
            first["tflStatus"][0]["reason"],
            "Severe delays between Paddington and Heathrow"
        );
    }

    /// `mode` is absent for a train and the lower-case word for the rest
    /// (DS-638); nothing else about the row changes.
    #[test]
    fn station_departure_json_carries_the_mode_of_a_bus_or_ferry_and_omits_it_for_a_train() {
        let mut departure: common::StationDeparture = serde_json::from_value(serde_json::json!({
            "service_id": "svc", "operator": "SW", "destination_crs": "WOK",
            "scheduled": "14:40", "estimated": "On time", "is_cancelled": false,
            "delay_minutes": 0,
        }))
        .unwrap();
        let names = HashMap::new();
        assert!(
            v(station_departure_json(&departure, &names))
                .get("mode")
                .is_none()
        );
        for (mode, word) in [
            (common::ServiceMode::Bus, "bus"),
            (common::ServiceMode::Ferry, "ferry"),
            (common::ServiceMode::Other, "other"),
        ] {
            departure.mode = Some(mode);
            assert_eq!(v(station_departure_json(&departure, &names))["mode"], word);
        }
    }

    #[test]
    fn station_departure_json_maps_every_field_to_camel_case() {
        let departure = common::StationDeparture {
            service_id: "svc-1".to_string(),
            operator: "SW".to_string(),
            destination_crs: "BSK".to_string(),
            scheduled: "14:40".to_string(),
            estimated: "14:47".to_string(),
            is_cancelled: false,
            delay_minutes: 7,
            cancel_reason: None,
            delay_reason: Some("signalling problem".to_string()),
            headcode: None,
            skipped_stations: vec!["ZQT".to_string()],
            platform: Some("6".to_string()),
            planned_platform: Some("6".to_string()),
            rsid: Some("SW123400".to_string()),
            calling_points: vec![
                common::BoardCallingPoint {
                    crs: "WIM".to_string(),
                    location_name: Some("Wimbledon".to_string()),
                    st: Some("14:48".to_string()),
                    et: Some("14:55".to_string()),
                    at: None,
                    is_cancelled: false,
                },
                common::BoardCallingPoint {
                    crs: "ZQT".to_string(),
                    location_name: None,
                    st: Some("14:52".to_string()),
                    et: None,
                    at: None,
                    is_cancelled: true,
                },
            ],
            mode: None,
        };
        let json = v(station_departure_json(&departure, &HashMap::new()));
        assert_eq!(
            json,
            serde_json::json!({
                "serviceId": "svc-1",
                "operator": "SW",
                "destinationCrs": "BSK",
                "destinationName": null,
                "scheduled": "14:40",
                "estimated": "14:47",
                "isCancelled": false,
                "delayMinutes": 7,
                "cancelReason": null,
                "delayReason": "signalling problem",
                "skippedStations": ["ZQT"],
                "platform": "6",
                "plannedPlatform": "6",
                "platformChanged": false,
                "rsid": "SW123400",
                "callingPoints": [
                    {"crs": "WIM", "locationName": "Wimbledon", "st": "14:48", "et": "14:55", "at": null, "isCancelled": false},
                    {"crs": "ZQT", "locationName": null, "st": "14:52", "et": null, "at": null, "isCancelled": true},
                ],
            })
        );
        // No stray snake_case field survives alongside the camelCase one.
        assert!(json.get("destination_crs").is_none());
        assert!(json.get("delay_minutes").is_none());
        assert!(json.get("is_cancelled").is_none());
        assert!(json.get("cancel_reason").is_none());
        assert!(json.get("delay_reason").is_none());
        assert!(json.get("skipped_stations").is_none());
        assert!(json.get("planned_platform").is_none());
        assert!(json.get("platform_changed").is_none());
        assert!(
            json.get("headcode").is_none(),
            "headcode is never carried through"
        );
    }

    #[test]
    fn station_departure_json_none_fields_serialize_to_null_not_omitted() {
        let departure = common::StationDeparture {
            service_id: "svc-2".to_string(),
            operator: "ZA".to_string(),
            destination_crs: "WAT".to_string(),
            scheduled: "10:00".to_string(),
            estimated: "On time".to_string(),
            is_cancelled: true,
            delay_minutes: 0,
            cancel_reason: Some("fleet issue".to_string()),
            delay_reason: None,
            headcode: None,
            skipped_stations: vec![],
            platform: None,
            planned_platform: None,
            rsid: None,
            calling_points: Vec::new(),
            mode: None,
        };
        let json = v(station_departure_json(&departure, &HashMap::new()));
        assert_eq!(json["cancelReason"], "fleet issue");
        // `delay_reason: None` must serialize as JSON `null` -- a present
        // key with a null value, not an omitted key -- because this is a
        // plain hand-built `json!`, unlike `TrackPinRequest`'s
        // `skip_serializing_if` on the request side.
        assert!(json.get("delayReason").is_some(), "key must be present");
        assert!(json["delayReason"].is_null());
        assert_eq!(json["skippedStations"], serde_json::json!([]));
        assert!(json.get("rsid").is_some(), "key must be present");
        assert!(json["rsid"].is_null());
        assert_eq!(json["callingPoints"], serde_json::json!([]));
        // No platform known at all: both values are a present `null`, and
        // "changed" is `false` -- there is nothing to compare, so nothing
        // is asserted to have changed, matching `JourneyStop.platformChanged`'s
        // same posture for a stop with no platform signal (see journey.rs).
        assert!(json["platform"].is_null());
        assert!(json["plannedPlatform"].is_null());
        assert_eq!(json["platformChanged"], false);
    }

    #[test]
    fn station_departure_json_flags_a_changed_platform_with_both_colour_and_a_boolean_text_signal()
    {
        // Real-world case this whole feature exists for: the platform
        // originally announced (`plannedPlatform`) differs from what's
        // currently showing (`platform`) -- `platformChanged` is the
        // explicit, non-colour signal the frontend pairs with a badge
        // colour change (WCAG 1.4.1 -- colour is never the only signal).
        let departure = common::StationDeparture {
            service_id: "svc-3".to_string(),
            operator: "GW".to_string(),
            destination_crs: "RDG".to_string(),
            scheduled: "10:00".to_string(),
            estimated: "10:05".to_string(),
            is_cancelled: false,
            delay_minutes: 5,
            cancel_reason: None,
            delay_reason: None,
            headcode: None,
            skipped_stations: vec![],
            platform: Some("9".to_string()),
            planned_platform: Some("6".to_string()),
            rsid: None,
            calling_points: Vec::new(),
            mode: None,
        };
        let json = v(station_departure_json(&departure, &HashMap::new()));
        assert_eq!(json["platform"], "9");
        assert_eq!(json["plannedPlatform"], "6");
        assert_eq!(json["platformChanged"], true);
    }

    #[test]
    fn station_departure_json_platform_known_only_currently_is_not_flagged_as_changed() {
        // A freshly-first-seen platform (no history yet to compare against)
        // must not read as "changed" -- `planned_platform` is `None` until
        // a platform has actually been observed more than once (see
        // `poller_ldbws::platform_history::PlatformHistory`).
        let departure = common::StationDeparture {
            service_id: "svc-4".to_string(),
            operator: "GW".to_string(),
            destination_crs: "RDG".to_string(),
            scheduled: "10:00".to_string(),
            estimated: "10:00".to_string(),
            is_cancelled: false,
            delay_minutes: 0,
            cancel_reason: None,
            delay_reason: None,
            headcode: None,
            skipped_stations: vec![],
            platform: Some("6".to_string()),
            planned_platform: None,
            rsid: None,
            calling_points: Vec::new(),
            mode: None,
        };
        let json = v(station_departure_json(&departure, &HashMap::new()));
        assert_eq!(json["platform"], "6");
        assert!(json["plannedPlatform"].is_null());
        assert_eq!(json["platformChanged"], false);
    }

    #[test]
    fn schedule_departure_json_maps_snake_case_to_camel_case_and_trims_seconds() {
        let raw = serde_json::json!({
            "uid": "C11052",
            "scheduled": "08:22:00",
            "day_offset": 0,
            "destination_crs": "CRE",
        });
        let json = v(schedule_departure_json(&raw, &HashMap::new()));
        assert!(json["publicDeparture"].is_null(), "absent on an older row");
        assert_eq!(
            json,
            serde_json::json!({
                "uid": "C11052",
                "scheduled": "08:22",
                "publicDeparture": null,
                "workingDeparture": "08:22",
                "workingDayOffset": 0,
                "dayOffset": 0,
                "destinationCrs": "CRE",
                "destinationName": null,
                // The route fills these in (station, origin, live state, mode).
                "stationCrs": null,
                "stationLabel": null,
                "originCrs": null,
                "originName": null,
                "live": null,
                "serviceMode": "train",
                "liveTracking": true,
            })
        );
        assert!(
            json.get("destination_crs").is_none(),
            "no stray snake_case field"
        );
    }

    #[test]
    fn station_departure_json_resolves_a_destination_name_from_the_lookup_map() {
        let departure = common::StationDeparture {
            service_id: "svc-5".to_string(),
            operator: "SW".to_string(),
            destination_crs: "bsk".to_string(),
            scheduled: "14:40".to_string(),
            estimated: "14:47".to_string(),
            is_cancelled: false,
            delay_minutes: 0,
            cancel_reason: None,
            delay_reason: None,
            headcode: None,
            skipped_stations: vec![],
            platform: None,
            planned_platform: None,
            rsid: None,
            calling_points: Vec::new(),
            mode: None,
        };
        // Lower-case `destination_crs` on the departure, upper-case key in
        // the lookup map -- `station_names_for_crs_batch` always upper-cases
        // its keys (see its own doc comment), so the lookup here has to
        // match on the SAME normalized case regardless of what case the
        // source row happened to carry.
        let names = HashMap::from([("BSK".to_string(), "Basingstoke".to_string())]);
        let json = v(station_departure_json(&departure, &names));
        assert_eq!(json["destinationName"], "Basingstoke");
    }

    #[test]
    fn station_departure_json_destination_name_is_null_for_an_unresolved_code() {
        let departure = common::StationDeparture {
            service_id: "svc-6".to_string(),
            operator: "SW".to_string(),
            destination_crs: "ZZZ".to_string(),
            scheduled: "14:40".to_string(),
            estimated: "14:47".to_string(),
            is_cancelled: false,
            delay_minutes: 0,
            cancel_reason: None,
            delay_reason: None,
            headcode: None,
            skipped_stations: vec![],
            platform: None,
            planned_platform: None,
            rsid: None,
            calling_points: Vec::new(),
            mode: None,
        };
        let json = v(station_departure_json(&departure, &HashMap::new()));
        assert!(json["destinationName"].is_null());
    }

    #[test]
    fn schedule_departure_json_resolves_a_destination_name_from_the_lookup_map() {
        let raw = serde_json::json!({
            "uid": "C11052",
            "scheduled": "08:22:00",
            "day_offset": 0,
            "destination_crs": "cre",
        });
        let names = HashMap::from([("CRE".to_string(), "Crewe".to_string())]);
        let json = v(schedule_departure_json(&raw, &names));
        assert_eq!(json["destinationName"], "Crewe");
    }

    #[test]
    fn schedule_departure_json_renders_a_nonzero_day_offset() {
        // Barking 00:07 on the real live-confirmed overnight working
        // (`schedule_query::resolve`'s own `f49687_raw` fixture) is really
        // the day AFTER the schedule's own service_date -- this is the
        // exact value `pickCifDeparture` needs to compute the correct
        // `service_date` for a post-midnight pick, instead of always
        // assuming "today".
        let raw = serde_json::json!({
            "uid": "F49687",
            "scheduled": "00:07:00",
            "day_offset": 1,
            "destination_crs": "SNF",
        });
        let json = v(schedule_departure_json(&raw, &HashMap::new()));
        assert_eq!(json["dayOffset"], 1);
    }

    #[test]
    fn schedule_departure_json_defaults_a_missing_day_offset_to_zero() {
        // A `schedule_network_departures` row published before
        // `schedule_query::ScheduleDeparture::day_offset` existed has no
        // `day_offset` key at all -- must render as `0` (the honest
        // "unknown, assume same day" default this field's own
        // `#[serde(default)]` documents), never a missing key or a panic.
        let raw = serde_json::json!({
            "uid": "C11052",
            "scheduled": "08:22:00",
            "destination_crs": "CRE",
        });
        let json = v(schedule_departure_json(&raw, &HashMap::new()));
        assert_eq!(json["dayOffset"], 0);
    }

    #[test]
    fn calling_point_departure_json_renders_camel_case_with_station_attached_and_time_trimmed() {
        let row = serde_json::json!({
            "uid": "C10001",
            "destination_crs": "WAT",
            "true_origin_crs": "PAD",
            "scheduled": "08:22:00",
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert_eq!(json["uid"], "C10001");
        assert_eq!(json["scheduled"], "08:22");
        assert_eq!(json["stationCrs"], "RDG");
        assert_eq!(json["originCrs"], "PAD");
        assert_eq!(json["destinationCrs"], "WAT");
    }

    /// `scheduled`/`destinationArrival` serve the public (GBTT) times where
    /// they differ from the working (WTT) ones, which stay available as
    /// `working*` (design doc §9 decision 1, switched 2026-10-20). Avanti
    /// 9G44's real CIF line: WTT 20:16 departure; the public arrival at
    /// Wolverhampton is two minutes after the WTT one.
    #[test]
    fn board_and_search_rows_serve_public_times_as_scheduled_and_keep_the_working_ones() {
        let row = serde_json::json!({
            "uid": "C01355",
            "destination_crs": "WVH",
            "true_origin_crs": "EUS",
            "scheduled": "20:16:00",
            "destination_arrival": "22:11:00",
            "public_departure": "20:16:00",
            "public_destination_arrival": "22:13:00",
        });
        let json = v(calling_point_departure_json(&row, "EUS", &HashMap::new()));
        assert_eq!(json["scheduled"], "20:16");
        assert_eq!(json["publicDeparture"], "20:16");
        assert_eq!(json["workingDeparture"], "20:16");
        assert_eq!(json["destinationArrival"], "22:13");
        assert_eq!(json["publicDestinationArrival"], "22:13");
        assert_eq!(json["workingDestinationArrival"], "22:11");

        let board = v(schedule_departure_json(
            &serde_json::json!({"uid": "C01355", "scheduled": "18:18:00", "public_departure": "18:15:00"}),
            &HashMap::new(),
        ));
        assert_eq!(board["scheduled"], "18:15");
        assert_eq!(board["publicDeparture"], "18:15");
        assert_eq!(board["workingDeparture"], "18:18");
    }

    /// A call with no public time in that direction (or a row stored before
    /// public times were) serves the working time as `scheduled`.
    #[test]
    fn scheduled_falls_back_to_the_working_time_without_a_public_one() {
        let row = serde_json::json!({
            "uid": "C01372",
            "destination_crs": "GLC",
            "scheduled": "16:02:00",
            "destination_arrival": "17:30:00",
            "public_departure": null,
            "public_destination_arrival": null,
        });
        let json = v(calling_point_departure_json(&row, "CAR", &HashMap::new()));
        assert_eq!(json["scheduled"], "16:02");
        assert!(json["publicDeparture"].is_null());
        assert_eq!(json["destinationArrival"], "17:30");
        assert!(json["publicDestinationArrival"].is_null());
    }

    /// Rounding can carry a public time across midnight from its working
    /// one (a 23:59H working arrival is a 00:00 public one): the served day
    /// offset follows the public time.
    #[test]
    fn a_public_time_across_midnight_moves_the_served_day_offset() {
        let row = serde_json::json!({
            "uid": "C00001",
            "destination_crs": "EDB",
            "scheduled": "21:00:00",
            "destination_arrival": "23:59:00",
            "destination_arrival_day_offset": 0,
            "public_destination_arrival": "00:00:00",
        });
        let json = v(calling_point_departure_json(&row, "KGX", &HashMap::new()));
        assert_eq!(json["destinationArrival"], "00:00");
        assert_eq!(json["destinationArrivalDayOffset"], 1);
        assert_eq!(json["workingDestinationArrival"], "23:59");

        let board = v(schedule_departure_json(
            &serde_json::json!({"uid": "C00002", "scheduled": "00:01:00", "day_offset": 1, "public_departure": "23:59:00"}),
            &HashMap::new(),
        ));
        assert_eq!(board["scheduled"], "23:59");
        assert_eq!(board["dayOffset"], 0);
        assert_eq!(board["workingDeparture"], "00:01");
        assert_eq!(board["workingDayOffset"], 1);
    }

    #[test]
    fn calling_point_departure_json_renders_a_null_origin_as_json_null_not_a_missing_key() {
        let row = serde_json::json!({
            "uid": "C10002",
            "destination_crs": "WAT",
            "true_origin_crs": null,
            "scheduled": "10:05:00",
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert!(json["originCrs"].is_null());
        assert!(
            json.get("originCrs").is_some(),
            "must be explicit null, not omitted"
        );
    }

    #[test]
    fn calling_point_departure_json_renders_destination_arrival_trimmed_to_hh_mm() {
        let row = serde_json::json!({
            "uid": "C10001",
            "destination_crs": "WAT",
            "true_origin_crs": "PAD",
            "scheduled": "08:22:00",
            "destination_arrival": "11:30:00",
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert_eq!(json["destinationArrival"], "11:30");
    }

    #[test]
    fn calling_point_departure_json_renders_a_nonzero_destination_arrival_day_offset() {
        // The real live-confirmed overnight working (`schedule_query::resolve`'s
        // own `f49687_raw` fixture): Liverpool Street departs on day_offset
        // 0, but the schedule's terminus (Shenfield) is really the day
        // AFTER -- `destinationArrivalDayOffset` must carry that value onto
        // the wire distinctly from `dayOffset`/`destinationArrival` itself.
        let row = serde_json::json!({
            "uid": "F49687",
            "destination_crs": "SNF",
            "true_origin_crs": "LST",
            "scheduled": "23:48:00",
            "destination_arrival": "01:01:00",
            "destination_arrival_day_offset": 1,
        });
        let json = v(calling_point_departure_json(&row, "LST", &HashMap::new()));
        assert_eq!(json["destinationArrivalDayOffset"], 1);
    }

    #[test]
    fn calling_point_departure_json_defaults_a_missing_destination_arrival_day_offset_to_zero() {
        // A `schedule_destination_departures` row published before
        // `destination_arrival_day_offset` existed has no such key at all
        // -- must render as `0` (the honest "unknown, assume same day as
        // the departure" default), never a missing key or a panic. Same
        // rolling-deploy posture as `schedule_departure_json`'s own
        // `dayOffset` default.
        let row = serde_json::json!({
            "uid": "C10001",
            "destination_crs": "WAT",
            "true_origin_crs": "PAD",
            "scheduled": "08:22:00",
            "destination_arrival": "11:30:00",
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert_eq!(json["destinationArrivalDayOffset"], 0);
    }

    #[test]
    fn calling_point_departure_json_renders_a_null_destination_arrival_as_json_null_not_a_missing_key()
     {
        let row = serde_json::json!({
            "uid": "C10002",
            "destination_crs": "WAT",
            "true_origin_crs": "PAD",
            "scheduled": "10:05:00",
            "destination_arrival": null,
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert!(json["destinationArrival"].is_null());
        assert!(
            json.get("destinationArrival").is_some(),
            "must be explicit null, not omitted"
        );
    }

    #[test]
    fn calling_point_departure_json_renders_the_operator_atoc_code_as_operator() {
        let row = serde_json::json!({
            "uid": "C10001",
            "destination_crs": "WAT",
            "true_origin_crs": "PAD",
            "scheduled": "08:22:00",
            "operator_atoc": "SW",
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert_eq!(json["operator"], "SW");
    }

    #[test]
    fn calling_point_departure_json_renders_the_headcode_as_identity() {
        let row = serde_json::json!({
            "uid": "C10001",
            "destination_crs": "WAT",
            "true_origin_crs": "PAD",
            "scheduled": "08:22:00",
            "headcode": "1S00",
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert_eq!(json["identity"], "1S00");
    }

    #[test]
    fn calling_point_departure_json_renders_a_null_or_missing_headcode_as_json_null_identity() {
        for row in [
            serde_json::json!({"uid": "C10002", "scheduled": "10:05:00", "headcode": null}),
            serde_json::json!({"uid": "C10002", "scheduled": "10:05:00"}),
        ] {
            let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
            assert!(json["identity"].is_null(), "{json:?}");
            assert!(
                json.get("identity").is_some(),
                "must be explicit null, not omitted"
            );
        }
    }

    #[test]
    fn calling_point_departure_json_renders_a_null_operator_as_json_null_not_a_missing_key() {
        let row = serde_json::json!({
            "uid": "C10002",
            "destination_crs": "WAT",
            "true_origin_crs": "PAD",
            "scheduled": "10:05:00",
            "operator_atoc": null,
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert!(json["operator"].is_null());
        assert!(
            json.get("operator").is_some(),
            "must be explicit null, not omitted"
        );
    }

    #[test]
    fn schedule_departure_json_null_destination_crs_stays_null() {
        let raw = serde_json::json!({
            "uid": "C99999",
            "scheduled": "14:05:00",
            "destination_crs": null,
        });
        let json = v(schedule_departure_json(&raw, &HashMap::new()));
        assert!(json["destinationCrs"].is_null());
    }

    /// Regression test for the `schedule_departure_json` half of the
    /// shared `queries::is_bookable_crs` filter -- see that function's own
    /// doc comment. `schedule_network_departures` is published by
    /// `schedule-reference` from `schedule_query::resolve::departures_by_crs`,
    /// which resolves a destination TIPLOC to whatever CRS it has,
    /// X-prefixed Network Rail pseudo-codes included -- this function is
    /// where `api` reads that opaque stored row back out for the wire, so
    /// it's the one place left to filter before an X-prefixed pseudo-CRS
    /// (e.g. `XHN`, Hanslope Junction -- the same real fixture
    /// `journey::stops_from_calling_points`'s own regression test uses)
    /// reaches `GET /public/stations/{crs}/schedule-departures` as if it
    /// were a real station.
    #[test]
    fn schedule_departure_json_blanks_an_x_prefixed_pseudo_crs_destination() {
        let raw = serde_json::json!({
            "uid": "Y80908",
            "scheduled": "14:05:00",
            "day_offset": 0,
            "destination_crs": "XHN",
        });
        let names = HashMap::from([("XHN".to_string(), "Hanslope Junction".to_string())]);
        let json = v(schedule_departure_json(&raw, &names));
        assert!(
            json["destinationCrs"].is_null(),
            "an X-prefixed pseudo-CRS is not a real, displayable station identity: {json:?}"
        );
        assert!(
            json["destinationName"].is_null(),
            "no name should be resolved for a blanked-out destination: {json:?}"
        );
    }

    /// The mirror of the test directly above: a genuine, non-X-prefixed
    /// destination CRS must still resolve normally -- `queries::
    /// is_bookable_crs` only excludes the `X`-prefixed convention, never a
    /// real station code.
    #[test]
    fn schedule_departure_json_keeps_a_genuine_non_x_crs_destination() {
        let raw = serde_json::json!({
            "uid": "Y80908",
            "scheduled": "14:05:00",
            "day_offset": 0,
            "destination_crs": "WOL",
        });
        let names = HashMap::from([("WOL".to_string(), "Wolverhampton".to_string())]);
        let json = v(schedule_departure_json(&raw, &names));
        assert_eq!(json["destinationCrs"], "WOL");
        assert_eq!(json["destinationName"], "Wolverhampton");
    }

    /// Regression for `calling_point_departure_json`'s own doc comment:
    /// `d`'s `destination_crs`/`true_origin_crs` are resolved via
    /// `parser::resolve_tiploc_crs`, which applies no X-prefixed exclusion
    /// -- unlike `schedule_departure_json` above (fixed for its own
    /// `destination_crs` in the 2026-09-24 `is_bookable_crs`-sharing pass),
    /// this function used to pass BOTH fields straight through unfiltered.
    #[test]
    fn calling_point_departure_json_blanks_an_x_prefixed_pseudo_crs_destination() {
        let row = serde_json::json!({
            "uid": "Y80908",
            "true_origin_crs": "BHM",
            "destination_crs": "XHN",
            "scheduled": "14:05:00",
        });
        let names = HashMap::from([("XHN".to_string(), "Hanslope Junction".to_string())]);
        let json = v(calling_point_departure_json(&row, "RDG", &names));
        assert!(
            json["destinationCrs"].is_null(),
            "an X-prefixed pseudo-CRS is not a real, displayable station identity: {json:?}"
        );
        assert!(
            json["destinationName"].is_null(),
            "no name should be resolved for a blanked-out destination: {json:?}"
        );
        assert_eq!(
            json["originCrs"], "BHM",
            "a genuine origin CRS is untouched"
        );
    }

    /// The origin-side mirror of the test directly above: `true_origin_crs`
    /// goes through the exact same `queries::is_bookable_crs` filter as
    /// `destination_crs`, since it is resolved by the identical
    /// `parser::resolve_tiploc_crs` path and a schedule can genuinely
    /// originate at a non-passenger location (e.g. empty-coaching-stock
    /// starting from a carriage siding).
    #[test]
    fn calling_point_departure_json_blanks_an_x_prefixed_pseudo_crs_origin() {
        let row = serde_json::json!({
            "uid": "Y80908",
            "true_origin_crs": "XVR",
            "destination_crs": "WAT",
            "scheduled": "14:05:00",
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert!(
            json["originCrs"].is_null(),
            "an X-prefixed pseudo-CRS is not a real, displayable station identity: {json:?}"
        );
        assert_eq!(
            json["destinationCrs"], "WAT",
            "a genuine destination CRS is untouched"
        );
    }

    /// The mirror of the two tests directly above: a genuine, non-X-prefixed
    /// origin/destination pair must still resolve normally -- `queries::
    /// is_bookable_crs` only excludes the `X`-prefixed convention, never a
    /// real station code.
    #[test]
    fn calling_point_departure_json_keeps_genuine_non_x_origin_and_destination_crs() {
        let row = serde_json::json!({
            "uid": "C10001",
            "true_origin_crs": "PAD",
            "destination_crs": "WAT",
            "scheduled": "08:22:00",
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert_eq!(json["originCrs"], "PAD");
        assert_eq!(json["destinationCrs"], "WAT");
    }

    /// Regression for the `destinationName` field this function did not
    /// have at all before -- see this function's own doc comment. Same
    /// batched `crs -> name` contract `schedule_departure_json_keeps_a_genuine_non_x_crs_destination`
    /// proves for its sibling.
    #[test]
    fn calling_point_departure_json_resolves_a_destination_name_from_the_lookup_map() {
        let row = serde_json::json!({
            "uid": "C10001",
            "true_origin_crs": "PAD",
            "destination_crs": "WAT",
            "scheduled": "08:22:00",
        });
        let names = HashMap::from([("WAT".to_string(), "London Waterloo".to_string())]);
        let json = v(calling_point_departure_json(&row, "RDG", &names));
        assert_eq!(json["destinationCrs"], "WAT");
        assert_eq!(json["destinationName"], "London Waterloo");
    }

    /// A destination CRS absent from the lookup map degrades to a `null`
    /// name, not a missing key or a panic -- the same contract every other
    /// name-resolving renderer in this crate already establishes.
    #[test]
    fn calling_point_departure_json_destination_name_is_null_for_an_unresolved_code() {
        let row = serde_json::json!({
            "uid": "C10001",
            "true_origin_crs": "PAD",
            "destination_crs": "WAT",
            "scheduled": "08:22:00",
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert!(json["destinationName"].is_null());
        assert!(
            json.get("destinationName").is_some(),
            "must be explicit null, not omitted"
        );
    }

    /// A `null` `destination_crs` must not be looked up in the names map at
    /// all -- `destinationName` stays `null` rather than the lookup
    /// somehow matching a `null`-keyed entry.
    #[test]
    fn calling_point_departure_json_null_destination_crs_gives_a_null_name_not_a_lookup() {
        let row = serde_json::json!({
            "uid": "C10002",
            "true_origin_crs": "PAD",
            "destination_crs": null,
            "scheduled": "10:05:00",
        });
        let json = v(calling_point_departure_json(&row, "RDG", &HashMap::new()));
        assert!(json["destinationCrs"].is_null());
        assert!(json["destinationName"].is_null());
    }

    /// Renders `entry` the way `routes::lines::get_line_trains` does (its
    /// `uid`/`calling_points` fields as raw JSON, absent = `null`) and reads
    /// the result back as a `Value` for assertions.
    fn render_line_train(
        entry: &Value,
        live: Option<&crate::data::trains::PublicTrainState>,
        schedule_route: &ScheduleRouteEndpoints,
    ) -> Value {
        render_line_train_as(
            entry,
            live,
            schedule_route,
            crate::data::schedule_services::ServiceMode::Train,
        )
    }

    fn render_line_train_as(
        entry: &Value,
        live: Option<&crate::data::trains::PublicTrainState>,
        schedule_route: &ScheduleRouteEndpoints,
        mode: crate::data::schedule_services::ServiceMode,
    ) -> Value {
        let raw = |key: &str| {
            serde_json::value::to_raw_value(entry.get(key).unwrap_or(&Value::Null)).unwrap()
        };
        serde_json::to_value(line_train_json(
            raw("uid"),
            raw("calling_points"),
            live,
            schedule_route,
            LineMembershipJson::default(),
            mode,
        ))
        .unwrap()
    }

    #[test]
    fn line_train_json_carries_service_mode_and_live_tracking() {
        let entry = serde_json::json!({ "uid": "C30818", "calling_points": [] });
        let route = ScheduleRouteEndpoints {
            origin_crs: None,
            origin_name: None,
            destination_crs: None,
            destination_name: None,
        };
        let train = render_line_train(&entry, None, &route);
        assert_eq!(train["serviceMode"], "train");
        assert_eq!(train["liveTracking"], true);
        let bus = render_line_train_as(
            &entry,
            None,
            &route,
            crate::data::schedule_services::ServiceMode::ReplacementBus,
        );
        assert_eq!(bus["serviceMode"], "replacementBus");
        assert_eq!(bus["liveTracking"], false);
        assert_eq!(bus["uid"], "C30818");
        assert!(bus["liveStatus"].is_null());
    }

    /// A line's bus carries its membership (`shared`: buses are never a
    /// line's own trains) and its service mode side by side.
    #[test]
    fn line_train_json_flattens_membership_and_service_mode_together() {
        let json = serde_json::to_value(line_train_json(
            serde_json::value::to_raw_value("C30818").unwrap(),
            serde_json::value::to_raw_value(&serde_json::json!([])).unwrap(),
            None,
            &ScheduleRouteEndpoints::default(),
            LineMembershipJson {
                scope: Some("shared".to_owned()),
                direction: Some("down".to_owned()),
                run_first_crs: Some("WAT".to_owned()),
                run_last_crs: Some("WEY".to_owned()),
                line_due: Some(LineDueJson {
                    time: "23:35:00".to_owned(),
                    day_offset: 0,
                }),
            },
            crate::data::schedule_services::ServiceMode::ReplacementBus,
        ))
        .unwrap();
        assert_eq!(json["scope"], "shared");
        assert_eq!(json["direction"], "down");
        assert_eq!(json["runFirstCrs"], "WAT");
        assert_eq!(json["lineDue"]["time"], "23:35:00");
        assert_eq!(json["serviceMode"], "replacementBus");
        assert_eq!(json["liveTracking"], false);
    }

    #[test]
    fn line_train_json_with_no_live_row_passes_the_population_entry_through_and_nulls_live_status()
    {
        let entry = serde_json::json!({
            "uid": "C10001",
            "calling_points": [
                {"tiploc": "EUSTON", "kind": "Origin", "booked_arrival": null, "booked_departure": "08:00:00", "is_half_minute_arrival": false, "is_half_minute_departure": false}
            ],
        });
        let json = render_line_train(&entry, None, &ScheduleRouteEndpoints::default());
        assert_eq!(json["uid"], "C10001");
        assert_eq!(json["callingPoints"], entry["calling_points"]);
        assert!(json["liveStatus"].is_null());
        assert!(json["scheduleOriginCrs"].is_null());
    }

    #[test]
    fn line_train_json_attaches_the_resolved_schedule_route_endpoints() {
        let entry = serde_json::json!({"uid": "C10003", "calling_points": []});
        let schedule_route = ScheduleRouteEndpoints {
            origin_crs: Some("EUS".to_string()),
            origin_name: Some("London Euston".to_string()),
            destination_crs: Some("BHM".to_string()),
            destination_name: Some("Birmingham New Street".to_string()),
        };
        let json = render_line_train(&entry, None, &schedule_route);
        assert_eq!(json["scheduleOriginCrs"], "EUS");
        assert_eq!(json["scheduleOriginName"], "London Euston");
        assert_eq!(json["scheduleDestinationCrs"], "BHM");
        assert_eq!(json["scheduleDestinationName"], "Birmingham New Street");
    }

    fn sample_live_state() -> crate::data::trains::PublicTrainState {
        crate::data::trains::PublicTrainState {
            service: crate::data::schedule_services::ServiceModeFields::default(),
            trains_id: 42,
            train_uid: "C10002".to_string(),
            service_date: "2026-09-09".parse().unwrap(),
            origin_crs: Some("EUS".to_string()),
            origin_name: Some("London Euston".to_string()),
            destination_crs: Some("BHM".to_string()),
            destination_name: Some("Birmingham New Street".to_string()),
            scheduled_departure: Some("2026-09-09T08:00:00Z".parse().unwrap()),
            calling_points: None,
            train_id: Some("1A11".to_string()),
            headcode: None,
            status: Some("en_route".to_string()),
            last_reported_location: Some("Watford Junction".to_string()),
            last_event_type: Some("DEPARTURE".to_string()),
            delay_minutes: Some(2),
            delay_basis: None,
            delay_provisional: false,
            working_delay_minutes: Some(2),
            next_calling_point: Some("BHM".to_string()),
            eta_next: None,
            eta_source: None,
            skipped_stations: vec![],
            platform: None,
            planned_platform: None,
            journey_stops: None,
            may_have_arrived: false,
            predicted_start: None,
            operator_code: Some("LM".to_string()),
            operator_name: None,
            cancelled: false,
            cancel_reason_code: None,
            cancel_reason: None,
            change_of_origin_reason_code: None,
            change_of_origin_reason: None,
            cancellation: None,
        }
    }

    /// DS-534: the shared train catalogue's row number is a sequence, so a
    /// public train is never serialized with it: `trainsId` is `0` for the
    /// public train response (which flattens this state) whatever the row's
    /// id, while the state keeps the real value for the handlers that read
    /// it.
    #[test]
    fn a_public_train_state_never_serializes_its_catalogue_number() {
        let live = sample_live_state();
        assert_eq!(live.trains_id, 42);
        let json = serde_json::to_value(&live).unwrap();
        assert_eq!(json["trainsId"], 0, "{json}");
        assert!(json.get("trainUid").is_some(), "the rest is served: {json}");
    }

    #[test]
    fn line_train_json_with_a_live_row_attaches_live_status_in_camel_case() {
        let entry = serde_json::json!({"uid": "C10002", "calling_points": []});
        let live = sample_live_state();

        let json = render_line_train(&entry, Some(&live), &ScheduleRouteEndpoints::default());
        assert_eq!(json["uid"], "C10002");
        // The catalogue number is never served (DS-534), whatever the row's.
        assert_eq!(json["liveStatus"]["trainsId"], 0);
        assert_eq!(json["liveStatus"]["trainId"], "1A11");
        assert_eq!(json["liveStatus"]["originCrs"], "EUS");
        assert_eq!(
            json["liveStatus"]["destinationName"],
            "Birmingham New Street"
        );
        assert_eq!(json["liveStatus"]["status"], "en_route");
        assert_eq!(
            json["liveStatus"]["lastReportedLocation"],
            "Watford Junction"
        );
        assert_eq!(json["liveStatus"]["delayMinutes"], 2);
        assert_eq!(json["liveStatus"]["nextCallingPoint"], "BHM");
        assert_eq!(json["liveStatus"]["operatorCode"], "LM");
        // Present and null, not omitted: the code has no `tocs` name here.
        assert!(json["liveStatus"]["operatorName"].is_null());
        assert!(json["liveStatus"].get("operatorName").is_some());
        // journeyStops/callingPoints must NOT appear inside liveStatus --
        // the batched route deliberately omits per-stop overlays (spec
        // §5.3, Decision point 3) and calling points come from the raw
        // population entry, not from PublicTrainState's own field.
        assert!(json["liveStatus"].get("journeyStops").is_none());
        assert!(json["liveStatus"].get("callingPoints").is_none());
    }

    #[test]
    fn line_train_json_missing_uid_on_the_population_entry_renders_null_not_a_panic() {
        let entry = serde_json::json!({"calling_points": []});
        let json = render_line_train(&entry, None, &ScheduleRouteEndpoints::default());
        assert!(json["uid"].is_null());
    }
}
