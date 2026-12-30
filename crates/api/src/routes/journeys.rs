//! `/Journeys/...`: journey tracking, Phase 1 (single-leg journeys +
//! manual-pick window search). See
//! docs/superpowers/specs/2026-09-22-journey-tracking-design.md and
//! docs/superpowers/plans/2026-09-22-journey-tracking-phase1-single-leg-migration-plan.md.
//! Every route here requires an authenticated session
//! (`AuthenticatedUser`) -- journeys have no anonymous/service-token path,
//! matching `routes::train`'s own posture for its write routes -- with
//! exactly one deliberate exception: `GET /Journeys/shared/{token}`
//! (`get_journey_by_share_token`, see that handler's own doc comment) is
//! genuinely public, with NO `AuthenticatedUser` extractor at all, same
//! posture as `routes::groups::get_join_preview`. That one route is the
//! unlisted-links feature's read path
//! (docs/superpowers/specs/2026-09-23-unlisted-links-design.md), not group
//! sharing -- group sharing (design doc §6) is a separate, still-future
//! mechanism for opening a journey to anyone other than its own owner, and
//! remains Phase 4's job, not this file's.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use common::TimeWindow;
use serde::{Deserialize, Serialize};

use crate::app::{App, Router};
use crate::auth::AuthenticatedUser;
use crate::auth::delegated::{DelegatedOrSessionUser, DeleteScope, ReadScope};
use crate::data::booked_call::{self, BookedCall};
use crate::data::public_id::LegRef;
use crate::data::{
    journey_feasibility, journey_follows, journeys, leg_validation, schedule_matching,
    train_tracking, unlisted_links,
};
use crate::routes::idempotency::{self, Begun, Keyed, KeyedJson};
use crate::routes::journey_itinerary::RouteError;
use crate::routes::journey_ref::{JourneyId, LegId};

/// The `resource_type` discriminator this file passes to every
/// `crate::data::unlisted_links` call -- routing-layer wiring only, kept out
/// of `data/journeys.rs` on purpose (see this plan's Global Constraints):
/// the generic `unlisted_links` module knows nothing about journeys at all,
/// and never will.
const JOURNEY_RESOURCE_TYPE: &str = "journey";

/// How long a journey share link lives before it stops resolving
/// (2026-09-26 review, L17). Originally `None` (design doc §5: "no forced
/// expiry"), but the token is the ENTIRE access control for an
/// unauthenticated URL that inevitably lands in places this app can't clean
/// up -- ingress access logs, browser history, `Referer` headers -- so a
/// forgotten link used to grant read access forever. 30 days comfortably
/// covers a journey's real lifetime (a trip, or a stretch of commuting
/// someone is following) and is still bounded; an owner whose link is still
/// in active use extends it in place (`extend_journey_share_link`, same
/// token, so recipients' copies keep working) rather than regenerating.
/// Longer than `groups::INVITE_LINK_TTL`'s 7 days on purpose: an invite is
/// a one-off action, a journey link is something recipients revisit.
const JOURNEY_SHARE_LINK_TTL: chrono::Duration = chrono::Duration::days(30);

pub fn router() -> Router {
    Router::new()
        .route("/Journeys", axum::routing::post(post_journey))
        .route("/Journeys/mine", axum::routing::get(get_my_journeys))
        // A literal segment, like `mine` and `shared` (spec 2026-10-14
        // §5.8). The four routes a delegated client may reach are pinned in
        // `crate::auth::delegated::DELEGATED_ROUTES`.
        .route(
            "/Journeys/itinerary",
            axum::routing::post(super::journey_itinerary::post_itinerary),
        )
        // "Track this train" for an Iarnród Éireann train (a literal
        // segment, like `itinerary`).
        .route(
            "/Journeys/irish-train",
            axum::routing::post(super::journey_irish_train::post_irish_train),
        )
        // Ahead of `/Journeys/{journey_id}` -- pure documentation, since
        // `matchit` already resolves a literal segment ahead of a
        // same-position dynamic one regardless of registration order (see
        // `routes::train`'s own `literal_route_wins_over_same_position_dynamic_route`
        // precedent, and `/groups/join/{token}`'s identical shape). A real
        // journey id is all digits or a `j_` id (`JourneyId` extraction), so
        // the literal `shared` segment can never collide with one.
        .route(
            "/Journeys/shared/{token}",
            axum::routing::get(get_journey_by_share_token),
        )
        // `.delete(delete_journey)` chained onto the SAME `MethodRouter`,
        // not a second `.route("/Journeys/{journey_id}", ...)` call --
        // axum panics at router-build time ("Overlapping method route") on
        // two separate `.route()` registrations for one identical path;
        // `router_builds_without_panicking` (this file's own `db_tests`)
        // is the regression test that would have caught this.
        .route(
            "/Journeys/{journey_id}",
            axum::routing::get(get_journey).delete(delete_journey),
        )
        .route(
            "/Journeys/{journey_id}/legs/{leg_id}/candidates",
            axum::routing::get(get_leg_candidates),
        )
        .route(
            "/Journeys/{journey_id}/legs/{leg_id}/train",
            axum::routing::post(post_leg_train),
        )
        .route(
            "/Journeys/{journey_id}/legs",
            axum::routing::post(post_journey_leg),
        )
        .route(
            "/Journeys/{journey_id}/legs/{leg_id}",
            axum::routing::delete(delete_journey_leg).put(put_journey_leg),
        )
        .route(
            "/Journeys/{journey_id}/calendar.ics",
            axum::routing::get(super::calendar::journey_calendar),
        )
        .route(
            "/Journeys/{journey_id}/share-link",
            axum::routing::post(create_journey_share_link).delete(revoke_journey_share_link),
        )
        .route(
            "/Journeys/{journey_id}/share-link/extend",
            axum::routing::post(extend_journey_share_link),
        )
        // Regular journeys' leave-by (design §5.2), cookie-only.
        .route(
            "/Journeys/{journey_id}/station-buffer",
            axum::routing::put(put_station_buffer),
        )
        // Following a journey shared with the caller (DS-146), cookie-only.
        .route(
            "/Journeys/{journey_id}/follow",
            axum::routing::post(follow_journey).delete(unfollow_journey),
        )
        // Mid-journey changes (spec 2026-10-22 §7), cookie-only.
        .merge(super::journey_replan::router())
        // Regular journeys: the day's train (spec 2026-11-06 §6.4).
        .merge(super::regular_plan::router())
        // A leg's ticket details (2026-11-06), cookie-only.
        .merge(super::journey_tickets::router())
        // Reliability across the caller's journeys (2026-11-06).
        .merge(super::reliability::router())
        // Track this journey again, and move it.
        .merge(super::journey_repeat::router())
        // Recently deleted journeys and "Save again" (DS-474), cookie-only.
        .merge(super::recently_deleted::router())
}

/// Three mutually-exclusive leg-creation shapes, discriminated by an
/// explicit `mode` field on the wire (`"pin" | "knownTrain" | "window"`,
/// `#[serde(tag = "mode", rename_all = "camelCase")]`) rather than an
/// untagged enum -- an untagged enum's default serde error
/// ("data did not match any variant of untagged enum...") is exactly the
/// kind of internal, non-actionable message this codebase's
/// `validate_pin`/`validate_custom_name` family of user-facing errors
/// deliberately avoids; a missing/invalid `mode` instead gets serde's own
/// "unknown variant" message naming the three real, meaningful wire
/// values. See this plan's own Judgment Call 3 for why THREE shapes, not
/// two.
///
/// `rename_all_fields = "camelCase"`, ADDITIONALLY to the container-level
/// `rename_all` above, is load-bearing and not redundant with it: serde's
/// enum-level `rename_all` only renames the *variant* identifiers used for
/// the `mode` tag ("Pin" -> "pin" etc.) -- it does NOT cascade into the
/// fields of a struct-shaped variant the way it would for a plain struct.
/// Without `rename_all_fields` too, every field below (`originCrs`,
/// `scheduledDeparture`, `trainUid`, `departWindow`, the `skippedStations`
/// field this finding adds, ...) would only deserialize off a `snake_case`
/// wire key, which nothing that calls `POST /Journeys` (`TrackTrainForm.tsx`,
/// `TrackThisTrainButton.tsx`, this file's own `db_tests`) ever sends --
/// confirmed by writing `wire_format_tests` below against the *actual*
/// enum (not just believing the doc comments): every field failed to
/// deserialize with "missing field" until this attribute was added.
#[derive(Debug, Deserialize, ts_rs::TS)]
#[serde(
    tag = "mode",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(optional_fields = nullable)]
pub(crate) enum CreateJourneyLegRequest {
    /// The legacy CRS+time GUESS pin, field-for-field identical to
    /// `common::TrackPinRequest` -- what `TrackTrainForm.tsx`'s existing
    /// "Pick a departure" / manual-entry flow submits (Task 15).
    Pin {
        origin_crs: String,
        scheduled_departure: DateTime<Utc>,
        service_date: NaiveDate,
        #[serde(default)]
        destination_crs: Option<String>,
        #[serde(default)]
        operator: Option<String>,
        /// Field-for-field the same as `common::TrackPinRequest::skipped_stations`
        /// (same name, same default-empty-list semantics via
        /// `#[serde(default)]`) -- `TrackTrainForm.tsx`'s departure-board
        /// picker (`pickDeparture`) is the only producer of this signal
        /// anywhere in the codebase, and it's wired straight through to the
        /// `TrackPinRequest` built below, the same way it always reached
        /// `train_tracking::create_pin` via the legacy `POST /Train/track`
        /// route.
        #[serde(default)]
        #[ts(optional = nullable)]
        skipped_stations: Vec<String>,
        /// Darwin's CURRENT platform for the picked departure-board row, and
        /// the earliest platform this poller had seen for it, both captured
        /// by `TrackTrainForm.tsx`'s `pickDeparture` exactly as
        /// `skipped_stations` above is. Field-for-field the same as
        /// `common::TrackPinRequest::platform`/`planned_platform`, which is
        /// where they are forwarded below.
        ///
        /// Integration note (2026-09-22): these arrived with the legacy
        /// `POST /Train/track` body, which this route replaced. Without them
        /// here the pin-mode leg would deserialize fine but silently drop
        /// the platform snapshot, so the journey page would show no platform
        /// for the origin calling point of any journey pinned this way.
        /// `#[serde(default)]` for the same reason as `skipped_stations`:
        /// the CIF-picker and manual-entry paths have no platform signal at
        /// all, and an older frontend build omits the fields entirely.
        #[serde(default)]
        platform: Option<String>,
        #[serde(default)]
        planned_platform: Option<String>,
    },
    /// An already-known identity -- what `TrackThisTrainButton.tsx` submits
    /// (Task 14).
    ///
    /// `origin_crs`/`destination_crs` are OPTIONAL overrides for this leg's
    /// OWN boarding/alighting point -- distinct from the train's real full
    /// route (a traveller can board partway through a service's working, or
    /// alight before its final stop; see the origin/destination-override
    /// plan's "Why" section's Birmingham→Glasgow/Crewe→Preston example).
    /// Omitting both reproduces the historical behavior byte-for-byte: the
    /// data layer reads the leg's origin/destination back off the matched
    /// train's own pin-derived values instead (that plan's Judgment Call 1).
    /// Neither field is validated against the train's real calling points --
    /// only checked for being a well-formed CRS code, if supplied at all
    /// (that plan's Judgment Call 3; see
    /// `data::journeys::validate_known_train_overrides`'s own doc comment
    /// for the full reasoning).
    KnownTrain {
        train_uid: String,
        service_date: NaiveDate,
        #[serde(default)]
        origin_crs: Option<String>,
        #[serde(default)]
        destination_crs: Option<String>,
        /// The timetabled times of the calls picked, as the train's row
        /// showed them, for a train that calls twice at a station (additive,
        /// 2026-12-24; `data::booked_call`). Either alone will do; both need
        /// `originCrs` and `destinationCrs`.
        #[serde(default)]
        booked_departure: Option<DateTime<Utc>>,
        #[serde(default)]
        booked_arrival: Option<DateTime<Utc>>,
    },
    /// An open time-window search -- no train chosen yet. Design doc §2.1;
    /// creates an `'unmatched'` leg the caller browses via
    /// `GET .../candidates` and commits via `POST .../train` (Task 16).
    Window {
        origin_crs: String,
        destination_crs: String,
        service_date: NaiveDate,
        #[serde(default)]
        #[ts(optional = nullable)]
        depart_window: TimeWindow,
        #[serde(default)]
        #[ts(optional = nullable)]
        arrive_window: TimeWindow,
    },
    /// A leg we have no data for: a Tube ride, a bus, a walk (spec
    /// 2026-10-20-untracked-legs-and-tracked-train-states-design.md §2.4).
    /// Places and line are optional free text; the two times are required.
    /// Validated by `data::journeys::validate_untracked_leg`.
    Untracked(UntrackedLegRequest),
}

/// The fields of an untracked leg, shared by `POST /Journeys` and `POST
/// /Journeys/{id}/legs` (`mode: "untracked"`).
#[derive(Debug, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields = nullable)]
pub(crate) struct UntrackedLegRequest {
    #[ts(as = "crate::ts_values::TransitMode")]
    transit_mode: String,
    #[serde(default)]
    origin_name: Option<String>,
    #[serde(default)]
    destination_name: Option<String>,
    #[serde(default)]
    line_name: Option<String>,
    #[serde(default)]
    planned_departure: Option<DateTime<Utc>>,
    #[serde(default)]
    planned_arrival: Option<DateTime<Utc>>,
    /// The `TfL` stop each place was picked from (`GET /tfl/stops`), when it
    /// was (spec 2026-10-20-tfl-stop-lookup-design.md §4).
    #[serde(default)]
    origin_stop_id: Option<String>,
    #[serde(default)]
    destination_stop_id: Option<String>,
    /// The network ride it is (DS-237, additive): a plan's transit leg's
    /// `network`, its line's local id and its headsign. Checked by
    /// `journeys::attach_leg_timetable`.
    #[serde(default)]
    transit_network: Option<String>,
    #[serde(default)]
    transit_line_id: Option<String>,
    #[serde(default)]
    headsign: Option<String>,
}

impl UntrackedLegRequest {
    /// The leg's fields (`journeys::validate_untracked_leg`), then its
    /// stop ids (`journeys::attach_untracked_stops`), then its network
    /// ride (`journeys::attach_leg_timetable`).
    async fn validate(
        &self,
        pool: &sqlx::PgPool,
    ) -> Result<journeys::UntrackedLeg, (StatusCode, String)> {
        let leg = self.validate_fields()?;
        let leg = journeys::attach_untracked_stops(
            pool,
            leg,
            self.origin_stop_id.as_deref(),
            self.destination_stop_id.as_deref(),
        )
        .await
        .map_err(internal_error("check untracked leg stops"))?
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
        journeys::attach_leg_timetable(
            pool,
            leg,
            self.transit_network.as_deref(),
            self.transit_line_id.as_deref(),
            self.headsign.as_deref(),
        )
        .await
        .map_err(internal_error("check the leg's timetable"))?
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))
    }

    fn validate_fields(&self) -> Result<journeys::UntrackedLeg, (StatusCode, String)> {
        journeys::validate_untracked_leg(
            journeys::UntrackedLegInput {
                transit_mode: &self.transit_mode,
                origin_name: self.origin_name.as_deref(),
                destination_name: self.destination_name.as_deref(),
                line_name: self.line_name.as_deref(),
                planned_departure: self.planned_departure,
                planned_arrival: self.planned_arrival,
            },
            super::london_today(),
        )
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))
    }
}

#[derive(Debug, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields = nullable)]
pub(crate) struct CreateJourneyRequest {
    #[serde(default)]
    custom_name: Option<String>,
    leg: CreateJourneyLegRequest,
}

impl Keyed for CreateJourneyRequest {
    const ROUTE: &'static str = "journey";
}

impl Keyed for AddJourneyLegRequest {
    const ROUTE: &'static str = "leg";
}

/// Two of `CreateJourneyLegRequest`'s three shapes (no `Pin` -- spec §3's
/// "add a leg" only offers a direct known-train pick or an open
/// time-window search), for `POST /Journeys/{journeyId}/legs` (Phase 2).
/// Field names and the `mode` tag are IDENTICAL to the matching
/// `CreateJourneyLegRequest` variants on purpose -- same wire shape, same
/// serde gotcha applies: `rename_all_fields = "camelCase"` is REQUIRED in
/// addition to the container-level `rename_all`, or every field below
/// fails to deserialize off camelCase JSON (see `CreateJourneyLegRequest`'s
/// own doc comment for the full explanation; this plan's `wire_format_tests`
/// step below reproduces that same regression test against this enum).
#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(rename = "NewJourneyLegRequest", optional_fields = nullable)]
#[serde(
    tag = "mode",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum AddJourneyLegRequest {
    /// An already-known identity for an EXISTING journey's next leg -- what
    /// `AddJourneyLegButton.tsx`'s "I know the train" mode submits, and what
    /// `PlanTripFlow.tsx`'s multi-leg commit loop sends for every train leg
    /// after the first (`POST /Journeys/{journeyId}/legs`).
    ///
    /// `origin_crs`/`destination_crs` are OPTIONAL overrides for this leg's
    /// OWN boarding/alighting point -- distinct from the train's real full
    /// route (a traveller can board partway through a service's working, or
    /// alight before its final stop; see the origin/destination-override
    /// plan's "Why" section's Birmingham→Glasgow/Crewe→Preston example).
    /// Omitting both reproduces the historical behavior byte-for-byte: the
    /// data layer reads the leg's origin/destination back off the matched
    /// train's own pin-derived values instead (that plan's Judgment Call 1).
    /// Neither field is validated against the train's real calling points --
    /// only checked for being a well-formed CRS code, if supplied at all
    /// (that plan's Judgment Call 3; see
    /// `data::journeys::validate_known_train_overrides`'s own doc comment
    /// for the full reasoning).
    KnownTrain {
        train_uid: String,
        service_date: NaiveDate,
        #[serde(default)]
        origin_crs: Option<String>,
        #[serde(default)]
        destination_crs: Option<String>,
        /// The timetabled times of the calls picked, as the train's row
        /// showed them, for a train that calls twice at a station (additive,
        /// 2026-12-24; `data::booked_call`). Either alone will do; both need
        /// `originCrs` and `destinationCrs`.
        #[serde(default)]
        booked_departure: Option<DateTime<Utc>>,
        #[serde(default)]
        booked_arrival: Option<DateTime<Utc>>,
    },
    /// An open time-window search, as `CreateJourneyLegRequest::Window`,
    /// plus `filters` (DS-215): the Trains section's Between stations
    /// filters, saved with the leg so its candidates list only the trains
    /// they allow (`routes::trains::leg_filters`).
    Window {
        origin_crs: String,
        destination_crs: String,
        service_date: NaiveDate,
        #[serde(default)]
        #[ts(optional = nullable)]
        depart_window: TimeWindow,
        #[serde(default)]
        #[ts(optional = nullable)]
        arrive_window: TimeWindow,
        #[serde(default)]
        filters: Option<journeys::LegSearchFilters>,
    },
    /// A leg we have no data for: a Tube ride, a bus, a walk (spec
    /// 2026-10-20-untracked-legs-and-tracked-train-states-design.md §2.4).
    /// Places and line are optional free text; the two times are required.
    /// Validated by `data::journeys::validate_untracked_leg`.
    Untracked(UntrackedLegRequest),
}

#[expect(
    clippy::struct_field_names,
    reason = "a wire response: the camelCase names are the contract"
)]
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(rename = "AddJourneyLegResponse")]
#[serde(rename_all = "camelCase")]
pub(crate) struct AddLegResponse {
    // Deprecated (DS-534): use `leg_public_id`.
    leg_id: i64,
    // The new leg's opaque id.
    leg_public_id: String,
    /// `Some` only for a `knownTrain`-mode leg -- mirrors
    /// `CreateJourneyResponse::tracking_id`'s own `None`-for-window
    /// convention exactly.
    tracking_id: Option<i64>,
    // `tracking_id`'s opaque id (DS-534); `null` with it.
    tracking_public_id: Option<String>,
}

/// No live database needed -- pure wire-format deserialization, unlike
/// `db_tests` below. Covers Finding I2's regression risk directly: that
/// `CreateJourneyLegRequest::Pin`'s `skippedStations` field actually
/// deserializes off the wire (and defaults to empty when the caller omits
/// it, for an older frontend build or the CIF-picker/manual-entry path),
/// since `post_journey` silently dropped this value entirely before this
/// field existed at all.
///
/// Also covers the `rename_all_fields` gap this same investigation turned
/// up (see the enum's own doc comment above): before that attribute was
/// added, NONE of these three variants' camelCase wire fields deserialized
/// at all, not just `skippedStations` -- `pin_mode_leg_...` and
/// `known_train_and_window_mode_legs_deserialize_their_camel_case_fields`
/// below both fail with a real live "missing field" error against the enum
/// as it stood before that fix.
#[cfg(test)]
mod leg_candidate_json_tests {
    use std::collections::HashMap;

    use super::leg_candidate_json;

    /// The `json!`-patched row before it was typed, verbatim.
    fn legacy_leg_candidate_json(
        row: &serde_json::Value,
        leg_origin_crs: &str,
        leg_destination_crs: &str,
        destination_names: &HashMap<String, String>,
    ) -> serde_json::Value {
        let mut json = serde_json::to_value(crate::render::calling_point_departure_json(
            row,
            leg_origin_crs,
            destination_names,
        ))
        .unwrap_or_default();
        // The public arrival at the leg's destination, else the working one,
        // trimmed "HH:MM:SS" -> "HH:MM" exactly as the shared renderer serves
        // `scheduled` and `destinationArrival`, so the times on one row are
        // always the same shape and basis.
        let working_day_offset = row
            .get("leg_destination_arrival_day_offset")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let (arrival, day_offset) = crate::render::public_else_working(
            row,
            "leg_public_destination_arrival",
            "leg_destination_arrival",
            working_day_offset,
        );
        if let Some(object) = json.as_object_mut() {
            object.insert(
                "legOriginCrs".to_string(),
                serde_json::Value::String(leg_origin_crs.to_string()),
            );
            object.insert(
                "legDestinationCrs".to_string(),
                serde_json::Value::String(leg_destination_crs.to_string()),
            );
            object.insert(
                "legDestinationArrival".to_string(),
                arrival.map_or(serde_json::Value::Null, serde_json::Value::String),
            );
            object.insert(
                "legDestinationArrivalDayOffset".to_string(),
                serde_json::Value::from(day_offset),
            );
            // The PUBLIC arrival at the leg's destination (`publicDeparture`
            // comes from the shared renderer). `null` when the call has none,
            // e.g. until the next schedule publish.
            let public_arrival = row
                .get("leg_public_destination_arrival")
                .and_then(serde_json::Value::as_str)
                .map(|s| s.chars().take(5).collect::<String>());
            object.insert(
                "legPublicDestinationArrival".to_string(),
                public_arrival.map_or(serde_json::Value::Null, serde_json::Value::String),
            );
            let working_arrival = row
                .get("leg_destination_arrival")
                .and_then(serde_json::Value::as_str)
                .map(|s| s.chars().take(5).collect::<String>());
            object.insert(
                "legWorkingDestinationArrival".to_string(),
                working_arrival.map_or(serde_json::Value::Null, serde_json::Value::String),
            );
            let (_, departure_offset) = crate::render::public_else_working(
                row,
                "public_departure",
                "scheduled",
                row.get("day_offset")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
            );
            object.insert(
                "dayOffset".to_string(),
                serde_json::Value::from(departure_offset),
            );
        }
        json
    }

    use serde_json::json;

    /// One `search_journey_leg_candidates` row for a York->Newcastle leg
    /// riding a London Kings Cross -> Edinburgh service.
    fn row() -> serde_json::Value {
        json!({
            "uid": "P9E011",
            "destination_crs": "EDB",
            "true_origin_crs": "KGX",
            "scheduled": "19:00:00",
            "destination_arrival": "21:40:00",
            "destination_arrival_day_offset": 0,
            "leg_destination_arrival": "19:55:00",
            "leg_destination_arrival_day_offset": 0,
        })
    }

    #[test]
    fn renders_the_leg_s_own_endpoints_and_arrival_alongside_the_train_s_own_route() {
        let json = serde_json::to_value(leg_candidate_json(&row(), "YRK", "NCL", &HashMap::new()))
            .unwrap();
        // The leg: leaves York 19:00, reaches Newcastle 19:55.
        assert_eq!(json["stationCrs"], "YRK");
        assert_eq!(json["legOriginCrs"], "YRK");
        assert_eq!(json["legDestinationCrs"], "NCL");
        assert_eq!(json["scheduled"], "19:00");
        assert_eq!(json["legDestinationArrival"], "19:55");
        // The train, unchanged and still available as secondary detail --
        // this is what every candidate row USED to be labelled with, on
        // its own.
        assert_eq!(json["originCrs"], "KGX");
        assert_eq!(json["destinationCrs"], "EDB");
        assert_eq!(json["destinationArrival"], "21:40");
    }

    /// `scheduled` and `legDestinationArrival` serve the public times where
    /// they differ from the working ones, which stay available as
    /// `workingDeparture`/`legWorkingDestinationArrival`.
    #[test]
    fn leg_times_are_public_with_the_working_ones_alongside() {
        let mut row = row();
        row["scheduled"] = json!("18:59:00");
        row["public_departure"] = json!("19:00:00");
        row["leg_public_destination_arrival"] = json!("19:57:00");
        let json =
            serde_json::to_value(leg_candidate_json(&row, "YRK", "NCL", &HashMap::new())).unwrap();
        assert_eq!(json["scheduled"], "19:00");
        assert_eq!(json["workingDeparture"], "18:59");
        assert_eq!(json["legDestinationArrival"], "19:57");
        assert_eq!(json["legPublicDestinationArrival"], "19:57");
        assert_eq!(json["legWorkingDestinationArrival"], "19:55");
    }

    /// Booked to arrive at 23:59 and leave at 00:01, with a public arrival of
    /// 00:00: the public time served is the next day's.
    #[test]
    fn a_public_arrival_rounded_up_to_midnight_is_the_next_day() {
        let mut row = row();
        row["leg_destination_arrival"] = json!("23:59:00");
        row["leg_public_destination_arrival"] = json!("00:00:00");
        let json =
            serde_json::to_value(leg_candidate_json(&row, "YRK", "NCL", &HashMap::new())).unwrap();
        assert_eq!(json["legDestinationArrival"], "00:00");
        assert_eq!(json["legDestinationArrivalDayOffset"], 1);
    }

    #[test]
    fn a_missing_leg_arrival_is_an_explicit_null_not_a_guess_from_the_terminus() {
        let mut row = row();
        row["leg_destination_arrival"] = serde_json::Value::Null;
        let json =
            serde_json::to_value(leg_candidate_json(&row, "YRK", "NCL", &HashMap::new())).unwrap();
        assert!(json["legDestinationArrival"].is_null());
        // Specifically NOT silently backfilled from the terminus arrival,
        // which is a different station.
        assert_eq!(json["destinationArrival"], "21:40");
    }

    #[test]
    fn an_absent_day_offset_key_reads_as_same_day_rather_than_failing() {
        let mut row = row();
        row.as_object_mut()
            .unwrap()
            .remove("leg_destination_arrival_day_offset");
        let json =
            serde_json::to_value(leg_candidate_json(&row, "YRK", "NCL", &HashMap::new())).unwrap();
        assert_eq!(json["legDestinationArrivalDayOffset"], 0);
    }

    #[test]
    fn a_leg_that_ends_at_the_schedule_s_own_terminus_still_names_the_leg_s_end() {
        let json = serde_json::to_value(leg_candidate_json(&row(), "KGX", "EDB", &HashMap::new()))
            .unwrap();
        assert_eq!(json["legOriginCrs"], "KGX");
        assert_eq!(json["legDestinationCrs"], "EDB");
        assert_eq!(json["stationCrs"], "KGX");
    }

    /// Regression for the `destination_names` threading this function's own
    /// doc comment documents: `get_leg_candidates` resolves the SCHEDULE's
    /// own `destination_crs` (`row()`'s `EDB`, Edinburgh -- the train's true
    /// terminus), not `leg_destination_crs` (`NCL`, Newcastle -- where THIS
    /// leg gets off). A names map keyed by the leg destination must not
    /// leak through as `destinationName`.
    #[test]
    fn destination_name_resolves_the_schedules_own_terminus_not_the_legs_destination() {
        let names = HashMap::from([
            ("EDB".to_string(), "Edinburgh".to_string()),
            ("NCL".to_string(), "Newcastle".to_string()),
        ]);
        let json = serde_json::to_value(leg_candidate_json(&row(), "YRK", "NCL", &names)).unwrap();
        assert_eq!(json["destinationCrs"], "EDB");
        assert_eq!(json["destinationName"], "Edinburgh");
    }

    /// A destination CRS with no matching `stations` row degrades to a
    /// `null` name rather than a missing key or a panic -- the same
    /// contract every other name-resolving renderer in this crate
    /// (`render::station_departure_json`/`render::schedule_departure_json`)
    /// already establishes.
    #[test]
    fn destination_name_is_null_for_an_unresolved_code() {
        let json = serde_json::to_value(leg_candidate_json(&row(), "YRK", "NCL", &HashMap::new()))
            .unwrap();
        assert!(json["destinationName"].is_null());
        assert!(
            json.get("destinationName").is_some(),
            "must be explicit null, not omitted"
        );
    }

    /// A departure after the service date's midnight says so: `dayOffset` is
    /// the row's working day offset.
    #[test]
    fn day_offset_is_served_for_an_after_midnight_departure() {
        let mut after = row();
        after["scheduled"] = json!("00:30:00");
        after["day_offset"] = json!(1);
        let json = serde_json::to_value(leg_candidate_json(&after, "YRK", "NCL", &HashMap::new()))
            .unwrap();
        assert_eq!(json["dayOffset"], 1);
        let json = serde_json::to_value(leg_candidate_json(&row(), "YRK", "NCL", &HashMap::new()))
            .unwrap();
        assert_eq!(json["dayOffset"], 0);
    }

    /// A candidate row serves what the patched row did, across the stored
    /// shapes (public times or none, names known or not).
    #[test]
    fn typed_candidate_rows_match_the_patched_rows() {
        let names = HashMap::from([("EDB".to_string(), "Edinburgh".to_string())]);
        let mut public = row();
        public["scheduled"] = json!("18:59:30");
        public["public_departure"] = json!("19:00:00");
        public["leg_public_destination_arrival"] = json!("19:57:00");
        public["operator_atoc"] = json!("GR");
        public["headcode"] = json!("1S11");
        for row in [row(), public] {
            for names in [&names, &HashMap::new()] {
                let mut new =
                    serde_json::to_value(leg_candidate_json(&row, "YRK", "NCL", names)).unwrap();
                // The service mode and live state the route fills in after.
                for key in ["serviceMode", "liveTracking", "live", "predictedStart"] {
                    new.as_object_mut().unwrap().remove(key);
                }
                assert_eq!(new, legacy_leg_candidate_json(&row, "YRK", "NCL", names));
            }
        }
    }
}

#[cfg(test)]
mod wire_format_tests {
    use super::{AddJourneyLegRequest, CreateJourneyLegRequest};

    #[test]
    fn pin_mode_leg_deserializes_a_present_skipped_stations_array() {
        let leg: CreateJourneyLegRequest = serde_json::from_str(
            r#"{
                "mode": "pin",
                "originCrs": "WAT",
                "scheduledDeparture": "2026-09-22T18:32:00Z",
                "serviceDate": "2026-09-22",
                "skippedStations": ["CLJ", "WOK"]
            }"#,
        )
        .expect("valid pin-mode leg JSON should deserialize");

        let CreateJourneyLegRequest::Pin {
            skipped_stations, ..
        } = leg
        else {
            panic!("expected a Pin-mode leg, got {leg:?}");
        };
        assert_eq!(skipped_stations, vec!["CLJ".to_string(), "WOK".to_string()]);
    }

    #[test]
    fn pin_mode_leg_defaults_skipped_stations_to_empty_when_omitted() {
        let leg: CreateJourneyLegRequest = serde_json::from_str(
            r#"{
                "mode": "pin",
                "originCrs": "WAT",
                "scheduledDeparture": "2026-09-22T18:32:00Z",
                "serviceDate": "2026-09-22"
            }"#,
        )
        .expect("a pin-mode leg omitting skippedStations should still deserialize");

        let CreateJourneyLegRequest::Pin {
            skipped_stations, ..
        } = leg
        else {
            panic!("expected a Pin-mode leg, got {leg:?}");
        };
        assert_eq!(skipped_stations, [] as [String; 0]);
    }

    #[test]
    fn known_train_and_window_mode_legs_deserialize_their_camel_case_fields() {
        let known_train: CreateJourneyLegRequest = serde_json::from_str(
            r#"{"mode": "knownTrain", "trainUid": "A11111", "serviceDate": "2026-09-22"}"#,
        )
        .expect("valid knownTrain-mode leg JSON should deserialize");
        let CreateJourneyLegRequest::KnownTrain {
            origin_crs,
            destination_crs,
            ..
        } = known_train
        else {
            panic!("expected a KnownTrain-mode leg, got {known_train:?}");
        };
        assert_eq!(origin_crs, None);
        assert_eq!(destination_crs, None);

        let window: CreateJourneyLegRequest = serde_json::from_str(
            r#"{
                "mode": "window",
                "originCrs": "WAT",
                "destinationCrs": "RDG",
                "serviceDate": "2026-09-22",
                "departWindow": {"after": "08:00:00"}
            }"#,
        )
        .expect("valid window-mode leg JSON should deserialize");
        assert!(matches!(window, CreateJourneyLegRequest::Window { .. }));
    }

    #[test]
    fn add_journey_leg_known_train_and_window_mode_legs_deserialize_their_camel_case_fields() {
        let known_train: AddJourneyLegRequest = serde_json::from_str(
            r#"{"mode": "knownTrain", "trainUid": "A11111", "serviceDate": "2026-09-22"}"#,
        )
        .expect("valid knownTrain-mode leg JSON should deserialize");
        let AddJourneyLegRequest::KnownTrain {
            origin_crs,
            destination_crs,
            ..
        } = known_train
        else {
            panic!("expected a KnownTrain-mode leg, got {known_train:?}");
        };
        assert_eq!(origin_crs, None);
        assert_eq!(destination_crs, None);

        let window: AddJourneyLegRequest = serde_json::from_str(
            r#"{
                "mode": "window",
                "originCrs": "WAT",
                "destinationCrs": "RDG",
                "serviceDate": "2026-09-22",
                "departWindow": {"after": "08:00:00"}
            }"#,
        )
        .expect("valid window-mode leg JSON should deserialize");
        assert!(matches!(window, AddJourneyLegRequest::Window { .. }));
    }

    /// The point of the origin/destination-override plan: a `knownTrain`
    /// body that DOES set `originCrs`/`destinationCrs` deserializes both as
    /// `Some(...)`, for both request shapes -- the counterpart to the two
    /// tests above, which only ever exercise the omitted (`None`, `None`)
    /// case.
    #[test]
    fn known_train_mode_leg_deserializes_its_optional_origin_and_destination_overrides() {
        let create: CreateJourneyLegRequest = serde_json::from_str(
            r#"{
                "mode": "knownTrain",
                "trainUid": "A11111",
                "serviceDate": "2026-09-22",
                "originCrs": "CRE",
                "destinationCrs": "PRE"
            }"#,
        )
        .expect("valid knownTrain-mode leg JSON with overrides should deserialize");
        let CreateJourneyLegRequest::KnownTrain {
            origin_crs,
            destination_crs,
            ..
        } = create
        else {
            panic!("expected a KnownTrain-mode leg, got {create:?}");
        };
        assert_eq!(origin_crs, Some("CRE".to_string()));
        assert_eq!(destination_crs, Some("PRE".to_string()));

        let add: AddJourneyLegRequest = serde_json::from_str(
            r#"{
                "mode": "knownTrain",
                "trainUid": "A11111",
                "serviceDate": "2026-09-22",
                "originCrs": "CRE",
                "destinationCrs": "PRE"
            }"#,
        )
        .expect("valid knownTrain-mode leg JSON with overrides should deserialize");
        let AddJourneyLegRequest::KnownTrain {
            origin_crs,
            destination_crs,
            ..
        } = add
        else {
            panic!("expected a KnownTrain-mode leg, got {add:?}");
        };
        assert_eq!(origin_crs, Some("CRE".to_string()));
        assert_eq!(destination_crs, Some("PRE".to_string()));
    }
}

#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateJourneyResponse {
    // Deprecated (DS-534): use `journey_public_id`.
    journey_id: i64,
    // The new journey's opaque id.
    journey_public_id: String,
    // Deprecated (DS-534): use `leg_public_id`.
    leg_id: i64,
    // The first leg's opaque id.
    leg_public_id: String,
    /// `None` only for a `window`-mode leg -- no train is bound yet.
    tracking_id: Option<i64>,
    // `tracking_id`'s opaque id (DS-534); `null` with it.
    tracking_public_id: Option<String>,
    /// Mirrors `train::TrackPinResponse::resolution_status` for a
    /// `pin`-mode leg; `None` for `knownTrain`/`window` modes, neither of
    /// which has an equivalent synchronous-match-attempt outcome to report
    /// (a `knownTrain` leg is resolved eagerly, immediately, below; a
    /// `window` leg has no train at all yet).
    #[ts(as = "Option<crate::ts_values::ResolutionStatus>")]
    resolution_status: Option<&'static str>,
}

impl CreateJourneyResponse {
    /// The answer for the journey, first leg and tracked train just made on
    /// `conn`'s transaction, its opaque ids read there too.
    async fn read(
        conn: &mut sqlx::PgConnection,
        (journey_id, leg_id, tracking_id): (i64, i64, Option<i64>),
        resolution_status: Option<&'static str>,
    ) -> Result<Self, (StatusCode, String)> {
        use crate::data::public_id::{Journey, Leg, Tracking, public_id};
        let failed = internal_error("read the new journey's public ids");
        let tracking_public_id = match tracking_id {
            Some(id) => Some(
                public_id::<Tracking, _>(&mut *conn, id)
                    .await
                    .map_err(&failed)?,
            ),
            None => None,
        };
        Ok(Self {
            journey_id,
            journey_public_id: public_id::<Journey, _>(&mut *conn, journey_id)
                .await
                .map_err(&failed)?,
            leg_id,
            leg_public_id: public_id::<Leg, _>(&mut *conn, leg_id)
                .await
                .map_err(&failed)?,
            tracking_id,
            tracking_public_id,
            resolution_status,
        })
    }
}

impl AddLegResponse {
    /// The answer for the leg and tracked train just added on `conn`'s
    /// transaction, their opaque ids read there too.
    async fn read(
        conn: &mut sqlx::PgConnection,
        leg_id: i64,
        tracking_id: Option<i64>,
    ) -> Result<Self, (StatusCode, String)> {
        use crate::data::public_id::{Leg, Tracking, public_id};
        let failed = internal_error("read the new leg's public ids");
        Ok(Self {
            leg_id,
            leg_public_id: public_id::<Leg, _>(&mut *conn, leg_id)
                .await
                .map_err(&failed)?,
            tracking_id,
            tracking_public_id: match tracking_id {
                Some(id) => Some(
                    public_id::<Tracking, _>(&mut *conn, id)
                        .await
                        .map_err(&failed)?,
                ),
                None => None,
            },
        })
    }
}

