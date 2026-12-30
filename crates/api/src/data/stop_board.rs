//! Per-stop LDBWS board data for a train's journey stops: served as
//! `journeyStops[].board` on `GET /Train/by-uid/{uid}/{date}`
//! (`trains::PublicTrainState`) and on `TrackedTrainState`.
//!
//! **What it is.** For a stop with a booked departure, the row on that
//! station's current LDBWS departure board (`station_samples`, polled by
//! `poller-ldbws`) that is this train, if exactly one row is:
//! `{delayReason, cancelReason, isCancelled, delayMinutes, estimated,
//! observedAt}`. `board` is `null` whenever there is no such row. Null means
//! "not known", never "on time".
//!
//! Nested rather than flat because `JourneyStop.delayMinutes` already means
//! TRUST's minutes late at the stop; this one is Darwin's (MCP team naming
//! decision, 2026-09-27).
//!
//! **Matching (train -> board, per stop).** Candidates are the rows of a
//! fresh board for the stop's station whose `std` is within
//! [`RSID_WINDOW_MINUTES`] of the stop's booked departure (dated against the
//! board's own `polled_at`, so a dead board's rows date to the day it
//! was polled), and whose
//! serviceID TIPLOC (`common::service_id_tiploc`) is the stop's TIPLOC. A
//! serviceID that doesn't parse is no veto, except on a board found only
//! through its `tiplocs` (below), where the TIPLOC is the only reason the
//! board is relevant. Then, sharing `train_resolve`'s rules:
//!
//! 1. The train has a CIF RSID and some candidate carries one: the
//!    candidates with exactly that RSID; if none, those sharing its first 6
//!    characters (the service number without the portion suffix). Exactly
//!    one row matches; zero or several is `null`. A candidate set that
//!    carries RSIDs but not this one is `null`, not a fallback guess.
//! 2. Otherwise (no RSID on the train, or on no candidate -- rows stored
//!    before the poller decoded `rsid`): candidates within
//!    [`TIMETABLE_WINDOW_MINUTES`] whose destination is the train's
//!    terminus CRS and whose operator is the train's ATOC code. Exactly one
//!    row, or `null`.
//!
//! Never nearest-wins: a reason attached to the wrong train is worse than
//! none. Cancelled rows are candidates (they carry `cancelReason`).
//!
//! **When it is null regardless.** The board is older than
//! [`BOARD_FRESHNESS`] (a station no longer sampled keeps its last row
//! forever); the stop has no booked departure (terminating or set-down
//! only -- boards are departures only); the train has already left the
//! stop (TRUST reported a departure there or any movement at a later stop;
//! phase 1 keeps no "last known reason" once the row leaves the board).
//!
//! **Sub-CRS stations.** A board is published under the main CRS, but CIF
//! gives some platforms their own TIPLOC and CRS (PADTLL -> PDX). A stop is
//! therefore matched against its own CRS's board AND any board whose
//! `station_samples.tiplocs` contains its TIPLOC.
//!
//! **Platforms.** The same match, computed once per stop, also feeds
//! `JourneyStop.platform`/`plannedPlatform`/`platformChanged` (user
//! decision 2026-09-28; this replaced a destination-and-nearest-time match
//! on the stop's own CRS board that could hand a stop another train's
//! platform). Only the rules below differ from `board`:
//!
//! - A matched row with a platform replaces the stop's platform fields
//!   wholesale, including the origin's pin-time snapshot from
//!   `journey::apply_origin_platform` (the row is this train's own row at
//!   this stop, so it is never another train's cancellation overwriting a
//!   good platform). A row with no platform leaves them as they were.
//! - `platformStatus` is `cancelled` when the matched row is cancelled
//!   (user decision 2026-09-28: show the platform, marked, rather than
//!   hide it -- the old overlay skipped cancelled rows), and also when a
//!   cancelled row has no platform but the stop kept the origin snapshot:
//!   that snapshot is the platform of the very call Darwin now lists as
//!   cancelled. Otherwise `active`; `null` exactly when `platform` is.
//! - "The train has left" does not suppress the platform: which platform it
//!   left from is still true, unlike a delay estimate. In practice the row
//!   drops off the board within one poll (60-90 s) of departure anyway.
//! - The same [`BOARD_FRESHNESS`] applies. Every sampled station is
//!   re-polled every 60-90 s, so this only bites when the poller has
//!   stopped (outage, or a station dropped from rotation). The old overlay
//!   had no age limit, so after an outage it kept serving the last-seen
//!   platform for as long as the train's time stayed on the dead board,
//!   with nothing on `JourneyStop` to say how old it was; a platform change
//!   during the outage would be missed silently. Unknown is better.
//! - `plannedPlatform` keeps `common::StationDeparture.planned_platform`'s
//!   meaning (the earliest platform the poller saw for that row). Here
//!   `platformChanged` is true only when both are known and differ;
//!   `journey::apply_platform_basis` then compares against the timetable's
//!   booked platform instead whenever the stop has one (DS-127).
//!
//! **Tracked-stop boards (DS-127).** For a tracked train, poller-ldbws's
//! tracked-stop lane polls each of the user's stops' boards narrowed to
//! this train's booked time (`tracked_stop_boards`). That board is tried
//! first, with the same rules; only when it has no unique match does the
//! station's general sample get a turn. It reaches past the general
//! board's 10 rows and covers stations outside the sample set.
//!
//! **Tracked-stop arrival boards (DS-152).** Departure boards never list a
//! call where the train terminates or only sets down, so such a stop (the
//! user's destination, usually) never matched above. poller-ldbws's
//! arrivals sub-lane polls the LDBWS arrival board of each tracked train's
//! alighting stops, narrowed to its booked arrival
//! (`tracked_stop_arrival_boards`). For a stop with a booked arrival that
//! still has no live `platform` after the departure match, the arrival
//! board's row that is this train is matched by the same rules, on `sta`
//! against the stop's booked arrival (RSID, then its 6-character prefix;
//! without RSIDs, operator and origin CRS within
//! [`TIMETABLE_WINDOW_MINUTES`]), with the same [`BOARD_FRESHNESS`]. It
//! sets the platform fields only ([`apply_board_platform`]'s rules, with
//! no first-seen platform), never `board`, which is the departure board's.

use std::collections::HashMap;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use sqlx::PgPool;

use crate::data::journey::{JourneyStop, PlatformStatus};
use crate::data::queries::BoardSampleRow;
use crate::data::train_resolve::{RSID_WINDOW_MINUTES, TIMETABLE_WINDOW_MINUTES};

/// A board older than this is ignored (about six poll rotations; the
/// aggregator uses 15 minutes for its per-line stats).
pub const BOARD_FRESHNESS: Duration = Duration::minutes(10);

/// Characters of an RSID that identify the service without its portion
/// suffix -- the same prefix rule as `train_resolve::resolve`.
const RSID_PREFIX_LEN: usize = 6;

// Moved to ds_store::trains::types::StopBoard (ingest architecture plan 1A.4)
pub use ds_store::trains::types::StopBoard;

/// What the matcher needs to know about the train itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrainBoardKeys {
    /// CIF `BX` Retail Service ID, when the schedule has exactly one.
    pub rsid: Option<String>,
    /// CIF `BX` ATOC code, when the schedule has exactly one.
    pub operator: Option<String>,
}

/// The boards a batch of journeys can match against, indexed by board CRS
/// and by covered TIPLOC, plus the tracked-stop boards by train and CRS.
#[derive(Debug, Default)]
pub struct BoardIndex<'a> {
    by_crs: HashMap<String, &'a BoardSampleRow>,
    by_tiploc: HashMap<String, Vec<&'a BoardSampleRow>>,
    tracked: HashMap<(String, NaiveDate, String), &'a BoardSampleRow>,
    tracked_arrivals: HashMap<(String, NaiveDate, String), &'a TrackedArrivalRow>,
}

