//! Turns a raw `trip_planner::Journey`/`RaptorJourney` (`TIPLOC`-keyed,
//! minutes-from-midnight) into the CRS/human-time-keyed shape
//! `routes::trips` serializes, applies this feature's interchange cap
//! (≤8 by default, caller-raisable to ≤12 via `?maxChanges=`, see
//! [`DEFAULT_MAX_CHANGES`] and [`MAX_CHANGES_LIMIT`]; a hard filter in
//! `options` mode only, a flag in `fastest` mode -- see [`plan_segment`]), and chains ordered waypoints
//! into independently-solved sub-journeys (design spec §4: "Not a
//! traveling-salesman-style... problem"). See
//! docs/superpowers/plans/2026-09-22-dynamic-trip-planning-phase5-planning-api-plan.md's
//! own Judgment Calls for the reasoning behind the cap-enforcement and
//! waypoint-chaining choices below.

use chrono::{NaiveDate, NaiveTime};
use schedule_query::InterchangeData;
use trip_planner::options::Direction;
use trip_planner::{
    AlternativeKind, ArriveByOptions, Choice, CompareOptions, DiversifyOptions, JourneyLeg,
    OptionJourney, RaptorJourney, Restrictions,
};

/// The code default for the cap `GET /Trips/plan` uses when the caller omits
/// `?maxChanges=` with `results=options`: at most 8 changes per itinerary --
/// applied here, in the presentation layer, never inside
/// `scan_connections`/`raptor_search` themselves (Phase 3/4's own Judgment
/// Calls: neither algorithm has an interchange-count concept built in).
/// `TRIP_PLAN_DEFAULT_MAX_CHANGES` overrides it ([`default_max_changes_setting`]);
/// the routes use that, not this constant, so tests that need "a cap that is
/// high enough" use this one.
///
/// It was design spec §4's 2 until 2026-10-24 (DS-85), 4 until 2026-12-04
/// (DS-638). On prod's timetable at 2, a third of `options` searches between
/// rural or cross-country stations (Pwllheli to Whitby, Stranraer to Cromer)
/// found no itinerary, because their fewest-change route needs 3 or 4; at 4,
/// every extra change an `options` answer offered was 21 to 175 minutes
/// faster but one, and a direct or one-change London trip got the same
/// answer as at 2 (the Pareto set never adds a change that isn't faster).
/// Measured in
/// docs/superpowers/specs/2026-10-24-trips-plan-max-changes-12-design.md:
/// no answer differed between caps 6 and 16, the most changes in any
/// answer was 6 (via and waypoint plans count changes end to end), and the
/// CPU cost from 6 to 12 was about 1.1x. 8 leaves two changes of headroom
/// over the most any measured plan needed, for the long cross-country and
/// multi-stop journeys the service is for, and keeps 7 waypoints with one
/// via before the default steps down (12 would keep 5).
pub const DEFAULT_MAX_CHANGES: u32 = 8;

/// The lowest `TRIP_PLAN_DEFAULT_MAX_CHANGES` accepted (the default before
/// 2026-10-24), and the floor `routes::trips::default_max_changes` steps
/// down to where `options`' search-size guard needs it.
pub const LEGACY_DEFAULT_MAX_CHANGES: u32 = 2;

/// The number of changes above which a `results=fastest` itinerary is
/// flagged `exceedsRecommendedChanges` when the request leaves `maxChanges`
/// out (4 since 2026-10-24). Separate from [`DEFAULT_MAX_CHANGES`]: `fastest`
/// never limits changes, so raising the `options` default does not move
/// this warning.
pub const RECOMMENDED_CHANGES: u32 = 4;

/// `TRIP_PLAN_DEFAULT_MAX_CHANGES` (chart `api.tripPlanDefaultMaxChanges`):
/// the cap for an omitted `maxChanges`, default [`DEFAULT_MAX_CHANGES`].
pub const DEFAULT_MAX_CHANGES_ENV: &str = "TRIP_PLAN_DEFAULT_MAX_CHANGES";

/// The default cap in effect (see [`DEFAULT_MAX_CHANGES_ENV`]), read once.
pub fn default_max_changes_setting() -> u32 {
    static SETTING: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| {
        parse_default_max_changes(std::env::var(DEFAULT_MAX_CHANGES_ENV).ok().as_deref())
    });
    *SETTING
}

/// An unset or empty value is [`DEFAULT_MAX_CHANGES`]; a whole number is
/// clamped to [`LEGACY_DEFAULT_MAX_CHANGES`]`..=`[`MAX_CHANGES_LIMIT`]; anything
/// else logs a warning and is [`DEFAULT_MAX_CHANGES`].
fn parse_default_max_changes(raw: Option<&str>) -> u32 {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return DEFAULT_MAX_CHANGES;
    };
    // Parse wide so an out-of-range number clamps instead of being garbage;
    // digits too many even for that are just a very large number.
    let parsed = match raw.parse::<u64>() {
        Err(_) if raw.bytes().all(|b| b.is_ascii_digit()) => Ok(u64::MAX),
        other => other,
    };
    let Ok(value) = parsed else {
        tracing::warn!(
            raw,
            "invalid {DEFAULT_MAX_CHANGES_ENV}; using the default ({DEFAULT_MAX_CHANGES})"
        );
        return DEFAULT_MAX_CHANGES;
    };
    let clamped = value.clamp(
        u64::from(LEGACY_DEFAULT_MAX_CHANGES),
        u64::from(MAX_CHANGES_LIMIT),
    );
    if clamped != value {
        tracing::warn!(
            raw,
            clamped,
            "{DEFAULT_MAX_CHANGES_ENV} outside {LEGACY_DEFAULT_MAX_CHANGES}..={MAX_CHANGES_LIMIT}; clamped"
        );
    }
    u32::try_from(clamped).unwrap_or(DEFAULT_MAX_CHANGES)
}

/// Upper bound on a caller-requested `?maxChanges=`. It was 4 until
/// 2026-10-06, then 6; raised to 12 on 2026-10-24 (DS-85), when via and
/// waypoint plans on prod's timetable already reached exactly 6 end to end
/// (changes are counted over the whole journey) with the headroom round
/// the only thing left to see a 7th. RAPTOR stops at the first round that
/// improves nothing, and every real search measured had converged by its
/// 8th round, so 12 cost nothing measurable over 6. Bounded rather than open
/// because a search that doesn't converge pays one full sweep over the
/// day's connections per round in `options` mode -- see
/// `routes::trips::get_trip_plan`'s own `DoS` notes for the worst-case
/// arithmetic, and `routes::trips::OPTIONS_SEARCH_SIZE_LIMIT` for the guard
/// that bounds rounds times waypoints and vias.
pub const MAX_CHANGES_LIMIT: u32 = 12;

/// Phase 4's own Judgment Call 2: `max_rounds` for RAPTOR is NEVER the
/// library's own default -- `max_changes + 1` trips needed for
/// `max_changes` changes, plus one further round of headroom to detect
/// whether the cap actually bound the answer. Derived from the cap actually
/// in effect for THIS request, never from a fixed constant, so a raised cap
/// can't silently lose its headroom round (or its within-cap answers).
pub const fn max_rounds(max_changes: u32) -> u32 {
    max_changes + 2
}

// The train variant is larger than the transfer one, by enough for clippy's
// large_enum_variant since the working-time fields (2026-10-20). A response
// holds a few dozen legs at most and nearly all of them are trains, so
// boxing the train would add an allocation per leg to save nothing. `allow`
// rather than `expect`: whether the lint fires depends on the toolchain.
#[allow(
    clippy::large_enum_variant,
    reason = "nearly every leg is a train; boxing it saves nothing"
)]
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase", tag = "kind", remote = "Self")]
#[ts(rename = "PlannedRailOrTransferLeg")]
pub enum PlannedLeg {
    #[serde(rename_all = "camelCase")]
    Train {
        train_uid: String,
        service_date: NaiveDate,
        origin_crs: Option<String>,
        destination_crs: Option<String>,
        /// Local civil clock time, matching this app's established
        /// "CIF times are Europe/London local, rendered as HH:MM, never
        /// converted to UTC on this wire shape" convention (e.g.
        /// `schedule_query::ScheduleDeparture::scheduled`).
        ///
        /// The PUBLIC departure at the boarding call (arrival at the
        /// alighting call), falling back to the working time where the call
        /// has none in that direction -- the times the search planned on.
        /// The working times until `trip_leg_details::attach_leg_details`
        /// fills the public ones in. Working (WTT) on the wire until
        /// 2026-10-20 (design doc §9 decision 1); see `working_*`.
        scheduled_departure: NaiveTime,
        scheduled_arrival: NaiveTime,
        /// How many calendar days past `service_date` `scheduled_departure`
        /// actually falls on (additive, 2026-09-28): a later waypoint
        /// segment now searches from the previous segment's arrival, so an
        /// onward train can board after midnight on a service that started
        /// the evening before -- this says so rather than leaving a bare
        /// `00:30` that reads as the morning of `service_date`.
        departure_day_offset: u8,
        /// How many calendar days past `service_date` `scheduled_arrival`
        /// actually falls on -- same field, same meaning, as
        /// `schedule_query::records::CallingPoint::day_offset`.
        arrival_day_offset: u8,
        /// The working-timetable (WTT) departure at the boarding call and
        /// arrival at the alighting call, truncated to the minute, and their
        /// days past `service_date` (additive, 2026-10-20: what
        /// `scheduled_*` served until then). What
        /// `trip_leg_details::attach_leg_details` finds the calls by.
        working_departure: NaiveTime,
        working_arrival: NaiveTime,
        working_departure_day_offset: u8,
        working_arrival_day_offset: u8,
        /// CIF booked (timetabled) platform at the boarding calling point,
        /// and at the alighting one -- `schedule_calling_points_full.platform`.
        /// Never live/Darwin. `None` until `trip_leg_details::attach_leg_details`
        /// fills them in; stays `None` when the CIF field is blank.
        booked_departure_platform: Option<String>,
        booked_arrival_platform: Option<String>,
        /// The public (GBTT) departure at the boarding call and arrival at
        /// the alighting call -- what the passenger timetable and station
        /// screens show, and what the planner searched on (falling back to
        /// the working time for a call with none). `scheduled_departure`/
        /// `scheduled_arrival` are the same times with that fallback filled
        /// in. `None` until
        /// `trip_leg_details::attach_leg_details` fills them in, and when the
        /// CIF has no public time there (or the schedule predates the
        /// column). Local clock time, like `scheduled_*`.
        public_departure: Option<NaiveTime>,
        public_arrival: Option<NaiveTime>,
        /// Days past `service_date` of `public_departure`/`public_arrival`.
        /// Usually the WTT time's own offset; differs when rounding crosses
        /// midnight (a 23:59H WTT arrival is a 00:00 public one).
        public_departure_day_offset: Option<u8>,
        public_arrival_day_offset: Option<u8>,
        /// The schedule's `BX` ATOC operator code (e.g. `"SW"`), via
        /// `schedule_services.operator_atoc` (buses and ferries too, since
        /// 2026-10-31). Filled in by
        /// `trip_leg_details::attach_leg_details`; `None` when unknown.
        operator: Option<String>,
        /// The schedule's CIF `BS` Train Identity -- the 4-character
        /// signalling headcode (e.g. `"1S00"`), via
        /// `schedule_destination_departures.headcode`. Filled in by
        /// `trip_leg_details::attach_leg_details`; `None` when unknown or
        /// when the stored rows disagree. NOT the TRUST 10-char train id.
        headcode: Option<String>,
        /// `serviceMode` (`train`/`replacementBus`/`bus`/`ferry`) and
        /// `liveTracking` (additive, 2026-10-06). `kind` stays `"train"` for
        /// a bus or ferry leg so existing clients keep working; these say
        /// what the vehicle really is. Filled in by
        /// `trip_leg_details::attach_leg_details`; a train until then.
        #[serde(flatten)]
        service: crate::data::schedule_services::ServiceModeFields,
        /// Internal (never serialized): the boarding/alighting `TIPLOCs` and
        /// raw minutes-from-service-day-midnight the planner produced, so
        /// waypoint chaining and the live overlay can work on exact values
        /// rather than re-deriving them from the rendered clock times.
        #[serde(skip)]
        from_tiploc: String,
        #[serde(skip)]
        to_tiploc: String,
        #[serde(skip)]
        departure_min: u32,
        #[serde(skip)]
        arrival_min: u32,
        /// The live overlay's view of this leg (`data::trip_plan_live`):
        /// absent unless the overlay was applied (so `live=false` is the
        /// pre-overlay shape exactly), then `null` (nothing known, or
        /// outside the live window) or a [`crate::data::trip_plan_live::LegLive`].
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        live: Option<Option<Box<crate::data::trip_plan_live::LegLive>>>,
        /// A ride on a transit network's timetable (a tram, or a
        /// replacement bus from a tram timetable; 2026-10-24, DS-164): the
        /// leg is then served as `kind: "transit"` instead
        /// (`transit_planning::TransitLeg`, see this type's `Serialize`).
        /// Everything that walks legs still sees a ride with its times, so
        /// it counts as a change (Q5); its UID never matches a train's, so
        /// the live overlay and the leg details never touch it.
        #[serde(skip)]
        transit: Option<Box<crate::data::transit_planning::TransitLeg>>,
    },
    #[serde(rename_all = "camelCase")]
    Transfer {
        mode: String,
        origin_crs: Option<String>,
        destination_crs: Option<String>,
        minutes: i32,
        /// The line ridden (`Victoria`), where it is known (additive,
        /// 2026-10-21): the curated link's own line
        /// (`crates/common/reference-data/supplementary-fixed-links.csv`), else the one
        /// line `originStop` and `destinationStop` share. Absent otherwise.
        /// Filled in by `tfl_stops::attach_transfer_lines`. Two transfers
        /// that are one ride on one line, carrying on the same way through
        /// the stop between them (Euston to Victoria, Victoria to Vauxhall),
        /// are served as one leg (2026-10-22, `tfl_stops::merge_transfer_rides`).
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        line: Option<String>,
        /// For a `TUBE` or `METRO` transfer, the `TfL` stop at each end
        /// (`{id, name, modes, lines}`; additive, 2026-10-20, docs/superpowers/
        /// specs/2026-10-20-tfl-stop-lookup-design.md §5), so a client saving
        /// the transfer as an untracked leg can send its `originStopId` and
        /// place name. Absent when unknown. Filled in by
        /// `tfl_stops::attach_transfer_stops`.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        origin_stop: Option<Box<crate::data::tfl_stops::TflStopSummary>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        destination_stop: Option<Box<crate::data::tfl_stops::TflStopSummary>>,
        /// Present only on an access or egress leg between a `TfL` stop end
        /// and a National Rail station (additive, 2026-10-23, DS-135): which
        /// end, how the station was found and how far the leg goes. Its
        /// `minutes` are an estimate. Filled in by
        /// `tfl_access::AccessEnds::finish_legs`.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        access: Option<Box<crate::data::tfl_access::AccessLeg>>,
        /// Present only on a walk between a National Rail station and a
        /// transit network's tram stop (additive, 2026-10-24, DS-164): the
        /// stop, and the walk's own estimated minutes (`minutes` also
        /// holds the tram-side change time). The tram end's `*Crs` is then
        /// `null`. Filled in by `transit_planning` dressing.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        transit_walk: Option<Box<crate::data::transit_planning::TransitWalk>>,
        /// Present only on a Tube hop between two National Rail stations
        /// naming both its Tube stations (additive, 2026-11-02): the walks
        /// between each station and its Tube station that `minutes`
        /// include (`originMinutes`, `destinationMinutes`), so the ride is
        /// the rest. Filled in by `tube_link_walks::attach_station_walks`.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        station_walks: Option<crate::data::tube_link_walks::StationWalks>,
        /// Who runs the link (additive, 2026-10-31): `LT` for a Tube link
        /// or ride, `ds:DLR` and so on (planner operator filtering spec
        /// §6.5). Absent for a walk or when no operator is known.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        operator: Option<String>,
        /// `true` for an estimated walk standing in for the Tube, which only
        /// a plan whose operator filter rules the Tube out uses (additive,
        /// 2026-10-31, spec §5.1). Absent otherwise.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        #[ts(optional = nullable)]
        estimated_walk: bool,
    },
}

/// Every leg serializes as derived (`kind` `train` or `transfer`), except a
/// train leg carrying `transit`, which is served as that `kind: "transit"`
/// leg instead.
impl serde::Serialize for PlannedLeg {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            PlannedLeg::Train {
                transit: Some(transit),
                ..
            } => transit.serialize(serializer),
            _ => PlannedLeg::serialize(self, serializer),
        }
    }
}

/// [`PlannedLeg`]'s wire shape for its generated TypeScript (`api_types`):
/// the derived `train` and `transfer` legs, or a `transit` leg, which its
/// `Serialize` writes in a train leg's place.
#[derive(ts_rs::TS)]
#[ts(rename = "PlannedLeg", untagged)]
pub enum PlannedLegWire {
    RailOrTransfer(PlannedLeg),
    Transit(TransitLegWire),
}

/// A `transit` leg's TypeScript, named `TransitLeg`: `TransitLeg`'s own
/// derive takes its name from its tag value, `transit`.
#[derive(ts_rs::TS)]
#[ts(rename = "TransitLeg")]
pub struct TransitLegWire {
    #[ts(flatten)]
    pub leg: crate::data::transit_planning::TransitLeg,
}

impl PlannedLeg {
    /// A train, bus, ferry or transit ride (not a transfer): what a change
    /// count counts.
    pub fn is_ride(&self) -> bool {
        matches!(self, PlannedLeg::Train { .. })
    }

    /// A ride on a transit network's timetable (served as `transit`).
    pub fn is_transit(&self) -> bool {
        matches!(
            self,
            PlannedLeg::Train {
                transit: Some(_),
                ..
            }
        )
    }
}

#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct PlannedItinerary {
    #[ts(as = "Vec<PlannedLegWire>")]
    pub legs: Vec<PlannedLeg>,
    /// Changes between National Rail trains (rides less one): what
    /// `maxChanges`, `exceedsRecommendedChanges` and the options' change
    /// trade-off count.
    pub change_count: u32,
    /// Changes made within `TfL` access legs (additive, 2026-10-30): one
    /// per access leg with `access.changeAt` (Uxbridge to Heathrow changes
    /// at Acton Town). Not part of `change_count`; a client wanting every
    /// change adds the two. Set by [`count_access_changes`] once the legs
    /// are final.
    pub access_change_count: u32,
    pub total_duration_minutes: u32,
    /// `results=fastest` only -- see this plan's Judgment Call 3.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub exceeds_recommended_changes: Option<bool>,
    /// Internal (never serialized): minutes from service-day midnight of the
    /// itinerary's first departure and final arrival, and the `TIPLOC` it
    /// finally arrives at -- what [`plan_via_waypoints`] chains the next
    /// segment from.
    #[serde(skip)]
    #[ts(skip)]
    pub departure_min: u32,
    #[serde(skip)]
    #[ts(skip)]
    pub arrival_min: u32,
    #[serde(skip)]
    #[ts(skip)]
    pub arrival_tiploc: Option<String>,
    /// Internal: the `TIPLOC` the itinerary starts from -- what an arrive-by
    /// chain ([`chain_deadline_min`]) charges the change time at.
    #[serde(skip)]
    #[ts(skip)]
    pub departure_tiploc: Option<String>,
    /// Live overlay only (absent otherwise): no cancelled leg and no change
    /// that live times make impossible.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub live_feasible: Option<bool>,
    /// The first leg is the same train the previous segment's itinerary rode
    /// into the waypoint: the traveller stays aboard and makes no change
    /// there (additive, 2026-09-29; always `false` for the first segment).
    pub continues_previous_train: bool,
    /// Internal: the vias this itinerary's legs satisfied, collected into
    /// the response's `journeys[j].viaSatisfiedBy` (see [`journey_summaries`]).
    #[serde(skip)]
    #[ts(skip)]
    pub via_satisfied_by: Vec<ViaSatisfied>,
    /// Only on a request planned with transit networks (`transit=true` or a
    /// tram stop end; additive, 2026-10-24, DS-164): whether any leg is
    /// `kind: "transit"`, so its times are scheduled, not live. Absent
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub scheduled_only: Option<bool>,
    /// Internal: `Some` on an alternative route `results=options` added to
    /// its Pareto set (DS-196), holding the CRS that tells it apart (if
    /// any). Turned into `labels` by [`label_options`].
    #[serde(skip)]
    #[ts(skip)]
    pub alternative: Option<AlternativeRoute>,
    /// Internal: the route `?preferOperator=` asked for (2026-10-31):
    /// labelled `operatorOnly` by [`label_options`].
    #[serde(skip)]
    #[ts(skip)]
    pub operator_only: bool,
    /// `results=options` only (additive, 2026-10-30, DS-196): what this
    /// option is -- see [`OptionLabel`]. The same on every segment's part
    /// of one journey. Absent in `fastest` mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub labels: Vec<OptionLabel>,
}

/// Why an itinerary is an alternative route (DS-196): see
/// [`PlannedItinerary::alternative`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlternativeRoute {
    /// The station that tells it apart from the fastest option: only another
    /// way round has one.
    pub via_crs: Option<String>,
    pub kind: AlternativeKind,
}

impl AlternativeRoute {
    fn label(&self, direction: Direction) -> OptionLabel {
        match self.kind {
            AlternativeKind::Route => OptionLabel::Alternative {
                via_crs: self.via_crs.clone(),
            },
            AlternativeKind::OtherOperator(operator) => OptionLabel::OtherOperator {
                operators: operator.code().into_iter().collect(),
            },
            AlternativeKind::MoreTimeToChange => OptionLabel::MoreTimeToChange,
            AlternativeKind::NextDeparture => match direction {
                Direction::DepartAfter => OptionLabel::LaterTrain,
                Direction::ArriveBy => OptionLabel::EarlierTrain,
            },
        }
    }
}

/// One label of a `results=options` journey (DS-196), served as
/// `{"kind": "fastest"}`, `{"kind": "leavesLatest"}`,
/// `{"kind": "fewestChanges"}` or `{"kind": "alternative", "viaCrs": "MYB"}`
/// (`viaCrs` may be `null`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum OptionLabel {
    /// Depart-after: arrives first (then fewest changes) of the journeys
    /// with no cancelled train. One journey, or none when every one has a
    /// cancelled train.
    Fastest,
    /// Arrive-by's counterpart of [`Self::Fastest`]: leaves last (then
    /// arrives first), by the same rule.
    LeavesLatest,
    /// The fewest changes of any option, the best-ranked such journey;
    /// only when the options' change counts differ.
    FewestChanges,
    /// A different route (another corridor or station), not part of the
    /// arrival-versus-changes trade-off.
    Alternative {
        /// The station that tells it apart from the fastest option.
        #[serde(rename = "viaCrs")]
        via_crs: Option<String>,
    },
    /// The best route on only the operators `?preferOperator=` named
    /// (2026-10-31), served as `{"kind": "operatorOnly", "operators":
    /// ["GR"]}`.
    OperatorOnly {
        /// The preferred operators' codes.
        operators: Vec<String>,
    },
    /// With `count` only (2026-12-29, DS-1223), as the three below: its longest
    /// ride is with another operator than the best option's, served as
    /// `{"kind": "otherOperator", "operators": ["LM"]}`.
    OtherOperator {
        /// The code of that operator.
        operators: Vec<String>,
    },
    /// The best option has a tight change, and this one has five minutes more.
    MoreTimeToChange,
    /// Depart-after: one of the next departures, not another way to go. Never
    /// with [`Self::Fastest`].
    LaterTrain,
    /// Arrive-by: one of the departures before. Never with
    /// [`Self::LeavesLatest`].
    EarlierTrain,
}

impl PlannedItinerary {
    fn from_legs(
        legs: &[JourneyLeg],
        departure_min: u32,
        arrival_min: u32,
        change_count: u32,
        exceeds_recommended_changes: Option<bool>,
        date: NaiveDate,
        interchange: &InterchangeData,
    ) -> Self {
        PlannedItinerary {
            operator_only: false,
            legs: legs
                .iter()
                .map(|leg| planned_leg(leg, date, interchange))
                .collect(),
            change_count,
            access_change_count: 0,
            total_duration_minutes: arrival_min - departure_min,
            exceeds_recommended_changes,
            departure_min,
            arrival_min,
            live_feasible: None,
            continues_previous_train: false,
            via_satisfied_by: Vec::new(),
            scheduled_only: None,
            alternative: None,
            labels: Vec::new(),
            arrival_tiploc: legs.last().map(|leg| match leg {
                JourneyLeg::Train(train) => train.to_tiploc.clone(),
                JourneyLeg::Transfer(transfer) => transfer.to_tiploc.clone(),
            }),
            departure_tiploc: legs.first().map(|leg| match leg {
                JourneyLeg::Train(train) => train.from_tiploc.clone(),
                JourneyLeg::Transfer(transfer) => transfer.from_tiploc.clone(),
            }),
        }
    }
}

/// Normalizes `tiploc` before the lookup -- every other `TIPLOC`-keyed lookup
/// in this codebase does the same, at its own point of use, because a real
/// production incident (2026-09-16, "Unknown location" -- see
/// `data::trip_planning`'s own doc comments and its
/// `a_padded_tiploc_from_calling_points_full_still_matches_bare_stanox_crs_change_time`
/// test) was caused by exactly this bug: a padded/un-normalized `TIPLOC`
/// (as flows through this whole system, straight off
/// `schedule_calling_points_full.tiploc`) failing to match a bare-keyed
/// lookup table. `tiploc_to_crs` is built from the UNION of `tiploc_crs`
/// and `stanox_crs` (`trip_planning::fetch_interchange_data`'s two passes,
/// as of Task 3 of
/// docs/superpowers/plans/2026-09-24-tiploc-crs-crosswalk-plan.md), both of
/// which are bare-keyed just like `change_time_by_tiploc` -- see
/// `trip_planner::csa`'s `ready_source_at`/`relax`/`relax_fixed_links`,
/// which normalize for the same reason.
fn crs_for_tiploc(interchange: &InterchangeData, tiploc: &str) -> Option<String> {
    interchange
        .tiploc_to_crs
        .get(schedule_query::normalize_tiploc(tiploc))
        .cloned()
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::expect_used,
    reason = "minute and day-offset values are bounded by a service day or two; a constant or range-checked time is always valid"
)]
fn minutes_to_clock(total_minutes: u32) -> (NaiveTime, u8) {
    let clock = total_minutes % 1440;
    let day_offset = (total_minutes / 1440) as u8;
    (
        NaiveTime::from_num_seconds_from_midnight_opt(clock * 60, 0)
            .expect("minutes-since-midnight modulo 1440 is always a valid clock time"),
        day_offset,
    )
}

