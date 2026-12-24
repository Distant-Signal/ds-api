//! The public station board (`GET /public/stations/{crs}/board`, DS-638;
//! docs/station-board.md): the platform and status rules, the settings and
//! the batched reads that find the late trains and lay live data over a
//! timetable board.
//!
//! **Platform precedence** ([`resolve_platform`]), first match wins:
//!
//! 1. A call Darwin has cancelled: `none`.
//! 2. Darwin's platform for the call, unless Darwin hides it from the
//!    public (`platsup`, `cisPlatsup`: `DarwinCall::platform_hidden`, the
//!    rule `pushport_platform` applies; or the location itself is
//!    suppressed): `confirmed` when Darwin says so, else `expected`.
//! 3. The station's own LDBWS board row for the same service
//!    ([`match_ldbws`]), when exactly one row on each side shares the
//!    headcode, shown time and destination, and Darwin does not hide the
//!    call: `expected`.
//! 4. A prediction from independent data, `likely`, always labelled by
//!    `platformBasis`: `inbound` (the platform the working that forms this
//!    service arrives at, [`inbound_platforms`]; the link is the timetable's
//!    inferred turnaround, or with [`DarwinTurnaround::On`] Darwin's live
//!    next-working association first), else `booked` (the CIF
//!    platform) where Darwin hides this call's platform or the station is
//!    in [`Settings::no_booked_platform_crs`].
//! 5. The CIF booked platform, `booked`.
//! 6. `toBeAnnounced` where Darwin hides the call or the station is in the
//!    list; else `none`.
//!
//! Darwin's hidden platform string is never read past the check, and a
//! hidden inbound arrival is never a source.
//!
//! **Status** ([`live_status`]): `booked` means no live data, so a board
//! never claims `onTime` without a Darwin forecast or actual to say so.
//!
//! **Arrivals** (`board=arrivals`, [`BoardKind::Arrivals`]): the same
//! rules over a call's arrival: Darwin's `arrival_at` / `arrival_et`, the
//! working arrival (`wta`) to pick the visit and the CIF booked arrival.
//! The LDBWS step (3) is departures-only: `station_samples` holds the
//! departures board and the arrivals board is read only for tracked trains.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use crate::data::crs_groups;
use crate::data::platform_confirmation::{
    EARLY_ARRIVAL_SLACK, LATE_ARRIVAL_LIMIT, PreviousWorkingArrival, previous_working_arrivals,
};
use crate::data::station_board_confidence::ConfidenceSettings;
use crate::data::station_board_live::LiveNoteSettings;
use crate::data::station_tiploc_aliases;
use anyhow::{Result, bail};
use chrono::{NaiveDate, NaiveTime, Timelike};
use common::StationDeparture;
use ds_store::darwin::DarwinCall;
use ds_store::station_groups::StationGroups;
use serde::Serialize;
use sqlx::PgPool;

/// Turns the route on (chart `api.stationBoard.enabled`, default false).
pub const ENABLED_ENV: &str = "STATION_BOARD_ENABLED";
/// Comma-separated CRS codes of the stations whose booked platform is only
/// ever shown as a labelled prediction (`likely`, basis `booked`), never as
/// `booked` (chart `api.stationBoard.noBookedPlatformCrs`).
pub const NO_BOOKED_PLATFORM_CRS_ENV: &str = "STATION_BOARD_NO_BOOKED_PLATFORM_CRS";
/// The default of [`NO_BOOKED_PLATFORM_CRS_ENV`]: none. (Until 2026-11-28 it
/// was the six London termini, where the booked platform was withheld.)
pub const DEFAULT_NO_BOOKED_PLATFORM_CRS: [&str; 0] = [];

/// Where the working that forms a service comes from
/// ([`DarwinTurnaround`]; chart `api.stationBoard.darwinTurnaround`).
pub const DARWIN_TURNAROUND_ENV: &str = "STATION_BOARD_DARWIN_TURNAROUND";

/// Whether the inbound working (the `inbound` platform basis) comes from
/// Darwin's live next-working (NP) associations as well as the timetable's
/// inferred `schedule_turnarounds`. Default `off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DarwinTurnaround {
    /// Only `schedule_turnarounds` (the behaviour before DS-914).
    #[default]
    Off,
    /// Serve the `off` result, but also work out the `on` one and count
    /// how they differ ([`SHADOW_METRIC`]), to compare before enabling.
    Shadow,
    /// A live Darwin NP link replaces the timetable's for that service and
    /// adds one where the timetable has none.
    On,
}

impl DarwinTurnaround {
    /// `off`, `shadow` or `on` (any case); blank is `off`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "off" => Ok(Self::Off),
            "shadow" => Ok(Self::Shadow),
            "on" => Ok(Self::On),
            other => bail!("{DARWIN_TURNAROUND_ENV}: {other:?} is not off, shadow or on"),
        }
    }

    /// The setting's value as the chart writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::On => "on",
        }
    }
}

/// How old a station's LDBWS board may be and still name a platform.
pub const LDBWS_MAX_AGE_MINUTES: i64 = 10;

/// The settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub no_booked_platform_crs: BTreeSet<String>,
    /// What makes a `likely` platform `weak` (`platformConfidence`).
    pub confidence: ConfidenceSettings,
    /// [`DARWIN_TURNAROUND_ENV`].
    pub darwin_turnaround: DarwinTurnaround,
    /// The stale-Darwin note (`liveDataAvailable`), off by default.
    pub live_note: LiveNoteSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            no_booked_platform_crs: DEFAULT_NO_BOOKED_PLATFORM_CRS
                .iter()
                .map(|crs| (*crs).to_string())
                .collect(),
            confidence: ConfidenceSettings::default(),
            darwin_turnaround: DarwinTurnaround::Off,
            live_note: LiveNoteSettings::default(),
        }
    }
}

impl Settings {
    /// Reads [`ENABLED_ENV`] (default false, as the other switches) and
    /// [`NO_BOOKED_PLATFORM_CRS_ENV`] (unset is the default, none; set and
    /// blank is none too). A code that is not three letters is an error, so a
    /// typo stops the api instead of quietly showing booked platforms. The
    /// confidence lists are [`ConfidenceSettings::from_env`]'s.
    pub fn from_env() -> Result<Self> {
        let enabled = crate::data::trip_plan_live::env_bool(ENABLED_ENV, false);
        let no_booked_platform_crs = match std::env::var(NO_BOOKED_PLATFORM_CRS_ENV) {
            Err(_) => Self::default().no_booked_platform_crs,
            Ok(raw) => parse_crs_list(&raw)?,
        };
        Ok(Self {
            enabled,
            no_booked_platform_crs,
            confidence: ConfidenceSettings::from_env()?,
            darwin_turnaround: match std::env::var(DARWIN_TURNAROUND_ENV) {
                Err(_) => DarwinTurnaround::Off,
                Ok(raw) => DarwinTurnaround::parse(&raw)?,
            },
            live_note: LiveNoteSettings::from_env()?,
        })
    }

    /// Whether `crs` shows its booked platform only as a prediction.
    #[must_use]
    pub fn no_booked_platform(&self, crs: &str) -> bool {
        self.no_booked_platform_crs
            .contains(&crs.trim().to_ascii_uppercase())
    }
}

/// A comma-separated list of CRS codes, upper-cased and deduplicated.
pub fn parse_crs_list(raw: &str) -> Result<BTreeSet<String>> {
    let mut codes = BTreeSet::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry.len() != 3 || !entry.chars().all(|c| c.is_ascii_alphabetic()) {
            bail!("{NO_BOOKED_PLATFORM_CRS_ENV}: {entry:?} is not a 3-letter station code");
        }
        codes.insert(entry.to_ascii_uppercase());
    }
    Ok(codes)
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// Reads the settings once at startup; an invalid list fails startup.
pub fn init_from_env() -> Result<&'static Settings> {
    let settings = Settings::from_env()?;
    Ok(SETTINGS.get_or_init(|| settings))
}

/// The settings this process runs with ([`init_from_env`]); the defaults
/// (off) when startup never read them.
pub fn settings() -> &'static Settings {
    SETTINGS.get_or_init(|| Settings::from_env().unwrap_or_default())
}

/// What a row's `platform` rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "StationBoardPlatformStatus")]
pub enum BoardPlatformStatus {
    /// Darwin's platform, confirmed by the operator.
    Confirmed,
    /// A live platform (Darwin's, or the station's own board's) not yet
    /// confirmed.
    Expected,
    /// The timetable's platform, with no live word.
    Booked,
    /// A prediction from independent data, never Darwin's own word: see
    /// `platformBasis` for what it rests on. Always show it labelled as
    /// not announced.
    Likely,
    /// Not announced: Darwin hides it and nothing independent predicts one.
    ToBeAnnounced,
    /// No platform known.
    None,
}

/// What a `likely` platform rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "StationBoardPlatformBasis")]
pub enum BoardPlatformBasis {
    /// The working that forms this service arrives at (or is at) this
    /// platform here, and stock normally leaves from where it arrived.
    Inbound,
    /// The timetable's platform plan.
    Booked,
}

/// The platform to show, what it rests on and, for `likely`, its basis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPlatform {
    pub platform: Option<String>,
    pub status: BoardPlatformStatus,
    pub basis: Option<BoardPlatformBasis>,
}

impl ResolvedPlatform {
    fn shown(platform: String, status: BoardPlatformStatus) -> Self {
        Self {
            platform: Some(platform),
            status,
            basis: None,
        }
    }

    /// No platform, and why.
    #[must_use]
    pub fn without(status: BoardPlatformStatus) -> Self {
        Self {
            platform: None,
            status,
            basis: None,
        }
    }

    fn likely(platform: String, basis: BoardPlatformBasis) -> Self {
        Self {
            platform: Some(platform),
            status: BoardPlatformStatus::Likely,
            basis: Some(basis),
        }
    }
}

/// Where a row stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "StationBoardStatus")]
pub enum BoardStatus {
    Cancelled,
    /// Running late (a forecast or actual at least a minute after the
    /// booked time, or Darwin's "delayed, time unknown").
    Delayed,
    /// A Darwin forecast or actual within the booked minute or earlier.
    OnTime,
    /// No live data: the booked time only.
    Booked,
}

/// Which board: the services leaving the station or the ones arriving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "StationBoardKind")]
pub enum BoardKind {
    #[default]
    Departures,
    Arrivals,
}