/// 400 once `user_id` has [`journeys::MAX_JOURNEYS_PER_USER`] hand-made
/// journeys. Every route that makes a journey checks it: `POST /Journeys`
/// and, since a train tracked on its own is a journey (DS-124), the two
/// old track routes in `routes::train`.
pub(crate) async fn enforce_journey_cap(
    app: &App,
    user_id: &str,
) -> Result<(), (StatusCode, String)> {
    let owned = journeys::count_manual_journeys_for_user(&app.database, user_id)
        .await
        .map_err(internal_error("count journeys"))?;
    if owned >= journeys::MAX_JOURNEYS_PER_USER {
        return Err((
            StatusCode::BAD_REQUEST,
            crate::data::quota::Exceeded::Journeys.message(),
        ));
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "long but linear; splitting it would scatter its shared state across helpers"
)]
async fn post_journey(
    State(app): State<App>,
    user: AuthenticatedUser,
    KeyedJson { body, key }: KeyedJson<CreateJourneyRequest>,
) -> Result<Response, (StatusCode, String)> {
    let key = key.as_ref();
    // A retry gets its first answer before anything else is checked.
    if let Some(answer) = idempotency::earlier_answer(&app.database, &user.id, key).await? {
        return Ok(answer);
    }
    // 2026-09 Signal Box Audit Low finding: `body.custom_name` used to be
    // passed straight through to `create_journey_with_*` (`as_deref()`,
    // unvalidated) -- unlike every other custom-name write path in this
    // codebase (`train_tracking::validate_custom_name`, called by both
    // tracked-train/ticket rename routes; `routes::groups`'s
    // `validate_group_name`, same cap). That let a whitespace-only name
    // persist a leftover-looking blank, or a multi-megabyte name get
    // written to `journeys.custom_name` (no `CHECK` constraint on that
    // column) and echoed back to every group member who can see this
    // journey (design doc §6). Reuses `train_tracking::validate_custom_name`
    // directly rather than duplicating it -- a journey's custom name is
    // optional exactly like a tracked train's, so its "blank clears the
    // name" semantics apply here unchanged, and `common::CUSTOM_NAME_MAX_LENGTH`
    // is the one cap this codebase already established for a free-text
    // display name.
    let custom_name = train_tracking::validate_custom_name(body.custom_name.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    // Per-user cap (2026-09-26 review, L10) -- every arm below inserts a new
    // `journeys` row. Same route-level count-then-insert shape (and the same
    // accepted "a concurrent burst can land a few over" race) as
    // `routes::lines`'s custom-line cap; see `journeys::MAX_JOURNEYS_PER_USER`
    // for the value and why template-materialized journeys don't count.
    enforce_journey_cap(&app, &user.id).await?;
    match body.leg {
        CreateJourneyLegRequest::Pin {
            origin_crs,
            scheduled_departure,
            service_date,
            destination_crs,
            operator,
            skipped_stations,
            platform,
            planned_platform,
        } => {
            let pin = common::TrackPinRequest {
                service_date,
                origin_crs,
                scheduled_departure,
                destination_crs,
                operator,
                // Wired straight through from the wire request -- an older
                // frontend build, or the CIF-picker/manual-entry path
                // (neither of which has this signal at all), still
                // deserializes as an empty list, "no known skip", via
                // `#[serde(default)]` on `CreateJourneyLegRequest::Pin`'s
                // own `skipped_stations` field above.
                skipped_stations,
                // Same straight-through wiring, for the platform snapshot --
                // see `CreateJourneyLegRequest::Pin`'s own fields above.
                platform,
                planned_platform,
            };
            train_tracking::validate_pin(&pin, Utc::now())
                .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            crate::routes::train::enforce_pin_cap(&app, &user.id).await?;

            let mut tx = match idempotency::begin(&app.database, &user.id, key).await? {
                Begun::Fresh(tx) => tx,
                Begun::Answered(answer) => return Ok(answer),
            };
            let (journey_id, leg_id, tracking_id) = journeys::create_journey_with_pin_leg_on(
                &mut tx,
                &user.id,
                custom_name.as_deref(),
                &pin,
            )
            .await
            .map_err(internal_error("create journey (pin leg)"))?;
            let mut answer = CreateJourneyResponse::read(
                &mut tx,
                (journey_id, leg_id, Some(tracking_id)),
                Some("pending"),
            )
            .await?;
            idempotency::commit(tx, &user.id, key, &answer).await?;

            // Same best-effort synchronous match attempts
            // `routes::train::post_track` already makes for the exact same
            // `create_pin` call -- kept in lockstep so a pin-mode journey
            // resolves exactly as fast as a legacy bare pin would have
            // (design doc §7.2: "the literal same code path from this
            // point on").
            let resolution_status = match schedule_matching::attempt_schedule_match(
                &app.database,
                tracking_id,
                &pin.origin_crs,
                pin.scheduled_departure,
                // Kept in lockstep with `routes::train::post_track`'s own call
                // (this leg IS a `create_pin` pin): the destination the user
                // picked is what breaks a same-minute tie between two real
                // services at a busy station -- see
                // `schedule_matching::find_schedule_match`'s round 4(a).
                pin.destination_crs.as_deref(),
                pin.service_date,
                &app.schedule_crs_line_index,
                &pin.skipped_stations,
                // Kept in lockstep with `routes::train::post_track`'s own
                // call, per the design doc's "the literal same code path
                // from this point on" -- the platform snapshot has to reach
                // the match attempt here exactly as it does there, or a
                // pin-mode journey would resolve without the origin
                // platform a legacy bare pin would have carried.
                pin.platform.as_deref(),
                pin.planned_platform.as_deref(),
            )
            .await
            {
                Ok(true) => "schedule_matched",
                Ok(false) => "pending",
                Err(err) => {
                    tracing::warn!(
                        error = ?err,
                        tracking_id,
                        "schedule match attempt failed at journey creation; leg stays pending"
                    );
                    "pending"
                }
            };
            // Unconditional, exactly as `routes::train::post_track`'s own
            // sibling call is -- including when `attempt_schedule_match`
            // above just returned `schedule_matched` and therefore already
            // bound this leg to a `trains` row with a known `train_uid`. A
            // schedule match supplies timetable data but no TRUST
            // movements, so an already-identified leg whose train has
            // already run still wants this backfill. What makes that safe
            // is `attempt_backlog_match`'s own contradiction filter (added
            // 2026-09-25): a CRS+time candidate whose TRUST-confirmed
            // `train_uid` differs from the one this subscription already
            // knows itself to be tracking is rejected before anything is
            // replayed or repointed. Without that filter this call could
            // (and in production did) replay a different train's history
            // onto a correctly-matched leg and repoint its `trains_id` --
            // see that function's own comment.
            if let Err(err) = crate::data::trust_event_backlog_match::attempt_backlog_match_via(
                &app.database,
                tracking_id,
                &pin.origin_crs,
                pin.scheduled_departure,
                // Queued for the writer's outbox loop (DS-118).
                crate::data::trust_event_backlog_match::ReplayWrite::Outbox,
            )
            .await
            {
                tracing::warn!(error = ?err, tracking_id, "backlog match attempt failed; leg remains pending");
            }

            if resolution_status != "pending" {
                idempotency::keep_resolution_status(
                    &app.database,
                    &user.id,
                    key,
                    journey_id,
                    resolution_status,
                )
                .await;
            }
            answer.resolution_status = Some(resolution_status);
            Ok(Json(answer).into_response())
        }
        CreateJourneyLegRequest::KnownTrain {
            train_uid,
            service_date,
            origin_crs,
            destination_crs,
            booked_departure,
            booked_arrival,
        } => {
            journeys::validate_train_uid(&train_uid)
                .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            journeys::validate_known_train_overrides(
                origin_crs.as_deref(),
                destination_crs.as_deref(),
            )
            .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            // 2026-09-26 review, Low finding 11: CIF's own convention is an
            // uppercase `train_uid` (every row this app writes carries
            // one), but every downstream lookup keyed on it is exact-case
            // -- so a hand-typed lowercase uid here would mint a fresh,
            // unattributable `trains` row that no real TRUST/CIF event for
            // the same physical train would ever resolve to. Normalized
            // the same way `origin_crs`/`destination_crs` just below
            // already are.
            let train_uid = train_uid.trim().to_ascii_uppercase();
            // The pin's 28-day horizon and per-user cap, which this leg type
            // used to skip; checked before the `trains` row is minted.
            crate::routes::train::enforce_tracking_horizon(service_date)?;
            crate::routes::train::enforce_pin_cap_for_train(
                &app,
                &user.id,
                &train_uid,
                service_date,
            )
            .await?;

            // A hand-entered origin/destination must be one the train
            // really calls at, in order, with boarding and alighting
            // allowed (checked before the `trains` row is minted).
            reject_uncallable_train_leg(
                &app,
                &train_uid,
                service_date,
                origin_crs.as_deref(),
                destination_crs.as_deref(),
            )
            .await?;
            let booked = check_booked_call(
                &app,
                &train_uid,
                service_date,
                (origin_crs.as_deref(), destination_crs.as_deref()),
                BookedCall {
                    departure: booked_departure,
                    arrival: booked_arrival,
                },
            )
            .await?;
            let trains_id =
                crate::data::trains::find_or_create_train(&app.database, &train_uid, service_date)
                    .await
                    .map_err(internal_error("find or create train"))?;
            // Same trim+uppercase normalization `Window`-mode's own
            // `origin_crs`/`destination_crs` get below -- a `knownTrain`
            // override is structurally the same caller-typed CRS string as
            // a `window`-mode field, not `pin`-mode's separate legacy
            // as-is convention (origin/destination-override plan's
            // Judgment Call 4).
            let origin_override = origin_crs.as_deref().map(|s| s.trim().to_ascii_uppercase());
            let destination_override = destination_crs
                .as_deref()
                .map(|s| s.trim().to_ascii_uppercase());
            let mut tx = match idempotency::begin(&app.database, &user.id, key).await? {
                Begun::Fresh(tx) => tx,
                Begun::Answered(answer) => return Ok(answer),
            };
            let (journey_id, leg_id, tracking_id) =
                journeys::create_journey_with_known_train_call_on(
                    &mut tx,
                    &user.id,
                    custom_name.as_deref(),
                    trains_id,
                    service_date,
                    (origin_override.as_deref(), destination_override.as_deref()),
                    booked,
                )
                .await
                .map_err(internal_error("create journey (known-train leg)"))?;
            let answer =
                CreateJourneyResponse::read(&mut tx, (journey_id, leg_id, Some(tracking_id)), None)
                    .await?;
            idempotency::commit(tx, &user.id, key, &answer).await?;

            // Same best-effort enrichment `routes::train::post_track_by_uid`
            // already makes for the exact same `create_subscription_for_train`
            // call.
            crate::routes::train::enrich_shared_train(
                &app,
                tracking_id,
                trains_id,
                &train_uid,
                service_date,
            )
            .await;

            Ok(Json(answer).into_response())
        }
        CreateJourneyLegRequest::Window {
            origin_crs,
            destination_crs,
            service_date,
            depart_window,
            arrive_window,
        } => {
            journeys::validate_window_leg(
                &origin_crs,
                &destination_crs,
                &depart_window,
                &arrive_window,
            )
            .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            // The pin's 28-day horizon and per-user cap: the leg holds no
            // subscription yet, but picking its train makes one.
            crate::routes::train::enforce_tracking_horizon(service_date)?;
            crate::routes::train::enforce_pin_cap(&app, &user.id).await?;

            let mut tx = match idempotency::begin(&app.database, &user.id, key).await? {
                Begun::Fresh(tx) => tx,
                Begun::Answered(answer) => return Ok(answer),
            };
            let (journey_id, leg_id) = journeys::create_journey_with_window_leg_on(
                &mut tx,
                &user.id,
                custom_name.as_deref(),
                &origin_crs.trim().to_ascii_uppercase(),
                &destination_crs.trim().to_ascii_uppercase(),
                service_date,
                depart_window,
                arrive_window,
            )
            .await
            .map_err(internal_error("create journey (window leg)"))?;
            let answer =
                CreateJourneyResponse::read(&mut tx, (journey_id, leg_id, None), None).await?;
            idempotency::commit(tx, &user.id, key, &answer).await?;
            Ok(Json(answer).into_response())
        }
        CreateJourneyLegRequest::Untracked(request) => {
            // No tracked-train cap: an untracked leg tracks nothing.
            let leg = request.validate(&app.database).await?;
            let mut tx = match idempotency::begin(&app.database, &user.id, key).await? {
                Begun::Fresh(tx) => tx,
                Begun::Answered(answer) => return Ok(answer),
            };
            let (journey_id, leg_id) = journeys::create_journey_with_untracked_leg_on(
                &mut tx,
                &user.id,
                custom_name.as_deref(),
                &leg,
            )
            .await
            .map_err(internal_error("create journey (untracked leg)"))?;
            let answer =
                CreateJourneyResponse::read(&mut tx, (journey_id, leg_id, None), None).await?;
            idempotency::commit(tx, &user.id, key, &answer).await?;
            Ok(Json(answer).into_response())
        }
    }
}

/// `POST /Journeys/{journeyId}/legs` -- adds a new leg to an existing
/// journey the caller owns (spec §3). `leg_order` is assigned by
/// `data::journeys::add_known_train_leg_to_journey`/`add_window_leg_to_journey`
/// as `max(leg_order) + 1` for this journey, never supplied by the caller.
/// Same 404-never-403 ownership convention as every other route in this
/// app: "journey doesn't exist" and "journey exists but isn't yours" are
/// indistinguishable to the caller. With an `Idempotency-Key` it is added
/// once: the key is bound to the journey and `before` as well as the body.
#[expect(
    clippy::too_many_lines,
    reason = "one arm per leg mode; long but linear"
)]
async fn post_journey_leg(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    Query(query): Query<AddLegQuery>,
    KeyedJson { body, key }: KeyedJson<AddJourneyLegRequest>,
) -> Result<Response, (StatusCode, String)> {
    let before_named = query.before.as_ref().map(|before| match before {
        LegRef::Legacy(id) => id.to_string(),
        LegRef::Public(id, _) => id.clone(),
    });
    let key = match key {
        Some(key) => Some(key.bound_to(&(journey_id, before_named))?),
        None => None,
    };
    let key = key.as_ref();
    // A retry gets its first answer before anything else is checked.
    if let Some(answer) = idempotency::earlier_answer(&app.database, &user.id, key).await? {
        return Ok(answer);
    }
    let before = match &query.before {
        Some(before) => Some(
            before
                .resolve(&app.database)
                .await
                .map_err(|err| internal_error("resolve the leg to add before")(err.into()))?,
        ),
        None => None,
    };
    match body {
        AddJourneyLegRequest::KnownTrain {
            train_uid,
            service_date,
            origin_crs,
            destination_crs,
            booked_departure,
            booked_arrival,
        } => {
            journeys::validate_train_uid(&train_uid)
                .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            journeys::validate_known_train_overrides(
                origin_crs.as_deref(),
                destination_crs.as_deref(),
            )
            .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            // 2026-09-26 review, Low finding 11 -- see `post_journey`'s own
            // `KnownTrain` arm's identical comment, above: CIF's own
            // convention is an uppercase `train_uid`, every downstream
            // lookup is exact-case, so this normalizes a hand-typed
            // lowercase uid before it can mint an unattributable `trains`
            // row.
            let train_uid = train_uid.trim().to_ascii_uppercase();
            // The pin's 28-day horizon and per-user cap, which this leg type
            // used to skip; checked before the `trains` row is minted.
            crate::routes::train::enforce_tracking_horizon(service_date)?;
            crate::routes::train::enforce_pin_cap_for_train(
                &app,
                &user.id,
                &train_uid,
                service_date,
            )
            .await?;

            // A hand-entered origin/destination must be one the train
            // really calls at, in order, with boarding and alighting
            // allowed (checked before the `trains` row is minted).
            reject_uncallable_train_leg(
                &app,
                &train_uid,
                service_date,
                origin_crs.as_deref(),
                destination_crs.as_deref(),
            )
            .await?;
            let booked = check_booked_call(
                &app,
                &train_uid,
                service_date,
                (origin_crs.as_deref(), destination_crs.as_deref()),
                BookedCall {
                    departure: booked_departure,
                    arrival: booked_arrival,
                },
            )
            .await?;
            let trains_id =
                crate::data::trains::find_or_create_train(&app.database, &train_uid, service_date)
                    .await
                    .map_err(internal_error("find or create train"))?;
            // Same trim+uppercase normalization `Window`-mode's own
            // `origin_crs`/`destination_crs` get below -- a `knownTrain`
            // override is structurally the same caller-typed CRS string as
            // a `window`-mode field, not `pin`-mode's separate legacy
            // as-is convention (origin/destination-override plan's
            // Judgment Call 4).
            let origin_override = origin_crs.as_deref().map(|s| s.trim().to_ascii_uppercase());
            let destination_override = destination_crs
                .as_deref()
                .map(|s| s.trim().to_ascii_uppercase());
            let mut tx = match idempotency::begin(&app.database, &user.id, key).await? {
                Begun::Fresh(tx) => tx,
                Begun::Answered(answer) => return Ok(answer),
            };
            let added = journeys::add_known_train_leg_to_journey_at(
                &mut tx,
                journey_id,
                &user.id,
                trains_id,
                service_date,
                origin_override.as_deref(),
                destination_override.as_deref(),
                before,
                booked,
            )
            .await
            .map_err(internal_error("add leg to journey (known-train)"))?;
            let (mut tx, (leg_id, tracking_id)) = added_or_undone(tx, added).await?;
            let answer = AddLegResponse::read(&mut tx, leg_id, Some(tracking_id)).await?;
            idempotency::commit(tx, &user.id, key, &answer).await?;

            // Same best-effort enrichment `post_journey`'s own `KnownTrain`
            // arm and `post_leg_train` already make for the exact same
            // `create_subscription_for_train` call.
            crate::routes::train::enrich_shared_train(
                &app,
                tracking_id,
                trains_id,
                &train_uid,
                service_date,
            )
            .await;

            Ok(Json(answer).into_response())
        }
        AddJourneyLegRequest::Window {
            origin_crs,
            destination_crs,
            service_date,
            depart_window,
            arrive_window,
            filters,
        } => {
            journeys::validate_window_leg(
                &origin_crs,
                &destination_crs,
                &depart_window,
                &arrive_window,
            )
            .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            // The pin's 28-day horizon and per-user cap: the leg holds no
            // subscription yet, but picking its train makes one.
            crate::routes::train::enforce_tracking_horizon(service_date)?;
            crate::routes::train::enforce_pin_cap(&app, &user.id).await?;
            let origin_crs = origin_crs.trim().to_ascii_uppercase();
            let destination_crs = destination_crs.trim().to_ascii_uppercase();
            // The Between stations search's own checks, before the leg is
            // saved: a filter its candidates would refuse is a 400 now.
            let filters = match filters {
                Some(filters) => {
                    crate::routes::trains::leg_filters::check(
                        &app,
                        &filters,
                        &origin_crs,
                        &destination_crs,
                        service_date,
                    )
                    .await?
                }
                None => None,
            };

            let mut tx = match idempotency::begin(&app.database, &user.id, key).await? {
                Begun::Fresh(tx) => tx,
                Begun::Answered(answer) => return Ok(answer),
            };
            let added = journeys::add_window_leg_to_journey_at(
                &mut tx,
                journey_id,
                &user.id,
                &origin_crs,
                &destination_crs,
                service_date,
                depart_window,
                arrive_window,
                before,
                filters.as_ref(),
            )
            .await
            .map_err(internal_error("add leg to journey (window)"))?;
            let (mut tx, leg_id) = added_or_undone(tx, added).await?;
            let answer = AddLegResponse::read(&mut tx, leg_id, None).await?;
            idempotency::commit(tx, &user.id, key, &answer).await?;

            Ok(Json(answer).into_response())
        }
        AddJourneyLegRequest::Untracked(request) => {
            let leg = request.validate(&app.database).await?;
            let mut tx = match idempotency::begin(&app.database, &user.id, key).await? {
                Begun::Fresh(tx) => tx,
                Begun::Answered(answer) => return Ok(answer),
            };
            let added = journeys::add_untracked_leg_to_journey_at(
                &mut tx, journey_id, &user.id, &leg, before,
            )
            .await
            .map_err(internal_error("add leg to journey (untracked)"))?;
            let (mut tx, leg_id) = added_or_undone(tx, added).await?;
            let answer = AddLegResponse::read(&mut tx, leg_id, None).await?;
            idempotency::commit(tx, &user.id, key, &answer).await?;
            Ok(Json(answer).into_response())
        }
    }
}

/// The transaction a leg was added on, and the leg; or, the transaction
/// rolled back, why not.
async fn added_or_undone<T>(
    tx: sqlx::Transaction<'_, sqlx::Postgres>,
    added: journeys::AddLegOutcome<T>,
) -> Result<(sqlx::Transaction<'_, sqlx::Postgres>, T), (StatusCode, String)> {
    match added_leg_or_error(added) {
        Ok(leg) => Ok((tx, leg)),
        Err(refused) => {
            tx.rollback()
                .await
                .map_err(|err| internal_error("undo adding a leg")(err.into()))?;
            Err(refused)
        }
    }
}

/// Maps [`journeys::AddLegOutcome`] onto `post_journey_leg`'s wire
/// statuses: `404` for a missing/not-yours journey (unchanged), `400` once
/// the journey already holds [`journeys::MAX_LEGS_PER_JOURNEY`] legs
/// (2026-09-26 review, L10).
fn added_leg_or_error<T>(outcome: journeys::AddLegOutcome<T>) -> Result<T, (StatusCode, String)> {
    match outcome {
        journeys::AddLegOutcome::Added(value) => Ok(value),
        journeys::AddLegOutcome::NotFound => {
            Err((StatusCode::NOT_FOUND, "no journey with that id".to_string()))
        }
        journeys::AddLegOutcome::AtCap => Err((
            StatusCode::BAD_REQUEST,
            format!(
                "This journey already has {} legs, which is the maximum.",
                journeys::MAX_LEGS_PER_JOURNEY
            ),
        )),
        journeys::AddLegOutcome::NoSuchLeg => Err((
            StatusCode::NOT_FOUND,
            "no journey leg with that id to add before".to_string(),
        )),
    }
}

/// `POST /Journeys/{journeyId}/legs`'s query: `before={legId}` inserts the
/// new leg in front of that leg (spec 2026-10-20 §2.3), moving it and the
/// legs after it one place down; absent appends, as before. The leg is
/// named by its `publicId` or its deprecated numeric `id` (DS-534); an
/// unknown public id is the same 404 as a leg that is not this journey's.
/// Unknown keys are refused, so a typo can't silently append.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AddLegQuery {
    #[serde(default)]
    before: Option<LegRef>,
}

/// `PUT /Journeys/{journeyId}/legs/{legId}`: replaces an untracked leg's
/// mode, places, line and times in place (spec 2026-10-20 §2.4), with the
/// same body and rules as adding one, minus `mode`. 404 for no such leg or
/// not the caller's; 400 for a train leg (pick another train with `.../train`
/// instead) or invalid fields. 204 on success.
async fn put_journey_leg(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    LegId(leg_id): LegId,
    Json(request): Json<UntrackedLegRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let leg = request.validate(&app.database).await?;
    match journeys::update_untracked_leg(&app.database, journey_id, leg_id, &user.id, &leg)
        .await
        .map_err(internal_error("update journey leg"))?
    {
        journeys::UpdateUntrackedOutcome::Updated => Ok(StatusCode::NO_CONTENT),
        journeys::UpdateUntrackedOutcome::NotFound => Err((
            StatusCode::NOT_FOUND,
            "no journey leg with that id".to_string(),
        )),
        journeys::UpdateUntrackedOutcome::NotUntracked => Err((
            StatusCode::BAD_REQUEST,
            "Only a Tube, bus or walk leg can be edited this way. Pick another train for a train leg instead."
                .to_string(),
        )),
    }
}

/// `422` with the sentence from [`leg_validation::validate_train_leg`] when
/// `train_uid` doesn't call at `origin_crs` then `destination_crs` on
/// `service_date`, or doesn't let passengers on or off there. The web app's
/// journey routes answer in plain text, like every other refusal here; the
/// stable code (`leg_validation::LegCallError::code`) is what the delegated
/// itinerary route sends. A train with no published schedule passes (see
/// that module's doc). The CRS codes are trimmed and uppercased here.
async fn reject_uncallable_train_leg(
    app: &App,
    train_uid: &str,
    service_date: NaiveDate,
    origin_crs: Option<&str>,
    destination_crs: Option<&str>,
) -> Result<(), (StatusCode, String)> {
    let origin = origin_crs.map(|crs| crs.trim().to_ascii_uppercase());
    let destination = destination_crs.map(|crs| crs.trim().to_ascii_uppercase());
    match leg_validation::validate_train_leg(
        &app.database,
        train_uid,
        service_date,
        origin.as_deref(),
        destination.as_deref(),
    )
    .await
    .map_err(internal_error("check the train's calling points"))?
    {
        Some(rejection) => Err((StatusCode::UNPROCESSABLE_ENTITY, rejection.message)),
        None => Ok(()),
    }
}

/// The times to store for the calls a client named (`data::booked_call`), or
/// its refusal as plain text.
async fn check_booked_call(
    app: &App,
    train_uid: &str,
    service_date: NaiveDate,
    ends: (Option<&str>, Option<&str>),
    asked: BookedCall,
) -> Result<BookedCall, (StatusCode, String)> {
    booked_call::check(&app.database, train_uid, service_date, ends, asked)
        .await
        .map_err(internal_error("check the calls picked"))?
        .map_err(|refused| (StatusCode::UNPROCESSABLE_ENTITY, refused.message))
}

fn internal_error(operation: &'static str) -> impl Fn(anyhow::Error) -> (StatusCode, String) {
    move |err| {
        if let Some(unavailable) = crate::unavailable::response_for(&err) {
            return unavailable;
        }
        if let Some(exceeded) = crate::data::quota::response_for(&err) {
            return exceeded;
        }
        tracing::error!(error = ?err, operation, "journey request failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to {operation}"),
        )
    }
}

/// `GET /Journeys/mine`'s query. Not `deny_unknown_fields`: the route took
/// no parameters before `include` and ignored any it was sent, which a
/// client may rely on.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct MyJourneysParams {
    /// A comma-separated list: `followed` also lists the journeys the
    /// caller follows (DS-146), `shared` the journeys other members shared
    /// into the caller's groups (DS-178).
    #[serde(default)]
    include: Option<String>,
}

/// Parses `include` (`followed`, `shared`, or both comma-separated, in
/// any order). `None` for anything else.
fn parse_my_journeys_include(include: Option<&str>) -> Option<journeys::ListInclude> {
    let mut parsed = journeys::ListInclude::OWN;
    let Some(include) = include.filter(|value| !value.is_empty()) else {
        return Some(parsed);
    };
    for part in include.split(',') {
        match part.trim() {
            "followed" => parsed.followed = true,
            "shared" => parsed.shared = true,
            _ => return None,
        }
    }
    Some(parsed)
}

/// `GET /Journeys/mine`. Also a delegated route (`journeys:read`, spec
/// 2026-10-14 §5.8), with the same response; errors then follow the
/// delegated JSON contract.
///
/// `?include=followed` (DS-146) adds the journeys the caller follows, and
/// `?include=shared` (DS-178) the ones other members shared into the
/// caller's groups (`include=followed,shared` both): in ONE list with the
/// caller's own, in the same travel order and under the same cap, each
/// with `followedFrom` or `sharedVia`. Without it the list is the caller's
/// own journeys, as before. A delegated caller always gets its own
/// journeys only: following and reading a group-shared journey are
/// session features (`get_journey`).
pub(crate) async fn get_my_journeys(
    State(app): State<App>,
    user: DelegatedOrSessionUser<ReadScope>,
    Query(params): Query<MyJourneysParams>,
) -> Response {
    let Some(mut include) = parse_my_journeys_include(params.include.as_deref()) else {
        return RouteError::from((
            StatusCode::BAD_REQUEST,
            "include must be `followed`, `shared` or `followed,shared`".to_string(),
        ))
        .render(user.is_bearer(), "bad_request");
    };
    if user.is_bearer() {
        include = journeys::ListInclude::OWN;
    }
    match journeys::list_journeys_for_user(&app.database, &user.user_id, include).await {
        Ok(rows) => Json(rows).into_response(),
        Err(err) => RouteError::from(internal_error("list journeys")(err))
            .render(user.is_bearer(), "bad_request"),
    }
}

#[derive(Debug, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JourneyDetailResponse {
    // Deprecated (DS-534): use `public_id`.
    id: i64,
    // The opaque id journey routes accept in place of `id`.
    public_id: String,
    custom_name: Option<String>,
    created_at: DateTime<Utc>,
    legs: Vec<JourneyLegDetailResponse>,
    /// `'web'`, or the delegated client that saved it (spec 2026-10-14
    /// §5.8). Only for the journey's owner: absent from the public
    /// share-link route and from a group member's view, which have no use
    /// for how the owner saved it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    created_via: Option<String>,
    /// Whether the CALLER owns this journey, as opposed to reading it via a
    /// group it's been shared into (`journey_readable_by`). The frontend
    /// gates every owner-only action (share-to-group button, unmatched-leg
    /// candidate picker, matched-leg "Change train") on this flag -- the
    /// backend still refuses all three regardless for a non-owner, but
    /// showing them at all to a fellow group member who can only ever get a
    /// 404 is its own bug. See this plan's final-review findings (I1).
    is_owner: bool,
    /// Mid-journey changes (additive, 2026-10-23): `openBreak`,
    /// `revisionCount` and, for the owner, `suggestionsMuted`. See
    /// `journey_replan::DetailExtras`.
    #[serde(flatten)]
    replan: super::journey_replan::DetailExtras,
    /// Whether the journey has an open break (`openBreak` is not `null`),
    /// for a reader who is not given the break itself: the share-link view
    /// serves `openBreak: null` and `disrupted: true`. Additive
    /// (2026-11-17).
    disrupted: bool,
    /// The journey's currently-active unlisted share link, if any --
    /// `Some` only when `is_owner` is `true` (see `build_journey_detail_response`).
    /// A non-owner (a fellow group member, or a visitor who reached this
    /// journey via the share link itself) never sees a live, usable token
    /// this way -- design doc §4.
    share_link: Option<ShareLinkResponse>,
    /// The groups this journey is shared into, alphabetically: the owner's
    /// own view, so the share menu can show where it already is and offer
    /// to stop. Empty for everyone but the owner (a fellow group member
    /// must not learn which OTHER groups the owner shared it into), for a
    /// share-link visitor and for a delegated caller, and only ever lists
    /// groups the owner is a member of. Additive (2026-12-11).
    shared_with_groups: Vec<crate::data::groups::LineGroupRef>,
    /// Set when the caller follows this journey (DS-146): who shared it and
    /// how. Session callers only; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    followed_from: Option<journey_follows::FollowedFrom>,
    /// Whether the caller could follow this journey through a group it is
    /// shared into (DS-146), i.e. `POST /Journeys/{id}/follow` with no body
    /// would succeed. Session callers who don't own or already follow it;
    /// absent (false) otherwise. A share-link visitor follows with the
    /// link's token instead.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional = nullable)]
    can_follow: bool,
    /// The regular journey (`journey_templates.id`) this journey was made
    /// from: the page links to it and offers "Skip". Owner only; `null`
    /// for anyone else, when it wasn't made from one, or when that was
    /// deleted. Additive (2026-11-06).
    // Deprecated (DS-534): use `source_template_public_id`.
    source_template_id: Option<i64>,
    // That regular journey's opaque id (`r_...`); `null` with
    // `source_template_id`.
    source_template_public_id: Option<String>,
    /// The day's train the regular journeys plan sweep chose for this
    /// occurrence: the choice, up to four alternatives and where it stands.
    /// Owner only; `null` for anyone else and when it was never planned.
    /// Additive (2026-11-06).
    regular_plan: Option<crate::data::regular_plan::RegularPlanResponse>,
    /// Minutes to get to the station, for the leave-by. Owner only; `null`
    /// for anyone else or with none set. Additive (2026-11-06).
    station_buffer_minutes: Option<i16>,
    /// When to leave (see `JourneyListItem.leaveBy`). Owner only; still
    /// served after the first train has left (the page hides it).
    /// Additive (2026-11-06).
    leave_by: Option<crate::data::leave_by::LeaveBy>,
}

/// `PUT /Journeys/{id}/station-buffer`'s body: the minutes to get to the
/// station for this journey only, 0 to 120, or `null` for no leave-by.
#[derive(Debug, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(rename = "StationBufferRequest")]
pub(crate) struct StationBufferBody {
    minutes: Option<i16>,
}

/// `PUT /Journeys/{id}/station-buffer`'s response, and
/// `GET /JourneyTemplates/station-buffer`'s `minutes`.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StationBufferResponse {
    station_buffer_minutes: Option<i16>,
    leave_by: Option<crate::data::leave_by::LeaveBy>,
}

/// `PUT /Journeys/{id}/station-buffer` `{minutes | null}`: changes the
/// leave-by's buffer for this one journey (a regular journey's day, or any
/// journey). Owner only (404 otherwise); 400 outside 0 to 120. Answers with
/// the buffer and the leave-by it gives.
async fn put_station_buffer(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    Json(body): Json<StationBufferBody>,
) -> Result<Json<StationBufferResponse>, (StatusCode, String)> {
    crate::data::leave_by::validate_station_buffer(body.minutes)
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    if !crate::data::leave_by::set_journey_buffer(&app.database, journey_id, &user.id, body.minutes)
        .await
        .map_err(internal_error("set station buffer"))?
    {
        return Err((StatusCode::NOT_FOUND, "no journey with that id".to_string()));
    }
    let own = crate::data::leave_by::for_journeys(&app.database, &[journey_id], &user.id)
        .await
        .map_err(internal_error("read leave-by"))?
        .remove(&journey_id)
        .unwrap_or_default();
    Ok(Json(StationBufferResponse {
        station_buffer_minutes: own.station_buffer_minutes,
        leave_by: own.leave_by,
    }))
}

/// The unlisted share link `unlisted_links::UnlistedLink` mapped onto the
/// wire -- deliberately its own type rather than reusing `UnlistedLink`
/// directly, so this route's response shape doesn't change if that
/// module's internal shape ever does.
#[derive(Debug, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShareLinkResponse {
    /// `Some` ONLY in the response to the `POST .../share-link` that just
    /// minted it. Tokens are stored hashed (2026-09-26 review, L14,
    /// `unlisted_links::hash_link_token`), so `GET /Journeys/{id}` can say
    /// that an active link exists and when it expires, but can never show
    /// its URL again -- the owner regenerates to get a fresh copyable one.
    token: Option<String>,
    expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JourneyLegDetailResponse {
    // Deprecated (DS-534): use `public_id`.
    id: i64,
    // The leg's opaque id, which every leg route accepts
    // (`data::public_id`).
    public_id: String,
    origin_crs: Option<String>,
    /// `None` whenever `origin_crs` is `None`, or there is no `stations`
    /// reference row for the code (a real, if rare, gap) -- see
    /// `data::journeys::JourneyLegWithNamesRow`'s own doc comment.
    origin_name: Option<String>,
    destination_crs: Option<String>,
    /// See `origin_name`'s doc comment -- same mechanism, joined on
    /// `destination_crs`.
    destination_name: Option<String>,
    service_date: NaiveDate,
    depart_after: Option<NaiveTime>,
    depart_before: Option<NaiveTime>,
    arrive_after: Option<NaiveTime>,
    arrive_before: Option<NaiveTime>,
    #[ts(as = "crate::ts_values::MatchMode")]
    #[schemars(with = "crate::ts_values::MatchMode")]
    match_mode: String,
    /// Whether this leg was ever created via a window search -- `true` for
    /// a `window`-mode leg (even one with all four `depart_*`/`arrive_*`
    /// bounds left unset, a deliberate "any train, any time" search) or a
    /// template-materialized leg (always a search); `false` for a
    /// `pin`/`knownTrain`-mode leg, which never had a window to search.
    /// Backs `JourneyLegCard.tsx`'s `hasWindow`/"Change train" gate --
    /// 19-pass security/bug review, journeys area, Medium finding 1. See
    /// `data::journeys::JourneyLegRow::window_searched`'s own doc comment
    /// for the full "why a fourth NULL-checkable field isn't enough"
    /// reasoning.
    window_searched: bool,
    /// `Some` once a train is bound -- the EXACT same shape
    /// `GET /Train/{trackingId}` returns
    /// (`train_tracking::TRACKED_TRAIN_STATE_SELECT`, `attach_journey_stops`,
    /// `blend_darwin_eta`, all reused unchanged; design doc §4). `None`
    /// for an unmatched (`train_subscription_id IS NULL`) leg.
    tracked_train_state: Option<train_tracking::TrackedTrainState>,
    /// Where a matched train leg's `trackedTrainState` detail comes from
    /// (additive, 2026-11-21): `live` while the train's data is held;
    /// `snapshot` once it is pruned but the leg kept its own copy (booked
    /// stops, platform and the recorded outcome, no live movements); and
    /// `unavailable` when it is pruned and no copy was kept. `null` on a leg
    /// with no matched train yet and on an untracked leg.
    train_detail: Option<crate::data::leg_snapshot::TrainDetail>,
    /// When the leg's copy was last written; set only when `trainDetail` is
    /// `snapshot`. Additive, 2026-11-21.
    snapshot_at: Option<DateTime<Utc>>,
    /// Whether the passenger has got to this leg's own destination
    /// (additive, 2026-12-16), by `data::leg_arrival`: the train reported
    /// an arrival there after the leg's boarding (a departure from there,
    /// for a leg that is not a loop and does not end at its train's
    /// origin), or the leg's outcome is recorded and can be trusted: with
    /// such a report, or the train completed, or its data settled (pruned
    /// and past, or over a day old); a recorded cancellation only with
    /// such a report. A recorded `completed` train with no delay counts,
    /// the train is over. It holds after the `trains` row is pruned. It
    /// does not wait for the whole train to finish, and a train cancelled
    /// or still running beyond the destination does not undo it. `false`
    /// for an untracked leg, one with no destination, and one with no
    /// matched train and no trusted recorded outcome.
    arrived_at_destination: bool,
    /// When the train reported its arrival at the leg's destination, when
    /// known; `null` before it, and for a leg recorded without one.
    arrived_at: Option<DateTime<Utc>>,
    /// Which of the train's calls the leg boards and ends at (additive,
    /// 2026-12-24), when the train calls twice at either station: the calls
    /// picked, else the ones `data::leg_visit` chooses. `arrivedAt` and
    /// `connection` are about these. `null` when the stations already say
    /// which calls, and with no train or no calls of it held.
    calls: Option<crate::data::leg_visit::LegCalls>,
    /// `null` when the leg has no matched train yet, or no known
    /// origin/destination to check against (nothing to report -- not
    /// "checked and clean"). See `station_skip.rs` and this plan's §5.2.
    leg_skip: Option<LegSkipResponse>,
    /// Which of the leg's two stops only an early, unconfirmed report says
    /// the train will not call at. Show it on the leg; it opens no break and
    /// sends nothing. Left out when neither, once confirmed (`legSkip` or a
    /// break then says so), and while the setting is off (the default).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    unconfirmed_skip: Option<LegSkipResponse>,
    /// `train` or `untracked` (spec 2026-10-20 §2.4). Read this before
    /// treating `trackedTrainState: null` as "needs a train": an untracked
    /// leg never has one. For an untracked leg, `originName`/
    /// `destinationName` are its place names and the fields below are set;
    /// for a train leg they are `null`.
    #[ts(as = "crate::ts_values::JourneyLegKind")]
    #[schemars(with = "crate::ts_values::JourneyLegKind")]
    kind: String,
    #[ts(as = "Option<crate::ts_values::TransitMode>")]
    #[schemars(with = "Option<crate::ts_values::TransitMode>")]
    transit_mode: Option<String>,
    line_name: Option<String>,
    planned_departure: Option<DateTime<Utc>>,
    planned_arrival: Option<DateTime<Utc>>,
    /// The untracked leg's clock-only state at read time.
    untracked_status: Option<journeys::UntrackedStatus>,
    /// The `TfL` stop ids of an untracked leg's places, when they were
    /// picked from `GET /tfl/stops` (additive, 2026-10-20); `null` for free
    /// text and on a train leg.
    origin_stop_id: Option<String>,
    destination_stop_id: Option<String>,
    /// A window leg's search filters (DS-215, additive 2026-10-31): the
    /// Between stations filters its candidates apply,
    /// `journeys::LegSearchFilters`'s camelCase keys, unset ones absent;
    /// `null` when it has none.
    search_filters: Option<journeys::LegSearchFilters>,
    /// The change onto this leg from the one before, judged server-side on
    /// live times with the station's minimum change time (spec 2026-10-22
    /// §5.1, `data::journey_feasibility`). `null` on the first leg; absent
    /// altogether when it couldn't be worked out (the frontend then falls
    /// back to its own gap check). Additive, 2026-10-22.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    #[expect(
        clippy::option_option,
        reason = "absent (not worked out) and null (the first leg) differ on the wire"
    )]
    connection: Option<Option<journey_feasibility::LegConnection>>,
    /// The legs of the plan before the latest change that this leg
    /// replaced (additive, 2026-10-23); empty for a leg the latest change
    /// kept or for a journey never changed.
    // Deprecated (DS-534): use `replaces_leg_public_ids`.
    replaces_leg_ids: Vec<i64>,
    // `replaces_leg_ids`' opaque ids, in the same order. A replaced leg no
    // longer exists, so its entry is usually empty.
    replaces_leg_public_ids: Vec<String>,
    /// A timetabled untracked leg's network ride, as saved (DS-237,
    /// additive): its network (`tfl`), its line's local id (`victoria`)
    /// and its headsign; `null` on every other leg.
    transit_network: Option<String>,
    transit_line_id: Option<String>,
    headsign: Option<String>,
    /// What the network's active timetable says about that ride now
    /// (`data::timetabled_legs::LegTimetable`): scheduled times only,
    /// never live. Absent on other legs, and when it couldn't be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    timetable: Option<crate::data::timetabled_legs::LegTimetable>,
    /// The leg's ticket details (`data::leg_tickets`, additive 2026-11-06):
    /// the owner's train legs only; `null` with none saved, on any other
    /// leg and for anyone else.
    ticket: Option<crate::data::leg_tickets::LegTicket>,
    /// The leg's Delay Repay estimate (additive 2026-11-06), with or
    /// without a ticket: the owner's tracked GB train legs only; `null` on
    /// any other leg and for anyone else.
    delay_repay: Option<super::journey_tickets::LegDelayRepay>,
}