/// Converts one `trip_planner::JourneyLeg` into a [`PlannedLeg`]. `date` is
/// the query's own overall service date -- every train leg's `service_date`
/// is that SAME date regardless of any `dayOffset` its own clock time
/// carries (a schedule's identity is `(uid, the date it was resolved
/// against)`, not the calendar date its later calling points' clock times
/// happen to read past midnight -- see this plan's Judgment Call 5, and
/// `find_or_create_train`'s own existing `(train_uid, service_date)`
/// contract, which this must match exactly for Phase 6's "commit this
/// itinerary" flow to create the right `trains` row).
fn planned_leg(leg: &JourneyLeg, date: NaiveDate, interchange: &InterchangeData) -> PlannedLeg {
    match leg {
        JourneyLeg::Train(train) => {
            // `scheduled*` start as the working-timetable times;
            // `trip_leg_details::attach_leg_details` finds the leg's calls by
            // `working_*` and switches `scheduled*` to the public times. The
            // search itself, and `departure_min`/`arrival_min` below, are on
            // public times (`schedule_query::Connection::departure_min`).
            let (scheduled_departure, departure_day_offset) =
                minutes_to_clock(train.working_departure_min);
            let (scheduled_arrival, arrival_day_offset) =
                minutes_to_clock(train.working_arrival_min);
            PlannedLeg::Train {
                train_uid: train.uid.clone(),
                service_date: date,
                origin_crs: crs_for_tiploc(interchange, &train.from_tiploc),
                destination_crs: crs_for_tiploc(interchange, &train.to_tiploc),
                scheduled_departure,
                scheduled_arrival,
                departure_day_offset,
                arrival_day_offset,
                working_departure: scheduled_departure,
                working_arrival: scheduled_arrival,
                working_departure_day_offset: departure_day_offset,
                working_arrival_day_offset: arrival_day_offset,
                // Filled in after planning -- see `trip_leg_details`.
                booked_departure_platform: None,
                booked_arrival_platform: None,
                public_departure: None,
                public_arrival: None,
                public_departure_day_offset: None,
                public_arrival_day_offset: None,
                operator: None,
                headcode: None,
                service: crate::data::schedule_services::ServiceModeFields::default(),
                from_tiploc: train.from_tiploc.clone(),
                to_tiploc: train.to_tiploc.clone(),
                departure_min: train.departure_min,
                arrival_min: train.arrival_min,
                live: None,
                // Filled in for a transit ride (`transit_planning::dress_segments`).
                transit: None,
            }
        }
        JourneyLeg::Transfer(transfer) => {
            let origin_crs = crs_for_tiploc(interchange, &transfer.from_tiploc);
            let destination_crs = crs_for_tiploc(interchange, &transfer.to_tiploc);
            let link = origin_crs
                .as_deref()
                .zip(destination_crs.as_deref())
                .and_then(|(from, to)| {
                    crate::data::planner_operators::transfer_link(
                        interchange,
                        from,
                        to,
                        &transfer.mode,
                        transfer.minutes,
                    )
                });
            PlannedLeg::Transfer {
                operator: link.and_then(|link| link.operator.code()),
                estimated_walk: link.is_some_and(schedule_query::FixedLink::is_stand_in),
                mode: transfer.mode.clone(),
                origin_crs,
                destination_crs,
                minutes: transfer.minutes,
                line: None,
                origin_stop: None,
                destination_stop: None,
                access: None,
                transit_walk: None,
                station_walks: None,
            }
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a journey has a handful of legs and rounds"
)]
fn train_leg_count(legs: &[JourneyLeg]) -> u32 {
    legs.iter()
        .filter(|leg| matches!(leg, JourneyLeg::Train(_)))
        .count() as u32
}

/// One origin->destination segment (either the whole trip, when there are
/// no waypoints, or one hop of a multi-waypoint chain). `results` is
/// `"fastest"` (CSA, Phase 3) or `"options"` (RAPTOR, Phase 4) -- validated
/// by the caller (`routes::trips`) before this is ever called; this
/// function assumes it is already one of exactly those two strings.
///
/// `max_changes` is the interchange cap in effect for this request
/// ([`default_max_changes_setting`] unless the caller asked otherwise; the route
/// bounds it to at most [`MAX_CHANGES_LIMIT`]). Only `options` enforces it
/// as a hard limit: it drops every itinerary over the cap (and sizes
/// RAPTOR's rounds from it, see [`max_rounds`]), reporting via the returned
/// `bool` (`cappedByMaxChanges`) when a strictly faster over-cap itinerary
/// was dropped. `fastest` does NOT enforce it: CSA always returns the
/// earliest-arrival itinerary, even one needing more changes than the cap,
/// and only flags that via `exceeds_recommended_changes`
/// (`exceedsRecommendedChanges`); its returned `bool` is always `false`.
///
/// Returns `Ok(itineraries)` -- possibly empty, meaning "no itinerary was
/// found" (in `options` mode, "none within the cap"; a real, distinct
/// outcome from an error, see this plan's Review Focus) -- or
/// `Err(message)` for a caller-facing validation problem (an unresolvable
/// CRS).
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is an independent input from the single caller; a struct would only wrap them"
)]
pub fn plan_segment(
    connections: &[schedule_query::Connection],
    interchange: &InterchangeData,
    date: NaiveDate,
    origin_crs: &str,
    destination_crs: &str,
    departure_after: NaiveTime,
    results: &str,
    max_changes: u32,
) -> Result<(Vec<PlannedItinerary>, bool), String> {
    plan_segment_from_min(
        connections,
        interchange,
        date,
        origin_crs,
        destination_crs,
        clock_minutes(departure_after),
        results,
        max_changes,
        None,
    )
}

fn clock_minutes(time: NaiveTime) -> u32 {
    use chrono::Timelike;
    time.num_seconds_from_midnight() / 60
}

/// The CRS -> `TIPLOC` resolution [`plan_segment`] starts with, factored out
/// so [`plan_via_waypoints`] can still validate a segment it has no reason
/// to search (see there).
fn resolve_segment_tiplocs(
    interchange: &InterchangeData,
    origin_crs: &str,
    destination_crs: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    let lookup = |code: &str| {
        interchange
            .crs_to_tiplocs
            .get(&common::location_naming::normalize_location_code(code))
            .cloned()
            .unwrap_or_default()
    };
    let from_tiplocs = lookup(origin_crs);
    let to_tiplocs = lookup(destination_crs);
    if from_tiplocs.is_empty() {
        return Err(format!("'{origin_crs}' is not a recognised station code"));
    }
    if to_tiplocs.is_empty() {
        return Err(format!(
            "'{destination_crs}' is not a recognised station code"
        ));
    }
    Ok((from_tiplocs, to_tiplocs))
}

/// [`plan_segment`] with the departure bound as raw minutes from
/// service-day midnight, which may exceed 1440: a chained waypoint segment
/// can become ready after midnight, and the day's connections graph already
/// carries a late service's post-midnight calls at `1440 + ...` (see
/// `schedule_query::Connection::departure_min`).
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is an independent input from the single caller; a struct would only wrap them"
)]
pub fn plan_segment_from_min(
    connections: &[schedule_query::Connection],
    interchange: &InterchangeData,
    date: NaiveDate,
    origin_crs: &str,
    destination_crs: &str,
    departure_min: u32,
    results: &str,
    max_changes: u32,
    overlay: Option<&trip_planner::ConnectionOverlay>,
) -> Result<(Vec<PlannedItinerary>, bool), String> {
    SegmentSearch {
        series: None,
        count: None,
        prefer: None,
        connections,
        interchange,
        date,
        results,
        max_changes,
        overlay,
        restrictions: None,
        alternatives: false,
    }
    .search(
        origin_crs,
        destination_crs,
        TimeBound::DepartAfter(departure_min),
    )
}

/// Which end of a segment (or trip) the caller's time pins, in minutes from
/// service-day midnight (may exceed 1440).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeBound {
    /// `departAfter`: leave no earlier than this.
    DepartAfter(u32),
    /// `arriveBy`: arrive no later than this; the latest-departing
    /// itineraries that do are wanted.
    ArriveBy(u32),
}

impl TimeBound {
    /// The same moment on the next service date's clock (a day less;
    /// `acrossMidnight`, 2026-10-20). Saturates at 00:00.
    #[must_use]
    pub fn a_day_earlier(self) -> Self {
        match self {
            Self::DepartAfter(m) => Self::DepartAfter(m.saturating_sub(1440)),
            Self::ArriveBy(m) => Self::ArriveBy(m.saturating_sub(1440)),
        }
    }
}

/// Everything one segment search needs besides its endpoints and time.
/// The most direct trains one `direct` search lists (`/Trips/plan`'s
/// `count` ceiling).
pub const DIRECT_TRAINS_LIMIT: usize = 8;

#[derive(Clone, Copy)]
pub struct SegmentSearch<'a> {
    pub connections: &'a [schedule_query::Connection],
    pub interchange: &'a InterchangeData,
    pub date: NaiveDate,
    /// `"fastest"` or `"options"` -- see [`plan_segment`] -- or, for one
    /// segment with no vias, `"direct"`: every direct train (DS-398).
    pub results: &'a str,
    pub max_changes: u32,
    pub overlay: Option<&'a trip_planner::ConnectionOverlay>,
    /// `avoid`/`avoidStop`/`avoidChange`, see [`build_restrictions`].
    pub restrictions: Option<&'a Restrictions>,
    /// `options` only: add alternative routes to the Pareto set
    /// (`trip_planner::options`, DS-196). `false` keeps the bare set.
    pub alternatives: bool,
    /// `?preferOperator=` (2026-10-31), `options` only: add the best route
    /// on only these operators, labelled ([`Prefer`]).
    pub prefer: Option<&'a Prefer>,
    /// One of the searches of `results=departures`; `None` for any other.
    pub series: Option<SeriesSearch>,
    /// `options` with [`Self::alternatives`] only: how many options to look
    /// for, and until when (`trip_planner::compare`, DS-1223). `None` for as
    /// many as differ.
    pub count: Option<super::trip_plan_compare::Pass<'a>>,
}

/// What a search of a series (`trip_planner::departures`) does differently:
/// `options` looks no further than `within` says and waits for a link that isn't running
/// (`trip_planner::raptor_search_waiting`); `direct` has no
/// [`DIRECT_TRAINS_LIMIT`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SeriesSearch {
    pub within: trip_planner::Within,
}

/// The latest departures with at most 1, 2, ... `rounds` trains, as
/// `trip_planner::latest_departures_by_trips` or a series' own.
fn latest_departures(
    search: &SegmentSearch<'_>,
    options: &ArriveByOptions<'_>,
) -> Vec<Option<u32>> {
    let rounds = max_rounds(search.max_changes);
    let (overlay, restrictions) = (search.overlay, search.restrictions);
    search.pareto(|| match search.series {
        None => trip_planner::latest_departures_by_trips(options, overlay, restrictions, rounds),
        Some(series) => trip_planner::latest_departures_by_trips_from(
            options,
            series.within.limit.unwrap_or(0),
            overlay,
            restrictions,
            rounds,
        ),
    })
}

/// A request's "prefer these operators" (planner operator filtering spec
/// 2026-10-31, §5.4): not a filter. After the options (and their
/// alternatives) are found, one more search with `rule` (only these
/// operators) runs. Its result is labelled `operatorOnly`: on a kept option
/// it equals, or added when it is within twice the alternatives' detour
/// allowance of the best option and within the change cap. `result` records
/// what happened, for the response's `preferOperatorResult`.
#[derive(Debug)]
pub struct Prefer {
    pub rule: trip_planner::OperatorRule,
    /// The codes as the label names them (request order, groups expanded).
    pub codes: Vec<String>,
    /// The best outcome of every search this request ran
    /// (`acrossMidnight` and the chained planner run several): see
    /// [`Self::outcome`]. Atomic so the planning thread can record it.
    result: std::sync::atomic::AtomicU8,
}

/// [`Prefer::outcome`]'s values, worst first.
const PREFER_OUTCOMES: [&str; 5] = ["none", "tooSlow", "noRoom", "labelled", "added"];

impl Prefer {
    #[must_use]
    pub fn new(rule: trip_planner::OperatorRule, codes: Vec<String>) -> Self {
        Self {
            rule,
            codes,
            result: std::sync::atomic::AtomicU8::new(0),
        }
    }

    /// Records `outcome` (one of [`PREFER_OUTCOMES`]), keeping the better of
    /// it and what is there.
    pub fn record(&self, outcome: &'static str) {
        let rank = PREFER_OUTCOMES
            .iter()
            .position(|known| *known == outcome)
            .map_or(0, |index| index + 1);
        self.result.fetch_max(
            u8::try_from(rank).unwrap_or(0),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// `added`, `labelled`, `noRoom`, `tooSlow` or `none` (the response's
    /// `preferOperatorResult`); `none` when no search ran.
    #[must_use]
    pub fn outcome(&self) -> &'static str {
        let rank = usize::from(self.result.load(std::sync::atomic::Ordering::Relaxed));
        PREFER_OUTCOMES[rank.saturating_sub(1)]
    }
}

impl SegmentSearch<'_> {
    /// The traveller's extra change minutes the searches carry (DS-798,
    /// in [`Self::restrictions`]); 0 for none.
    #[must_use]
    pub fn change_extra_minutes(&self) -> u32 {
        self.restrictions
            .map_or(0, Restrictions::change_extra_minutes)
    }

    /// One segment, `bound` either way. Returns the itineraries (possibly
    /// none) and `cappedByMaxChanges`, or `Err` for an unrecognised CRS.
    ///
    /// Arrive-by: `fastest` is the single latest-departing itinerary that
    /// arrives in time (earliest-arriving among those leaving then);
    /// `options` is, for each number of changes up to `max_changes`, the
    /// latest departure that makes it -- one itinerary per change count,
    /// fewest changes first, each departing strictly later than the one
    /// before (a later departure is the arrive-by analogue of an earlier
    /// arrival). `capped` when a later departure needing more changes exists.
    pub fn search(
        &self,
        origin_crs: &str,
        destination_crs: &str,
        bound: TimeBound,
    ) -> Result<(Vec<PlannedItinerary>, bool), String> {
        let (from_tiplocs, to_tiplocs) =
            resolve_segment_tiplocs(self.interchange, origin_crs, destination_crs)?;
        self.search_tiplocs(&from_tiplocs, &to_tiplocs, bound)
    }

    /// [`Self::search`] between resolved `TIPLOC` sets (either end may be an
    /// OR choice of stations, a group waypoint's).
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per mode, each short; splitting them would scatter the cap logic"
    )]
    pub fn search_tiplocs(
        &self,
        from_tiplocs: &[String],
        to_tiplocs: &[String],
        bound: TimeBound,
    ) -> Result<(Vec<PlannedItinerary>, bool), String> {
        match (self.results, bound) {
            // DS-398: every direct train (`trip_planner::direct`), up to
            // [`DIRECT_TRAINS_LIMIT`], in departure order; `/Trips/plan`'s
            // `direct=all` merges them with its fastest series.
            ("direct", _) => {
                let journeys = trip_planner::direct_journeys(
                    &trip_planner::DirectOptions {
                        connections: self.connections,
                        from_tiplocs,
                        to_tiplocs,
                    },
                    match bound {
                        TimeBound::DepartAfter(minutes) => {
                            trip_planner::DirectBound::DepartAfter(minutes)
                        }
                        TimeBound::ArriveBy(minutes) => {
                            trip_planner::DirectBound::ArriveBy(minutes)
                        }
                    },
                    if self.series.is_some() {
                        usize::MAX
                    } else {
                        DIRECT_TRAINS_LIMIT
                    },
                    self.overlay,
                    self.restrictions,
                );
                let itineraries = journeys
                    .iter()
                    .map(|journey| {
                        PlannedItinerary::from_legs(
                            &journey.legs,
                            journey.departure_min,
                            journey.arrival_min,
                            0,
                            Some(false),
                            self.date,
                            self.interchange,
                        )
                    })
                    .collect();
                Ok((itineraries, false))
            }
            ("fastest", _) => {
                let Some(journey) =
                    self.fastest(from_tiplocs, to_tiplocs, bound, self.restrictions)
                else {
                    return Ok((Vec::new(), false));
                };
                let change_count = train_leg_count(&journey.legs).saturating_sub(1);
                let itinerary = PlannedItinerary::from_legs(
                    &journey.legs,
                    journey.departure_min,
                    journey.arrival_min,
                    change_count,
                    // See this plan's Judgment Call 3: CSA has no cap of its
                    // own, so a genuinely-fastest answer that needs more than
                    // the requested cap is still returned, honestly flagged,
                    // not hidden.
                    Some(change_count > self.max_changes),
                    self.date,
                    self.interchange,
                );
                Ok((vec![itinerary], false))
            }
            ("options", TimeBound::DepartAfter(departure_min)) => {
                let raptor = if self.series.is_some() {
                    trip_planner::raptor_search_waiting
                } else {
                    trip_planner::raptor_search_restricted
                };
                let options = trip_planner::RaptorOptions {
                    connections: self.connections_to_search(),
                    interchange: self.interchange,
                    from_tiplocs,
                    to_tiplocs,
                    departure_min,
                    date: self.date,
                    max_rounds: max_rounds(self.max_changes),
                };
                let all: Vec<RaptorJourney> =
                    self.pareto(|| raptor(options, self.overlay, self.restrictions));
                let within_cap: Vec<RaptorJourney> = all
                    .iter()
                    .filter(|j| j.changes <= self.max_changes)
                    .cloned()
                    .collect();
                // Judgment Call 2: did the headroom round (`max_rounds`, one
                // past what `max_changes` alone needs) find something
                // strictly better than every within-cap entry? If so, the
                // cap genuinely bound the answer -- flagged honestly, not
                // silently swallowed.
                let best_within_cap = within_cap.iter().map(|j| j.arrival_min).min();
                let capped = all.iter().any(|j| {
                    j.changes > self.max_changes
                        && best_within_cap.is_none_or(|best| j.arrival_min < best)
                });
                let (choices, preferred) = self.diversify(
                    within_cap,
                    from_tiplocs,
                    to_tiplocs,
                    Direction::DepartAfter,
                    |restrictions, bound| {
                        trip_planner::scan_connections_restricted(
                            trip_planner::ScanOptions {
                                connections: self.connections,
                                interchange: self.interchange,
                                from_tiplocs,
                                to_tiplocs,
                                departure_min: bound.unwrap_or(departure_min),
                                date: self.date,
                            },
                            self.overlay,
                            Some(restrictions),
                        )
                        .map(RaptorJourney::from)
                    },
                );
                Ok((self.itineraries(&choices, preferred), capped))
            }
            ("options", TimeBound::ArriveBy(arrive_by_min)) => {
                let options = self.arrive_by_options(from_tiplocs, to_tiplocs, arrive_by_min);
                let latest = latest_departures(self, &options);
                // `latest[k - 1]` is the latest departure with at most `k`
                // trains; within the cap is `k <= max_changes + 1`.
                let (within, beyond) = latest.split_at((self.max_changes + 1) as usize);
                let best_within_cap = within.iter().flatten().max();
                let capped = beyond
                    .iter()
                    .flatten()
                    .any(|t| best_within_cap.is_none_or(|best| t > best));
                let build = if self.series.is_some() {
                    trip_planner::raptor_arrive_by_waiting
                } else {
                    trip_planner::raptor_arrive_by_from_latest
                };
                let journeys: Vec<RaptorJourney> =
                    build(&options, self.overlay, self.restrictions, within)
                        .into_iter()
                        .filter(|j| j.changes <= self.max_changes)
                        .collect();
                let (choices, preferred) = self.diversify(
                    journeys,
                    from_tiplocs,
                    to_tiplocs,
                    Direction::ArriveBy,
                    |restrictions, bound| {
                        trip_planner::scan_connections_arrive_by(
                            self.arrive_by_options(
                                from_tiplocs,
                                to_tiplocs,
                                bound.unwrap_or(arrive_by_min),
                            ),
                            self.overlay,
                            Some(restrictions),
                        )
                        .map(RaptorJourney::from)
                    },
                );
                Ok((self.itineraries(&choices, preferred), capped))
            }
            (results, _) => Err(format!(
                "results must be 'fastest' or 'options', not '{results}'"
            )),
        }
    }

    /// Runs the Pareto search itself, which need find nothing worse than a
    /// series says. What is looked for beside its answer may be.
    fn pareto<T>(&self, run: impl FnOnce() -> T) -> T {
        trip_planner::trim::worst(self.series.and_then(|series| series.within.worst), run)
    }

    /// The day's trains, up to a leave-after series' limit
    /// ([`SeriesSearch::within`]).
    fn connections_to_search(&self) -> &[schedule_query::Connection] {
        match self.series.and_then(|series| series.within.limit) {
            None => self.connections,
            Some(limit) => {
                let end = self
                    .connections
                    .partition_point(|c| c.departure_min < limit);
                &self.connections[..end]
            }
        }
    }

    fn itineraries(
        &self,
        choices: &[Choice<RaptorJourney>],
        preferred: Option<usize>,
    ) -> Vec<PlannedItinerary> {
        choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                let journey = &choice.journey;
                let mut itinerary = PlannedItinerary::from_legs(
                    &journey.legs,
                    journey.departure_min,
                    journey.arrival_min,
                    journey.changes,
                    None,
                    self.date,
                    self.interchange,
                );
                itinerary.alternative = alternative_crs(choice, self.interchange);
                itinerary.operator_only = preferred == Some(index);
                itinerary
            })
            .collect()
    }

    /// `base` plus, when [`Self::alternatives`] is on, the alternative
    /// routes `search` finds under `trip_planner::options`' bans. `ends`
    /// (the segment's ends, waypoints and vias) are never banned.
    fn diversify<J: OptionJourney + Clone>(
        &self,
        base: Vec<J>,
        from_tiplocs: &[String],
        to_tiplocs: &[String],
        direction: Direction,
        search: impl FnMut(&Restrictions, Option<u32>) -> Option<J>,
    ) -> (Vec<Choice<J>>, Option<usize>) {
        let protected = from_tiplocs.iter().chain(to_tiplocs).cloned().collect();
        diversify_with(self, base, protected, direction, search)
    }

    fn arrive_by_options<'b>(
        &'b self,
        from_tiplocs: &'b [String],
        to_tiplocs: &'b [String],
        arrive_by_min: u32,
    ) -> ArriveByOptions<'b> {
        ArriveByOptions {
            connections: self.connections,
            interchange: self.interchange,
            from_tiplocs,
            waypoints: &[],
            to_tiplocs,
            vias: None,
            arrive_by_min,
            date: self.date,
        }
    }

    /// The single CSA journey for `bound` under `restrictions`.
    fn fastest(
        &self,
        from_tiplocs: &[String],
        to_tiplocs: &[String],
        bound: TimeBound,
        restrictions: Option<&Restrictions>,
    ) -> Option<trip_planner::Journey> {
        match bound {
            TimeBound::DepartAfter(departure_min) => trip_planner::scan_connections_restricted(
                trip_planner::ScanOptions {
                    connections: self.connections,
                    interchange: self.interchange,
                    from_tiplocs,
                    to_tiplocs,
                    departure_min,
                    date: self.date,
                },
                self.overlay,
                restrictions,
            ),
            TimeBound::ArriveBy(arrive_by_min) => trip_planner::scan_connections_arrive_by(
                self.arrive_by_options(from_tiplocs, to_tiplocs, arrive_by_min),
                self.overlay,
                restrictions,
            ),
        }
    }
}

/// [`trip_planner::diversify`] for `search`'s mode, or `base` unchanged
/// when alternatives are off (`fastest` mode, `alternatives=false`, or a
/// journey re-plan), or [`trip_planner::compare`] when the request has a
/// `count`; then, with `?preferOperator=`, [`prefer_option`]. `run` searches
/// from the bound it is given, else the request's time. The
/// second value is the index of the `operatorOnly` choice, if any.
fn diversify_with<J: OptionJourney + Clone>(
    search: &SegmentSearch<'_>,
    base: Vec<J>,
    protected: Vec<String>,
    direction: Direction,
    mut run: impl FnMut(&Restrictions, Option<u32>) -> Option<J>,
) -> (Vec<Choice<J>>, Option<usize>) {
    let mut run = |restrictions: &Restrictions, bound: Option<u32>| {
        let gone = search.count.is_some_and(|pass| pass.cancelled());
        if gone { None } else { run(restrictions, bound) }
    };
    let choices = if !search.alternatives || search.results != "options" {
        base.into_iter()
            .map(|journey| Choice {
                journey,
                alternative: None,
            })
            .collect()
    } else {
        let options = DiversifyOptions {
            connections: search.connections,
            interchange: search.interchange,
            restrictions: search.restrictions,
            protected,
            direction,
            max_changes: search.max_changes,
        };
        match search.count {
            Some(pass) => {
                let asked = CompareOptions {
                    count: pass.count(),
                    until: pass.until,
                    stopped: &|| pass.stopped(),
                };
                let found = trip_planner::compare(base, &options, asked, &mut run);
                pass.finished(found.len());
                found
            }
            None => trip_planner::diversify(base, &options, |bans| run(bans, None)),
        }
    };
    match search.prefer.filter(|_| search.results == "options") {
        Some(prefer) => prefer_option(search, prefer, choices, direction, |only| run(only, None)),
        None => (choices, None),
    }
}

/// The train UIDs a journey rides, in order: what tells two journeys
/// apart for [`prefer_option`].
fn ridden_uids<J: OptionJourney>(journey: &J) -> Vec<&str> {
    journey
        .all_legs()
        .into_iter()
        .filter_map(|leg| match leg {
            JourneyLeg::Train(train) => Some(train.uid.as_str()),
            JourneyLeg::Transfer(_) => None,
        })
        .collect()
}

/// `?preferOperator=` (spec 2026-10-31 §5.4): one search under the request's
/// restrictions plus "only these operators" (`run`, the alternatives' own
/// search). A result already among `choices` is labelled there; otherwise it
/// is added when it arrives (arrive-by: leaves) within twice the
/// alternatives' detour allowance of the best choice, takes at most that
/// much longer, and keeps to the change cap, replacing the last alternative
/// when the list is full. With a `count` that the Pareto set fills, there is no
/// room for it. Records the outcome on `prefer`.
fn prefer_option<J: OptionJourney>(
    search: &SegmentSearch<'_>,
    prefer: &Prefer,
    mut choices: Vec<Choice<J>>,
    direction: Direction,
    mut run: impl FnMut(&Restrictions) -> Option<J>,
) -> (Vec<Choice<J>>, Option<usize>) {
    let restrictions = search
        .restrictions
        .cloned()
        .unwrap_or_default()
        .with_operator_rule(prefer.rule.clone());
    let Some(found) = run(&restrictions) else {
        prefer.record("none");
        return (choices, None);
    };
    let uids = ridden_uids(&found);
    if let Some(index) = choices.iter().position(|choice| {
        choice.journey.departure_min() == found.departure_min()
            && choice.journey.arrival_min() == found.arrival_min()
            && ridden_uids(&choice.journey) == uids
    }) {
        prefer.record("labelled");
        return (choices, Some(index));
    }
    let best = choices.iter().min_by_key(|choice| {
        trip_planner::options::rank(
            direction,
            choice.journey.departure_min(),
            choice.journey.arrival_min(),
            choice.journey.changes(),
        )
    });
    let within = best.is_none_or(|best| {
        let (departure, arrival) = (best.journey.departure_min(), best.journey.arrival_min());
        let duration = arrival.saturating_sub(departure);
        let allowance = 2 * trip_planner::options::allowance_minutes(duration);
        let found_duration = found.arrival_min().saturating_sub(found.departure_min());
        let on_time = match direction {
            Direction::DepartAfter => found.arrival_min() <= arrival + allowance,
            Direction::ArriveBy => found.departure_min() + allowance >= departure,
        };
        on_time && found_duration <= duration + allowance
    }) && found.changes() <= search.max_changes;
    if !within {
        prefer.record("tooSlow");
        return (choices, None);
    }
    let added = Choice {
        journey: found,
        alternative: None,
    };
    let most = search
        .count
        .map_or(trip_planner::options::MAX_OPTIONS, |pass| pass.count());
    let index = if choices.len() < most {
        choices.push(added);
        choices.len() - 1
    } else {
        let last_alternative = choices
            .iter()
            .rposition(|choice| choice.alternative.is_some())
            // With a `count`, the Pareto set is never cut.
            .or_else(|| search.count.is_none().then(|| choices.len() - 1));
        let Some(last) = last_alternative else {
            prefer.record("noRoom");
            return (choices, None);
        };
        choices[last] = added;
        last
    };
    prefer.record("added");
    (choices, Some(index))
}