impl BoardKind {
    /// The `board` query value: `departures` or `arrivals`, any case; `None`
    /// for anything else.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "departures" => Some(Self::Departures),
            "arrivals" => Some(Self::Arrivals),
            _ => None,
        }
    }
}

/// What Darwin says about the platform of one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DarwinPlatform<'a> {
    pub platform: Option<&'a str>,
    pub confirmed: bool,
    /// Hidden from the public: a suppressed platform or location.
    pub hidden: bool,
    pub cancelled: bool,
}

fn clean(platform: Option<&str>) -> Option<String> {
    platform
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
}

/// The platform to show and what it rests on. See the module docs; a
/// hidden Darwin platform is never read at all. `inbound` is a platform
/// [`inbound_platforms`] already vetted (never from a hidden arrival).
#[must_use]
pub fn resolve_platform(
    darwin: Option<DarwinPlatform<'_>>,
    ldbws: Option<&str>,
    inbound: Option<&str>,
    booked: Option<&str>,
    booked_is_prediction: bool,
) -> ResolvedPlatform {
    let mut hidden = false;
    if let Some(darwin) = darwin {
        if darwin.cancelled {
            return ResolvedPlatform::without(BoardPlatformStatus::None);
        }
        if darwin.hidden {
            hidden = true;
        } else if let Some(platform) = clean(darwin.platform) {
            let status = if darwin.confirmed {
                BoardPlatformStatus::Confirmed
            } else {
                BoardPlatformStatus::Expected
            };
            return ResolvedPlatform::shown(platform, status);
        }
    }
    if !hidden && let Some(platform) = clean(ldbws) {
        return ResolvedPlatform::shown(platform, BoardPlatformStatus::Expected);
    }
    if let Some(platform) = clean(inbound) {
        return ResolvedPlatform::likely(platform, BoardPlatformBasis::Inbound);
    }
    if let Some(platform) = clean(booked) {
        return if hidden || booked_is_prediction {
            ResolvedPlatform::likely(platform, BoardPlatformBasis::Booked)
        } else {
            ResolvedPlatform::shown(platform, BoardPlatformStatus::Booked)
        };
    }
    if hidden || booked_is_prediction {
        ResolvedPlatform::without(BoardPlatformStatus::ToBeAnnounced)
    } else {
        ResolvedPlatform::without(BoardPlatformStatus::None)
    }
}

/// What Darwin says about the time of one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DarwinTimes {
    pub cancelled: bool,
    /// The actual time of the event the board shows (departure, or arrival
    /// on the arrivals board), else the forecast, as minutes of the day.
    pub expected_minute: Option<u32>,
    /// The actual time is known: the train has left (arrived, on the
    /// arrivals board).
    pub gone: bool,
    /// Darwin's "delayed, time unknown".
    pub delayed_unknown: bool,
}

/// A row's status and delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveStatus {
    pub status: BoardStatus,
    pub delay_minutes: Option<u32>,
    /// Minutes since the service date's midnight at which the train is now
    /// expected, when Darwin gave a time.
    pub expected_total: Option<u32>,
    /// The last time Darwin gave has passed with no report since.
    pub overdue: bool,
}

/// Status from Darwin's word on the call and the booked shown time
/// (`shown_total`: minutes since the service date's midnight, day offset
/// included). `None` or no time at all is `booked`.
#[must_use]
pub fn live_status(darwin: Option<DarwinTimes>, shown_total: u32) -> LiveStatus {
    let booked = LiveStatus {
        status: BoardStatus::Booked,
        delay_minutes: None,
        expected_total: None,
        overdue: false,
    };
    let Some(darwin) = darwin else {
        return booked;
    };
    if darwin.cancelled {
        return LiveStatus {
            status: BoardStatus::Cancelled,
            ..booked
        };
    }
    if let Some(minute) = darwin.expected_minute {
        // The nearest day for the forecast's clock time to the shown one.
        let shown = i64::from(shown_total);
        let delta = (i64::from(minute) - shown.rem_euclid(1440) + 720).rem_euclid(1440) - 720;
        let expected_total = u32::try_from((shown + delta).max(0)).unwrap_or(0);
        let delay = u32::try_from(delta.max(0)).unwrap_or(0);
        return LiveStatus {
            status: if delay >= 1 {
                BoardStatus::Delayed
            } else {
                BoardStatus::OnTime
            },
            delay_minutes: Some(delay),
            expected_total: Some(expected_total),
            overdue: false,
        };
    }
    if darwin.delayed_unknown {
        return LiveStatus {
            status: BoardStatus::Delayed,
            ..booked
        };
    }
    booked
}

/// How long past its booked time a row with no live time stays on the board,
/// in minutes: Darwin's silence is not a departure, so a booked-only train
/// (Eurostar, any call Darwin does not carry) is held a while.
pub const BOOKED_ONLY_HOLD_MINUTES: u32 = 15;
/// How long past the time Darwin expected it a train with no actual time
/// stays on the board, in minutes. The report of a departure or arrival
/// comes after the event, so the train is probably still here or has only
/// just gone; Darwin sometimes never reports one, so it cannot stay long.
pub const OVERDUE_HOLD_MINUTES: u32 = 5;
/// How long past its booked time a train Darwin calls "delayed, time
/// unknown" stays on the board, in minutes. That is Darwin saying it has not
/// gone, so it is held much longer, but not for ever in case it is never
/// followed up.
pub const DELAYED_HOLD_MINUTES: u32 = 120;
/// [`DELAYED_HOLD_MINUTES`] once the train is cancelled. There is no train
/// left to wait for, only the news of it, and at a small station two hours
/// of cancelled rows would push the running trains off the board. Such a
/// call nearly always has a forecast too: the later of the two holds counts.
pub const CANCELLED_DELAYED_HOLD_MINUTES: u32 = 30;

/// What the board says of a call at minute `now` of its service date's
/// clock (both it and `shown_total` count from that date's midnight), or
/// `None` when it is no longer on the board: it has left (arrived), or is
/// past due and its hold is over. Darwin seeing it further on, or closing
/// the service, is as good as a report, whatever the forecast here says.
///
/// A train past due shows no time: it is `delayed` when Darwin had it late,
/// else `booked`, never `onTime`, and `overdue` where Darwin had given a
/// time.
///
/// A cancelled train goes at its booked minute, unless it was running late:
/// then it stays, as cancelled, until its forecast's hold is over. Where
/// its time was unknown it stays until that or
/// [`CANCELLED_DELAYED_HOLD_MINUTES`] past its booked time, whichever is
/// later: a forecast Darwin also has is then not to be trusted.
/// Darwin keeps the last forecast of a call it cancels, and closes a
/// cancelled service early, so that does not end its hold.
#[must_use]
pub fn on_board(
    call: Option<&BoardCall>,
    kind: BoardKind,
    shown_total: u32,
    now: u32,
) -> Option<LiveStatus> {
    let times = call.map(|call| call.times(kind));
    let status = live_status(times, shown_total);
    if times.is_some_and(|t| t.gone) {
        return None;
    }
    let cancelled = status.status == BoardStatus::Cancelled;
    let moved_on = call.is_some_and(|call| call.moved_on(kind));
    // What Darwin last said of the time, cancelled since or not.
    let last = live_status(
        times.map(|t| DarwinTimes {
            cancelled: false,
            ..t
        }),
        shown_total,
    );
    let unknown = times.is_some_and(|t| t.delayed_unknown);
    let late = unknown || last.delay_minutes.is_some_and(|minutes| minutes >= 1);
    // A forecast here can be out of date: the train further on, or closed,
    // is not still to come.
    let live = unknown || last.expected_total.is_some();
    let closed = live && call.is_some_and(|call| call.deactivated);
    if !cancelled && (moved_on || closed) {
        return None;
    }
    if status.expected_total.unwrap_or(shown_total) >= now {
        return Some(status);
    }
    if cancelled && (moved_on || !late) {
        return None;
    }
    let mut held_until = last
        .expected_total
        .map_or(shown_total + BOOKED_ONLY_HOLD_MINUTES, |due| {
            due + OVERDUE_HOLD_MINUTES
        });
    if unknown {
        let hold = if cancelled {
            CANCELLED_DELAYED_HOLD_MINUTES
        } else {
            DELAYED_HOLD_MINUTES
        };
        held_until = held_until.max(shown_total + hold);
    }
    (held_until >= now).then_some(LiveStatus {
        status: if cancelled {
            BoardStatus::Cancelled
        } else if late {
            BoardStatus::Delayed
        } else {
            BoardStatus::Booked
        },
        delay_minutes: None,
        expected_total: None,
        overdue: !cancelled && last.expected_total.is_some(),
    })
}

/// A Darwin time (`HH:MM`, or `HH:MM:SS`) as minutes of the day.
#[must_use]
pub fn darwin_minute(raw: &str) -> Option<u32> {
    let raw = raw.trim();
    let time = NaiveTime::parse_from_str(raw, "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(raw, "%H:%M"))
        .ok()?;
    Some(time.hour() * 60 + time.minute())
}

/// The LDBWS platform for each board row (keyed by position in `rows`) that
/// shares a headcode, shown time (`HH:MM`) and destination with exactly one
/// service on the station's board, where no other row of `rows` shares
/// them. LDBWS's `serviceID` is a board-relative token and its `rsid` is
/// not unique per day, and the schedule rows carry no rsid, so nothing
/// weaker is a safe join: a row without a headcode, or an ambiguous match
/// on either side, gets nothing and falls to the next rule.
#[must_use]
pub fn match_ldbws(board: &[StationDeparture], rows: &[LdbwsKey<'_>]) -> HashMap<usize, String> {
    let mut out = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(headcode) = row.headcode.filter(|h| !h.trim().is_empty()) else {
            continue;
        };
        let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
        let on_board: Vec<&StationDeparture> = board
            .iter()
            // A bus or ferry row is never a train (DS-638).
            .filter(|d| crate::data::board_mode::is_train(d))
            .filter(|d| {
                d.headcode.as_deref().is_some_and(|h| same(h, headcode))
                    && d.scheduled.trim() == row.shown
                    && same(&d.destination_crs, row.destination_crs)
            })
            .collect();
        let rivals = rows
            .iter()
            .filter(|other| {
                other.headcode.is_some_and(|h| same(h, headcode))
                    && other.shown == row.shown
                    && same(other.destination_crs, row.destination_crs)
            })
            .count();
        if let [only] = on_board.as_slice()
            && rivals == 1
            && !only.is_cancelled
            && let Some(platform) = clean(only.platform.as_deref())
        {
            out.insert(index, platform);
        }
    }
    out
}

/// What [`match_ldbws`] joins a schedule row on.
#[derive(Debug, Clone, Copy)]
pub struct LdbwsKey<'a> {
    pub headcode: Option<&'a str>,
    /// The shown (public) departure, `HH:MM`.
    pub shown: &'a str,
    pub destination_crs: &'a str,
}