#[derive(Debug, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegSkipResponse {
    origin_skipped: bool,
    destination_skipped: bool,
}

/// `GET /Journeys/{journeyId}` -- design doc §4. No new backend read-model
/// query beyond joining straight into the existing
/// `TRACKED_TRAIN_STATE_SELECT` per matched leg, exactly as the design doc
/// itself specifies: "the wire payload for a matched leg is exactly
/// today's `TrackedTrainState` shape, unchanged."
///
/// `GET /Journeys/{journeyId}` -- the ONE read route in this file gated on
/// `journeys::journey_readable_by` (owner OR group-shared-with) rather
/// than the ownership-only check folded directly into every write route's
/// own query (e.g. `journeys::get_owned_leg`/
/// `journeys::set_leg_train_subscription`'s `WHERE ... AND user_id = $N`).
/// See
/// docs/superpowers/specs/2026-09-22-journey-tracking-design.md §6's final
/// paragraph and
/// docs/superpowers/plans/2026-09-22-journey-tracking-phase4-group-sharing-plan.md's
/// Task 4: this is the one place in the whole /Journeys/* surface where a
/// caller who does not own the resource can still read it, and it must
/// stay that way -- deliberately -- while every other handler in this
/// file keeps the ownership-only gate.
///
/// **Delegated callers** (`journeys:read`, spec 2026-10-14 §5.8) read only
/// journeys they own: group sharing is Phase 3's `journeys:read_shared`,
/// so `journey_readable_by` is not used for them, and a journey shared
/// with them answers 404 like any other. `shareLink` is always `null` for
/// them: a live share link is a credential.
pub(crate) async fn get_journey(
    State(app): State<App>,
    user: DelegatedOrSessionUser<ReadScope>,
    JourneyId(journey_id): JourneyId,
) -> Response {
    let delegated = user.is_bearer();
    match get_journey_inner(&app, &user, journey_id).await {
        Ok(response) => Json(response).into_response(),
        Err(err) => RouteError::from(err).render(delegated, "bad_request"),
    }
}

async fn get_journey_inner(
    app: &App,
    user: &DelegatedOrSessionUser<ReadScope>,
    journey_id: i64,
) -> Result<JourneyDetailResponse, (StatusCode, String)> {
    let not_found = || (StatusCode::NOT_FOUND, "no journey with that id".to_string());
    if !user.is_bearer() {
        let readable = journeys::journey_readable_by(&app.database, journey_id, &user.user_id)
            .await
            .map_err(internal_error("check journey readability"))?;
        if !readable {
            return Err(not_found());
        }
    }

    let summary = journeys::get_journey_summary(&app.database, journey_id)
        .await
        .map_err(internal_error("read journey"))?
        .ok_or_else(not_found)?;
    let is_owner = summary.user_id == user.user_id;
    if user.is_bearer() && !is_owner {
        return Err(not_found());
    }

    let mut response = build_journey_detail_response(app, journey_id, is_owner).await?;
    if user.is_bearer() {
        response.share_link = None;
        response.shared_with_groups.clear();
        // The owner's own change time setting is theirs to read with their
        // session (DS-757), as `GET /preferences` withholds it from a
        // delegated caller; the judged states and times still use it.
        for connection in response
            .legs
            .iter_mut()
            .filter_map(|leg| leg.connection.as_mut()?.as_mut())
        {
            connection.extra_minutes = None;
        }
    } else if !is_owner {
        response.followed_from =
            journey_follows::follow_of(&app.database, &user.user_id, journey_id)
                .await
                .map_err(internal_error("read journey follow"))?;
        let through_group =
            journey_follows::can_follow_through_group(&app.database, &user.user_id, journey_id)
                .await
                .map_err(internal_error("read journey follow"))?;
        response.can_follow = response.followed_from.is_none() && through_group;
        // A follow through a share link conveys what the link shows, which
        // is the trimmed view; a reader who is also in a group the journey
        // is shared into keeps the group view.
        if !through_group {
            trim_for_share_link(&mut response);
        }
    }
    Ok(response)
}

/// `POST /Journeys/{journeyId}/share-link` -- owner-only (folds `AND
/// journeys.user_id = $caller` into its own lookup, the same
/// ownership-only convention every OTHER write route in this file uses --
/// `get_journey` above is the one deliberate exception, not the rule; this
/// route does NOT call `journey_readable_by`). `404` (not `403`) for a
/// non-owner, matching every other write route's own 404-never-403
/// posture. Used for both the first "Share" click and a later
/// "Regenerate" -- `unlisted_links::rotate_link` already has this dual
/// role built in. Every link now expires after [`JOURNEY_SHARE_LINK_TTL`]
/// (2026-09-26 review, L17 -- this used to pass `None`, per design doc §5's
/// original "no forced expiry" choice; see that constant's doc for why it
/// changed). A regenerate starts a fresh window; see
/// `extend_journey_share_link` for pushing out the CURRENT link's expiry.
async fn create_journey_share_link(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
) -> Result<Json<ShareLinkResponse>, (StatusCode, String)> {
    require_journey_ownership(&app, journey_id, &user.id).await?;

    let link = unlisted_links::rotate_link(
        &app.database,
        JOURNEY_RESOURCE_TYPE,
        &journey_id.to_string(),
        &user.id,
        Some(JOURNEY_SHARE_LINK_TTL),
    )
    .await
    .map_err(internal_error("create journey share link"))?;
    // A regenerate revokes the old link, and the follows through it end
    // with it (DS-146): their followers can no longer open the journey.
    journey_follows::drop_dead_link_follows(&app.database, journey_id)
        .await
        .map_err(internal_error("end follows through the old share link"))?;

    crate::usage_events::FeatureEvent::ShareLinkCreated.record();
    Ok(Json(ShareLinkResponse {
        token: Some(link.token),
        expires_at: link.expires_at,
    }))
}

/// `POST /Journeys/{journeyId}/share-link/extend` -- owner-only, same
/// ownership check as `create_journey_share_link`. Resets the ACTIVE link's
/// expiry to [`JOURNEY_SHARE_LINK_TTL`] from now WITHOUT changing its
/// token (2026-09-26 review, L17): the way to keep a link that's still in
/// active use alive, since regenerating would break every copy recipients
/// already hold (and tokens are hashed at rest, so the owner can't even
/// re-copy the old URL). An already-expired or revoked link can't be
/// revived this way -- `404`, the owner regenerates instead. No request
/// body.
async fn extend_journey_share_link(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
) -> Result<Json<ShareLinkResponse>, (StatusCode, String)> {
    require_journey_ownership(&app, journey_id, &user.id).await?;

    let expires_at = unlisted_links::extend_journey_link(
        &app.database,
        journey_id,
        &user.id,
        JOURNEY_SHARE_LINK_TTL,
    )
    .await
    .map_err(internal_error("extend journey share link"))?
    .ok_or((
        StatusCode::NOT_FOUND,
        "this journey has no active share link to extend".to_string(),
    ))?;

    Ok(Json(ShareLinkResponse {
        token: None,
        expires_at: Some(expires_at),
    }))
}

/// `DELETE /Journeys/{journeyId}/share-link` -- same ownership check as
/// `create_journey_share_link`, then `unlisted_links::revoke_link`. `204`
/// either way (idempotent, matching `revoke_invite_link`'s own route-level
/// posture) -- whether a row was actually revoked is not reported to the
/// caller.
async fn revoke_journey_share_link(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
) -> Result<StatusCode, (StatusCode, String)> {
    require_journey_ownership(&app, journey_id, &user.id).await?;

    unlisted_links::revoke_journey_link(&app.database, journey_id, &user.id)
        .await
        .map_err(internal_error("revoke journey share link"))?;
    // The follows through the revoked link end with it (DS-146).
    journey_follows::drop_dead_link_follows(&app.database, journey_id)
        .await
        .map_err(internal_error("end follows through the revoked share link"))?;

    Ok(StatusCode::NO_CONTENT)
}

/// `POST /Journeys/{journeyId}/follow`'s optional body (DS-146). Neither
/// field: follow through any group the journey is shared into that the
/// caller is in.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FollowRequest {
    /// Follow through this group's share.
    #[serde(default)]
    group_id: Option<String>,
    /// Follow through the journey's share link: its token, in the body so
    /// it stays out of access logs.
    #[serde(default)]
    share_token: Option<String>,
}

/// `POST /Journeys/{journeyId}/follow` (DS-146), cookie-only: the caller
/// follows a journey shared with them, through a group they are in or the
/// journey's live share link, so it lists among their own (`GET
/// /Journeys/mine?include=followed`), read-only. Idempotent. `200` with
/// `followedFrom`; `404` when there is no such journey or the share named
/// doesn't let the caller in (indistinguishable, as every journey read);
/// `409` for the caller's own journey; `400` for a body naming both a group
/// and a link.
async fn follow_journey(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    body: axum::body::Bytes,
) -> Result<Json<journey_follows::FollowedFrom>, (StatusCode, String)> {
    let request: FollowRequest = if body.iter().all(u8::is_ascii_whitespace) {
        FollowRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|err| (StatusCode::BAD_REQUEST, format!("invalid body: {err}")))?
    };
    let through = match (&request.group_id, &request.share_token) {
        (Some(_), Some(_)) => {
            return Err((
                StatusCode::BAD_REQUEST,
                "name a group or a share link, not both".to_string(),
            ));
        }
        (None, Some(token)) => journey_follows::FollowThrough::Link(token),
        (group_id, None) => journey_follows::FollowThrough::Group(group_id.as_deref()),
    };
    let not_found = || (StatusCode::NOT_FOUND, "no journey with that id".to_string());
    match journey_follows::follow_journey(&app.database, &user.id, journey_id, through)
        .await
        .map_err(internal_error("follow journey"))?
    {
        journey_follows::FollowOutcome::Followed
        | journey_follows::FollowOutcome::AlreadyFollowing => {}
        journey_follows::FollowOutcome::OwnJourney => {
            return Err((StatusCode::CONFLICT, "this is your own journey".to_string()));
        }
        journey_follows::FollowOutcome::NotFound => return Err(not_found()),
    }
    // The follow just made or kept; `None` only if its share lapsed in
    // between, which reads as not found like any other lapsed share.
    journey_follows::follow_of(&app.database, &user.id, journey_id)
        .await
        .map_err(internal_error("read journey follow"))?
        .map(Json)
        .ok_or_else(not_found)
}

/// `DELETE /Journeys/{journeyId}/follow` (DS-146), cookie-only: stops
/// following. `204` either way (idempotent, like revoking a share link).
async fn unfollow_journey(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
) -> Result<StatusCode, (StatusCode, String)> {
    journey_follows::unfollow_journey(&app.database, &user.id, journey_id)
        .await
        .map_err(internal_error("unfollow journey"))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Direct, ownership-scoped existence check -- the same folded-in-`WHERE`
/// convention every write route in this file other than `get_journey`
/// uses, deliberately NOT `journey_readable_by` (which also admits a
/// group-shared reader -- read-only authorization only, never a write
/// gate, per that function's own doc comment).
async fn require_journey_ownership(
    app: &App,
    journey_id: i64,
    user_id: &str,
) -> Result<(), (StatusCode, String)> {
    let owned: (bool,) =
        sqlx::query_as("SELECT EXISTS(SELECT 1 FROM journeys WHERE id = $1 AND user_id = $2)")
            .bind(journey_id)
            .bind(user_id)
            .fetch_one(&app.database)
            .await
            .map_err(|err| internal_error("check journey ownership")(err.into()))?;
    if !owned.0 {
        return Err((StatusCode::NOT_FOUND, "no journey with that id".to_string()));
    }
    Ok(())
}

/// `GET /Journeys/shared/{token}` -- genuinely public: NO
/// `AuthenticatedUser` extractor at all, same posture as
/// `routes::groups::get_join_preview`. Resolves the token via
/// `unlisted_links::resolve_link`, confirms `resource_type == "journey"`,
/// parses `resource_id` as an `i64`, then returns the exact same
/// `JourneyDetailResponse` shape `get_journey` returns -- with `is_owner`
/// hardcoded `false`, never derived from the token or any caller identity
/// (this route has no caller identity to derive it from in the first
/// place). An invalid, expired, revoked, or wrong-resource-type token gets
/// a terse `404`, matching this codebase's existing
/// don't-distinguish-not-found-from-not-allowed posture.
async fn get_journey_by_share_token(
    State(app): State<App>,
    Path(token): Path<String>,
) -> Result<Json<JourneyDetailResponse>, (StatusCode, String)> {
    let result = journey_by_share_token(&app, &token).await;
    // Usage analytics, phase 1 (DS-190): opened or not, never which.
    match &result {
        Ok(_) => crate::usage_events::FeatureEvent::ShareLinkViewed.record(),
        Err((StatusCode::NOT_FOUND, _)) => {
            crate::usage_events::FeatureEvent::ShareLinkNotFound.record();
        }
        Err(_) => {}
    }
    result
}

/// [`get_journey_by_share_token`]'s work.
async fn journey_by_share_token(
    app: &App,
    token: &str,
) -> Result<Json<JourneyDetailResponse>, (StatusCode, String)> {
    let resolved = unlisted_links::resolve_link(&app.database, token)
        .await
        .map_err(internal_error("resolve journey share link"))?
        .ok_or((
            StatusCode::NOT_FOUND,
            "no journey with that link".to_string(),
        ))?;
    if resolved.resource_type != JOURNEY_RESOURCE_TYPE {
        return Err((
            StatusCode::NOT_FOUND,
            "no journey with that link".to_string(),
        ));
    }
    let journey_id: i64 = resolved.resource_id.parse().map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            "no journey with that link".to_string(),
        )
    })?;

    let mut detail = build_journey_detail_response(app, journey_id, false).await?;
    trim_for_share_link(&mut detail);
    drop_numeric_ids(&mut detail);
    Ok(Json(detail))
}

/// What a share-link visitor never gets, on top of everything
/// `build_journey_detail_response` already withholds from a non-owner: the
/// owner's own metadata. A link is a bearer token that gets pasted into
/// chats and read by people the owner never picked one by one, so the
/// public view carries the journey itself (trains, times, stops, status)
/// and not how the owner set it up:
///
/// - each train's `customName`, a label the owner typed;
/// - each leg's `searchFilters`, the owner's saved picks (operator, where
///   the train starts, terminates or calls);
/// - the open break's detail (`cause`, `fault`, the suggestions' summary):
///   `openBreak` is `null` and `disrupted` says only that the journey has
///   one.
///
/// A fellow group member reads through `get_journey`, not this, and keeps
/// all three, as does the owner. A signed-in reader who follows the
/// journey only through the link gets the same trim from `get_journey`.
fn trim_for_share_link(detail: &mut JourneyDetailResponse) {
    for leg in &mut detail.legs {
        leg.search_filters = None;
        if let Some(state) = &mut leg.tracked_train_state {
            state.custom_name = None;
        }
    }
    detail.disrupted = detail.replan.open_break.take().is_some();
}

/// What the anonymous share-link view carries instead of numeric ids (stage
/// 2a of DS-534's opaque ids). The schema is unchanged, so each numeric id
/// field is still there and is served as `0` (a train's `publicId` as `""`),
/// meaning "not available: use `publicId`". The journey's and each leg's
/// `publicId` stay (the signed-in follow and the page's keys need them, and
/// they open nothing without access). A visitor with no account so learns
/// nothing about how many journeys, legs or tracked trains exist:
///
/// - the journey's `id` and each leg's `id` are `0`;
/// - each train's `id` is `0` and its `publicId` is `""`, and its optional
///   `journeyIds`, `journeyPublicIds`, `singleLegJourneyIds` and
///   `singleLegJourneyPublicIds` are absent;
/// - `sourceTemplateId` and `sourceTemplatePublicId` are `null` and each
///   leg's `replacesLegIds` and `replacesLegPublicIds` are empty.
///
/// Only the anonymous route calls this: a signed-in reader who follows the
/// journey through the link keeps the numeric ids until they stop being
/// served (stage 2b), like every other authenticated view.
fn drop_numeric_ids(detail: &mut JourneyDetailResponse) {
    detail.id = 0;
    detail.source_template_id = None;
    detail.source_template_public_id = None;
    // The link view has no open break (`trim_for_share_link` took it); were
    // one served, it would carry no numeric id either.
    if let Some(open) = &mut detail.replan.open_break {
        open.id = 0;
    }
    for leg in &mut detail.legs {
        leg.id = 0;
        leg.replaces_leg_ids.clear();
        leg.replaces_leg_public_ids.clear();
        if let Some(state) = &mut leg.tracked_train_state {
            state.id = 0;
            state.public_id = String::new();
            state.journey_ids = None;
            state.journey_public_ids = None;
            state.single_leg_journey_ids = None;
            state.single_leg_journey_public_ids = None;
        }
    }
}

/// Each of the owner's train legs' ticket details and Delay Repay estimate
/// (`routes::journey_tickets`). Best effort: a failed read leaves them
/// `null`, never fails the journey.
async fn attach_tickets_and_delay_repay(
    app: &App,
    user_id: &str,
    legs: &mut [JourneyLegDetailResponse],
) {
    let subscription_ids: Vec<i64> = legs
        .iter()
        .filter_map(|leg| leg.tracked_train_state.as_ref().map(|state| state.id))
        .collect();
    let tickets =
        crate::data::leg_tickets::for_subscriptions(&app.database, user_id, &subscription_ids)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(error = ?err, "could not read leg ticket details");
                std::collections::HashMap::new()
            });
    for leg in legs.iter_mut() {
        if let Some(state) = &leg.tracked_train_state {
            leg.ticket = tickets.get(&state.id).cloned();
        }
    }
    // Each leg's recorded outcome (`leg_outcomes`), for a train whose live
    // data is gone.
    let leg_ids: Vec<i64> = legs.iter().map(|leg| leg.id).collect();
    let recorded: std::collections::HashMap<i64, (Option<i32>, Option<bool>)> =
        sqlx::query_as::<_, (i64, Option<i32>, Option<bool>)>(
            "SELECT id, final_arrival_delay_minutes, final_train_cancelled FROM journey_legs \
             WHERE id = ANY($1) AND final_recorded_at IS NOT NULL",
        )
        .bind(&leg_ids)
        .fetch_all(&app.database)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = ?err, "could not read leg outcomes for Delay Repay");
            Vec::new()
        })
        .into_iter()
        .map(|(id, delay, cancelled)| (id, (delay, cancelled)))
        .collect();
    let inputs: Vec<(usize, super::journey_tickets::LegDelayRepayInput<'_>)> = legs
        .iter()
        .enumerate()
        .filter(|(_, leg)| leg.kind == journeys::LEG_KIND_TRAIN)
        .filter_map(|(index, leg)| {
            let state = leg.tracked_train_state.as_ref()?;
            Some((
                index,
                super::journey_tickets::LegDelayRepayInput {
                    leg_id: leg.id,
                    state,
                    destination: (
                        leg.destination_crs.as_deref(),
                        leg.destination_name.as_deref(),
                    ),
                    origin_crs: leg.origin_crs.as_deref(),
                    ticket: leg.ticket.as_ref(),
                    recorded: recorded.get(&leg.id).copied(),
                },
            ))
        })
        .collect();
    let (indexes, inputs): (Vec<usize>, Vec<_>) = inputs.into_iter().unzip();
    let estimates = super::journey_tickets::leg_delay_repays(app, &inputs).await;
    drop(inputs);
    for (index, estimate) in indexes.into_iter().zip(estimates) {
        legs[index].delay_repay = estimate;
    }
}

/// The body of `GET /Journeys/{journeyId}` and `GET /Journeys/shared/{token}`
/// alike, extracted so both handlers -- one authenticated and
/// ownership/readability-checked, one genuinely public -- share one
/// implementation once the caller has already been let in (or, for the
/// share-token route, is never checked against caller identity at all).
/// `is_owner` is the caller's decision, not this function's: `get_journey`
/// passes whatever it computed from `journey_readable_by`/`get_journey_summary`;
/// `get_journey_by_share_token` always passes `false`.
#[expect(
    clippy::similar_names,
    clippy::too_many_lines,
    reason = "the similar names are distinct domain terms; long but linear; splitting it would scatter its shared state across helpers"
)]
async fn build_journey_detail_response(
    app: &App,
    journey_id: i64,
    is_owner: bool,
) -> Result<JourneyDetailResponse, (StatusCode, String)> {
    let summary = journeys::get_journey_summary(&app.database, journey_id)
        .await
        .map_err(internal_error("read journey"))?
        .ok_or((StatusCode::NOT_FOUND, "no journey with that id".to_string()))?;

    // Before the legs and their live state (`journey_replan::PageRead`).
    let open_break = crate::data::journey_breaks::open_break(&app.database, journey_id).await;
    let leg_rows = journeys::list_legs_for_journey(&app.database, journey_id)
        .await
        .map_err(internal_error("list journey legs"))?;
    let leg_ids: Vec<i64> = leg_rows.iter().map(|leg| leg.id).collect();
    let leg_public_ids = crate::data::public_id::public_ids::<crate::data::public_id::Leg, _>(
        &app.database,
        &leg_ids,
    )
    .await
    .map_err(internal_error("read leg public ids"))?;

    // Everything a leg needs from the database beyond its own row is read
    // in batches for the whole journey up front: every tracked state in one
    // query, every leg train's true origin in one, and every departure board
    // the ETA blend and skip check read in one, and every leg's stop list
    // in one batched build (`attach_journey_stops_batch`). This used to be
    // ~8-10 sequential queries per leg, up to 20 legs, on a route a share
    // link exposes without a session (DB review part 2, DB2-14).
    let tracking_ids: Vec<i64> = leg_rows
        .iter()
        .filter_map(|leg| leg.train_subscription_id)
        .collect();
    let states = train_tracking::get_by_tracking_ids(&app.database, &tracking_ids)
        .await
        .map_err(internal_error("read tracked train state"))?;

    let trains_ids: Vec<i64> = states
        .values()
        .filter_map(|state| state.trains_id)
        .collect();
    // Best effort, like the per-leg reads it replaces: a failure here only
    // loses the symmetric origin-skip check.
    let train_origins: std::collections::HashMap<i64, String> = if trains_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        sqlx::query_as::<_, (i64, String)>(
            "SELECT id, origin_crs FROM trains WHERE id = ANY($1) AND origin_crs IS NOT NULL",
        )
        .bind(&trains_ids)
        .fetch_all(&app.database)
        .await.map_or_else(|err| {
            tracing::warn!(error = ?err, journey_id, "could not read leg train origins; skipping the origin-skip check");
            std::collections::HashMap::new()
        }, |rows| rows.into_iter().collect())
    };

    let mut board_crs: Vec<String> = Vec::new();
    for leg in &leg_rows {
        let Some(state) = leg.train_subscription_id.and_then(|id| states.get(&id)) else {
            continue;
        };
        board_crs.extend(crate::routes::train::darwin_blend_origin_crs(state).map(str::to_string));
        if leg.origin_crs.is_some() && leg.destination_crs.is_some() {
            board_crs.extend(leg.origin_crs.clone());
            board_crs.extend(
                state
                    .trains_id
                    .and_then(|id| train_origins.get(&id))
                    .cloned(),
            );
        }
    }
    board_crs.sort();
    board_crs.dedup();
    // Best effort, as `blend_darwin_eta`/`leg_skip_status` always were: no
    // boards just means no ETA overlay and no skip flags.
    let boards =
        crate::data::queries::latest_station_samples_for_crs_batch(&app.database, &board_crs)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(error = ?err, journey_id, "could not read departure boards for journey legs; no ETA overlay or skip flags");
                std::collections::HashMap::default()
            });

    // Each leg's delay at its OWN destination and whether it has arrived
    // (`data::leg_arrival`), not at the subscription's pin. Best effort: on
    // a failed read the legs keep the pin-based delay and report no arrival.
    let leg_arrivals = crate::data::leg_arrival::for_legs(&app.database, &leg_rows, &states)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = ?err, journey_id, "could not read leg arrivals; serving the pin-based delay");
            vec![crate::data::leg_arrival::LegArrival::default(); leg_rows.len()]
        });

    // Every leg's ETA overlay, then every leg's stop list in one batched
    // build. Cloned, not removed: two legs could in principle name one
    // subscription, and each must still render it.
    let (stop_leg_indexes, blended): (Vec<usize>, Vec<_>) = leg_rows
        .iter()
        .enumerate()
        .filter_map(|(index, leg)| {
            let mut state = leg
                .train_subscription_id
                .and_then(|id| states.get(&id).cloned())?;
            let arrival = leg_arrivals[index];
            if arrival.retargeted {
                crate::data::stop_delay::PublicDelayFields::set_public_delay(
                    &mut state,
                    arrival.delay,
                );
            }
            let origin_board = crate::routes::train::darwin_blend_origin_crs(&state)
                .and_then(|crs| boards.get(&crate::data::queries::normalize_code(crs)));
            Some((
                index,
                crate::routes::train::apply_darwin_eta(state, origin_board),
            ))
        })
        .unzip();
    let mut leg_states: Vec<Option<train_tracking::TrackedTrainState>> =
        (0..leg_rows.len()).map(|_| None).collect();
    let mut stop_states = crate::routes::train::attach_journey_stops_batch(app, blended).await;
    // A matched leg whose `trains` row was pruned is rendered from the
    // leg's own copy (`data::leg_snapshot`), or marked unavailable.
    let train_details =
        attach_leg_snapshots(app, &leg_rows, &stop_leg_indexes, &mut stop_states).await;
    // Operator + TRUST reason overlays (train_operator / train_reasons),
    // batched for every leg and applied after the batched stop build so
    // per-stop live status sees the stops.
    crate::data::train_operator::attach_to_tracked_states(&app.database, &mut stop_states).await;
    crate::data::schedule_services::attach(&app.database, &mut stop_states).await;
    crate::data::train_reasons::attach_to_tracked_states(&app.database, &mut stop_states).await;
    // Planned / awaiting / not in the timetable (spec 2026-10-20 §4.3),
    // after the stop build: a built stop list is timetable evidence.
    // `london_now`: the wall clock, which a db test can pin.
    let now = crate::routes::london_now().with_timezone(&Utc);
    crate::data::tracking_phase::attach(&app.database, &mut stop_states, now).await;
    for (index, state) in stop_leg_indexes.into_iter().zip(stop_states) {
        leg_states[index] = Some(state);
    }

    // Each timetabled untracked leg as the network's timetable has it now
    // (DS-237); `None` for every other leg, and on a failed read.
    let timetable_keys: Vec<_> = leg_rows
        .iter()
        .map(journeys::JourneyLegWithNamesRow::timetable_key)
        .collect();
    let timetables =
        crate::data::timetabled_legs::resolve_all(&app.database, &timetable_keys).await;

    // Absent on every leg when it couldn't be worked out.
    // The owner's own extra change minutes (DS-757) apply on the owner's
    // read only: anyone else, a group member or a share link, must not be
    // able to work the setting out from `minimumChangeMinutes`.
    let extra = if is_owner {
        crate::data::preferences::change_extra_minutes(&app.database, &summary.user_id)
            .await
            .map_err(internal_error("read change time setting"))?
    } else {
        0
    };
    let mut timings = journey_feasibility::journey_timings(
        &app.database,
        &leg_inputs(&leg_rows, &leg_states, &timetables, &leg_arrivals),
        now,
        extra,
    )
    .await;
    // The hysteresis rule (DS-638), before `connection` is served and the
    // break logic reads it, as the sweep applies it.
    if let Some(timings) = timings.as_mut() {
        let leg_ids: Vec<i64> = leg_rows.iter().map(|leg| leg.id).collect();
        crate::data::journey_breaks::apply_hysteresis(&app.database, journey_id, &leg_ids, timings)
            .await;
    }
    let connections: Vec<Option<Option<journey_feasibility::LegConnection>>> = match &timings {
        Some(timings) => timings.connections.iter().cloned().map(Some).collect(),
        None => leg_rows.iter().map(|_| None).collect(),
    };

    // The owner's per-train push switch (`PATCH /Train/{trackingId}`), on
    // the owner's read only, as `GET /Train/{trackingId}` serves it.
    let notifications_enabled: std::collections::HashMap<i64, bool> = if is_owner {
        let subscription_ids: Vec<i64> = leg_rows
            .iter()
            .filter_map(|leg| leg.train_subscription_id)
            .collect();
        sqlx::query_as::<_, (i64, bool)>(
            "SELECT id, notifications_enabled FROM train_subscriptions WHERE id = ANY($1)",
        )
        .bind(&subscription_ids)
        .fetch_all(&app.database)
        .await
        .map_err(|err| internal_error("read train push switches")(err.into()))?
        .into_iter()
        .collect()
    } else {
        std::collections::HashMap::new()
    };

    let unconfirmed_skips = unconfirmed_skips(
        app,
        &leg_rows,
        &leg_states,
        &leg_arrivals,
        timings.as_ref(),
        now,
    )
    .await;

    let read = super::journey_replan::PageRead {
        open: open_break,
        judged: crate::data::journey_breaks::JudgedPlan::new(&leg_rows, extra),
    };
    let mut legs = Vec::with_capacity(leg_rows.len());
    for (leg_index, (((leg, tracked_train_state), connection), timetable)) in leg_rows
        .into_iter()
        .zip(leg_states)
        .zip(connections)
        .zip(timetables)
        .enumerate()
    {
        let arrival = leg_arrivals[leg_index];
        let (train_detail, snapshot_at) = train_details
            .get(&leg_index)
            .copied()
            .map_or((None, None), |(detail, at)| (Some(detail), at));
        // Low finding #5 (2026-09-25 review): `TrackedTrainState` is reused
        // verbatim here for BOTH the owner's own read and every non-owner
        // read this function serves -- a fellow group member
        // (`journey_readable_by`) and, via `get_journey_by_share_token`, a
        // visitor with no account at all. Its `shared_group_count` field
        // (how many OTHER groups the owner shares this exact train into)
        // is private information about the OWNER's own group memberships,
        // not about this journey -- treated as such everywhere else in
        // this codebase (`PublicTrainState`, the genuinely-public
        // `/Train/{uid}/{date}` read model, never carries this field at
        // all). Zeroing it for every non-owner reader closes that leak
        // without disturbing the "exactly today's `TrackedTrainState`
        // shape" contract this route's own doc comment promises for the
        // owner's response.
        let tracked_train_state = tracked_train_state.map(|mut state| {
            if !is_owner {
                state.shared_group_count = 0;
            }
            state.notifications_enabled = notifications_enabled.get(&state.id).copied();
            state
        });

        let leg_skip = match (
            leg.origin_crs.as_deref(),
            leg.destination_crs.as_deref(),
            &tracked_train_state,
        ) {
            (Some(origin_crs), Some(destination_crs), Some(state)) => {
                let match_target = state
                    .pin_destination_crs
                    .as_deref()
                    .or(state.next_calling_point.as_deref());
                let status = match state.trains_id {
                    Some(trains_id) => crate::data::station_skip::leg_skip_status_from_samples(
                        &boards,
                        train_origins.get(&trains_id).map(String::as_str),
                        origin_crs,
                        destination_crs,
                        match_target,
                    ),
                    None => crate::data::station_skip::LegSkipStatus::default(),
                };
                Some(LegSkipResponse {
                    origin_skipped: status.origin_skipped,
                    destination_skipped: status.destination_skipped,
                })
            }
            _ => None,
        };

        let calls = tracked_train_state.as_ref().and_then(|state| {
            let stops = state.journey_stops.as_deref()?;
            let (board, alight) = leg_ends(&leg, Some(state));
            crate::data::leg_visit::leg_calls(
                stops,
                board?,
                alight?,
                &boarding_hint(&leg, state, board, Some(&arrival)),
            )
        });
        // An end `legSkip` already reports is confirmed.
        let unconfirmed_skip = unconfirmed_skips[leg_index].and_then(|(board, alight)| {
            let confirmed = leg_skip.as_ref();
            let origin_skipped = board && !confirmed.is_some_and(|skip| skip.origin_skipped);
            let destination_skipped =
                alight && !confirmed.is_some_and(|skip| skip.destination_skipped);
            (origin_skipped || destination_skipped).then_some(LegSkipResponse {
                origin_skipped,
                destination_skipped,
            })
        });

        let untracked_status = leg
            .planned_departure
            .zip(leg.planned_arrival)
            .map(|(departure, arrival)| journeys::untracked_status(departure, arrival, now));
        legs.push(JourneyLegDetailResponse {
            id: leg.id,
            public_id: crate::data::public_id::lookup(&leg_public_ids, leg.id),
            origin_crs: leg.origin_crs,
            origin_name: leg.origin_name.or(leg.origin_place),
            destination_crs: leg.destination_crs,
            destination_name: leg.destination_name.or(leg.destination_place),
            service_date: leg.service_date,
            depart_after: leg.depart_after,
            depart_before: leg.depart_before,
            arrive_after: leg.arrive_after,
            arrive_before: leg.arrive_before,
            match_mode: leg.match_mode,
            window_searched: leg.window_searched,
            tracked_train_state,
            train_detail,
            snapshot_at,
            arrived_at_destination: arrival.arrived,
            arrived_at: arrival.arrived_at,
            calls,
            leg_skip,
            unconfirmed_skip,
            kind: leg.kind,
            transit_mode: leg.transit_mode,
            line_name: leg.line_name,
            planned_departure: leg.planned_departure,
            planned_arrival: leg.planned_arrival,
            untracked_status,
            origin_stop_id: leg.origin_stop_id,
            destination_stop_id: leg.destination_stop_id,
            search_filters: leg.search_filters.map(|filters| filters.0),
            connection,
            replaces_leg_ids: Vec::new(),
            replaces_leg_public_ids: Vec::new(),
            transit_network: leg.transit_network,
            transit_line_id: leg.transit_line_id,
            headsign: leg.headsign,
            timetable,
            ticket: None,
            delay_repay: None,
        });
    }

    // The owner's ticket details and Delay Repay estimates (2026-11-06).
    if is_owner {
        attach_tickets_and_delay_repay(app, &summary.user_id, &mut legs).await;
    }

    // Mid-journey changes: the open break (opened or ended here for the
    // owner, judged on the same timings as `connection`) and the revisions.
    let detail_legs: Vec<super::journey_replan::DetailLeg> = legs
        .iter()
        .map(|leg| super::journey_replan::DetailLeg {
            id: leg.id,
            is_train: leg.kind == journeys::LEG_KIND_TRAIN && leg.tracked_train_state.is_some(),
            trains_id: leg.tracked_train_state.as_ref().and_then(|s| s.trains_id),
            // A train cancelled after the passenger got off is not a
            // cancelled leg.
            cancelled: !leg.arrived_at_destination
                && leg
                    .tracked_train_state
                    .as_ref()
                    .is_some_and(|s| s.status.as_deref() == Some("cancelled")),
            skipped: leg
                .leg_skip
                .as_ref()
                .is_some_and(|skip| skip.origin_skipped || skip.destination_skipped),
        })
        .collect();
    let replan = super::journey_replan::detail_extras(
        app,
        journey_id,
        is_owner.then_some(summary.user_id.as_str()),
        read,
        &detail_legs,
        timings.as_ref(),
        now,
    )
    .await;
    let replaced_ids: Vec<i64> = replan.replaces.values().flatten().copied().collect();
    let replaced_public_ids = crate::data::public_id::public_ids::<crate::data::public_id::Leg, _>(
        &app.database,
        &replaced_ids,
    )
    .await
    .map_err(internal_error("read replaced leg public ids"))?;
    for leg in &mut legs {
        if let Some(replaced) = replan.replaces.get(&leg.id) {
            leg.replaces_leg_ids.clone_from(replaced);
            leg.replaces_leg_public_ids =
                crate::data::public_id::lookup_all(&replaced_public_ids, replaced);
        }
    }

    let regular_plan = if is_owner && summary.source_template_id.is_some() {
        crate::data::regular_plan::read_response(&app.database, journey_id)
            .await
            .map_err(internal_error("read regular plan"))?
    } else {
        None
    };

    // Only an owner ever sees a live, usable token here -- a non-owner
    // (including a group member, and including a share-token viewer)
    // always gets `None`, regardless of whether an active link exists.
    let share_link = if is_owner {
        unlisted_links::get_active_link(
            &app.database,
            JOURNEY_RESOURCE_TYPE,
            &journey_id.to_string(),
        )
        .await
        .map_err(internal_error("read journey share link"))?
        .map(|link| ShareLinkResponse {
            token: None,
            expires_at: link.expires_at,
        })
    } else {
        None
    };

    // Owner only, enforced by the query too (`groups_journey_shared_with`).
    let shared_with_groups = if is_owner {
        crate::data::groups::groups_journey_shared_with(&app.database, journey_id, &summary.user_id)
            .await
            .map_err(internal_error("read the groups a journey is shared with"))?
    } else {
        Vec::new()
    };

    // The owner's own: a group member or a share-link visitor gets none.
    let own_leave_by = if is_owner {
        crate::data::leave_by::for_journeys(&app.database, &[journey_id], &summary.user_id)
            .await
            .map_err(internal_error("read leave-by"))?
            .remove(&journey_id)
            .unwrap_or_default()
    } else {
        crate::data::leave_by::JourneyLeaveBy::default()
    };
    Ok(JourneyDetailResponse {
        id: summary.id,
        disrupted: replan.open_break.is_some(),
        public_id: summary.public_id,
        custom_name: summary.custom_name,
        created_at: summary.created_at,
        created_via: is_owner.then_some(summary.created_via),
        legs,
        is_owner,
        replan,
        share_link,
        shared_with_groups,
        followed_from: None,
        can_follow: false,
        source_template_id: summary.source_template_id.filter(|_| is_owner),
        source_template_public_id: summary.source_template_public_id.filter(|_| is_owner),
        regular_plan,
        station_buffer_minutes: own_leave_by.station_buffer_minutes,
        leave_by: own_leave_by.leave_by,
    })
}