/// [`PlannedItinerary::alternative`] for `choice`: its distinguishing
/// station as a CRS.
fn alternative_crs<J>(
    choice: &Choice<J>,
    interchange: &InterchangeData,
) -> Option<AlternativeRoute> {
    choice
        .alternative
        .as_ref()
        .map(|alternative| AlternativeRoute {
            kind: alternative.kind,
            via_crs: alternative
                .via_tiploc
                .as_deref()
                .and_then(|tiploc| crs_for_tiploc(interchange, tiploc)),
        })
}

/// Why a segment has no itineraries -- served as the segment's
/// `noResultReason` (absent when it has some). Adapted from `train-mcp`'s
/// `ConstraintFailure` (`src/timetable/plan/constraints.ts`): "no journey
/// found" is nearly useless once several constraints are in play, so this
/// names the one that made the query infeasible.
///
/// `constraint` is one of:
///
/// - `maxChanges` (`results=options`): itineraries exist, but every one
///   needs more changes than the cap;
/// - `avoid`, `avoidStop`, `avoidChange`: an itinerary exists without that
///   list (`values`), none with it;
/// - `avoidCombined`: one exists without the avoid lists, but dropping any
///   single list is not enough (`values` is every avoided code);
/// - `via` (2026-10-06): one exists without the pass-through vias; `values`
///   is the single via whose removal alone is enough, or every via when no
///   single one is (every segment carries it);
/// - `departAfter` / `arriveBy`: nothing leaves late enough / arrives early
///   enough (`values` is the time, `HH:MM`), though something runs that day;
/// - `noRoute`: nothing reaches the destination that service day at all
///   (under the avoid lists, if any);
/// - `previousSegment` / `nextSegment`: a waypoint segment that was not
///   searched, because the one it chains from found nothing;
/// - `operator` / `avoidOperator` (2026-10-31, `?operator=` /
///   `?avoidOperator=`): an itinerary exists without the operator filter,
///   none with it (`values` is the filter's codes; `linkOperators` names
///   the operators whose links or connecting rides, rather than trains,
///   the route needs). `operator` also when none of the chosen operators
///   runs that day. A filter that only fails together with the avoid lists
///   is `avoidCombined`, its `values` then holding the operator codes too.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct NoResultReason {
    #[ts(as = "crate::ts_values::NoResultConstraint")]
    pub constraint: &'static str,
    pub values: Vec<String>,
    pub message: String,
    /// `operator` / `avoidOperator` only (2026-10-31): the operators whose
    /// links or connecting rides, not trains, made the difference (`["LT"]`:
    /// crossing London needs the Tube). Absent otherwise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub link_operators: Vec<String>,
}

/// One resolved leg of a multi-waypoint plan -- `origin`/`destination` name
/// which CRS pair this segment was for, so a caller can report exactly
/// which segment failed (this plan's own Review Focus).
#[derive(Debug, Clone)]
pub struct SegmentResult {
    pub origin_crs: String,
    pub destination_crs: String,
    pub itineraries: Vec<PlannedItinerary>,
    pub capped_by_max_changes: bool,
    /// Depart-after requests: minutes from service-day midnight this segment
    /// was searched from -- the caller's `departAfter` for the first
    /// segment, the previous segment's earliest arrival (its live arrival,
    /// when the live overlay applied) plus the waypoint's minimum change
    /// time for every later one, `None` when the previous
    /// segment found nothing to chain from (so this one was not searched).
    /// May exceed 1440. Always `None` for an arrive-by request.
    pub depart_after_min: Option<u32>,
    /// Arrive-by requests: the latest arrival this segment was searched for
    /// -- the caller's `arriveBy` for the last segment, the next segment's
    /// latest departure less the waypoint's minimum change time for earlier
    /// ones ([`chain_deadline_min`]), `None` when the next segment found
    /// nothing. Always `None` for a depart-after request.
    pub arrive_by_min: Option<u32>,
    /// Set only when `itineraries` is empty -- see [`NoResultReason`].
    pub no_result_reason: Option<NoResultReason>,
    /// `results=departures` only, on the first segment: where its searches
    /// stopped (`data::trip_plan_departures`). Set, it also says that they
    /// waited for links ([`waits_for_links`]).
    pub reached: Option<Reached>,
}

/// Where a `results=departures` plan's searches stopped: see
/// `trip_planner::Departures`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reached {
    /// Minutes from service-day midnight to search on from, `None` when
    /// nothing is left.
    pub next: Option<u32>,
    pub cut_short: bool,
}

/// Change time used when chaining a waypoint whose own minimum change time
/// is the `NoInterchange` sentinel: the traveller explicitly asked to stop
/// there, so the station's "never change here" marker (the coach-stand
/// sentinels) says nothing about how long they need -- use the same 5-minute
/// default `schedule_query::minimum_change_time` gives a `TIPLOC` with no MSN
/// record at all.
const WAYPOINT_FALLBACK_CHANGE_MINUTES: u32 = 5;

/// The minimum change time a waypoint chain charges at `tiploc`, plus the
/// traveller's `extra` change minutes (DS-798, 0 for none) -- the same
/// figure the CSA/RAPTOR searches charge for an ordinary change there
/// (`trip_planner::Restrictions::with_change_extra_minutes`).
fn waypoint_change_minutes(interchange: &InterchangeData, tiploc: Option<&str>, extra: u32) -> u32 {
    extra
        + tiploc.map_or(WAYPOINT_FALLBACK_CHANGE_MINUTES, |tiploc| {
            match schedule_query::minimum_change_time(interchange, tiploc) {
                schedule_query::ChangeTime::Finite(minutes) => minutes,
                schedule_query::ChangeTime::NoInterchange => WAYPOINT_FALLBACK_CHANGE_MINUTES,
            }
        })
}

/// When the traveller can leave the waypoint `itinerary` arrives at: its
/// arrival plus the change time at the `TIPLOC` it arrives at.
fn ready_after(itinerary: &PlannedItinerary, interchange: &InterchangeData, extra: u32) -> u32 {
    itinerary.arrival_min
        + waypoint_change_minutes(interchange, itinerary.arrival_tiploc.as_deref(), extra)
}

/// The earliest a segment following `itineraries` can start: the earliest
/// ready time over every itinerary offered for the previous segment (in
/// `options` mode several are; any of them is a valid choice, and searching
/// from the earliest keeps every onward option reachable from at least one
/// of them). `None` when the previous segment found nothing.
pub fn chain_ready_min(
    itineraries: &[PlannedItinerary],
    interchange: &InterchangeData,
    extra: u32,
) -> Option<u32> {
    itineraries
        .iter()
        .map(|itinerary| ready_after(itinerary, interchange, extra))
        .min()
}

/// The arrive-by mirror of [`chain_ready_min`]: the latest a segment
/// PRECEDING `itineraries` may arrive at the waypoint -- the latest
/// departure among them, less the minimum change time at the `TIPLOC` it
/// leaves from (searching to the latest keeps every one of them reachable
/// from at least one earlier option). `None` when that segment found
/// nothing.
pub fn chain_deadline_min(
    itineraries: &[PlannedItinerary],
    interchange: &InterchangeData,
    extra: u32,
) -> Option<u32> {
    itineraries
        .iter()
        .filter_map(|itinerary| {
            itinerary.departure_min.checked_sub(waypoint_change_minutes(
                interchange,
                itinerary.departure_tiploc.as_deref(),
                extra,
            ))
        })
        .max()
}

/// Solves `origin -> waypoints[0] -> waypoints[1] -> ... -> destination` as
/// independent segments (design spec §4: ordered, not a traveling-salesman
/// problem -- see this plan's Judgment Call 4), concatenating each
/// segment's own result rather than re-optimising across the whole trip.
/// `departure_after` applies to the FIRST segment; each later segment
/// searches from the previous segment's earliest arrival plus the minimum
/// change time at the `TIPLOC` it arrives at ([`chain_ready_min`]). Until
/// 2026-09-28 later segments searched from `00:00`, so an onward train that
/// left before the traveller even reached the waypoint could be offered.
///
/// Day rollover: the ready time is carried as raw minutes and may pass
/// 1440, and the search then only sees this service date's own
/// post-midnight calls (the only ones in the date's graph). A chain that
/// runs past the last of those finds nothing for the later segment -- an
/// honest empty result, not a silent jump to the next service date.
///
/// When a segment finds nothing, every later segment is still CRS-validated
/// (so a bad code is still a 400 naming its segment) but not searched: there
/// is no arrival to chain from, and searching from `00:00` would reintroduce
/// the bug above. Those segments come back with no itineraries and
/// `depart_after_min: None`.
///
/// [`plan_trip`] is the general form (arrive-by, avoid lists).
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is an independent input from the single caller; a struct would only wrap them"
)]
pub fn plan_via_waypoints(
    connections: &[schedule_query::Connection],
    interchange: &InterchangeData,
    date: NaiveDate,
    origin_crs: &str,
    waypoints: &[String],
    destination_crs: &str,
    departure_after: NaiveTime,
    results: &str,
    max_changes: u32,
) -> Result<Vec<SegmentResult>, String> {
    plan_via_waypoints_with_overlay(
        connections,
        interchange,
        date,
        origin_crs,
        waypoints,
        destination_crs,
        departure_after,
        results,
        max_changes,
        None,
    )
}

/// [`plan_via_waypoints`] over the day graph with `overlay`'s trains
/// replaced (the `/Trips/plan` live overlay, `data::trip_plan_live`).
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is an independent input from the single caller; a struct would only wrap them"
)]
pub fn plan_via_waypoints_with_overlay(
    connections: &[schedule_query::Connection],
    interchange: &InterchangeData,
    date: NaiveDate,
    origin_crs: &str,
    waypoints: &[String],
    destination_crs: &str,
    departure_after: NaiveTime,
    results: &str,
    max_changes: u32,
    overlay: Option<&trip_planner::ConnectionOverlay>,
) -> Result<Vec<SegmentResult>, String> {
    plan_chained(&TripPlanInput {
        search: SegmentSearch {
            series: None,
            count: None,
            prefer: None,
            connections,
            interchange,
            date,
            results,
            max_changes,
            overlay,
            restrictions: None,
            alternatives: false,
        },
        passes: None,
        avoid: &AvoidLists::default(),
        origin_crs,
        waypoints,
        waypoint_codes: None,
        destination_crs,
        vias: &[],
        via_search: None,
        time: TimeBound::DepartAfter(clock_minutes(departure_after)),
    })
}

/// The station lists of `?avoid=`, `?avoidStop=` and `?avoidChange=`, as
/// the caller named them (CRS codes). See [`build_restrictions`] for what
/// each means.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvoidLists {
    pub avoid: Vec<String>,
    pub avoid_stop: Vec<String>,
    pub avoid_change: Vec<String>,
}

impl AvoidLists {
    pub fn is_empty(&self) -> bool {
        self.avoid.is_empty() && self.avoid_stop.is_empty() && self.avoid_change.is_empty()
    }

    /// `(wire name, codes)` for every list, in a fixed order.
    pub fn lists(&self) -> [(&'static str, &[String]); 3] {
        [
            ("avoid", &self.avoid),
            ("avoidStop", &self.avoid_stop),
            ("avoidChange", &self.avoid_change),
        ]
    }

    fn without(&self, name: &str) -> Self {
        let mut copy = self.clone();
        match name {
            "avoid" => copy.avoid.clear(),
            "avoidStop" => copy.avoid_stop.clear(),
            _ => copy.avoid_change.clear(),
        }
        copy
    }

    /// Every code in every list, in order, deduplicated.
    fn all_codes(&self) -> Vec<String> {
        let mut codes: Vec<String> = Vec::new();
        for (_, list) in self.lists() {
            for code in list {
                if !codes.contains(code) {
                    codes.push(code.clone());
                }
            }
        }
        codes
    }
}

/// "avoiding BHM, CRE" etc. -- how a message describes one list.
fn describe_list(name: &str, codes: &[String]) -> String {
    let codes = codes.join(", ");
    match name {
        "avoid" => format!("avoiding {codes} (not even passing through)"),
        "avoidStop" => format!("not calling at {codes}"),
        _ => format!("not changing at {codes}"),
    }
}

/// The search restrictions `lists` expand to, or `None` when every list is
/// empty. `Err` names an unrecognised code.
///
/// - `avoid` (as in `train-mcp`): never ride a train that calls at OR runs
///   through the station, and never board, alight or walk there. Needs
///   `passes` (the day's [`schedule_query::PassIndex`]) to see the trains
///   that run through without calling.
/// - `avoidStop` (as in `train-mcp`): never ride a train that calls there
///   (running through without stopping is fine), never board, alight or
///   walk there.
/// - `avoidChange` (Distant Signal's own, the loosest): never board, alight,
///   change or walk there; staying aboard a train that calls there is fine.
///
/// Every CRS code covers all of its `TIPLOCs`.
pub fn build_restrictions(
    connections: &[schedule_query::Connection],
    interchange: &InterchangeData,
    passes: Option<&schedule_query::PassIndex>,
    lists: &AvoidLists,
) -> Result<Option<Restrictions>, String> {
    use std::collections::{HashMap, HashSet};

    if lists.is_empty() {
        return Ok(None);
    }
    let tiplocs_of = |name: &str, codes: &[String]| -> Result<Vec<String>, String> {
        let mut tiplocs = Vec::new();
        for code in codes {
            match interchange.crs_to_tiplocs.get(code) {
                Some(found) if !found.is_empty() => tiplocs.extend(found.iter().cloned()),
                _ => {
                    return Err(format!("{name}: '{code}' is not a recognised station code"));
                }
            }
        }
        Ok(tiplocs)
    };
    let avoid = tiplocs_of("avoid", &lists.avoid)?;
    let avoid_stop = tiplocs_of("avoidStop", &lists.avoid_stop)?;
    let avoid_change = tiplocs_of("avoidChange", &lists.avoid_change)?;

    // Trains that run through an `avoid` station without calling: every one
    // of their base connections in order, the spanning ones blocked.
    let mut pass_legs: HashMap<String, Vec<trip_planner::PassLeg>> = HashMap::new();
    if let Some(passes) = passes
        && !avoid.is_empty()
    {
        let blocked: HashSet<usize> = avoid
            .iter()
            .flat_map(|tiploc| passes.connections_passing(tiploc))
            .map(|index| index as usize)
            .collect();
        let uids: HashSet<&str> = blocked
            .iter()
            .filter_map(|&index| connections.get(index))
            .map(|c| c.uid.as_str())
            .collect();
        if !uids.is_empty() {
            for (index, connection) in connections.iter().enumerate() {
                if uids.contains(connection.uid.as_str()) {
                    pass_legs
                        .entry(connection.uid.to_string())
                        .or_default()
                        .push(trip_planner::PassLeg {
                            from_tiploc: connection.from_tiploc.to_string(),
                            to_tiploc: connection.to_tiploc.to_string(),
                            blocked: blocked.contains(&index),
                        });
                }
            }
        }
    }

    let no_call: Vec<String> = avoid.iter().chain(&avoid_stop).cloned().collect();
    Ok(Some(Restrictions::new(avoid_change, no_call, pass_legs)))
}

/// Which leg passed one via: served per journey as
/// `journeys[j].viaSatisfiedBy[k]` for the request's `via[k]`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct ViaSatisfied {
    /// The via, as requested (`KGX|EUS` or `group:LON` for an OR choice).
    pub crs: String,
    /// The station that satisfied it (2026-10-07): for an OR choice, the
    /// member the journey passed; otherwise the via itself. A CRS, or a
    /// `tiploc:` code for a bus stop or ferry terminal; `null` only if the
    /// `TIPLOC` has no code (not expected).
    pub matched_crs: Option<String>,
    /// Index into `segments` (the part of the journey).
    pub segment: usize,
    /// Index into that segment's `itineraries[j].legs`.
    pub leg: usize,
    /// `call` (the train called there: the traveller stayed aboard, boarded
    /// or alighted), `pass` (it ran through without calling, or past a
    /// call the live overlay cancelled) or `walk` (a transfer leg into it).
    #[ts(as = "crate::ts_values::ViaHow")]
    pub how: &'static str,
}

/// The pass-through vias `?via=` asks for, as the search state
/// ([`trip_planner::Vias`]), or `None` when there are none. `Err` names an
/// unrecognised code.
///
/// Every CRS code covers all of its `TIPLOCs`. A via is passed by a train
/// that calls there or runs through it; running through is only visible
/// where `passes` (the day's [`schedule_query::PassIndex`]) has a row, and
/// CIF records one only at a timing point -- so at a station that is not a
/// timing point, only a call (or a change or walk there) satisfies the via.
/// Every train that calls at or passes a via gets its base connections as
/// [`trip_planner::PassSpan`]s, so a live replacement over a cancelled call
/// there still counts as passing it.
///
/// `vias[v]` is via `v`'s station codes (2026-10-07): one for a plain via,
/// several for an OR choice (`KGX|EUS`, `group:LON`; see
/// [`crate::data::station_groups`]), which is passed by ANY of them. Its
/// targets are the union of their `TIPLOCs`, so it is still one via (one
/// step of progress) to the search.
pub fn build_vias(
    connections: &[schedule_query::Connection],
    interchange: &InterchangeData,
    passes: Option<&schedule_query::PassIndex>,
    vias: &[Vec<String>],
) -> Result<Option<trip_planner::Vias>, String> {
    use std::collections::{HashMap, HashSet};

    if vias.is_empty() {
        return Ok(None);
    }
    let mut targets: Vec<Vec<String>> = Vec::with_capacity(vias.len());
    for codes in vias {
        let mut tiplocs: Vec<String> = Vec::new();
        for code in codes {
            match interchange.crs_to_tiplocs.get(code) {
                Some(found) if !found.is_empty() => tiplocs.extend(found.iter().cloned()),
                _ => {
                    return Err(format!("via: '{code}' is not a recognised station code"));
                }
            }
        }
        targets.push(tiplocs);
    }
    let all: HashSet<&str> = targets
        .iter()
        .flatten()
        .map(|t| schedule_query::normalize_tiploc(t))
        .collect();
    // Per connection index, the via TIPLOCs it runs through, by position.
    let mut passed_by: HashMap<usize, Vec<(u16, &str)>> = HashMap::new();
    if let Some(passes) = passes {
        for &tiploc in &all {
            for row in passes.passes_at(tiploc) {
                passed_by
                    .entry(row.connection as usize)
                    .or_default()
                    .push((row.position, tiploc));
            }
        }
    }
    let mut uids: HashSet<&str> = passed_by
        .keys()
        .filter_map(|&index| connections.get(index))
        .map(|c| c.uid.as_str())
        .collect();
    for connection in connections {
        if all.contains(schedule_query::normalize_tiploc(&connection.from_tiploc))
            || all.contains(schedule_query::normalize_tiploc(&connection.to_tiploc))
        {
            uids.insert(connection.uid.as_str());
        }
    }
    let mut spans: HashMap<String, Vec<trip_planner::PassSpan>> = HashMap::new();
    for (index, connection) in connections.iter().enumerate() {
        if !uids.contains(connection.uid.as_str()) {
            continue;
        }
        let mut ordered = passed_by.get(&index).cloned().unwrap_or_default();
        ordered.sort_unstable();
        spans
            .entry(connection.uid.to_string())
            .or_default()
            .push(trip_planner::PassSpan {
                from_tiploc: connection.from_tiploc.to_string(),
                to_tiploc: connection.to_tiploc.to_string(),
                departure_min: connection.departure_min,
                passed: ordered.into_iter().map(|(_, t)| t.to_string()).collect(),
            });
    }
    Ok(Some(trip_planner::Vias::new(&targets, spans)))
}

/// Everything [`plan_trip`] needs.
#[derive(Clone, Copy)]
pub struct TripPlanInput<'a> {
    /// `search.restrictions` must be [`build_restrictions`] of `avoid`.
    pub search: SegmentSearch<'a>,
    /// The day's pass index, for `avoid` -- and for rebuilding the
    /// restrictions without one list when explaining an empty segment.
    pub passes: Option<&'a schedule_query::PassIndex>,
    pub avoid: &'a AvoidLists,
    pub origin_crs: &'a str,
    /// Each waypoint's label: its CRS, or for an OR choice (2026-10-07)
    /// its label as applied (`KGX|EUS`, `group:LON`), which is what the
    /// segments are then named by.
    pub waypoints: &'a [String],
    /// Each waypoint's station codes, aligned with `waypoints` (2026-10-07):
    /// several for an OR choice, which is satisfied by stopping at ANY of
    /// them. `None`: every waypoint is the one station its label names.
    pub waypoint_codes: Option<&'a [Vec<String>]>,
    pub destination_crs: &'a str,
    /// `?via=`: CRS codes to pass through, in order.
    pub vias: &'a [String],
    /// [`build_vias`] of `vias` (`None` when there are none).
    pub via_search: Option<&'a trip_planner::Vias>,
    /// Applies to the first segment (`DepartAfter`) or the last
    /// (`ArriveBy`); the others are chained from their neighbour.
    pub time: TimeBound,
}

impl TripPlanInput<'_> {
    /// The stations of waypoint `index`, when it is an OR choice
    /// (2026-10-07); `None` for a single station.
    fn waypoint_choice(&self, index: usize) -> Option<&[String]> {
        waypoint_choice(self.waypoints, self.waypoint_codes, index)
    }

    /// Every `TIPLOC` of one segment end: the origin, the destination or a
    /// waypoint's label (an OR choice's being the union of its stations').
    fn stop_tiplocs(&self, stop: &str) -> Result<Vec<String>, String> {
        let choice = self
            .waypoints
            .iter()
            .position(|label| label == stop)
            .and_then(|index| self.waypoint_choice(index));
        let Some(codes) = choice else {
            return resolve_code_tiplocs(self.search.interchange, stop);
        };
        let mut tiplocs = Vec::new();
        for code in codes {
            tiplocs.extend(resolve_code_tiplocs(self.search.interchange, code)?);
        }
        Ok(tiplocs)
    }

    /// [`resolve_segment_tiplocs`], for ends that may be OR choices.
    pub(super) fn segment_tiplocs(
        &self,
        from: &str,
        to: &str,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        Ok((self.stop_tiplocs(from)?, self.stop_tiplocs(to)?))
    }
}

/// See [`TripPlanInput::waypoint_choice`]: an entry is a choice when its
/// codes are not just its label (several stations, or one left of a group
/// whose other members were dropped).
fn waypoint_choice<'c>(
    labels: &[String],
    codes: Option<&'c [Vec<String>]>,
    index: usize,
) -> Option<&'c [String]> {
    let codes = codes?.get(index)?;
    let label = labels.get(index)?;
    (codes.len() != 1 || codes[0] != *label).then_some(codes.as_slice())
}

/// The waypoints an END of the trip satisfies (2026-10-07, the DS-MCP's
/// decision): an OR-choice FIRST waypoint with the origin among its
/// stations is satisfied there (every journey starts there), and an
/// OR-choice LAST waypoint with the destination among them is satisfied
/// there. Those are not searched for and get no segment. `(first, last)`:
/// the index of each, if any. Any other member equal to an end (a choice
/// that is not first or last) is an ordinary stop: the journey must come
/// back to it.
pub fn waypoints_at_ends(
    origin: &str,
    labels: &[String],
    codes: Option<&[Vec<String>]>,
    destination: &str,
) -> (Option<usize>, Option<usize>) {
    let has = |index: usize, end: &str| {
        waypoint_choice(labels, codes, index).is_some_and(|codes| codes.iter().any(|c| c == end))
    };
    let first = (!labels.is_empty() && has(0, origin)).then_some(0);
    let last = labels
        .len()
        .checked_sub(1)
        .filter(|&last| first != Some(last) && has(last, destination));
    (first, last)
}

/// Every `TIPLOC` of one station code, or the "not a recognised station
/// CRS code" message.
fn resolve_code_tiplocs(interchange: &InterchangeData, code: &str) -> Result<Vec<String>, String> {
    let tiplocs = interchange
        .crs_to_tiplocs
        .get(&common::location_naming::normalize_location_code(code))
        .cloned()
        .unwrap_or_default();
    if tiplocs.is_empty() {
        return Err(format!("'{code}' is not a recognised station code"));
    }
    Ok(tiplocs)
}

/// Where a journey stopped for one requested waypoint (2026-10-07): served
/// as `journeys[j].waypointSatisfiedBy[k]` for `waypoints[k]` when any
/// waypoint is an OR choice.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct WaypointSatisfied {
    /// The waypoint as requested (`KGX`, `KGX|EUS`, `group:LON`).
    pub crs: String,
    /// The station the journey stopped at for it: the member, for a choice.
    /// `null` only if its `TIPLOC` has no code (not expected).
    pub matched_crs: Option<String>,
    /// The segment that ends there (the next one starts there). For one
    /// satisfied at the origin, 0 (which starts there); at the destination,
    /// the last segment.
    pub segment: usize,
    /// `call` (a train took the traveller there: they alighted, or stayed
    /// aboard when the next segment `continuesPreviousTrain`), `walk` (a
    /// transfer leg into it), `origin` or `destination` (an end of the trip
    /// is a member; see [`waypoints_at_ends`]).
    #[ts(as = "crate::ts_values::WaypointHow")]
    pub how: &'static str,
}