/// One `tracked_stop_arrival_boards` row (DS-152): an arrival board polled
/// for one train's alighting stop.
#[derive(Debug, Clone)]
pub struct TrackedArrivalRow {
    pub train_uid: String,
    pub service_date: NaiveDate,
    /// Upper-case CRS.
    pub crs: String,
    pub polled_at: DateTime<Utc>,
    pub arrivals: Vec<common::StationArrival>,
}

/// One `tracked_stop_boards` row: a board polled for one train's stop.
#[derive(Debug, Clone)]
pub struct TrackedBoardRow {
    pub train_uid: String,
    pub service_date: NaiveDate,
    pub board: BoardSampleRow,
}

impl<'a> BoardIndex<'a> {
    pub fn new(rows: &'a [BoardSampleRow]) -> Self {
        let mut index = BoardIndex::default();
        for row in rows {
            index
                .by_crs
                .insert(row.sample.crs.trim().to_ascii_uppercase(), row);
            for tiploc in &row.tiplocs {
                index
                    .by_tiploc
                    .entry(tiploc.to_ascii_uppercase())
                    .or_default()
                    .push(row);
            }
        }
        index
    }

    /// [`BoardIndex::new`] plus the tracked-stop boards (DS-127).
    pub fn with_tracked(rows: &'a [BoardSampleRow], tracked: &'a [TrackedBoardRow]) -> Self {
        let mut index = Self::new(rows);
        for row in tracked {
            index.tracked.insert(
                (
                    row.train_uid.clone(),
                    row.service_date,
                    row.board.sample.crs.trim().to_ascii_uppercase(),
                ),
                &row.board,
            );
        }
        index
    }

    /// Adds the tracked-stop arrival boards (DS-152).
    #[must_use]
    pub fn with_tracked_arrivals(mut self, arrivals: &'a [TrackedArrivalRow]) -> Self {
        for row in arrivals {
            self.tracked_arrivals.insert(
                (
                    row.train_uid.clone(),
                    row.service_date,
                    row.crs.trim().to_ascii_uppercase(),
                ),
                row,
            );
        }
        self
    }

    pub fn is_empty(&self) -> bool {
        self.by_crs.is_empty() && self.tracked.is_empty() && self.tracked_arrivals.is_empty()
    }

    /// The tracked-stop arrival board polled for this train at this stop's
    /// CRS (DS-152).
    fn tracked_arrival_board(
        &self,
        train: Option<(&str, NaiveDate)>,
        crs: Option<&str>,
    ) -> Option<&'a TrackedArrivalRow> {
        let (uid, date) = train?;
        self.tracked_arrivals
            .get(&(uid.to_string(), date, crs?.trim().to_ascii_uppercase()))
            .copied()
    }

    /// The tracked-stop board polled for this train at this stop's CRS.
    fn tracked_board(
        &self,
        train: Option<(&str, NaiveDate)>,
        crs: Option<&str>,
    ) -> Option<&'a BoardSampleRow> {
        let (uid, date) = train?;
        self.tracked
            .get(&(uid.to_string(), date, crs?.trim().to_ascii_uppercase()))
            .copied()
    }

    /// The boards relevant to one stop, each with whether it was found by
    /// the stop's own CRS (`true`) or only through its TIPLOC (`false`).
    fn boards_for(
        &self,
        crs: Option<&str>,
        tiploc: Option<&str>,
    ) -> Vec<(&'a BoardSampleRow, bool)> {
        let mut out: Vec<(&'a BoardSampleRow, bool)> = Vec::new();
        if let Some(row) = crs.and_then(|crs| self.by_crs.get(&crs.trim().to_ascii_uppercase())) {
            out.push((row, true));
        }
        if let Some(rows) = tiploc.and_then(|t| self.by_tiploc.get(&t.to_ascii_uppercase())) {
            for row in rows {
                if !out.iter().any(|(seen, _)| std::ptr::eq(*seen, *row)) {
                    out.push((row, false));
                }
            }
        }
        out
    }
}

/// `etd - std` in whole minutes, `None` unless `etd` is a time or
/// "On time". Early running clamps to 0 and a midnight wrap is handled the
/// same way as `poller-ldbws`'s `compute_delay_minutes` (only a diff below
/// -12 h is a wrap), but a status word is `None` here, not 0.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a difference of two times of day, within +-1440 minutes"
)]
pub fn board_delay_minutes(std: &str, etd: &str) -> Option<i32> {
    let scheduled = NaiveTime::parse_from_str(std, "%H:%M").ok()?;
    if etd.eq_ignore_ascii_case("On time") {
        return Some(0);
    }
    let estimated = NaiveTime::parse_from_str(etd, "%H:%M").ok()?;
    let diff = (estimated - scheduled).num_minutes();
    Some(if diff < -720 {
        (diff + 1440) as i32
    } else {
        diff.max(0) as i32
    })
}

fn rsid_prefix(rsid: &str) -> Option<&str> {
    rsid.get(..RSID_PREFIX_LEN)
}

/// Exactly one element, or `None`.
fn only<T>(mut items: Vec<T>) -> Option<T> {
    if items.len() == 1 { items.pop() } else { None }
}

/// The one board row that is this train at `stop`, with its board's poll
/// time. See the module doc for every rule; "has the train left" is the
/// caller's, as it gates `board` but not the platform.
fn match_stop<'a>(
    stop: &JourneyStop,
    boards: &BoardIndex<'a>,
    keys: &TrainBoardKeys,
    train: Option<(&str, NaiveDate)>,
    terminus_crs: Option<&str>,
    now: DateTime<Utc>,
) -> Option<(&'a common::StationDeparture, DateTime<Utc>)> {
    // The tracked-stop board first (DS-127): it is this stop's own board,
    // narrowed to this train's time, so it is the board to trust.
    if let Some(board) = boards.tracked_board(train, stop.crs.as_deref())
        && let Some(found) = match_in_boards(stop, vec![(board, true)], keys, terminus_crs, now)
    {
        return Some(found);
    }
    match_in_boards(
        stop,
        boards.boards_for(stop.crs.as_deref(), stop.tiploc.as_deref()),
        keys,
        terminus_crs,
        now,
    )
}

/// [`match_stop`]'s rules over one set of boards, each with whether it was
/// found by the stop's own CRS.
#[expect(
    clippy::items_after_statements,
    clippy::match_same_arms,
    reason = "a local type or import sits next to its only use; separate arms document distinct cases"
)]
fn match_in_boards<'a>(
    stop: &JourneyStop,
    boards: Vec<(&'a BoardSampleRow, bool)>,
    keys: &TrainBoardKeys,
    terminus_crs: Option<&str>,
    now: DateTime<Utc>,
) -> Option<(&'a common::StationDeparture, DateTime<Utc>)> {
    let booked = stop.timetable.working_minute_departure?;
    let stop_tiploc = stop.tiploc.as_deref();

    struct Candidate<'a> {
        row: &'a common::StationDeparture,
        polled_at: DateTime<Utc>,
        delta: Duration,
    }
    let mut candidates: Vec<Candidate<'a>> = Vec::new();
    for (board, by_crs) in boards {
        let polled_at = board.sample.polled_at;
        if now - polled_at > BOARD_FRESHNESS {
            continue;
        }
        for row in &board.sample.departures {
            // A bus or ferry row is never this train (DS-638).
            if !crate::data::board_mode::is_train(row) {
                continue;
            }
            let hint = common::service_id_tiploc(&row.service_id);
            let tiploc_ok = match (hint, stop_tiploc) {
                (Some(hint), Some(stop_tiploc)) => hint.eq_ignore_ascii_case(stop_tiploc),
                // No parseable hint: no veto on the stop's own board, but a
                // board reached only by TIPLOC needs the TIPLOC to agree.
                (None, _) => by_crs,
                (Some(_), None) => by_crs,
            };
            if !tiploc_ok {
                continue;
            }
            let Ok(std) = NaiveTime::parse_from_str(&row.scheduled, "%H:%M") else {
                continue;
            };
            let Some(at) = crate::data::eta_blend::resolve_london_time_near(polled_at, std) else {
                continue;
            };
            let delta = (at - booked).abs();
            if delta > Duration::minutes(RSID_WINDOW_MINUTES) {
                continue;
            }
            candidates.push(Candidate {
                row,
                polled_at,
                delta,
            });
        }
    }

    let picked = match keys.rsid.as_deref() {
        Some(rsid) if candidates.iter().any(|c| c.row.rsid.is_some()) => {
            let exact: Vec<&Candidate<'a>> = candidates
                .iter()
                .filter(|c| {
                    c.row
                        .rsid
                        .as_deref()
                        .is_some_and(|r| r.eq_ignore_ascii_case(rsid))
                })
                .collect();
            if exact.is_empty() {
                let prefix = rsid_prefix(rsid)?;
                only(
                    candidates
                        .iter()
                        .filter(|c| {
                            c.row
                                .rsid
                                .as_deref()
                                .and_then(rsid_prefix)
                                .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
                        })
                        .collect(),
                )?
            } else {
                only(exact)?
            }
        }
        _ => {
            let terminus = terminus_crs?;
            let operator = keys.operator.as_deref()?;
            only(
                candidates
                    .iter()
                    .filter(|c| c.delta <= Duration::minutes(TIMETABLE_WINDOW_MINUTES))
                    .filter(|c| c.row.destination_crs.eq_ignore_ascii_case(terminus))
                    .filter(|c| c.row.operator.eq_ignore_ascii_case(operator))
                    .collect(),
            )?
        }
    };
    Some((picked.row, picked.polled_at))
}