/// One Push Port location at the station, as the board reads it.
#[derive(Debug, Clone, sqlx::FromRow)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per column of the row Darwin gave"
)]
pub struct BoardCall {
    pub uid: String,
    pub ssd: NaiveDate,
    pub cancel_reason: Option<String>,
    #[sqlx(flatten)]
    pub call: DarwinCall,
    pub departure_at: Option<String>,
    pub departure_delayed: bool,
    pub arrival_at: Option<String>,
    pub arrival_delayed: bool,
    pub is_suppressed: bool,
    /// Every later public call of the service is cancelled, and at least one
    /// is (a part-cancelled service that now ends at this call, or never
    /// leaves it: [`DARWIN_SQL`]). The train still reaches the call but
    /// does not depart it, so the departures board reads it as cancelled
    /// ([`BoardCall::cancelled_on`]); the arrivals board does not.
    pub terminates_here: bool,
    /// Darwin has an actual time for the service at a later location, so it
    /// has left this one whatever was reported here ([`DARWIN_SQL`]).
    pub seen_later: bool,
    /// Darwin has closed the service: it finished, or will not run.
    pub deactivated: bool,
}

impl BoardCall {
    /// Whether the call is cancelled as far as `kind`'s board is concerned.
    #[must_use]
    pub fn cancelled_on(&self, kind: BoardKind) -> bool {
        self.call.is_cancelled || (kind == BoardKind::Departures && self.terminates_here)
    }

    /// Whether Darwin's word elsewhere shows the event `kind`'s board waits
    /// for is over, with no actual time for it here.
    #[must_use]
    pub fn moved_on(&self, kind: BoardKind) -> bool {
        self.seen_later || (kind == BoardKind::Arrivals && self.departure_at.is_some())
    }

    /// Hidden from the public: the platform flags of `DarwinCall`, or the
    /// location itself.
    #[must_use]
    pub fn hidden(&self) -> bool {
        self.call.platform_hidden() || self.is_suppressed
    }

    #[must_use]
    pub fn platform_view(&self) -> DarwinPlatform<'_> {
        DarwinPlatform {
            platform: self.call.platform.as_deref(),
            confirmed: self.call.platform_confirmed,
            hidden: self.hidden(),
            cancelled: self.call.is_cancelled,
        }
    }

    /// [`Self::platform_view`] for `kind`'s board: a departure that will not
    /// run has no platform.
    #[must_use]
    pub fn platform_view_on(&self, kind: BoardKind) -> DarwinPlatform<'_> {
        DarwinPlatform {
            cancelled: self.cancelled_on(kind),
            ..self.platform_view()
        }
    }

    /// What Darwin says about the call's time on `kind`'s board: the
    /// departure, or the arrival.
    #[must_use]
    pub fn times(&self, kind: BoardKind) -> DarwinTimes {
        let (actual, forecast, delayed_unknown) = match kind {
            BoardKind::Departures => (
                self.departure_at.as_deref(),
                self.call.departure_et.as_deref(),
                self.departure_delayed,
            ),
            BoardKind::Arrivals => (
                self.arrival_at.as_deref(),
                self.call.arrival_et.as_deref(),
                self.arrival_delayed,
            ),
        };
        let actual = actual.and_then(darwin_minute);
        DarwinTimes {
            cancelled: self.cancelled_on(kind),
            expected_minute: actual.or_else(|| forecast.and_then(darwin_minute)),
            gone: actual.is_some(),
            delayed_unknown,
        }
    }
}

/// One CIF calling point at the station, with its booked platform.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BookedCall {
    pub uid: String,
    pub service_date: NaiveDate,
    pub booked_departure: Option<NaiveTime>,
    pub booked_arrival: Option<NaiveTime>,
    pub platform: Option<String>,
}

/// The call of `calls` that is the visit with the working departure
/// `working` (to the minute); failing that, the only call there is.
pub fn pick_visit<T>(
    calls: &[T],
    working: NaiveTime,
    minute_of: impl Fn(&T) -> Option<u32>,
) -> Option<&T> {
    let wanted = working.hour() * 60 + working.minute();
    calls
        .iter()
        .find(|call| minute_of(call) == Some(wanted))
        .or(match calls {
            [only] => Some(only),
            _ => None,
        })
}

/// Whether a CRS is a station the board may answer for when the day has no
/// timetable rows for it: a `stations` row (primary key) or a `tiploc_crs`
/// row (`tiploc_crs_crs_idx`). Platform pseudo-CRS and typos have neither.
pub const KNOWN_STATION_SQL: &str = "SELECT EXISTS (SELECT 1 FROM stations WHERE crs = $1::bpchar) \
     OR EXISTS (SELECT 1 FROM tiploc_crs WHERE UPPER(crs) = $1::text)";

/// Whether `crs` is a known station ([`KNOWN_STATION_SQL`]).
pub async fn station_is_known(pool: &PgPool, crs: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(KNOWN_STATION_SQL)
        .bind(crs.trim().to_ascii_uppercase())
        .fetch_one(pool)
        .await?)
}

/// The TIPLOCs of `crs` (`tiploc_crs_crs_idx`).
pub const TIPLOCS_SQL: &str = "SELECT tiploc FROM tiploc_crs WHERE UPPER(crs) = ANY($1)";

/// A Darwin working time (`HH:MM` or `HH:MM:SS` text) as seconds into the
/// day, NULL where it is blank or malformed.
macro_rules! seconds_of_day {
    ($time:literal) => {
        concat!(
            "(CASE WHEN ",
            $time,
            " ~ '^[0-9]{2}:[0-9]{2}(:[0-9]{2})?$' THEN \
                split_part(",
            $time,
            ", ':', 1)::int * 3600 + split_part(",
            $time,
            ", ':', 2)::int * 60 \
                + COALESCE(NULLIF(split_part(",
            $time,
            ", ':', 3), '')::int, 0) END)"
        )
    };
}

/// The Push Port locations at the station's TIPLOCs for each
/// `(uid, ssd)`: the live service Darwin heard of last and only the
/// locations of its newest schedule, exactly the filter of
/// `ds_store::darwin::calls_for_trains` (whose reasoning applies), but
/// narrowed to the station so a board reads a handful of rows, not every
/// stop of every train. `darwin_services_uid_ssd`, then `darwin_calls`'
/// primary key on `rid`. Only the late trains are looked for by station
/// ([`LATE_DEPARTURES_SQL`]).
///
/// `terminates_here`: Darwin cancels a part-cancelled service call by call
/// and leaves the last call it still runs to uncancelled, so the train
/// reaches that call (and any call before it) but leaves it for nowhere. It
/// is true where the service has a later public call and every later public
/// call is cancelled. Darwin gives no sequence, so "later" is by working time:
/// a call within 12 hours after this one's departure (its pass or arrival
/// where it has none), around midnight. The window is modulo a day, so a
/// call more than 12 hours ahead reads as earlier (which can hide a
/// cancellation) and, on a service longer than 12 hours, a call more than 12
/// hours before this one reads as later (which could misread an early call
/// as a later one). The only call without a later public call is the
/// destination, so this cannot reach a departures row of a real service.
///
/// `seen_later`: any later location of the same run, a passing point
/// included, has an actual time. "Later" is the same, and also further from
/// the run's origin (the location with only a departure), so the start of a
/// service longer than 12 hours is not taken for a later call.
pub const DARWIN_SQL: &str = concat!(
    "\
WITH k AS (SELECT DISTINCT * FROM UNNEST($1::text[], $2::date[]) AS k(uid, ssd)), \
s AS ( \
    SELECT DISTINCT ON (d.uid, d.ssd) d.rid, d.uid, d.ssd, d.cancel_reason, d.deactivated \
    FROM k JOIN darwin_services d ON d.uid = k.uid AND d.ssd = k.ssd \
    WHERE NOT d.is_deleted \
    ORDER BY d.uid, d.ssd, d.message_ts DESC \
) \
SELECT s.uid, s.ssd, s.cancel_reason, c.tiploc, c.wta, c.wtd, c.wtp, c.planned_platform, \
       c.is_cancelled, c.platform, c.platform_confirmed, c.platform_suppressed, \
       c.platform_cis_suppressed, c.platform_basis, c.arrival_et, c.departure_et, \
       c.updated_at, c.departure_at, c.departure_delayed, c.arrival_at, c.arrival_delayed, \
       c.is_suppressed, COALESCE(e.terminates_here, FALSE) AS terminates_here, \
       COALESCE(e.seen_later, FALSE) AS seen_later, s.deactivated \
FROM s \
JOIN darwin_calls c ON c.rid = s.rid AND c.tiploc = ANY($3::text[]) \
CROSS JOIN LATERAL ( \
    SELECT max(x.schedule_ts) AS newest, \
           (array_agg(x.wtd ORDER BY GREATEST(x.schedule_ts, x.ts_ts) DESC NULLS LAST) \
               FILTER (WHERE x.wta = '' AND x.wtp = '' AND x.wtd <> ''))[1] AS origin \
    FROM darwin_calls x WHERE x.rid = s.rid \
) n \
CROSS JOIN LATERAL ( \
    SELECT COALESCE(bool_or(l.is_cancelled) FILTER (WHERE p.is_public), FALSE) \
           AND NOT COALESCE(bool_or(NOT l.is_cancelled) FILTER (WHERE p.is_public), FALSE) \
               AS terminates_here, \
           bool_or(COALESCE(l.arrival_at, l.departure_at, l.pass_at) IS NOT NULL \
                   AND (n.origin IS NULL OR (",
    seconds_of_day!("COALESCE(NULLIF(l.wta, ''), NULLIF(l.wtp, ''), NULLIF(l.wtd, ''))"),
    " - ",
    seconds_of_day!("n.origin"),
    " + 86400) % 86400 > (",
    seconds_of_day!("COALESCE(NULLIF(c.wtd, ''), NULLIF(c.wtp, ''), NULLIF(c.wta, ''))"),
    " - ",
    seconds_of_day!("n.origin"),
    " + 86400) % 86400)) AS seen_later \
    FROM darwin_calls l \
    CROSS JOIN LATERAL (SELECT l.pta IS NOT NULL OR l.ptd IS NOT NULL AS is_public) p \
    WHERE l.rid = s.rid \
      AND (n.newest IS NULL OR GREATEST(l.schedule_ts, l.ts_ts) >= n.newest) \
      AND ((",
    seconds_of_day!("COALESCE(NULLIF(l.wta, ''), NULLIF(l.wtp, ''), NULLIF(l.wtd, ''))"),
    " - ",
    seconds_of_day!("COALESCE(NULLIF(c.wtd, ''), NULLIF(c.wtp, ''), NULLIF(c.wta, ''))"),
    ") % 86400 + 86400) % 86400 BETWEEN 1 AND 43200 \
) e \
WHERE n.newest IS NULL OR GREATEST(c.schedule_ts, c.ts_ts) >= n.newest"
);