/// For each journey of an aligned plan (see [`journey_summaries`]), where
/// it stopped for each requested waypoint, in order. `segments` must be
/// [`plan_trip`]'s for the same `origin`, `labels`, `codes` and
/// `destination`. Empty when the segments are not aligned.
pub fn waypoint_satisfied_by(
    segments: &[SegmentResult],
    interchange: &InterchangeData,
    origin: &str,
    labels: &[String],
    codes: Option<&[Vec<String>]>,
    destination: &str,
) -> Vec<Vec<WaypointSatisfied>> {
    let Some(count) = segments.first().map(|s| s.itineraries.len()) else {
        return Vec::new();
    };
    if segments.iter().any(|s| s.itineraries.len() != count) {
        return Vec::new();
    }
    let (first, last) = waypoints_at_ends(origin, labels, codes, destination);
    (0..count)
        .map(|j| {
            let mut segment = 0;
            labels
                .iter()
                .enumerate()
                .map(|(index, label)| {
                    let at_end = |matched: &str, segment: usize, how| WaypointSatisfied {
                        crs: label.clone(),
                        matched_crs: Some(matched.to_string()),
                        segment,
                        how,
                    };
                    if first == Some(index) {
                        return at_end(origin, 0, "origin");
                    }
                    if last == Some(index) {
                        return at_end(destination, segments.len() - 1, "destination");
                    }
                    let k = segment;
                    segment += 1;
                    let part = segments.get(k).map(|s| &s.itineraries[j]);
                    let next = segments.get(k + 1).map(|s| &s.itineraries[j]);
                    let tiploc = part
                        .and_then(|p| p.arrival_tiploc.as_deref())
                        .or_else(|| next.and_then(|n| n.departure_tiploc.as_deref()));
                    let walked = part
                        .and_then(|p| p.legs.last())
                        .is_some_and(|leg| matches!(leg, PlannedLeg::Transfer { .. }));
                    WaypointSatisfied {
                        crs: label.clone(),
                        matched_crs: tiploc.and_then(|t| crs_for_tiploc(interchange, t)),
                        segment: k,
                        how: if walked { "walk" } else { "call" },
                    }
                })
                .collect()
        })
        .collect()
}

/// Two adjacent waypoints, one of them an OR choice, that share a station
/// (2026-10-07): one stop there would satisfy both, which says nothing
/// (and would leave an empty segment). `Err` is the message of a 400. Two
/// single stations repeated are [`plan_trip`]'s own "is the waypoint before
/// it" 400, unchanged.
pub fn check_adjacent_waypoints(labels: &[String], codes: &[Vec<String>]) -> Result<(), String> {
    for index in 1..labels.len().min(codes.len()) {
        let choices = [
            waypoint_choice(labels, Some(codes), index - 1),
            waypoint_choice(labels, Some(codes), index),
        ];
        if choices.iter().all(Option::is_none) {
            continue;
        }
        if let Some(shared) = codes[index]
            .iter()
            .find(|code| codes[index - 1].contains(code))
        {
            return Err(format!(
                "waypoints: '{}' and '{}' are next to each other and share '{shared}'; one stop \
                 there would satisfy both, so name stations they do not share or put another \
                 waypoint between them",
                labels[index - 1],
                labels[index]
            ));
        }
    }
    Ok(())
}

/// The whole `/Trips/plan` computation: `origin -> waypoints... ->
/// destination`, with every empty segment explained (`no_result_reason`).
///
/// With no waypoints this is one [`SegmentSearch`]. With waypoints the trip
/// is searched as ONE journey that calls at every waypoint in order
/// (`trip_planner::staged`, 2026-09-29): a traveller who stays aboard a
/// train calling at a waypoint makes no change there (that part is marked
/// `continues_previous_train`), a fresh boarding at a waypoint costs its
/// minimum change time (5 minutes at a `NoInterchange` sentinel), and
/// `max_changes` caps the changes of the WHOLE journey. The journey is then
/// split at the waypoints into one itinerary per segment, and the segments'
/// itinerary lists are ALIGNED: `segments[s].itineraries[j]` is part `s` of
/// journey `j` (see [`journey_summaries`]). A waypoint is satisfied by a
/// call there (or a walk into it), not by a train passing through without
/// stopping.
///
/// Until 2026-09-29 each segment was searched on its own and chained
/// ([`plan_via_waypoints`]); that per-segment planner is still what explains
/// an infeasible joint plan: it finds the segment that fails and why.
///
/// Pass-through vias (`vias`, 2026-10-06) take the same joint search: the
/// journey must also pass through every via in order, by a train calling
/// there or running through it, or by changing or walking there (see
/// [`build_vias`] and `trip_planner::via`). Vias and waypoints are two
/// independent ordered lists; a via may fall in any segment. Each journey
/// reports which leg passed each via ([`ViaSatisfied`]).
///
/// Every segment's Station codes are validated before any search, so a bad
/// code is a 400 naming the first segment that has one. A waypoint equal to
/// the origin, the destination or the waypoint before it is a 400 too, and
/// so is a via equal to the origin or the destination.
///
/// A waypoint may be an OR choice of stations (2026-10-07,
/// `waypoint_codes`): the journey stops at ANY of them, the member reached
/// first, and its segments are named by the choice's label. An OR-choice
/// first (last) waypoint with the origin (destination) among its stations
/// is satisfied there, and is left out of the search and the segments
/// ([`waypoints_at_ends`]); [`waypoint_satisfied_by`] reports every one.
pub fn plan_trip(input: &TripPlanInput<'_>) -> Result<Vec<SegmentResult>, String> {
    let (first, last) = waypoints_at_ends(
        input.origin_crs,
        input.waypoints,
        input.waypoint_codes,
        input.destination_crs,
    );
    if first.is_none() && last.is_none() {
        return plan_trip_joint(input);
    }
    // A waypoint an end satisfies is not searched for and gets no segment
    // (see [`waypoints_at_ends`]); its stations are still validated.
    let keep = |index: &usize| first != Some(*index) && last != Some(*index);
    for index in [first, last].into_iter().flatten() {
        for code in input.waypoint_choice(index).unwrap_or_default() {
            resolve_code_tiplocs(input.search.interchange, code)
                .map_err(|msg| format!("waypoints: {msg}"))?;
        }
    }
    let count = input.waypoints.len();
    let labels: Vec<String> = (0..count)
        .filter(keep)
        .map(|index| input.waypoints[index].clone())
        .collect();
    let codes: Option<Vec<Vec<String>>> = input.waypoint_codes.map(|codes| {
        (0..count)
            .filter(keep)
            .map(|index| codes[index].clone())
            .collect()
    });
    plan_trip_joint(&TripPlanInput {
        waypoints: &labels,
        waypoint_codes: codes.as_deref(),
        ..*input
    })
}

/// [`plan_trip`] once no waypoint is satisfied at an end.
#[expect(
    clippy::too_many_lines,
    reason = "long but linear; splitting it would scatter its shared state across helpers"
)]
fn plan_trip_joint(input: &TripPlanInput<'_>) -> Result<Vec<SegmentResult>, String> {
    if input.waypoints.is_empty() && input.vias.is_empty() {
        return plan_chained(input);
    }
    let search = &input.search;
    let interchange = search.interchange;
    let extra = search.change_extra_minutes();
    let mut stops: Vec<&str> = vec![input.origin_crs];
    stops.extend(input.waypoints.iter().map(String::as_str));
    stops.push(input.destination_crs);
    let pairs: Vec<(&str, &str)> = stops.windows(2).map(|pair| (pair[0], pair[1])).collect();
    let mut tiplocs: Vec<Vec<String>> = Vec::with_capacity(stops.len());
    for &(from, to) in &pairs {
        let (from_tiplocs, to_tiplocs) = input
            .segment_tiplocs(from, to)
            .map_err(|msg| format!("{from} -> {to}: {msg}"))?;
        if tiplocs.is_empty() {
            tiplocs.push(from_tiplocs);
        }
        tiplocs.push(to_tiplocs);
    }
    for (index, waypoint) in input.waypoints.iter().enumerate() {
        // An OR choice's conflicts are `routes::trips`' checks (members in
        // an avoid list dropped, an end satisfying it, adjacent choices
        // sharing a station: [`check_adjacent_waypoints`]). A choice's label
        // never equals a single station's, so the checks below only ever
        // compare single stations.
        if input.waypoint_choice(index).is_some() {
            continue;
        }
        let clash = if waypoint.eq_ignore_ascii_case(input.origin_crs) {
            Some("the origin")
        } else if waypoint.eq_ignore_ascii_case(input.destination_crs) {
            Some("the destination")
        } else if index > 0 && waypoint.eq_ignore_ascii_case(&input.waypoints[index - 1]) {
            Some("the waypoint before it")
        } else {
            None
        };
        if let Some(clash) = clash {
            return Err(format!(
                "waypoint '{waypoint}' is {clash}; remove it or name a different station"
            ));
        }
    }
    for via in input.vias {
        let clash = if via.eq_ignore_ascii_case(input.origin_crs) {
            "the origin"
        } else if via.eq_ignore_ascii_case(input.destination_crs) {
            "the destination"
        } else {
            continue;
        };
        return Err(format!(
            "via: '{via}' is {clash}; every journey passes it already"
        ));
    }
    if !input.vias.is_empty() && input.via_search.is_none() {
        return Err("via: the vias were not resolved".to_string());
    }

    let last = tiplocs.len() - 1;
    let options = ArriveByOptions {
        connections: search.connections,
        interchange,
        from_tiplocs: &tiplocs[0],
        waypoints: &tiplocs[1..last],
        to_tiplocs: &tiplocs[last],
        vias: input.via_search,
        arrive_by_min: match input.time {
            TimeBound::ArriveBy(deadline) => deadline,
            TimeBound::DepartAfter(_) => 0,
        },
        date: search.date,
    };
    let staged = trip_planner::StagedOptions {
        connections: search.connections,
        interchange,
        from_tiplocs: &tiplocs[0],
        waypoints: &tiplocs[1..last],
        to_tiplocs: &tiplocs[last],
        vias: input.via_search,
        date: search.date,
    };
    let (overlay, restrictions) = (search.overlay, search.restrictions);
    let rounds = max_rounds(search.max_changes);
    let (journeys, capped): (Vec<trip_planner::StagedJourney>, bool) =
        match (search.results, input.time) {
            ("fastest", TimeBound::DepartAfter(start)) => (
                trip_planner::scan_staged(&staged, start, overlay, restrictions)
                    .into_iter()
                    .collect(),
                false,
            ),
            ("fastest", TimeBound::ArriveBy(_)) => (
                trip_planner::staged_arrive_by(&options, overlay, restrictions)
                    .into_iter()
                    .collect(),
                false,
            ),
            ("options", TimeBound::DepartAfter(start)) => {
                let searched = trip_planner::StagedOptions {
                    connections: search.connections_to_search(),
                    ..staged
                };
                let raptor = if search.series.is_some() {
                    trip_planner::raptor_staged_waiting
                } else {
                    trip_planner::raptor_staged
                };
                let all = search.pareto(|| raptor(&searched, start, rounds, overlay, restrictions));
                let best_within_cap = all
                    .iter()
                    .filter(|j| j.changes <= search.max_changes)
                    .map(|j| j.arrival_min)
                    .min();
                let capped = all.iter().any(|j| {
                    j.changes > search.max_changes
                        && best_within_cap.is_none_or(|best| j.arrival_min < best)
                });
                (
                    all.into_iter()
                        .filter(|j| j.changes <= search.max_changes)
                        .collect(),
                    capped,
                )
            }
            ("options", TimeBound::ArriveBy(_)) => {
                let latest = latest_departures(search, &options);
                let (within, beyond) = latest.split_at((search.max_changes + 1) as usize);
                let best_within_cap = within.iter().flatten().max();
                let capped = beyond
                    .iter()
                    .flatten()
                    .any(|t| best_within_cap.is_none_or(|best| t > best));
                let build = if search.series.is_some() {
                    trip_planner::staged_raptor_arrive_by_waiting
                } else {
                    trip_planner::staged_raptor_arrive_by_from_latest
                };
                (
                    build(&options, overlay, restrictions, within)
                        .into_iter()
                        .filter(|j| j.changes <= search.max_changes)
                        .collect(),
                    capped,
                )
            }
            (results, _) => {
                return Err(format!(
                    "results must be 'fastest' or 'options', not '{results}'"
                ));
            }
        };
    // Alternative routes (DS-196), every waypoint and via kept.
    let protected: Vec<String> = tiplocs
        .iter()
        .flatten()
        .cloned()
        .chain(
            input
                .via_search
                .into_iter()
                .flat_map(trip_planner::Vias::all_tiplocs)
                .cloned(),
        )
        .collect();
    let (journeys, preferred): (Vec<Choice<trip_planner::StagedJourney>>, Option<usize>) =
        match input.time {
            TimeBound::DepartAfter(start) => diversify_with(
                search,
                journeys,
                protected,
                Direction::DepartAfter,
                |bans, bound| {
                    let start = bound.unwrap_or(start);
                    trip_planner::scan_staged(&staged, start, overlay, Some(bans))
                },
            ),
            TimeBound::ArriveBy(_) => {
                let run = |bans: &Restrictions, bound: Option<u32>| {
                    let options = ArriveByOptions {
                        arrive_by_min: bound.unwrap_or(options.arrive_by_min),
                        ..options
                    };
                    trip_planner::staged_arrive_by(&options, overlay, Some(bans))
                };
                diversify_with(search, journeys, protected, Direction::ArriveBy, run)
            }
        };

    let fastest = search.results == "fastest";
    let mut segments: Vec<SegmentResult> = pairs
        .iter()
        .map(|&(from, to)| SegmentResult {
            origin_crs: from.to_string(),
            destination_crs: to.to_string(),
            itineraries: Vec::with_capacity(journeys.len()),
            capped_by_max_changes: capped,
            depart_after_min: None,
            arrive_by_min: None,
            no_result_reason: None,
            reached: search.series.map(|_| Reached::default()),
        })
        .collect();
    for (index, choice) in journeys.iter().enumerate() {
        let journey = &choice.journey;
        let alternative = alternative_crs(choice, interchange);
        let mut previous_arrival = journey.departure_min;
        for (segment, part) in segments.iter_mut().zip(&journey.parts) {
            let departure = part
                .legs
                .first()
                .map_or(previous_arrival, leg_departure_min);
            let arrival = part.legs.last().map_or(departure, leg_arrival_min);
            previous_arrival = arrival;
            let changes = train_leg_count(&part.legs).saturating_sub(1);
            let mut itinerary = PlannedItinerary::from_legs(
                &part.legs,
                departure,
                arrival,
                changes,
                // The whole journey's changes against the cap.
                fastest.then_some(journey.changes > search.max_changes),
                search.date,
                interchange,
            );
            itinerary.continues_previous_train = part.continues_previous_train;
            itinerary.alternative.clone_from(&alternative);
            itinerary.operator_only = preferred == Some(index);
            segment.itineraries.push(itinerary);
        }
        for (via, hit) in input.vias.iter().zip(&journey.via_legs) {
            let how = match hit.how {
                trip_planner::ViaHow::Call => "call",
                trip_planner::ViaHow::Pass => "pass",
                trip_planner::ViaHow::Walk => "walk",
            };
            if let Some(itinerary) = segments
                .get_mut(hit.part)
                .and_then(|segment| segment.itineraries.last_mut())
            {
                itinerary.via_satisfied_by.push(ViaSatisfied {
                    crs: via.clone(),
                    matched_crs: crs_for_tiploc(interchange, &hit.tiploc),
                    segment: hit.part,
                    leg: hit.leg,
                    how,
                });
            }
        }
    }

    // What each segment was, in effect, searched from / for.
    match input.time {
        TimeBound::DepartAfter(start) => {
            segments[0].depart_after_min = Some(start);
            set_waypoint_ready_mins(&mut segments, interchange, extra);
        }
        TimeBound::ArriveBy(deadline) => {
            segments[last - 1].arrive_by_min = Some(deadline);
            set_waypoint_deadline_mins(&mut segments, interchange, extra);
        }
    }

    if journeys.is_empty() {
        // Would the same plan, without (some of) the vias, find a journey?
        // The fastest one is enough to tell.
        let probe = |vias: Option<&trip_planner::Vias>| match input.time {
            TimeBound::DepartAfter(start) => trip_planner::scan_staged(
                &trip_planner::StagedOptions { vias, ..staged },
                start,
                overlay,
                restrictions,
            )
            .is_some(),
            TimeBound::ArriveBy(_) => trip_planner::staged_arrive_by(
                &ArriveByOptions { vias, ..options },
                overlay,
                restrictions,
            )
            .is_some(),
        };
        let via_reason = if capped {
            None
        } else {
            explain_unpassable_via(input, &probe)
        };
        match via_reason {
            Some(reason) => {
                for segment in &mut segments {
                    segment.no_result_reason = Some(reason.clone());
                }
            }
            None => explain_infeasible_joint_plan(input, &mut segments, capped)?,
        }
    }
    Ok(segments)
}

/// With vias, an empty plan that a plan without them would fill: the reason
/// is `via`, naming the single via whose removal alone is enough when there
/// is one, else every via. `None` when even without the vias nothing is
/// found (another constraint is to blame). `probe(vias)` runs the fastest
/// search with that via list. Costs one to three extra CSA searches, and
/// only for an empty plan.
fn explain_unpassable_via(
    input: &TripPlanInput<'_>,
    probe: &dyn Fn(Option<&trip_planner::Vias>) -> bool,
) -> Option<NoResultReason> {
    let vias = input.via_search?;
    if input.vias.is_empty() || !probe(None) {
        return None;
    }
    let single = if input.vias.len() == 1 {
        Some(0)
    } else {
        (0..input.vias.len()).find(|&index| probe(Some(&vias.without(index))))
    };
    // An OR choice (2026-10-07) reads "any of KGX, EUS" / "any of group:LON".
    let describe = |via: &String| {
        if via.contains('|') || via.starts_with(crate::data::station_groups::GROUP_PREFIX) {
            format!("any of {}", via.replace('|', ", "))
        } else {
            via.clone()
        }
    };
    let (values, described, removed) = match single {
        Some(index) => (
            vec![input.vias[index].clone()],
            describe(&input.vias[index]),
            "that via",
        ),
        None => (
            input.vias.to_vec(),
            format!(
                "{} in that order",
                input
                    .vias
                    .iter()
                    .map(describe)
                    .collect::<Vec<_>>()
                    .join(", then ")
            ),
            "the vias",
        ),
    };
    let phrase = match input.time {
        TimeBound::DepartAfter(start) => format!("departing after {}", clock_label(start)),
        TimeBound::ArriveBy(deadline) => format!("arriving by {}", clock_label(deadline)),
    };
    let through = if input.waypoints.is_empty() {
        String::new()
    } else {
        format!(" through {}", input.waypoints.join(", "))
    };
    Some(NoResultReason {
        link_operators: Vec::new(),
        constraint: "via",
        values,
        message: format!(
            "No itinerary from {}{through} to {} {phrase} on {} passes through {described} \
             (calling there or not); one exists without {removed}.",
            input.origin_crs, input.destination_crs, input.search.date
        ),
    })
}

fn leg_departure_min(leg: &JourneyLeg) -> u32 {
    match leg {
        JourneyLeg::Train(train) => train.departure_min,
        JourneyLeg::Transfer(transfer) => transfer.departure_min,
    }
}

fn leg_arrival_min(leg: &JourneyLeg) -> u32 {
    match leg {
        JourneyLeg::Train(train) => train.arrival_min,
        JourneyLeg::Transfer(transfer) => transfer.arrival_min,
    }
}

/// When the traveller can leave a waypoint on `next`, having arrived on
/// `previous`: at once when `next` continues the same train, otherwise
/// after the change time at the `TIPLOC` `next` leaves from (the rule the
/// joint search applies).
pub fn waypoint_ready_min(
    previous: &PlannedItinerary,
    next: &PlannedItinerary,
    interchange: &InterchangeData,
    extra: u32,
) -> u32 {
    if next.continues_previous_train {
        previous.arrival_min
    } else {
        previous.arrival_min
            + waypoint_change_minutes(interchange, next.departure_tiploc.as_deref(), extra)
    }
}

/// When a journey can set off and still make its first train
/// ([`latest_start`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LatestStart {
    /// It has no train: a walk can start any time.
    Anytime,
    /// The latest start of each segment up to the one with the first train,
    /// so the first is the journey's own.
    By(Vec<u32>),
    /// No start makes it: the way to the train doesn't run early enough.
    Never,
}

/// The latest a traveller can set off on journey `journey` and still make its
/// first train: its departure or, when transfers come before it, that less
/// their minutes and the change time where it is boarded (the rule every
/// search applies to a boarding after a walk; `extra` is the traveller's own
/// extra change minutes, DS-798). A segment that is only a walk to a waypoint
/// also leaves time to change there. Each transfer must still run, in the
/// same minutes, when it starts ([`latest_walk_start`]); one that isn't yet is
/// waited for if the searches did ([`waits_for_links`]).
pub fn latest_start(
    segments: &[SegmentResult],
    journey: usize,
    interchange: &InterchangeData,
    date: NaiveDate,
    extra: u32,
) -> LatestStart {
    let journeys: Option<Vec<&PlannedItinerary>> = segments
        .iter()
        .map(|segment| segment.itineraries.get(journey))
        .collect();
    let Some(journeys) = journeys else {
        return LatestStart::Anytime;
    };
    let is_train = |leg: &PlannedLeg| matches!(leg, PlannedLeg::Train { .. });
    let Some(first) = journeys.iter().position(|it| it.legs.iter().any(is_train)) else {
        return LatestStart::Anytime;
    };
    let waits = waits_for_links(segments);
    let mut starts = Vec::new();
    // When the segment after the one looked at sets off, and from where.
    let mut next: Option<(u32, Option<&str>)> = None;
    for itinerary in journeys[..=first].iter().rev() {
        let walks = itinerary
            .legs
            .iter()
            .position(is_train)
            .unwrap_or(itinerary.legs.len());
        let there_by = match (next, itinerary.legs.get(walks)) {
            (Some((start, tiploc)), _) => {
                start.checked_sub(waypoint_change_minutes(interchange, tiploc, extra))
            }
            (
                None,
                Some(PlannedLeg::Train {
                    departure_min,
                    from_tiploc,
                    train_uid,
                    ..
                }),
            ) if walks > 0 => {
                let change = match schedule_query::minimum_change_time(interchange, from_tiploc) {
                    schedule_query::ChangeTime::Finite(minutes) => minutes,
                    schedule_query::ChangeTime::NoInterchange => 0,
                } + interchange.modal_change.extra_for(train_uid)
                    + extra;
                departure_min.checked_sub(change)
            }
            (None, Some(PlannedLeg::Train { departure_min, .. })) => Some(*departure_min),
            (None, _) => None,
        };
        let walks = &itinerary.legs[..walks];
        let Some(start) = there_by.and_then(|by| {
            if waits {
                latest_waiting_start(walks, by, interchange, date)
            } else {
                latest_walk_start(walks, by, interchange, date)
            }
        }) else {
            return LatestStart::Never;
        };
        starts.push(start);
        next = Some((start, itinerary.departure_tiploc.as_deref()));
    }
    starts.reverse();
    LatestStart::By(starts)
}

/// The latest start of `walks`, transfers taken one after the other, that
/// ends by `there_by` with each running when it starts, in the minutes
/// planned: a link has hours, and can take longer at other times of day.
/// `None` when no start in the day before does. A transfer that is no fixed
/// link has no hours known, so it is taken to run.
fn latest_walk_start(
    walks: &[PlannedLeg],
    there_by: u32,
    interchange: &InterchangeData,
    date: NaiveDate,
) -> Option<u32> {
    let mut total = 0;
    let mut links = Vec::new();
    for leg in walks {
        let Some((rows, minutes)) = transfer_links(leg, interchange) else {
            continue;
        };
        if !rows.is_empty() {
            links.push((total, rows));
        }
        total += minutes;
    }
    let last = there_by.checked_sub(total)?;
    (last.saturating_sub(1440)..=last).rev().find(|start| {
        links.iter().all(|(after, rows)| {
            let window = schedule_query::LinkWindow::new(date, start + after);
            rows.iter().any(|link| window.applies(link))
        })
    })
}

/// The fixed links a transfer leg can be, and its minutes. `None` for a train.
fn transfer_links<'a>(
    leg: &PlannedLeg,
    interchange: &'a InterchangeData,
) -> Option<(Vec<&'a schedule_query::FixedLink>, u32)> {
    let PlannedLeg::Transfer {
        mode,
        origin_crs,
        destination_crs,
        minutes,
        ..
    } = leg
    else {
        return None;
    };
    let mut rows = origin_crs.as_deref().map_or_else(Vec::new, |from| {
        schedule_query::links_in_lookup_order(interchange, from)
    });
    rows.retain(|link| {
        link.mode == *mode
            && link.minutes == *minutes
            && Some(&link.to_crs) == destination_crs.as_ref()
    });
    Some((rows, (*minutes).max(0).unsigned_abs()))
}

/// Whether the plan's searches waited for a link that wasn't running yet, so
/// that a transfer can start later than the leg before it ends
/// ([`SeriesSearch`]).
pub fn waits_for_links(segments: &[SegmentResult]) -> bool {
    segments
        .first()
        .is_some_and(|segment| segment.reached.is_some())
}

/// [`latest_walk_start`], waiting between transfers for the next to run.
fn latest_waiting_start(
    walks: &[PlannedLeg],
    there_by: u32,
    interchange: &InterchangeData,
    date: NaiveDate,
) -> Option<u32> {
    walks.iter().rev().try_fold(there_by, |by, leg| {
        let Some((rows, minutes)) = transfer_links(leg, interchange) else {
            return Some(by);
        };
        let last = by.checked_sub(minutes)?;
        (last.saturating_sub(1440)..=last)
            .rev()
            .find(|start| rows.is_empty() || runs_at(&rows, date, *start))
    })
}

fn runs_at(rows: &[&schedule_query::FixedLink], date: NaiveDate, start: u32) -> bool {
    let window = schedule_query::LinkWindow::new(date, start);
    rows.iter().any(|link| window.applies(link))
}

/// When a transfer reached at `at` ends, waiting for it to run. One that never
/// does again is taken to.
pub fn transfer_end(
    leg: &PlannedLeg,
    at: u32,
    interchange: &InterchangeData,
    date: NaiveDate,
) -> u32 {
    let Some((rows, minutes)) = transfer_links(leg, interchange) else {
        return at;
    };
    let start = (at..at + 1440)
        .find(|start| rows.is_empty() || runs_at(&rows, date, *start))
        .unwrap_or(at);
    start + minutes
}

/// A journey of transfers alone that has to wait for one sets off as late as
/// still arrives then.
pub fn set_off_in_time(
    itinerary: &mut PlannedItinerary,
    interchange: &InterchangeData,
    date: NaiveDate,
) {
    let start = latest_waiting_start(&itinerary.legs, itinerary.arrival_min, interchange, date);
    if let Some(start) = start.filter(|start| *start > itinerary.departure_min) {
        itinerary.departure_min = start;
        itinerary.total_duration_minutes = itinerary.arrival_min - start;
    }
}