/// The one arrival row on this train's tracked arrival board at `stop`
/// that is this train (DS-152; see the module doc).
fn match_arrival<'a>(
    stop: &JourneyStop,
    board: &'a TrackedArrivalRow,
    keys: &TrainBoardKeys,
    origin_crs: Option<&str>,
    now: DateTime<Utc>,
) -> Option<&'a common::StationArrival> {
    let booked = stop.timetable.working_minute_arrival?;
    if now - board.polled_at > BOARD_FRESHNESS {
        return None;
    }
    let candidates: Vec<(&'a common::StationArrival, Duration)> = board
        .arrivals
        .iter()
        .filter_map(|row| {
            let sta = NaiveTime::parse_from_str(&row.scheduled, "%H:%M").ok()?;
            let at = crate::data::eta_blend::resolve_london_time_near(board.polled_at, sta)?;
            let delta = (at - booked).abs();
            (delta <= Duration::minutes(RSID_WINDOW_MINUTES)).then_some((row, delta))
        })
        .collect();
    match keys.rsid.as_deref() {
        Some(rsid) if candidates.iter().any(|(row, _)| row.rsid.is_some()) => {
            let exact: Vec<&common::StationArrival> = candidates
                .iter()
                .filter(|(row, _)| {
                    row.rsid
                        .as_deref()
                        .is_some_and(|r| r.eq_ignore_ascii_case(rsid))
                })
                .map(|(row, _)| *row)
                .collect();
            if exact.is_empty() {
                let prefix = rsid_prefix(rsid)?;
                only(
                    candidates
                        .iter()
                        .filter(|(row, _)| {
                            row.rsid
                                .as_deref()
                                .and_then(rsid_prefix)
                                .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
                        })
                        .map(|(row, _)| *row)
                        .collect(),
                )
            } else {
                only(exact)
            }
        }
        _ => {
            let origin = origin_crs?;
            let operator = keys.operator.as_deref()?;
            only(
                candidates
                    .iter()
                    .filter(|(_, delta)| *delta <= Duration::minutes(TIMETABLE_WINDOW_MINUTES))
                    .filter(|(row, _)| {
                        row.origin_crs
                            .as_deref()
                            .is_some_and(|o| o.eq_ignore_ascii_case(origin))
                    })
                    .filter(|(row, _)| row.operator.eq_ignore_ascii_case(operator))
                    .map(|(row, _)| *row)
                    .collect(),
            )
        }
    }
}

/// The arrival-board half of the overlay (DS-152): for every stop with a
/// booked arrival and still no live platform, a matched arrival row with a
/// platform sets it (`active`, or `cancelled` when the row is). No
/// first-seen platform exists for an arrival board, so `platformChanged`
/// is left to `journey::apply_platform_basis`'s booked comparison.
fn apply_tracked_arrival_boards(
    stops: &mut [JourneyStop],
    boards: &BoardIndex<'_>,
    keys: &TrainBoardKeys,
    train: Option<(&str, NaiveDate)>,
    now: DateTime<Utc>,
) {
    if boards.tracked_arrivals.is_empty() {
        return;
    }
    let origin_crs = stops
        .iter()
        .find(|stop| stop.kind == Some(schedule_query::CallingPointKind::Origin))
        .and_then(|stop| stop.crs.clone());
    for stop in stops.iter_mut() {
        if stop.platform.is_some() {
            continue;
        }
        let Some(board) = boards.tracked_arrival_board(train, stop.crs.as_deref()) else {
            continue;
        };
        let Some(row) = match_arrival(stop, board, keys, origin_crs.as_deref(), now) else {
            continue;
        };
        let Some(platform) = row.platform.clone() else {
            continue;
        };
        stop.planned_platform = None;
        stop.platform_changed = false;
        stop.platform = Some(platform);
        stop.platform_status = Some(if row.is_cancelled {
            PlatformStatus::Cancelled
        } else {
            PlatformStatus::Active
        });
    }
}

/// Sets `board` on every stop of one train, and its platform fields where
/// the matched row has a platform (see the module doc). Run after the
/// movement overlay, which it reads to tell whether the train has left a
/// stop, and after `journey::apply_origin_platform`, whose pin-time
/// snapshot a live board row replaces.
pub fn apply_station_sample_board(
    stops: &mut [JourneyStop],
    boards: &BoardIndex<'_>,
    keys: &TrainBoardKeys,
    now: DateTime<Utc>,
) {
    apply_station_sample_board_for_train(stops, boards, keys, None, now);
}

/// [`apply_station_sample_board`] for a known train, whose tracked-stop
/// boards (DS-127) are tried before the stations' general samples.
pub fn apply_station_sample_board_for_train(
    stops: &mut [JourneyStop],
    boards: &BoardIndex<'_>,
    keys: &TrainBoardKeys,
    train: Option<(&str, NaiveDate)>,
    now: DateTime<Utc>,
) {
    for stop in stops.iter_mut() {
        stop.board = None;
    }
    if boards.is_empty() {
        return;
    }
    let terminus_crs = stops
        .iter()
        .rev()
        .find(|stop| stop.kind == Some(schedule_query::CallingPointKind::Terminate))
        .and_then(|stop| stop.crs.clone());
    // Every stop before the last one TRUST reported any movement at has
    // been left, even if its own departure report is missing.
    let last_reported = stops
        .iter()
        .rposition(|stop| stop.actual_arrival.is_some() || stop.actual_departure.is_some());
    for (index, stop) in stops.iter_mut().enumerate() {
        let Some((row, polled_at)) =
            match_stop(stop, boards, keys, train, terminus_crs.as_deref(), now)
        else {
            continue;
        };
        apply_board_platform(stop, row);
        let has_left =
            stop.actual_departure.is_some() || last_reported.is_some_and(|last| index < last);
        if has_left {
            continue;
        }
        stop.board = Some(StopBoard {
            delay_reason: row.delay_reason.clone(),
            cancel_reason: row.cancel_reason.clone(),
            is_cancelled: row.is_cancelled,
            delay_minutes: if row.is_cancelled {
                None
            } else {
                board_delay_minutes(&row.scheduled, &row.estimated)
            },
            estimated: row.estimated.clone(),
            observed_at: polled_at,
        });
    }
    apply_tracked_arrival_boards(stops, boards, keys, train, now);
}