/// The trains with a public call at the station's TIPLOCs (`$1`) that has no
/// actual departure and a forecast, or "delayed, time unknown", by the
/// call's public time, cancelled ones too: `$2` to `$4` are the service
/// dates and, on each one's clock, the `HH:MM` from and (exclusive) to.
///
/// `darwin_calls_tiploc_ssd_ptd`, a partial index: `ptd IS NOT NULL` is for
/// the planner. The live columns are in no index (that would make every
/// status update rewrite it), so they are filtered on the rows.
pub const LATE_DEPARTURES_SQL: &str = "\
SELECT DISTINCT d.uid, d.ssd, c.departure_et AS due, c.departure_delayed AS delayed \
FROM UNNEST($2::date[], $3::text[], $4::text[]) AS b(ssd, from_time, to_time) \
JOIN darwin_calls c ON c.ssd = b.ssd AND c.ptd >= b.from_time AND c.ptd < b.to_time \
JOIN darwin_services d ON d.rid = c.rid \
WHERE c.tiploc = ANY($1::text[]) AND c.ptd IS NOT NULL \
  AND c.departure_at IS NULL AND (c.departure_et IS NOT NULL OR c.departure_delayed) \
  AND NOT d.is_deleted";

/// [`LATE_DEPARTURES_SQL`] for arrivals. A call the train leaves again is
/// found by its departure, the one indexed; one it does not leave (it ends
/// here, or only sets down) by its arrival, over
/// `darwin_calls_tiploc_ssd_pta_terminating` (`pta IS NOT NULL AND ptd IS NULL`).
pub const LATE_ARRIVALS_SQL: &str = "\
WITH b AS (SELECT * FROM UNNEST($2::date[], $3::text[], $4::text[]) AS b(ssd, from_time, to_time)), \
c AS ( \
    SELECT c.rid, c.arrival_et, c.arrival_delayed \
    FROM b JOIN darwin_calls c ON c.ssd = b.ssd AND c.ptd >= b.from_time AND c.ptd < b.to_time \
    WHERE c.tiploc = ANY($1::text[]) AND c.ptd IS NOT NULL AND c.pta IS NOT NULL \
      AND c.arrival_at IS NULL \
    UNION ALL \
    SELECT c.rid, c.arrival_et, c.arrival_delayed \
    FROM b JOIN darwin_calls c ON c.ssd = b.ssd AND c.pta >= b.from_time AND c.pta < b.to_time \
    WHERE c.tiploc = ANY($1::text[]) AND c.pta IS NOT NULL AND c.ptd IS NULL \
      AND c.arrival_at IS NULL \
) \
SELECT DISTINCT d.uid, d.ssd, c.arrival_et AS due, c.arrival_delayed AS delayed \
FROM c JOIN darwin_services d ON d.rid = c.rid \
WHERE (c.arrival_et IS NOT NULL OR c.arrival_delayed) AND NOT d.is_deleted";

/// Part of a service date's clock, in minutes: from, and up to but not
/// including, at most 1440.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Band {
    pub service_date: NaiveDate,
    pub from: u32,
    pub to: u32,
}

/// The trains booked at the station in `bands` that Darwin may still expect
/// at minute `now` of the day ([`LATE_DEPARTURES_SQL`],
/// [`LATE_ARRIVALS_SQL`]): late by an unknown time, or expected no more than
/// [`OVERDUE_HOLD_MINUTES`] ago. A first cut: [`on_board`] has the last word.
pub async fn late_trains(
    pool: &PgPool,
    kind: BoardKind,
    tiplocs: &[String],
    bands: &[Band],
    now: u32,
) -> Result<HashSet<(String, NaiveDate)>> {
    if tiplocs.is_empty() || bands.is_empty() {
        return Ok(HashSet::new());
    }
    let text = |minute: u32| format!("{:02}:{:02}", minute / 60, minute % 60);
    let dates: Vec<NaiveDate> = bands.iter().map(|b| b.service_date).collect();
    let from: Vec<String> = bands.iter().map(|b| text(b.from)).collect();
    let to: Vec<String> = bands.iter().map(|b| text(b.to)).collect();
    let rows: Vec<(String, NaiveDate, Option<String>, bool)> = sqlx::query_as(match kind {
        BoardKind::Departures => LATE_DEPARTURES_SQL,
        BoardKind::Arrivals => LATE_ARRIVALS_SQL,
    })
    .bind(tiplocs)
    .bind(&dates)
    .bind(&from)
    .bind(&to)
    .fetch_all(pool)
    .await?;
    // Minutes since the forecast, the short way round midnight.
    let recent = |due: u32| (now + 1440 + 720 - due) % 1440 <= 720 + OVERDUE_HOLD_MINUTES;
    Ok(rows
        .into_iter()
        .filter(|(_, _, due, delayed)| {
            *delayed || due.as_deref().and_then(darwin_minute).is_some_and(recent)
        })
        .map(|(uid, date, _, _)| (uid, date))
        .collect())
}

/// The booked calls at the station's TIPLOCs for each `(uid, service_date)`
/// (`schedule_calling_points_full`'s primary key).
pub const BOOKED_SQL: &str = "\
SELECT p.uid, p.service_date, p.booked_departure, p.booked_arrival, p.platform \
FROM UNNEST($1::text[], $2::date[]) AS k(uid, service_date) \
JOIN schedule_calling_points_full p ON p.service_date = k.service_date AND p.uid = k.uid \
WHERE p.tiploc = ANY($3::text[])";

/// The TIPLOCs of every CRS in `members` (a station's own CRS, or a
/// group's members, `station_crs_groups`), with the TIPLOCs Darwin reports
/// its calls at where they differ ([`station_tiploc_aliases`]), each once.
pub async fn tiplocs_for_crs(pool: &PgPool, members: &[String]) -> Result<Vec<String>> {
    let codes: Vec<String> = members
        .iter()
        .map(|crs| crs.trim().to_ascii_uppercase())
        .collect();
    let mut tiplocs: Vec<String> = sqlx::query_scalar(TIPLOCS_SQL)
        .bind(&codes)
        .fetch_all(pool)
        .await?;
    for crs in &codes {
        tiplocs = station_tiploc_aliases::with_darwin_aliases(crs, tiplocs);
    }
    Ok(tiplocs)
}

/// [`DARWIN_SQL`], by train.
pub async fn darwin_calls_at(
    pool: &PgPool,
    trains: &[(String, NaiveDate)],
    tiplocs: &[String],
) -> Result<HashMap<(String, NaiveDate), Vec<BoardCall>>> {
    if trains.is_empty() || tiplocs.is_empty() {
        return Ok(HashMap::new());
    }
    let uids: Vec<&str> = trains.iter().map(|(uid, _)| uid.as_str()).collect();
    let dates: Vec<NaiveDate> = trains.iter().map(|(_, date)| *date).collect();
    let rows: Vec<BoardCall> = sqlx::query_as(DARWIN_SQL)
        .bind(&uids)
        .bind(&dates)
        .bind(tiplocs)
        .fetch_all(pool)
        .await?;
    let mut out: HashMap<(String, NaiveDate), Vec<BoardCall>> = HashMap::new();
    for row in rows {
        out.entry((row.uid.clone(), row.ssd)).or_default().push(row);
    }
    Ok(out)
}

/// [`BOOKED_SQL`], by train.
pub async fn booked_calls_at(
    pool: &PgPool,
    trains: &[(String, NaiveDate)],
    tiplocs: &[String],
) -> Result<HashMap<(String, NaiveDate), Vec<BookedCall>>> {
    if trains.is_empty() || tiplocs.is_empty() {
        return Ok(HashMap::new());
    }
    let uids: Vec<&str> = trains.iter().map(|(uid, _)| uid.as_str()).collect();
    let dates: Vec<NaiveDate> = trains.iter().map(|(_, date)| *date).collect();
    let rows: Vec<BookedCall> = sqlx::query_as(BOOKED_SQL)
        .bind(&uids)
        .bind(&dates)
        .bind(tiplocs)
        .fetch_all(pool)
        .await?;
    let mut out: HashMap<(String, NaiveDate), Vec<BookedCall>> = HashMap::new();
    for row in rows {
        out.entry((row.uid.clone(), row.service_date))
            .or_default()
            .push(row);
    }
    Ok(out)
}

/// The working that forms each train, where it turns round at the station
/// (`schedule_turnarounds`' primary key; `origin_tiploc` is the station).
pub const TURNAROUND_SQL: &str = "\
SELECT t.uid, t.service_date, t.prev_uid, t.prev_service_date, t.origin_tiploc \
FROM UNNEST($1::text[], $2::date[]) AS k(uid, service_date) \
JOIN schedule_turnarounds t ON t.service_date = k.service_date AND t.uid = k.uid \
WHERE t.origin_tiploc = ANY($3::text[])";

/// One train's inbound working, as `schedule_turnarounds` records it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Turnaround {
    pub uid: String,
    pub service_date: NaiveDate,
    pub prev_uid: String,
    pub prev_service_date: NaiveDate,
    pub origin_tiploc: String,
}