/// Every journey that starts with a transfer sets off as late as still makes
/// its first train ([`latest_start`]), at the departure its leg shows. Run
/// after the live overlay, which can move that train either way.
///
/// A depart-after search starts the transfer at the time asked, so without
/// this the journey seems to leave then: it looks longer than it is, and a
/// next search a minute after it left finds the same train again. An
/// arrive-by search starts it for the departure it knew: too late, once the
/// train turns out to be less late than that. A journey no start makes keeps
/// its own ([`LatestStart::Never`]; the overlay marks it infeasible).
pub fn leave_just_in_time(
    segments: &mut [SegmentResult],
    interchange: &InterchangeData,
    date: NaiveDate,
    extra: u32,
) {
    let journeys = segments.first().map_or(0, |first| first.itineraries.len());
    let waits = waits_for_links(segments);
    let mut moved = false;
    for journey in 0..journeys {
        let LatestStart::By(starts) = latest_start(segments, journey, interchange, date, extra)
        else {
            continue;
        };
        let first_train = starts.len() - 1;
        for (index, start) in starts.into_iter().enumerate() {
            let itinerary = &mut segments[index].itineraries[journey];
            // Only a walk: all of it moves. Otherwise the train stays.
            if index < first_train {
                itinerary.arrival_min = if waits {
                    itinerary
                        .legs
                        .iter()
                        .fold(start, |at, leg| transfer_end(leg, at, interchange, date))
                } else {
                    start + itinerary.total_duration_minutes
                };
                moved = true;
            }
            itinerary.departure_min = start;
            itinerary.total_duration_minutes = itinerary.arrival_min.saturating_sub(start);
        }
    }
    // A later segment's `departAfter` follows the arrival before it.
    if moved && segments[0].depart_after_min.is_some() {
        set_waypoint_ready_mins(segments, interchange, extra);
    }
}

/// A joint plan's (each segment's itineraries aligned journey by journey,
/// as [`plan_trip`] returns them) `depart_after_min` for every segment
/// after the first: the earliest any journey can leave that waypoint
/// ([`waypoint_ready_min`]); `None` when no journey was found. The live
/// overlay calls it again once the legs carry live times, so a later
/// segment's `departAfter` is the live arrival plus the change time.
pub fn set_waypoint_ready_mins(
    segments: &mut [SegmentResult],
    interchange: &InterchangeData,
    extra: u32,
) {
    for index in 1..segments.len() {
        let ready = segments[index - 1]
            .itineraries
            .iter()
            .zip(&segments[index].itineraries)
            .map(|(previous, next)| waypoint_ready_min(previous, next, interchange, extra))
            .min();
        segments[index].depart_after_min = ready;
    }
}

/// The arrive-by mirror of [`set_waypoint_ready_mins`]: a joint plan's
/// `arrive_by_min` for every segment before the last, the latest any journey
/// may reach that waypoint; `None` when no journey was found.
pub fn set_waypoint_deadline_mins(
    segments: &mut [SegmentResult],
    interchange: &InterchangeData,
    extra: u32,
) {
    for index in 1..segments.len() {
        let latest = segments[index - 1]
            .itineraries
            .iter()
            .zip(&segments[index].itineraries)
            .map(|(previous, next)| waypoint_deadline_min(previous, next, interchange, extra))
            .max();
        segments[index - 1].arrive_by_min = latest;
    }
}

/// The arrive-by mirror of [`waypoint_ready_min`]: the latest `previous`
/// may arrive at the waypoint and still make `next`.
fn waypoint_deadline_min(
    previous: &PlannedItinerary,
    next: &PlannedItinerary,
    interchange: &InterchangeData,
    extra: u32,
) -> u32 {
    let _ = previous;
    if next.continues_previous_train {
        next.departure_min
    } else {
        next.departure_min.saturating_sub(waypoint_change_minutes(
            interchange,
            next.departure_tiploc.as_deref(),
            extra,
        ))
    }
}

/// No journey calls at every waypoint: find out why with the per-segment
/// chained planner ([`plan_chained`]). The segment it cannot plan keeps its
/// own reason; every other segment names that one. If every segment plans
/// on its own, the whole-journey change cap is what failed (`options`).
#[expect(
    clippy::expect_used,
    reason = "the invariant is established just above; the expect message names it"
)]
fn explain_infeasible_joint_plan(
    input: &TripPlanInput<'_>,
    segments: &mut [SegmentResult],
    capped: bool,
) -> Result<(), String> {
    // Only which segments have a route matters here, not how many.
    let chained = plan_chained(&TripPlanInput {
        search: SegmentSearch {
            count: None,
            ..input.search
        },
        ..*input
    })?;
    let failing = chained.iter().position(|segment| {
        segment.itineraries.is_empty()
            && !matches!(
                segment.no_result_reason.as_ref().map(|r| r.constraint),
                Some("previousSegment" | "nextSegment")
            )
    });
    let Some(failing) = failing else {
        let search = &input.search;
        let reason = if capped {
            NoResultReason {
                link_operators: Vec::new(),
                constraint: "maxChanges",
                values: vec![search.max_changes.to_string()],
                message: format!(
                    "No itinerary through every waypoint on {} has {} or fewer changes in all; \
                     one with more exists. Raise maxChanges (at most {MAX_CHANGES_LIMIT}) or use \
                     results=fastest.",
                    search.date, search.max_changes
                ),
            }
        } else {
            NoResultReason {
                link_operators: Vec::new(),
                constraint: "noRoute",
                values: Vec::new(),
                message: format!(
                    "No itinerary calls at every waypoint in order on {}.",
                    search.date
                ),
            }
        };
        for segment in segments.iter_mut() {
            segment.no_result_reason = Some(reason.clone());
        }
        return Ok(());
    };
    let label = format!(
        "{} -> {}",
        chained[failing].origin_crs, chained[failing].destination_crs
    );
    for (index, segment) in segments.iter_mut().enumerate() {
        segment.no_result_reason = Some(if index == failing {
            chained[failing]
                .no_result_reason
                .clone()
                .expect("an empty chained segment is explained")
        } else {
            NoResultReason {
                link_operators: Vec::new(),
                constraint: if index < failing {
                    "nextSegment"
                } else {
                    "previousSegment"
                },
                values: vec![label.clone()],
                message: format!(
                    "No itinerary for {} -> {}: the {label} segment has none.",
                    segment.origin_crs, segment.destination_crs
                ),
            }
        });
    }
    Ok(())
}

/// Sets every itinerary's [`PlannedItinerary::access_change_count`] from
/// its legs: run once the legs are final (after
/// `tfl_access::AccessEnds::finish_legs` and the `TfL` ride merge).
pub fn count_access_changes(segments: &mut [SegmentResult]) {
    for itinerary in segments.iter_mut().flat_map(|s| &mut s.itineraries) {
        let changes = itinerary
            .legs
            .iter()
            .filter(|leg| {
                matches!(
                    leg,
                    PlannedLeg::Transfer { access: Some(access), .. } if access.change_at.is_some()
                )
            })
            .count();
        itinerary.access_change_count = u32::try_from(changes).unwrap_or(u32::MAX);
    }
}

/// One whole journey of a plan: `segments[s].itineraries[j]` for every `s`,
/// summarised. Served as the response's `journeys[j]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JourneySummary {
    /// Changes over the whole journey, a train continuing through a
    /// waypoint counted once.
    pub change_count: u32,
    /// Changes within `TfL` access legs over the whole journey: the sum of
    /// its parts' [`PlannedItinerary::access_change_count`].
    pub access_change_count: u32,
    pub departure_min: u32,
    pub arrival_min: u32,
    /// `results=fastest` only: `change_count` is over `maxChanges`.
    pub exceeds_recommended_changes: Option<bool>,
    /// Live overlay only: every part live-feasible, and every waypoint
    /// change still made on live times.
    pub live_feasible: Option<bool>,
    /// For each requested via in order, the leg that passed it.
    pub via_satisfied_by: Vec<ViaSatisfied>,
    /// `results=options` only: see [`label_options`].
    pub labels: Vec<OptionLabel>,
}

/// The journeys of an aligned plan (see [`plan_trip`]). Empty when the
/// segments' itinerary counts differ (a plan from the chained planner).
#[expect(
    clippy::cast_possible_truncation,
    reason = "a journey has a handful of legs and rounds"
)]
pub fn journey_summaries(
    segments: &[SegmentResult],
    interchange: &InterchangeData,
    extra: u32,
) -> Vec<JourneySummary> {
    let Some(count) = segments.first().map(|s| s.itineraries.len()) else {
        return Vec::new();
    };
    if segments.iter().any(|s| s.itineraries.len() != count) {
        return Vec::new();
    }
    (0..count)
        .map(|j| {
            let parts: Vec<&PlannedItinerary> =
                segments.iter().map(|s| &s.itineraries[j]).collect();
            let rides: u32 = parts
                .iter()
                .map(|part| {
                    part.legs
                        .iter()
                        .filter(|leg| matches!(leg, PlannedLeg::Train { .. }))
                        .count() as u32
                        - u32::from(part.continues_previous_train)
                })
                .sum();
            let first = parts[0];
            let final_part = parts[parts.len() - 1];
            let live_feasible = if parts.iter().any(|p| p.live_feasible.is_some()) {
                Some(
                    parts.iter().all(|p| p.live_feasible != Some(false))
                        && parts.windows(2).all(|pair| {
                            waypoint_ready_min(pair[0], pair[1], interchange, extra)
                                <= pair[1].departure_min
                        }),
                )
            } else {
                None
            };
            JourneySummary {
                change_count: rides.saturating_sub(1),
                access_change_count: parts.iter().map(|part| part.access_change_count).sum(),
                departure_min: first.departure_min,
                arrival_min: final_part.arrival_min,
                exceeds_recommended_changes: first.exceeds_recommended_changes,
                live_feasible,
                via_satisfied_by: parts
                    .iter()
                    .flat_map(|part| part.via_satisfied_by.iter().cloned())
                    .collect(),
                labels: first.labels.clone(),
            }
        })
        .collect()
}

/// Labels a `results=options` plan's journeys (DS-196), on every segment's
/// part of each: [`OptionLabel::Fastest`] (arrive-by:
/// [`OptionLabel::LeavesLatest`]) on the best-ranked journey
/// (`trip_planner::options::rank`) with no cancelled train,
/// [`OptionLabel::FewestChanges`] on the
/// best-ranked of those with the fewest changes when the change counts
/// differ, and [`AlternativeRoute`]'s own on each alternative.
/// Run once the plan is final (after the live re-plans and the
/// `acrossMidnight` merge), so the labels describe what is served.
pub fn label_options(
    segments: &mut [SegmentResult],
    interchange: &InterchangeData,
    time: TimeBound,
    prefer_codes: Option<&[String]>,
) {
    // The labels read times, changes and cancelled trains only, never
    // `liveFeasible`.
    let summaries = journey_summaries(segments, interchange, 0);
    if summaries.is_empty() {
        return;
    }
    let direction = match time {
        TimeBound::DepartAfter(_) => Direction::DepartAfter,
        TimeBound::ArriveBy(_) => Direction::ArriveBy,
    };
    let rank = |j: usize| {
        let summary = &summaries[j];
        trip_planner::options::rank(
            direction,
            summary.departure_min,
            summary.arrival_min,
            summary.change_count,
        )
    };
    let count = summaries.len();
    // The live re-plans can run out on a journey whose train turned out to
    // be cancelled: nobody can take it, however early it is booked to arrive.
    let has_cancelled_train = |j: usize| {
        segments
            .iter()
            .flat_map(|segment| &segment.itineraries[j].legs)
            .any(|leg| {
                matches!(leg, PlannedLeg::Train { live: Some(Some(live)), .. } if live.cancelled)
            })
    };
    let fastest = (0..count)
        .filter(|&j| !has_cancelled_train(j))
        .min_by_key(|&j| rank(j));
    let fewest = summaries.iter().map(|s| s.change_count).min();
    let varied = summaries.iter().any(|s| Some(s.change_count) != fewest);
    let fewest_changes = (0..count)
        .filter(|&j| varied && Some(summaries[j].change_count) == fewest)
        .min_by_key(|&j| rank(j));
    for j in 0..count {
        let mut labels = Vec::new();
        if fastest == Some(j) {
            labels.push(match direction {
                Direction::DepartAfter => OptionLabel::Fastest,
                Direction::ArriveBy => OptionLabel::LeavesLatest,
            });
        }
        if fewest_changes == Some(j) {
            labels.push(OptionLabel::FewestChanges);
        }
        // One that beats the best of its search is more than another train.
        let alternative = segments[0].itineraries[j]
            .alternative
            .as_ref()
            .filter(|a| fastest != Some(j) || a.kind != AlternativeKind::NextDeparture);
        if let Some(alternative) = alternative {
            labels.push(alternative.label(direction));
        }
        if let Some(codes) = prefer_codes
            && segments[0].itineraries[j].operator_only
        {
            labels.push(OptionLabel::OperatorOnly {
                operators: codes.to_vec(),
            });
        }
        for segment in segments.iter_mut() {
            segment.itineraries[j].labels.clone_from(&labels);
        }
    }
}

/// Labels a `results=departures` plan's other routes
/// ([`OptionLabel::Alternative`]), and nothing else: which departure is
/// fastest depends on every page a client holds, not on one.
pub fn label_alternatives(segments: &mut [SegmentResult]) {
    for itinerary in segments.iter_mut().flat_map(|s| &mut s.itineraries) {
        itinerary.labels = itinerary
            .alternative
            .iter()
            .map(|alternative| OptionLabel::Alternative {
                via_crs: alternative.via_crs.clone(),
            })
            .collect();
    }
}