/// Each leg's stops that only the Push Port says are cancelled
/// (`data::unconfirmed_skip`), as `(boarding, alighting)`. All `None` while
/// the setting is off. Best effort: a failed read marks nothing.
async fn unconfirmed_skips(
    app: &App,
    leg_rows: &[journeys::JourneyLegWithNamesRow],
    leg_states: &[Option<train_tracking::TrackedTrainState>],
    arrivals: &[crate::data::leg_arrival::LegArrival],
    timings: Option<&journey_feasibility::JourneyTimings>,
    now: DateTime<Utc>,
) -> Vec<Option<(bool, bool)>> {
    let mut out = vec![None; leg_rows.len()];
    if !crate::data::unconfirmed_skip::enabled() {
        return out;
    }
    let trains: Vec<(String, NaiveDate)> = leg_states
        .iter()
        .flatten()
        .filter_map(|state| Some((state.train_uid.clone()?, state.service_date)))
        .collect();
    let darwin = match ds_store::darwin::calls_for_trains(&app.database, &trains).await {
        Ok(darwin) => darwin,
        Err(err) => {
            let error = format!("{err:#}");
            tracing::warn!(error, "could not read Darwin calls; marking no stop");
            return out;
        }
    };
    for (index, (leg, state)) in leg_rows.iter().zip(leg_states).enumerate() {
        let Some(state) = state else {
            continue;
        };
        // Over, cancelled outright, or already found not to work: the page
        // says so by other means.
        let served = !matches!(
            timings.and_then(|t| t.timings.get(index)),
            Some(journey_feasibility::LegTiming::Train(timing)) if !timing.served
        );
        if arrivals[index].arrived
            || matches!(state.status.as_deref(), Some("cancelled" | "completed"))
            || !served
        {
            continue;
        }
        let (Some(stops), Some(uid)) = (state.journey_stops.as_deref(), state.train_uid.clone())
        else {
            continue;
        };
        let Some(calls) = darwin.get(&(uid, state.service_date)) else {
            continue;
        };
        // The same two calls the leg is served with (`calls`).
        let (Some(origin), Some(destination)) = leg_ends(leg, Some(state)) else {
            continue;
        };
        let hint = boarding_hint(leg, state, Some(origin), Some(&arrivals[index]));
        let Some(ends) = crate::data::leg_visit::call_indices(stops, origin, destination, &hint)
        else {
            continue;
        };
        let marked = crate::data::unconfirmed_skip::judge(stops, ends, calls, now);
        out[index] = Some(marked);
    }
    out
}

/// Fills each leg's `trainDetail` and renders the legs whose `trains` row is
/// gone from their own copy (`data::leg_snapshot::apply`). `states[i]` is
/// the state of leg `leg_indexes[i]`; the result is keyed by leg index and
/// holds only train legs with a matched train.
async fn attach_leg_snapshots(
    app: &App,
    leg_rows: &[journeys::JourneyLegWithNamesRow],
    leg_indexes: &[usize],
    states: &mut [train_tracking::TrackedTrainState],
) -> std::collections::HashMap<
    usize,
    (
        crate::data::leg_snapshot::TrainDetail,
        Option<DateTime<Utc>>,
    ),
> {
    use crate::data::leg_snapshot::{self, LegSnapshot, TrainDetail};
    let pruned_leg_ids: Vec<i64> = leg_indexes
        .iter()
        .zip(states.iter())
        .filter(|(_, state)| state.trains_id.is_none() && leg_snapshot::was_matched(state))
        .map(|(&index, _)| leg_rows[index].id)
        .collect();
    let stored = leg_snapshot::read_for_legs(&app.database, &pruned_leg_ids)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = ?err, "could not read leg snapshots");
            std::collections::HashMap::new()
        });
    let mut details = std::collections::HashMap::new();
    let mut snapshots: Vec<Option<LegSnapshot>> = vec![None; states.len()];
    for (position, (&index, state)) in leg_indexes.iter().zip(states.iter()).enumerate() {
        let leg = &leg_rows[index];
        if leg.kind != journeys::LEG_KIND_TRAIN {
            continue;
        }
        if state.trains_id.is_some() {
            details.insert(index, (TrainDetail::Live, None));
        } else if leg_snapshot::was_matched(state) {
            let kept = stored
                .get(&leg.id)
                .and_then(|(value, at)| LegSnapshot::parse(value).map(|parsed| (parsed, *at)));
            match kept {
                Some((parsed, at)) => {
                    snapshots[position] = Some(parsed);
                    details.insert(index, (TrainDetail::Snapshot, Some(at)));
                }
                None => {
                    details.insert(index, (TrainDetail::Unavailable, None));
                }
            }
        }
    }
    leg_snapshot::apply(&app.database, states, &snapshots).await;
    details
}

/// Every leg as `journey_feasibility` judges it (each leg's `connection`,
/// and the mid-journey break logic): a train leg's stations are its own,
/// else its train's pin, else the train's own route, as the frontend's
/// connector reads them. A timetabled leg (DS-237, `timetables`, one per
/// leg) brings its line's rides, so a late arrival re-times it to the next
/// one; its times are the timetable's ride when it found one. `arrivals`, one
/// per leg, say which calls a leg on a train that calls twice was judged at,
/// so its connections are timed at the same ones.
pub(crate) fn leg_inputs<'a>(
    leg_rows: &'a [journeys::JourneyLegWithNamesRow],
    leg_states: &'a [Option<train_tracking::TrackedTrainState>],
    timetables: &[Option<crate::data::timetabled_legs::LegTimetable>],
    arrivals: &[crate::data::leg_arrival::LegArrival],
) -> Vec<journey_feasibility::LegInput<'a>> {
    leg_rows
        .iter()
        .zip(leg_states)
        .enumerate()
        .map(|(index, (leg, state))| {
            if leg.kind == journeys::LEG_KIND_UNTRACKED {
                let timetable = timetables.get(index).and_then(Option::as_ref);
                return journey_feasibility::LegInput::Untracked {
                    departure: timetable
                        .and_then(|t| t.scheduled_departure)
                        .or(leg.planned_departure),
                    arrival: timetable
                        .and_then(|t| t.scheduled_arrival)
                        .or(leg.planned_arrival),
                    rides: timetable.map_or_else(Vec::new, |t| {
                        t.rides
                            .iter()
                            .map(|ride| journey_feasibility::TimetabledRide {
                                departure: ride.departure,
                                arrival: ride.arrival,
                            })
                            .collect()
                    }),
                    walk: leg.transit_mode.as_deref() == Some("walk"),
                };
            }
            let state = state.as_ref();
            let (board_crs, alight_crs) = leg_ends(leg, state);
            journey_feasibility::LegInput::Train {
                board_crs,
                alight_crs,
                train: state.and_then(|s| {
                    Some(journey_feasibility::TrainInput {
                        uid: s.train_uid.as_deref()?,
                        date: s.service_date,
                        stops: s.journey_stops.as_deref()?,
                        boarding: boarding_hint(leg, s, board_crs, arrivals.get(index)),
                    })
                }),
            }
        })
        .collect()
}

/// The stations a train leg boards and ends at: its own, else its train's.
fn leg_ends<'a>(
    leg: &'a journeys::JourneyLegWithNamesRow,
    state: Option<&'a train_tracking::TrackedTrainState>,
) -> (Option<&'a str>, Option<&'a str>) {
    let stops = state.and_then(|s| s.journey_stops.as_deref());
    (
        leg.origin_crs
            .as_deref()
            .or_else(|| state.and_then(|s| s.pin_origin_crs.as_deref()))
            .or_else(|| stops.and_then(|stops| stops.first()?.crs.as_deref())),
        leg.destination_crs
            .as_deref()
            .or_else(|| state.and_then(|s| s.pin_destination_crs.as_deref()))
            .or_else(|| state.and_then(|s| s.schedule_destination_crs.as_deref())),
    )
}

/// What is stored about where a leg boards, for `data::leg_visit`, and the
/// calls its arrival was judged at.
fn boarding_hint(
    leg: &journeys::JourneyLegWithNamesRow,
    state: &train_tracking::TrackedTrainState,
    board_crs: Option<&str>,
    arrival: Option<&crate::data::leg_arrival::LegArrival>,
) -> crate::data::leg_visit::BoardingHint {
    crate::data::leg_visit::BoardingHint {
        service_date: Some(leg.service_date),
        depart_after: leg.depart_after,
        depart_before: leg.depart_before,
        pin_departure: state.pin_scheduled_departure.filter(|_| {
            board_crs
                .zip(state.pin_origin_crs.as_deref())
                .is_some_and(|(board, pin)| board.trim().eq_ignore_ascii_case(pin.trim()))
        }),
        booked: BookedCall {
            departure: leg.booked_departure,
            arrival: leg.booked_arrival,
        },
        pin_call: None,
        picked: None,
        chosen: arrival.and_then(|arrival| arrival.calls),
    }
}

/// `#[serde(deny_unknown_fields)]` is load-bearing here, not decorative --
/// see `routes::trains::TrainSearchParams`'s own doc comment for the full
/// rationale: without it, axum's `Query` extractor silently drops any
/// query parameter whose name doesn't match a field below, producing a
/// `200` whose filter simply never applied. That matters especially for
/// `operator` below: `?operators=SW` (plural -- matching this struct's own
/// Rust field name and the `incidents` table's column name, a genuinely
/// likely typo) would otherwise silently return every candidate
/// unfiltered instead of a 400 naming the mistake. See
/// `get_leg_candidates_rejects_an_unrecognized_query_parameter_instead_of_silently_ignoring_it`
/// below for the regression coverage.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidatesParams {
    limit: Option<String>,
    after: Option<String>,
    /// Optional, default `0` (none): how many trains just BEFORE the
    /// search's earliest departure to add as `earlier` (at most
    /// [`MAX_EARLIER_CANDIDATES`]; more is clamped). See
    /// [`earlier_departure_bounds`]. First page only (no `after`).
    earlier: Option<String>,
    /// Optional. Comma-separated ATOC codes, e.g. `operator=SW,VT` -- same
    /// multi-value parsing convention as
    /// `routes::incidents::IncidentSearchParams::operator`; see its own
    /// doc comment. The underlying match is NOT the same "any of"
    /// array-overlap (`&&`) semantics though -- `incidents` matches
    /// against a multi-valued array column, whereas this filter's DB
    /// predicate is `= ANY(...)` against `operator_atoc`, a single-valued
    /// column, so it reads as "this schedule's one operator is one of the
    /// codes given", not an overlap between two sets.
    operator: Option<String>,
    /// "Edit search" on a journey leg: a search to run INSTEAD of the leg's
    /// stored one, without saving it (the pick saves it,
    /// `MatchLegRequest::search`). Given any of these, `origin`,
    /// `destination` and `serviceDate` are required, a bound left out is
    /// unset, and the same rules as adding a window leg apply
    /// (`journeys::validate_window_leg`). Times are `HH:MM`.
    origin: Option<String>,
    destination: Option<String>,
    #[serde(rename = "serviceDate")]
    service_date: Option<String>,
    #[serde(rename = "departAfter")]
    depart_after: Option<String>,
    #[serde(rename = "departBefore")]
    depart_before: Option<String>,
    #[serde(rename = "arriveAfter")]
    arrive_after: Option<String>,
    #[serde(rename = "arriveBefore")]
    arrive_before: Option<String>,
    /// An edited search's filters (DS-215), the same values as
    /// `journeys::LegSearchFilters` (and `operator` above): only with
    /// `origin`, `destination` and `serviceDate`, whose search then has
    /// exactly these filters. Without an edited search the leg's stored
    /// filters apply, `operator` replacing its stored operator.
    #[serde(rename = "startsAt")]
    starts_at: Option<String>,
    #[serde(rename = "terminatesAt")]
    terminates_at: Option<String>,
    #[serde(rename = "previouslyCallsAt")]
    previously_calls_at: Option<String>,
    #[serde(rename = "previouslyStopsAt")]
    previously_stops_at: Option<String>,
    #[serde(rename = "callsAt")]
    calls_at: Option<String>,
    via: Option<String>,
    avoid: Option<String>,
    #[serde(rename = "avoidStop")]
    avoid_stop: Option<String>,
}

impl CandidatesParams {
    /// The edited search's filters, `operator` left to
    /// [`candidate_operators`].
    fn filters(&self) -> journeys::LegSearchFilters {
        journeys::LegSearchFilters {
            operator: None,
            starts_at: self.starts_at.clone(),
            terminates_at: self.terminates_at.clone(),
            previously_calls_at: self.previously_calls_at.clone(),
            previously_stops_at: self.previously_stops_at.clone(),
            calls_at: self.calls_at.clone(),
            via: self.via.clone(),
            avoid: self.avoid.clone(),
            avoid_stop: self.avoid_stop.clone(),
        }
        .trimmed()
    }

    /// The search the request asks for instead of the leg's stored one, or
    /// `None` when it names none. A 400 for an incomplete or invalid one.
    fn search_override(&self) -> Result<Option<journeys::LegSearch>, (StatusCode, String)> {
        fn given(value: Option<&String>) -> Option<&str> {
            value.map(|v| v.trim()).filter(|v| !v.is_empty())
        }
        let fields = [
            &self.origin,
            &self.destination,
            &self.service_date,
            &self.depart_after,
            &self.depart_before,
            &self.arrive_after,
            &self.arrive_before,
        ];
        let bad = |msg: &str| (StatusCode::BAD_REQUEST, msg.to_string());
        if fields.iter().all(|value| given(value.as_ref()).is_none()) {
            if !self.filters().is_empty() {
                return Err(bad(
                    "Filters other than operator need an edited search: origin, destination \
                     and serviceDate.",
                ));
            }
            return Ok(None);
        }
        let (Some(origin), Some(destination), Some(service_date)) = (
            given(self.origin.as_ref()),
            given(self.destination.as_ref()),
            given(self.service_date.as_ref()),
        ) else {
            return Err(bad(
                "A search needs origin, destination and serviceDate together.",
            ));
        };
        let service_date: NaiveDate = service_date
            .parse()
            .map_err(|_| bad("serviceDate must be a date, like 2026-10-21."))?;
        let time = |value: &Option<String>, name: &str| {
            given(value.as_ref())
                .map(|raw| {
                    raw.parse::<NaiveTime>()
                        .map_err(|_| bad(&format!("{name} must be a time, like 08:30.")))
                })
                .transpose()
        };
        let search = journeys::LegSearch {
            origin_crs: origin.to_ascii_uppercase(),
            destination_crs: destination.to_ascii_uppercase(),
            service_date,
            depart_window: TimeWindow {
                after: time(&self.depart_after, "departAfter")?,
                before: time(&self.depart_before, "departBefore")?,
            },
            arrive_window: TimeWindow {
                after: time(&self.arrive_after, "arriveAfter")?,
                before: time(&self.arrive_before, "arriveBefore")?,
            },
            filters: Some(self.filters()),
        };
        validate_leg_search(&search)?;
        Ok(Some(search))
    }
}

/// The leg's own stored search, `None` without an origin and destination.
fn stored_search(leg: &journeys::JourneyLegRow) -> Option<journeys::LegSearch> {
    Some(journeys::LegSearch {
        origin_crs: leg.origin_crs.clone()?,
        destination_crs: leg.destination_crs.clone()?,
        service_date: leg.service_date,
        depart_window: TimeWindow {
            after: leg.depart_after,
            before: leg.depart_before,
        },
        arrive_window: TimeWindow {
            after: leg.arrive_after,
            before: leg.arrive_before,
        },
        filters: leg.search_filters.as_ref().map(|filters| filters.0.clone()),
    })
}

/// [`journeys::validate_window_leg`] for an edited search, as a 400.
fn validate_leg_search(search: &journeys::LegSearch) -> Result<(), (StatusCode, String)> {
    journeys::validate_window_leg(
        &search.origin_crs,
        &search.destination_crs,
        &search.depart_window,
        &search.arrive_window,
    )
    .map_err(|msg| (StatusCode::BAD_REQUEST, msg))
}

/// `GET /Journeys/{journeyId}/legs/{legId}/candidates` -- design doc §2.2.
/// Runs [`crate::data::queries::search_journey_leg_candidates`] against the
/// leg's own persisted `origin_crs`/`destination_crs`/`depart_*`/
/// `arrive_*`, returns the exact same envelope shape
/// `GET /public/trains/search` already returns (`{results, nextCursor}`,
/// reusing `render::calling_point_departure_json` verbatim) -- no new DTO,
/// per the design doc's own explicit direction.
async fn get_leg_candidates(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    LegId(leg_id): LegId,
    Query(params): Query<CandidatesParams>,
) -> Result<Json<LegCandidatesResponse>, (StatusCode, String)> {
    let leg = journeys::get_owned_leg(&app.database, journey_id, leg_id, &user.id)
        .await
        .map_err(internal_error("read journey leg"))?
        .ok_or((
            StatusCode::NOT_FOUND,
            "no journey leg with that id".to_string(),
        ))?;
    refuse_untracked_leg(&leg)?;

    // An edited search (`CandidatesParams::search_override`) replaces the
    // stored one wholesale, for this request only.
    let Some(search) = params.search_override()?.or_else(|| stored_search(&leg)) else {
        // Only reachable for a `pin`/`knownTrain`-mode leg whose underlying
        // train has no schedule data yet -- see this plan's own Judgment
        // Call 1. Such a leg was never window-searched and has nothing to
        // browse candidates for.
        return Err((
            StatusCode::BAD_REQUEST,
            "this leg has no origin/destination to search candidates for".to_string(),
        ));
    };

    let limit = crate::routes::trains::normalize_limit(params.limit.as_deref())?;
    let after = params
        .after
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(crate::routes::trains::decode_cursor)
        .transpose()?;
    // The search's filters (DS-215): an edited search's own, else the
    // leg's stored ones. `operator` is read as it always was (any text,
    // matching no train when it names no operator) and replaces the
    // filters' own.
    let mut filters = search.filters.clone().unwrap_or_default();
    let operator_param = candidate_operators(params.operator.as_deref());
    if operator_param.is_some() {
        filters.operator = None;
    }
    let resolved = crate::routes::trains::leg_filters::resolve(
        &app,
        &filters,
        &search.origin_crs,
        &search.destination_crs,
    )
    .await?;
    let operators = operator_param.or(resolved.operators);

    let earlier_wanted = parse_earlier(params.earlier.as_deref())?;
    // The window's own read, and (below) the trains before it, search the
    // same stations, filters and operators.
    let window = crate::data::queries::LegCandidateSearch {
        origin_crs: &search.origin_crs,
        destination_crs: &search.destination_crs,
        service_date: search.service_date,
        depart_after: search.depart_window.after,
        depart_before: search.depart_window.before,
        arrive_after: search.arrive_window.after,
        arrive_before: search.arrive_window.before,
        operators: operators.as_deref(),
        starts_at: resolved.starts_at.as_deref(),
        terminates_at: resolved.terminates_at.as_deref(),
        stop_filter: resolved.stop_filter.as_ref(),
        after: after.as_ref(),
        newest_first: false,
        limit,
    };

    let Some(page) =
        crate::data::queries::search_journey_leg_candidates_filtered(&app.database, &window)
            .await
            .map_err(internal_error("search journey leg candidates"))?
    else {
        return Err((
            StatusCode::NOT_FOUND,
            "no CIF-derived schedule data has been published for this leg's service date"
                .to_string(),
        ));
    };
    let results = candidate_rows(&app, &search, &page).await?;

    // The trains before the window, on the first page only.
    let earlier = if earlier_wanted > 0 && after.is_none() {
        earlier_candidates(&app, &leg, &search, &window, earlier_wanted).await?
    } else {
        Vec::new()
    };
    Ok(Json(LegCandidatesResponse {
        results,
        next_cursor: page
            .next_cursor
            .as_ref()
            .map(crate::routes::trains::encode_cursor),
        earlier: (!earlier.is_empty()).then_some(earlier),
    }))
}

/// Up to `count` trains leaving just before `window`'s earliest departure
/// that the traveller can still catch ([`earlier_departure_bounds`]), in
/// departure order, nearest the window last. Same stations, filters and
/// operators as the window.
async fn earlier_candidates(
    app: &App,
    leg: &journeys::JourneyLegRow,
    search: &journeys::LegSearch,
    window: &crate::data::queries::LegCandidateSearch<'_>,
    count: i64,
) -> Result<Vec<LegCandidateRow>, (StatusCode, String)> {
    let Some((from, before)) = earlier_departure_bounds(app, leg, search).await else {
        return Ok(Vec::new());
    };
    let page = crate::data::queries::search_journey_leg_candidates_filtered(
        &app.database,
        &crate::data::queries::LegCandidateSearch {
            depart_after: from,
            depart_before: Some(before),
            arrive_after: None,
            arrive_before: None,
            after: None,
            newest_first: true,
            limit: count,
            ..*window
        },
    )
    .await
    .map_err(internal_error("search earlier journey leg candidates"))?;
    match page {
        Some(page) => candidate_rows(app, search, &page).await,
        None => Ok(Vec::new()),
    }
}

/// The most trains `?earlier=` adds.
const MAX_EARLIER_CANDIDATES: i64 = 5;

/// `?earlier=`: a whole number, `0` (the default) to
/// [`MAX_EARLIER_CANDIDATES`]; more is clamped.
fn parse_earlier(raw: Option<&str>) -> Result<i64, (StatusCode, String)> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(0);
    };
    let parsed: u32 = raw.parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "earlier must be a whole number".to_string(),
        )
    })?;
    Ok(i64::from(parsed).min(MAX_EARLIER_CANDIDATES))
}

/// Where the trains before a search start, as `(departing at or after,
/// departing at or before)` on the search's service date, or `None` when
/// there is nothing to offer: a train the traveller cannot still catch is
/// never "earlier", it is gone.
///
/// The trains before are those leaving before the search's earliest
/// departure (`departAfter`); with none set the window already starts
/// with the day's first train and nothing precedes it. The earliest they
/// may leave is the latest of
///
/// - now, on today's date (a train already gone is useless; a past date
///   has none at all; a future date has no such bound, the traveller is
///   planning ahead), and
/// - for a leg after the first, when the traveller is ready for it: the
///   previous leg's arrival (live where it is running) plus the change
///   time ([`super::journey_replan::Analysis::ready_for`], the one the "Choose
///   another train" flow uses), so a train that leaves before they can
///   get to it is not offered. A journey that cannot be read offers none
///   rather than guess.
///
/// Times are London wall clock, as the schedule's are.
async fn earlier_departure_bounds(
    app: &App,
    leg: &journeys::JourneyLegRow,
    search: &journeys::LegSearch,
) -> Option<(Option<NaiveTime>, NaiveTime)> {
    let anchor = search.depart_window.after?;
    // Departures read `<=` their upper bound: one second before the window.
    let (before, wrapped) = anchor.overflowing_sub_signed(chrono::Duration::seconds(1));
    if wrapped != 0 {
        return None;
    }
    let now = crate::routes::london_now();
    let today = now.date_naive();
    let mut from: Option<NaiveTime> = None;
    let mut raise = |time: NaiveTime| from = Some(from.map_or(time, |f| f.max(time)));
    match search.service_date.cmp(&today) {
        std::cmp::Ordering::Less => return None,
        std::cmp::Ordering::Equal => raise(now.time()),
        std::cmp::Ordering::Greater => {}
    }
    let legs = match journeys::list_legs_for_journey(&app.database, leg.journey_id).await {
        Ok(legs) => legs,
        Err(err) => {
            tracing::warn!(error = ?err, "could not read the journey's legs for earlier candidates");
            return None;
        }
    };
    let index = legs.iter().position(|l| l.id == leg.id)?;
    if index > 0 {
        let analysis = match super::journey_replan::analyse(
            app,
            leg.journey_id,
            now.with_timezone(&Utc),
        )
        .await
        {
            Ok(analysis) => analysis,
            Err(err) => {
                tracing::warn!(error = ?err, "could not read the journey for earlier candidates");
                return None;
            }
        };
        if let Some(ready) = analysis.ready_for(index) {
            let ready = common::zone::london_local(ready);
            match ready.date_naive().cmp(&search.service_date) {
                // Not ready until after the service date: nothing earlier.
                std::cmp::Ordering::Greater => return None,
                std::cmp::Ordering::Equal => raise(ready.time()),
                std::cmp::Ordering::Less => {}
            }
        }
    }
    match from {
        Some(from) if from > before => None,
        _ => Some((from, before)),
    }
}

/// A read page as the route serves it: each row's leg-scoped fields, the
/// destination names and the service mode.
async fn candidate_rows(
    app: &App,
    search: &journeys::LegSearch,
    page: &crate::data::queries::CallingPointDeparturePage,
) -> Result<Vec<LegCandidateRow>, (StatusCode, String)> {
    // Same batched destination-name enrichment `routes::trains::get_trains_search`
    // now applies -- `leg_candidate_json` reuses `render::calling_point_departure_json`
    // verbatim (see `leg_candidate_json`), so it needs the same
    // `destination_names` map that renderer's `destinationName` field reads.
    let destination_crs_codes: Vec<String> = page
        .departures
        .iter()
        .filter_map(|d| d.get("destination_crs").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .collect();
    let destination_names =
        crate::data::queries::station_names_for_crs_batch(&app.database, &destination_crs_codes)
            .await
            .map_err(internal_error("resolve leg candidate destination names"))?;

    let mut results: Vec<LegCandidateRow> = page
        .departures
        .iter()
        .map(|row| {
            leg_candidate_json(
                row,
                &search.origin_crs,
                &search.destination_crs,
                &destination_names,
            )
        })
        .collect();
    annotate_candidate_modes(app, search.service_date, &mut results).await;
    annotate_candidate_live(app, search.service_date, &mut results).await;
    annotate_candidate_predicted_starts(app, search.service_date, &mut results).await;
    Ok(results)
}

/// `GET .../candidates`'s `operator`: comma-split, trimmed, upper-cased,
/// empty entries dropped, `None` when nothing is left -- the same
/// comma-split/trim/drop-empty/empty-list-becomes-None logic as
/// `routes::incidents::search_incidents`'s own `operators` parsing,
/// deliberately duplicated per this repo's per-route convention (see
/// `line_status.rs`/`trips.rs`). Never a `400`: the leg card's operator
/// field sends what is typed as it is typed.
fn candidate_operators(raw: Option<&str>) -> Option<Vec<String>> {
    let list: Vec<String> = raw?
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase)
        .collect();
    (!list.is_empty()).then_some(list)
}

/// `render::calling_point_departure_json`'s output plus the three fields
/// that make a row about the TRAVELLER'S LEG rather than about the train's
/// own route -- 2026-09-22 UX review, C4.
///
/// The shared renderer already gives `scheduled` (the departure at the
/// leg's ORIGIN, since `search_journey_leg_candidates` keys `main` on
/// `main.origin_crs = <leg origin>`) and `stationCrs` (that origin). What
/// it cannot give is where the leg ENDS: its `destinationCrs`/
/// `destinationArrival` are the schedule's own terminus and the arrival
/// there, which for a York->Newcastle leg on a London->Edinburgh service
/// describe Edinburgh. Rendered on their own, three candidates all read
/// "19:00 · KGX → EDB" and the one decision the window search exists to
/// support -- which of these gets me from York to Newcastle, and when --
/// cannot be made from what is on screen.
///
/// Additive, never a rename: `destinationCrs`/`destinationArrival` keep
/// their existing meaning so `/public/trains/search` and the shared
/// renderer are untouched, and the frontend renders the train's own route
/// as dimmed secondary text beside the leg-scoped primary line.
///
/// `legDestinationArrival` is `null` whenever the schedule records neither
/// an arrival nor a booked departure at the leg's destination -- the row
/// then shows no arrival rather than a fabricated one. Like `scheduled`, it
/// is the public time, else the working one (`render::public_else_working`);
/// `legWorkingDestinationArrival` is the working time alone, which
/// `legDestinationArrival` was until 2026-10-20.
///
/// `destination_names` is threaded straight through to the shared renderer
/// -- see `render::calling_point_departure_json`'s own doc comment for the
/// `destinationName`/X-prefixed-pseudo-CRS-filtering contract this
/// forwards unchanged. Built by `get_leg_candidates` from every row's own
/// `destination_crs` (the schedule's TRUE terminus, not `leg_destination_crs`
/// below -- those two can genuinely differ, e.g. a York->Newcastle leg on a
/// London->Edinburgh service), the same batched-lookup shape
/// `routes::trains::get_trains_search` uses for its own candidates.
fn leg_candidate_json(
    row: &serde_json::Value,
    leg_origin_crs: &str,
    leg_destination_crs: &str,
    destination_names: &std::collections::HashMap<String, String>,
) -> LegCandidateRow {
    // The public arrival at the leg's destination, else the working one,
    // trimmed "HH:MM:SS" -> "HH:MM" exactly as the shared renderer serves
    // `scheduled` and `destinationArrival`, so the times on one row are
    // always the same shape and basis.
    let working_day_offset = row
        .get("leg_destination_arrival_day_offset")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let (arrival, day_offset) = crate::render::public_else_working(
        row,
        "leg_public_destination_arrival",
        "leg_destination_arrival",
        working_day_offset,
    );
    let hh_mm = |key: &str| {
        row.get(key)
            .and_then(serde_json::Value::as_str)
            .map(|s| s.chars().take(5).collect::<String>())
    };
    LegCandidateRow {
        departure: crate::render::calling_point_departure_json(
            row,
            leg_origin_crs,
            destination_names,
        ),
        leg_origin_crs: leg_origin_crs.to_string(),
        leg_destination_crs: leg_destination_crs.to_string(),
        leg_destination_arrival: arrival,
        leg_destination_arrival_day_offset: day_offset,
        // The PUBLIC arrival at the leg's destination (`publicDeparture`
        // comes from the shared renderer). `null` when the call has none,
        // e.g. until the next schedule publish.
        leg_public_destination_arrival: hh_mm("leg_public_destination_arrival"),
        leg_working_destination_arrival: hh_mm("leg_destination_arrival"),
        day_offset: crate::render::public_else_working(
            row,
            "public_departure",
            "scheduled",
            row.get("day_offset")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        )
        .1,
        service: crate::data::schedule_services::ServiceModeFields::default(),
        live: None,
        predicted_start: None,
    }
}

/// Sets each candidate's `predictedStart` (DS-127) from one batched
/// [`ds_store::trains::predicted_start::predict_for_trains`] for the page,
/// leaving it `null` for a train whose departure Darwin already forecasts
/// (its forecast supersedes ours, as on the train view). Best effort: a
/// failed read is logged and predicts nothing.
async fn annotate_candidate_predicted_starts(
    app: &App,
    service_date: NaiveDate,
    results: &mut [LegCandidateRow],
) {
    let mut keys: Vec<(String, NaiveDate)> = results
        .iter()
        .filter_map(|row| row.departure.uid.clone())
        .map(|uid| (uid, service_date))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    if keys.is_empty() {
        return;
    }
    let mut predictions = match ds_store::trains::predicted_start::predict_for_trains(
        &app.database,
        &keys,
        Utc::now(),
    )
    .await
    {
        Ok(predictions) => predictions,
        Err(err) => {
            tracing::warn!(error = ?err, %service_date, "could not predict late starts for leg candidates");
            return;
        }
    };
    if predictions.is_empty() {
        return;
    }
    // Darwin's own forecast for the departure supersedes a prediction.
    let predicted: Vec<(String, NaiveDate)> = predictions.keys().cloned().collect();
    let mut stations: Vec<String> = results
        .iter()
        .map(|row| row.departure.station_crs.clone())
        .collect();
    stations.sort_unstable();
    stations.dedup();
    let darwin = async {
        let tiplocs = crate::data::station_board::tiplocs_for_crs(&app.database, &stations).await?;
        crate::data::station_board::darwin_calls_at(&app.database, &predicted, &tiplocs).await
    }
    .await;
    match darwin {
        Ok(calls) => {
            for (key, calls) in calls {
                // A call the train no longer leaves (cancelled, or every later
                // call cancelled) gives no forecast, so the prediction is kept.
                let forecast = calls.iter().any(|call| {
                    let times = call.times(crate::data::station_board::BoardKind::Departures);
                    !times.cancelled && times.expected_minute.is_some()
                });
                if forecast {
                    predictions.remove(&key);
                }
            }
        }
        Err(err) => {
            // Without Darwin's word, a prediction could contradict it: show none.
            tracing::warn!(error = ?err, %service_date, "could not read Darwin calls for leg candidate predictions");
            return;
        }
    }
    for row in results {
        row.predicted_start = row
            .departure
            .uid
            .as_ref()
            .and_then(|uid| predictions.get(&(uid.clone(), service_date)))
            .cloned();
    }
}

/// Sets each candidate's `live` from the train's live state on
/// `service_date`, with one batched read for the page. A failed read is
/// logged and leaves every `live` `null`, so live status never breaks the
/// candidate list (the posture of `schedule_rows::attach_live`).
async fn annotate_candidate_live(
    app: &App,
    service_date: NaiveDate,
    results: &mut [LegCandidateRow],
) {
    let mut uids: Vec<String> = results
        .iter()
        .filter_map(|row| row.departure.uid.clone())
        .collect();
    uids.sort_unstable();
    uids.dedup();
    if uids.is_empty() {
        return;
    }
    let live = match crate::routes::line_trains_summary::live_summaries(
        &app.database,
        &uids,
        service_date,
    )
    .await
    {
        Ok(live) => live,
        Err(err) => {
            tracing::warn!(error = ?err, %service_date, "could not read live state for leg candidates");
            return;
        }
    };
    for row in results {
        row.live = row
            .departure
            .uid
            .as_deref()
            .and_then(|uid| live.get(uid))
            .cloned();
    }
}

/// Sets each candidate's `serviceMode`/`liveTracking` from
/// `schedule_services`, with one lookup for the page; a read failure leaves
/// them trains.
async fn annotate_candidate_modes(
    app: &App,
    service_date: NaiveDate,
    results: &mut [LegCandidateRow],
) {
    let mut uids: Vec<String> = results
        .iter()
        .filter_map(|row| row.departure.uid.clone())
        .collect();
    uids.sort_unstable();
    uids.dedup();
    let modes =
        crate::data::schedule_services::modes_for_or_trains(&app.database, service_date, &uids)
            .await;
    for row in results {
        let mode = row
            .departure
            .uid
            .as_deref()
            .map_or(crate::data::schedule_services::ServiceMode::Train, |uid| {
                crate::data::schedule_services::mode_in(&modes, uid)
            });
        row.service = crate::data::schedule_services::ServiceModeFields(mode);
    }
}

/// One row of `GET .../legs/{legId}/candidates`: the shared calling-point
/// row (`render::calling_point_departure_json`) at the leg's origin, plus
/// where the LEG ends and when ([`leg_candidate_json`]), and the train's
/// service mode.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "LegCandidate")]
pub(crate) struct LegCandidateRow {
    #[serde(flatten)]
    departure: crate::render::CallingPointDepartureJson,
    leg_origin_crs: String,
    leg_destination_crs: String,
    /// The public arrival at the leg's destination, else the working one;
    /// `null` when the schedule records neither.
    leg_destination_arrival: Option<String>,
    leg_destination_arrival_day_offset: u64,
    leg_public_destination_arrival: Option<String>,
    leg_working_destination_arrival: Option<String>,
    /// Days after the service date's midnight at which `scheduled` falls
    /// (additive, 2026-12-11): `1` for a departure after midnight that is
    /// still the same train day, `0` otherwise. Rows come in train-day
    /// order, so the after-midnight ones are last.
    day_offset: u64,
    #[serde(flatten)]
    service: crate::data::schedule_services::ServiceModeFields,
    /// The train's live state on the search's service date, as on
    /// `/public/trains/search` rows: its status, delay (in minutes, at its
    /// last report, not at this leg's stations) and whether it is
    /// cancelled. `null` with no live state: a future day, a train not yet
    /// running, or a failed read.
    live: Option<crate::routes::line_trains_summary::LiveSummary>,
    /// A predicted late start from the incoming working (DS-127), as the
    /// train view serves it: `null` unless the train has no TRUST report
    /// yet, is within three hours of departure, its previous working's
    /// delay is more than the booked turnaround absorbs, and Darwin has no
    /// forecast for this departure of its own (Darwin's supersedes it).
    /// Medium or high confidence carries `lateMinutes`; show it hedged,
    /// never as an expected time.
    predicted_start: Option<ds_store::trains::predicted_start::PredictedStart>,
}

/// `GET .../legs/{legId}/candidates`'s body.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegCandidatesResponse {
    results: Vec<LegCandidateRow>,
    next_cursor: Option<String>,
    /// With `?earlier=N` on the first page (additive, 2026-11-18): up to N
    /// trains leaving just before the search's earliest departure, in
    /// departure order, that the traveller can still catch (not already
    /// gone today, and after they are ready from the previous leg). Absent
    /// when none are asked for or found.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    earlier: Option<Vec<LegCandidateRow>>,
}