/// What Darwin says about the inbound working's arrival here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundArrival {
    /// A public platform: a source.
    Platform(String),
    /// Darwin hides it (or the location): never a source, and no other
    /// source is consulted for this working.
    Hidden,
    /// The arrival is cancelled: the unit is not coming.
    Cancelled,
    /// Darwin has no platform for it (or no single arrival call).
    Unknown,
}

/// The inbound working's arrival call at `origin_tiploc` among its calls at
/// the station: the one call there with a working arrival time. Two or none
/// is [`InboundArrival::Unknown`]: nothing safe to say.
#[must_use]
pub fn inbound_arrival(calls: &[BoardCall], origin_tiploc: &str) -> InboundArrival {
    let mut arrivals = calls.iter().filter(|c| {
        station_tiploc_aliases::same_calls(&c.call.tiploc, origin_tiploc)
            && !c.call.wta.trim().is_empty()
    });
    let (Some(call), None) = (arrivals.next(), arrivals.next()) else {
        return InboundArrival::Unknown;
    };
    if call.call.is_cancelled {
        return InboundArrival::Cancelled;
    }
    if call.hidden() {
        return InboundArrival::Hidden;
    }
    clean(call.call.platform.as_deref()).map_or(InboundArrival::Unknown, InboundArrival::Platform)
}

/// The platform of a TRUST arrival of the inbound working at `crs`, for a
/// working Darwin has no platform for: it arrived within the window of the
/// booked turnaround (as `platform_confirmation` allows) and has not been
/// reported anywhere since.
#[must_use]
pub fn trust_inbound_platform(
    groups: &StationGroups,
    arrival: &PreviousWorkingArrival,
    crs: &str,
) -> Option<String> {
    let earliest = arrival.departs_at
        - chrono::Duration::minutes(i64::from(arrival.booked_turnaround_minutes))
        - EARLY_ARRIVAL_SLACK;
    let latest = arrival.departs_at + LATE_ARRIVAL_LIMIT;
    let same_station = crs_groups::same_station(groups, &arrival.arrival_crs, crs);
    let not_moved = arrival
        .latest_report_at
        .is_none_or(|at| at <= arrival.arrived_at);
    (same_station && not_moved && arrival.arrived_at >= earliest && arrival.arrived_at <= latest)
        .then(|| clean(Some(&arrival.arrival_platform)))
        .flatten()
}

/// For each train that turns round at the station, the platform its inbound
/// working arrives at, never from a hidden arrival: Darwin's arrival
/// platform, else (only when Darwin has none for it) TRUST's report that
/// the unit arrived here. Three batched reads, none per row: the turnaround
/// keys, the inbound workings' Darwin calls ([`DARWIN_SQL`], by the
/// inbound uid and date) and, for those with no Darwin platform, the TRUST
/// arrival (`platform_confirmation::previous_working_arrivals`). Each runs
/// only when there is something to ask.
pub async fn inbound_platforms(
    pool: &PgPool,
    groups: &StationGroups,
    crs: &str,
    trains: &[(String, NaiveDate)],
    tiplocs: &[String],
    mode: DarwinTurnaround,
) -> Result<HashMap<(String, NaiveDate), String>> {
    if trains.is_empty() || tiplocs.is_empty() {
        return Ok(HashMap::new());
    }
    let uids: Vec<&str> = trains.iter().map(|(uid, _)| uid.as_str()).collect();
    let dates: Vec<NaiveDate> = trains.iter().map(|(_, date)| *date).collect();
    let timetable: Vec<Turnaround> = sqlx::query_as(TURNAROUND_SQL)
        .bind(&uids)
        .bind(&dates)
        .bind(tiplocs)
        .fetch_all(pool)
        .await?;
    if mode == DarwinTurnaround::Off {
        return platforms_for(pool, groups, crs, &timetable, tiplocs).await;
    }
    let live: Vec<Turnaround> = sqlx::query_as(DARWIN_TURNAROUND_SQL)
        .bind(&uids)
        .bind(&dates)
        .bind(tiplocs)
        .fetch_all(pool)
        .await?;
    let merged = merge_turnarounds(&timetable, live);
    if mode == DarwinTurnaround::On {
        return platforms_for(pool, groups, crs, &merged, tiplocs).await;
    }
    // Shadow: serve the timetable's, count how the live links differ.
    let served = platforms_for(pool, groups, crs, &timetable, tiplocs).await?;
    let shadow = platforms_for(pool, groups, crs, &merged, tiplocs).await?;
    let outcomes = shadow_outcomes(&served, &shadow);
    outcomes.record();
    if outcomes.differ > 0 || outcomes.gained > 0 || outcomes.lost > 0 {
        tracing::info!(
            station = crs,
            agree = outcomes.agree,
            differ = outcomes.differ,
            gained = outcomes.gained,
            lost = outcomes.lost,
            "station board: the Darwin turnaround would change the inbound platforms"
        );
    }
    Ok(served)
}

/// The inbound platforms of `turnarounds` ([`inbound_platforms`]'s two
/// reads after the links): Darwin's arrival platform, else TRUST's.
async fn platforms_for(
    pool: &PgPool,
    groups: &StationGroups,
    crs: &str,
    turnarounds: &[Turnaround],
    tiplocs: &[String],
) -> Result<HashMap<(String, NaiveDate), String>> {
    if turnarounds.is_empty() {
        return Ok(HashMap::new());
    }
    let mut previous: Vec<(String, NaiveDate)> = turnarounds
        .iter()
        .map(|t| (t.prev_uid.clone(), t.prev_service_date))
        .collect();
    previous.sort_unstable();
    previous.dedup();
    let darwin = darwin_calls_at(pool, &previous, tiplocs).await?;
    let mut out = HashMap::new();
    let mut ask_trust: Vec<(String, NaiveDate)> = Vec::new();
    for t in turnarounds {
        let calls = darwin
            .get(&(t.prev_uid.clone(), t.prev_service_date))
            .map_or(&[][..], Vec::as_slice);
        match inbound_arrival(calls, &t.origin_tiploc) {
            InboundArrival::Platform(platform) => {
                out.insert((t.uid.clone(), t.service_date), platform);
            }
            InboundArrival::Hidden | InboundArrival::Cancelled => {}
            InboundArrival::Unknown => ask_trust.push((t.uid.clone(), t.service_date)),
        }
    }
    if !ask_trust.is_empty() {
        for (key, arrival) in previous_working_arrivals(pool, &ask_trust).await? {
            if let Some(platform) = trust_inbound_platform(groups, &arrival, crs) {
                out.insert(key, platform);
            }
        }
    }
    Ok(out)
}

/// A live Darwin NP (next working) link for each train that has one at the
/// station: the same link `darwin_previous_workings` (ds-core) holds, read
/// by the train's own key so it is an index lookup, not a scan of the view.
/// A train with several live links takes the newest message's.
pub const DARWIN_TURNAROUND_SQL: &str = "\
SELECT DISTINCT ON (nxt.uid, nxt.ssd) \
       nxt.uid, nxt.ssd AS service_date, prv.uid AS prev_uid, \
       prv.ssd AS prev_service_date, a.tiploc AS origin_tiploc \
FROM UNNEST($1::text[], $2::date[]) AS k(uid, ssd) \
JOIN darwin_services nxt ON nxt.uid = k.uid AND nxt.ssd = k.ssd AND NOT nxt.is_deleted \
JOIN darwin_associations a ON a.assoc_rid = nxt.rid \
     AND a.category = 'NP' AND NOT a.is_cancelled AND NOT a.is_deleted \
     AND a.main_wta IS NOT NULL AND a.assoc_wtd IS NOT NULL \
     AND a.tiploc = ANY($3::text[]) \
JOIN darwin_services prv ON prv.rid = a.main_rid \
ORDER BY nxt.uid, nxt.ssd, a.message_ts DESC";

/// The links to read the inbound platforms from: each live Darwin link
/// replaces the timetable's for its train, and trains with no live link keep
/// the timetable's. A Darwin NP link is the railway's own current word on
/// which unit forms the service, so it wins over the inference.
#[must_use]
pub fn merge_turnarounds(timetable: &[Turnaround], live: Vec<Turnaround>) -> Vec<Turnaround> {
    let replaced: HashSet<(&str, NaiveDate)> = live
        .iter()
        .map(|t| (t.uid.as_str(), t.service_date))
        .collect();
    let mut out: Vec<Turnaround> = timetable
        .iter()
        .filter(|t| !replaced.contains(&(t.uid.as_str(), t.service_date)))
        .cloned()
        .collect();
    out.extend(live);
    out
}

/// How the shadow's inbound platforms compare with the served ones, by train.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShadowOutcomes {
    /// Both name the same platform.
    pub agree: u64,
    /// Both name a platform, and they differ.
    pub differ: u64,
    /// Only the shadow names one (a prediction that would appear).
    pub gained: u64,
    /// Only the served one names one (a prediction that would go).
    pub lost: u64,
}

/// Counts how `shadow` differs from `served`.
#[must_use]
fn shadow_outcomes(
    served: &HashMap<(String, NaiveDate), String>,
    shadow: &HashMap<(String, NaiveDate), String>,
) -> ShadowOutcomes {
    let mut out = ShadowOutcomes::default();
    for (key, platform) in served {
        match shadow.get(key) {
            Some(other) if other.eq_ignore_ascii_case(platform) => out.agree += 1,
            Some(_) => out.differ += 1,
            None => out.lost += 1,
        }
    }
    out.gained = shadow.keys().filter(|k| !served.contains_key(*k)).count() as u64;
    out
}

/// The shadow's counter, by `outcome` (`agree`, `differ`, `gained`, `lost`).
pub const SHADOW_METRIC: &str = "station_board_darwin_turnaround_shadow_total";

impl ShadowOutcomes {
    /// Adds this board's counts to [`SHADOW_METRIC`].
    pub fn record(&self) {
        for (outcome, n) in [
            ("agree", self.agree),
            ("differ", self.differ),
            ("gained", self.gained),
            ("lost", self.lost),
        ] {
            if n > 0 {
                metrics::counter!(ds_runtime::metrics::metric_name(SHADOW_METRIC), "outcome" => outcome)
                    .increment(n);
            }
        }
    }
}