/// The platform half of the overlay: a matched row with a platform
/// replaces the stop's platform fields wholesale, marked cancelled when the
/// row is; a row without one leaves them as they were, except that a
/// cancelled row marks a kept platform cancelled. See the module doc.
fn apply_board_platform(stop: &mut JourneyStop, row: &common::StationDeparture) {
    let status = if row.is_cancelled {
        PlatformStatus::Cancelled
    } else {
        PlatformStatus::Active
    };
    let Some(platform) = row.platform.clone() else {
        if row.is_cancelled && stop.platform.is_some() {
            stop.platform_status = Some(status);
        }
        return;
    };
    stop.planned_platform.clone_from(&row.planned_platform);
    // Mirrors `api::render::station_departure_json`'s identical derivation
    // for `StationDeparture`.
    stop.platform_changed = stop
        .planned_platform
        .as_deref()
        .is_some_and(|planned| planned != platform);
    stop.platform = Some(platform);
    stop.platform_status = Some(status);
}

const UNREADABLE_BOARD_METRIC: &str = "api_tracked_board_unreadable_total";

/// Registers `api_tracked_board_unreadable_total{kind}` at 0: the reads that left
/// out a tracked stop's stored board (`departure` or `arrival`) because it does
/// not decode. A change of format would otherwise hide every board without a
/// sign. Call once the recorder is installed.
pub fn register_metrics() {
    for kind in ["departure", "arrival"] {
        count_unreadable(kind, 0);
    }
}

fn count_unreadable(kind: &'static str, boards: u64) {
    metrics::counter!(
        ds_runtime::metrics::metric_name(UNREADABLE_BOARD_METRIC),
        "kind" => kind
    )
    .increment(boards);
}

/// The tracked-stop boards (`tracked_stop_boards`, DS-127) of every
/// `(train_uid, service_date)` in `trains`. One query, on the table's key. A
/// row whose departures do not decode is left out (logged and counted).
pub async fn tracked_boards_for_trains(
    pool: &PgPool,
    trains: &[(String, NaiveDate)],
) -> anyhow::Result<Vec<TrackedBoardRow>> {
    if trains.is_empty() {
        return Ok(Vec::new());
    }
    let uids: Vec<&str> = trains.iter().map(|(uid, _)| uid.as_str()).collect();
    let dates: Vec<NaiveDate> = trains.iter().map(|(_, date)| *date).collect();
    let rows: Vec<(String, NaiveDate, String, DateTime<Utc>, serde_json::Value)> = sqlx::query_as(
        "SELECT b.train_uid, b.service_date, b.crs, b.polled_at, b.departures \
         FROM UNNEST($1::text[], $2::date[]) AS k(train_uid, service_date) \
         JOIN tracked_stop_boards b \
           ON b.train_uid = k.train_uid AND b.service_date = k.service_date",
    )
    .bind(&uids)
    .bind(&dates)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(train_uid, service_date, crs, polled_at, departures)| {
            match serde_json::from_value(departures) {
                Ok(departures) => Some(TrackedBoardRow {
                    train_uid,
                    service_date,
                    board: BoardSampleRow {
                        sample: common::StationSample {
                            truncated_to: None,
                            crs,
                            polled_at,
                            departures,
                        },
                        tiplocs: Vec::new(),
                    },
                }),
                Err(err) => {
                    tracing::warn!(%train_uid, %service_date, %crs, error = %err, "skipping a departure board that does not decode");
                    count_unreadable("departure", 1);
                    None
                }
            }
        })
        .collect())
}

/// The tracked-stop arrival boards (`tracked_stop_arrival_boards`, DS-152)
/// of every `(train_uid, service_date)` in `trains`. One query, on the
/// table's key. A row whose arrivals do not decode is left out (logged and
/// counted).
pub async fn tracked_arrivals_for_trains(
    pool: &PgPool,
    trains: &[(String, NaiveDate)],
) -> anyhow::Result<Vec<TrackedArrivalRow>> {
    if trains.is_empty() {
        return Ok(Vec::new());
    }
    let uids: Vec<&str> = trains.iter().map(|(uid, _)| uid.as_str()).collect();
    let dates: Vec<NaiveDate> = trains.iter().map(|(_, date)| *date).collect();
    let rows: Vec<(String, NaiveDate, String, DateTime<Utc>, serde_json::Value)> = sqlx::query_as(
        "SELECT b.train_uid, b.service_date, b.crs, b.polled_at, b.arrivals \
         FROM UNNEST($1::text[], $2::date[]) AS k(train_uid, service_date) \
         JOIN tracked_stop_arrival_boards b \
           ON b.train_uid = k.train_uid AND b.service_date = k.service_date",
    )
    .bind(&uids)
    .bind(&dates)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(train_uid, service_date, crs, polled_at, arrivals)| {
            match serde_json::from_value(arrivals) {
                Ok(arrivals) => Some(TrackedArrivalRow {
                    train_uid,
                    service_date,
                    crs,
                    polled_at,
                    arrivals,
                }),
                Err(err) => {
                    tracing::warn!(%train_uid, %service_date, %crs, error = %err, "skipping an arrival board that does not decode");
                    count_unreadable("arrival", 1);
                    None
                }
            }
        })
        .collect())
}