/// 400 for an untracked leg on the two routes that only make sense for a
/// train leg (candidates, pick a train). The database refuses a
/// subscription on an untracked row too
/// (`journey_legs_untracked_shape_check`); this gives the sentence.
fn refuse_untracked_leg(leg: &journeys::JourneyLegRow) -> Result<(), (StatusCode, String)> {
    if leg.kind == journeys::LEG_KIND_UNTRACKED {
        return Err((
            StatusCode::BAD_REQUEST,
            "This leg isn't a train leg, so it has no train to pick.".to_string(),
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MatchLegRequest {
    train_uid: String,
    service_date: NaiveDate,
    /// "Edit search": the search this train was picked from, saved as the
    /// leg's own in the same transaction as the pick
    /// (`journeys::create_subscription_and_bind_leg_with_search`). Its
    /// date is `service_date`. Absent keeps the leg's stored search, as
    /// before.
    #[serde(default)]
    search: Option<MatchLegSearch>,
    /// The timetabled times of the calls picked, from the candidate row
    /// (additive, 2026-12-24; `data::booked_call`). Absent clears the leg's.
    #[serde(default)]
    booked_departure: Option<DateTime<Utc>>,
    #[serde(default)]
    booked_arrival: Option<DateTime<Utc>>,
}

/// [`MatchLegRequest::search`]: the same fields as adding a window leg
/// (`CreateJourneyLegRequest::Window`), less the date.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MatchLegSearch {
    origin_crs: String,
    destination_crs: String,
    #[serde(default)]
    depart_window: TimeWindow,
    #[serde(default)]
    arrive_window: TimeWindow,
    /// The search's filters (DS-215), saved with it; absent or empty
    /// clears the leg's.
    #[serde(default)]
    filters: Option<journeys::LegSearchFilters>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MatchLegResponse {
    tracking_id: i64,
}

/// `POST /Journeys/{journeyId}/legs/{legId}/train` -- binds (or re-binds)
/// a leg to a real train, `'manual'` mode only (design doc §2.3). The SAME
/// route handles a leg's first pick (from `GET .../candidates`, Task 10)
/// and any later "Change train" re-pick -- it is always an `UPDATE`, never
/// a new leg (see `journeys::set_leg_train_subscription`'s own doc
/// comment).
///
/// Subscription creation and leg linking go through
/// `journeys::create_subscription_and_bind_leg` as ONE atomic step -- 2026-09
/// security/bug review (Repeater Signal) Medium finding M12: this route
/// used to call `train_tracking::create_subscription_for_train` directly
/// against `&app.database` (its own bare statement, committed immediately),
/// then separately call `journeys::set_leg_train_subscription` afterwards
/// to link it. A failure/lost race in that second call -- reachable, per
/// that function's own doc comment on the "no such leg" case below -- left
/// the freshly minted subscription permanently orphaned. See
/// `create_subscription_and_bind_leg`'s own doc comment for the full
/// mechanism this closes, the same shape `add_known_train_leg_to_journey`
/// already closed for the leg-creation path.
async fn post_leg_train(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    LegId(leg_id): LegId,
    Json(body): Json<MatchLegRequest>,
) -> Result<Json<MatchLegResponse>, (StatusCode, String)> {
    // Ownership-checked read first -- same 404-never-403 posture as every
    // other route in this crate. Also confirms the leg exists before this
    // conjures a `trains`/`train_subscriptions` row for it.
    let leg = journeys::get_owned_leg(&app.database, journey_id, leg_id, &user.id)
        .await
        .map_err(internal_error("read journey leg"))?
        .ok_or((
            StatusCode::NOT_FOUND,
            "no journey leg with that id".to_string(),
        ))?;
    refuse_untracked_leg(&leg)?;

    journeys::validate_train_uid(&body.train_uid).map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    // 2026-09-26 review, Low finding 11 -- see `post_journey`'s `KnownTrain`
    // arm's identical comment: CIF's own convention is an uppercase
    // `train_uid`, every downstream lookup is exact-case, so this
    // normalizes a hand-typed lowercase uid before it can mint an
    // unattributable `trains` row.
    let train_uid = body.train_uid.trim().to_ascii_uppercase();
    let mut search = body
        .search
        .map(|search| journeys::LegSearch {
            origin_crs: search.origin_crs.trim().to_ascii_uppercase(),
            destination_crs: search.destination_crs.trim().to_ascii_uppercase(),
            service_date: body.service_date,
            depart_window: search.depart_window,
            arrive_window: search.arrive_window,
            filters: search.filters,
        })
        .map(|search| validate_leg_search(&search).map(|()| search))
        .transpose()?;
    // The edited search's filters, checked and normalized as adding a
    // window leg checks them.
    if let Some(search) = search.as_mut()
        && let Some(filters) = search.filters.take()
    {
        search.filters = crate::routes::trains::leg_filters::check(
            &app,
            &filters,
            &search.origin_crs,
            &search.destination_crs,
            search.service_date,
        )
        .await?;
    }
    // The pin's 28-day horizon and per-user cap on the train picked (a
    // re-pick of a train the user already tracks reuses its subscription).
    crate::routes::train::enforce_tracking_horizon(body.service_date)?;
    crate::routes::train::enforce_pin_cap_for_train(&app, &user.id, &train_uid, body.service_date)
        .await?;

    // The leg's own origin and destination (a window leg's, or a
    // known-train leg's overrides, or the edited search's) must be ones
    // this train calls at, in order, with boarding and alighting allowed.
    // The candidates list never offers anything else; a hand-typed UID
    // might be.
    let (origin_crs, destination_crs) = search.as_ref().map_or(
        (leg.origin_crs.as_deref(), leg.destination_crs.as_deref()),
        |search| {
            (
                Some(search.origin_crs.as_str()),
                Some(search.destination_crs.as_str()),
            )
        },
    );
    reject_uncallable_train_leg(
        &app,
        &train_uid,
        body.service_date,
        origin_crs,
        destination_crs,
    )
    .await?;
    let booked = check_booked_call(
        &app,
        &train_uid,
        body.service_date,
        (origin_crs, destination_crs),
        BookedCall {
            departure: body.booked_departure,
            arrival: body.booked_arrival,
        },
    )
    .await?;
    let trains_id =
        crate::data::trains::find_or_create_train(&app.database, &train_uid, body.service_date)
            .await
            .map_err(internal_error("find or create train"))?;

    let tracking_id = journeys::create_subscription_and_bind_leg_with_search(
        &app.database,
        journey_id,
        leg_id,
        &user.id,
        trains_id,
        search.as_ref(),
        booked,
    )
    .await
    .map_err(internal_error(
        "create subscription and set journey leg train",
    ))?
    .ok_or({
        // Lost a race against a concurrent deletion of the underlying leg
        // between the read above and this write -- vanishingly unlikely,
        // but handled rather than silently ignored, matching
        // `post_attach_ticket`'s own analogous race-handling posture in
        // `routes/train.rs`. (`delete_journey_leg`, below, is that
        // deletion route -- added by the 2026-09-22 UX review's I14/2.4
        // fix, after this comment's original "no delete route exists"
        // reasoning was written.) The subscription this call would have
        // created/reused is rolled back right along with the loss --
        // `create_subscription_and_bind_leg`'s own doc comment.
        (
            StatusCode::NOT_FOUND,
            "no journey leg with that id".to_string(),
        )
    })?;

    crate::routes::train::enrich_shared_train(
        &app,
        tracking_id,
        trains_id,
        &train_uid,
        body.service_date,
    )
    .await;

    Ok(Json(MatchLegResponse { tracking_id }))
}

/// `DELETE /Journeys/{journeyId}/legs/{legId}` -- 2026-09-22 UX review
/// finding I14/2.4: a `pin`/`knownTrain`-mode leg has no persisted window
/// (`hasWindow` in `JourneyLegCard.tsx`), so it never offers "Change train",
/// and until this route existed a wrong pick had no recovery path at all.
/// Mirrors `routes::train::delete_tracked_train`'s own shape (same
/// `AuthenticatedUser` + 404-for-unknown-or-not-yours + `204 No Content` on
/// success) on the ownership check `journeys::delete_leg` folds into its own
/// query -- see that function's doc comment for why deleting the journey's
/// LAST leg deletes the whole journey too, and what happens to the leg's
/// `train_subscriptions` row (dropped unless still wanted, DS-93).
async fn delete_journey_leg(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    LegId(leg_id): LegId,
) -> Result<StatusCode, (StatusCode, String)> {
    let deleted = journeys::delete_leg(&app.database, journey_id, leg_id, &user.id)
        .await
        .map_err(internal_error("delete journey leg"))?;
    if deleted.is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            "no journey leg with that id".to_string(),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /Journeys/{journeyId}` -- the direct "delete this journey"
/// action `delete_journey_leg`'s own doc comment (and
/// `journeys::delete_leg`'s, in even more detail) explicitly named as a
/// deliberate non-goal when the leg-delete route shipped: until now, the
/// only way to remove a whole journey was `delete_journey_leg` once per
/// leg, which only incidentally took the `journeys` row with it on the
/// LAST call. A traveller who wanted to abandon an entire multi-leg
/// journey in one step -- not walk it down leg by leg -- had no such
/// action.
///
/// Same shape as every other write route in this file: `AuthenticatedUser`
/// required, ownership folded directly into `journeys::delete_journey`'s
/// own `WHERE ... AND user_id = $N`, 404-never-403 for "doesn't exist" or
/// "isn't yours" (see that function's own doc comment for the full
/// cascade/no-orphan-rows reasoning), `204 No Content` on success.
///
/// **Delegated callers** (`journeys:delete`, spec 2026-10-14 §5.5a, D-9)
/// may delete only a journey they own, that their client created
/// (`created_via`), that is not shared into a group or through an active
/// link, and only [`crate::auth::delegated::DelegatedAuth::daily_delete_limit`]
/// times in 24 hours: 404 `not_found`, 409 `journey_shared` or 429
/// `daily_limit` otherwise. Each delete leaves a `delegated_deletions` row
/// (30 days) that the Connected apps page lists. The cookie path is
/// unchanged.
async fn delete_journey(
    State(app): State<App>,
    user: DelegatedOrSessionUser<DeleteScope>,
    JourneyId(journey_id): JourneyId,
) -> Response {
    use crate::auth::delegated::Via;
    use crate::data::delegated::DelegatedDeleteOutcome;
    let not_found = || {
        RouteError::coded(
            StatusCode::NOT_FOUND,
            "not_found",
            "no journey with that id",
        )
    };
    let Via::Delegated { client, grant_id } = &user.via else {
        return match journeys::delete_journey(&app.database, journey_id, &user.user_id).await {
            Ok(true) => StatusCode::NO_CONTENT.into_response(),
            Ok(false) => not_found().render(false, "bad_request"),
            Err(err) => {
                RouteError::from(internal_error("delete journey")(err)).render(false, "bad_request")
            }
        };
    };
    let outcome = crate::data::delegated::delete_journey_delegated(
        &app.database,
        journey_id,
        &user.user_id,
        &client.name,
        *grant_id,
        app.delegated.daily_delete_limit,
    )
    .await;
    let error = match outcome {
        Ok(DelegatedDeleteOutcome::Deleted) => {
            tracing::warn!(
                audit = true,
                event = "delegated_delete",
                client = %client.name,
                user_id = %user.user_id,
                grant_id,
                journey_id,
                "a delegated client deleted a journey"
            );
            return StatusCode::NO_CONTENT.into_response();
        }
        Ok(DelegatedDeleteOutcome::NotFound) => not_found(),
        Ok(DelegatedDeleteOutcome::Shared) => RouteError::coded(
            StatusCode::CONFLICT,
            "journey_shared",
            "This journey is shared, so it can only be deleted in Distant Signal.",
        ),
        Ok(DelegatedDeleteOutcome::DailyLimit { retry_after_secs }) => RouteError::Coded {
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "daily_limit",
            message: format!(
                "{} journeys were deleted this way in the last 24 hours, which is the daily limit.",
                app.delegated.daily_delete_limit
            ),
            retry_after_secs: Some(retry_after_secs),
        },
        Err(err) => RouteError::from(internal_error("delete journey")(err)),
    };
    error.render(true, "bad_request")
}

/// Scaffolding copied verbatim from `routes::train::db_tests` (same
/// cross-file duplication convention Task 6 already follows for the data
/// layer's own `db_tests` module in `data::journeys`) -- `test_app`/
/// `test_router`/`seed_session`/`connect`/`request`/`post_json` are
/// byte-for-byte identical to that module's own copies. `cleanup_user` is
/// the one adaptation: `routes::train::db_tests::cleanup_user` only knows
/// about `train_subscriptions`/`trains`/`users`, nothing about
/// `journeys`/`journey_legs` -- a plain copy of it here would leave a
/// fixture's `journeys`/`journey_legs` rows behind (`journeys.user_id
/// REFERENCES users(id)` has no `ON DELETE CASCADE`, so `DELETE FROM users`
/// would then fail on a foreign-key violation). This instead follows
/// `data::journeys::db_tests::cleanup_user`'s own lead (same schema, same
/// problem, already solved there): delete `journey_legs`, then `journeys`,
/// then `train_subscriptions`, then the user.
#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    clippy::items_after_statements,
    clippy::too_many_lines,
    reason = "test code: casts of small known test values; fixtures sit next to their use; scenario tests read top to bottom"
)]
mod db_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use serde_json::Value;
    use sqlx::PgPool;
    use tower::ServiceExt;

    use crate::app::{App, AppState};
    use crate::auth::hash_session_token;
    use crate::auth::oidc::{OidcClient, OidcConfig};
    use crate::data::config::{LineCatalogue, ServiceArguments};
    use crate::data::journeys;

    /// Every `ServiceArguments` field filled with an inert placeholder --
    /// this file's routes don't read `config.lines` at all. Copied from
    /// `crate::routes::train::db_tests::test_app_with_schedule_index`'s
    /// empty-index default (this module has no test needing a non-empty
    /// `schedule_crs_line_index`, so there is no separate
    /// `test_app_with_schedule_index` variant here).
    fn test_app(pool: PgPool) -> App {
        let config = ServiceArguments {
            bind_url: "0.0.0.0:0".to_string(),
            database_url: String::new(),
            migration_database_url: None,
            internal_oauth_issuer_url: "https://example.invalid".to_string(),
            internal_oauth_client_id: "test-internal-oauth-client".to_string(),
            internal_oauth_group_mcp: "srv-ds-mcp".to_string(),
            transit_networks: Vec::new(),
            source_images_file: None,
            admin_group: String::new(),
            sso_issuer_url: "https://example.invalid".to_string(),
            sso_client_id: "test-client".to_string(),
            sso_client_secret: "test-secret".to_string(),
            sso_redirect_url: "https://example.invalid/callback".to_string(),
            sso_post_login_redirect_url: "https://example.invalid/".to_string(),
            session_ttl_days: 14,
            session_max_age_days: 90,
            session_extend_throttle_hours: 24,
            session_recent_login_minutes: 15,
            history_retention_days: 7,
            daily_stats_retention_days: 300,
            half_hourly_stats_retention_hours: 840,
            metrics_enabled: false,
            metrics_port: 9091,
            defaults_file: None,
            lines: LineCatalogue(vec![]),
            vapid_public_key: "test-vapid-public-key".to_string(),
            full_coverage_enabled_default: false,
            schedule_match_interval_secs: 300,
            reconciliation_sweep_interval_secs: 300,
            schedule_enrichment_grace_minutes: 30,
            backlog_match_sweep_interval_secs: 300,
            session_cleanup_interval_secs: 3600,
            background_loops: true,
            past_travel_retention_days: 548,
            regular_journey_retention_days: 0,
            stale_push_subscription_days: 365,
            inactive_account_retention_days: 0,
        };

        std::sync::Arc::new(AppState {
            // Built from the same catalogue the real `AppState::init`
            // builds it from, so a test never gets a matcher that
            // disagrees with its own `config.lines`.
            line_matcher: common::matcher::LineMatcher::new(&config.lines),
            config,
            database: pool,
            oidc: OidcClient::new(OidcConfig {
                issuer_url: "https://example.invalid".to_string(),
                client_id: "test-client".to_string(),
                client_secret: "test-secret".to_string(),
                redirect_url: "https://example.invalid/callback".to_string(),
            })
            .expect("construct placeholder oidc client"),
            internal_oauth_verifier: crate::auth::internal_oauth::ServiceTokenVerifier::new(
                "https://example.invalid".to_string(),
                "test-internal-oauth-client".to_string(),
            )
            .expect("construct placeholder internal-oauth verifier"),
            delegated: std::sync::Arc::default(),
            tfl_arrivals: std::sync::Arc::default(),
            personal_tokens: std::sync::Arc::default(),
            logout_everywhere: crate::auth::logout_everywhere::LogoutEverywhere::default(),
            confirm_lasting_access: false,
            no_trains: std::sync::Arc::default(),
            schedule_crs_line_index: std::collections::HashMap::new(),
        })
    }

    /// The real `journeys::router()`, mounted unprefixed exactly as
    /// `main.rs` does, turned into a `tower::Service` a test can drive with
    /// `.oneshot(..)`.
    fn test_router(app: App) -> axum::Router {
        crate::app::Router::new()
            .merge(super::router())
            .with_state(app)
    }

    /// Seeds a real, resolvable session for `user_id` (creating the user if
    /// it doesn't already exist) and returns the *raw* token -- send it as
    /// `Cookie: distant_signal_session=<raw>`, never the hash `sessions`
    /// actually stores.
    ///
    /// The session row is seeded with a raw, in-line `ON CONFLICT (id) DO
    /// UPDATE` upsert rather than `crate::data::users::insert_session`'s
    /// plain (non-upserting) `INSERT`, mirroring the `users` upsert
    /// immediately above -- deliberately, not by oversight: this helper's
    /// `raw_token` is deterministic per `user_id`
    /// (`test-raw-session-token-for-{user_id}`), unlike a real login's
    /// cryptographically random one, so `insert_session`'s plain `INSERT`
    /// is the right call there (a `sessions.id` primary-key collision on a
    /// random SHA-256 hash is not a real scenario to guard against) but
    /// the wrong one here: a test using this helper that panics before its
    /// own cleanup runs leaves this exact `sessions` row behind, and the
    /// next run's plain `INSERT` then fails with a duplicate-key error on
    /// that same deterministic id, poisoning every subsequent run until
    /// someone truncates the table by hand. Upserting makes this helper
    /// idempotent the same way the `users` insert already is.
    async fn seed_session(pool: &PgPool, user_id: &str) -> String {
        sqlx::query("INSERT INTO users (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING")
            .bind(user_id)
            .bind(user_id)
            .execute(pool)
            .await
            .expect("seed fixture user");

        let raw_token = format!("test-raw-session-token-for-{user_id}");
        sqlx::query(
            "INSERT INTO sessions (id, user_id, refresh_token, created_at, expires_at) \
             VALUES ($1, $2, NULL, NOW(), NOW() + make_interval(days => 14)) \
             ON CONFLICT (id) DO UPDATE SET \
                user_id = EXCLUDED.user_id, created_at = EXCLUDED.created_at, \
                expires_at = EXCLUDED.expires_at",
        )
        .bind(hash_session_token(&raw_token))
        .bind(user_id)
        .execute(pool)
        .await
        .expect("seed fixture session");
        raw_token
    }

    /// Deletes a fixture user and its fixtures -- see this module's own doc
    /// comment above for why this is NOT a byte-for-byte copy of
    /// `routes::train::db_tests::cleanup_user`.
    /// Owns one synthetic far-future `schedule_destination_departures`
    /// day: clears it before the test seeds and again on drop, pass or fail
    /// (DB review 2026-09-27 B1/B3). The candidates search reads the whole
    /// day, so the test must own all of it -- which is only safe because
    /// the date is asserted to be a 2050+ fixture date, never a real one.
    async fn fixture_day_cleanup(
        pool: &PgPool,
        service_date: chrono::NaiveDate,
    ) -> crate::test_support::FixtureCleanup {
        crate::test_support::assert_synthetic_date(service_date);
        crate::test_support::FixtureCleanup::new(
            pool,
            [format!(
                "DELETE FROM schedule_destination_departures WHERE service_date = '{service_date}'"
            )],
        )
        .await
    }

    async fn cleanup_user(pool: &PgPool, user_id: &str) {
        sqlx::query(
            "DELETE FROM journey_legs WHERE journey_id IN \
                (SELECT id FROM journeys WHERE user_id = $1)",
        )
        .bind(user_id)
        .execute(pool)
        .await
        .expect("cleanup fixture journey_legs rows");
        sqlx::query("DELETE FROM journeys WHERE user_id = $1")
            .bind(user_id)
            .execute(pool)
            .await
            .expect("cleanup fixture journeys rows");
        sqlx::query("DELETE FROM train_subscriptions WHERE user_id = $1")
            .bind(user_id)
            .execute(pool)
            .await
            .expect("cleanup fixture tracked_trains rows");
        // `unlisted_links.created_by REFERENCES users(id)` has no `ON
        // DELETE CASCADE` either (same no-cleanup-sweep posture the design
        // doc's §3 accepts for this table generally) -- same problem this
        // function already solves for `journeys`/`journey_legs`/
        // `train_subscriptions` above, extended for Task 2's new share-link
        // tests.
        sqlx::query("DELETE FROM unlisted_links WHERE created_by = $1")
            .bind(user_id)
            .execute(pool)
            .await
            .expect("cleanup fixture unlisted_links rows");
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user_id)
            .execute(pool)
            .await
            .expect("cleanup fixture user");
    }

    async fn connect() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    /// Issues a GET against `router`, optionally with a session cookie, and
    /// returns `(status, parsed JSON body)`. Every route in this file
    /// returns either a JSON object body or a plain-text `(StatusCode,
    /// String)` error body, so wrapping the latter as a JSON string lets
    /// every case share one return shape.
    async fn request(
        router: axum::Router,
        uri: String,
        raw_token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().uri(uri);
        if let Some(token) = raw_token {
            builder = builder.header(header::COOKIE, format!("distant_signal_session={token}"));
        }
        let req = builder.body(Body::empty()).expect("build request");
        let response = router.oneshot(req).await.expect("oneshot request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
        });
        (status, value)
    }

    /// Issues a `POST` with a JSON body against `router`, optionally with a
    /// session cookie -- the write-path counterpart to `request` above
    /// (which only ever issues an empty-body `GET`). Same shared
    /// `(status, parsed body)` return shape, same plain-text-becomes-`Value::String`
    /// handling for a `(StatusCode, String)` error response.
    async fn post_json(
        router: axum::Router,
        uri: String,
        raw_token: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .uri(uri)
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = raw_token {
            builder = builder.header(header::COOKIE, format!("distant_signal_session={token}"));
        }
        let req = builder
            .body(Body::from(
                serde_json::to_vec(&body).expect("serialize request body"),
            ))
            .expect("build request");
        let response = router.oneshot(req).await.expect("oneshot request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
        });
        (status, value)
    }

    /// Issues a `DELETE` against `router`, optionally with a session
    /// cookie -- mirrors `routes::train::db_tests::delete_request` exactly
    /// (same empty-body-becomes-`Value::Null` handling: a success here is
    /// `204 No Content` with no body, so feeding that straight to
    /// `serde_json::from_slice` would fail to parse and mask a real body on
    /// any OTHER status).
    async fn delete_request(
        router: axum::Router,
        uri: String,
        raw_token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method("DELETE").uri(uri);
        if let Some(token) = raw_token {
            builder = builder.header(header::COOKIE, format!("distant_signal_session={token}"));
        }
        let req = builder.body(Body::empty()).expect("build request");
        let response = router.oneshot(req).await.expect("oneshot request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
            })
        };
        (status, value)
    }

    /// DS-534: every journey route takes the opaque id or the legacy
    /// numeric one, responses carry both, and a public id that is unknown,
    /// someone else's or a legacy id nobody owns all answer the same 404.
    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                journey_routes_take_the_public_id -- --ignored --test-threads=1`"]
    async fn journey_routes_take_the_public_id_and_the_legacy_id() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner = "TEST-ROUTE-PUBLIC-ID-OWNER";
        let bystander = "TEST-ROUTE-PUBLIC-ID-BYSTANDER";
        let owner_token = seed_session(&pool, owner).await;
        let bystander_token = seed_session(&pool, bystander).await;
        let router = test_router(test_app(pool.clone()));

        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let public_id = created["journeyPublicId"]
            .as_str()
            .expect("journeyPublicId present")
            .to_string();
        assert!(
            crate::data::journey_public_id::is_public_id(&public_id),
            "{public_id}"
        );

        let (status, by_number) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, by_public) = request(
            router.clone(),
            format!("/Journeys/{public_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(by_number, by_public);
        assert_eq!(by_public["id"], journey_id);
        assert_eq!(by_public["publicId"], public_id.as_str());

        // The list carries both ids too.
        let (status, list) = request(
            router.clone(),
            "/Journeys/mine".to_string(),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list[0]["id"], journey_id);
        assert_eq!(list[0]["publicId"], public_id.as_str());

        // A sub-resource by either id (one that reads nothing outside the
        // journey, so the answer is the id's and not a search's).
        for id in [journey_id.to_string(), public_id.clone()] {
            let (status, _) = request(
                router.clone(),
                format!("/Journeys/{id}/revisions"),
                Some(&owner_token),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "revisions by {id}");
        }

        // 404 uniformity: someone else's journey by either id, a public id
        // no journey has, and a numeric id no journey has.
        let unknown_public = "j_ffffffffffffffffffffffffffffffff";
        let mut denied = Vec::new();
        for (token, id) in [
            (&bystander_token, public_id.clone()),
            (&bystander_token, journey_id.to_string()),
            (&owner_token, unknown_public.to_string()),
            (&owner_token, "999999999".to_string()),
        ] {
            denied.push(request(router.clone(), format!("/Journeys/{id}"), Some(token)).await);
        }
        for answer in &denied {
            assert_eq!(answer.0, StatusCode::NOT_FOUND);
            assert_eq!(answer, &denied[0], "the 404s differ: {denied:?}");
        }

        // A malformed id is still a 400, and an unauthenticated request
        // for a real public id is a 401, not a 404.
        let (status, _) = request(
            router.clone(),
            "/Journeys/j_not-an-id".to_string(),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = request(router.clone(), format!("/Journeys/{public_id}"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Deleting by the public id deletes the journey.
        let (status, _) = delete_request(
            router.clone(),
            format!("/Journeys/{public_id}"),
            Some(&bystander_token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "a bystander cannot delete");
        let (status, _) = delete_request(
            router.clone(),
            format!("/Journeys/{public_id}"),
            Some(&owner_token),
        )
        .await;
        assert!(status.is_success(), "{status}");
        let (status, _) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        cleanup_user(&pool, owner).await;
        cleanup_user(&pool, bystander).await;
    }

    /// DS-534: a leg is named by its `l_` id or its numeric one. The
    /// owner's request reaches the handler's own checks by either form; an
    /// unknown id, someone else's leg and a numeric id nobody owns all
    /// answer the same 404; another kind's id is a 400.
    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                leg_routes_take_the_public_id -- --ignored --test-threads=1`"]
    async fn leg_routes_take_the_public_id_and_the_legacy_id() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner = "TEST-ROUTE-LEG-PUBLIC-ID-OWNER";
        let bystander = "TEST-ROUTE-LEG-PUBLIC-ID-BYSTANDER";
        let owner_token = seed_session(&pool, owner).await;
        let bystander_token = seed_session(&pool, bystander).await;
        let router = test_router(test_app(pool.clone()));

        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let (leg_id, leg_public_id): (i64, String) =
            sqlx::query_as("SELECT id, public_id FROM journey_legs WHERE journey_id = $1")
                .bind(journey_id)
                .fetch_one(&pool)
                .await
                .expect("read the leg");
        assert!(leg_public_id.starts_with("l_"), "{leg_public_id}");
        assert_eq!(leg_public_id.len(), 34);

        // Responses carry the opaque id beside the numeric one.
        assert_eq!(created["legId"], leg_id);
        assert_eq!(created["legPublicId"], leg_public_id.as_str());
        let (status, detail) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail["legs"][0]["id"], leg_id);
        assert_eq!(detail["legs"][0]["publicId"], leg_public_id.as_str());
        assert_eq!(
            detail["legs"][0]["replacesLegPublicIds"],
            serde_json::json!([])
        );
        let (status, list) = request(
            router.clone(),
            "/Journeys/mine".to_string(),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list[0]["legId"], leg_id);
        assert_eq!(list[0]["legPublicId"], leg_public_id.as_str());
        assert!(list[0]["trainSubscriptionPublicId"].is_null());

        // A train that cannot be a train id is refused with a 400 once the
        // handler has found the leg: that is the answer for the owner by
        // either form.
        let body = serde_json::json!({ "trainUid": "!!", "serviceDate": "2026-09-22" });
        for id in [leg_id.to_string(), leg_public_id.clone()] {
            let (status, answer) = post_json(
                router.clone(),
                format!("/Journeys/{journey_id}/legs/{id}/train"),
                Some(&owner_token),
                body.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{id}: {answer:?}");
        }

        let mut denied = Vec::new();
        for (token, id) in [
            (&bystander_token, leg_public_id.clone()),
            (&bystander_token, leg_id.to_string()),
            (
                &owner_token,
                "l_ffffffffffffffffffffffffffffffff".to_string(),
            ),
            (&owner_token, "999999999".to_string()),
        ] {
            denied.push(
                post_json(
                    router.clone(),
                    format!("/Journeys/{journey_id}/legs/{id}/train"),
                    Some(token),
                    body.clone(),
                )
                .await,
            );
        }
        for answer in &denied {
            assert_eq!(answer.0, StatusCode::NOT_FOUND, "{denied:?}");
            assert_eq!(answer, &denied[0], "the 404s differ: {denied:?}");
        }

        // Another kind's public id, or garbage, is a 400.
        for id in ["t_0123456789abcdef0123456789abcdef", "l_not-an-id"] {
            let (status, _) = post_json(
                router.clone(),
                format!("/Journeys/{journey_id}/legs/{id}/train"),
                Some(&owner_token),
                body.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{id}");
        }

        cleanup_user(&pool, owner).await;
        cleanup_user(&pool, bystander).await;
    }

    #[test]
    fn router_builds_without_panicking() {
        let _ = super::router();
    }

    /// Regression coverage for the flakiness this module's `seed_session`
    /// used to have: a plain, non-upserting `INSERT` into `sessions` on a
    /// deterministic (`user_id`-derived) token. If a test using this helper
    /// panicked before its own `cleanup_user` ran, the next run reusing the
    /// same `user_id` -- same real scenario as re-running this test suite
    /// locally after an earlier failure -- hit a duplicate-key error on
    /// `sessions`' `id` primary key. Simulated directly here rather than
    /// actually panicking a test: call `seed_session` twice back-to-back
    /// for the SAME `user_id` with no `cleanup_user` in between, exactly
    /// the leftover-row state a panicked prior run would leave. Before the
    /// upsert fix, the second call panicked (`.expect("seed fixture
    /// session")` on the duplicate-key error); with it, both calls succeed.
    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                seed_session_survives_a_stale_row_left_by_a_panicked_prior_run \
                -- --ignored --test-threads=1`"]
    async fn seed_session_survives_a_stale_row_left_by_a_panicked_prior_run() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let user_id = "TEST-JOURNEYS-SEED-SESSION-STALE-ROW-PROBE";

        // First "run": seeds the user and session rows, then -- unlike
        // every other test in this module -- deliberately skips
        // `cleanup_user`, standing in for a test that panicked mid-run
        // before its own cleanup executed.
        let first_token = seed_session(&pool, user_id).await;

        // Second "run" reusing the exact same `user_id`: must succeed, not
        // panic on a duplicate-key violation against the row the "first
        // run" left behind.
        let second_token = seed_session(&pool, user_id).await;
        assert_eq!(
            first_token, second_token,
            "the raw token is derived deterministically from user_id, so both calls must \
             produce the identical raw token"
        );

        // Confirms the upsert didn't just silently swallow the row: the
        // session this second call wrote is still genuinely resolvable.
        let router = test_router(test_app(pool.clone()));
        let (status, _) = request(router, "/Journeys/mine".to_string(), Some(&second_token)).await;
        assert_eq!(status, StatusCode::OK);

        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                post_journey -- --ignored --test-threads=1`"]
    // 2026-09 Signal Box Audit Low finding regression: `POST /Journeys`'s
    // `customName` used to be written straight through with no trim or
    // length cap, unlike every other custom-name write path in this
    // codebase. An over-length name must 400, matching
    // `train_tracking::validate_custom_name`'s own message, not persist a
    // multi-megabyte string a group member would later have echoed to
    // them.
    async fn post_journey_rejects_an_overlong_custom_name() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CREATE-LONG-NAME").await;
        let router = test_router(test_app(pool.clone()));

        let overlong_name = "a".repeat(common::CUSTOM_NAME_MAX_LENGTH + 1);
        let (status, body) = post_json(
            router,
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "customName": overlong_name,
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body:?}");

        cleanup_user(&pool, "TEST-ROUTE-CREATE-LONG-NAME").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                post_journey -- --ignored --test-threads=1`"]
    // 2026-09 Signal Box Audit Low finding regression: a whitespace-only
    // `customName` must clear to `null`, exactly like
    // `train_tracking::validate_custom_name`'s established "blank clears
    // the name" behavior elsewhere -- not persist a whitespace-only
    // leftover string.
    async fn post_journey_trims_a_whitespace_only_custom_name_to_null() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CREATE-BLANK-NAME").await;
        let router = test_router(test_app(pool.clone()));

        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "customName": "   ",
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, detail) =
            request(router, format!("/Journeys/{journey_id}"), Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            detail["customName"].is_null(),
            "a whitespace-only custom name must be stored as null, not persisted verbatim: \
             {detail:?}"
        );

        cleanup_user(&pool, "TEST-ROUTE-CREATE-BLANK-NAME").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_leg_candidates -- --ignored --test-threads=1`"]
    async fn get_leg_candidates_a_non_owner_gets_404() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-CANDIDATES-OWNER").await;
        let bystander_token = seed_session(&pool, "TEST-ROUTE-CANDIDATES-BYSTANDER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        let (status, _) = request(
            router,
            format!("/Journeys/{journey_id}/legs/{leg_id}/candidates"),
            Some(&bystander_token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        cleanup_user(&pool, "TEST-ROUTE-CANDIDATES-OWNER").await;
        cleanup_user(&pool, "TEST-ROUTE-CANDIDATES-BYSTANDER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_leg_candidates -- --ignored --test-threads=1`"]
    async fn get_leg_candidates_rejects_an_unrecognized_query_parameter_instead_of_silently_ignoring_it()
     {
        // Mirrors `routes::trains::trains_search_rejects_an_unrecognized_query_parameter_instead_of_silently_ignoring_it`
        // exactly, for `CandidatesParams`'s own `#[serde(deny_unknown_fields)]`:
        // without it, axum's `Query` extractor would silently drop a
        // parameter name it doesn't recognize -- most plausibly
        // `?operators=SW` (plural), a genuinely likely typo against this
        // struct's own `operator` field name and the `incidents` table's
        // `operators` column name -- producing a 200 with every candidate
        // unfiltered instead of a 400 naming the mistake.
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CANDIDATES-BAD-PARAM").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        let (status, body) = request(
            router,
            format!("/Journeys/{journey_id}/legs/{leg_id}/candidates?bogus_param=1"),
            Some(&token),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "an unrecognized query parameter name must 400, not silently no-op: {body:?}"
        );
        assert!(
            body.as_str()
                .is_some_and(|body| body.contains("bogus_param")),
            "the 400 body should name the offending parameter: {body:?}"
        );

        cleanup_user(&pool, "TEST-ROUTE-CANDIDATES-BAD-PARAM").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                post_leg_train -- --ignored --test-threads=1`"]
    async fn post_leg_train_commits_a_first_pick_then_a_change_train_repick() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-MATCH-LEG").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({ "trainUid": "A11111", "serviceDate": "2026-09-22" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "first pick: {body:?}");
        let first_tracking_id = body["trackingId"].as_i64().expect("trackingId present");

        let (status, body) = post_json(
            router,
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({ "trainUid": "A22222", "serviceDate": "2026-09-22" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "change train: {body:?}");
        let second_tracking_id = body["trackingId"].as_i64().expect("trackingId present");
        assert_ne!(first_tracking_id, second_tracking_id);

        cleanup_user(&pool, "TEST-ROUTE-MATCH-LEG").await;
    }

    /// "Edit search" on a journey leg: the candidates route runs an edited
    /// search without saving it, and the pick saves it with the train, in
    /// place on the same leg. An invalid edited search changes nothing.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                post_leg_train_saves_an_edited_search -- --ignored --test-threads=1`"]
    async fn post_leg_train_saves_an_edited_search_with_the_pick() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-EDIT-SEARCH").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");
        let candidates = format!("/Journeys/{journey_id}/legs/{leg_id}/candidates");

        // An edited search needs its route and date together, and valid times.
        let (status, body) = request(
            router.clone(),
            format!("{candidates}?origin=WOK&departAfter=09:00"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        let (status, body) = request(
            router.clone(),
            format!(
                "{candidates}?origin=WOK&destination=BSK&serviceDate=2026-09-23&departAfter=9am"
            ),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        // No time at all is refused, as when adding a window leg.
        let (status, body) = request(
            router.clone(),
            format!("{candidates}?origin=WOK&destination=BSK&serviceDate=2026-09-23"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");

        // A pick with an invalid search is refused and saves nothing.
        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({
                "trainUid": "A11111",
                "serviceDate": "2026-09-23",
                "search": { "originCrs": "WOK", "destinationCrs": "BSK" }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        let (_, detail) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        let leg = &detail["legs"][0];
        assert_eq!(leg["originCrs"], "WAT", "{detail:?}");
        assert!(leg["trackedTrainState"].is_null(), "{detail:?}");

        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({
                "trainUid": "A11111",
                "serviceDate": "2026-09-23",
                "search": {
                    "originCrs": "wok",
                    "destinationCrs": "BSK",
                    "arriveWindow": { "after": "09:15", "before": "10:30" }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "pick with search: {body:?}");

        let (_, detail) = request(router, format!("/Journeys/{journey_id}"), Some(&token)).await;
        let legs = detail["legs"].as_array().expect("legs");
        assert_eq!(legs.len(), 1, "the same leg, not a new one: {detail:?}");
        let leg = &legs[0];
        assert_eq!(leg["id"], leg_id);
        assert_eq!(leg["originCrs"], "WOK", "{detail:?}");
        assert_eq!(leg["destinationCrs"], "BSK", "{detail:?}");
        assert_eq!(leg["serviceDate"], "2026-09-23", "{detail:?}");
        assert!(leg["departAfter"].is_null(), "{detail:?}");
        assert!(leg["departBefore"].is_null(), "{detail:?}");
        assert!(
            leg["arriveAfter"]
                .as_str()
                .is_some_and(|t| t.starts_with("09:15")),
            "{detail:?}"
        );
        assert!(
            leg["arriveBefore"]
                .as_str()
                .is_some_and(|t| t.starts_with("10:30")),
            "{detail:?}"
        );
        assert_eq!(leg["windowSearched"], true, "{detail:?}");
        assert!(!leg["trackedTrainState"].is_null(), "{detail:?}");

        cleanup_user(&pool, "TEST-ROUTE-EDIT-SEARCH").await;
    }

    /// Mid-journey phase 0: "Change train" works on a leg that was never
    /// window-searched (here an "I know the train" leg). The page sends a
    /// search prefilled from the leg; the candidates route takes it and the
    /// pick saves it with the new train, on the same leg.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                change_train_on_a_known_train_leg -- --ignored --test-threads=1`"]
    async fn change_train_on_a_known_train_leg_searches_and_picks_in_place() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CHANGE-KNOWN").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "A44445", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");
        let (_, detail) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        assert_eq!(detail["legs"][0]["windowSearched"], false, "{detail:?}");

        let (status, body) = request(
            router.clone(),
            format!(
                "/Journeys/{journey_id}/legs/{leg_id}/candidates\
                 ?origin=WAT&destination=RDG&serviceDate=2026-09-22&departAfter=08:00"
            ),
            Some(&token),
        )
        .await;
        // Searched (an empty fixture day may have no schedule: 404), never
        // refused for the kind of leg it is.
        assert!(
            status == StatusCode::OK || status == StatusCode::NOT_FOUND,
            "{status}: {body:?}"
        );

        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({
                "trainUid": "A44446",
                "serviceDate": "2026-09-22",
                "search": {
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "departWindow": { "after": "08:00" }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "change train: {body:?}");

        let (_, detail) = request(router, format!("/Journeys/{journey_id}"), Some(&token)).await;
        let leg = &detail["legs"][0];
        assert_eq!(leg["id"], leg_id, "{detail:?}");
        assert_eq!(leg["trackedTrainState"]["trainUid"], "A44446", "{detail:?}");
        assert_eq!(leg["windowSearched"], true, "{detail:?}");

        cleanup_user(&pool, "TEST-ROUTE-CHANGE-KNOWN").await;
    }

    /// `connection` on `GET /Journeys/{id}`: `null` on the first leg, an
    /// object on every later one -- here `unknown`, as neither fixture
    /// train has a timetable to judge the change by.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_serves_a_connection -- --ignored --test-threads=1`"]
    async fn get_journey_serves_a_connection_on_every_leg_after_the_first() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CONNECTION").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "A44447", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs"),
            Some(&token),
            serde_json::json!({
                "mode": "knownTrain",
                "trainUid": "A44448",
                "serviceDate": "2026-09-22"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "add leg: {body:?}");

        let (status, detail) =
            request(router, format!("/Journeys/{journey_id}"), Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{detail:?}");
        let legs = detail["legs"].as_array().expect("legs");
        assert_eq!(legs.len(), 2);
        assert!(legs[0]["connection"].is_null(), "{detail:?}");
        assert!(
            legs[0]
                .as_object()
                .is_some_and(|leg| leg.contains_key("connection")),
            "the first leg says null, not absent: {detail:?}"
        );
        assert_eq!(legs[1]["connection"]["state"], "unknown", "{detail:?}");
        assert!(legs[1]["connection"]["gapMinutes"].is_null(), "{detail:?}");

        cleanup_user(&pool, "TEST-ROUTE-CONNECTION").await;
    }

    /// Signal Box Audit 2026-09-25 Low finding #1: before
    /// `journeys::validate_train_uid` existed, `post_leg_train` fed a bare
    /// caller-typed `trainUid` straight into `trains::find_or_create_train`,
    /// which unconditionally upserts into the GLOBAL, shared `trains`
    /// table -- any authenticated caller could mint unlimited garbage rows
    /// there with arbitrary strings. This pins down that a malformed
    /// `trainUid` now gets a clean `400` instead, and that no `trains` row
    /// was minted for it.
    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                post_leg_train_rejects_a_malformed_train_uid -- --ignored --test-threads=1`"]
    async fn post_leg_train_rejects_a_malformed_train_uid() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-MATCH-LEG-BAD-UID").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        let garbage_uid = "x".repeat(4096);
        let (status, body) = post_json(
            router,
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({ "trainUid": garbage_uid, "serviceDate": "2026-09-22" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "malformed uid: {body:?}");

        let minted: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM trains WHERE train_uid = $1")
            .bind(&garbage_uid)
            .fetch_one(&pool)
            .await
            .expect("count trains rows for the garbage uid");
        assert_eq!(
            minted.0, 0,
            "a rejected trainUid must never reach the shared `trains` table"
        );

        cleanup_user(&pool, "TEST-ROUTE-MATCH-LEG-BAD-UID").await;
    }

    /// Signal Box Audit 2026-09-25 Low finding #1's sibling coverage for
    /// journey/leg CREATION (`post_leg_train_rejects_a_malformed_train_uid`
    /// above only covers the "change train" route): `POST /Journeys`'s
    /// `knownTrain` mode must reject a malformed `trainUid` too, before it
    /// ever reaches `trains::find_or_create_train`'s upsert into the
    /// shared `trains` table.
    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                post_journey_known_train_rejects_a_malformed_train_uid -- --ignored \
                --test-threads=1`"]
    async fn post_journey_known_train_rejects_a_malformed_train_uid() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CREATE-BAD-UID").await;
        let router = test_router(test_app(pool.clone()));

        let garbage_uid = "'; DROP TABLE trains; --";
        let (status, body) = post_json(
            router,
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "knownTrain",
                    "trainUid": garbage_uid,
                    "serviceDate": "2026-09-22"
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "malformed uid: {body:?}");

        let minted: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM trains WHERE train_uid = $1")
            .bind(garbage_uid)
            .fetch_one(&pool)
            .await
            .expect("count trains rows for the garbage uid");
        assert_eq!(
            minted.0, 0,
            "a rejected trainUid must never reach the shared `trains` table"
        );

        cleanup_user(&pool, "TEST-ROUTE-CREATE-BAD-UID").await;
    }

    /// Low finding #2 (2026-09-25 review): before `post_journey` validated
    /// `customName` at all, a multi-KB name reached
    /// `create_journey_with_known_train_leg` unchanged and would have been
    /// stored and rendered to every group member this journey is ever
    /// shared with. Pins down that the same `common::CUSTOM_NAME_MAX_LENGTH`
    /// cap every other `custom_name` write path in this codebase already
    /// enforces (`train_tracking::validate_custom_name`) is now applied to
    /// journey creation too.
    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                post_journey_rejects_an_oversized_custom_name -- --ignored --test-threads=1`"]
    async fn post_journey_rejects_an_oversized_custom_name() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CREATE-LONG-NAME").await;
        let router = test_router(test_app(pool.clone()));

        let oversized_name = "a".repeat(common::CUSTOM_NAME_MAX_LENGTH + 1);
        let (status, body) = post_json(
            router,
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "customName": oversized_name,
                "leg": {
                    "mode": "knownTrain",
                    "trainUid": "LONGNM",
                    "serviceDate": "2026-09-22"
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "oversized name: {body:?}");

        cleanup_user(&pool, "TEST-ROUTE-CREATE-LONG-NAME").await;
    }

    /// End-to-end coverage for "Change train" (item 6 of the 2026-09-22 UX
    /// review's fix-cycle follow-up): a leg that has BOTH a persisted
    /// search window AND a currently-matched train -- the exact state
    /// `JourneyLegCard.tsx` gates its "Change train" button on
    /// (`hasWindow && isOwner`, rendered only in the MATCHED branch). No
    /// existing test covered this combination: `post_leg_train_commits_a_first_pick_then_a_change_train_repick`
    /// above re-picks a train but never calls `GET .../candidates` at all
    /// (it re-posts a fabricated train UID directly, skipping the button's
    /// own first step), and `get_leg_candidates_a_non_owner_gets_404`
    /// calls `GET .../candidates` but on a leg that is never matched --
    /// a different code path (an OPEN leg's card has no "Change train"
    /// button at all, see that component's own doc comment). This test
    /// walks the real sequence a click on the button performs: create a
    /// windowed leg, commit a first pick (now matched AND windowed),
    /// re-fetch candidates -- proving `get_leg_candidates` is NOT gated on
    /// match state, only on the leg's own persisted origin/destination/
    /// window -- then commit a second pick from that list and confirm
    /// `train_subscription_id` actually moved in the database, not just in
    /// the response body.
    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                change_train_end_to_end -- --ignored --test-threads=1`"]
    async fn change_train_end_to_end_candidates_stay_window_scoped_on_an_already_matched_leg() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CHANGE-TRAIN-E2E").await;
        let router = test_router(test_app(pool.clone()));

        // A deliberately far-future, deliberately unrealistic fixture date
        // -- mirrors `data::queries::db_tests::fixture_date_feb`'s own 2099
        // convention -- so this test's own `schedule_destination_departures`
        // rows can never collide with real preview/production data sharing
        // this database (this repository's own live preview instance and
        // other agents' test runs included).
        let service_date =
            chrono::NaiveDate::from_ymd_opt(2099, 4, 17).expect("valid fixture date");
        let _day = fixture_day_cleanup(&pool, service_date).await;
        // The tracking horizon (28 days) is relative to London's today, so
        // pin today to the day before the synthetic date: the window leg
        // and its picks below are then inside it.
        let _now = crate::routes::pin_london_now_for_tests(
            (service_date - chrono::Duration::days(1))
                .and_hms_opt(12, 0, 0)
                .expect("valid time")
                .and_utc(),
        );

        // Two real WAT -> RDG candidates within the leg's own persisted
        // window (08:00-11:00): CTCHG1 (the first pick) and
        // CTCHG2 (what "Change train" re-picks). This is the table
        // `GET .../candidates` actually reads
        // (`queries::search_journey_leg_candidates`) -- unlike
        // `post_leg_train`, which never touches it, so the sibling test
        // above (fabricated "A11111"/"A22222" UIDs) never exercises the
        // candidates-list route at all. Each train needs two rows: its own
        // departure from WAT, and its own arrival/departure record at its
        // destination RDG -- same two-row-per-train shape
        // `search_journey_leg_candidates_enforces_ordering_for_different_stations`
        // (`data/queries.rs`) already establishes for this table.
        fn candidate_rows(
            train_uid: &str,
            service_date: chrono::NaiveDate,
            departs: chrono::NaiveTime,
            arrives: chrono::NaiveTime,
        ) -> Vec<crate::data::queries::ScheduleDestinationDeparturesRow> {
            vec![
                crate::data::queries::ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "RDG".to_string(),
                    scheduled: departs,
                    day_offset: 0,
                    train_uid: train_uid.to_string(),
                    origin_crs: "WAT".to_string(),
                    true_origin_crs: None,
                    calling_point_arrival: None,
                    destination_arrival: Some(arrives),
                    destination_arrival_day_offset: 0,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                },
                crate::data::queries::ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "RDG".to_string(),
                    scheduled: arrives,
                    day_offset: 0,
                    train_uid: train_uid.to_string(),
                    origin_crs: "RDG".to_string(),
                    true_origin_crs: None,
                    calling_point_arrival: None,
                    destination_arrival: Some(arrives),
                    destination_arrival_day_offset: 0,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                },
            ]
        }
        let mut rows = candidate_rows(
            "CTCHG1",
            service_date,
            chrono::NaiveTime::from_hms_opt(9, 0, 0).expect("valid time"),
            chrono::NaiveTime::from_hms_opt(9, 30, 0).expect("valid time"),
        );
        rows.extend(candidate_rows(
            "CTCHG2",
            service_date,
            chrono::NaiveTime::from_hms_opt(10, 0, 0).expect("valid time"),
            chrono::NaiveTime::from_hms_opt(10, 30, 0).expect("valid time"),
        ));
        crate::data::queries::upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed fixture schedule_destination_departures rows");

        // Create the window-mode leg -- the same persisted window
        // (`departAfter`/`departBefore`) `JourneyLegCard.tsx`'s `hasWindow`
        // check reads.
        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": service_date.to_string(),
                    "departWindow": { "after": "08:00:00", "before": "11:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        // First pick -- the leg is now MATCHED (`trainSubscriptionId` set)
        // while STILL carrying its window: exactly the combination
        // `JourneyLegCard.tsx` renders a "Change train" button for, and the
        // one gap this whole test exists to close.
        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({ "trainUid": "CTCHG1", "serviceDate": service_date.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "first pick: {body:?}");
        let first_tracking_id = body["trackingId"].as_i64().expect("trackingId present");

        // The button's own first step: `GET .../candidates` on this
        // now-MATCHED, still-windowed leg. `get_leg_candidates` reads the
        // leg's persisted origin/destination/window fields, never its
        // match state -- this proves that in practice, not just by reading
        // the handler.
        let (status, body) = request(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/candidates"),
            Some(&token),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "candidates on a matched leg: {body:?}"
        );
        let uids: Vec<&str> = body["results"]
            .as_array()
            .expect("results is an array")
            .iter()
            .map(|r| r["uid"].as_str().expect("uid present"))
            .collect();
        assert!(
            uids.contains(&"CTCHG1") && uids.contains(&"CTCHG2"),
            "candidates must stay scoped to the leg's own persisted window on a matched leg too: {uids:?}"
        );

        // Picking a new candidate from that list -- the re-pick step
        // "Change train" performs, through the exact same commit route as
        // the first pick (`post_leg_train`'s own doc comment: "the SAME
        // route handles a leg's first pick ... and any later 'Change
        // train' re-pick").
        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({ "trainUid": "CTCHG2", "serviceDate": service_date.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "change train: {body:?}");
        let second_tracking_id = body["trackingId"].as_i64().expect("trackingId present");
        assert_ne!(first_tracking_id, second_tracking_id);

        // The leg's own `train_subscription_id` actually moved to the new
        // pick in the database, not just in the response body.
        let (train_subscription_id,): (Option<i64>,) =
            sqlx::query_as("SELECT train_subscription_id FROM journey_legs WHERE id = $1")
                .bind(leg_id)
                .fetch_one(&pool)
                .await
                .expect("read leg train_subscription_id");
        assert_eq!(train_subscription_id, Some(second_tracking_id));

        cleanup_user(&pool, "TEST-ROUTE-CHANGE-TRAIN-E2E").await;
    }

    /// End-to-end coverage for the `?operator=` query parameter on
    /// `GET .../candidates` (2026-09-24 journey-leg-operator-filter plan,
    /// Task 6): two real candidates in the same window, on two different
    /// operators, and a request naming only one of them must return only
    /// that one -- proving the filter is actually wired from the route's
    /// query string through `search_journey_leg_candidates`'s `operators`
    /// parameter to the real `operator_atoc` column over real HTTP, not
    /// just at the unit level (`render.rs`'s own
    /// `calling_point_departure_json_renders_the_operator_atoc_code_as_operator`
    /// covers the JSON shape in isolation; this test covers the filter
    /// itself). Reuses the same two-row-per-train
    /// `schedule_destination_departures` fixture shape as
    /// `change_train_end_to_end_candidates_stay_window_scoped_on_an_already_matched_leg`
    /// above, with `operator_atoc` now set per train instead of `None`.
    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_leg_candidates -- --ignored --test-threads=1`"]
    async fn get_leg_candidates_operator_filter_narrows_results_over_http() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CANDIDATES-OPERATOR").await;
        let router = test_router(test_app(pool.clone()));

        // A deliberately far-future, deliberately unrealistic fixture date
        // -- same convention as the `change_train_end_to_end` test above --
        // so this test's own rows can never collide with real data sharing
        // this database.
        let service_date =
            chrono::NaiveDate::from_ymd_opt(2099, 5, 21).expect("valid fixture date");
        let _day = fixture_day_cleanup(&pool, service_date).await;
        // The tracking horizon (28 days) is relative to London's today, so
        // pin today to the day before the synthetic date: the window leg
        // and its picks below are then inside it.
        let _now = crate::routes::pin_london_now_for_tests(
            (service_date - chrono::Duration::days(1))
                .and_hms_opt(12, 0, 0)
                .expect("valid time")
                .and_utc(),
        );

        fn candidate_rows(
            train_uid: &str,
            operator_atoc: Option<&str>,
            service_date: chrono::NaiveDate,
            departs: chrono::NaiveTime,
            arrives: chrono::NaiveTime,
        ) -> Vec<crate::data::queries::ScheduleDestinationDeparturesRow> {
            vec![
                crate::data::queries::ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "RDG".to_string(),
                    scheduled: departs,
                    day_offset: 0,
                    train_uid: train_uid.to_string(),
                    origin_crs: "WAT".to_string(),
                    true_origin_crs: None,
                    calling_point_arrival: None,
                    destination_arrival: Some(arrives),
                    destination_arrival_day_offset: 0,
                    operator_atoc: operator_atoc.map(str::to_string),
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                },
                crate::data::queries::ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "RDG".to_string(),
                    scheduled: arrives,
                    day_offset: 0,
                    train_uid: train_uid.to_string(),
                    origin_crs: "RDG".to_string(),
                    true_origin_crs: None,
                    calling_point_arrival: None,
                    destination_arrival: Some(arrives),
                    destination_arrival_day_offset: 0,
                    operator_atoc: operator_atoc.map(str::to_string),
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                },
            ]
        }
        let mut rows = candidate_rows(
            "OP-FILTER-SW",
            Some("SW"),
            service_date,
            chrono::NaiveTime::from_hms_opt(9, 0, 0).expect("valid time"),
            chrono::NaiveTime::from_hms_opt(9, 30, 0).expect("valid time"),
        );
        rows.extend(candidate_rows(
            "OP-FILTER-VT",
            Some("VT"),
            service_date,
            chrono::NaiveTime::from_hms_opt(10, 0, 0).expect("valid time"),
            chrono::NaiveTime::from_hms_opt(10, 30, 0).expect("valid time"),
        ));
        crate::data::queries::upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed fixture schedule_destination_departures rows");

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": service_date.to_string(),
                    "departWindow": { "after": "08:00:00", "before": "11:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        // Unfiltered first: both operators' candidates are in the window,
        // so both must appear -- otherwise a narrowed result below would
        // be meaningless (it could just as easily mean the fixture is
        // broken rather than the filter working).
        let (status, body) = request(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/candidates"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unfiltered candidates: {body:?}");
        let uids: Vec<&str> = body["results"]
            .as_array()
            .expect("results is an array")
            .iter()
            .map(|r| r["uid"].as_str().expect("uid present"))
            .collect();
        assert!(
            uids.contains(&"OP-FILTER-SW") && uids.contains(&"OP-FILTER-VT"),
            "fixture sanity check: both operators' candidates must appear unfiltered: {uids:?}"
        );

        // Filtered: `?operator=SW` must return ONLY the SW train, and its
        // rendered `operator` field must actually say `"SW"` -- proving
        // the filter reaches the real `operator_atoc` column, not just
        // that it drops the other row for some unrelated reason.
        let (status, body) = request(
            router,
            format!("/Journeys/{journey_id}/legs/{leg_id}/candidates?operator=SW"),
            Some(&token),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "operator-filtered candidates: {body:?}"
        );
        let results = body["results"].as_array().expect("results is an array");
        let uids: Vec<&str> = results
            .iter()
            .map(|r| r["uid"].as_str().expect("uid present"))
            .collect();
        assert_eq!(
            uids,
            vec!["OP-FILTER-SW"],
            "?operator=SW must narrow to only the SW-operated candidate: {uids:?}"
        );
        assert_eq!(results[0]["operator"], "SW");

        cleanup_user(&pool, "TEST-ROUTE-CANDIDATES-OPERATOR").await;
    }

    /// `?earlier=N` (2026-11-18): the trains just before the search's
    /// earliest departure, as `earlier`, in departure order. Planning
    /// ahead (a future day) offers all of them; today, only those not yet
    /// gone; after another leg, only those leaving once the traveller is
    /// ready for them. Absent without the parameter, and never on a
    /// later page.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_leg_candidates_earlier -- --ignored --test-threads=1`"]
    async fn get_leg_candidates_earlier_offers_the_trains_just_before_the_window() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CANDIDATES-EARLIER").await;
        let router = test_router(test_app(pool.clone()));
        let service_date =
            chrono::NaiveDate::from_ymd_opt(2099, 5, 22).expect("valid fixture date");
        let _day = fixture_day_cleanup(&pool, service_date).await;
        // The day before: the traveller is planning ahead.
        let _now = crate::routes::pin_london_now_for_tests(
            (service_date - chrono::Duration::days(1))
                .and_hms_opt(12, 0, 0)
                .expect("valid time")
                .and_utc(),
        );

        let hm = |h, m| chrono::NaiveTime::from_hms_opt(h, m, 0).expect("valid time");
        // (uid, operator, departs WAT, arrives RDG): three before 08:00,
        // one at it, one after.
        let trains = [
            ("LGE0700", "SW", hm(7, 0), hm(7, 30)),
            ("LGE0720", "SW", hm(7, 20), hm(7, 50)),
            ("LGE0740", "VT", hm(7, 40), hm(8, 10)),
            ("LGE0800", "SW", hm(8, 0), hm(8, 30)),
            ("LGE0900", "SW", hm(9, 0), hm(9, 30)),
        ];
        let mut rows = Vec::new();
        for (uid, operator, departs, arrives) in trains {
            for (origin, scheduled) in [("WAT", departs), ("RDG", arrives)] {
                rows.push(crate::data::queries::ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "RDG".to_string(),
                    scheduled,
                    day_offset: 0,
                    train_uid: uid.to_string(),
                    origin_crs: origin.to_string(),
                    true_origin_crs: Some("WAT".to_string()),
                    calling_point_arrival: None,
                    destination_arrival: Some(arrives),
                    destination_arrival_day_offset: 0,
                    operator_atoc: Some(operator.to_string()),
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                });
            }
        }
        crate::data::queries::upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed fixture schedule_destination_departures rows");

        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": service_date.to_string(),
                    "departWindow": { "after": "08:00:00", "before": "09:30:00" }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "create: {created:?}");
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        let uids = |rows: &Value| -> Vec<String> {
            rows.as_array()
                .expect("an array of candidates")
                .iter()
                .map(|r| r["uid"].as_str().expect("uid present").to_string())
                .collect()
        };
        let candidates = |query: &str| {
            let router = router.clone();
            let uri = format!("/Journeys/{journey_id}/legs/{leg_id}/candidates{query}");
            let token = token.clone();
            async move { request(router, uri, Some(&token)).await }
        };

        // Without the parameter: the window alone, no `earlier` key.
        let (status, body) = candidates("").await;
        assert_eq!(status, StatusCode::OK, "plain: {body:?}");
        assert_eq!(uids(&body["results"]), ["LGE0800", "LGE0900"]);
        assert!(
            body.get("earlier").is_none(),
            "an old caller's response is unchanged: {body:?}"
        );

        // Planning ahead: the two nearest the window, earliest first.
        let (status, body) = candidates("?earlier=2").await;
        assert_eq!(status, StatusCode::OK, "earlier=2: {body:?}");
        assert_eq!(uids(&body["results"]), ["LGE0800", "LGE0900"]);
        assert_eq!(uids(&body["earlier"]), ["LGE0720", "LGE0740"]);
        assert_eq!(body["earlier"][0]["scheduled"], "07:20");

        // More than exist is every one there is; the same filters apply.
        let (_, body) = candidates("?earlier=9").await;
        assert_eq!(uids(&body["earlier"]), ["LGE0700", "LGE0720", "LGE0740"]);
        let (_, body) = candidates("?earlier=9&operator=SW").await;
        assert_eq!(uids(&body["earlier"]), ["LGE0700", "LGE0720"]);

        // Not a number is a 400; `0` is none.
        let (status, _) = candidates("?earlier=lots").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (_, body) = candidates("?earlier=0").await;
        assert!(body.get("earlier").is_none(), "earlier=0: {body:?}");

        // A later page never repeats them.
        let (_, first) = candidates("?limit=1&earlier=2").await;
        let cursor = first["nextCursor"].as_str().expect("a second page");
        let (_, second) = candidates(&format!("?limit=1&earlier=2&after={cursor}")).await;
        assert!(second.get("earlier").is_none(), "page 2: {second:?}");

        // Today, 07:30 in London (BST is UTC+1): 07:00 and 07:20 are gone.
        let _today = crate::routes::pin_london_now_for_tests(
            service_date
                .and_hms_opt(6, 30, 0)
                .expect("valid time")
                .and_utc(),
        );
        let (_, body) = candidates("?earlier=9").await;
        assert_eq!(
            uids(&body["earlier"]),
            ["LGE0740"],
            "only what has not left"
        );

        // After 07:40, nothing before 08:00 can still be caught.
        let _later = crate::routes::pin_london_now_for_tests(
            service_date
                .and_hms_opt(6, 45, 0)
                .expect("valid time")
                .and_utc(),
        );
        let (_, body) = candidates("?earlier=9").await;
        assert!(body.get("earlier").is_none(), "all gone: {body:?}");

        // A past day has none.
        let _next_day = crate::routes::pin_london_now_for_tests(
            (service_date + chrono::Duration::days(1))
                .and_hms_opt(12, 0, 0)
                .expect("valid time")
                .and_utc(),
        );
        let (_, body) = candidates("?earlier=9").await;
        assert!(body.get("earlier").is_none(), "a past day: {body:?}");

        cleanup_user(&pool, "TEST-ROUTE-CANDIDATES-EARLIER").await;
    }

    /// Candidates run in train-day order: a departure after the service
    /// date's midnight (`dayOffset` 1) comes after every departure on its own
    /// day, a later page carries on into it, and a time bound is a bound on
    /// the day itself.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_leg_candidates_run_past_midnight -- --ignored --test-threads=1`"]
    async fn get_leg_candidates_run_past_midnight_in_train_day_order() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CANDIDATES-MIDNIGHT").await;
        let router = test_router(test_app(pool.clone()));
        let service_date =
            chrono::NaiveDate::from_ymd_opt(2099, 6, 12).expect("valid fixture date");
        let _day = fixture_day_cleanup(&pool, service_date).await;
        let _now = crate::routes::pin_london_now_for_tests(
            (service_date - chrono::Duration::days(1))
                .and_hms_opt(12, 0, 0)
                .expect("valid time")
                .and_utc(),
        );

        let hm = |h, m| chrono::NaiveTime::from_hms_opt(h, m, 0).expect("valid time");
        // (uid, departs WAT, day offset, arrives RDG, its day offset): one
        // at 00:20 on the day itself (sorts first), two late that evening,
        // and three after midnight (00:10, 03:30 and 04:30).
        let trains = [
            ("MID0020", hm(0, 20), 0, hm(0, 50), 0),
            ("MID2330", hm(23, 30), 0, hm(23, 59), 0),
            ("MID2350", hm(23, 50), 0, hm(0, 20), 1),
            ("MID0010", hm(0, 10), 1, hm(0, 40), 1),
            ("MID0330", hm(3, 30), 1, hm(4, 0), 1),
            ("MID0430", hm(4, 30), 1, hm(5, 0), 1),
        ];
        let mut rows = Vec::new();
        for (uid, departs, offset, arrives, arrives_offset) in trains {
            for (origin, scheduled, day_offset) in
                [("WAT", departs, offset), ("RDG", arrives, arrives_offset)]
            {
                rows.push(crate::data::queries::ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "RDG".to_string(),
                    scheduled,
                    day_offset,
                    train_uid: uid.to_string(),
                    origin_crs: origin.to_string(),
                    true_origin_crs: Some("WAT".to_string()),
                    calling_point_arrival: None,
                    destination_arrival: Some(arrives),
                    destination_arrival_day_offset: arrives_offset,
                    operator_atoc: Some("SW".to_string()),
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                });
            }
        }
        crate::data::queries::upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed fixture schedule_destination_departures rows");

        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": service_date.to_string(),
                    "departWindow": { "after": "23:00:00", "before": null }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "create: {created:?}");
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");
        let uids = |rows: &Value| -> Vec<String> {
            rows.as_array()
                .expect("an array of candidates")
                .iter()
                .map(|r| r["uid"].as_str().expect("uid present").to_string())
                .collect()
        };
        let candidates = |query: &str| {
            let router = router.clone();
            let uri = format!("/Journeys/{journey_id}/legs/{leg_id}/candidates{query}");
            let token = token.clone();
            async move { request(router, uri, Some(&token)).await }
        };

        // From 23:00 with no end: the evening, then the small hours in
        // order, each marked with its day offset. The 00:20 train of the
        // day itself is before the window, not after it.
        let (status, body) = candidates("").await;
        assert_eq!(status, StatusCode::OK, "plain: {body:?}");
        assert_eq!(
            uids(&body["results"]),
            ["MID2330", "MID2350", "MID0010", "MID0330", "MID0430"]
        );
        let offsets: Vec<u64> = body["results"]
            .as_array()
            .expect("results")
            .iter()
            .map(|r| r["dayOffset"].as_u64().expect("dayOffset"))
            .collect();
        assert_eq!(offsets, [0, 0, 1, 1, 1]);

        // Paging crosses midnight without repeating or dropping a train.
        let mut seen = Vec::new();
        let mut query = "?limit=2".to_string();
        loop {
            let (status, page) = candidates(&query).await;
            assert_eq!(status, StatusCode::OK, "page: {page:?}");
            seen.extend(uids(&page["results"]));
            match page["nextCursor"].as_str() {
                Some(cursor) => query = format!("?limit=2&after={cursor}"),
                None => break,
            }
        }
        assert_eq!(
            seen,
            ["MID2330", "MID2350", "MID0010", "MID0330", "MID0430"]
        );

        // An end time bounds the day itself: it never reaches past midnight.
        let (_, body) = candidates(
            "?origin=WAT&destination=RDG&serviceDate=2099-06-12&departAfter=23:00&departBefore=23:59",
        )
        .await;
        assert_eq!(uids(&body["results"]), ["MID2330", "MID2350"]);

        // A start time bounds the day's own clock only: 00:30 has passed
        // for MID0020, but never hides a train after the day's midnight.
        let (_, body) =
            candidates("?origin=WAT&destination=RDG&serviceDate=2099-06-12&departAfter=00:30")
                .await;
        assert_eq!(
            uids(&body["results"]),
            ["MID2330", "MID2350", "MID0010", "MID0330", "MID0430"]
        );

        cleanup_user(&pool, "TEST-ROUTE-CANDIDATES-MIDNIGHT").await;
    }

    /// Each candidate carries the train's live state (`live`), as a
    /// `/public/trains/search` row does: a delayed train its delay, a
    /// cancelled one `cancelled`, and a train nothing is known of `null`.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_leg_candidates_carry_live -- --ignored --test-threads=1`"]
    async fn get_leg_candidates_carry_live_state() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CANDIDATES-LIVE").await;
        let router = test_router(test_app(pool.clone()));
        let service_date =
            chrono::NaiveDate::from_ymd_opt(2099, 5, 23).expect("valid fixture date");
        let _day = fixture_day_cleanup(&pool, service_date).await;
        // The day before: the traveller is planning ahead.
        let _now = crate::routes::pin_london_now_for_tests(
            (service_date - chrono::Duration::days(1))
                .and_hms_opt(12, 0, 0)
                .expect("valid time")
                .and_utc(),
        );
        // `train_current_state` first: its `trains_id` is `ON DELETE SET NULL`.
        let _live = crate::test_support::FixtureCleanup::new(
            &pool,
            [
                "DELETE FROM train_current_state WHERE trains_id IN \
                 (SELECT id FROM trains WHERE service_date = '2099-05-23' \
                  AND train_uid LIKE 'LGL%')"
                    .to_string(),
                "DELETE FROM trains WHERE service_date = '2099-05-23' \
                 AND train_uid LIKE 'LGL%'"
                    .to_string(),
            ],
        )
        .await;
        let hm = |h, m| chrono::NaiveTime::from_hms_opt(h, m, 0).expect("valid time");
        let mut rows = Vec::new();
        for (uid, departs, arrives) in [
            ("LGL0800", hm(8, 0), hm(8, 30)),
            ("LGL0900", hm(9, 0), hm(9, 30)),
            ("LGL1000", hm(10, 0), hm(10, 30)),
        ] {
            for (origin, scheduled) in [("WAT", departs), ("RDG", arrives)] {
                rows.push(crate::data::queries::ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "RDG".to_string(),
                    scheduled,
                    day_offset: 0,
                    train_uid: uid.to_string(),
                    origin_crs: origin.to_string(),
                    true_origin_crs: Some("WAT".to_string()),
                    calling_point_arrival: None,
                    destination_arrival: Some(arrives),
                    destination_arrival_day_offset: 0,
                    operator_atoc: Some("SW".to_string()),
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                });
            }
        }
        crate::data::queries::upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed fixture schedule_destination_departures rows");
        // LGL0800 runs 7 minutes late; LGL0900 has a state but is not
        // cancelled or late; LGL1000 has none.
        for (uid, delay) in [("LGL0800", 7), ("LGL0900", 0)] {
            let (trains_id,): (i64,) = sqlx::query_as(
                "INSERT INTO trains (train_uid, service_date, train_id) VALUES ($1, $2, $1) \
                 RETURNING id",
            )
            .bind(uid)
            .bind(service_date)
            .fetch_one(&pool)
            .await
            .expect("seed trains row");
            sqlx::query(
                "INSERT INTO train_current_state (trains_id, status, last_reported_location, \
                     delay_minutes, updated_at) VALUES ($1, 'en_route', 'Staines', $2, NOW())",
            )
            .bind(trains_id)
            .bind(delay)
            .execute(&pool)
            .await
            .expect("seed train_current_state row");
        }

        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": service_date.to_string(),
                    "departWindow": { "after": "08:00:00", "before": "10:30:00" }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "create: {created:?}");
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");
        let (status, body) = request(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/candidates"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "candidates: {body:?}");
        let results = body["results"].as_array().expect("an array of candidates");
        assert_eq!(results.len(), 3, "{body:?}");
        assert_eq!(results[0]["uid"], "LGL0800");
        assert_eq!(results[0]["live"]["delayMinutes"], 7, "{body:?}");
        assert_eq!(results[0]["live"]["cancelled"], false);
        assert_eq!(results[1]["live"]["delayMinutes"], 0, "{body:?}");
        assert!(results[2]["live"].is_null(), "no live state: {body:?}");
        // Served on every row, `null` with no prediction (a 2099 date is
        // beyond the prediction's three hour horizon).
        for row in results {
            assert!(row["predictedStart"].is_null(), "{body:?}");
        }

        cleanup_user(&pool, "TEST-ROUTE-CANDIDATES-LIVE").await;
    }

    /// `?earlier=N` after another leg: only trains that leave once the
    /// traveller is ready for them (the previous leg's arrival and the
    /// change time), not ones they cannot get to.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_leg_candidates_earlier -- --ignored --test-threads=1`"]
    async fn get_leg_candidates_earlier_waits_for_the_previous_leg() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-CANDIDATES-EARLIER-READY").await;
        let router = test_router(test_app(pool.clone()));
        let service_date =
            chrono::NaiveDate::from_ymd_opt(2099, 5, 23).expect("valid fixture date");
        let _day = fixture_day_cleanup(&pool, service_date).await;
        let _now = crate::routes::pin_london_now_for_tests(
            (service_date - chrono::Duration::days(1))
                .and_hms_opt(12, 0, 0)
                .expect("valid time")
                .and_utc(),
        );

        let hm = |h, m| chrono::NaiveTime::from_hms_opt(h, m, 0).expect("valid time");
        let mut rows = Vec::new();
        for (uid, departs, arrives) in [
            ("LGR0700", hm(7, 0), hm(7, 30)),
            ("LGR0720", hm(7, 20), hm(7, 50)),
            ("LGR0740", hm(7, 40), hm(8, 10)),
        ] {
            for (origin, scheduled) in [("WAT", departs), ("RDG", arrives)] {
                rows.push(crate::data::queries::ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "RDG".to_string(),
                    scheduled,
                    day_offset: 0,
                    train_uid: uid.to_string(),
                    origin_crs: origin.to_string(),
                    true_origin_crs: Some("WAT".to_string()),
                    calling_point_arrival: None,
                    destination_arrival: Some(arrives),
                    destination_arrival_day_offset: 0,
                    operator_atoc: Some("SW".to_string()),
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                });
            }
        }
        crate::data::queries::upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed fixture schedule_destination_departures rows");

        // A walk that ends at 07:30 London (06:30 UTC), then the train leg:
        // ready at 07:30 plus the change time, so 07:00 and 07:20 are out.
        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "untracked",
                    "transitMode": "walk",
                    "originName": "Home",
                    "destinationName": "Waterloo",
                    "plannedDeparture": format!("{service_date}T06:00:00Z"),
                    "plannedArrival": format!("{service_date}T06:30:00Z"),
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "create: {created:?}");
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let (status, added) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs"),
            Some(&token),
            serde_json::json!({
                "mode": "window",
                "originCrs": "WAT",
                "destinationCrs": "RDG",
                "serviceDate": service_date.to_string(),
                "departWindow": { "after": "08:00:00" }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "add window leg: {added:?}");
        let leg_id = added["legId"].as_i64().expect("legId present");

        let (status, body) = request(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/candidates?earlier=5"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "earlier: {body:?}");
        let earlier: Vec<&str> = body["earlier"]
            .as_array()
            .expect("the train after the walk is offered")
            .iter()
            .map(|r| r["uid"].as_str().expect("uid present"))
            .collect();
        assert_eq!(
            earlier,
            ["LGR0740"],
            "07:00 and 07:20 leave before they are ready"
        );

        cleanup_user(&pool, "TEST-ROUTE-CANDIDATES-EARLIER-READY").await;
    }

    /// DS-215: "Add a leg"'s window search saves the Between stations
    /// filters with the leg (`filters`, checked like `/trains`'s), the
    /// journey shows them (`searchFilters`), and the leg's candidates
    /// apply them: `operator` and `startsAt` here (the stop filters' own
    /// matching is `routes::trains`'s
    /// `leg_candidates_apply_the_stop_filters_as_the_between_search_does`).
    /// The card's `?operator=` replaces the stored operator; an edited
    /// search carries only its own filters; a filter the `/trains` search
    /// refuses is a 400 before anything is saved.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                window_leg_filters -- --ignored --test-threads=1`"]
    async fn window_leg_filters_are_saved_shown_and_applied_to_its_candidates() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-WINDOW-LEG-FILTERS").await;
        let router = test_router(test_app(pool.clone()));
        let service_date =
            chrono::NaiveDate::from_ymd_opt(2099, 5, 22).expect("valid fixture date");
        let _day = fixture_day_cleanup(&pool, service_date).await;
        let _picked = crate::test_support::FixtureCleanup::new(
            &pool,
            [format!(
                "DELETE FROM trains WHERE service_date = '{service_date}' \
                 AND train_uid LIKE 'LGF%'"
            )],
        )
        .await;
        let _now = crate::routes::pin_london_now_for_tests(
            (service_date - chrono::Duration::days(1))
                .and_hms_opt(12, 0, 0)
                .expect("valid time")
                .and_utc(),
        );

        let hm = |h, m| chrono::NaiveTime::from_hms_opt(h, m, 0).expect("valid time");
        // (uid, operator, true origin, departs WAT, arrives RDG)
        let trains = [
            ("LGFSW1", "SW", Some("WAT"), hm(9, 0), hm(9, 30)),
            ("LGFVT1", "VT", Some("WAT"), hm(9, 10), hm(9, 40)),
            ("LGFSW2", "SW", Some("CLJ"), hm(9, 20), hm(9, 50)),
        ];
        let mut rows = Vec::new();
        for (uid, operator, true_origin, departs, arrives) in trains {
            for (origin, scheduled) in [("WAT", departs), ("RDG", arrives)] {
                rows.push(crate::data::queries::ScheduleDestinationDeparturesRow {
                    service_date,
                    destination_crs: "RDG".to_string(),
                    scheduled,
                    day_offset: 0,
                    train_uid: uid.to_string(),
                    origin_crs: origin.to_string(),
                    true_origin_crs: true_origin.map(str::to_string),
                    calling_point_arrival: None,
                    destination_arrival: Some(arrives),
                    destination_arrival_day_offset: 0,
                    operator_atoc: Some(operator.to_string()),
                    headcode: None,
                    rsid: None,
                    ..Default::default()
                });
            }
        }
        crate::data::queries::upsert_schedule_destination_departures(&pool, &rows)
            .await
            .expect("seed fixture schedule_destination_departures rows");

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "CLJ",
                    "destinationCrs": "WAT",
                    "serviceDate": service_date.to_string(),
                    "departWindow": { "after": "07:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let window_leg = |filters: Value| {
            serde_json::json!({
                "mode": "window",
                "originCrs": "WAT",
                "destinationCrs": "RDG",
                "serviceDate": service_date.to_string(),
                "departWindow": { "after": "08:00:00", "before": "11:00:00" },
                "filters": filters,
            })
        };

        // Refused before anything is saved: an avoided origin, an operator
        // the timetable doesn't know, and the `/trains` name for Starts at.
        for bad in [
            serde_json::json!({"avoid": "WAT"}),
            serde_json::json!({"operator": "ZZ"}),
            serde_json::json!({"callsAt": "RDG"}),
            serde_json::json!({"origin": "WAT"}),
        ] {
            let (status, body) = post_json(
                router.clone(),
                format!("/Journeys/{journey_id}/legs"),
                Some(&token),
                window_leg(bad.clone()),
            )
            .await;
            assert!(
                status.is_client_error(),
                "{bad} must be refused: {status} {body:?}"
            );
        }

        let (status, added) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs"),
            Some(&token),
            window_leg(serde_json::json!({"operator": "sw", "startsAt": " wat "})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "add window leg: {added:?}");
        let leg_id = added["legId"].as_i64().expect("legId present");

        let (status, journey) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "journey: {journey:?}");
        let legs = journey["legs"].as_array().expect("legs");
        assert_eq!(legs.len(), 2, "the first leg, then the new one");
        assert_eq!(legs[0]["searchFilters"], Value::Null);
        assert_eq!(
            legs[1]["searchFilters"],
            serde_json::json!({"operator": "SW", "startsAt": "WAT"}),
            "saved normalized"
        );

        let uids = |body: &Value| -> Vec<String> {
            body["results"]
                .as_array()
                .expect("results is an array")
                .iter()
                .map(|r| r["uid"].as_str().expect("uid present").to_string())
                .collect()
        };
        let candidates = |query: &str| {
            let router = router.clone();
            let uri = format!("/Journeys/{journey_id}/legs/{leg_id}/candidates{query}");
            let token = token.clone();
            async move { request(router, uri, Some(&token)).await }
        };

        let (status, body) = candidates("").await;
        assert_eq!(status, StatusCode::OK, "stored filters: {body:?}");
        assert_eq!(uids(&body), ["LGFSW1"]);

        // The card's operator field replaces the stored operator; the
        // stored Starts at stays.
        let (status, body) = candidates("?operator=vt").await;
        assert_eq!(status, StatusCode::OK, "operator replaced: {body:?}");
        assert_eq!(uids(&body), ["LGFVT1"]);

        // An edited search carries its own filters only.
        let edited =
            format!("?origin=WAT&destination=RDG&serviceDate={service_date}&departAfter=08:00");
        let (status, body) = candidates(&edited).await;
        assert_eq!(status, StatusCode::OK, "edited search: {body:?}");
        assert_eq!(uids(&body), ["LGFSW1", "LGFVT1", "LGFSW2"]);
        let (status, body) = candidates(&format!("{edited}&startsAt=CLJ")).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "edited search's own filter: {body:?}"
        );
        assert_eq!(uids(&body), ["LGFSW2"]);

        // A filter other than operator only comes with an edited search.
        let (status, _) = candidates("?startsAt=CLJ").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Picking from an edited search saves its filters with it.
        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({
                "trainUid": "LGFSW2",
                "serviceDate": service_date.to_string(),
                "search": {
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "departWindow": { "after": "08:00:00" },
                    "filters": {"startsAt": "clj"}
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "pick: {body:?}");
        let (_, journey) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        assert_eq!(
            journey["legs"][1]["searchFilters"],
            serde_json::json!({"startsAt": "CLJ"})
        );

        cleanup_user(&pool, "TEST-ROUTE-WINDOW-LEG-FILTERS").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                post_leg_train -- --ignored --test-threads=1`"]
    async fn post_leg_train_a_leg_owned_by_someone_else_is_404_not_403() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-MATCH-LEG-OWNER").await;
        let bystander_token = seed_session(&pool, "TEST-ROUTE-MATCH-LEG-BYSTANDER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        let (status, body) = post_json(
            router,
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&bystander_token),
            serde_json::json!({ "trainUid": "A33333", "serviceDate": "2026-09-22" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            Value::String("no journey leg with that id".to_string())
        );

        cleanup_user(&pool, "TEST-ROUTE-MATCH-LEG-OWNER").await;
        cleanup_user(&pool, "TEST-ROUTE-MATCH-LEG-BYSTANDER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_journey -- --ignored --test-threads=1`"]
    async fn get_journey_returns_the_matched_legs_tracked_train_state() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-GET-JOURNEY").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "A44444", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, body) = request(router, format!("/Journeys/{journey_id}"), Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "get journey: {body:?}");
        let legs = body["legs"].as_array().expect("legs array");
        assert_eq!(legs.len(), 1);
        assert_eq!(legs[0]["matchMode"], "manual");
        assert!(legs[0]["trackedTrainState"].is_object());
        assert_eq!(legs[0]["trackedTrainState"]["trainUid"], "A44444");
        // I1 (final review): the owner reading their own journey must see
        // `isOwner: true` -- the frontend gates every owner-only control on
        // this flag.
        assert_eq!(body["isOwner"], true);

        cleanup_user(&pool, "TEST-ROUTE-GET-JOURNEY").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_journey -- --ignored --test-threads=1`"]
    async fn get_journey_a_journey_owned_by_someone_else_is_404_not_403() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-GET-JOURNEY-OWNER").await;
        let bystander_token = seed_session(&pool, "TEST-ROUTE-GET-JOURNEY-BYSTANDER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "A55555", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, _) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&bystander_token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        cleanup_user(&pool, "TEST-ROUTE-GET-JOURNEY-OWNER").await;
        cleanup_user(&pool, "TEST-ROUTE-GET-JOURNEY-BYSTANDER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_my_journeys -- --ignored --test-threads=1`"]
    async fn get_my_journeys_lists_every_owned_journey_most_recent_first() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-MY-JOURNEYS").await;
        let router = test_router(test_app(pool.clone()));

        let (_, first_created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": { "mode": "knownTrain", "trainUid": "A66666", "serviceDate": "2026-09-22" } }),
        )
        .await;
        let first_tracking_id = first_created["trackingId"]
            .as_i64()
            .expect("trackingId present");

        let (_, second_created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": { "mode": "knownTrain", "trainUid": "A77777", "serviceDate": "2026-09-22" } }),
        )
        .await;
        let second_tracking_id = second_created["trackingId"]
            .as_i64()
            .expect("trackingId present");

        let (status, body) = request(router, "/Journeys/mine".to_string(), Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        let rows = body.as_array().expect("array response");
        assert_eq!(rows.len(), 2);
        // `list_journeys_for_user` orders `ORDER BY j.created_at DESC` --
        // the more-recently-created journey (the second POST, A77777) must
        // come first. Correlating via `trainSubscriptionId`/`trackingId`
        // (rather than array position alone) is what actually pins this
        // test to catch a reversed/dropped `ORDER BY`, unlike a bare
        // `rows.len() == 2` check.
        assert_eq!(
            rows[0]["trainSubscriptionId"].as_i64(),
            Some(second_tracking_id),
            "most-recently-created journey should be first: {rows:?}"
        );
        assert_eq!(
            rows[1]["trainSubscriptionId"].as_i64(),
            Some(first_tracking_id),
            "first-created journey should be last: {rows:?}"
        );

        cleanup_user(&pool, "TEST-ROUTE-MY-JOURNEYS").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                post_journey_leg -- --ignored --test-threads=1`"]
    async fn post_journey_leg_adds_a_window_leg_and_assigns_the_next_leg_order() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-ADD-LEG-WINDOW").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, body) = post_json(
            router,
            format!("/Journeys/{journey_id}/legs"),
            Some(&token),
            serde_json::json!({
                "mode": "window",
                "originCrs": "RDG",
                "destinationCrs": "PAD",
                "serviceDate": "2026-09-22",
                "departWindow": { "after": "10:00:00" }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "add window leg: {body:?}");
        let leg_id = body["legId"].as_i64().expect("legId present");
        assert!(body["trackingId"].is_null());

        let leg_order: i32 = sqlx::query_scalar("SELECT leg_order FROM journey_legs WHERE id = $1")
            .bind(leg_id)
            .fetch_one(&pool)
            .await
            .expect("read leg_order");
        assert_eq!(leg_order, 2);

        cleanup_user(&pool, "TEST-ROUTE-ADD-LEG-WINDOW").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                post_journey_leg -- --ignored --test-threads=1`"]
    async fn post_journey_leg_a_journey_owned_by_someone_else_is_404_not_403() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-ADD-LEG-OWNER").await;
        let bystander_token = seed_session(&pool, "TEST-ROUTE-ADD-LEG-BYSTANDER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, body) = post_json(
            router,
            format!("/Journeys/{journey_id}/legs"),
            Some(&bystander_token),
            serde_json::json!({
                "mode": "knownTrain",
                "trainUid": "A88888",
                "serviceDate": "2026-09-22"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("no journey with that id".to_string()));

        cleanup_user(&pool, "TEST-ROUTE-ADD-LEG-OWNER").await;
        cleanup_user(&pool, "TEST-ROUTE-ADD-LEG-BYSTANDER").await;
    }

    /// `plannedDeparture`/`plannedArrival` `minutes` from now, RFC3339.
    fn from_now(minutes: i64) -> String {
        (chrono::Utc::now() + chrono::Duration::minutes(minutes)).to_rfc3339()
    }

    fn untracked_leg(mode: &str, depart_in: i64, arrive_in: i64) -> Value {
        serde_json::json!({
            "mode": "untracked",
            "transitMode": mode,
            "lineName": "Victoria line",
            "originName": "  King's Cross St Pancras ",
            "destinationName": "Victoria",
            "plannedDeparture": from_now(depart_in),
            "plannedArrival": from_now(arrive_in),
        })
    }

    /// Part A end to end (spec 2026-10-20 §2): an untracked leg can start
    /// a journey and be added to one, reads back with its kind, places,
    /// line, times and clock-only status, never has a train, and a
    /// finished one is skipped when `/Journeys/mine` picks the current leg.
    #[tokio::test]
    #[ignore = "requires a live database: DATABASE_URL=... cargo test -p api \
                untracked_legs_ -- --ignored --test-threads=1"]
    async fn untracked_legs_round_trip_through_create_add_detail_and_list() {
        let pool = connect().await;
        let user = "TEST-ROUTE-UNTRACKED-LEGS";
        cleanup_user(&pool, user).await;
        let token = seed_session(&pool, user).await;
        let router = test_router(test_app(pool.clone()));

        // A walk that finished two hours ago starts the journey.
        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": untracked_leg("walk", -180, -120) }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        assert!(created["trackingId"].is_null());
        let journey_id = created["journeyId"].as_i64().unwrap();
        // A Tube leg under way now, then one later on.
        for (depart_in, arrive_in) in [(-10, 10), (60, 80)] {
            let (status, added) = post_json(
                router.clone(),
                format!("/Journeys/{journey_id}/legs"),
                Some(&token),
                untracked_leg("TUBE", depart_in, arrive_in),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{added:?}");
            assert!(added["trackingId"].is_null());
        }

        let (status, detail) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail:?}");
        let legs = detail["legs"].as_array().unwrap();
        assert_eq!(legs.len(), 3);
        let statuses: Vec<&str> = legs
            .iter()
            .map(|leg| leg["untrackedStatus"].as_str().unwrap())
            .collect();
        assert_eq!(statuses, ["done", "inProgress", "planned"]);
        for leg in legs {
            assert_eq!(leg["kind"], "untracked");
            assert!(leg["trackedTrainState"].is_null());
            assert!(leg["legSkip"].is_null());
            assert!(leg["originCrs"].is_null());
            assert_eq!(leg["originName"], "King's Cross St Pancras", "trimmed");
            assert_eq!(leg["destinationName"], "Victoria");
            assert_eq!(leg["lineName"], "Victoria line");
            assert!(leg["plannedDeparture"].is_string());
        }
        assert_eq!(legs[0]["transitMode"], "walk");
        assert_eq!(legs[1]["transitMode"], "tube", "lower-cased");

        let (status, mine) =
            request(router.clone(), "/Journeys/mine".to_string(), Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{mine:?}");
        let row = &mine[0];
        assert_eq!(row["id"], journey_id);
        assert_eq!(
            row["legId"], legs[1]["id"],
            "the finished walk is not the current leg"
        );
        assert_eq!(row["kind"], "untracked");
        assert_eq!(row["untrackedStatus"], "inProgress");
        assert_eq!(row["originName"], "King's Cross St Pancras");
        assert!(row["trackingPhase"].is_null());
        // The whole-journey name fields fall back to the untracked legs'
        // places (no station codes to resolve).
        assert!(row["firstOriginCrs"].is_null());
        assert_eq!(row["firstOriginName"], "King's Cross St Pancras");
        assert!(row["lastDestinationCrs"].is_null());
        assert_eq!(row["lastDestinationName"], "Victoria");
        assert_eq!(row["legCount"], 3);

        // The train routes refuse an untracked leg.
        let leg_id = legs[1]["id"].as_i64().unwrap();
        let (status, body) = request(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/candidates"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body,
            Value::String("This leg isn't a train leg, so it has no train to pick.".to_string())
        );
        let (status, _) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({ "trainUid": "A12345", "serviceDate": "2026-10-21" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // And so does the database: an untracked row can't hold a train.
        let subscription: i64 = sqlx::query_scalar(
            "INSERT INTO train_subscriptions (user_id, service_date) \
             VALUES ($1, CURRENT_DATE) RETURNING id",
        )
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
        let refused =
            sqlx::query("UPDATE journey_legs SET train_subscription_id = $1 WHERE id = $2")
                .bind(subscription)
                .bind(leg_id)
                .execute(&pool)
                .await;
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("journey_legs_untracked_shape_check")
        );

        cleanup_user(&pool, user).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database: DATABASE_URL=... cargo test -p api \
                untracked_legs_ -- --ignored --test-threads=1"]
    async fn untracked_legs_are_validated_with_sentences() {
        let pool = connect().await;
        let user = "TEST-ROUTE-UNTRACKED-INVALID";
        cleanup_user(&pool, user).await;
        let token = seed_session(&pool, user).await;
        let router = test_router(test_app(pool.clone()));
        let post = |leg: Value| {
            let (router, token) = (router.clone(), token.clone());
            async move {
                post_json(
                    router,
                    "/Journeys".to_string(),
                    Some(&token),
                    serde_json::json!({ "leg": leg }),
                )
                .await
            }
        };
        let cases = [
            (
                untracked_leg("tube", 30, 10),
                "The planned arrival must be at or after the planned departure.",
            ),
            (
                untracked_leg("tube", 30, 30 + 25 * 60),
                "An untracked leg can last at most 24 hours.",
            ),
            (
                untracked_leg("hovercraft", 30, 40),
                "transitMode must be one of: tube, dlr, bus, tram, metro, rail, walk, transfer, ferry, taxi, cycle, other.",
            ),
            (
                serde_json::json!({ "mode": "untracked", "transitMode": "bus" }),
                "An untracked leg needs a planned departure and arrival.",
            ),
        ];
        for (leg, message) in cases {
            let (status, body) = post(leg).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
            assert_eq!(body, Value::String(message.to_string()));
        }
        let mut long_place = untracked_leg("bus", 30, 40);
        long_place["originName"] = Value::String("x".repeat(101));
        let (status, _) = post(long_place).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = post(untracked_leg("bus", 60 * 24 * 40, 60 * 24 * 40 + 10)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "beyond the 28-day horizon");
        let (status, _) = post(untracked_leg("bus", -60 * 24 * 9, -60 * 24 * 9 + 10)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "more than 7 days ago");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM journeys WHERE user_id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "nothing was written");
        cleanup_user(&pool, user).await;
    }

    /// Parts B and C (spec 2026-10-20 §3, §4): a train tracked by UID with
    /// a timetable is `planned` until 45 minutes before its origin
    /// departure, one with no timetable is `noTimetable`, on the journey
    /// detail, `/Journeys/mine` and `/Train/mine` alike.
    #[tokio::test]
    #[ignore = "requires a live database: DATABASE_URL=... cargo test -p api \
                tracking_phase_ -- --ignored --test-threads=1"]
    async fn tracking_phase_reads_planned_and_no_timetable_on_every_surface() {
        let pool = connect().await;
        let user = "TEST-ROUTE-TRACKING-PHASE";
        let uids = ["ZPHS01", "ZPHS02"];
        let date = crate::routes::london_today() + chrono::Duration::days(3);
        let clear = || async {
            sqlx::query("DELETE FROM schedule_destination_departures WHERE train_uid = ANY($1)")
                .bind(uids.to_vec())
                .execute(&pool)
                .await
                .unwrap();
            cleanup_user(&pool, user).await;
            sqlx::query("DELETE FROM trains WHERE train_uid = ANY($1)")
                .bind(uids.to_vec())
                .execute(&pool)
                .await
                .unwrap();
        };
        clear().await;
        // ZPHS01 leaves its origin, Woking, at 07:10 London time.
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, true_origin_crs) \
             VALUES ($1, 'WAT', '07:10', 'ZPHS01', 'WOK', 'WOK'), \
                    ($1, 'WAT', '07:40', 'ZPHS01', 'CLJ', 'WOK')",
        )
        .bind(date)
        .execute(&pool)
        .await
        .unwrap();
        let token = seed_session(&pool, user).await;
        let router = test_router(test_app(pool.clone()));
        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": {
                "mode": "knownTrain", "trainUid": "ZPHS01", "serviceDate": date.to_string(),
                "originCrs": "CLJ", "destinationCrs": "WAT",
            } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let journey_id = created["journeyId"].as_i64().unwrap();
        let (status, added) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs"),
            Some(&token),
            serde_json::json!({
                "mode": "knownTrain", "trainUid": "ZPHS02", "serviceDate": date.to_string(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{added:?}");

        let expected =
            common::zone::london_to_utc_earliest(date.and_hms_opt(6, 25, 0).unwrap()).unwrap();
        let (_, detail) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        let first = &detail["legs"][0]["trackedTrainState"];
        assert_eq!(first["trackingPhase"], "planned", "{first:?}");
        assert_eq!(
            first["firstReportExpectedAt"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap(),
            expected,
            "45 minutes before the train's own origin departure, not the passenger's stop"
        );
        let second = &detail["legs"][1]["trackedTrainState"];
        assert_eq!(second["trackingPhase"], "noTimetable", "{second:?}");
        assert!(second["firstReportExpectedAt"].is_null());

        let (_, mine) = request(router, "/Journeys/mine".to_string(), Some(&token)).await;
        assert_eq!(mine[0]["kind"], "train");
        assert_eq!(mine[0]["trackingPhase"], "planned");

        let trains = crate::data::train_tracking::list_tracked_trains_for_user(&pool, user)
            .await
            .unwrap();
        let phase = |uid: &str| {
            trains
                .iter()
                .find(|t| t.train_uid.as_deref() == Some(uid))
                .and_then(|t| t.tracking_phase)
        };
        assert_eq!(
            phase("ZPHS01"),
            Some(crate::data::tracking_phase::TrackingPhase::Planned)
        );
        assert_eq!(
            phase("ZPHS02"),
            Some(crate::data::tracking_phase::TrackingPhase::NoTimetable)
        );
        clear().await;
    }

    async fn put_json(
        router: axum::Router,
        uri: String,
        raw_token: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .uri(uri)
            .method("PUT")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = raw_token {
            builder = builder.header(header::COOKIE, format!("distant_signal_session={token}"));
        }
        let req = builder
            .body(Body::from(
                serde_json::to_vec(&body).expect("serialize body"),
            ))
            .expect("build request");
        let response = router.oneshot(req).await.expect("oneshot request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
            })
        };
        (status, value)
    }

    /// Spec 2026-10-20 §2.3/§2.4 follow-up: a leg can be inserted before an
    /// existing one (later legs move down, gaps and all, and every reader's
    /// position follows), and an untracked leg can be edited in place.
    #[tokio::test]
    #[ignore = "requires a live database: DATABASE_URL=... cargo test -p api \
                untracked_legs_ -- --ignored --test-threads=1"]
    async fn untracked_legs_can_be_inserted_before_and_edited_in_place() {
        let pool = connect().await;
        let user = "TEST-ROUTE-UNTRACKED-INSERT";
        let stranger = "TEST-ROUTE-UNTRACKED-INSERT-OTHER";
        cleanup_user(&pool, user).await;
        cleanup_user(&pool, stranger).await;
        let token = seed_session(&pool, user).await;
        let stranger_token = seed_session(&pool, stranger).await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": untracked_leg("walk", 60, 70) }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().unwrap();
        let walk_id = created["legId"].as_i64().unwrap();
        // A train search after it, then one more walk we delete to leave a
        // gap in leg_order (1, 2, -, 4 after the next add).
        let (_, window) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs"),
            Some(&token),
            serde_json::json!({
                "mode": "window", "originCrs": "WAT", "destinationCrs": "RDG",
                "serviceDate": crate::routes::london_today().to_string(),
                "departWindow": { "after": "08:00:00" }
            }),
        )
        .await;
        let window_id = window["legId"].as_i64().unwrap();
        let (_, spare) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs"),
            Some(&token),
            untracked_leg("bus", 200, 210),
        )
        .await;
        let (status, _) = delete_request(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{}", spare["legId"]),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Insert a Tube leg before the walk: it becomes the first leg.
        let (status, inserted) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs?before={walk_id}"),
            Some(&token),
            untracked_leg("tube", 20, 50),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{inserted:?}");
        let tube_id = inserted["legId"].as_i64().unwrap();
        // And a train search before the window leg (the middle).
        let (status, middle) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs?before={window_id}"),
            Some(&token),
            serde_json::json!({
                "mode": "window", "originCrs": "WAT", "destinationCrs": "WOK",
                "serviceDate": crate::routes::london_today().to_string(),
                "departWindow": { "after": "07:00:00" }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{middle:?}");
        let middle_id = middle["legId"].as_i64().unwrap();

        let (_, detail) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        let order: Vec<i64> = detail["legs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|leg| leg["id"].as_i64().unwrap())
            .collect();
        assert_eq!(order, [tube_id, walk_id, middle_id, window_id]);
        // The notifier's "leg N of M" counts legs at or before each one.
        let positions: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT jl.id, (SELECT COUNT(*) FROM journey_legs jl2 \
                            WHERE jl2.journey_id = jl.journey_id AND jl2.leg_order <= jl.leg_order) \
             FROM journey_legs jl WHERE jl.journey_id = $1 ORDER BY jl.leg_order",
        )
        .bind(journey_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            positions,
            [(tube_id, 1), (walk_id, 2), (middle_id, 3), (window_id, 4)]
        );

        // Before a leg that isn't this journey's: 404, nothing added.
        let (status, _) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs?before=999999999"),
            Some(&token),
            untracked_leg("tube", 20, 50),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Edit the Tube leg in place: mode, line, places and times.
        let mut edited = untracked_leg("bus", 25, 55);
        edited["lineName"] = Value::String("73".to_string());
        edited["destinationName"] = Value::String("Euston".to_string());
        let (status, body) = put_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{tube_id}"),
            Some(&token),
            edited.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        let (_, detail) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        let first = &detail["legs"][0];
        assert_eq!(first["id"], tube_id, "edited in place, same id and place");
        assert_eq!(first["transitMode"], "bus");
        assert_eq!(first["lineName"], "73");
        assert_eq!(first["destinationName"], "Euston");

        // A train leg, someone else's leg, and bad fields are refused.
        let (status, _) = put_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{window_id}"),
            Some(&token),
            edited.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = put_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{tube_id}"),
            Some(&stranger_token),
            edited,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = put_json(
            router,
            format!("/Journeys/{journey_id}/legs/{tube_id}"),
            Some(&token),
            untracked_leg("bus", 30, 10),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        cleanup_user(&pool, user).await;
        cleanup_user(&pool, stranger).await;
    }

    /// `?before=` takes the leg's `publicId` as well as its numeric id
    /// (DS-534): the leg is inserted in front of it, an unknown public id
    /// is the same 404 as an unknown number, someone else's leg is a 404,
    /// and anything that is neither form is a 400.
    #[tokio::test]
    #[ignore = "requires a live database: DATABASE_URL=... cargo test -p api \
                untracked_legs_ -- --ignored --test-threads=1"]
    async fn a_leg_can_be_inserted_before_one_named_by_its_public_id() {
        let pool = connect().await;
        let user = "TEST-ROUTE-BEFORE-PUBLIC";
        let stranger = "TEST-ROUTE-BEFORE-PUBLIC-OTHER";
        cleanup_user(&pool, user).await;
        cleanup_user(&pool, stranger).await;
        let token = seed_session(&pool, user).await;
        let stranger_token = seed_session(&pool, stranger).await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": untracked_leg("walk", 60, 70) }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().unwrap();
        let walk_id = created["legId"].as_i64().unwrap();
        let walk_public_id = created["legPublicId"].as_str().unwrap().to_string();
        let (_, other) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&stranger_token),
            serde_json::json!({ "leg": untracked_leg("walk", 60, 70) }),
        )
        .await;
        let other_public_id = other["legPublicId"].as_str().unwrap().to_string();

        let (status, inserted) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs?before={walk_public_id}"),
            Some(&token),
            untracked_leg("tube", 20, 50),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{inserted:?}");
        let tube_id = inserted["legId"].as_i64().unwrap();
        let (_, detail) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        let order: Vec<i64> = detail["legs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|leg| leg["id"].as_i64().unwrap())
            .collect();
        assert_eq!(order, [tube_id, walk_id]);

        // An unknown public id, and another traveller's leg: 404, nothing
        // added.
        for before in [
            "l_00000000000000000000000000000000".to_string(),
            other_public_id,
        ] {
            let (status, body) = post_json(
                router.clone(),
                format!("/Journeys/{journey_id}/legs?before={before}"),
                Some(&token),
                untracked_leg("tube", 20, 50),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{before}: {body:?}");
        }

        // Neither a number nor a leg id: another kind's id, a short id.
        for before in ["t_00000000000000000000000000000000", "l_0000", "nope", ""] {
            let (status, body) = post_json(
                router.clone(),
                format!("/Journeys/{journey_id}/legs?before={before}"),
                Some(&token),
                untracked_leg("tube", 20, 50),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{before:?}: {body:?}");
            assert!(
                body.to_string().contains("a leg id is a number or a l_ id"),
                "{before:?}: {body:?}"
            );
        }
        let legs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM journey_legs WHERE journey_id = $1")
                .bind(journey_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(legs, 2, "only the one insert went through");

        cleanup_user(&pool, user).await;
        cleanup_user(&pool, stranger).await;
    }

    /// The account export carries the new columns with no code change
    /// (`to_jsonb(journey_legs)`), and deleting the journey takes the
    /// untracked legs with it.
    #[tokio::test]
    #[ignore = "requires a live database: DATABASE_URL=... cargo test -p api \
                untracked_legs_ -- --ignored --test-threads=1"]
    async fn untracked_legs_are_exported_and_deleted_with_their_journey() {
        let pool = connect().await;
        let user = "TEST-ROUTE-UNTRACKED-EXPORT";
        cleanup_user(&pool, user).await;
        let token = seed_session(&pool, user).await;
        let router = test_router(test_app(pool.clone()));
        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": untracked_leg("ferry", 30, 90) }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().unwrap();

        let export = crate::data::account::export_account(&pool, user)
            .await
            .expect("export")
            .expect("the user exists");
        let exported = serde_json::to_value(&export).unwrap();
        let leg = &exported["journeys"][0]["legs"][0];
        assert_eq!(leg["kind"], "untracked");
        assert_eq!(leg["transit_mode"], "ferry");
        assert_eq!(leg["origin_place"], "King's Cross St Pancras");
        assert_eq!(leg["line_name"], "Victoria line");
        assert!(leg["planned_arrival"].is_string());

        let (status, _) =
            delete_request(router, format!("/Journeys/{journey_id}"), Some(&token)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let legs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM journey_legs WHERE journey_id = $1")
                .bind(journey_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(legs, 0);
        cleanup_user(&pool, user).await;
    }

    /// `TfL` stop lookup (spec 2026-10-20-tfl-stop-lookup-design.md §4): an
    /// untracked Tube leg keeps the stop ids its places were picked from,
    /// a blank place takes its stop's name, and the ids read back on the
    /// detail and in the export. An unknown or malformed id, or one on a
    /// bus leg, is a 400.
    #[tokio::test]
    #[ignore = "requires a live database: DATABASE_URL=... cargo test -p api \
                untracked_legs_ -- --ignored --test-threads=1"]
    async fn untracked_legs_keep_their_tfl_stop_ids() {
        let pool = connect().await;
        let user = "TEST-ROUTE-UNTRACKED-STOPS";
        cleanup_user(&pool, user).await;
        let fixture = "DELETE FROM tfl_stops WHERE stop_id = '940GZZTESTJ'";
        sqlx::query(fixture).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO tfl_stops (stop_id, name, search_name, modes, fetched_at) \
             VALUES ('940GZZTESTJ', 'Testbury Cross', 'testbury cross', '{tube}', NOW())",
        )
        .execute(&pool)
        .await
        .unwrap();
        let token = seed_session(&pool, user).await;
        let router = test_router(test_app(pool.clone()));

        let mut leg = untracked_leg("tube", 30, 50);
        leg["originName"] = Value::Null;
        leg["originStopId"] = "940GZZTESTJ".into();
        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": leg }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let journey_id = created["journeyId"].as_i64().unwrap();

        for (field, value, mode, message) in [
            (
                "destinationStopId",
                "940GZZNOWHERE",
                "tube",
                "destinationStopId 940GZZNOWHERE is not a stop we know.",
            ),
            (
                "originStopId",
                "940gzz lower",
                "tube",
                "originStopId must be a TfL stop id from GET /tfl/stops.",
            ),
            (
                "originStopId",
                "940GZZTESTJ",
                "bus",
                "Only a tube, dlr, tram, metro leg can have a stop id.",
            ),
        ] {
            let mut leg = untracked_leg(mode, 60, 70);
            leg[field] = value.into();
            let (status, body) = post_json(
                router.clone(),
                format!("/Journeys/{journey_id}/legs"),
                Some(&token),
                leg,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}={value}");
            assert_eq!(body, Value::String(message.to_string()));
        }

        let (status, detail) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail:?}");
        let legs = detail["legs"].as_array().unwrap();
        assert_eq!(legs.len(), 1, "the refused legs were not added");
        assert_eq!(legs[0]["originStopId"], "940GZZTESTJ");
        assert_eq!(legs[0]["originName"], "Testbury Cross", "the stop's name");
        assert!(legs[0]["destinationStopId"].is_null());
        assert_eq!(legs[0]["destinationName"], "Victoria");

        let export = crate::data::account::export_account(&pool, user)
            .await
            .expect("export")
            .expect("the user exists");
        let exported = serde_json::to_value(&export).unwrap();
        assert_eq!(
            exported["journeys"][0]["legs"][0]["origin_stop_id"],
            "940GZZTESTJ"
        );

        // Editing in place (PUT) checks the ids the same way, and keeps or
        // drops them with the body.
        let leg_id = legs[0]["id"].as_i64().unwrap();
        let mut edit = untracked_leg("tube", 30, 50);
        edit.as_object_mut().unwrap().remove("mode");
        edit["destinationStopId"] = "940GZZNOWHERE".into();
        let (status, body) = put_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}"),
            Some(&token),
            edit.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body,
            Value::String("destinationStopId 940GZZNOWHERE is not a stop we know.".to_string())
        );
        edit["destinationStopId"] = "940GZZTESTJ".into();
        let (status, body) = put_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}"),
            Some(&token),
            edit,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");

        // Inserting before a leg (`?before=`) too.
        let mut insert = untracked_leg("tube", 10, 25);
        insert["originStopId"] = "940GZZTESTJ".into();
        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs?before={leg_id}"),
            Some(&token),
            insert,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        let (_, detail) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&token),
        )
        .await;
        let legs = detail["legs"].as_array().unwrap();
        assert_eq!(legs.len(), 2);
        assert_eq!(legs[0]["originStopId"], "940GZZTESTJ", "the inserted leg");
        assert!(legs[0]["destinationStopId"].is_null());
        assert_eq!(legs[1]["id"], leg_id, "the edited leg, now second");
        assert!(legs[1]["originStopId"].is_null(), "the PUT body had none");
        assert_eq!(legs[1]["destinationStopId"], "940GZZTESTJ");

        cleanup_user(&pool, user).await;
        sqlx::query(fixture).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                post_journey_leg -- --ignored --test-threads=1`"]
    async fn post_journey_leg_a_known_train_leg_is_immediately_matched() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-ADD-LEG-KNOWN-TRAIN").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, body) = post_json(
            router,
            format!("/Journeys/{journey_id}/legs"),
            Some(&token),
            serde_json::json!({
                "mode": "knownTrain",
                "trainUid": "A99999",
                "serviceDate": "2026-09-22"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "add known-train leg: {body:?}");
        let leg_id = body["legId"].as_i64().expect("legId present");
        let tracking_id = body["trackingId"].as_i64().expect("trackingId present");

        let (match_mode, train_subscription_id): (String, Option<i64>) = sqlx::query_as(
            "SELECT match_mode, train_subscription_id FROM journey_legs WHERE id = $1",
        )
        .bind(leg_id)
        .fetch_one(&pool)
        .await
        .expect("read leg match_mode/train_subscription_id");
        assert_eq!(match_mode, "manual");
        assert_eq!(train_subscription_id, Some(tracking_id));

        cleanup_user(&pool, "TEST-ROUTE-ADD-LEG-KNOWN-TRAIN").await;
    }

    /// The wire contract for `legSkip`'s two states (this plan's `LegSkipResponse`,
    /// above) -- `null` for a leg with no matched train yet, an OBJECT (never
    /// `null`) once one is, regardless of whether either end actually turns
    /// out to be skipped. The unmatched half reuses the same `window`-mode
    /// leg shape `get_leg_candidates_a_non_owner_gets_404` already creates.
    /// The matched half deliberately uses `pin` mode, not `knownTrain`: a
    /// `knownTrain` leg's `origin_crs`/`destination_crs` are read back off
    /// `train_subscriptions.pin_origin_crs`/`pin_destination_crs`, which
    /// `create_subscription_for_train` only populates from the shared
    /// `trains` row's OWN schedule data (see that function's doc comment) --
    /// a fresh, fake test UID like `A88888` has none, so those columns (and
    /// therefore `legSkip`, which requires both CRSes known) would stay
    /// `NULL`/`None` even though a train IS bound. A `pin`-mode leg's
    /// `origin_crs`/`destination_crs` come straight off the request instead
    /// (`create_journey_with_pin_leg`'s own doc comment), so it's the only
    /// mode that reliably exercises the "matched AND both ends known"
    /// branch without first seeding a real schedule fixture. No
    /// `station_samples` row is seeded here, so `leg_skip_status_from_samples` falls back
    /// to its own `LegSkipStatus::default()` (both flags `false`) -- fine,
    /// since this test is only proving the field is object-shaped once
    /// matched, not exercising the skip-detection logic itself (that's
    /// `station_skip.rs`'s own `find_leg_skip` unit tests, and
    /// `crates/notifier/src/skip_check.rs`'s DB-gated tests, for the
    /// notifier-side twin).
    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_journey -- --ignored --test-threads=1`"]
    async fn get_journey_reports_leg_skip_as_null_when_unmatched_and_an_object_when_matched() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-LEG-SKIP").await;
        let router = test_router(test_app(pool.clone()));

        let (_, unmatched_created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "window",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "serviceDate": "2026-09-22",
                    "departWindow": { "after": "08:00:00" }
                }
            }),
        )
        .await;
        let unmatched_journey_id = unmatched_created["journeyId"]
            .as_i64()
            .expect("journeyId present");

        let (status, body) = request(
            router.clone(),
            format!("/Journeys/{unmatched_journey_id}"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "get unmatched journey: {body:?}");
        let legs = body["legs"].as_array().expect("legs array");
        assert_eq!(legs.len(), 1);
        assert!(
            legs[0]["trackedTrainState"].is_null(),
            "an unmatched (window-mode) leg should have no tracked train state: {legs:?}"
        );
        assert_eq!(
            legs[0]["legSkip"],
            Value::Null,
            "an unmatched leg must report legSkip: null, not an object: {legs:?}"
        );

        let scheduled_departure = chrono::Utc::now().to_rfc3339();
        let (_, matched_created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": {
                    "mode": "pin",
                    "originCrs": "WAT",
                    "destinationCrs": "RDG",
                    "scheduledDeparture": scheduled_departure,
                    "serviceDate": "2026-09-22"
                }
            }),
        )
        .await;
        let matched_journey_id = matched_created["journeyId"]
            .as_i64()
            .expect("journeyId present");

        let (status, body) = request(
            router,
            format!("/Journeys/{matched_journey_id}"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "get matched journey: {body:?}");
        let legs = body["legs"].as_array().expect("legs array");
        assert_eq!(legs.len(), 1);
        assert!(
            legs[0]["trackedTrainState"].is_object(),
            "a pin-mode leg is bound to a train_subscriptions row from birth, so this should be Some: {legs:?}"
        );
        let leg_skip = &legs[0]["legSkip"];
        assert!(
            leg_skip.is_object(),
            "a matched leg must report legSkip as an object, never null, once a train is bound: {leg_skip:?}"
        );
        assert!(
            leg_skip["originSkipped"].is_boolean(),
            "legSkip: {leg_skip:?}"
        );
        assert!(
            leg_skip["destinationSkipped"].is_boolean(),
            "legSkip: {leg_skip:?}"
        );

        cleanup_user(&pool, "TEST-ROUTE-LEG-SKIP").await;
    }

    /// Deletes a group row and its cascading `group_members`/`group_trains`/
    /// `group_journeys` rows -- this module's own equivalent of
    /// `data::journeys::db_tests`'s inline `DELETE FROM groups WHERE id =
    /// $1` cleanup, factored out since both new tests below need it.
    async fn cleanup_group(pool: &PgPool, group_id: &str) {
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(group_id)
            .execute(pool)
            .await
            .ok();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_a_group_member_can_read_a_shared_journey_the_owner_never_authorized \
                -- --ignored --test-threads=1`"]
    async fn get_journey_a_group_member_can_read_a_shared_journey_the_owner_never_authorized() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-GET-JOURNEY-SHARE-OWNER").await;
        let member_token = seed_session(&pool, "TEST-ROUTE-GET-JOURNEY-SHARE-MEMBER").await;
        let router = test_router(test_app(pool.clone()));

        // Owner creates a journey with a matched leg -- same shape
        // `get_journey_returns_the_matched_legs_tracked_train_state` above
        // already exercises, so this test's own point (whether the SECOND
        // user can read it) isn't muddied by also being the first test of
        // matched-leg rendering.
        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "A88888", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        // Share the journey into a group both the owner and the member are
        // in -- the member was never given any `train_subscriptions`-level
        // ownership of the leg's underlying row at all.
        let group_id = crate::data::groups::create_group(
            &pool,
            "Get Journey Share Test",
            "TEST-ROUTE-GET-JOURNEY-SHARE-OWNER",
        )
        .await
        .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-ROUTE-GET-JOURNEY-SHARE-MEMBER")
        .execute(&pool)
        .await
        .expect("seed member");
        crate::data::groups::add_journey_to_group(
            &pool,
            &group_id,
            journey_id,
            "TEST-ROUTE-GET-JOURNEY-SHARE-OWNER",
        )
        .await
        .expect("share journey");

        // The fellow group member reads the journey via the real HTTP
        // handler -- 200 with the same leg detail the owner would see, not
        // 404. This is the concrete, end-to-end proof of Task 4's whole
        // point: the member was never checked against
        // `train_subscriptions.user_id` at all, and correctly doesn't need
        // to be.
        let (status, body) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&member_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "group member read: {body:?}");
        let legs = body["legs"].as_array().expect("legs array");
        assert_eq!(legs.len(), 1);
        assert_eq!(legs[0]["matchMode"], "manual");
        assert!(legs[0]["trackedTrainState"].is_object());
        assert_eq!(legs[0]["trackedTrainState"]["trainUid"], "A88888");
        // I1 (final review): a group member reading a journey shared into
        // their group (never authorized as the owner) must see
        // `isOwner: false` -- the frontend uses this to hide the
        // share-journey button and the two owner-only leg controls
        // (`JourneyLegCandidates`/"Change train") that would otherwise 404
        // for them.
        assert_eq!(body["isOwner"], false);

        cleanup_group(&pool, &group_id).await;
        cleanup_user(&pool, "TEST-ROUTE-GET-JOURNEY-SHARE-OWNER").await;
        cleanup_user(&pool, "TEST-ROUTE-GET-JOURNEY-SHARE-MEMBER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_a_stranger_in_no_shared_group_still_gets_404 -- --ignored \
                --test-threads=1`"]
    async fn get_journey_a_stranger_in_no_shared_group_still_gets_404() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-GET-JOURNEY-STRANGER-OWNER").await;
        let stranger_token = seed_session(&pool, "TEST-ROUTE-GET-JOURNEY-STRANGER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "A99999", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        // The stranger has no ownership and no group-share relationship to
        // this journey at all -- the ordinary 404, identical to today's
        // (pre-Phase-4) behavior. No group is even created here: this is
        // the plain, no-sharing-involved negative case.
        let (status, _) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&stranger_token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        cleanup_user(&pool, "TEST-ROUTE-GET-JOURNEY-STRANGER-OWNER").await;
        cleanup_user(&pool, "TEST-ROUTE-GET-JOURNEY-STRANGER").await;
    }

    // --- delete_journey_leg (I14/2.4 recovery path) ---------------------------

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                delete_journey_leg -- --ignored --test-threads=1`"]
    async fn delete_journey_leg_a_leg_owned_by_someone_else_is_404_not_403_and_survives() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-DELETE-LEG-OWNER").await;
        let bystander_token = seed_session(&pool, "TEST-ROUTE-DELETE-LEG-BYSTANDER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "D11111", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        let (status, body) = delete_request(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}"),
            Some(&bystander_token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            Value::String("no journey leg with that id".to_string())
        );

        // The leg -- and its journey -- must genuinely survive a
        // non-owner's delete attempt, not just return 404 with the row
        // quietly gone anyway.
        let (status, _) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "owner's journey should still exist");

        cleanup_user(&pool, "TEST-ROUTE-DELETE-LEG-OWNER").await;
        cleanup_user(&pool, "TEST-ROUTE-DELETE-LEG-BYSTANDER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                delete_journey_leg -- --ignored --test-threads=1`"]
    async fn delete_journey_leg_a_nonexistent_leg_is_404() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-DELETE-LEG-NOTFOUND").await;
        let router = test_router(test_app(pool.clone()));

        let (status, body) = delete_request(
            router,
            "/Journeys/99999999/legs/99999999".to_string(),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            Value::String("no journey leg with that id".to_string())
        );

        cleanup_user(&pool, "TEST-ROUTE-DELETE-LEG-NOTFOUND").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                delete_journey_leg -- --ignored --test-threads=1`"]
    async fn delete_journey_leg_the_owner_can_remove_a_no_window_leg_and_the_journey_goes_with_it_when_it_was_the_last_one()
     {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-DELETE-LEG-LAST").await;
        let router = test_router(test_app(pool.clone()));

        // A `knownTrain`-mode leg: no persisted window, exactly I14/2.4's
        // "wrong pick, no Change-train affordance" scenario.
        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "D22222", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        let (status, _) = delete_request(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // This was the journey's only leg -- the whole journey must be gone
        // too (`journeys::delete_leg`'s own doc comment), not left behind
        // as an empty, zero-leg row nothing else expects.
        let (status, _) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "the now-empty journey should be gone too"
        );

        cleanup_user(&pool, "TEST-ROUTE-DELETE-LEG-LAST").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                delete_journey_leg -- --ignored --test-threads=1`"]
    async fn delete_journey_leg_removing_one_of_two_legs_leaves_the_journey_and_the_other_leg_intact()
     {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-DELETE-LEG-MULTI").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "D33333", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let first_leg_id = created["legId"].as_i64().expect("legId present");

        let (_, added) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs"),
            Some(&owner_token),
            serde_json::json!({
                "mode": "knownTrain",
                "trainUid": "D44444",
                "serviceDate": "2026-09-22"
            }),
        )
        .await;
        let second_leg_id = added["legId"].as_i64().expect("legId present");

        let (status, _) = delete_request(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{first_leg_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, body) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "journey with a remaining leg should survive: {body:?}"
        );
        let legs = body["legs"].as_array().expect("legs array");
        assert_eq!(legs.len(), 1, "only the deleted leg should be gone");
        assert_eq!(legs[0]["id"].as_i64(), Some(second_leg_id));

        cleanup_user(&pool, "TEST-ROUTE-DELETE-LEG-MULTI").await;
    }

    // --- delete_journey (direct whole-journey delete) -------------------

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                delete_journey -- --ignored --test-threads=1`"]
    async fn delete_journey_a_journey_owned_by_someone_else_is_404_not_403_and_survives() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-DELETE-JOURNEY-OWNER").await;
        let bystander_token = seed_session(&pool, "TEST-ROUTE-DELETE-JOURNEY-BYSTANDER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "E11111", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, body) = delete_request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&bystander_token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("no journey with that id".to_string()));

        // Must genuinely survive a non-owner's delete attempt, not just
        // return 404 with the row quietly gone anyway.
        let (status, _) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "owner's journey should still exist");

        cleanup_user(&pool, "TEST-ROUTE-DELETE-JOURNEY-OWNER").await;
        cleanup_user(&pool, "TEST-ROUTE-DELETE-JOURNEY-BYSTANDER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                delete_journey -- --ignored --test-threads=1`"]
    async fn delete_journey_a_nonexistent_journey_is_404() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let token = seed_session(&pool, "TEST-ROUTE-DELETE-JOURNEY-NOTFOUND").await;
        let router = test_router(test_app(pool.clone()));

        let (status, body) =
            delete_request(router, "/Journeys/99999999".to_string(), Some(&token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("no journey with that id".to_string()));

        cleanup_user(&pool, "TEST-ROUTE-DELETE-JOURNEY-NOTFOUND").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                delete_journey -- --ignored --test-threads=1`"]
    async fn delete_journey_the_owner_can_delete_a_single_leg_journey_in_one_call() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-DELETE-JOURNEY-SINGLE").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "E22222", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, _) = delete_request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "the whole journey should be gone"
        );

        cleanup_user(&pool, "TEST-ROUTE-DELETE-JOURNEY-SINGLE").await;
    }

    /// The headline behaviour this route exists for: unlike
    /// `delete_journey_leg`, which only ever removes the journey
    /// INCIDENTALLY (when it happened to be called on the last remaining
    /// leg), this route removes a MULTI-leg journey -- and every one of
    /// its legs -- in exactly one call, no walking legs down to zero first.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                delete_journey -- --ignored --test-threads=1`"]
    async fn delete_journey_the_owner_can_delete_a_multi_leg_journey_in_one_call() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-DELETE-JOURNEY-MULTI").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "E33333", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (_, added) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs"),
            Some(&owner_token),
            serde_json::json!({
                "mode": "knownTrain",
                "trainUid": "E44444",
                "serviceDate": "2026-09-22"
            }),
        )
        .await;
        assert!(added["legId"].as_i64().is_some(), "second leg created");

        let (status, _) = delete_request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "the whole multi-leg journey should be gone in one call, not just its last leg"
        );

        cleanup_user(&pool, "TEST-ROUTE-DELETE-JOURNEY-MULTI").await;
    }

    // --- unlisted journey share links (Task 2) --------------------------

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                create_journey_share_link_then_resolve_it_via_the_public_token_route \
                -- --ignored --test-threads=1`"]
    async fn create_journey_share_link_then_resolve_it_via_the_public_token_route() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-SHARE-LINK-RESOLVE-OWNER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "SHARE1", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link"),
            Some(&owner_token),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "create share link: {body:?}");
        let token = body["token"].as_str().expect("token present").to_string();
        assert_ne!(token, "");
        // L17: every journey share link now carries a 30-day expiry.
        let expires_at: chrono::DateTime<chrono::Utc> = body["expiresAt"]
            .as_str()
            .expect("expiresAt present")
            .parse()
            .expect("RFC3339 expiresAt");
        let ttl_left = expires_at - chrono::Utc::now();
        assert!(
            ttl_left > chrono::Duration::days(29) && ttl_left <= super::JOURNEY_SHARE_LINK_TTL,
            "unexpected expiry {expires_at}"
        );

        // The owner can extend the SAME link in place.
        let (status, extended) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link/extend"),
            Some(&owner_token),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "extend share link: {extended:?}");
        assert!(extended["token"].is_null());
        assert!(extended["expiresAt"].is_string());

        // No cookie at all -- the whole point of the public token route.
        let (status, body) = request(router, format!("/Journeys/shared/{token}"), None).await;
        assert_eq!(status, StatusCode::OK, "resolve share token: {body:?}");
        assert_eq!(body["isOwner"], false);
        assert_eq!(body["shareLink"], Value::Null);
        // How the owner saved it is not for a link holder.
        assert!(body.get("createdVia").is_none(), "{body:?}");
        let legs = body["legs"].as_array().expect("legs array");
        assert_eq!(legs.len(), 1);
        assert_eq!(legs[0]["matchMode"], "manual");
        assert!(legs[0]["trackedTrainState"].is_object());
        assert_eq!(legs[0]["trackedTrainState"]["trainUid"], "SHARE1");

        cleanup_user(&pool, "TEST-ROUTE-SHARE-LINK-RESOLVE-OWNER").await;
    }

    /// Signal Box Audit 2026-09-25 Low finding #5: `sharedGroupCount` --
    /// how many OTHER groups the owner shares this exact train into -- must
    /// never reach an anonymous share-token viewer. This shares the SAME
    /// leg's train subscription into two different groups (so the owner's
    /// own `sharedGroupCount` is provably nonzero), then confirms the
    /// public `GET /Journeys/shared/{token}` response reports `0`, not the
    /// real count.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_by_share_token_never_discloses_shared_group_count \
                -- --ignored --test-threads=1`"]
    async fn get_journey_by_share_token_never_discloses_shared_group_count() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_id = "TEST-ROUTE-SHARE-SGC-OWNER";
        let owner_token = seed_session(&pool, owner_id).await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "SGC001", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let tracking_id = created["trackingId"].as_i64().expect("trackingId present");

        let group_a = crate::data::groups::create_group(&pool, "SGC group A", owner_id)
            .await
            .expect("create fixture group A");
        let group_b = crate::data::groups::create_group(&pool, "SGC group B", owner_id)
            .await
            .expect("create fixture group B");
        assert!(
            crate::data::groups::add_train_to_group(&pool, &group_a, tracking_id, owner_id)
                .await
                .expect("share into group A")
        );
        assert!(
            crate::data::groups::add_train_to_group(&pool, &group_b, tracking_id, owner_id)
                .await
                .expect("share into group B")
        );

        // The owner's own authenticated read sees the real count.
        let (status, owner_body) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            owner_body["legs"][0]["trackedTrainState"]["sharedGroupCount"], 2,
            "the owner's own view must still show the real count: {owner_body:?}"
        );

        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link"),
            Some(&owner_token),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "create share link: {body:?}");
        let token = body["token"].as_str().expect("token present").to_string();

        // No cookie at all -- a genuinely anonymous visitor.
        let (status, anon_body) = request(router, format!("/Journeys/shared/{token}"), None).await;
        assert_eq!(status, StatusCode::OK, "resolve share token: {anon_body:?}");
        assert_eq!(
            anon_body["legs"][0]["trackedTrainState"]["sharedGroupCount"], 0,
            "an anonymous share-token viewer must never see how many groups \
             the owner shares this train into: {anon_body:?}"
        );

        for group_id in [&group_a, &group_b] {
            sqlx::query("DELETE FROM groups WHERE id = $1")
                .bind(group_id)
                .execute(&pool)
                .await
                .expect("cleanup fixture group");
        }
        cleanup_user(&pool, owner_id).await;
    }

    /// DS-534: the public share view carries the journey, not the owner's
    /// metadata. The owner's own read of the same journey keeps all of it.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_by_share_token_omits_the_owners_private_metadata \
                -- --ignored --test-threads=1`"]
    async fn get_journey_by_share_token_omits_the_owners_private_metadata() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_id = "TEST-ROUTE-SHARE-TRIM-OWNER";
        let owner_token = seed_session(&pool, owner_id).await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "TRIM01", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let tracking_id = created["trackingId"].as_i64().expect("trackingId present");

        let (_, owner_before) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        let leg_id = owner_before["legs"][0]["id"].as_i64().expect("leg id");

        sqlx::query("UPDATE train_subscriptions SET custom_name = 'Mum train' WHERE id = $1")
            .bind(tracking_id)
            .execute(&pool)
            .await
            .expect("name the train");
        sqlx::query(
            "UPDATE journey_legs SET search_filters = '{\"operator\":\"GR\"}'::jsonb WHERE id = $1",
        )
        .bind(leg_id)
        .execute(&pool)
        .await
        .expect("set the leg's filters");
        sqlx::query(
            "INSERT INTO journey_breaks (journey_id, user_id, cause, fault, severity, \
                 trigger_leg_id, break_position, fingerprint) \
             VALUES ($1, $2, 'user_missed', 'user', 1, $3, 1, '')",
        )
        .bind(journey_id)
        .bind(owner_id)
        .bind(leg_id)
        .execute(&pool)
        .await
        .expect("open a break");

        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link"),
            Some(&owner_token),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "create share link: {body:?}");
        let token = body["token"].as_str().expect("token present").to_string();

        // The owner keeps all of it.
        let (status, owner) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            owner["legs"][0]["trackedTrainState"]["customName"],
            "Mum train"
        );
        assert_eq!(owner["legs"][0]["searchFilters"]["operator"], "GR");
        assert_eq!(owner["openBreak"]["cause"], "user_missed");
        assert_eq!(owner["disrupted"], true);

        // A link holder gets the journey and a bare disruption flag.
        let (status, public) = request(router, format!("/Journeys/shared/{token}"), None).await;
        assert_eq!(status, StatusCode::OK, "resolve share token: {public:?}");
        assert!(public["legs"][0]["trackedTrainState"]["customName"].is_null());
        assert!(public["legs"][0]["searchFilters"].is_null());
        assert!(public["openBreak"].is_null());
        assert_eq!(public["disrupted"], true);
        assert_eq!(public["legs"][0]["trackedTrainState"]["trainUid"], "TRIM01");
        let text = public.to_string();
        assert!(!text.contains("Mum train"), "{text}");
        assert!(!text.contains("user_missed"), "{text}");

        cleanup_user(&pool, owner_id).await;
    }

    /// Stage 2a of the opaque ids (DS-534): the anonymous share view serves `0`
    /// for every numeric id and `""` for the tracked train's `publicId`, and
    /// keeps the
    /// journey's and each leg's `publicId`; the owner's own read of the same
    /// journey still has both forms.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_by_share_token_serves_no_numeric_ids -- --ignored \
                --test-threads=1`"]
    async fn get_journey_by_share_token_serves_no_numeric_ids() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_id = "TEST-ROUTE-SHARE-NO-IDS-OWNER";
        let owner_token = seed_session(&pool, owner_id).await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "NOID01", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link"),
            Some(&owner_token),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "create share link: {body:?}");
        let token = body["token"].as_str().expect("token present").to_string();

        // The owner has the numeric ids and the opaque ones.
        let (status, owner) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(owner["id"], journey_id);
        assert!(owner["publicId"].as_str().unwrap().starts_with("j_"));
        let owner_leg = &owner["legs"][0];
        assert!(owner_leg["id"].is_i64(), "{owner_leg:?}");
        assert!(owner_leg["publicId"].as_str().unwrap().starts_with("l_"));
        let owner_state = &owner_leg["trackedTrainState"];
        assert!(owner_state["id"].is_i64(), "{owner_state:?}");
        assert!(owner_state["publicId"].as_str().unwrap().starts_with("t_"));

        // A link holder has the opaque journey and leg ids and nothing else
        // of the kind.
        let (status, public) =
            request(router.clone(), format!("/Journeys/shared/{token}"), None).await;
        assert_eq!(status, StatusCode::OK, "resolve share token: {public:?}");
        assert_eq!(public["id"], 0, "{public:?}");
        assert_eq!(public["publicId"], owner["publicId"]);
        assert!(public["sourceTemplateId"].is_null());
        let leg = public["legs"][0].as_object().expect("a leg object");
        assert_eq!(leg["id"], 0, "{leg:?}");
        assert_eq!(leg["publicId"], owner_leg["publicId"]);
        assert_eq!(leg["replacesLegIds"], serde_json::json!([]));
        assert_eq!(leg["replacesLegPublicIds"], serde_json::json!([]));
        let state = leg["trackedTrainState"]
            .as_object()
            .expect("a tracked train state");
        assert_eq!(state["trainUid"], "NOID01");
        assert_eq!(state["id"], 0, "{state:?}");
        assert_eq!(state["publicId"], "", "{state:?}");
        for key in [
            "journeyIds",
            "journeyPublicIds",
            "singleLegJourneyIds",
            "singleLegJourneyPublicIds",
        ] {
            assert!(!state.contains_key(key), "{key} in {state:?}");
        }
        let text = public.to_string();
        let owner_tracking_public_id = owner_state["publicId"].as_str().unwrap();
        assert!(!text.contains(owner_tracking_public_id), "{text}");
        // The owner's own ids are real ones, so the zeros above are a choice.
        for (what, id) in [
            ("journey", &owner["id"]),
            ("leg", &owner_leg["id"]),
            ("tracked train", &owner_state["id"]),
        ] {
            assert!(id.as_i64().unwrap() > 0, "{what} id is a real one");
        }

        cleanup_user(&pool, owner_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                create_journey_share_link_is_404_for_a_non_owner -- --ignored --test-threads=1`"]
    async fn create_journey_share_link_is_404_for_a_non_owner() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-SHARE-LINK-OWNER").await;
        let bystander_token = seed_session(&pool, "TEST-ROUTE-SHARE-LINK-BYSTANDER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "SHARE2", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (status, body) = post_json(
            router,
            format!("/Journeys/{journey_id}/share-link"),
            Some(&bystander_token),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("no journey with that id".to_string()));

        cleanup_user(&pool, "TEST-ROUTE-SHARE-LINK-OWNER").await;
        cleanup_user(&pool, "TEST-ROUTE-SHARE-LINK-BYSTANDER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_by_share_token_is_404_for_an_unknown_token -- --ignored \
                --test-threads=1`"]
    async fn get_journey_by_share_token_is_404_for_an_unknown_token() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let router = test_router(test_app(pool.clone()));

        let (status, _) = request(
            router,
            "/Journeys/shared/not-a-real-token".to_string(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_by_share_token_is_404_after_revoke -- --ignored --test-threads=1`"]
    async fn get_journey_by_share_token_is_404_after_revoke() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-SHARE-LINK-REVOKE-OWNER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "SHARE3", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (_, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link"),
            Some(&owner_token),
            serde_json::json!({}),
        )
        .await;
        let token = body["token"].as_str().expect("token present").to_string();

        let (status, body) =
            request(router.clone(), format!("/Journeys/shared/{token}"), None).await;
        assert_eq!(status, StatusCode::OK, "resolve before revoke: {body:?}");

        let (status, _) = delete_request(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = request(router, format!("/Journeys/shared/{token}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "revoked token must 404");

        cleanup_user(&pool, "TEST-ROUTE-SHARE-LINK-REVOKE-OWNER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_by_share_token_a_token_viewer_sees_no_owner_actions -- --ignored \
                --test-threads=1`"]
    async fn get_journey_by_share_token_a_token_viewer_sees_no_owner_actions() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-SHARE-LINK-VIEWER-OWNER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "SHARE4", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (_, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link"),
            Some(&owner_token),
            serde_json::json!({}),
        )
        .await;
        let token = body["token"].as_str().expect("token present").to_string();

        // A token-only viewer never gets to see or manage the very token
        // that let them in -- design doc §4.
        let (status, body) = request(router, format!("/Journeys/shared/{token}"), None).await;
        assert_eq!(status, StatusCode::OK, "resolve share token: {body:?}");
        assert_eq!(body["isOwner"], false);
        assert_eq!(body["shareLink"], Value::Null);

        cleanup_user(&pool, "TEST-ROUTE-SHARE-LINK-VIEWER-OWNER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                regenerating_a_share_link_invalidates_the_old_token -- --ignored \
                --test-threads=1`"]
    async fn regenerating_a_share_link_invalidates_the_old_token() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-SHARE-LINK-REGEN-OWNER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "SHARE5", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (_, first_body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link"),
            Some(&owner_token),
            serde_json::json!({}),
        )
        .await;
        let first_token = first_body["token"]
            .as_str()
            .expect("token present")
            .to_string();

        let (_, second_body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link"),
            Some(&owner_token),
            serde_json::json!({}),
        )
        .await;
        let second_token = second_body["token"]
            .as_str()
            .expect("token present")
            .to_string();
        assert_ne!(first_token, second_token);

        let (status, _) = request(
            router.clone(),
            format!("/Journeys/shared/{first_token}"),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "old token must 404 after regenerate"
        );

        let (status, _) = request(router, format!("/Journeys/shared/{second_token}"), None).await;
        assert_eq!(status, StatusCode::OK, "new token must still resolve");

        cleanup_user(&pool, "TEST-ROUTE-SHARE-LINK-REGEN-OWNER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_embeds_the_active_share_link_for_the_owner_only -- --ignored \
                --test-threads=1`"]
    async fn get_journey_embeds_the_active_share_link_for_the_owner_only() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner_token = seed_session(&pool, "TEST-ROUTE-SHARE-LINK-EMBED-OWNER").await;
        let member_token = seed_session(&pool, "TEST-ROUTE-SHARE-LINK-EMBED-MEMBER").await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "SHARE6", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (_, share_body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/share-link"),
            Some(&owner_token),
            serde_json::json!({}),
        )
        .await;
        let token = share_body["token"]
            .as_str()
            .expect("token present")
            .to_string();

        let (status, body) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "owner get journey: {body:?}");
        // Tokens are hashed at rest (L14): the owner sees that a link is
        // active, never its token again.
        assert!(
            body["shareLink"].is_object(),
            "owner should see the active link: {body:?}"
        );
        assert!(body["shareLink"]["token"].is_null());
        let _ = token;

        // Share the journey into a group both the owner and the member are
        // in -- same seeding as
        // `get_journey_a_group_member_can_read_a_shared_journey_the_owner_never_authorized`.
        let group_id = crate::data::groups::create_group(
            &pool,
            "Get Journey Share Link Embed Test",
            "TEST-ROUTE-SHARE-LINK-EMBED-OWNER",
        )
        .await
        .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-ROUTE-SHARE-LINK-EMBED-MEMBER")
        .execute(&pool)
        .await
        .expect("seed member");
        crate::data::groups::add_journey_to_group(
            &pool,
            &group_id,
            journey_id,
            "TEST-ROUTE-SHARE-LINK-EMBED-OWNER",
        )
        .await
        .expect("share journey");

        let (status, body) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&member_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "member get journey: {body:?}");
        assert_eq!(body["isOwner"], false);
        assert_eq!(
            body["shareLink"],
            Value::Null,
            "a group member can read the journey but must never see its owner's share token"
        );

        cleanup_group(&pool, &group_id).await;
        cleanup_user(&pool, "TEST-ROUTE-SHARE-LINK-EMBED-OWNER").await;
        cleanup_user(&pool, "TEST-ROUTE-SHARE-LINK-EMBED-MEMBER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                get_journey_lists_the_groups_it_is_shared_with_for_the_owner_only -- --ignored \
                --test-threads=1`"]
    async fn get_journey_lists_the_groups_it_is_shared_with_for_the_owner_only() {
        let pool = connect().await;
        let _trains = crate::test_support::fixture_trains_cleanup(&pool).await;
        let owner = "TEST-ROUTE-SHARED-WITH-OWNER";
        let member = "TEST-ROUTE-SHARED-WITH-MEMBER";
        let owner_token = seed_session(&pool, owner).await;
        let member_token = seed_session(&pool, member).await;
        let router = test_router(test_app(pool.clone()));

        let (_, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&owner_token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": "SHARE7", "serviceDate": "2026-09-22" }
            }),
        )
        .await;
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");

        let (_, body) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(body["sharedWithGroups"], serde_json::json!([]));

        let group_id = crate::data::groups::create_group(&pool, "Shared With Test", owner)
            .await
            .expect("create group");
        let other_group_id = crate::data::groups::create_group(&pool, "Not Shared Test", owner)
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind(member)
        .execute(&pool)
        .await
        .expect("seed member");
        crate::data::groups::add_journey_to_group(&pool, &group_id, journey_id, owner)
            .await
            .expect("share journey");

        let (status, body) = request(
            router.clone(),
            format!("/Journeys/{journey_id}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "owner get journey: {body:?}");
        assert_eq!(
            body["sharedWithGroups"],
            serde_json::json!([{ "id": group_id, "name": "Shared With Test" }])
        );

        let (status, body) = request(
            router,
            format!("/Journeys/{journey_id}"),
            Some(&member_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "member get journey: {body:?}");
        assert_eq!(
            body["sharedWithGroups"],
            serde_json::json!([]),
            "a group member must not learn which groups the owner shared it into"
        );

        cleanup_group(&pool, &group_id).await;
        cleanup_group(&pool, &other_group_id).await;
        cleanup_user(&pool, owner).await;
        cleanup_user(&pool, member).await;
    }

    /// L10 (2026-09-26 review): `POST /Journeys` refuses a new journey once
    /// the caller has `MAX_JOURNEYS_PER_USER` hand-created ones, and
    /// journeys materialized from a template don't count towards it.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                post_journey_enforces_the_per_user_hand_created_journey_cap \
                -- --ignored --test-threads=1`"]
    async fn post_journey_enforces_the_per_user_hand_created_journey_cap() {
        let user = "TEST-ROUTE-JOURNEY-CAP";
        let pool = connect().await;
        cleanup_user(&pool, user).await;
        let token = seed_session(&pool, user).await;
        let router = test_router(test_app(pool.clone()));
        let window_leg = serde_json::json!({
            "leg": {
                "mode": "window",
                "originCrs": "WAT",
                "destinationCrs": "RDG",
                "serviceDate": "2026-09-22",
                "departWindow": { "after": "08:00:00" }
            }
        });

        sqlx::query("INSERT INTO journeys (user_id) SELECT $1 FROM generate_series(1, $2::int)")
            .bind(user)
            .bind((journeys::MAX_JOURNEYS_PER_USER - 1) as i32)
            .execute(&pool)
            .await
            .expect("seed hand-created journeys up to one below the cap");
        // Template-materialized journeys are excluded from the count.
        let template_id: i64 =
            sqlx::query_scalar("INSERT INTO journey_templates (user_id) VALUES ($1) RETURNING id")
                .bind(user)
                .fetch_one(&pool)
                .await
                .expect("seed a template");
        sqlx::query(
            "INSERT INTO journeys (user_id, source_template_id) \
             SELECT $1, $2 FROM generate_series(1, 5)",
        )
        .bind(user)
        .bind(template_id)
        .execute(&pool)
        .await
        .expect("seed template-materialized journeys");

        let (status, body) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            window_leg.clone(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the journey landing ON the cap: {body:?}"
        );

        let (status, body) =
            post_json(router, "/Journeys".to_string(), Some(&token), window_leg).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert!(
            body.as_str().is_some_and(|b| b.contains("maximum")),
            "{body:?}"
        );
        let manual: i64 = journeys::count_manual_journeys_for_user(&pool, user)
            .await
            .expect("count");
        assert_eq!(manual, journeys::MAX_JOURNEYS_PER_USER);

        cleanup_user(&pool, user).await;
        sqlx::query("DELETE FROM journey_templates WHERE user_id = $1")
            .bind(user)
            .execute(&pool)
            .await
            .ok();
    }

    /// L11 (2026-09-26 review): all three journeys routes that take a
    /// caller-typed `trainUid` -- `POST /Journeys` (knownTrain),
    /// `POST /Journeys/{id}/legs` (knownTrain) and
    /// `POST /Journeys/{id}/legs/{legId}/train` -- uppercase it, so a
    /// lowercase uid resolves to the same uppercase `trains` row as CIF's
    /// own and never mints a lowercase one.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                journeys_routes_uppercase_a_caller_typed_train_uid \
                -- --ignored --test-threads=1`"]
    async fn journeys_routes_uppercase_a_caller_typed_train_uid() {
        let user = "TEST-ROUTE-JOURNEY-UID-CASE";
        let uids = ["JCASE1", "JCASE2", "JCASE3"];
        let pool = connect().await;
        cleanup_user(&pool, user).await;
        let token = seed_session(&pool, user).await;
        let router = test_router(test_app(pool.clone()));
        let date = "2026-09-22";

        // POST /Journeys, knownTrain.
        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({
                "leg": { "mode": "knownTrain", "trainUid": " jcase1 ", "serviceDate": date }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let journey_id = created["journeyId"].as_i64().expect("journeyId");

        // POST /Journeys/{id}/legs, knownTrain.
        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs"),
            Some(&token),
            serde_json::json!({ "mode": "knownTrain", "trainUid": "jCaSe2", "serviceDate": date }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        // POST /Journeys/{id}/legs/{legId}/train, on a window leg.
        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs"),
            Some(&token),
            serde_json::json!({
                "mode": "window",
                "originCrs": "WAT",
                "destinationCrs": "RDG",
                "serviceDate": date,
                "departWindow": { "after": "08:00:00" }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let window_leg_id = body["legId"].as_i64().expect("legId");
        let (status, body) = post_json(
            router,
            format!("/Journeys/{journey_id}/legs/{window_leg_id}/train"),
            Some(&token),
            serde_json::json!({ "trainUid": "jcase3", "serviceDate": date }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        let tracked: Vec<String> = sqlx::query_scalar(
            "SELECT t.train_uid FROM train_subscriptions s JOIN trains t ON t.id = s.trains_id \
             WHERE s.user_id = $1 ORDER BY t.train_uid",
        )
        .bind(user)
        .fetch_all(&pool)
        .await
        .expect("read tracked uids");
        assert_eq!(tracked, uids.to_vec());
        let stray: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM trains WHERE UPPER(BTRIM(train_uid)) = ANY($1) \
             AND train_uid <> ALL($1)",
        )
        .bind(uids.to_vec())
        .fetch_one(&pool)
        .await
        .expect("count stray rows");
        assert_eq!(stray, 0, "no non-uppercase trains row may be minted");

        cleanup_user(&pool, user).await;
        sqlx::query("DELETE FROM trains WHERE train_uid = ANY($1)")
            .bind(uids.to_vec())
            .execute(&pool)
            .await
            .ok();
    }

    /// 2026-10-08: `knownTrain` and `window` legs, on both `POST /Journeys`
    /// and `POST /Journeys/{id}/legs`, and a leg's train pick, get the
    /// pin's 28-day horizon and its copy. Nothing is minted for a refusal.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                journey_legs_past_the_tracking_horizon_are_refused -- --ignored --test-threads=1`"]
    async fn journey_legs_past_the_tracking_horizon_are_refused() {
        let pool = connect().await;
        let user = "TEST-ROUTE-LEG-HORIZON";
        cleanup_user(&pool, user).await;
        let token = seed_session(&pool, user).await;
        let router = test_router(test_app(pool.clone()));
        let today = crate::routes::london_today();
        let last = today + chrono::Duration::days(crate::data::train_tracking::PIN_MAX_DAYS_AHEAD);
        let too_far = last + chrono::Duration::days(1);
        let message = crate::data::train_tracking::too_far_ahead_message();
        let uid = "LIMHZ1";
        sqlx::query("DELETE FROM trains WHERE train_uid = $1")
            .bind(uid)
            .execute(&pool)
            .await
            .expect("clear fixture trains rows");

        let known_train = |date: chrono::NaiveDate| serde_json::json!({ "mode": "knownTrain", "trainUid": uid, "serviceDate": date });
        let window = |date: chrono::NaiveDate| {
            serde_json::json!({
                "mode": "window",
                "originCrs": "WAT",
                "destinationCrs": "RDG",
                "serviceDate": date,
                "departWindow": { "after": "08:00:00", "before": "11:00:00" }
            })
        };

        for leg in [known_train(too_far), window(too_far)] {
            let (status, body) = post_json(
                router.clone(),
                "/Journeys".to_string(),
                Some(&token),
                serde_json::json!({ "leg": leg }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{leg}: {body:?}");
            assert_eq!(body, Value::String(message.clone()), "{leg}");
        }

        // The last day is still fine; it gives the journey to add legs to.
        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": window(last) }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "window leg on the last day: {created:?}"
        );
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");

        for leg in [known_train(too_far), window(too_far)] {
            let (status, body) = post_json(
                router.clone(),
                format!("/Journeys/{journey_id}/legs"),
                Some(&token),
                leg.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "added {leg}: {body:?}");
            assert_eq!(body, Value::String(message.clone()), "added {leg}");
        }

        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({ "trainUid": uid, "serviceDate": too_far }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "train pick: {body:?}");
        assert_eq!(body, Value::String(message.clone()));

        let legs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM journey_legs jl JOIN journeys j ON j.id = jl.journey_id \
             WHERE j.user_id = $1",
        )
        .bind(user)
        .fetch_one(&pool)
        .await
        .expect("count legs");
        assert_eq!(legs, 1, "only the last-day window leg exists");
        let minted: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM trains WHERE train_uid = $1")
            .bind(uid)
            .fetch_one(&pool)
            .await
            .expect("count trains rows");
        assert_eq!(minted, 0, "a refused leg must not mint a trains row");

        cleanup_user(&pool, user).await;
    }

    /// 2026-10-08: the pin's per-user cap on upcoming subscriptions applies
    /// to every leg type and a leg's train pick, not only pin-mode legs. A
    /// `knownTrain` leg for a train the user already tracks reuses that
    /// subscription, so it is still allowed at the cap.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                the_upcoming_pin_cap_applies_across_leg_types -- --ignored --test-threads=1`"]
    async fn the_upcoming_pin_cap_applies_across_leg_types() {
        let pool = connect().await;
        let user = "TEST-ROUTE-LEG-CAP";
        cleanup_user(&pool, user).await;
        let token = seed_session(&pool, user).await;
        let router = test_router(test_app(pool.clone()));
        let today = crate::routes::london_today();
        let tracked_uid = "LIMCP1";
        let new_uid = "LIMCP2";
        sqlx::query("DELETE FROM trains WHERE train_uid = ANY($1)")
            .bind(vec![tracked_uid, new_uid])
            .execute(&pool)
            .await
            .expect("clear fixture trains rows");

        // A journey (one window leg) and one tracked train, before the cap.
        let (status, created) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": {
                "mode": "window",
                "originCrs": "WAT",
                "destinationCrs": "RDG",
                "serviceDate": today,
                "departWindow": { "after": "08:00:00", "before": "11:00:00" }
            } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let journey_id = created["journeyId"].as_i64().expect("journeyId present");
        let leg_id = created["legId"].as_i64().expect("legId present");
        let (status, body) = post_json(
            router.clone(),
            "/Journeys".to_string(),
            Some(&token),
            serde_json::json!({ "leg": {
                "mode": "knownTrain", "trainUid": tracked_uid, "serviceDate": today
            } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        // Plain pins up to the cap.
        sqlx::query(
            "INSERT INTO train_subscriptions (user_id, service_date, pin_origin_crs, pin_scheduled_departure) \
             SELECT $1, $2, 'WAT', NOW() + INTERVAL '1 hour' FROM generate_series(1, $3)",
        )
        .bind(user)
        .bind(today)
        .bind((crate::data::train_tracking::MAX_FUTURE_PINS_PER_USER - 1) as i32)
        .execute(&pool)
        .await
        .expect("seed pins up to the cap");
        let cap_message = crate::data::train_tracking::pin_cap_message();

        let new_known_train =
            serde_json::json!({ "mode": "knownTrain", "trainUid": new_uid, "serviceDate": today });
        let new_window = serde_json::json!({
            "mode": "window",
            "originCrs": "WAT",
            "destinationCrs": "RDG",
            "serviceDate": today,
            "arriveWindow": { "after": null, "before": "18:00:00" }
        });
        for leg in [&new_known_train, &new_window] {
            let (status, body) = post_json(
                router.clone(),
                "/Journeys".to_string(),
                Some(&token),
                serde_json::json!({ "leg": leg }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{leg}: {body:?}");
            assert_eq!(body, Value::String(cap_message.clone()), "{leg}");
            let (status, body) = post_json(
                router.clone(),
                format!("/Journeys/{journey_id}/legs"),
                Some(&token),
                leg.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "added {leg}: {body:?}");
            assert_eq!(body, Value::String(cap_message.clone()), "added {leg}");
        }
        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({ "trainUid": new_uid, "serviceDate": today }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "train pick: {body:?}");
        assert_eq!(body, Value::String(cap_message.clone()));

        // A train the user already tracks adds no subscription.
        let (status, body) = post_json(
            router.clone(),
            format!("/Journeys/{journey_id}/legs/{leg_id}/train"),
            Some(&token),
            serde_json::json!({ "trainUid": tracked_uid, "serviceDate": today }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "pick of an already-tracked train: {body:?}"
        );

        let minted: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM trains WHERE train_uid = $1")
            .bind(new_uid)
            .fetch_one(&pool)
            .await
            .expect("count trains rows");
        assert_eq!(minted, 0, "a refused leg must not mint a trains row");

        cleanup_user(&pool, user).await;
        sqlx::query("DELETE FROM trains WHERE train_uid = ANY($1)")
            .bind(vec![tracked_uid, new_uid])
            .execute(&pool)
            .await
            .ok();
    }
}