/// The calling pattern of each train, in stopping order, for the loop
/// services' `via` ([`loop_via`]): `schedule_calling_points_full`'s primary
/// key, with each point's CRS from `tiploc_crs`' primary key. Read only for
/// the loop rows on the board.
pub const LOOP_CALLS_SQL: &str = "\
SELECT p.uid, p.service_date, p.seq, p.kind, t.crs, p.booked_arrival, p.booked_departure, \
       p.public_arrival, p.public_departure, p.day_offset, p.can_board, p.can_alight \
FROM UNNEST($1::text[], $2::date[]) AS k(uid, service_date) \
JOIN schedule_calling_points_full p ON p.service_date = k.service_date AND p.uid = k.uid \
LEFT JOIN tiploc_crs t ON t.tiploc = p.tiploc \
ORDER BY p.uid, p.service_date, p.seq";

/// One calling point of a train, as [`loop_via`] reads it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LoopCall {
    pub uid: String,
    pub service_date: NaiveDate,
    pub seq: i16,
    pub kind: String,
    pub crs: Option<String>,
    pub booked_arrival: Option<NaiveTime>,
    pub booked_departure: Option<NaiveTime>,
    pub public_arrival: Option<NaiveTime>,
    pub public_departure: Option<NaiveTime>,
    pub day_offset: i16,
    pub can_board: Option<bool>,
    pub can_alight: Option<bool>,
}

impl LoopCall {
    /// Minutes from the service date's midnight to the call's departure,
    /// else its arrival (the booked time; a stop's own day offset).
    fn minute(&self, arrival_first: bool) -> Option<i32> {
        let pick = |public: Option<NaiveTime>, booked: Option<NaiveTime>| public.or(booked);
        let departure = pick(self.public_departure, self.booked_departure);
        let arrival = pick(self.public_arrival, self.booked_arrival);
        let time = if arrival_first {
            arrival.or(departure)
        } else {
            departure.or(arrival)
        }?;
        let minutes = i32::try_from(time.hour() * 60 + time.minute()).ok()?;
        Some(i32::from(self.day_offset) * 1440 + minutes)
    }

    /// A passenger can board or alight here. A row published before the
    /// flags existed (both `NULL`) counts as a stop when it has a time.
    fn is_public_stop(&self) -> bool {
        match (self.can_board, self.can_alight) {
            (None, None) => self.minute(false).is_some(),
            (board, alight) => board.unwrap_or(false) || alight.unwrap_or(false),
        }
    }
}

/// The `via` CRS of a loop (circular) working: the public stop nearest the
/// middle of its journey by booked time, the apex of the loop ("via
/// Hounslow" for a Waterloo to Waterloo working round the Hounslow loop).
///
/// `calls` are one train's calling points in stopping order. Only public
/// stops between the origin and the end count, never one at `exclude` (the
/// loop's own station, whose name the row already shows) and never one with
/// no CRS. A tie goes to the earlier stop. `None` when the train has no
/// such stop or no usable times.
#[must_use]
pub fn loop_via(calls: &[LoopCall], exclude: &str) -> Option<String> {
    let start = calls.first()?.minute(false)?;
    let end = calls.last()?.minute(true)?;
    if end <= start {
        return None;
    }
    let middle_twice = start + end;
    calls
        .iter()
        .skip(1)
        .take(calls.len().saturating_sub(2))
        .filter(|call| call.kind == "intermediate" && call.is_public_stop())
        .filter_map(|call| {
            let crs = call.crs.as_deref().filter(|crs| {
                crate::data::queries::is_bookable_crs(crs) && !crs.eq_ignore_ascii_case(exclude)
            })?;
            let minute = call.minute(false)?;
            Some(((2 * minute - middle_twice).abs(), call.seq, crs))
        })
        .min_by_key(|(distance, seq, _)| (*distance, *seq))
        .map(|(_, _, crs)| crs.to_ascii_uppercase())
}