/// [`TrainBoardKeys`] for every `(train_uid, service_date)`, from
/// `schedule_destination_departures` (index
/// `(train_uid, service_date, scheduled)`). A value is `None` unless the
/// train's rows agree on exactly one, the same rule as
/// `train_operator::operators_for_trains`. A train with no rows is absent.
pub async fn board_keys_for_trains(
    pool: &PgPool,
    trains: &[(String, NaiveDate)],
) -> anyhow::Result<HashMap<(String, NaiveDate), TrainBoardKeys>> {
    if trains.is_empty() {
        return Ok(HashMap::new());
    }
    let uids: Vec<&str> = trains.iter().map(|(uid, _)| uid.as_str()).collect();
    let dates: Vec<NaiveDate> = trains.iter().map(|(_, date)| *date).collect();
    let rows: Vec<(String, NaiveDate, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT d.train_uid, d.service_date, \
                CASE WHEN COUNT(DISTINCT d.rsid) = 1 THEN MIN(d.rsid) END, \
                CASE WHEN COUNT(DISTINCT d.operator_atoc) = 1 THEN MIN(d.operator_atoc) END \
         FROM UNNEST($1::text[], $2::date[]) AS k(train_uid, service_date) \
         JOIN schedule_destination_departures d \
           ON d.train_uid = k.train_uid AND d.service_date = k.service_date \
         GROUP BY d.train_uid, d.service_date",
    )
    .bind(&uids)
    .bind(&dates)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(uid, date, rsid, operator)| {
            (
                (uid, date),
                TrainBoardKeys {
                    rsid: rsid
                        .map(|r| r.trim().to_ascii_uppercase())
                        .filter(|r| !r.is_empty()),
                    operator,
                },
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::journey::PlatformStatus::{Active, Cancelled};
    use crate::data::journey::test_support::stop;
    use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};

    const NOW: &str = "2026-09-28T16:00:00Z";

    fn now() -> DateTime<Utc> {
        NOW.parse().unwrap()
    }

    fn row(
        service_id: &str,
        std: &str,
        etd: &str,
        destination: &str,
        rsid: Option<&str>,
    ) -> common::StationDeparture {
        common::StationDeparture {
            service_id: service_id.to_string(),
            operator: "SW".to_string(),
            destination_crs: destination.to_string(),
            scheduled: std.to_string(),
            estimated: etd.to_string(),
            is_cancelled: false,
            delay_minutes: 0,
            cancel_reason: None,
            delay_reason: None,
            headcode: None,
            skipped_stations: vec![],
            platform: None,
            planned_platform: None,
            rsid: rsid.map(str::to_string),
            calling_points: vec![],
            mode: None,
        }
    }

    fn sample_board(
        crs: &str,
        polled_at: &str,
        tiplocs: &[&str],
        departures: Vec<common::StationDeparture>,
    ) -> BoardSampleRow {
        BoardSampleRow {
            sample: common::StationSample {
                truncated_to: None,
                crs: crs.to_string(),
                polled_at: polled_at.parse().unwrap(),
                departures,
            },
            tiplocs: tiplocs.iter().map(ToString::to_string).collect(),
        }
    }

    /// WAT 17:00 BST -> CLJ 17:07 -> WOK (16:00Z / 16:07Z UTC).
    fn journey() -> Vec<JourneyStop> {
        vec![
            stop("WAT", "WATRLMN", Origin, Some("2026-09-28T16:00:00Z")),
            stop("CLJ", "CLPHMJM", Intermediate, Some("2026-09-28T16:07:00Z")),
            stop("WOK", "WOKING", Terminate, None),
        ]
    }

    fn keys(rsid: Option<&str>) -> TrainBoardKeys {
        TrainBoardKeys {
            rsid: rsid.map(str::to_string),
            operator: Some("SW".to_string()),
        }
    }

    fn apply(stops: &mut [JourneyStop], rows: &[BoardSampleRow], keys: &TrainBoardKeys) {
        apply_station_sample_board(stops, &BoardIndex::new(rows), keys, now());
    }

    #[test]
    fn an_rsid_match_wins_over_a_same_time_same_destination_row() {
        let mut stops = journey();
        let mut ours = row("9100001WATRLMN_", "17:00", "17:06", "WOK", Some("SW123400"));
        ours.delay_reason = Some("a signalling fault".to_string());
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &["WATRLMN"],
            vec![
                row(
                    "9100002WATRLMN_",
                    "17:00",
                    "On time",
                    "WOK",
                    Some("SW999900"),
                ),
                ours,
            ],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(
            stops[0].board,
            Some(StopBoard {
                delay_reason: Some("a signalling fault".to_string()),
                cancel_reason: None,
                is_cancelled: false,
                delay_minutes: Some(6),
                estimated: "17:06".to_string(),
                observed_at: "2026-09-28T15:58:00Z".parse().unwrap(),
            })
        );
        assert_eq!(stops[1].board, None, "CLJ has no board");
        assert_eq!(
            stops[2].board, None,
            "a terminating stop is never on a board"
        );
    }

    #[test]
    fn an_rsid_prefix_matches_a_portion_suffix_but_a_foreign_rsid_is_null_not_a_guess() {
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![row(
                "9100001WATRLMN_",
                "17:01",
                "On time",
                "WOK",
                Some("SW123401"),
            )],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(stops[0].board.as_ref().unwrap().delay_minutes, Some(0));

        // Same destination, operator and time, but it names another train.
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![row(
                "9100001WATRLMN_",
                "17:00",
                "On time",
                "WOK",
                Some("SW555500"),
            )],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(stops[0].board, None);
    }

    #[test]
    fn two_rows_with_the_same_rsid_prefix_are_a_tie_and_null() {
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![
                row(
                    "9100001WATRLMN_",
                    "17:00",
                    "On time",
                    "WOK",
                    Some("SW123401"),
                ),
                row(
                    "9100002WATRLMN_",
                    "17:00",
                    "On time",
                    "GLD",
                    Some("SW123402"),
                ),
            ],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(stops[0].board, None);
    }

    #[test]
    fn without_rsids_a_unique_destination_operator_time_row_matches_and_a_tie_is_null() {
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![
                row("9100001WATRLMN_", "17:01", "Delayed", "WOK", None),
                // Different destination at the same time: not a candidate.
                row("9100002WATRLMN_", "17:00", "On time", "GLD", None),
                // Right destination, 4 minutes out: outside the 2-minute window.
                row("9100003WATRLMN_", "17:04", "On time", "WOK", None),
            ],
        )];
        apply(&mut stops, &rows, &keys(None));
        let board = stops[0].board.as_ref().expect("unique match");
        assert_eq!(board.estimated, "Delayed");
        assert_eq!(board.delay_minutes, None, "Delayed is unknown, not on time");

        // Board rows carry no RSID yet, the train has one: same fallback.
        let mut stops = journey();
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert!(stops[0].board.is_some());

        // Two same-destination rows within 2 minutes: null, not nearest.
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![
                row("9100001WATRLMN_", "17:00", "On time", "WOK", None),
                row("9100002WATRLMN_", "17:02", "On time", "WOK", None),
            ],
        )];
        apply(&mut stops, &rows, &keys(None));
        assert_eq!(stops[0].board, None);

        // No known operator: the fallback cannot run.
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![row("9100001WATRLMN_", "17:00", "On time", "WOK", None)],
        )];
        apply(&mut stops, &rows, &TrainBoardKeys::default());
        assert_eq!(stops[0].board, None);
    }

    #[test]
    fn a_cancelled_row_matches_and_carries_its_reason_with_no_delay_minutes() {
        let mut stops = journey();
        let mut cancelled = row(
            "9100001CLPHMJM_",
            "17:07",
            "Cancelled",
            "WOK",
            Some("SW123400"),
        );
        cancelled.is_cancelled = true;
        cancelled.cancel_reason = Some("a shortage of train crew".to_string());
        let rows = [sample_board(
            "CLJ",
            "2026-09-28T15:59:30Z",
            &[],
            vec![cancelled],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        let board = stops[1]
            .board
            .as_ref()
            .expect("cancelled rows are candidates");
        assert!(board.is_cancelled);
        assert_eq!(
            board.cancel_reason.as_deref(),
            Some("a shortage of train crew")
        );
        assert_eq!(board.delay_minutes, None);
    }

    #[test]
    fn a_stale_board_is_ignored() {
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:49:59Z",
            &[],
            vec![row(
                "9100001WATRLMN_",
                "17:00",
                "On time",
                "WOK",
                Some("SW123400"),
            )],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(stops[0].board, None);

        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:50:00Z",
            &[],
            vec![row(
                "9100001WATRLMN_",
                "17:00",
                "On time",
                "WOK",
                Some("SW123400"),
            )],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert!(
            stops[0].board.is_some(),
            "exactly 10 minutes old is still fresh"
        );
    }

    #[test]
    fn a_stop_the_train_has_left_is_null_even_while_its_row_is_still_on_the_board() {
        let rows = [
            sample_board(
                "WAT",
                "2026-09-28T15:59:00Z",
                &[],
                vec![row(
                    "9100001WATRLMN_",
                    "17:00",
                    "17:03",
                    "WOK",
                    Some("SW123400"),
                )],
            ),
            sample_board(
                "CLJ",
                "2026-09-28T15:59:00Z",
                &[],
                vec![row(
                    "9100001CLPHMJM_",
                    "17:07",
                    "17:10",
                    "WOK",
                    Some("SW123400"),
                )],
            ),
        ];
        // TRUST reported the WAT departure.
        let mut stops = journey();
        stops[0].actual_departure = Some("2026-09-28T16:03:00Z".parse().unwrap());
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(stops[0].board, None);
        assert!(stops[1].board.is_some());

        // No WAT departure report, but an arrival at CLJ: WAT was left.
        let mut stops = journey();
        stops[1].actual_arrival = Some("2026-09-28T16:09:00Z".parse().unwrap());
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(stops[0].board, None);
        assert!(stops[1].board.is_some(), "arrived but not yet departed");
    }

    #[test]
    fn a_service_id_for_another_tiploc_is_excluded_and_an_opaque_one_is_no_veto() {
        let mut stops = journey();
        let rows = [sample_board(
            "CLJ",
            "2026-09-28T15:59:00Z",
            &[],
            // Windsor-lines TIPLOC at the same station: a different call.
            vec![row(
                "9100001CLPHMJW_",
                "17:07",
                "On time",
                "WOK",
                Some("SW123400"),
            )],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(stops[1].board, None);

        let mut stops = journey();
        let rows = [sample_board(
            "CLJ",
            "2026-09-28T15:59:00Z",
            &[],
            vec![row("opaque==", "17:07", "On time", "WOK", Some("SW123400"))],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert!(stops[1].board.is_some());
    }

    #[test]
    fn a_sub_crs_stop_matches_the_main_stations_board_through_its_tiplocs() {
        // Elizabeth line at Paddington: the stop's CRS is PDX, which has no
        // board; PAD's board covers PADTLL.
        let mut stops = vec![
            stop("PDX", "PADTLL", Origin, Some("2026-09-28T16:00:00Z")),
            stop("ABW", "ABWDXR", Terminate, None),
        ];
        let rows = [sample_board(
            "PAD",
            "2026-09-28T15:59:00Z",
            &["PADTON", "PADTLL"],
            vec![
                row(
                    "9100001PADTON_1",
                    "17:00",
                    "On time",
                    "ABW",
                    Some("XR111100"),
                ),
                row("9100002PADTLL_1", "17:00", "17:02", "ABW", Some("XR123400")),
                // Opaque serviceID on a board found only by TIPLOC: vetoed.
                row("opaque==", "17:00", "On time", "ABW", Some("XR123400")),
            ],
        )];
        let keys = TrainBoardKeys {
            rsid: Some("XR123400".to_string()),
            operator: Some("XR".to_string()),
        };
        apply(&mut stops, &rows, &keys);
        assert_eq!(stops[0].board.as_ref().unwrap().estimated, "17:02");
    }

    /// DS-127: the tracked-stop board is this train's own, narrowed board,
    /// so its row wins over an ambiguous general board, and it reaches a
    /// station the general sample does not cover at all.
    #[test]
    fn a_tracked_stop_board_is_tried_before_the_general_sample() {
        let date: NaiveDate = "2026-09-28".parse().unwrap();
        let mut stops = journey();
        // The general WAT board has two rows the same RSID prefix: ambiguous.
        let general = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &["WATRLMN"],
            vec![
                with_platform(
                    row("9100001WATRLMN_", "17:00", "17:06", "WOK", Some("SW123401")),
                    Some("4"),
                    Some("4"),
                ),
                with_platform(
                    row(
                        "9100002WATRLMN_",
                        "17:00",
                        "On time",
                        "WOK",
                        Some("SW123402"),
                    ),
                    Some("5"),
                    Some("5"),
                ),
            ],
        )];
        let tracked = [
            TrackedBoardRow {
                train_uid: "W12345".to_string(),
                service_date: date,
                board: sample_board(
                    "WAT",
                    "2026-09-28T15:59:00Z",
                    &[],
                    vec![with_platform(
                        row("9100001WATRLMN_", "17:00", "17:06", "WOK", Some("SW123400")),
                        Some("11"),
                        Some("11"),
                    )],
                ),
            },
            // CLJ is not sampled at all.
            TrackedBoardRow {
                train_uid: "W12345".to_string(),
                service_date: date,
                board: sample_board(
                    "CLJ",
                    "2026-09-28T15:59:00Z",
                    &[],
                    vec![with_platform(
                        row("9100003CLPHMJM_", "17:07", "17:12", "WOK", Some("SW123400")),
                        Some("9"),
                        Some("9"),
                    )],
                ),
            },
        ];
        let index = BoardIndex::with_tracked(&general, &tracked);
        apply_station_sample_board_for_train(
            &mut stops,
            &index,
            &keys(Some("SW123400")),
            Some(("W12345", date)),
            now(),
        );
        assert_eq!(stops[0].platform.as_deref(), Some("11"));
        assert_eq!(stops[1].platform.as_deref(), Some("9"));
        assert_eq!(stops[1].board.as_ref().unwrap().estimated, "17:12");

        // Another train's tracked boards are never used.
        let mut other = journey();
        apply_station_sample_board_for_train(
            &mut other,
            &index,
            &keys(Some("SW123400")),
            Some(("W99999", date)),
            now(),
        );
        assert_eq!(other[1].platform, None);
    }

    #[test]
    fn a_post_midnight_std_is_dated_to_the_next_day() {
        // 00:05 BST on the 29th = 23:05Z on the 28th, board polled 23:00Z.
        let mut stops = vec![
            stop("WAT", "WATRLMN", Origin, Some("2026-09-28T23:05:00Z")),
            stop("WOK", "WOKING", Terminate, None),
        ];
        let rows = [sample_board(
            "WAT",
            "2026-09-28T23:00:00Z",
            &[],
            vec![row(
                "9100001WATRLMN_",
                "00:05",
                "00:07",
                "WOK",
                Some("SW123400"),
            )],
        )];
        apply_station_sample_board(
            &mut stops,
            &BoardIndex::new(&rows),
            &keys(Some("SW123400")),
            "2026-09-28T23:01:00Z".parse().unwrap(),
        );
        assert_eq!(stops[0].board.as_ref().unwrap().delay_minutes, Some(2));
    }

    // --- The platform half of the overlay ---

    fn with_platform(
        mut row: common::StationDeparture,
        platform: Option<&str>,
        planned: Option<&str>,
    ) -> common::StationDeparture {
        row.platform = platform.map(str::to_string);
        row.planned_platform = planned.map(str::to_string);
        row
    }

    type Platform<'a> = (
        Option<&'a str>,
        Option<&'a str>,
        bool,
        Option<PlatformStatus>,
    );

    fn platforms(stops: &[JourneyStop]) -> Vec<Platform<'_>> {
        stops
            .iter()
            .map(|stop| {
                (
                    stop.platform.as_deref(),
                    stop.planned_platform.as_deref(),
                    stop.platform_changed,
                    stop.platform_status,
                )
            })
            .collect()
    }

    /// The origin's pin-time snapshot, as `journey::apply_origin_platform`
    /// leaves it.
    fn snapshot(stop: &mut JourneyStop, platform: &str, planned: Option<&str>) {
        stop.platform = Some(platform.to_string());
        stop.planned_platform = planned.map(str::to_string);
        stop.platform_status = Some(Active);
    }

    #[test]
    fn each_departing_stop_takes_its_own_rows_platform_and_the_terminus_stays_unknown() {
        let mut stops = journey();
        // Pin-time origin snapshot; the fresher board row replaces it.
        snapshot(&mut stops[0], "6", Some("6"));
        let rows = [
            sample_board(
                "WAT",
                "2026-09-28T15:58:00Z",
                &[],
                vec![with_platform(
                    row(
                        "9100001WATRLMN_",
                        "17:00",
                        "On time",
                        "WOK",
                        Some("SW123400"),
                    ),
                    Some("9"),
                    Some("6"),
                )],
            ),
            sample_board(
                "CLJ",
                "2026-09-28T15:59:00Z",
                &[],
                // Board `std` a minute off the CIF working time.
                vec![with_platform(
                    row(
                        "9100001CLPHMJM_",
                        "17:08",
                        "On time",
                        "WOK",
                        Some("SW123400"),
                    ),
                    Some("10"),
                    None,
                )],
            ),
        ];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(
            platforms(&stops),
            vec![
                (Some("9"), Some("6"), true, Some(Active)),
                (Some("10"), None, false, Some(Active)),
                (None, None, false, None),
            ]
        );
    }

    #[test]
    fn another_trains_platform_no_longer_leaks_onto_the_stop() {
        // The old overlay took the nearest same-destination row: here, the
        // other train's, exactly on the booked time.
        let foreign = with_platform(
            row(
                "9100002WATRLMN_",
                "17:00",
                "On time",
                "WOK",
                Some("SW999900"),
            ),
            Some("1"),
            Some("1"),
        );
        let ours = with_platform(
            row(
                "9100001WATRLMN_",
                "17:01",
                "On time",
                "WOK",
                Some("SW123400"),
            ),
            Some("9"),
            Some("9"),
        );
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![foreign.clone(), ours],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(
            platforms(&stops)[0],
            (Some("9"), Some("9"), false, Some(Active))
        );

        // Our row is not on the board (yet): nothing, not the other train's.
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![foreign],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(platforms(&stops)[0], (None, None, false, None));
    }

    #[test]
    fn an_rsid_mismatch_supplies_no_platform_and_keeps_the_origin_snapshot() {
        let mut stops = journey();
        snapshot(&mut stops[0], "6", None);
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![with_platform(
                row(
                    "9100001WATRLMN_",
                    "17:00",
                    "On time",
                    "WOK",
                    Some("SW555500"),
                ),
                Some("4"),
                Some("4"),
            )],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(platforms(&stops)[0], (Some("6"), None, false, Some(Active)));
        assert_eq!(stops[0].board, None);
    }

    #[test]
    fn a_tie_supplies_no_platform() {
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![
                with_platform(
                    row("9100001WATRLMN_", "17:00", "On time", "WOK", None),
                    Some("3"),
                    Some("3"),
                ),
                with_platform(
                    row("9100002WATRLMN_", "17:02", "On time", "WOK", None),
                    Some("4"),
                    Some("4"),
                ),
            ],
        )];
        apply(&mut stops, &rows, &keys(None));
        assert_eq!(platforms(&stops)[0], (None, None, false, None));
    }

    #[test]
    fn a_sub_crs_stop_gets_its_platform_from_the_main_stations_board() {
        // PADTLL's CRS is PDX, which has no board; PAD's covers PADTLL.
        let mut stops = vec![
            stop("PDX", "PADTLL", Origin, Some("2026-09-28T16:00:00Z")),
            stop("ABW", "ABWDXR", Terminate, None),
        ];
        let rows = [sample_board(
            "PAD",
            "2026-09-28T15:59:00Z",
            &["PADTON", "PADTLL"],
            vec![
                with_platform(
                    row(
                        "9100001PADTON_1",
                        "17:00",
                        "On time",
                        "ABW",
                        Some("XR111100"),
                    ),
                    Some("12"),
                    Some("12"),
                ),
                with_platform(
                    row(
                        "9100002PADTLL_1",
                        "17:00",
                        "On time",
                        "ABW",
                        Some("XR123400"),
                    ),
                    Some("B"),
                    Some("A"),
                ),
            ],
        )];
        let keys = TrainBoardKeys {
            rsid: Some("XR123400".to_string()),
            operator: Some("XR".to_string()),
        };
        apply(&mut stops, &rows, &keys);
        assert_eq!(
            platforms(&stops)[0],
            (Some("B"), Some("A"), true, Some(Active))
        );
    }

    fn wat_row(cancelled: bool, platform: Option<&str>) -> common::StationDeparture {
        let mut ours = row(
            "9100001WATRLMN_",
            "17:00",
            if cancelled { "Cancelled" } else { "On time" },
            "WOK",
            Some("SW123400"),
        );
        ours.is_cancelled = cancelled;
        ours.platform = platform.map(str::to_string);
        ours.planned_platform = Some("6".to_string());
        ours
    }

    #[test]
    fn a_cancelled_row_supplies_its_platform_marked_cancelled_over_the_snapshot() {
        let mut stops = journey();
        snapshot(&mut stops[0], "6", Some("6"));
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![wat_row(true, Some("2"))],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(
            platforms(&stops)[0],
            (Some("2"), Some("6"), true, Some(Cancelled))
        );
        assert!(stops[0].board.as_ref().unwrap().is_cancelled);

        // Serialized for clients.
        let json = serde_json::to_value(&stops[0]).unwrap();
        assert_eq!(json["platform"], "2");
        assert_eq!(json["platformStatus"], "cancelled");
        let json = serde_json::to_value(&stops[2]).unwrap();
        assert!(json["platformStatus"].is_null(), "no platform, no status");
    }

    #[test]
    fn a_cancelled_row_with_no_platform_marks_the_kept_snapshot_cancelled() {
        let mut stops = journey();
        snapshot(&mut stops[0], "6", Some("6"));
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![wat_row(true, None)],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(
            platforms(&stops)[0],
            (Some("6"), Some("6"), false, Some(Cancelled))
        );

        // Nothing known and nothing on the row: still nothing.
        let mut stops = journey();
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(platforms(&stops)[0], (None, None, false, None));
    }

    #[test]
    fn a_platformless_row_leaves_the_origin_snapshot_alone() {
        let mut stops = journey();
        snapshot(&mut stops[0], "6", Some("6"));
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![wat_row(false, None)],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(
            platforms(&stops)[0],
            (Some("6"), Some("6"), false, Some(Active))
        );
        assert!(stops[0].board.is_some(), "the row still matched");
    }

    #[test]
    fn another_trains_cancellation_never_touches_the_platform() {
        let mut stops = journey();
        snapshot(&mut stops[0], "6", Some("6"));
        let mut foreign = row(
            "9100002WATRLMN_",
            "17:00",
            "Cancelled",
            "WOK",
            Some("SW999900"),
        );
        foreign.is_cancelled = true;
        foreign.platform = Some("1".to_string());
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &[],
            vec![foreign],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(
            platforms(&stops)[0],
            (Some("6"), Some("6"), false, Some(Active))
        );
    }

    #[test]
    fn the_platform_survives_leaving_but_not_a_stale_board() {
        let board = |polled_at| {
            [sample_board(
                "WAT",
                polled_at,
                &[],
                vec![with_platform(
                    row("9100001WATRLMN_", "17:00", "17:01", "WOK", Some("SW123400")),
                    Some("9"),
                    Some("9"),
                )],
            )]
        };
        // Departed per TRUST, row not yet off the board: `board` is null,
        // the platform it left from is still true.
        let mut stops = journey();
        stops[0].actual_departure = Some("2026-09-28T16:01:00Z".parse().unwrap());
        apply(
            &mut stops,
            &board("2026-09-28T15:59:00Z"),
            &keys(Some("SW123400")),
        );
        assert_eq!(stops[0].board, None);
        assert_eq!(stops[0].platform.as_deref(), Some("9"));

        let mut stops = journey();
        apply(
            &mut stops,
            &board("2026-09-28T15:49:59Z"),
            &keys(Some("SW123400")),
        );
        assert_eq!(platforms(&stops)[0], (None, None, false, None));
    }

    #[test]
    fn board_delay_minutes_is_null_for_a_status_word_and_handles_wrap_and_early() {
        assert_eq!(board_delay_minutes("10:00", "10:07"), Some(7));
        assert_eq!(board_delay_minutes("10:00", "On time"), Some(0));
        assert_eq!(board_delay_minutes("10:00", "09:58"), Some(0));
        assert_eq!(board_delay_minutes("23:58", "00:03"), Some(5));
        assert_eq!(board_delay_minutes("10:00", "Delayed"), None);
        assert_eq!(board_delay_minutes("10:00", "Cancelled"), None);
        assert_eq!(board_delay_minutes("bad", "10:00"), None);
    }

    #[test]
    fn board_serializes_camel_case_and_an_unmatched_stop_serializes_null() {
        let board = StopBoard {
            delay_reason: Some("a fault".to_string()),
            cancel_reason: None,
            is_cancelled: false,
            delay_minutes: None,
            estimated: "Delayed".to_string(),
            observed_at: "2026-09-28T15:58:00Z".parse().unwrap(),
        };
        assert_eq!(
            serde_json::to_value(&board).unwrap(),
            serde_json::json!({
                "delayReason": "a fault",
                "cancelReason": null,
                "isCancelled": false,
                "delayMinutes": null,
                "estimated": "Delayed",
                "observedAt": "2026-09-28T15:58:00Z",
            })
        );
        let unmatched = serde_json::to_value(stop("WAT", "WATRLMN", Origin, None)).unwrap();
        assert!(unmatched.get("board").is_some(), "key must be present");
        assert!(unmatched["board"].is_null());
    }

    // ---- tracked-stop arrival boards (DS-152) ----

    fn arrival(
        service_id: &str,
        sta: &str,
        platform: Option<&str>,
        rsid: Option<&str>,
    ) -> common::StationArrival {
        common::StationArrival {
            service_id: service_id.to_string(),
            operator: "SW".to_string(),
            origin_crs: Some("WAT".to_string()),
            scheduled: sta.to_string(),
            estimated: "On time".to_string(),
            is_cancelled: false,
            platform: platform.map(str::to_string),
            rsid: rsid.map(str::to_string),
        }
    }

    /// The journey with WOK's booked arrival at 17:30 BST (16:30Z).
    fn journey_arriving() -> Vec<JourneyStop> {
        let mut stops = journey();
        stops[2].timetable.working_minute_arrival = Some("2026-09-28T16:30:00Z".parse().unwrap());
        stops
    }

    const TRAIN: (&str, &str) = ("W12345", "2026-09-28");

    fn arrival_board(polled_at: &str, arrivals: Vec<common::StationArrival>) -> TrackedArrivalRow {
        TrackedArrivalRow {
            train_uid: TRAIN.0.to_string(),
            service_date: TRAIN.1.parse().unwrap(),
            crs: "WOK".to_string(),
            polled_at: polled_at.parse().unwrap(),
            arrivals,
        }
    }

    fn apply_arrivals(
        stops: &mut [JourneyStop],
        boards: &[TrackedArrivalRow],
        keys: &TrainBoardKeys,
    ) {
        let index = BoardIndex::new(&[]).with_tracked_arrivals(boards);
        apply_station_sample_board_for_train(
            stops,
            &index,
            keys,
            Some((TRAIN.0, TRAIN.1.parse().unwrap())),
            now(),
        );
    }

    #[test]
    fn an_arrival_board_gives_the_terminating_stop_its_platform() {
        let mut stops = journey_arriving();
        let boards = [arrival_board(
            "2026-09-28T15:58:00Z",
            vec![
                arrival("1", "17:30", Some("5"), Some("SW999900")),
                arrival("2", "17:31", Some("3"), Some("SW123400")),
            ],
        )];
        apply_arrivals(&mut stops, &boards, &keys(Some("SW123400")));
        assert_eq!(stops[2].platform.as_deref(), Some("3"));
        assert_eq!(stops[2].platform_status, Some(Active));
        assert!(!stops[2].platform_changed);
        assert_eq!(stops[2].planned_platform, None);
        assert_eq!(stops[2].board, None, "an arrival board never sets `board`");
        assert_eq!(stops[0].platform, None, "only the board's own stop");
    }

    #[test]
    fn an_arrival_board_without_rsids_matches_on_operator_and_origin() {
        let mut stops = journey_arriving();
        let boards = [arrival_board(
            "2026-09-28T15:58:00Z",
            vec![arrival("1", "17:30", Some("2"), None)],
        )];
        apply_arrivals(&mut stops, &boards, &keys(None));
        assert_eq!(stops[2].platform.as_deref(), Some("2"));

        // Another origin: not this train.
        let mut stops = journey_arriving();
        let mut other = arrival("1", "17:30", Some("2"), None);
        other.origin_crs = Some("BSK".to_string());
        apply_arrivals(
            &mut stops,
            &[arrival_board("2026-09-28T15:58:00Z", vec![other])],
            &keys(None),
        );
        assert_eq!(stops[2].platform, None);
    }

    #[test]
    fn a_stale_ambiguous_or_foreign_arrival_board_gives_nothing() {
        // Older than BOARD_FRESHNESS.
        let mut stops = journey_arriving();
        let stale = [arrival_board(
            "2026-09-28T15:40:00Z",
            vec![arrival("1", "17:30", Some("5"), Some("SW123400"))],
        )];
        apply_arrivals(&mut stops, &stale, &keys(Some("SW123400")));
        assert_eq!(stops[2].platform, None);

        // Two rows with our RSID: ambiguous.
        let mut stops = journey_arriving();
        let twice = [arrival_board(
            "2026-09-28T15:58:00Z",
            vec![
                arrival("1", "17:30", Some("5"), Some("SW123400")),
                arrival("2", "17:32", Some("6"), Some("SW123400")),
            ],
        )];
        apply_arrivals(&mut stops, &twice, &keys(Some("SW123400")));
        assert_eq!(stops[2].platform, None);

        // Only another train's RSID: never a guess.
        let mut stops = journey_arriving();
        let foreign = [arrival_board(
            "2026-09-28T15:58:00Z",
            vec![arrival("1", "17:30", Some("5"), Some("SW999900"))],
        )];
        apply_arrivals(&mut stops, &foreign, &keys(Some("SW123400")));
        assert_eq!(stops[2].platform, None);
    }

    #[test]
    fn an_arrival_board_never_replaces_a_live_platform() {
        let mut stops = journey_arriving();
        stops[2].platform = Some("9".to_string());
        let boards = [arrival_board(
            "2026-09-28T15:58:00Z",
            vec![arrival("1", "17:30", Some("5"), Some("SW123400"))],
        )];
        apply_arrivals(&mut stops, &boards, &keys(Some("SW123400")));
        assert_eq!(stops[2].platform.as_deref(), Some("9"));
    }

    #[test]
    fn a_cancelled_arrival_keeps_its_platform_marked_cancelled() {
        let mut stops = journey_arriving();
        let mut row = arrival("1", "17:30", Some("5"), Some("SW123400"));
        row.is_cancelled = true;
        apply_arrivals(
            &mut stops,
            &[arrival_board("2026-09-28T15:58:00Z", vec![row])],
            &keys(Some("SW123400")),
        );
        assert_eq!(stops[2].platform.as_deref(), Some("5"));
        assert_eq!(stops[2].platform_status, Some(Cancelled));
    }

    #[test]
    fn a_bus_row_is_never_matched_to_a_train_even_on_rsid_and_time() {
        let mut bus = row("9100009WATRLMN_", "17:00", "18:30", "WOK", Some("SW123400"));
        bus.mode = Some(common::ServiceMode::Bus);
        bus.platform = Some("9".to_string());
        // The bus alone: nothing to match, so no board and no platform.
        let mut stops = journey();
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &["WATRLMN"],
            vec![bus.clone()],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(stops[0].board, None);
        assert_eq!(stops[0].platform, None);
        // With the train beside it, only the train's row is read.
        let mut stops = journey();
        let mut ours = row("9100001WATRLMN_", "17:00", "17:06", "WOK", Some("SW123400"));
        ours.platform = Some("4".to_string());
        let rows = [sample_board(
            "WAT",
            "2026-09-28T15:58:00Z",
            &["WATRLMN"],
            vec![bus, ours],
        )];
        apply(&mut stops, &rows, &keys(Some("SW123400")));
        assert_eq!(stops[0].board.as_ref().unwrap().estimated, "17:06");
        assert_eq!(stops[0].platform.as_deref(), Some("4"));
    }
}