/// The per-segment chained planner (the only planner before 2026-09-29):
/// each segment searched on its own, later ones chained from the previous
/// arrival (depart-after) or earlier ones from the next departure
/// (arrive-by). [`plan_trip`] uses it for trips without waypoints, and to
/// explain a joint plan that finds nothing.
///
/// Depart-after chains forwards as [`plan_via_waypoints`] documents.
/// Arrive-by chains backwards: the LAST segment is searched to arrive by
/// the caller's time, and each earlier one to arrive by
/// [`chain_deadline_min`] of the one after it; when a segment finds nothing,
/// every EARLIER one is validated but not searched. The avoid lists apply
/// to every segment.
///
/// An OR-choice waypoint (2026-10-07) is a segment end of every station it
/// names, so a chained segment may leave from a different member than the
/// previous one reached. That is looser than the joint search, which is
/// fine for what this is used for with waypoints: finding the segment an
/// infeasible plan fails on.
fn plan_chained(input: &TripPlanInput<'_>) -> Result<Vec<SegmentResult>, String> {
    let interchange = input.search.interchange;
    let extra = input.search.change_extra_minutes();
    let mut stops: Vec<&str> = vec![input.origin_crs];
    stops.extend(input.waypoints.iter().map(String::as_str));
    stops.push(input.destination_crs);
    let pairs: Vec<(&str, &str)> = stops.windows(2).map(|pair| (pair[0], pair[1])).collect();
    let resolved = pairs
        .iter()
        .map(|&(from, to)| {
            input
                .segment_tiplocs(from, to)
                .map_err(|msg| format!("{from} -> {to}: {msg}"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let empty = |from: &str, to: &str| SegmentResult {
        origin_crs: from.to_string(),
        destination_crs: to.to_string(),
        itineraries: Vec::new(),
        capped_by_max_changes: false,
        depart_after_min: None,
        arrive_by_min: None,
        no_result_reason: None,
        reached: input.search.series.map(|_| Reached::default()),
    };

    let mut segments: Vec<SegmentResult> = Vec::with_capacity(pairs.len());
    match input.time {
        TimeBound::DepartAfter(first) => {
            for (&(from, to), (from_tiplocs, to_tiplocs)) in pairs.iter().zip(&resolved) {
                let start = match segments.last() {
                    None => Some(first),
                    Some(previous) => chain_ready_min(&previous.itineraries, interchange, extra),
                };
                let Some(start) = start else {
                    segments.push(empty(from, to));
                    continue;
                };
                let (itineraries, capped) = input
                    .search
                    .search_tiplocs(from_tiplocs, to_tiplocs, TimeBound::DepartAfter(start))
                    .map_err(|msg| format!("{from} -> {to}: {msg}"))?;
                segments.push(SegmentResult {
                    itineraries,
                    capped_by_max_changes: capped,
                    depart_after_min: Some(start),
                    ..empty(from, to)
                });
            }
        }
        TimeBound::ArriveBy(last) => {
            for (&(from, to), (from_tiplocs, to_tiplocs)) in pairs.iter().zip(&resolved).rev() {
                let deadline = match segments.last() {
                    None => Some(last),
                    Some(next) => chain_deadline_min(&next.itineraries, interchange, extra),
                };
                let Some(deadline) = deadline else {
                    segments.push(empty(from, to));
                    continue;
                };
                let (itineraries, capped) = input
                    .search
                    .search_tiplocs(from_tiplocs, to_tiplocs, TimeBound::ArriveBy(deadline))
                    .map_err(|msg| format!("{from} -> {to}: {msg}"))?;
                segments.push(SegmentResult {
                    itineraries,
                    capped_by_max_changes: capped,
                    arrive_by_min: Some(deadline),
                    ..empty(from, to)
                });
            }
            segments.reverse();
        }
    }

    // A `direct` list (DS-398) is merged with a fastest series that
    // explains its own empty segment.
    if input.search.results == "direct" {
        return Ok(segments);
    }
    for index in 0..segments.len() {
        if !segments[index].itineraries.is_empty() {
            continue;
        }
        let reason = explain_empty_segment(input, &segments, index);
        segments[index].no_result_reason = Some(reason);
    }
    Ok(segments)
}

/// `HH:MM`, plus ` (+n day)` past midnight of the service date.
fn clock_label(minutes: u32) -> String {
    let (time, day_offset) = minutes_to_clock(minutes);
    let clock = time.format("%H:%M").to_string();
    match day_offset {
        0 => clock,
        1 => format!("{clock} (+1 day)"),
        days => format!("{clock} (+{days} days)"),
    }
}

/// Far enough past any service day's last call that "arrive by then" means
/// "arrive at all".
const END_OF_SERVICE_DAYS_MIN: u32 = 4 * 1440;

/// "using only VT, GR" / "avoiding LT" -- how a message describes an
/// operator filter.
fn describe_rule(rule: &trip_planner::OperatorRule) -> String {
    let codes = rule.operators.codes().join(", ");
    match rule.mode {
        trip_planner::OperatorMode::Only => format!("using only {codes}"),
        trip_planner::OperatorMode::Avoid => format!("avoiding operators {codes}"),
    }
}

/// The wire name of `rule`'s constraint.
fn rule_constraint(rule: &trip_planner::OperatorRule) -> &'static str {
    match rule.mode {
        trip_planner::OperatorMode::Only => "operator",
        trip_planner::OperatorMode::Avoid => "avoidOperator",
    }
}

/// Whether anything `rule` allows runs in `search`'s graph at all: an
/// "only" rule whose operators run nothing that day finds nothing anywhere.
fn rule_runs_at_all(search: &SegmentSearch<'_>, rule: &trip_planner::OperatorRule) -> bool {
    if rule.mode == trip_planner::OperatorMode::Avoid {
        return true;
    }
    search
        .connections
        .iter()
        .any(|c| !c.operator.is_unknown() && rule.operators.contains(c.operator))
        || search
            .interchange
            .fixed_links_from_crs
            .values()
            .flatten()
            .any(|link| !link.operator.is_unknown() && rule.operators.contains(link.operator))
}

/// The operator filter's part of [`explain_empty_segment`] (spec 2026-10-31
/// §6.5, steps 3): `Some` when the filter alone is to blame -- dropping it
/// (keeping the station lists, `lists_only`) finds an itinerary -- or when
/// none of an "only" filter's operators runs that day. `linkOperators`
/// names the link-only networks (the Tube, the DLR, trams) whose links or
/// rides the route needs, found by a search that applies the filter to CIF
/// trains only.
fn explain_operator_rule(
    input: &TripPlanInput<'_>,
    rule: &trip_planner::OperatorRule,
    bound: TimeBound,
    found: &dyn Fn(TimeBound, Option<&Restrictions>) -> Option<trip_planner::Journey>,
    lists_only: Option<&Restrictions>,
    (from, to, phrase, date): (&str, &str, &str, NaiveDate),
) -> Option<NoResultReason> {
    let search = &input.search;
    let codes = rule.operators.codes();
    let constraint = rule_constraint(rule);
    let described = describe_rule(rule);
    if !rule_runs_at_all(search, rule) {
        return Some(NoResultReason {
            constraint,
            values: codes.clone(),
            message: format!(
                "None of the chosen operators ({}) runs on {date}.",
                codes.join(", ")
            ),
            link_operators: Vec::new(),
        });
    }
    found(bound, lists_only)?;
    // With the filter on trains only: does relaxing the links do it?
    let trains_only = lists_only
        .cloned()
        .unwrap_or_default()
        .with_operator_rule(rule.clone().cif_trains_only());
    let link_operators = found(bound, Some(&trains_only))
        .map(|journey| refused_link_operators(search, rule, &journey))
        .unwrap_or_default();
    let message = if link_operators.is_empty() {
        format!(
            "No itinerary from {from} to {to} {phrase} on {date} while {described}; one exists \
             with other operators."
        )
    } else {
        format!(
            "No itinerary from {from} to {to} {phrase} on {date} while {described}: the route \
             needs {}, which this filter leaves out.",
            link_operators.join(", ")
        )
    };
    Some(NoResultReason {
        constraint,
        values: codes,
        message,
        link_operators,
    })
}

/// The operators `rule` refuses among the links and transit rides
/// `journey` takes: what a "trains only" search used that the full filter
/// did not allow.
fn refused_link_operators(
    search: &SegmentSearch<'_>,
    rule: &trip_planner::OperatorRule,
    journey: &trip_planner::Journey,
) -> Vec<String> {
    let mut refused: Vec<schedule_query::OperatorId> = Vec::new();
    let mut note = |operator: schedule_query::OperatorId| {
        if !rule.allows(operator) && !refused.contains(&operator) {
            refused.push(operator);
        }
    };
    for leg in &journey.legs {
        match leg {
            JourneyLeg::Transfer(transfer) => {
                let crs = |tiploc: &str| {
                    search
                        .interchange
                        .tiploc_to_crs
                        .get(schedule_query::normalize_tiploc(tiploc))
                        .cloned()
                };
                if let (Some(from), Some(to)) =
                    (crs(&transfer.from_tiploc), crs(&transfer.to_tiploc))
                {
                    for link in schedule_query::fixed_links_between(search.interchange, &from, &to)
                    {
                        if link.mode == transfer.mode && link.minutes == transfer.minutes {
                            note(link.operator);
                        }
                    }
                }
            }
            JourneyLeg::Train(train) => {
                if crate::data::transit_planning::is_transit_uid(&train.uid) {
                    // The trip's connections carry its operator (a `tfl`
                    // trip's follows its line's mode); a scan, as this runs
                    // only to explain an empty result.
                    let operator = search
                        .connections
                        .iter()
                        .find(|connection| connection.uid == train.uid.as_str())
                        .map_or_else(
                            || crate::data::planner_operators::transit_operator(&train.uid, None),
                            |connection| connection.operator,
                        );
                    note(operator);
                }
            }
        }
    }
    refused.sort();
    refused
        .into_iter()
        .filter_map(schedule_query::OperatorId::code)
        .collect()
}

/// See [`NoResultReason`]. Adapted from `train-mcp`'s `attributeFailure`:
/// re-run the segment without the avoid lists, and blame them if that
/// finds something -- narrowed here to the single list whose removal is
/// enough, when there is one. Only then is the time (or the route itself)
/// blamed. Costs a few extra CSA searches, and only for an empty segment.
#[expect(
    clippy::too_many_lines,
    reason = "long but linear; splitting it would scatter its shared state across helpers"
)]
fn explain_empty_segment(
    input: &TripPlanInput<'_>,
    segments: &[SegmentResult],
    index: usize,
) -> NoResultReason {
    let segment = &segments[index];
    let (from, to) = (
        segment.origin_crs.as_str(),
        segment.destination_crs.as_str(),
    );
    let search = &input.search;
    let bound = match (segment.depart_after_min, segment.arrive_by_min) {
        (Some(start), _) => TimeBound::DepartAfter(start),
        (None, Some(deadline)) => TimeBound::ArriveBy(deadline),
        (None, None) => {
            return match input.time {
                TimeBound::DepartAfter(_) => {
                    let previous = &segments[index - 1];
                    NoResultReason {
                        link_operators: Vec::new(),
                        constraint: "previousSegment",
                        values: vec![format!(
                            "{} -> {}",
                            previous.origin_crs, previous.destination_crs
                        )],
                        message: format!(
                            "{from} -> {to} was not searched: the {} -> {} segment found no \
                             itinerary to continue from.",
                            previous.origin_crs, previous.destination_crs
                        ),
                    }
                }
                TimeBound::ArriveBy(_) => {
                    let next = &segments[index + 1];
                    NoResultReason {
                        link_operators: Vec::new(),
                        constraint: "nextSegment",
                        values: vec![format!("{} -> {}", next.origin_crs, next.destination_crs)],
                        message: format!(
                            "{from} -> {to} was not searched: the {} -> {} segment found no \
                             itinerary to connect into.",
                            next.origin_crs, next.destination_crs
                        ),
                    }
                }
            };
        }
    };
    let phrase = match bound {
        TimeBound::DepartAfter(start) => format!("departing after {}", clock_label(start)),
        TimeBound::ArriveBy(deadline) => format!("arriving by {}", clock_label(deadline)),
    };
    let date = search.date;

    if segment.capped_by_max_changes {
        return NoResultReason {
            link_operators: Vec::new(),
            constraint: "maxChanges",
            values: vec![search.max_changes.to_string()],
            message: format!(
                "No itinerary from {from} to {to} {phrase} on {date} has {} or fewer changes; \
                 one with more exists. Raise maxChanges (at most {MAX_CHANGES_LIMIT}) or use \
                 results=fastest.",
                search.max_changes
            ),
        };
    }

    let Ok((from_tiplocs, to_tiplocs)) = input.segment_tiplocs(from, to) else {
        // Validated before any search; unreachable.
        return NoResultReason {
            link_operators: Vec::new(),
            constraint: "noRoute",
            values: Vec::new(),
            message: format!("No itinerary from {from} to {to}."),
        };
    };
    let found = |bound: TimeBound, restrictions: Option<&Restrictions>| {
        search.fastest(&from_tiplocs, &to_tiplocs, bound, restrictions)
    };

    // The traveller's extra change minutes (DS-798) are not a restriction
    // to blame: every variant below keeps them, and "unrestricted" is the
    // search with them alone.
    let extra = search.change_extra_minutes();
    let with_extra = |base: Option<Restrictions>| -> Option<Restrictions> {
        match base {
            _ if extra == 0 => base,
            Some(base) => Some(base.with_change_extra_minutes(extra)),
            None => Some(Restrictions::default().with_change_extra_minutes(extra)),
        }
    };
    let unrestricted = with_extra(None);
    let restricted = search.restrictions.is_some_and(|r| !r.is_empty());
    let rule = search
        .restrictions
        .and_then(Restrictions::operator_rule)
        .cloned();
    // The station-list restrictions of `lists`, with the operator rule (if
    // any) put back: every variant tried below keeps what it doesn't drop.
    let station_variant = |lists: &AvoidLists, with_rule: bool| -> Option<Restrictions> {
        let base = build_restrictions(search.connections, search.interchange, input.passes, lists)
            .ok()
            .flatten();
        with_extra(match (&rule, with_rule) {
            (Some(rule), true) => Some(base.unwrap_or_default().with_operator_rule(rule.clone())),
            _ => base,
        })
    };
    if restricted && found(bound, unrestricted.as_ref()).is_some() {
        if let Some(rule) = &rule
            && let Some(reason) = explain_operator_rule(
                input,
                rule,
                bound,
                &found,
                station_variant(input.avoid, false).as_ref(),
                (from, to, &phrase, date),
            )
        {
            return reason;
        }
        let active: Vec<(&'static str, &[String])> = input
            .avoid
            .lists()
            .into_iter()
            .filter(|(_, codes)| !codes.is_empty())
            .collect();
        // The station lists alone, the operator rule kept: one of them is to
        // blame when dropping it finds something.
        let lists_alone = rule.is_none()
            || found(
                bound,
                station_variant(&AvoidLists::default(), true).as_ref(),
            )
            .is_some();
        let single = if !lists_alone {
            None
        } else if active.len() == 1 {
            Some(active[0])
        } else {
            active.iter().copied().find(|(name, _)| {
                let variant = station_variant(&input.avoid.without(name), true);
                found(bound, variant.as_ref()).is_some()
            })
        };
        let (constraint, values, described) = if let Some((name, codes)) = single {
            (name, codes.to_vec(), describe_list(name, codes))
        } else {
            let mut values = input.avoid.all_codes();
            let mut described: Vec<String> = active
                .iter()
                .map(|(name, codes)| describe_list(name, codes))
                .collect();
            if let Some(rule) = &rule {
                values.extend(rule.operators.codes());
                described.push(describe_rule(rule));
            }
            ("avoidCombined", values, described.join(" and "))
        };
        return NoResultReason {
            constraint,
            values,
            message: format!(
                "No itinerary from {from} to {to} {phrase} on {date} while {described}; one \
                 exists without that restriction."
            ),
            link_operators: Vec::new(),
        };
    }

    let under = if restricted {
        let mut described: Vec<String> = input
            .avoid
            .lists()
            .into_iter()
            .filter(|(_, codes)| !codes.is_empty())
            .map(|(name, codes)| describe_list(name, codes))
            .collect();
        described.extend(rule.as_ref().map(describe_rule));
        format!(" while {}", described.join(" and "))
    } else {
        String::new()
    };
    let restrictions = search.restrictions;
    match bound {
        TimeBound::ArriveBy(deadline) => {
            if let Some(earliest) = found(TimeBound::DepartAfter(0), restrictions) {
                return NoResultReason {
                    link_operators: Vec::new(),
                    constraint: "arriveBy",
                    values: vec![clock_label(deadline)],
                    message: format!(
                        "No itinerary from {from} arrives at {to} by {} on {date}{under}; the \
                         earliest arrival is {}, leaving at {}.",
                        clock_label(deadline),
                        clock_label(earliest.arrival_min),
                        clock_label(earliest.departure_min)
                    ),
                };
            }
        }
        TimeBound::DepartAfter(start) => {
            let last = trip_planner::latest_departure(
                &search.arrive_by_options(&from_tiplocs, &to_tiplocs, END_OF_SERVICE_DAYS_MIN),
                search.overlay,
                restrictions,
            );
            if let Some(last) = last {
                return NoResultReason {
                    link_operators: Vec::new(),
                    constraint: "departAfter",
                    values: vec![clock_label(start)],
                    message: format!(
                        "No itinerary from {from} to {to} departs after {} on {date}{under}; \
                         the last one that gets there leaves at {}.",
                        clock_label(start),
                        clock_label(last)
                    ),
                };
            }
        }
    }
    NoResultReason {
        link_operators: Vec::new(),
        constraint: "noRoute",
        values: Vec::new(),
        message: format!("No itinerary from {from} to {to} runs at all on {date}{under}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn interchange_with(crs_to_tiplocs: &[(&str, &str)]) -> InterchangeData {
        interchange_with_change_times(crs_to_tiplocs, &[])
    }

    fn interchange_with_change_times(
        crs_to_tiplocs: &[(&str, &str)],
        change_times: &[(&str, i32)],
    ) -> InterchangeData {
        let mut data = InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        };
        for (crs, tiploc) in crs_to_tiplocs {
            data.tiploc_to_crs
                .insert((*tiploc).to_string(), (*crs).to_string());
            data.crs_to_tiplocs
                .entry((*crs).to_string())
                .or_default()
                .push((*tiploc).to_string());
        }
        for (tiploc, change_time) in change_times {
            data.change_time_by_tiploc
                .insert((*tiploc).to_string(), *change_time);
        }
        data
    }

    fn conn(uid: &str, from: &str, to: &str, dep: u32, arr: u32) -> schedule_query::Connection {
        schedule_query::Connection {
            operator: schedule_query::OperatorId::UNKNOWN,
            uid: uid.to_string().into(),
            from_tiploc: from.to_string().into(),
            to_tiploc: to.to_string().into(),
            departure_min: dep,
            arrival_min: arr,
            working_departure_min: dep,
            working_arrival_min: arr,
            can_board: true,
            can_alight: true,
        }
    }

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 9, 23).unwrap()
    }

    /// From AAA by the Tube `links` (`from`, `to`, minutes, first and last
    /// `HHMM`) and the train BBB to CCC at `departs`, 5 minutes to change:
    /// what [`latest_start`] says, and the plan after [`leave_just_in_time`].
    /// The train is planned at `departs` and then found to leave at `left`.
    fn set_off(
        links: &[(&str, &str, i32, &str, &str)],
        waypoints: &[&str],
        time: TimeBound,
        departs: u32,
        left: u32,
    ) -> (LatestStart, Vec<SegmentResult>) {
        let mut interchange = interchange_with_change_times(
            &[("AAA", "A"), ("BBB", "B"), ("CCC", "C"), ("DDD", "D")],
            &[("A", 5), ("B", 5), ("C", 5), ("D", 5)],
        );
        for (from, to, minutes, first, last) in links {
            interchange
                .fixed_links_from_crs
                .entry((*from).to_string())
                .or_default()
                .push(schedule_query::FixedLink {
                    mode: "TUBE".to_string(),
                    to_crs: (*to).to_string(),
                    minutes: *minutes,
                    valid_from: (*first).to_string(),
                    valid_to: (*last).to_string(),
                    days_mask: "1111111".to_string(),
                    operator: schedule_query::OperatorId::UNKNOWN,
                    only_without: schedule_query::OperatorId::UNKNOWN,
                });
        }
        let connections = vec![conn("U1", "B", "C", departs, departs + 30)];
        let waypoints: Vec<String> = waypoints.iter().map(ToString::to_string).collect();
        let mut segments = plan_trip(&TripPlanInput {
            search: SegmentSearch {
                series: None,
                count: None,
                prefer: None,
                connections: &connections,
                interchange: &interchange,
                date: date(),
                results: "fastest",
                max_changes: 4,
                overlay: None,
                restrictions: None,
                alternatives: false,
            },
            passes: None,
            avoid: &AvoidLists::default(),
            origin_crs: "AAA",
            waypoints: &waypoints,
            waypoint_codes: None,
            destination_crs: "CCC",
            vias: &[],
            via_search: None,
            time,
        })
        .unwrap();
        for leg in segments
            .iter_mut()
            .flat_map(|segment| &mut segment.itineraries[0].legs)
        {
            if let PlannedLeg::Train { departure_min, .. } = leg {
                *departure_min = left;
            }
        }
        let latest = latest_start(&segments, 0, &interchange, date(), 0);
        leave_just_in_time(&mut segments, &interchange, date(), 0);
        (latest, segments)
    }

    #[test]
    fn a_leading_transfer_starts_while_it_still_runs_in_the_same_minutes() {
        let depart = TimeBound::DepartAfter;
        let at = |hour: u32, minute: u32| hour * 60 + minute;
        let starts = |links: &[(&str, &str, i32, &str, &str)], time, departs, left| {
            let (latest, segments) = set_off(links, &[], time, departs, left);
            let itinerary = &segments[0].itineraries[0];
            assert_eq!(
                itinerary.total_duration_minutes,
                itinerary.arrival_min - itinerary.departure_min
            );
            (latest, itinerary.departure_min)
        };
        let by = |start: u32| (LatestStart::By(vec![start]), start);

        // 14 minutes until 19:00, 19 from 19:01: for the 19:22, not 19:03.
        let slower = [
            ("AAA", "BBB", 14, "0000", "1900"),
            ("AAA", "BBB", 19, "1901", "2359"),
        ];
        let train = at(19, 22);
        assert_eq!(
            starts(&slower, depart(at(18, 0)), train, train),
            by(at(19, 0))
        );
        // Earlier in the day the hours change nothing.
        let train = at(18, 22);
        assert_eq!(
            starts(&slower, depart(at(17, 0)), train, train),
            by(at(18, 3))
        );
        // Searched by arrival, on a train then found to leave later.
        assert_eq!(
            starts(
                &slower,
                TimeBound::ArriveBy(at(20, 30)),
                at(18, 50),
                at(19, 22)
            ),
            by(at(19, 0))
        );

        // The last is at 23:59: for the 00:30, not 00:15.
        let evening = [("AAA", "BBB", 10, "0500", "2359")];
        let train = at(24, 30);
        assert_eq!(
            starts(&evening, depart(at(23, 50)), train, train),
            by(at(23, 59))
        );
        // One that runs all night can start after midnight.
        let all_night = [("AAA", "BBB", 10, "0000", "2359")];
        assert_eq!(
            starts(&all_night, depart(at(23, 50)), train, train),
            by(at(24, 15))
        );

        // Two links, each by its own start: the second's last is at 22:00.
        let two = [
            ("AAA", "DDD", 10, "0000", "2359"),
            ("DDD", "BBB", 10, "0500", "2200"),
        ];
        let train = at(23, 0);
        assert_eq!(
            starts(&two, depart(at(21, 0)), train, train),
            by(at(21, 50))
        );

        // The first Tube is at 05:30, and the 06:00 left at 05:40.
        let first = [("AAA", "BBB", 10, "0530", "2359")];
        assert_eq!(
            starts(&first, depart(at(5, 30)), at(6, 0), at(5, 40)),
            (LatestStart::Never, at(5, 30))
        );
    }

    #[test]
    fn a_walk_to_a_waypoint_starts_in_time_for_the_train_after_it() {
        let (latest, segments) = set_off(
            &[("AAA", "BBB", 10, "0000", "2359")],
            &["BBB"],
            TimeBound::DepartAfter(420),
            480,
            480,
        );
        // 5 minutes to change at BBB, then the 08:00.
        assert_eq!(latest, LatestStart::By(vec![465, 480]));
        let times: Vec<(u32, u32, u32)> = segments
            .iter()
            .map(|segment| {
                let itinerary = &segment.itineraries[0];
                (
                    itinerary.departure_min,
                    itinerary.arrival_min,
                    itinerary.total_duration_minutes,
                )
            })
            .collect();
        assert_eq!(times, [(465, 475, 10), (480, 510, 30)]);
        assert_eq!(segments[1].depart_after_min, Some(480));
    }

    #[test]
    fn an_unresolvable_origin_crs_is_a_clear_error() {
        let interchange = interchange_with(&[("MKC", "MILTNKC")]);
        let result = plan_segment(
            &[],
            &interchange,
            date(),
            "ZZZ",
            "MKC",
            NaiveTime::MIN,
            "fastest",
            DEFAULT_MAX_CHANGES,
        );
        assert!(result.unwrap_err().contains("ZZZ"));
    }

    #[test]
    fn the_default_max_changes_setting_parses_clamps_and_falls_back() {
        // Unset, empty and blank: the code default.
        assert_eq!(parse_default_max_changes(None), DEFAULT_MAX_CHANGES);
        assert_eq!(parse_default_max_changes(Some("")), DEFAULT_MAX_CHANGES);
        assert_eq!(parse_default_max_changes(Some("  ")), DEFAULT_MAX_CHANGES);
        // Valid, with whitespace.
        for value in LEGACY_DEFAULT_MAX_CHANGES..=MAX_CHANGES_LIMIT {
            assert_eq!(parse_default_max_changes(Some(&value.to_string())), value);
        }
        assert_eq!(parse_default_max_changes(Some(" 6 ")), 6);
        // Clamped: below the floor, above the hard cap, and beyond u32.
        assert_eq!(parse_default_max_changes(Some("0")), 2);
        assert_eq!(parse_default_max_changes(Some("1")), 2);
        assert_eq!(parse_default_max_changes(Some("13")), 12);
        assert_eq!(parse_default_max_changes(Some("99")), 12);
        assert_eq!(parse_default_max_changes(Some("99999999999999999999")), 12);
        // Garbage: the code default.
        for bad in ["abc", "-1", "2.5", "4x", "true", "1e1"] {
            assert_eq!(
                parse_default_max_changes(Some(bad)),
                DEFAULT_MAX_CHANGES,
                "{bad}"
            );
        }
        // The code default is itself inside its own bounds.
        assert!((LEGACY_DEFAULT_MAX_CHANGES..=MAX_CHANGES_LIMIT).contains(&DEFAULT_MAX_CHANGES));
        assert_eq!(DEFAULT_MAX_CHANGES, 8);
    }

    /// Raising the options default must not move `fastest`'s warning: the
    /// recommended threshold is its own constant.
    #[test]
    fn the_recommended_changes_threshold_is_separate_from_the_options_default() {
        assert_eq!(RECOMMENDED_CHANGES, 4);
        let (connections, interchange) = three_change_only_network();
        let (itineraries, _) = plan_segment(
            &connections,
            &interchange,
            date(),
            "EUS",
            "MKC",
            NaiveTime::MIN,
            "fastest",
            RECOMMENDED_CHANGES,
        )
        .unwrap();
        assert_eq!(itineraries[0].exceeds_recommended_changes, Some(false));
    }

    #[test]
    fn fastest_mode_flags_a_result_needing_more_than_the_cap() {
        // Three changes: EUS -> A -> B -> C -> MKC, all changes instant
        // (0-minute change times), so CSA finds this as the only, fastest
        // route -- and it must still be returned, flagged.
        let connections = vec![
            conn("U1", "EUSTON", "A", 480, 490),
            conn("U2", "A", "B", 490, 500),
            conn("U3", "B", "C", 500, 510),
            conn("U4", "C", "MKC", 510, 520),
        ];
        let interchange = interchange_with_change_times(
            &[("EUS", "EUSTON"), ("MKC", "MKC")],
            &[("EUSTON", 0), ("A", 0), ("B", 0), ("C", 0), ("MKC", 0)],
        );
        let (itineraries, _) = plan_segment(
            &connections,
            &interchange,
            date(),
            "EUS",
            "MKC",
            NaiveTime::MIN,
            "fastest",
            2,
        )
        .unwrap();
        assert_eq!(itineraries.len(), 1);
        assert_eq!(itineraries[0].change_count, 3);
        assert_eq!(itineraries[0].exceeds_recommended_changes, Some(true));
    }

    #[test]
    fn options_mode_excludes_results_over_the_cap_but_flags_when_capped() {
        let connections = vec![
            // Within-cap: 2 changes, arrives 520.
            conn("U1", "EUSTON", "A", 480, 495),
            conn("U2", "A", "B", 495, 510),
            conn("U3", "B", "MKC", 510, 520),
            // Over-cap but strictly faster: 3 changes, arrives 505.
            conn("F1", "EUSTON", "P", 480, 485),
            conn("F2", "P", "Q", 485, 490),
            conn("F3", "Q", "R", 490, 495),
            conn("F4", "R", "MKC", 495, 505),
        ];
        let interchange = interchange_with_change_times(
            &[("EUS", "EUSTON"), ("MKC", "MKC")],
            &[
                ("EUSTON", 0),
                ("A", 0),
                ("B", 0),
                ("P", 0),
                ("Q", 0),
                ("R", 0),
                ("MKC", 0),
            ],
        );
        let (itineraries, capped) = plan_segment(
            &connections,
            &interchange,
            date(),
            "EUS",
            "MKC",
            NaiveTime::MIN,
            "options",
            2,
        )
        .unwrap();
        assert!(itineraries.iter().all(|i| i.change_count <= 2));
        assert!(
            capped,
            "a strictly faster, over-cap itinerary exists and must be flagged"
        );
    }

    /// Four instant-change hops `EUS -> A -> B -> C -> MKC`: the ONLY route,
    /// needing exactly 3 changes. Shared by the `max_changes` tests below.
    fn three_change_only_network() -> (Vec<schedule_query::Connection>, InterchangeData) {
        let connections = vec![
            conn("U1", "EUSTON", "A", 480, 490),
            conn("U2", "A", "B", 490, 500),
            conn("U3", "B", "C", 500, 510),
            conn("U4", "C", "MKC", 510, 520),
        ];
        let interchange = interchange_with_change_times(
            &[("EUS", "EUSTON"), ("MKC", "MKC")],
            &[("EUSTON", 0), ("A", 0), ("B", 0), ("C", 0), ("MKC", 0)],
        );
        (connections, interchange)
    }

    /// A route needing exactly `changes` changes (one train per hop, every
    /// change free).
    fn chain_network(changes: u32) -> (Vec<schedule_query::Connection>, InterchangeData) {
        let stops: Vec<String> = (0..=changes + 1)
            .map(|i| match i {
                0 => "EUSTON".to_string(),
                i if i == changes + 1 => "MKC".to_string(),
                i => format!("H{i}"),
            })
            .collect();
        let connections = stops
            .windows(2)
            .zip(0u32..)
            .map(|(pair, hop)| {
                conn(
                    &format!("U{hop}"),
                    &pair[0],
                    &pair[1],
                    480 + 10 * hop,
                    490 + 10 * hop,
                )
            })
            .collect();
        let change_times: Vec<(&str, i32)> = stops.iter().map(|t| (t.as_str(), 0)).collect();
        let interchange =
            interchange_with_change_times(&[("EUS", "EUSTON"), ("MKC", "MKC")], &change_times);
        (connections, interchange)
    }

    /// The raised ceilings (6 on 2026-10-06, 12 on 2026-10-24): routes of 5
    /// to 12 changes are found exactly when `maxChanges` allows them, and
    /// flagged as capped one below.
    #[test]
    fn options_mode_reaches_every_change_count_up_to_the_ceiling() {
        assert_eq!(MAX_CHANGES_LIMIT, 12);
        for changes in [5, 6, 7, 11, MAX_CHANGES_LIMIT] {
            let (connections, interchange) = chain_network(changes);
            let plan = |max_changes| {
                plan_segment(
                    &connections,
                    &interchange,
                    date(),
                    "EUS",
                    "MKC",
                    NaiveTime::MIN,
                    "options",
                    max_changes,
                )
                .unwrap()
            };
            let (found, capped) = plan(changes);
            assert_eq!(found.len(), 1, "{changes}: {found:?}");
            assert_eq!(found[0].change_count, changes);
            assert!(!capped);
            let (below, capped_below) = plan(changes - 1);
            assert!(below.is_empty(), "{changes}");
            assert!(capped_below, "{changes}: the headroom round sees it");
            // fastest finds it whatever the cap, flagged against it.
            let (fastest, _) = plan_segment(
                &connections,
                &interchange,
                date(),
                "EUS",
                "MKC",
                NaiveTime::MIN,
                "fastest",
                changes - 1,
            )
            .unwrap();
            assert_eq!(fastest[0].exceeds_recommended_changes, Some(true));
        }
    }

    #[test]
    fn options_mode_finds_a_three_change_route_only_when_the_cap_allows_it() {
        let (connections, interchange) = three_change_only_network();
        let plan = |max_changes| {
            plan_segment(
                &connections,
                &interchange,
                date(),
                "EUS",
                "MKC",
                NaiveTime::MIN,
                "options",
                max_changes,
            )
            .unwrap()
        };

        let (at_two, capped_at_two) = plan(2);
        assert!(at_two.is_empty(), "{at_two:?}");
        assert!(
            capped_at_two,
            "the only route needs 3 changes, so a cap of 2 (the default before 2026-10-24) \
             genuinely bound it"
        );

        for cap in [3, DEFAULT_MAX_CHANGES] {
            let (found, capped) = plan(cap);
            assert_eq!(found.len(), 1, "{cap}: {found:?}");
            assert_eq!(found[0].change_count, 3);
            assert!(!capped);
        }
    }

    /// Proves the headroom round scales with the requested cap rather than
    /// staying pinned to the default: a 4-change-only route must be reported
    /// as `capped` at `max_changes = 3` (which needs RAPTOR round 5, i.e.
    /// `max_rounds(3)`), and found at `max_changes = 4` (the upper limit).
    #[test]
    fn the_headroom_round_scales_with_the_requested_cap() {
        let connections = vec![
            conn("U1", "EUSTON", "A", 480, 490),
            conn("U2", "A", "B", 490, 500),
            conn("U3", "B", "C", 500, 510),
            conn("U4", "C", "D", 510, 520),
            conn("U5", "D", "MKC", 520, 530),
        ];
        let interchange = interchange_with_change_times(
            &[("EUS", "EUSTON"), ("MKC", "MKC")],
            &[
                ("EUSTON", 0),
                ("A", 0),
                ("B", 0),
                ("C", 0),
                ("D", 0),
                ("MKC", 0),
            ],
        );
        let plan = |max_changes| {
            plan_segment(
                &connections,
                &interchange,
                date(),
                "EUS",
                "MKC",
                NaiveTime::MIN,
                "options",
                max_changes,
            )
            .unwrap()
        };

        let (at_three, capped_at_three) = plan(3);
        assert!(at_three.is_empty(), "{at_three:?}");
        assert!(
            capped_at_three,
            "max_rounds(3) must include a headroom round deep enough to see the 4-change route"
        );

        let (at_limit, capped_at_limit) = plan(MAX_CHANGES_LIMIT);
        assert_eq!(at_limit.len(), 1, "{at_limit:?}");
        assert_eq!(at_limit[0].change_count, 4);
        assert!(!capped_at_limit);
    }

    #[test]
    fn fastest_mode_flags_against_the_requested_cap_not_the_default() {
        let (connections, interchange) = three_change_only_network();
        let flag = |max_changes| {
            let (itineraries, capped) = plan_segment(
                &connections,
                &interchange,
                date(),
                "EUS",
                "MKC",
                NaiveTime::MIN,
                "fastest",
                max_changes,
            )
            .unwrap();
            assert!(!capped, "fastest mode never reports cappedByMaxChanges");
            assert_eq!(itineraries.len(), 1);
            itineraries[0].exceeds_recommended_changes
        };
        assert_eq!(flag(2), Some(true));
        assert_eq!(flag(3), Some(false));
        // The default (4 since DS-85, 8 since DS-638) does not flag a 3-change route.
        assert_eq!(flag(DEFAULT_MAX_CHANGES), Some(false));
        assert_eq!(flag(RECOMMENDED_CHANGES), Some(false));
    }

    #[test]
    fn planned_leg_normalizes_a_padded_tiploc_before_resolving_its_crs() {
        // Regression test for a final-whole-branch-review finding:
        // `TrainLeg::from_tiploc`/`to_tiploc` come straight off
        // `Connection` (`reconstruct_legs`'s own `boarded.from_tiploc.clone()`
        // in `trip_planner::csa`), which itself comes straight off
        // `schedule_calling_points_full.tiploc` -- still padded, per
        // `data::trip_planning`'s own 2026-09-16 "Unknown location"
        // incident doc comments. `tiploc_to_crs` is bare-keyed (built from
        // `stanox_crs`), so `crs_for_tiploc` must normalize the TIPLOC
        // before the lookup or a padded TIPLOC silently resolves to `None`
        // -- exactly the class of bug that incident was.
        let connections = vec![conn("U1", "EUSTON ", "MKC", 480, 530)];
        let interchange = interchange_with_change_times(
            // Bare-keyed, matching how `tiploc_to_crs`/`crs_to_tiplocs` are
            // really built from `stanox_crs`.
            &[("EUS", "EUSTON"), ("MKC", "MKC")],
            &[("EUSTON", 0), ("MKC", 0)],
        );
        let (itineraries, _) = plan_segment(
            &connections,
            &interchange,
            date(),
            "EUS",
            "MKC",
            NaiveTime::MIN,
            "fastest",
            DEFAULT_MAX_CHANGES,
        )
        .unwrap();
        assert_eq!(itineraries.len(), 1);
        let PlannedLeg::Train {
            origin_crs,
            destination_crs,
            ..
        } = &itineraries[0].legs[0]
        else {
            panic!("expected a train leg, got {:?}", itineraries[0].legs[0]);
        };
        assert_eq!(
            origin_crs.as_deref(),
            Some("EUS"),
            "a padded TIPLOC ('EUSTON ') must still resolve to its CRS against a \
             bare-keyed tiploc_to_crs map"
        );
        assert_eq!(destination_crs.as_deref(), Some("MKC"));
    }

    #[test]
    fn plan_via_waypoints_returns_one_segment_result_per_hop_in_order() {
        // Every existing waypoint test only exercises the FAILURE path.
        // This proves the happy path: a two-segment (one intermediate
        // waypoint) request returns one `SegmentResult` per hop, in order,
        // each with the right origin/destination CRS pair and at least one
        // real itinerary.
        let connections = vec![
            // EUS -> MKC (first hop).
            conn("U1", "EUSTON", "MILTNKC", 480, 530),
            // MKC -> MAN (second hop) -- departs after the first hop
            // arrives, though `plan_via_waypoints` solves each hop
            // independently and doesn't require this ordering.
            conn("U2", "MILTNKC", "MANCPIC", 600, 660),
        ];
        let interchange = interchange_with_change_times(
            &[("EUS", "EUSTON"), ("MKC", "MILTNKC"), ("MAN", "MANCPIC")],
            &[("EUSTON", 0), ("MILTNKC", 0), ("MANCPIC", 0)],
        );

        let segments = plan_via_waypoints(
            &connections,
            &interchange,
            date(),
            "EUS",
            &["MKC".to_string()],
            "MAN",
            NaiveTime::MIN,
            "fastest",
            DEFAULT_MAX_CHANGES,
        )
        .unwrap();

        assert_eq!(segments.len(), 2, "one SegmentResult per hop: {segments:?}");

        assert_eq!(segments[0].origin_crs, "EUS");
        assert_eq!(segments[0].destination_crs, "MKC");
        assert!(
            !segments[0].itineraries.is_empty(),
            "the first hop has a real, findable route and must return at least one itinerary"
        );

        assert_eq!(segments[1].origin_crs, "MKC");
        assert_eq!(segments[1].destination_crs, "MAN");
        assert!(
            !segments[1].itineraries.is_empty(),
            "the second hop has a real, findable route and must return at least one itinerary"
        );
    }

    fn train_uids(itinerary: &PlannedItinerary) -> Vec<&str> {
        itinerary
            .legs
            .iter()
            .filter_map(|leg| match leg {
                PlannedLeg::Train { train_uid, .. } => Some(train_uid.as_str()),
                PlannedLeg::Transfer { .. } => None,
            })
            .collect()
    }

    /// Regression test for the waypoint-chaining bug: every segment after
    /// the first used to search from 00:00, so a `MKC -> MAN` train that
    /// leaves hours BEFORE the `EUS -> MKC` leg even arrives was offered as
    /// the onward connection. Each later segment must search from the
    /// previous segment's arrival plus the waypoint's minimum change time
    /// (10 minutes at MILTNKC here), so both `EARLY` (before the arrival)
    /// and `TIGHT` (5 minutes after it, inside the change time) are out.
    #[test]
    fn a_later_waypoint_segment_departs_after_the_previous_arrival_plus_change_time() {
        let connections = vec![
            conn("EARLY", "MILTNKC", "MANCPIC", 300, 360),
            conn("U1", "EUSTON", "MILTNKC", 480, 530),
            conn("TIGHT", "MILTNKC", "MANCPIC", 535, 595),
            conn("OK", "MILTNKC", "MANCPIC", 545, 605),
        ];
        let interchange = interchange_with_change_times(
            &[("EUS", "EUSTON"), ("MKC", "MILTNKC"), ("MAN", "MANCPIC")],
            &[("EUSTON", 0), ("MILTNKC", 10), ("MANCPIC", 0)],
        );
        for results in ["fastest", "options"] {
            let segments = plan_via_waypoints(
                &connections,
                &interchange,
                date(),
                "EUS",
                &["MKC".to_string()],
                "MAN",
                NaiveTime::from_hms_opt(7, 0, 0).unwrap(),
                results,
                DEFAULT_MAX_CHANGES,
            )
            .unwrap();
            assert_eq!(train_uids(&segments[0].itineraries[0]), ["U1"], "{results}");
            assert!(
                !segments[1].itineraries.is_empty(),
                "{results}: {segments:?}"
            );
            for itinerary in &segments[1].itineraries {
                assert_eq!(
                    train_uids(itinerary),
                    ["OK"],
                    "{results}: the onward segment must depart after the first \
                     segment's 08:50 arrival plus MILTNKC's 10-minute change time"
                );
            }
        }
    }

    /// Day rollover within the service date's window: the first segment
    /// arrives at 23:50, so the onward search starts at 23:55 and must be
    /// able to board a same-service-date train whose call is at 00:15 the
    /// next calendar day (minute 1455), reported with `departureDayOffset 1`.
    #[test]
    fn a_chained_segment_can_board_after_midnight_within_the_service_date() {
        let connections = vec![
            conn("MORNING", "MILTNKC", "MANCPIC", 360, 420),
            conn("LATE", "EUSTON", "MILTNKC", 1380, 1430),
            conn("NIGHT", "MILTNKC", "MANCPIC", 1455, 1520),
        ];
        let interchange = interchange_with_change_times(
            &[("EUS", "EUSTON"), ("MKC", "MILTNKC"), ("MAN", "MANCPIC")],
            &[("EUSTON", 0), ("MILTNKC", 5), ("MANCPIC", 0)],
        );
        let segments = plan_via_waypoints(
            &connections,
            &interchange,
            date(),
            "EUS",
            &["MKC".to_string()],
            "MAN",
            NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
            "fastest",
            DEFAULT_MAX_CHANGES,
        )
        .unwrap();
        assert_eq!(segments[1].depart_after_min, Some(1435));
        let itinerary = &segments[1].itineraries[0];
        assert_eq!(train_uids(itinerary), ["NIGHT"]);
        let PlannedLeg::Train {
            scheduled_departure,
            departure_day_offset,
            service_date,
            ..
        } = &itinerary.legs[0]
        else {
            panic!("expected a train leg");
        };
        assert_eq!(
            *scheduled_departure,
            NaiveTime::from_hms_opt(0, 15, 0).unwrap()
        );
        assert_eq!(*departure_day_offset, 1);
        assert_eq!(
            *service_date,
            date(),
            "still the schedule's own service date"
        );
    }

    /// A segment with nothing to chain from is not searched from 00:00 (which
    /// would reintroduce the bug): it comes back empty with no search time,
    /// while a later bad CRS is still reported against its own segment.
    #[test]
    fn a_segment_after_an_unreachable_one_is_empty_but_still_validated() {
        let connections = vec![
            conn("EARLY", "MILTNKC", "MANCPIC", 300, 360),
            conn("U1", "EUSTON", "MILTNKC", 480, 530),
        ];
        let interchange = interchange_with_change_times(
            &[
                ("EUS", "EUSTON"),
                ("MKC", "MILTNKC"),
                ("MAN", "MANCPIC"),
                ("YRK", "YORK"),
            ],
            &[],
        );
        // MKC -> MAN has no train after 08:55, so MAN -> YRK has no start.
        let segments = plan_via_waypoints(
            &connections,
            &interchange,
            date(),
            "EUS",
            &["MKC".to_string(), "MAN".to_string()],
            "YRK",
            NaiveTime::MIN,
            "fastest",
            DEFAULT_MAX_CHANGES,
        )
        .unwrap();
        assert_eq!(segments.len(), 3);
        assert!(segments[1].itineraries.is_empty(), "{segments:?}");
        assert_eq!(segments[1].depart_after_min, Some(535));
        assert!(segments[2].itineraries.is_empty());
        assert_eq!(segments[2].depart_after_min, None);

        let err = plan_via_waypoints(
            &connections,
            &interchange,
            date(),
            "EUS",
            &["MKC".to_string(), "MAN".to_string()],
            "ZZZ",
            NaiveTime::MIN,
            "fastest",
            DEFAULT_MAX_CHANGES,
        )
        .unwrap_err();
        assert!(err.contains("MAN -> ZZZ"), "{err}");
    }

    /// In `options` mode the next segment chains from the EARLIEST-arriving
    /// option, so every onward option is reachable from at least one choice.
    #[test]
    fn options_mode_chains_from_the_earliest_arriving_option() {
        let connections = vec![
            // Direct but slow (arrives 560) vs one change, fast (arrives 520).
            conn("SLOW", "EUSTON", "MILTNKC", 480, 560),
            conn("F1", "EUSTON", "WATFDJ", 485, 495),
            conn("F2", "WATFDJ", "MILTNKC", 500, 520),
            conn("ONWARD1", "MILTNKC", "MANCPIC", 527, 590),
            conn("ONWARD2", "MILTNKC", "MANCPIC", 570, 630),
        ];
        let interchange = interchange_with_change_times(
            &[("EUS", "EUSTON"), ("MKC", "MILTNKC"), ("MAN", "MANCPIC")],
            &[("EUSTON", 0), ("WATFDJ", 5), ("MILTNKC", 5), ("MANCPIC", 0)],
        );
        let segments = plan_via_waypoints(
            &connections,
            &interchange,
            date(),
            "EUS",
            &["MKC".to_string()],
            "MAN",
            NaiveTime::from_hms_opt(8, 0, 0).unwrap(),
            "options",
            DEFAULT_MAX_CHANGES,
        )
        .unwrap();
        assert_eq!(segments[0].itineraries.len(), 2, "{segments:?}");
        assert_eq!(segments[1].depart_after_min, Some(525));
        assert_eq!(train_uids(&segments[1].itineraries[0]), ["ONWARD1"]);
    }

    #[test]
    fn plan_via_waypoints_names_the_failing_segment() {
        let interchange = interchange_with(&[("EUS", "EUSTON"), ("MKC", "MKC")]);
        let err = plan_via_waypoints(
            &[],
            &interchange,
            date(),
            "EUS",
            &["ZZZ".to_string()],
            "MKC",
            NaiveTime::MIN,
            "fastest",
            DEFAULT_MAX_CHANGES,
        )
        .unwrap_err();
        assert!(
            err.contains("EUS -> ZZZ"),
            "error must name the failing segment: {err}"
        );
    }

    #[test]
    fn an_invalid_results_value_is_a_clear_error() {
        let interchange = interchange_with(&[("EUS", "EUSTON"), ("MKC", "MKC")]);
        let err = plan_segment(
            &[],
            &interchange,
            date(),
            "EUS",
            "MKC",
            NaiveTime::MIN,
            "quickest",
            DEFAULT_MAX_CHANGES,
        )
        .unwrap_err();
        assert!(err.contains("fastest"));
        assert!(err.contains("options"));
    }

    // -----------------------------------------------------------------
    // Arrive-by, avoid lists and noResultReason (2026-09-29).
    // -----------------------------------------------------------------

    fn sorted(mut connections: Vec<schedule_query::Connection>) -> Vec<schedule_query::Connection> {
        connections.sort_by(|a, b| {
            (a.departure_min, &a.uid, &a.from_tiploc).cmp(&(
                b.departure_min,
                &b.uid,
                &b.from_tiploc,
            ))
        });
        connections
    }

    fn plan(
        connections: &[schedule_query::Connection],
        interchange: &InterchangeData,
        passes: Option<&schedule_query::PassIndex>,
        waypoints: &[&str],
        time: TimeBound,
        results: &str,
        avoid: &AvoidLists,
    ) -> Vec<SegmentResult> {
        let restrictions = build_restrictions(connections, interchange, passes, avoid)
            .expect("the avoid lists are valid");
        let waypoints: Vec<String> = waypoints.iter().map(ToString::to_string).collect();
        plan_trip(&TripPlanInput {
            search: SegmentSearch {
                series: None,
                count: None,
                prefer: None,
                connections,
                interchange,
                date: date(),
                results,
                max_changes: DEFAULT_MAX_CHANGES,
                overlay: None,
                restrictions: restrictions.as_ref(),
                alternatives: false,
            },
            passes,
            avoid,
            origin_crs: "EUS",
            waypoints: &waypoints,
            waypoint_codes: None,
            destination_crs: "MAN",
            vias: &[],
            via_search: None,
            time,
        })
        .expect("valid request")
    }

    fn stations() -> InterchangeData {
        interchange_with_change_times(
            &[
                ("EUS", "EUSTON"),
                ("MKC", "MILTNKC"),
                ("CRE", "CREWE"),
                ("STA", "STAFFRD"),
                ("MAN", "MANCPIC"),
                ("WFJ", "WATFDJ"),
                // A bus stop, under its planner `tiploc:` code.
                ("tiploc:MKCBUS", "MKCBUS"),
            ],
            &[("MILTNKC", 5), ("CREWE", 5), ("STAFFRD", 5)],
        )
    }

    #[test]
    fn arrive_by_takes_the_latest_departure_and_chains_waypoints_backwards() {
        let connections = sorted(vec![
            conn("A1", "EUSTON", "MILTNKC", 480, 530),
            conn("A2", "EUSTON", "MILTNKC", 500, 545),
            conn("A3", "EUSTON", "MILTNKC", 510, 548),
            conn("B1", "MILTNKC", "MANCPIC", 550, 620),
            conn("B2", "MILTNKC", "MANCPIC", 600, 700),
        ]);
        let segments = plan(
            &connections,
            &stations(),
            None,
            &["MKC"],
            TimeBound::ArriveBy(630),
            "fastest",
            &AvoidLists::default(),
        );
        // Last segment: B1 is the latest arriving by 10:30.
        assert_eq!(segments[1].arrive_by_min, Some(630));
        assert_eq!(train_uids(&segments[1].itineraries[0]), vec!["B1"]);
        // First segment: arrive by 09:10 - 5 = 09:05; A2 (arrives 09:05)
        // is the latest that makes it, A3 (09:08) is too late.
        assert_eq!(segments[0].arrive_by_min, Some(545));
        assert_eq!(train_uids(&segments[0].itineraries[0]), vec!["A2"]);
        assert!(segments.iter().all(|s| s.depart_after_min.is_none()));
        assert!(segments.iter().all(|s| s.no_result_reason.is_none()));
    }

    #[test]
    fn arrive_by_options_offers_one_itinerary_per_change_count() {
        // Direct D1 leaves 07:00; changing at MKC (A1 + B1) leaves 07:30.
        let connections = sorted(vec![
            conn("D1", "EUSTON", "MANCPIC", 420, 600),
            conn("A1", "EUSTON", "MILTNKC", 450, 500),
            conn("B1", "MILTNKC", "MANCPIC", 510, 590),
        ]);
        let segments = plan(
            &connections,
            &stations(),
            None,
            &[],
            TimeBound::ArriveBy(600),
            "options",
            &AvoidLists::default(),
        );
        let shape: Vec<(u32, Vec<&str>)> = segments[0]
            .itineraries
            .iter()
            .map(|i| (i.change_count, train_uids(i)))
            .collect();
        assert_eq!(shape, vec![(0, vec!["D1"]), (1, vec!["A1", "B1"])]);
        assert!(!segments[0].capped_by_max_changes);
    }

    /// `T1` runs EUSTON -> CREWE -> MANCPIC; `S1` is a slower alternative
    /// changing at STAFFRD.
    fn crewe_network() -> Vec<schedule_query::Connection> {
        sorted(vec![
            conn("T1", "EUSTON", "CREWE", 480, 570),
            conn("T1", "CREWE", "MANCPIC", 572, 610),
            conn("S1", "EUSTON", "STAFFRD", 470, 560),
            conn("S2", "STAFFRD", "MANCPIC", 570, 650),
        ])
    }

    #[test]
    fn avoid_lists_reroute_and_explain_themselves() {
        let ic = stations();
        let connections = crewe_network();
        let lists = |avoid: &[&str], stop: &[&str], change: &[&str]| AvoidLists {
            avoid: avoid.iter().map(ToString::to_string).collect(),
            avoid_stop: stop.iter().map(ToString::to_string).collect(),
            avoid_change: change.iter().map(ToString::to_string).collect(),
        };
        let first_uids = |segments: &[SegmentResult]| -> Vec<String> {
            train_uids(&segments[0].itineraries[0])
                .into_iter()
                .map(str::to_string)
                .collect()
        };
        for time in [TimeBound::DepartAfter(0), TimeBound::ArriveBy(700)] {
            // Changing at CRE is not needed, so avoidChange keeps T1.
            let segments = plan(
                &connections,
                &ic,
                None,
                &[],
                time,
                "fastest",
                &lists(&[], &[], &["CRE"]),
            );
            assert_eq!(first_uids(&segments), vec!["T1"], "{time:?}");
            // T1 calls at CRE: avoidStop (and avoid) reroute via STA.
            let segments = plan(
                &connections,
                &ic,
                None,
                &[],
                time,
                "fastest",
                &lists(&[], &["CRE"], &[]),
            );
            assert_eq!(first_uids(&segments), vec!["S1", "S2"], "{time:?}");
            let segments = plan(
                &connections,
                &ic,
                None,
                &[],
                time,
                "options",
                &lists(&["CRE"], &[], &[]),
            );
            assert_eq!(first_uids(&segments), vec!["S1", "S2"], "{time:?}");

            // Avoiding both STA and CRE: nothing. Dropping either list
            // alone is enough, so the first (`avoid`) is named.
            let segments = plan(
                &connections,
                &ic,
                None,
                &[],
                time,
                "fastest",
                &lists(&["STA"], &["CRE"], &[]),
            );
            assert!(segments[0].itineraries.is_empty());
            let reason = segments[0].no_result_reason.as_ref().expect("explained");
            assert_eq!(reason.constraint, "avoid", "{time:?}");
            assert_eq!(reason.values, vec!["STA"]);

            // STA and CRE both in two lists: dropping either alone is not
            // enough.
            let segments = plan(
                &connections,
                &ic,
                None,
                &[],
                time,
                "fastest",
                &lists(&["STA", "CRE"], &["CRE", "STA"], &[]),
            );
            let reason = segments[0].no_result_reason.as_ref().expect("explained");
            assert_eq!(reason.constraint, "avoidCombined", "{time:?}");
            assert_eq!(reason.values, vec!["STA", "CRE"]);

            // Avoiding CRE and changing at STA: only avoidStop is to blame
            // when dropping it alone fixes the query.
            let segments = plan(
                &connections,
                &ic,
                None,
                &[],
                time,
                "fastest",
                &lists(&[], &["CRE"], &["STA"]),
            );
            let reason = segments[0].no_result_reason.as_ref().expect("explained");
            assert_eq!(reason.constraint, "avoidStop", "{time:?}");
            assert_eq!(reason.values, vec!["CRE"]);
            assert!(
                reason.message.contains("not calling at CRE"),
                "{}",
                reason.message
            );
        }
    }

    #[test]
    fn avoid_excludes_a_train_running_through_without_calling() {
        // F1 runs EUSTON -> (passes WATFDJ) -> MANCPIC; S1 is slower via
        // MILTNKC. The pass row only exists in the calling points, so this
        // builds the connections and the pass index from them.
        use schedule_query::CallingPointForConnections as Cp;
        let at = |t: &str| Some(t.parse::<NaiveTime>().unwrap());
        let cp = |tiploc: &str, arr: Option<NaiveTime>, dep: Option<NaiveTime>| Cp {
            tiploc: tiploc.to_string(),
            booked_arrival: arr,
            booked_departure: dep,
            day_offset: 0,
            can_board: true,
            can_alight: true,
            public_arrival: None,
            public_departure: None,
        };
        let f1 = vec![
            cp("EUSTON", None, at("08:00")),
            cp("WATFDJ", None, None),
            cp("MANCPIC", at("10:00"), None),
        ];
        let s1 = vec![
            cp("EUSTON", None, at("07:30")),
            cp("MILTNKC", at("08:10"), at("08:12")),
            cp("MANCPIC", at("10:30"), None),
        ];
        let (connections, passes) = schedule_query::build_connections_with_passes([
            ("F1", f1.as_slice()),
            ("S1", s1.as_slice()),
        ]);
        let ic = stations();
        let avoid = AvoidLists {
            avoid: vec!["WFJ".to_string()],
            ..AvoidLists::default()
        };
        let avoid_stop = AvoidLists {
            avoid_stop: vec!["WFJ".to_string()],
            ..AvoidLists::default()
        };
        for time in [TimeBound::DepartAfter(0), TimeBound::ArriveBy(700)] {
            let segments = plan(
                &connections,
                &ic,
                Some(&passes),
                &[],
                time,
                "fastest",
                &avoid,
            );
            assert_eq!(
                train_uids(&segments[0].itineraries[0]),
                vec!["S1"],
                "{time:?}"
            );
            // avoidStop only cares about calls: F1 never calls at WFJ.
            let segments = plan(
                &connections,
                &ic,
                Some(&passes),
                &[],
                time,
                "fastest",
                &avoid_stop,
            );
            assert_eq!(
                train_uids(&segments[0].itineraries[0]),
                vec!["F1"],
                "{time:?}"
            );
        }
    }

    #[test]
    fn an_unknown_avoided_code_is_an_error_naming_the_list() {
        let err = build_restrictions(
            &[],
            &stations(),
            None,
            &AvoidLists {
                avoid_change: vec!["ZZZ".to_string()],
                ..AvoidLists::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("avoidChange") && err.contains("ZZZ"), "{err}");
    }

    #[test]
    fn an_empty_segment_names_the_time_constraint_or_the_chain() {
        let ic = stations();
        let connections = crewe_network();
        let none = AvoidLists::default();

        // Arrive by 09:00: nothing gets there; the earliest arrival is 10:10.
        let segments = plan(
            &connections,
            &ic,
            None,
            &[],
            TimeBound::ArriveBy(540),
            "fastest",
            &none,
        );
        let reason = segments[0].no_result_reason.as_ref().expect("explained");
        assert_eq!(reason.constraint, "arriveBy");
        assert_eq!(reason.values, vec!["09:00"]);
        assert!(reason.message.contains("10:10"), "{}", reason.message);

        // Depart after 09:00: the last departure that gets there is 08:00.
        let segments = plan(
            &connections,
            &ic,
            None,
            &[],
            TimeBound::DepartAfter(540),
            "options",
            &none,
        );
        let reason = segments[0].no_result_reason.as_ref().expect("explained");
        assert_eq!(reason.constraint, "departAfter");
        assert!(reason.message.contains("08:00"), "{}", reason.message);

        // Via MKC: nothing reaches MKC at all, so EUS -> MKC is `noRoute`
        // and MKC -> MAN was never searched.
        let segments = plan(
            &connections,
            &ic,
            None,
            &["MKC"],
            TimeBound::DepartAfter(0),
            "fastest",
            &none,
        );
        assert_eq!(
            segments[0].no_result_reason.as_ref().unwrap().constraint,
            "noRoute"
        );
        let reason = segments[1].no_result_reason.as_ref().unwrap();
        assert_eq!(reason.constraint, "previousSegment");
        assert_eq!(reason.values, vec!["EUS -> MKC"]);
        // ...and in arrive-by, the chain breaks the other way.
        let segments = plan(
            &connections,
            &ic,
            None,
            &["MKC"],
            TimeBound::ArriveBy(700),
            "fastest",
            &none,
        );
        assert_eq!(
            segments[1].no_result_reason.as_ref().unwrap().constraint,
            "noRoute"
        );
        assert_eq!(
            segments[0].no_result_reason.as_ref().unwrap().constraint,
            "nextSegment"
        );
        assert_eq!(segments[0].arrive_by_min, None);
    }

    #[test]
    fn an_options_segment_empty_only_because_of_the_cap_blames_max_changes() {
        let (connections, interchange) = three_change_only_network();
        let segments = plan_trip(&TripPlanInput {
            search: SegmentSearch {
                series: None,
                count: None,
                prefer: None,
                connections: &connections,
                interchange: &interchange,
                date: date(),
                results: "options",
                max_changes: 2,
                overlay: None,
                restrictions: None,
                alternatives: false,
            },
            passes: None,
            avoid: &AvoidLists::default(),
            origin_crs: "EUS",
            waypoints: &[],
            waypoint_codes: None,
            destination_crs: "MKC",
            vias: &[],
            via_search: None,
            time: TimeBound::DepartAfter(0),
        })
        .unwrap();
        let reason = segments[0].no_result_reason.as_ref().expect("explained");
        assert_eq!(reason.constraint, "maxChanges");
        assert_eq!(reason.values, vec!["2"]);
    }

    // -----------------------------------------------------------------
    // Joint waypoint planning (2026-09-29): no phantom change on a through
    // train, and maxChanges over the whole journey.
    // -----------------------------------------------------------------

    fn plan_with(
        connections: &[schedule_query::Connection],
        waypoints: &[&str],
        time: TimeBound,
        results: &str,
        max_changes: u32,
    ) -> Result<Vec<SegmentResult>, String> {
        let interchange = stations();
        let waypoints: Vec<String> = waypoints.iter().map(ToString::to_string).collect();
        plan_trip(&TripPlanInput {
            search: SegmentSearch {
                series: None,
                count: None,
                prefer: None,
                connections,
                interchange: &interchange,
                date: date(),
                results,
                max_changes,
                overlay: None,
                restrictions: None,
                alternatives: false,
            },
            passes: None,
            avoid: &AvoidLists::default(),
            origin_crs: "EUS",
            waypoints: &waypoints,
            waypoint_codes: None,
            destination_crs: "MAN",
            vias: &[],
            via_search: None,
            time,
        })
    }

    #[test]
    fn a_through_train_at_a_waypoint_is_not_a_change() {
        // T1 calls at MKC for 2 minutes (a change there needs 5); T2 is the
        // next train on from MKC. Chaining used to charge 5 minutes at MKC,
        // missing T1's onward half and offering T2.
        let connections = sorted(vec![
            conn("T1", "EUSTON", "MILTNKC", 480, 530),
            conn("T1", "MILTNKC", "MANCPIC", 532, 600),
            conn("T2", "MILTNKC", "MANCPIC", 545, 640),
        ]);
        for time in [TimeBound::DepartAfter(0), TimeBound::ArriveBy(610)] {
            for results in ["fastest", "options"] {
                let segments =
                    plan_with(&connections, &["MKC"], time, results, 0).expect("valid request");
                assert_eq!(segments[0].itineraries.len(), 1, "{time:?} {results}");
                assert_eq!(train_uids(&segments[0].itineraries[0]), vec!["T1"]);
                assert_eq!(train_uids(&segments[1].itineraries[0]), vec!["T1"]);
                assert!(!segments[0].itineraries[0].continues_previous_train);
                assert!(segments[1].itineraries[0].continues_previous_train);
                let journeys = journey_summaries(&segments, &stations(), 0);
                assert_eq!(journeys.len(), 1);
                assert_eq!(journeys[0].change_count, 0, "no change at MKC");
                assert_eq!(
                    (journeys[0].departure_min, journeys[0].arrival_min),
                    (480, 600)
                );
                if results == "fastest" {
                    assert_eq!(
                        segments[1].itineraries[0].exceeds_recommended_changes,
                        Some(false)
                    );
                }
            }
        }
        // The old chained planner, for contrast: a phantom change onto T2.
        let chained = plan_via_waypoints(
            &connections,
            &stations(),
            date(),
            "EUS",
            &["MKC".to_string()],
            "MAN",
            NaiveTime::MIN,
            "fastest",
            0,
        )
        .unwrap();
        assert_eq!(train_uids(&chained[1].itineraries[0]), vec!["T2"]);
    }

    /// EUS -> MKC -> CRE -> MAN: the fast way is U1, U2, U3 (two changes, at
    /// the waypoints); D1 calls at both and needs none, but is slower.
    fn two_waypoint_network() -> Vec<schedule_query::Connection> {
        sorted(vec![
            conn("U1", "EUSTON", "MILTNKC", 480, 520),
            conn("U2", "MILTNKC", "CREWE", 530, 580),
            conn("U3", "CREWE", "MANCPIC", 590, 620),
            conn("D1", "EUSTON", "MILTNKC", 470, 525),
            conn("D1", "MILTNKC", "CREWE", 527, 600),
            conn("D1", "CREWE", "MANCPIC", 602, 650),
        ])
    }

    #[test]
    fn max_changes_caps_the_whole_journey_across_waypoints() {
        let connections = two_waypoint_network();
        let shape = |segments: &[SegmentResult]| -> Vec<Vec<Vec<String>>> {
            segments
                .iter()
                .map(|segment| {
                    segment
                        .itineraries
                        .iter()
                        .map(|i| train_uids(i).into_iter().map(str::to_string).collect())
                        .collect()
                })
                .collect()
        };
        let via = ["MKC", "CRE"];
        // Each segment alone is direct (0 changes), but the whole U journey
        // has 2: maxChanges=1 leaves only D1, and flags the cap.
        let segments =
            plan_with(&connections, &via, TimeBound::DepartAfter(0), "options", 1).unwrap();
        assert_eq!(
            shape(&segments),
            vec![vec![vec!["D1"]], vec![vec!["D1"]], vec![vec!["D1"]]]
        );
        assert!(segments.iter().all(|s| s.capped_by_max_changes));
        // maxChanges=2: both, aligned across the segments, fewest changes
        // first.
        let segments =
            plan_with(&connections, &via, TimeBound::DepartAfter(0), "options", 2).unwrap();
        assert_eq!(
            shape(&segments),
            vec![
                vec![vec!["D1"], vec!["U1"]],
                vec![vec!["D1"], vec!["U2"]],
                vec![vec!["D1"], vec!["U3"]],
            ]
        );
        let journeys = journey_summaries(&segments, &stations(), 0);
        assert_eq!(
            journeys.iter().map(|j| j.change_count).collect::<Vec<_>>(),
            vec![0, 2]
        );
        // fastest ignores the cap but flags every part against the WHOLE
        // journey's changes.
        let segments =
            plan_with(&connections, &via, TimeBound::DepartAfter(0), "fastest", 1).unwrap();
        assert_eq!(shape(&segments)[2], vec![vec!["U3"]]);
        assert!(
            segments
                .iter()
                .all(|s| s.itineraries[0].exceeds_recommended_changes == Some(true))
        );
        // Nothing within maxChanges=1 once D1 is gone: `maxChanges` is named.
        let without_d1: Vec<_> = connections
            .iter()
            .filter(|c| c.uid != "D1")
            .cloned()
            .collect();
        let segments =
            plan_with(&without_d1, &via, TimeBound::DepartAfter(0), "options", 1).unwrap();
        assert!(segments.iter().all(|s| s.itineraries.is_empty()));
        let reason = segments[1].no_result_reason.as_ref().unwrap();
        assert_eq!(reason.constraint, "maxChanges");
        // Arrive-by, the same cap.
        let segments =
            plan_with(&connections, &via, TimeBound::ArriveBy(700), "options", 1).unwrap();
        // Leaving later is the arrive-by gain: U1 then D1 from MKC (one
        // change), next to D1 throughout.
        assert_eq!(
            shape(&segments),
            vec![
                vec![vec!["D1"], vec!["U1"]],
                vec![vec!["D1"], vec!["D1"]],
                vec![vec!["D1"], vec!["D1"]],
            ]
        );
        assert!(!segments[1].itineraries[1].continues_previous_train);
        assert!(segments[2].itineraries[1].continues_previous_train);
        let journeys = journey_summaries(&segments, &stations(), 0);
        assert_eq!(
            journeys
                .iter()
                .map(|j| (j.change_count, j.departure_min))
                .collect::<Vec<_>>(),
            vec![(0, 470), (1, 480)]
        );
    }

    #[test]
    fn a_waypoint_repeating_the_origin_destination_or_itself_is_an_error() {
        let connections = two_waypoint_network();
        for (waypoints, needle) in [
            (vec!["EUS"], "the origin"),
            (vec!["MAN"], "the destination"),
            (vec!["MKC", "MKC"], "the waypoint before it"),
        ] {
            let err = plan_with(
                &connections,
                &waypoints,
                TimeBound::DepartAfter(0),
                "fastest",
                2,
            )
            .unwrap_err();
            assert!(err.contains(needle), "{err}");
        }
    }

    // -----------------------------------------------------------------
    // Pass-through vias (2026-10-06).
    // -----------------------------------------------------------------

    /// Connections and pass index from calling points `(tiploc, arrival,
    /// departure)`; a row with neither time is an untimed passing point
    /// (CIF records one only at a timing point).
    fn day(
        trains: &[(&str, Calls<'_>)],
    ) -> (Vec<schedule_query::Connection>, schedule_query::PassIndex) {
        use schedule_query::CallingPointForConnections as Cp;
        let at = |t: Option<&str>| t.map(|t| t.parse::<NaiveTime>().unwrap());
        let schedules: Vec<(&str, Vec<Cp>)> = trains
            .iter()
            .map(|(uid, calls)| {
                let calls = calls
                    .iter()
                    .map(|(tiploc, arrival, departure)| Cp {
                        tiploc: (*tiploc).to_string(),
                        booked_arrival: at(*arrival),
                        booked_departure: at(*departure),
                        day_offset: 0,
                        can_board: true,
                        can_alight: true,
                        public_arrival: None,
                        public_departure: None,
                    })
                    .collect();
                (*uid, calls)
            })
            .collect();
        schedule_query::build_connections_with_passes(
            schedules
                .iter()
                .map(|(uid, calls)| (*uid, calls.as_slice())),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "test helper mirroring TripPlanInput's independent inputs"
    )]
    fn plan_vias(
        connections: &[schedule_query::Connection],
        passes: &schedule_query::PassIndex,
        waypoints: &[&str],
        vias: &[&str],
        time: TimeBound,
        results: &str,
        max_changes: u32,
        avoid: &AvoidLists,
    ) -> Result<Vec<SegmentResult>, String> {
        let interchange = stations();
        let restrictions = build_restrictions(connections, &interchange, Some(passes), avoid)?;
        let vias: Vec<String> = vias.iter().map(ToString::to_string).collect();
        // `A|B` is one OR via, as `routes::trips` parses it.
        let codes: Vec<Vec<String>> = vias
            .iter()
            .map(|via| via.split('|').map(ToString::to_string).collect())
            .collect();
        let via_search = build_vias(connections, &interchange, Some(passes), &codes)?;
        let waypoints: Vec<String> = waypoints.iter().map(ToString::to_string).collect();
        plan_trip(&TripPlanInput {
            search: SegmentSearch {
                series: None,
                count: None,
                prefer: None,
                connections,
                interchange: &interchange,
                date: date(),
                results,
                max_changes,
                overlay: None,
                restrictions: restrictions.as_ref(),
                alternatives: false,
            },
            passes: Some(passes),
            avoid,
            origin_crs: "EUS",
            waypoints: &waypoints,
            waypoint_codes: None,
            destination_crs: "MAN",
            vias: &vias,
            via_search: via_search.as_ref(),
            time,
        })
    }

    fn via_hits(segments: &[SegmentResult]) -> Vec<Vec<(String, usize, usize, &'static str)>> {
        journey_summaries(segments, &stations(), 0)
            .iter()
            .map(|journey| {
                journey
                    .via_satisfied_by
                    .iter()
                    .map(|v| (v.crs.clone(), v.segment, v.leg, v.how))
                    .collect()
            })
            .collect()
    }

    /// F1 runs EUSTON -> (passes WATFDJ, a timing point) -> MANCPIC; S1 calls
    /// at MILTNKC; N1 is the fastest and goes nowhere near either.
    type Calls<'a> = &'a [(&'a str, Option<&'a str>, Option<&'a str>)];
    const F1: Calls<'static> = &[
        ("EUSTON", None, Some("08:00")),
        ("WATFDJ", None, None),
        ("MANCPIC", Some("10:00"), None),
    ];
    const S1: Calls<'static> = &[
        ("EUSTON", None, Some("07:30")),
        ("MILTNKC", Some("08:10"), Some("08:12")),
        ("MANCPIC", Some("10:30"), None),
    ];
    const N1: Calls<'static> = &[
        ("EUSTON", None, Some("08:05")),
        ("CREWE", Some("09:20"), Some("09:22")),
        ("MANCPIC", Some("09:50"), None),
    ];

    #[test]
    fn a_via_is_passed_without_calling_and_each_journey_names_the_leg() {
        let (connections, passes) = day(&[("F1", F1), ("S1", S1), ("N1", N1)]);
        let none = AvoidLists::default();
        for time in [TimeBound::DepartAfter(0), TimeBound::ArriveBy(700)] {
            for results in ["fastest", "options"] {
                let segments = plan_vias(
                    &connections,
                    &passes,
                    &[],
                    &["WFJ"],
                    time,
                    results,
                    DEFAULT_MAX_CHANGES,
                    &none,
                )
                .unwrap();
                assert_eq!(train_uids(&segments[0].itineraries[0]), vec!["F1"]);
                assert_eq!(
                    via_hits(&segments)[0],
                    vec![("WFJ".to_string(), 0, 0, "pass")],
                    "{time:?} {results}"
                );
                let segments = plan_vias(
                    &connections,
                    &passes,
                    &[],
                    &["MKC"],
                    time,
                    results,
                    DEFAULT_MAX_CHANGES,
                    &none,
                )
                .unwrap();
                assert_eq!(train_uids(&segments[0].itineraries[0]), vec!["S1"]);
                assert_eq!(
                    via_hits(&segments)[0],
                    vec![("MKC".to_string(), 0, 0, "call")]
                );
            }
        }
        // Without a via: the fastest, and no viaSatisfiedBy entries.
        let segments = plan_vias(
            &connections,
            &passes,
            &[],
            &[],
            TimeBound::DepartAfter(0),
            "fastest",
            DEFAULT_MAX_CHANGES,
            &none,
        )
        .unwrap();
        assert_eq!(train_uids(&segments[0].itineraries[0]), vec!["N1"]);
        assert_eq!(via_hits(&segments), vec![Vec::new()]);
    }

    /// OR choices (2026-10-07): `A|B` is one via passed by either, and
    /// `matchedCrs` names the member the journey used.
    #[test]
    fn an_or_via_is_passed_by_any_member_and_names_it() {
        let (connections, passes) = day(&[("F1", F1), ("S1", S1), ("N1", N1)]);
        let none = AvoidLists::default();
        let matched = |segments: &[SegmentResult]| -> Vec<(String, Option<String>, &str)> {
            journey_summaries(segments, &stations(), 0)[0]
                .via_satisfied_by
                .iter()
                .map(|v| (v.crs.clone(), v.matched_crs.clone(), v.how))
                .collect()
        };
        for time in [TimeBound::DepartAfter(0), TimeBound::ArriveBy(700)] {
            // WFJ (F1 runs through it, 10:00) or MKC (S1 calls, 10:30).
            let segments = plan_vias(
                &connections,
                &passes,
                &[],
                &["WFJ|MKC"],
                time,
                "fastest",
                DEFAULT_MAX_CHANGES,
                &none,
            )
            .unwrap();
            assert_eq!(train_uids(&segments[0].itineraries[0]), vec!["F1"]);
            assert_eq!(
                matched(&segments),
                vec![("WFJ|MKC".to_string(), Some("WFJ".to_string()), "pass")],
                "{time:?}"
            );
            // MKC or CRE: N1 calls at Crewe and is the fastest of all.
            let segments = plan_vias(
                &connections,
                &passes,
                &[],
                &["MKC|CRE"],
                time,
                "fastest",
                DEFAULT_MAX_CHANGES,
                &none,
            )
            .unwrap();
            assert_eq!(train_uids(&segments[0].itineraries[0]), vec!["N1"]);
            assert_eq!(
                matched(&segments),
                vec![("MKC|CRE".to_string(), Some("CRE".to_string()), "call")],
                "{time:?}"
            );
        }
        // Avoiding Crewe leaves Milton Keynes as the member to use.
        let no_crewe = AvoidLists {
            avoid: vec!["CRE".to_string()],
            ..AvoidLists::default()
        };
        let segments = plan_vias(
            &connections,
            &passes,
            &[],
            &["MKC|CRE"],
            TimeBound::DepartAfter(0),
            "fastest",
            DEFAULT_MAX_CHANGES,
            &no_crewe,
        )
        .unwrap();
        assert_eq!(train_uids(&segments[0].itineraries[0]), vec!["S1"]);
        assert_eq!(
            matched(&segments),
            vec![("MKC|CRE".to_string(), Some("MKC".to_string()), "call")]
        );
        // No member reachable: no journey, explained as the via.
        let (connections, passes) = day(&[("N1", N1)]);
        let segments = plan_vias(
            &connections,
            &passes,
            &[],
            &["STA|MKC|WFJ"],
            TimeBound::DepartAfter(0),
            "fastest",
            DEFAULT_MAX_CHANGES,
            &none,
        )
        .unwrap();
        assert!(segments[0].itineraries.is_empty());
        let reason = segments[0].no_result_reason.as_ref().unwrap();
        assert_eq!(
            (reason.constraint, reason.values.clone()),
            ("via", vec!["STA|MKC|WFJ".to_string()])
        );
        assert!(
            reason
                .message
                .contains("passes through any of STA, MKC, WFJ"),
            "{reason:?}"
        );
    }

    /// CIF records a passing point only at a timing point. A train running
    /// through a station that is not one leaves no row there, so it cannot
    /// satisfy a via at that station -- only a call can (documented in
    /// `build_vias`).
    #[test]
    fn a_via_at_a_non_timing_point_is_seen_only_when_a_train_calls_there() {
        // N1 physically runs through Stafford but its schedule has no row
        // there (not a timing point on this route).
        let (connections, passes) = day(&[("N1", N1)]);
        let none = AvoidLists::default();
        let segments = plan_vias(
            &connections,
            &passes,
            &[],
            &["STA"],
            TimeBound::DepartAfter(0),
            "fastest",
            DEFAULT_MAX_CHANGES,
            &none,
        )
        .unwrap();
        assert!(segments[0].itineraries.is_empty());
        let reason = segments[0].no_result_reason.as_ref().unwrap();
        assert_eq!(
            (reason.constraint, reason.values.clone()),
            ("via", vec!["STA".to_string()])
        );
        assert!(reason.message.contains("passes through STA"), "{reason:?}");
        // The same train with Stafford as a timing point (an untimed row) or
        // a call satisfies it.
        for (arrival, departure, how) in
            [(None, None, "pass"), (Some("09:00"), Some("09:01"), "call")]
        {
            let calls = [N1[0], ("STAFFRD", arrival, departure), N1[1], N1[2]];
            let (connections, passes) = day(&[("N1", &calls[..])]);
            let segments = plan_vias(
                &connections,
                &passes,
                &[],
                &["STA"],
                TimeBound::DepartAfter(0),
                "fastest",
                DEFAULT_MAX_CHANGES,
                &none,
            )
            .unwrap();
            assert_eq!(via_hits(&segments)[0], vec![("STA".to_string(), 0, 0, how)]);
        }
    }

    #[test]
    fn vias_and_waypoints_interleave_and_combine_with_avoid_stop() {
        // W1 passes WATFDJ, then calls at MILTNKC and CREWE.
        let w1: Calls<'_> = &[
            ("EUSTON", None, Some("08:00")),
            ("WATFDJ", None, None),
            ("MILTNKC", Some("08:40"), Some("08:42")),
            ("CREWE", Some("09:40"), Some("09:42")),
            ("MANCPIC", Some("10:10"), None),
        ];
        let (connections, passes) = day(&[("W1", w1), ("S1", S1), ("N1", N1)]);
        let none = AvoidLists::default();
        let segments = plan_vias(
            &connections,
            &passes,
            &["MKC"],
            &["WFJ", "CRE"],
            TimeBound::DepartAfter(0),
            "fastest",
            DEFAULT_MAX_CHANGES,
            &none,
        )
        .unwrap();
        assert_eq!(
            via_hits(&segments)[0],
            vec![
                ("WFJ".to_string(), 0, 0, "pass"),
                ("CRE".to_string(), 1, 0, "call")
            ]
        );
        assert!(segments[1].itineraries[0].continues_previous_train);
        // Pass CREWE without stopping: nothing does.
        let segments = plan_vias(
            &connections,
            &passes,
            &[],
            &["CRE"],
            TimeBound::DepartAfter(0),
            "fastest",
            DEFAULT_MAX_CHANGES,
            &AvoidLists {
                avoid_stop: vec!["CRE".to_string()],
                ..AvoidLists::default()
            },
        )
        .unwrap();
        assert_eq!(
            segments[0].no_result_reason.as_ref().map(|r| r.constraint),
            Some("via")
        );
        // Pass WATFDJ without stopping: W1 does.
        let segments = plan_vias(
            &connections,
            &passes,
            &[],
            &["WFJ"],
            TimeBound::DepartAfter(0),
            "fastest",
            DEFAULT_MAX_CHANGES,
            &AvoidLists {
                avoid_stop: vec!["WFJ".to_string()],
                ..AvoidLists::default()
            },
        )
        .unwrap();
        assert_eq!(train_uids(&segments[0].itineraries[0]), vec!["W1"]);
    }

    #[test]
    fn an_unpassable_via_is_named_and_other_constraints_still_come_first() {
        let (connections, passes) = day(&[("F1", F1), ("S1", S1)]);
        let none = AvoidLists::default();
        // No train both calls at MKC and passes WFJ: either alone works, so
        // the first whose removal is enough is named.
        let segments = plan_vias(
            &connections,
            &passes,
            &[],
            &["MKC", "WFJ"],
            TimeBound::DepartAfter(0),
            "options",
            DEFAULT_MAX_CHANGES,
            &none,
        )
        .unwrap();
        let reason = segments[0].no_result_reason.clone().unwrap();
        assert_eq!(reason.constraint, "via");
        assert_eq!(reason.values, vec!["MKC"]);
        // Too late for anything: the time is to blame, not the via.
        let segments = plan_vias(
            &connections,
            &passes,
            &[],
            &["WFJ"],
            TimeBound::DepartAfter(23 * 60),
            "fastest",
            DEFAULT_MAX_CHANGES,
            &none,
        )
        .unwrap();
        assert_eq!(
            segments[0].no_result_reason.as_ref().map(|r| r.constraint),
            Some("departAfter")
        );
    }

    /// A via may be a bus stop's `tiploc:` code (2026-10-07): only a call
    /// there satisfies it (nothing runs through a bus stop), and
    /// `viaSatisfiedBy` names it by that code.
    #[test]
    fn a_bus_stop_tiploc_code_is_a_via_satisfied_by_a_call() {
        const B1: Calls<'static> = &[
            ("EUSTON", None, Some("07:40")),
            ("MKCBUS", Some("08:40"), Some("08:41")),
            ("MANCPIC", Some("11:30"), None),
        ];
        let (connections, passes) = day(&[("F1", F1), ("N1", N1), ("B1", B1)]);
        let none = AvoidLists::default();
        for results in ["fastest", "options"] {
            let segments = plan_vias(
                &connections,
                &passes,
                &[],
                &["tiploc:MKCBUS"],
                TimeBound::DepartAfter(0),
                results,
                DEFAULT_MAX_CHANGES,
                &none,
            )
            .unwrap();
            assert_eq!(train_uids(&segments[0].itineraries[0]), vec!["B1"]);
            assert_eq!(
                via_hits(&segments)[0],
                vec![("tiploc:MKCBUS".to_string(), 0, 0, "call")],
                "{results}"
            );
        }
        let err = plan_vias(
            &connections,
            &passes,
            &[],
            &["tiploc:NOWHERE"],
            TimeBound::DepartAfter(0),
            "fastest",
            DEFAULT_MAX_CHANGES,
            &none,
        )
        .unwrap_err();
        assert!(err.contains("not a recognised"), "{err}");
    }

    #[test]
    fn a_via_equal_to_the_origin_or_destination_or_unknown_is_an_error() {
        let (connections, passes) = day(&[("F1", F1)]);
        let none = AvoidLists::default();
        for (via, needle) in [
            ("EUS", "the origin"),
            ("MAN", "the destination"),
            ("ZZZ", "not a recognised station code"),
            ("LON", "not a recognised station code"),
        ] {
            let err = plan_vias(
                &connections,
                &passes,
                &[],
                &[via],
                TimeBound::DepartAfter(0),
                "fastest",
                DEFAULT_MAX_CHANGES,
                &none,
            )
            .unwrap_err();
            assert!(err.contains(needle) && err.contains("via"), "{err}");
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    /// OR-choice waypoints (2026-10-07): only a FIRST choice holding the
    /// origin, or a LAST holding the destination, is satisfied at that end.
    #[test]
    fn only_a_first_or_last_choice_is_satisfied_at_an_end() {
        let labels = strings(&["KGX|EUS", "YRK", "EDB|NCL"]);
        let codes = vec![
            strings(&["KGX", "EUS"]),
            strings(&["YRK"]),
            strings(&["EDB", "NCL"]),
        ];
        let ends =
            |origin, destination| waypoints_at_ends(origin, &labels, Some(&codes), destination);
        assert_eq!(ends("KGX", "EDB"), (Some(0), Some(2)));
        assert_eq!(ends("EUS", "GLC"), (Some(0), None));
        assert_eq!(ends("PBO", "NCL"), (None, Some(2)));
        assert_eq!(ends("YRK", "YRK"), (None, None));
        // Single stations never: they are 400s ("is the origin").
        assert_eq!(
            waypoints_at_ends("KGX", &strings(&["KGX"]), Some(&[strings(&["KGX"])]), "EDB"),
            (None, None)
        );
        assert_eq!(waypoints_at_ends("KGX", &labels, None, "EDB"), (None, None));
        // One choice holding both ends is satisfied at the origin.
        let one = strings(&["KGX|EDB"]);
        let one_codes = vec![strings(&["KGX", "EDB"])];
        assert_eq!(
            waypoints_at_ends("KGX", &one, Some(&one_codes), "EDB"),
            (Some(0), None)
        );
        // A choice whose other members were dropped is still a choice.
        let dropped = strings(&["KGX|EUS"]);
        let dropped_codes = vec![strings(&["KGX"])];
        assert_eq!(
            waypoints_at_ends("KGX", &dropped, Some(&dropped_codes), "EDB"),
            (Some(0), None)
        );
    }

    #[test]
    fn adjacent_waypoints_sharing_a_station_are_rejected_when_one_is_a_choice() {
        let check = |labels: &[&str], codes: &[&[&str]]| {
            let codes: Vec<Vec<String>> = codes.iter().map(|c| strings(c)).collect();
            check_adjacent_waypoints(&strings(labels), &codes)
        };
        assert!(check(&["KGX|EUS", "STP|PAD"], &[&["KGX", "EUS"], &["STP", "PAD"]]).is_ok());
        assert!(check(&["YRK", "YRK"], &[&["YRK"], &["YRK"]]).is_ok());
        assert!(
            check(
                &["KGX|EUS", "YRK", "EUS|PAD"],
                &[&["KGX", "EUS"], &["YRK"], &["EUS", "PAD"]]
            )
            .is_ok()
        );
        let err = check(&["YRK", "KGX|YRK"], &[&["YRK"], &["KGX", "YRK"]]).unwrap_err();
        assert!(
            err.starts_with(
                "waypoints: 'YRK' and 'KGX|YRK' are next to each other and share 'YRK'"
            ),
            "{err}"
        );
    }

    /// Where each journey stopped for each waypoint: the end of its
    /// segment (the member), a walk into it, or an end of the trip.
    #[test]
    fn waypoint_satisfied_by_reports_the_member_or_the_end() {
        let interchange =
            interchange_with(&[("EUS", "EUSTON"), ("MKC", "MILTNKC"), ("MAN", "MANCPIC")]);
        let itinerary = |legs: Vec<PlannedLeg>, from: &str, to: &str| PlannedItinerary {
            operator_only: false,
            legs,
            change_count: 0,
            access_change_count: 0,
            total_duration_minutes: 10,
            exceeds_recommended_changes: None,
            departure_min: 0,
            arrival_min: 10,
            arrival_tiploc: Some(to.to_string()),
            departure_tiploc: Some(from.to_string()),
            live_feasible: None,
            continues_previous_train: false,
            via_satisfied_by: Vec::new(),
            scheduled_only: None,
            alternative: None,
            labels: Vec::new(),
        };
        let walk = PlannedLeg::Transfer {
            operator: None,
            estimated_walk: false,
            mode: "WALK".to_string(),
            origin_crs: None,
            destination_crs: None,
            minutes: 5,
            line: None,
            origin_stop: None,
            destination_stop: None,
            access: None,
            transit_walk: None,
            station_walks: None,
        };
        let segment = |from: &str, to: &str, itineraries| SegmentResult {
            origin_crs: from.to_string(),
            destination_crs: to.to_string(),
            itineraries,
            capped_by_max_changes: false,
            depart_after_min: None,
            arrive_by_min: None,
            no_result_reason: None,
            reached: None,
        };
        // origin EUS; waypoints [EUS|WFJ (at the origin), MKC|STA]; MAN.
        let segments = vec![
            segment(
                "EUS",
                "MKC|STA",
                vec![
                    itinerary(Vec::new(), "EUSTON", "MILTNKC"),
                    itinerary(vec![walk], "EUSTON", "MILTNKC"),
                ],
            ),
            segment(
                "MKC|STA",
                "MAN",
                vec![
                    itinerary(Vec::new(), "MILTNKC", "MANCPIC"),
                    itinerary(Vec::new(), "MILTNKC", "MANCPIC"),
                ],
            ),
        ];
        let labels = strings(&["EUS|WFJ", "MKC|STA"]);
        let codes = vec![strings(&["EUS", "WFJ"]), strings(&["MKC", "STA"])];
        let stops =
            waypoint_satisfied_by(&segments, &interchange, "EUS", &labels, Some(&codes), "MAN");
        let at = |crs: &str, matched: &str, segment, how| WaypointSatisfied {
            crs: crs.to_string(),
            matched_crs: Some(matched.to_string()),
            segment,
            how,
        };
        assert_eq!(
            stops,
            vec![
                vec![
                    at("EUS|WFJ", "EUS", 0, "origin"),
                    at("MKC|STA", "MKC", 0, "call")
                ],
                vec![
                    at("EUS|WFJ", "EUS", 0, "origin"),
                    at("MKC|STA", "MKC", 0, "walk")
                ],
            ]
        );
    }

    /// DS-205: a change within a `TfL` access leg is counted apart from
    /// National Rail's, per itinerary and over the whole journey.
    #[test]
    fn access_changes_are_counted_apart_from_train_changes() {
        use crate::data::tfl_access::{AccessBasis, AccessLeg, AccessLegEnd};
        use crate::data::tfl_stops::TflStopSummary;
        let tube = |change_at: Option<&str>| PlannedLeg::Transfer {
            operator: None,
            estimated_walk: false,
            mode: "TUBE".to_string(),
            origin_crs: None,
            destination_crs: None,
            minutes: 40,
            line: Some("Piccadilly".to_string()),
            origin_stop: None,
            destination_stop: None,
            access: Some(Box::new(AccessLeg {
                end: AccessLegEnd::Both,
                basis: AccessBasis::Line,
                distance_metres: 20_000,
                change_at: change_at.map(|name| TflStopSummary {
                    id: "940GZZLUACT".to_string(),
                    name: name.to_string(),
                    modes: vec!["tube".to_string()],
                    lines: Vec::new(),
                }),
                board_stop: None,
                alight_stop: None,
            })),
            transit_walk: None,
            station_walks: None,
        };
        let itinerary = |legs: Vec<PlannedLeg>| PlannedItinerary {
            operator_only: false,
            legs,
            change_count: 0,
            access_change_count: 0,
            total_duration_minutes: 40,
            exceeds_recommended_changes: None,
            departure_min: 0,
            arrival_min: 40,
            arrival_tiploc: None,
            departure_tiploc: None,
            live_feasible: None,
            continues_previous_train: false,
            via_satisfied_by: Vec::new(),
            scheduled_only: None,
            alternative: None,
            labels: Vec::new(),
        };
        let segment = |itineraries| SegmentResult {
            origin_crs: "A".to_string(),
            destination_crs: "B".to_string(),
            itineraries,
            capped_by_max_changes: false,
            depart_after_min: None,
            arrive_by_min: None,
            no_result_reason: None,
            reached: None,
        };
        let mut segments = vec![
            segment(vec![
                itinerary(vec![tube(Some("Acton Town"))]),
                itinerary(vec![tube(None)]),
            ]),
            segment(vec![
                itinerary(vec![tube(Some("Acton Town"))]),
                itinerary(Vec::new()),
            ]),
        ];
        count_access_changes(&mut segments);
        let counts = |s: &SegmentResult| -> Vec<u32> {
            s.itineraries
                .iter()
                .map(|i| i.access_change_count)
                .collect()
        };
        assert_eq!(counts(&segments[0]), [1, 0]);
        assert_eq!(counts(&segments[1]), [1, 0]);
        let journeys = journey_summaries(&segments, &stations(), 0);
        assert_eq!(
            journeys
                .iter()
                .map(|j| (j.change_count, j.access_change_count))
                .collect::<Vec<_>>(),
            [(0, 2), (0, 0)]
        );
        let json = serde_json::to_value(&segments[0].itineraries[0]).unwrap();
        assert_eq!(json["accessChangeCount"], 1);
        assert_eq!(json["changeCount"], 0);
    }
}