/// The `via` CRS of each loop train, one batched read ([`LOOP_CALLS_SQL`]) over
/// at most the board's rows. `exclude` is each train's own end station.
pub async fn loop_vias(
    pool: &PgPool,
    trains: &[(String, NaiveDate, String)],
) -> Result<HashMap<(String, NaiveDate), String>> {
    if trains.is_empty() {
        return Ok(HashMap::new());
    }
    let uids: Vec<&str> = trains.iter().map(|(uid, _, _)| uid.as_str()).collect();
    let dates: Vec<NaiveDate> = trains.iter().map(|(_, date, _)| *date).collect();
    let rows: Vec<LoopCall> = sqlx::query_as(LOOP_CALLS_SQL)
        .bind(&uids)
        .bind(&dates)
        .fetch_all(pool)
        .await?;
    let mut by_train: HashMap<(String, NaiveDate), Vec<LoopCall>> = HashMap::new();
    for row in rows {
        by_train
            .entry((row.uid.clone(), row.service_date))
            .or_default()
            .push(row);
    }
    let mut out = HashMap::new();
    for (uid, date, exclude) in trains {
        let key = (uid.clone(), *date);
        if let Some(via) = by_train.get(&key).and_then(|c| loop_via(c, exclude)) {
            out.insert(key, via);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn darwin(platform: Option<&str>, confirmed: bool, hidden: bool) -> DarwinPlatform<'_> {
        DarwinPlatform {
            platform,
            confirmed,
            hidden,
            cancelled: false,
        }
    }

    fn stop(seq: i16, kind: &str, crs: &str, at: &str, public: bool) -> LoopCall {
        let time = NaiveTime::parse_from_str(at, "%H:%M").unwrap();
        LoopCall {
            uid: "L00001".into(),
            service_date: NaiveDate::from_ymd_opt(2026, 11, 28).unwrap(),
            seq,
            kind: kind.into(),
            crs: (!crs.is_empty()).then(|| crs.to_string()),
            booked_arrival: Some(time),
            booked_departure: Some(time),
            public_arrival: None,
            public_departure: None,
            day_offset: 0,
            can_board: Some(public),
            can_alight: Some(public),
        }
    }

    #[test]
    fn a_loops_via_is_the_public_stop_nearest_the_middle_of_its_journey() {
        let calls = [
            stop(0, "origin", "WAT", "10:00", true),
            stop(1, "intermediate", "CLJ", "10:10", true),
            stop(2, "intermediate", "RIC", "10:25", true),
            stop(3, "intermediate", "HOU", "10:35", true),
            stop(4, "intermediate", "TWI", "10:50", true),
            stop(5, "terminate", "WAT", "11:10", true),
        ];
        // Middle 10:35.
        assert_eq!(loop_via(&calls, "WAT").as_deref(), Some("HOU"));
    }

    #[test]
    fn a_via_is_never_a_pass_the_loops_own_station_or_an_unknown_stop() {
        let calls = [
            stop(0, "origin", "WAT", "10:00", true),
            stop(1, "intermediate", "AAA", "10:20", true),
            stop(2, "intermediate", "PAS", "10:30", false),
            stop(3, "intermediate", "WAT", "10:30", true),
            stop(4, "intermediate", "", "10:30", true),
            stop(5, "terminate", "WAT", "11:00", true),
        ];
        assert_eq!(loop_via(&calls, "WAT").as_deref(), Some("AAA"));
    }

    #[test]
    fn a_tie_goes_to_the_earlier_stop_and_no_stop_is_no_via() {
        let tie = [
            stop(0, "origin", "WAT", "10:00", true),
            stop(1, "intermediate", "AAA", "10:10", true),
            stop(2, "intermediate", "BBB", "10:20", true),
            stop(3, "terminate", "WAT", "10:30", true),
        ];
        assert_eq!(loop_via(&tie, "WAT").as_deref(), Some("AAA"));
        let none = [
            stop(0, "origin", "WAT", "10:00", true),
            stop(1, "terminate", "WAT", "10:30", true),
        ];
        assert_eq!(loop_via(&none, "WAT"), None);
        assert_eq!(loop_via(&[], "WAT"), None);
        // No time passes between the ends: nothing to take a middle of.
        let flat = [
            stop(0, "origin", "WAT", "10:00", true),
            stop(1, "intermediate", "AAA", "10:00", true),
            stop(2, "terminate", "WAT", "10:00", true),
        ];
        assert_eq!(loop_via(&flat, "WAT"), None);
    }

    #[test]
    fn a_row_with_no_flags_is_a_stop_when_it_has_a_time() {
        let mut old = stop(1, "intermediate", "AAA", "10:10", true);
        old.can_board = None;
        old.can_alight = None;
        assert!(old.is_public_stop());
        old.booked_arrival = None;
        old.booked_departure = None;
        assert!(!old.is_public_stop());
    }

    use BoardPlatformBasis::{Booked as ByBooking, Inbound};
    use BoardPlatformStatus as St;

    fn resolved(
        platform: Option<&str>,
        status: St,
        basis: Option<BoardPlatformBasis>,
    ) -> ResolvedPlatform {
        ResolvedPlatform {
            platform: platform.map(str::to_string),
            status,
            basis,
        }
    }

    #[test]
    fn a_confirmed_darwin_platform_is_confirmed() {
        assert_eq!(
            resolve_platform(
                Some(darwin(Some("4"), true, false)),
                Some("9"),
                Some("8"),
                Some("1"),
                false
            ),
            resolved(Some("4"), St::Confirmed, None)
        );
    }

    #[test]
    fn an_unconfirmed_darwin_platform_is_expected_and_beats_every_prediction() {
        assert_eq!(
            resolve_platform(
                Some(darwin(Some("4"), false, false)),
                Some("9"),
                Some("8"),
                Some("1"),
                true
            ),
            resolved(Some("4"), St::Expected, None)
        );
    }

    #[test]
    fn a_hidden_darwin_platform_is_never_shown_and_never_beats_a_prediction() {
        // Darwin hides "7": the answer is the independent prediction, or
        // nothing, and never "7" (nor the station's own board "9").
        let hidden = || Some(darwin(Some("7"), true, true));
        assert_eq!(
            resolve_platform(hidden(), Some("9"), Some("8"), Some("1"), false),
            resolved(Some("8"), St::Likely, Some(Inbound))
        );
        assert_eq!(
            resolve_platform(hidden(), Some("9"), None, Some("1"), false),
            resolved(Some("1"), St::Likely, Some(ByBooking))
        );
        for booked_is_prediction in [false, true] {
            assert_eq!(
                resolve_platform(hidden(), Some("9"), None, None, booked_is_prediction),
                resolved(None, St::ToBeAnnounced, None)
            );
        }
        assert_eq!(
            resolve_platform(Some(darwin(None, false, true)), None, None, None, false),
            resolved(None, St::ToBeAnnounced, None)
        );
    }

    #[test]
    fn a_darwin_call_with_no_platform_falls_to_the_board_then_the_inbound_then_the_timetable() {
        assert_eq!(
            resolve_platform(
                Some(darwin(None, false, false)),
                Some(" 9 "),
                Some("8"),
                Some("1"),
                false
            ),
            resolved(Some("9"), St::Expected, None)
        );
        assert_eq!(
            resolve_platform(
                Some(darwin(Some(" "), false, false)),
                None,
                Some("8"),
                Some("1"),
                false
            ),
            resolved(Some("8"), St::Likely, Some(Inbound))
        );
        assert_eq!(
            resolve_platform(
                Some(darwin(Some(" "), false, false)),
                None,
                None,
                Some("1"),
                false
            ),
            resolved(Some("1"), St::Booked, None)
        );
    }

    #[test]
    fn without_darwin_the_board_then_inbound_then_booked_then_none() {
        assert_eq!(
            resolve_platform(None, Some("9"), Some("8"), Some("1"), false),
            resolved(Some("9"), St::Expected, None)
        );
        assert_eq!(
            resolve_platform(None, None, Some(" 8 "), Some("1"), false),
            resolved(Some("8"), St::Likely, Some(Inbound))
        );
        assert_eq!(
            resolve_platform(None, None, None, Some("1"), false),
            resolved(Some("1"), St::Booked, None)
        );
        assert_eq!(
            resolve_platform(None, None, None, None, false),
            resolved(None, St::None, None)
        );
        assert_eq!(
            resolve_platform(None, None, Some(""), Some(""), false),
            resolved(None, St::None, None)
        );
    }

    #[test]
    fn a_listed_station_shows_its_booked_platform_as_a_labelled_prediction() {
        assert_eq!(
            resolve_platform(None, None, None, Some("1"), true),
            resolved(Some("1"), St::Likely, Some(ByBooking))
        );
        // Nothing derivable there: to be announced, not none.
        assert_eq!(
            resolve_platform(None, None, None, None, true),
            resolved(None, St::ToBeAnnounced, None)
        );
        // A public live platform still wins, and so does the inbound.
        assert_eq!(
            resolve_platform(
                Some(darwin(Some("12"), false, false)),
                None,
                None,
                Some("1"),
                true
            ),
            resolved(Some("12"), St::Expected, None)
        );
        assert_eq!(
            resolve_platform(None, None, Some("12"), Some("1"), true),
            resolved(Some("12"), St::Likely, Some(Inbound))
        );
    }

    #[test]
    fn a_cancelled_call_has_no_platform() {
        let mut cancelled = darwin(Some("4"), true, false);
        cancelled.cancelled = true;
        assert_eq!(
            resolve_platform(Some(cancelled), Some("9"), Some("8"), Some("1"), true),
            resolved(None, St::None, None)
        );
    }

    fn call(tiploc: &str, wta: &str, platform: Option<&str>) -> BoardCall {
        BoardCall {
            uid: "X".to_string(),
            ssd: NaiveDate::from_ymd_opt(2099, 11, 4).unwrap(),
            cancel_reason: None,
            call: DarwinCall {
                tiploc: tiploc.to_string(),
                wta: wta.to_string(),
                wtd: String::new(),
                wtp: String::new(),
                planned_platform: None,
                is_cancelled: false,
                platform: platform.map(str::to_string),
                platform_confirmed: false,
                platform_suppressed: false,
                platform_cis_suppressed: false,
                platform_basis: None,
                arrival_et: None,
                departure_et: None,
                updated_at: chrono::Utc::now(),
            },
            departure_at: None,
            departure_delayed: false,
            arrival_at: None,
            arrival_delayed: false,
            is_suppressed: false,
            terminates_here: false,
            seen_later: false,
            deactivated: false,
        }
    }

    #[test]
    fn a_public_inbound_arrival_platform_is_a_source() {
        assert_eq!(
            inbound_arrival(&[call("EUSTON", "09:40", Some(" 12 "))], "EUSTON"),
            InboundArrival::Platform("12".to_string())
        );
    }

    #[test]
    fn a_hidden_or_cancelled_inbound_arrival_is_never_a_source() {
        let mut platsup = call("EUSTON", "09:40", Some("12"));
        platsup.call.platform_suppressed = true;
        assert_eq!(
            inbound_arrival(&[platsup], "EUSTON"),
            InboundArrival::Hidden
        );
        let mut cis = call("EUSTON", "09:40", Some("12"));
        cis.call.platform_cis_suppressed = true;
        assert_eq!(inbound_arrival(&[cis], "EUSTON"), InboundArrival::Hidden);
        let mut location = call("EUSTON", "09:40", Some("12"));
        location.is_suppressed = true;
        assert_eq!(
            inbound_arrival(&[location], "EUSTON"),
            InboundArrival::Hidden
        );
        let mut cancelled = call("EUSTON", "09:40", Some("12"));
        cancelled.call.is_cancelled = true;
        assert_eq!(
            inbound_arrival(&[cancelled], "EUSTON"),
            InboundArrival::Cancelled
        );
    }

    #[test]
    fn an_inbound_arrival_at_the_darwin_tiploc_of_the_booked_one_is_a_source() {
        // Booked at STPADOM, reported by Darwin at STPANCI.
        assert_eq!(
            inbound_arrival(&[call("STPANCI", "09:40", Some("12"))], "STPADOM"),
            InboundArrival::Platform("12".to_string())
        );
        assert_eq!(
            inbound_arrival(&[call("STPX", "09:40", Some("2"))], "STPADOM"),
            InboundArrival::Unknown
        );
    }

    #[test]
    fn an_inbound_with_no_single_arrival_call_or_platform_is_unknown() {
        assert_eq!(inbound_arrival(&[], "EUSTON"), InboundArrival::Unknown);
        assert_eq!(
            inbound_arrival(&[call("EUSTON", "09:40", None)], "EUSTON"),
            InboundArrival::Unknown
        );
        // A departure-only call (no working arrival) is not an arrival.
        assert_eq!(
            inbound_arrival(&[call("EUSTON", "", Some("3"))], "EUSTON"),
            InboundArrival::Unknown
        );
        // Two arrival calls there: ambiguous.
        assert_eq!(
            inbound_arrival(
                &[
                    call("EUSTON", "09:40", Some("3")),
                    call("EUSTON", "11:40", Some("4"))
                ],
                "EUSTON"
            ),
            InboundArrival::Unknown
        );
        // Another location is not the turnaround.
        assert_eq!(
            inbound_arrival(&[call("OTHER", "09:40", Some("3"))], "EUSTON"),
            InboundArrival::Unknown
        );
    }

    fn seeded() -> StationGroups {
        StationGroups::from_csv(ds_store::station_groups::STATION_CRS_GROUPS_CSV).unwrap()
    }

    fn trust(
        arrived_min: i64,
        latest_min: Option<i64>,
        crs: &str,
        platform: &str,
    ) -> PreviousWorkingArrival {
        let departs_at: chrono::DateTime<chrono::Utc> = "2099-11-04T10:00:00Z".parse().unwrap();
        PreviousWorkingArrival {
            link: "inferred".to_string(),
            departs_at,
            booked_turnaround_minutes: 30,
            arrival_crs: crs.to_string(),
            arrival_platform: platform.to_string(),
            arrived_at: departs_at + chrono::Duration::minutes(arrived_min),
            latest_report_at: latest_min.map(|m| departs_at + chrono::Duration::minutes(m)),
        }
    }

    #[test]
    fn a_trust_arrival_at_the_stanox_crs_of_the_station_is_a_source() {
        // TRUST stamps St Pancras arrivals `SPX` (STANOX 63631), the board
        // asks for `STP`.
        assert_eq!(
            trust_inbound_platform(&seeded(), &trust(-20, None, "SPX", "5"), "STP"),
            Some("5".to_string())
        );
        assert_eq!(
            trust_inbound_platform(&seeded(), &trust(-20, None, "SPX", "5"), "EUS"),
            None
        );
    }

    #[test]
    fn a_trust_arrival_at_any_member_of_the_stations_group_is_a_source() {
        // Thameslink's SPL is St Pancras, and so is the board of any member.
        assert_eq!(
            trust_inbound_platform(&seeded(), &trust(-20, None, "SPL", "2"), "STP"),
            Some("2".to_string())
        );
        // With no groups loaded only the STANOX pairs are one station.
        let none = StationGroups::default();
        assert_eq!(
            trust_inbound_platform(&none, &trust(-20, None, "SPL", "2"), "STP"),
            None
        );
        assert_eq!(
            trust_inbound_platform(&none, &trust(-20, None, "SPX", "5"), "STP"),
            Some("5".to_string())
        );
    }

    #[test]
    fn a_trust_arrival_here_in_the_window_and_not_moved_on_is_a_source() {
        assert_eq!(
            trust_inbound_platform(&seeded(), &trust(-20, Some(-20), "eus", " 5 "), "EUS"),
            Some("5".to_string())
        );
        // Elsewhere, moved on since, or out of the window: nothing.
        assert_eq!(
            trust_inbound_platform(&seeded(), &trust(-20, None, "WFJ", "5"), "EUS"),
            None
        );
        assert_eq!(
            trust_inbound_platform(&seeded(), &trust(-20, Some(-10), "EUS", "5"), "EUS"),
            None
        );
        assert_eq!(
            trust_inbound_platform(&seeded(), &trust(-90, None, "EUS", "5"), "EUS"),
            None
        );
        assert_eq!(
            trust_inbound_platform(&seeded(), &trust(45, None, "EUS", "5"), "EUS"),
            None
        );
    }

    fn times(expected: Option<u32>) -> DarwinTimes {
        DarwinTimes {
            cancelled: false,
            expected_minute: expected,
            gone: false,
            delayed_unknown: false,
        }
    }

    #[test]
    fn no_live_data_is_booked_never_on_time() {
        assert_eq!(live_status(None, 600).status, BoardStatus::Booked);
        // A Darwin call with no forecast says nothing either.
        let silent = live_status(Some(times(None)), 600);
        assert_eq!(silent.status, BoardStatus::Booked);
        assert_eq!(silent.delay_minutes, None);
        assert_eq!(silent.expected_total, None);
    }

    #[test]
    fn a_forecast_is_on_time_or_delayed() {
        let on_time = live_status(Some(times(Some(600))), 600);
        assert_eq!(on_time.status, BoardStatus::OnTime);
        assert_eq!(on_time.delay_minutes, Some(0));
        assert_eq!(on_time.expected_total, Some(600));

        let late = live_status(Some(times(Some(607))), 600);
        assert_eq!(late.status, BoardStatus::Delayed);
        assert_eq!(late.delay_minutes, Some(7));
        assert_eq!(late.expected_total, Some(607));

        // Early is on time, with no negative delay.
        let early = live_status(Some(times(Some(598))), 600);
        assert_eq!(early.status, BoardStatus::OnTime);
        assert_eq!(early.delay_minutes, Some(0));
        assert_eq!(early.expected_total, Some(598));
    }

    #[test]
    fn a_forecast_across_midnight_lands_on_the_next_day() {
        // Booked 23:55 (day 0), forecast 00:10: 15 minutes late, day 1.
        let late = live_status(Some(times(Some(10))), 23 * 60 + 55);
        assert_eq!(late.status, BoardStatus::Delayed);
        assert_eq!(late.delay_minutes, Some(15));
        assert_eq!(late.expected_total, Some(1440 + 10));
        // Booked 00:05 on day 1 (1445), forecast 23:58: early, still day 0.
        let early = live_status(Some(times(Some(23 * 60 + 58))), 1445);
        assert_eq!(early.status, BoardStatus::OnTime);
        assert_eq!(early.expected_total, Some(1438));
    }

    #[test]
    fn cancelled_and_delayed_unknown_are_their_own_statuses() {
        let mut cancelled = times(Some(600));
        cancelled.cancelled = true;
        let status = live_status(Some(cancelled), 600);
        assert_eq!(status.status, BoardStatus::Cancelled);
        assert_eq!(status.delay_minutes, None);

        let mut unknown = times(None);
        unknown.delayed_unknown = true;
        let status = live_status(Some(unknown), 600);
        assert_eq!(status.status, BoardStatus::Delayed);
        assert_eq!(status.delay_minutes, None);
        assert_eq!(status.expected_total, None);
    }

    fn ldbws(
        headcode: Option<&str>,
        std: &str,
        dest: &str,
        platform: Option<&str>,
    ) -> StationDeparture {
        StationDeparture {
            service_id: "x".to_string(),
            operator: "GW".to_string(),
            destination_crs: dest.to_string(),
            scheduled: std.to_string(),
            estimated: "On time".to_string(),
            is_cancelled: false,
            delay_minutes: 0,
            cancel_reason: None,
            delay_reason: None,
            headcode: headcode.map(str::to_string),
            skipped_stations: vec![],
            platform: platform.map(str::to_string),
            planned_platform: None,
            rsid: None,
            calling_points: vec![],
            mode: None,
        }
    }

    fn key<'a>(headcode: Option<&'a str>, shown: &'a str, dest: &'a str) -> LdbwsKey<'a> {
        LdbwsKey {
            headcode,
            shown,
            destination_crs: dest,
        }
    }

    #[test]
    fn a_board_row_matches_on_headcode_time_and_destination() {
        let board = vec![
            ldbws(Some("1A23"), "10:00", "BRI", Some("3")),
            ldbws(Some("1A24"), "10:00", "BRI", Some("4")),
        ];
        let matched = match_ldbws(&board, &[key(Some("1a23"), "10:00", "bri")]);
        assert_eq!(matched.get(&0).map(String::as_str), Some("3"));
    }

    #[test]
    fn an_ambiguous_or_unsafe_match_is_skipped() {
        // Two board rows with the same key.
        let twice = vec![
            ldbws(Some("1A23"), "10:00", "BRI", Some("3")),
            ldbws(Some("1A23"), "10:00", "BRI", Some("4")),
        ];
        assert!(match_ldbws(&twice, &[key(Some("1A23"), "10:00", "BRI")]).is_empty());
        // Two schedule rows with the same key.
        let once = vec![ldbws(Some("1A23"), "10:00", "BRI", Some("3"))];
        let rows = [
            key(Some("1A23"), "10:00", "BRI"),
            key(Some("1A23"), "10:00", "BRI"),
        ];
        assert!(match_ldbws(&once, &rows).is_empty());
        // No headcode, a different time or destination, no platform.
        assert!(match_ldbws(&once, &[key(None, "10:00", "BRI")]).is_empty());
        assert!(match_ldbws(&once, &[key(Some("1A23"), "10:01", "BRI")]).is_empty());
        assert!(match_ldbws(&once, &[key(Some("1A23"), "10:00", "CDF")]).is_empty());
        let unallocated = vec![ldbws(Some("1A23"), "10:00", "BRI", None)];
        assert!(match_ldbws(&unallocated, &[key(Some("1A23"), "10:00", "BRI")]).is_empty());
    }

    #[test]
    fn the_settings_default_off_with_an_empty_list() {
        let settings = Settings::default();
        assert!(!settings.enabled);
        assert!(settings.no_booked_platform_crs.is_empty());
        assert!(!settings.no_booked_platform("EUS"));
        let listed = Settings {
            enabled: true,
            no_booked_platform_crs: parse_crs_list("pad").unwrap(),
            ..Settings::default()
        };
        assert!(listed.no_booked_platform(" PAD "));
        assert!(!listed.no_booked_platform("RDG"));
    }

    #[test]
    fn the_darwin_turnaround_switch_is_off_by_default_and_rejects_typos() {
        assert_eq!(Settings::default().darwin_turnaround, DarwinTurnaround::Off);
        assert_eq!(DarwinTurnaround::parse("").unwrap(), DarwinTurnaround::Off);
        assert_eq!(
            DarwinTurnaround::parse("off").unwrap(),
            DarwinTurnaround::Off
        );
        assert_eq!(
            DarwinTurnaround::parse(" Shadow ").unwrap(),
            DarwinTurnaround::Shadow
        );
        assert_eq!(DarwinTurnaround::parse("ON").unwrap(), DarwinTurnaround::On);
        assert!(DarwinTurnaround::parse("true").is_err());
        for mode in [
            DarwinTurnaround::Off,
            DarwinTurnaround::Shadow,
            DarwinTurnaround::On,
        ] {
            assert_eq!(DarwinTurnaround::parse(mode.as_str()).unwrap(), mode);
        }
    }

    fn link(uid: &str, prev: &str) -> Turnaround {
        let date = NaiveDate::from_ymd_opt(2099, 11, 4).unwrap();
        Turnaround {
            uid: uid.to_string(),
            service_date: date,
            prev_uid: prev.to_string(),
            prev_service_date: date,
            origin_tiploc: "EUSTON".to_string(),
        }
    }

    #[test]
    fn a_live_link_replaces_the_timetables_and_adds_where_it_has_none() {
        let timetable = [link("A", "A0"), link("B", "B0")];
        let merged = merge_turnarounds(&timetable, vec![link("B", "B1"), link("C", "C1")]);
        let pairs: BTreeSet<(String, String)> = merged
            .iter()
            .map(|t| (t.uid.clone(), t.prev_uid.clone()))
            .collect();
        assert_eq!(
            pairs,
            BTreeSet::from([
                ("A".to_string(), "A0".to_string()),
                ("B".to_string(), "B1".to_string()),
                ("C".to_string(), "C1".to_string()),
            ])
        );
        // No live links: the timetable's, unchanged.
        assert_eq!(merge_turnarounds(&timetable, Vec::new()).len(), 2);
    }

    #[test]
    fn the_shadow_counts_agreement_difference_gain_and_loss() {
        let date = NaiveDate::from_ymd_opt(2099, 11, 4).unwrap();
        let map = |rows: &[(&str, &str)]| -> HashMap<(String, NaiveDate), String> {
            rows.iter()
                .map(|(uid, p)| (((*uid).to_string(), date), (*p).to_string()))
                .collect()
        };
        let served = map(&[("A", "4"), ("B", "5"), ("D", "7")]);
        let shadow = map(&[("A", "4"), ("B", "9"), ("C", "2")]);
        assert_eq!(
            shadow_outcomes(&served, &shadow),
            ShadowOutcomes {
                agree: 1,
                differ: 1,
                gained: 1,
                lost: 1,
            }
        );
        // Case alone is not a difference.
        assert_eq!(
            shadow_outcomes(&map(&[("A", "4a")]), &map(&[("A", "4A")])).agree,
            1
        );
    }

    #[test]
    fn the_crs_list_is_validated_upper_cased_and_deduplicated() {
        assert_eq!(
            parse_crs_list("vic, EUS ,vic,,").unwrap(),
            BTreeSet::from(["EUS".to_string(), "VIC".to_string()])
        );
        assert!(parse_crs_list("").unwrap().is_empty());
        assert!(parse_crs_list("VIC,PADD").is_err());
        assert!(parse_crs_list("V1C").is_err());
    }

    #[test]
    fn a_visit_is_picked_by_working_time_else_the_only_call() {
        let calls = [(600_u32, "a"), (700, "b")];
        let at = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        let minute = |c: &(u32, &str)| Some(c.0);
        assert_eq!(
            pick_visit(&calls, at(11, 40), minute).map(|c| c.1),
            Some("b")
        );
        assert_eq!(pick_visit(&calls, at(9, 0), minute), None);
        assert_eq!(
            pick_visit(&calls[..1], at(9, 0), minute).map(|c| c.1),
            Some("a")
        );
    }

    /// A bus row with a train's headcode, time and destination never
    /// supplies the train's platform (DS-638).
    #[test]
    fn a_bus_row_is_never_matched_to_a_train() {
        let mut bus = ldbws(Some("1A23"), "10:00", "BRI", Some("9"));
        bus.mode = Some(common::ServiceMode::Bus);
        let rows = [key(Some("1A23"), "10:00", "BRI")];
        assert!(match_ldbws(std::slice::from_ref(&bus), &rows).is_empty());
        // Nor does it make the train's own row ambiguous.
        let both = vec![bus, ldbws(Some("1A23"), "10:00", "BRI", Some("3"))];
        assert_eq!(
            match_ldbws(&both, &rows).get(&0).map(String::as_str),
            Some("3")
        );
    }
}