#[cfg(test)]
mod db_tests {
    use super::*;

    /// One stored board that can't be read costs only itself, on either table,
    /// and is counted.
    #[tokio::test]
    #[ignore = "requires a live database: DATABASE_URL"]
    async fn a_board_that_does_not_decode_is_left_out() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        register_metrics();
        let counted = |kind: &str, count: u32| {
            let line = format!(
                "distant_signal_api_tracked_board_unreadable_total{{kind=\"{kind}\"}} {count}"
            );
            assert!(handle.render().contains(&line), "{line}");
        };
        counted("departure", 0);
        counted("arrival", 0);
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPool::connect(&database_url)
            .await
            .expect("connect to postgres");
        let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
        let date: NaiveDate = "2099-05-19".parse().expect("date");
        let tables = [
            ("tracked_stop_boards", "departures"),
            ("tracked_stop_arrival_boards", "arrivals"),
        ];
        let _cleanup = crate::test_support::FixtureCleanup::new(
            &owner,
            tables.map(|(table, _)| format!("DELETE FROM {table} WHERE train_uid = 'SB1381'")),
        )
        .await;
        for (table, column) in tables {
            sqlx::query(&format!(
                "INSERT INTO {table} (train_uid, service_date, crs, polled_at, {column}) \
                 VALUES ('SB1381', $1, 'ZRA', now(), '[]'), \
                        ('SB1381', $1, 'ZRB', now(), '[{{\"other\": 1}}]')"
            ))
            .bind(date)
            .execute(&owner)
            .await
            .expect("boards");
        }
        let trains = [("SB1381".to_string(), date)];
        let departures = tracked_boards_for_trains(&pool, &trains)
            .await
            .expect("departure boards");
        counted("departure", 1);
        counted("arrival", 0);
        let arrivals = tracked_arrivals_for_trains(&pool, &trains)
            .await
            .expect("arrival boards");
        counted("arrival", 1);
        let read: Vec<&str> = departures
            .iter()
            .map(|row| row.board.sample.crs.as_str())
            .collect();
        assert_eq!(read, ["ZRA"]);
        let read: Vec<&str> = arrivals.iter().map(|row| row.crs.as_str()).collect();
        assert_eq!(read, ["ZRA"]);
    }
}
