//! A journey leg's ticket details and its Delay Repay estimate
//! (2026-11-06; `data::leg_tickets`):
//!
//! | Route | What |
//! |---|---|
//! | `PUT /Journeys/{id}/legs/{legId}/ticket` | Save the leg's ticket type, one-company flag and name |
//! | `DELETE /Journeys/{id}/legs/{legId}/ticket` | Remove them |
//! | `POST /Journeys/{id}/legs/{legId}/ticket/pkpass` | Read an Apple Wallet pass into a prefill (nothing saved) |
//!
//! The prefill carries a `prefillToken` (`ticket_prefill`); a save with
//! `source: "wallet"` is accepted only with it, so the source and the
//! departure say a pass really was read for the leg.
//!
//! All three are the owner's only, cookie sessions only, 404 for anyone
//! else. `GET /Journeys/{id}` serves each of the owner's train legs'
//! `ticket` and `delayRepay` ([`leg_delay_repays`]): the estimate needs no
//! ticket, which only says single or return (the 120-minute band) and
//! which company's scheme applies when it is valid on one only.
//!
//! The Wallet parse runs in the resource-limited child process
//! (`data::ticket_subprocess`) after the cheap structural pre-checks
//! (`data::ticket_precheck`), as it did on the `/Train/.../tickets/pkpass`
//! routes this replaces.

use std::sync::LazyLock;

use axum::Json;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::app::{App, Router};
use crate::auth::AuthenticatedUser;
use crate::data::leg_tickets::{
    self, LegLookup, LegTicket, TicketDetails, TicketSource, TicketType,
};
use crate::data::schedule_services::{ServiceMode, ServiceModeFields};
use crate::data::ticket_subprocess::{ParseFailure, TicketKind, TicketParser};
use crate::data::{delay_repay_rules, ticket_extraction, ticket_precheck, ticket_subprocess};
use crate::routes::journey_ref::{JourneyId, LegId};

pub fn router() -> Router {
    Router::new()
        .route(
            "/Journeys/{journey_id}/legs/{leg_id}/ticket",
            axum::routing::put(put_leg_ticket).delete(delete_leg_ticket),
        )
        .route(
            "/Journeys/{journey_id}/legs/{leg_id}/ticket/pkpass",
            // 8 MiB: generous for a real Wallet pass (tens of KB to low MB),
            // bounded against abuse; `ticket_precheck` holds the same cap.
            axum::routing::post(post_leg_ticket_pkpass).layer(DefaultBodyLimit::max(
                ticket_precheck::MAX_PKPASS_UPLOAD_BYTES,
            )),
        )
}

/// `PUT /Journeys/{id}/legs/{legId}/ticket`'s body.
#[derive(Debug, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(rename = "LegTicketRequest", optional_fields = nullable)]
pub(crate) struct LegTicketBody {
    ticket_type: TicketType,
    /// Valid on the leg's train company's trains only.
    #[serde(default)]
    operator_only: bool,
    /// Absent, `null` or blank: no name.
    #[serde(default)]
    name: Option<String>,
    /// `wallet` when the details came from a Wallet pass prefill (with its
    /// `prefillToken`, or when re-saving a ticket already saved from a
    /// pass); `manual` when absent.
    #[serde(default)]
    source: Option<TicketSource>,
    /// The prefill's departure, kept with a `wallet` source only.
    #[serde(default)]
    departure_date: Option<DateTime<Utc>>,
    /// The `prefillToken` the pass upload for this leg answered with; what
    /// a `wallet` source and `departureDate` are checked against.
    #[serde(default)]
    prefill_token: Option<String>,
}

fn not_found() -> (StatusCode, String) {
    (
        StatusCode::NOT_FOUND,
        "no journey leg with that id".to_string(),
    )
}

/// The 409 for a leg with no train to keep ticket details on.
const NO_TRAIN_MESSAGE: &str = "Pick this leg's train first, then add your ticket.";

/// The 400 for a one-company ticket on a train whose company isn't known.
const NO_OPERATOR_MESSAGE: &str = "We don't know which company runs this train yet, so we \
    can't save the ticket as valid on that company only.";

/// The 400 for a `wallet` source with nothing to show a pass was read.
const WALLET_UNPROVEN_MESSAGE: &str = "Add the Wallet pass to this leg again, or save the \
    ticket without it.";

/// Whether a `wallet` save has its proof: the token the pass upload for this
/// leg gave (same departure, unexpired), or a ticket already saved from a
/// pass whose departure is unchanged (a rename, say).
async fn wallet_proven(
    app: &App,
    user_id: &str,
    leg_id: i64,
    subscription_id: i64,
    body: &LegTicketBody,
) -> Result<bool, (StatusCode, String)> {
    if let Some(token) = &body.prefill_token
        && crate::ticket_prefill::verify(
            &app.config.sso_client_secret,
            user_id,
            leg_id,
            body.departure_date,
            token,
            Utc::now(),
        )
    {
        return Ok(true);
    }
    Ok(
        leg_tickets::for_subscriptions(&app.database, user_id, &[subscription_id])
            .await
            .map_err(internal_error("read ticket details"))?
            .remove(&subscription_id)
            .is_some_and(|saved| {
                saved.source == TicketSource::Wallet && saved.departure_date == body.departure_date
            }),
    )
}

async fn put_leg_ticket(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    LegId(leg_id): LegId,
    Json(body): Json<LegTicketBody>,
) -> Result<Json<LegTicket>, (StatusCode, String)> {
    let name = crate::data::train_tracking::validate_custom_name(body.name.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    let (subscription_id, train_uid, service_date) =
        match leg_tickets::lookup_leg(&app.database, &user.id, journey_id, leg_id)
            .await
            .map_err(internal_error("read journey leg"))?
        {
            LegLookup::NotFound => return Err(not_found()),
            LegLookup::NoTrain => {
                return Err((StatusCode::CONFLICT, NO_TRAIN_MESSAGE.to_string()));
            }
            LegLookup::Train {
                subscription_id,
                train_uid,
                service_date,
            } => (subscription_id, train_uid, service_date),
        };
    if body.source == Some(TicketSource::Wallet)
        && !wallet_proven(&app, &user.id, leg_id, subscription_id, &body).await?
    {
        return Err((StatusCode::BAD_REQUEST, WALLET_UNPROVEN_MESSAGE.to_string()));
    }
    let operator_code = if body.operator_only {
        let code = match train_uid.as_deref() {
            Some(uid) => {
                crate::data::train_operator::operator_for_train(&app.database, uid, service_date)
                    .await
                    .map_err(internal_error("read the train's operator"))?
                    .map(|operator| operator.code)
            }
            None => None,
        };
        // A train no longer held keeps the company it was saved with.
        let code = match code {
            Some(code) => Some(code),
            None => leg_tickets::for_subscriptions(&app.database, &user.id, &[subscription_id])
                .await
                .map_err(internal_error("read ticket details"))?
                .remove(&subscription_id)
                .and_then(|ticket| ticket.operator_code),
        };
        Some(code.ok_or((StatusCode::BAD_REQUEST, NO_OPERATOR_MESSAGE.to_string()))?)
    } else {
        None
    };
    let ticket = leg_tickets::set_for_subscription(
        &app.database,
        &user.id,
        subscription_id,
        &TicketDetails {
            ticket_type: body.ticket_type,
            operator_code,
            name,
            source: body.source.unwrap_or(TicketSource::Manual),
            departure_date: body.departure_date,
        },
    )
    .await
    .map_err(internal_error("save ticket details"))?
    .ok_or_else(not_found)?;
    Ok(Json(ticket))
}

async fn delete_leg_ticket(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    LegId(leg_id): LegId,
) -> Result<StatusCode, (StatusCode, String)> {
    match leg_tickets::lookup_leg(&app.database, &user.id, journey_id, leg_id)
        .await
        .map_err(internal_error("read journey leg"))?
    {
        LegLookup::NotFound => Err(not_found()),
        LegLookup::NoTrain => Ok(StatusCode::NO_CONTENT),
        LegLookup::Train {
            subscription_id, ..
        } => {
            leg_tickets::clear_for_subscription(&app.database, &user.id, subscription_id)
                .await
                .map_err(internal_error("remove ticket details"))?;
            Ok(StatusCode::NO_CONTENT)
        }
    }
}

/// What a Wallet pass says, for the leg's ticket form to show before the
/// owner saves it. Nothing is stored.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "LegTicketPrefill")]
pub(crate) struct LegTicketPrefill {
    ticket_type: TicketType,
    /// The pass's ticket type says it is for one company only.
    operator_only: bool,
    /// The ticket type as the pass printed it.
    ticket_type_text: Option<String>,
    /// The departure the pass gives, when it gives one.
    departure_date: Option<DateTime<Utc>>,
    /// Whether that departure is on the leg's own date (London); `null`
    /// when the pass gives none.
    departure_date_matches_leg: Option<bool>,
    /// Send this back with `source: "wallet"` and the `departureDate` above
    /// to save the pass's details as from a pass; good for an hour, for
    /// this leg only.
    prefill_token: String,
}

fn prefill(
    ticket: &ticket_extraction::PartialTicket,
    leg_date: chrono::NaiveDate,
    prefill_token: String,
) -> LegTicketPrefill {
    let text = ticket
        .ticket_type
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    LegTicketPrefill {
        ticket_type: TicketType::from_text(text),
        operator_only: text.is_some_and(|t| {
            t.to_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| w == "only")
        }),
        ticket_type_text: text.map(str::to_string),
        departure_date: ticket.current_departure_date,
        departure_date_matches_leg: ticket
            .current_departure_date
            .map(|at| common::zone::london_date(at) == leg_date),
        prefill_token,
    }
}

/// `POST /Journeys/{id}/legs/{legId}/ticket/pkpass`: one multipart field,
/// `file`. REVIEW-BEFORE-SAVE: the parse touches no database; the owner
/// saves the prefill with `PUT .../ticket`.
async fn post_leg_ticket_pkpass(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    LegId(leg_id): LegId,
    multipart: Multipart,
) -> Result<Json<LegTicketPrefill>, PkpassUploadError> {
    let leg_date = match leg_tickets::lookup_leg(&app.database, &user.id, journey_id, leg_id)
        .await
        .map_err(internal_error("read journey leg"))?
    {
        LegLookup::NotFound => return Err(not_found().into()),
        LegLookup::NoTrain => {
            return Err((StatusCode::CONFLICT, NO_TRAIN_MESSAGE.to_string()).into());
        }
        LegLookup::Train { service_date, .. } => service_date,
    };
    let ticket = handle_pkpass_upload(&TICKET_PARSER, &user.id, multipart).await?;
    let token = crate::ticket_prefill::issue(
        &app.config.sso_client_secret,
        &user.id,
        leg_id,
        ticket.current_departure_date,
        Utc::now(),
    )
    .ok_or_else(|| internal_error("sign the pass prefill")(anyhow::anyhow!("MAC key rejected")))?;
    Ok(Json(prefill(&ticket, leg_date, token)))
}

/// The `Retry-After` of a 429 from [`post_leg_ticket_pkpass`], in seconds.
/// The parse it waits for ends by [`TICKET_PARSE_TIMEOUT`] at the latest and
/// normally much sooner.
const ALREADY_PARSING_RETRY_AFTER_SECS: u64 = 2;

/// A failed upload: a status and a plain-text message, with `Retry-After` on
/// a 429 as on every other 429 the api sends.
struct PkpassUploadError(StatusCode, String);

impl From<(StatusCode, String)> for PkpassUploadError {
    fn from((status, message): (StatusCode, String)) -> Self {
        Self(status, message)
    }
}

impl IntoResponse for PkpassUploadError {
    fn into_response(self) -> Response {
        let Self(status, message) = self;
        let mut response = (status, message).into_response();
        if status == StatusCode::TOO_MANY_REQUESTS {
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from(ALREADY_PARSING_RETRY_AFTER_SECS),
            );
        }
        response
    }
}

/// Read the file, pre-check it, parse it in a child process.
///
/// 1. [`ticket_precheck`] rejects the common pathological shapes (wrong
///    magic bytes, zip bombs, nested archives, ZIP64) with a 413/415/422
///    and a specific message, before a slot is taken or a process started.
/// 2. [`ticket_subprocess::TicketParser`] runs the real parse in
///    `api parse-ticket pkpass`, a child with `RLIMIT_AS`/`RLIMIT_CPU`,
///    `SIGKILLed` at [`TICKET_PARSE_TIMEOUT`] (504) or when this future is
///    dropped. Its slots count live children, so a stuck parse holds a slot
///    for at most the timeout. It runs one parse at a time per user.
///
/// Status mapping: see [`ticket_parse_failure_response`].
async fn handle_pkpass_upload(
    parser: &TicketParser,
    user_id: &str,
    mut multipart: Multipart,
) -> Result<ticket_extraction::PartialTicket, (StatusCode, String)> {
    let bytes = read_single_file_field(&mut multipart, "file").await?;
    if let Err(rejection) = ticket_precheck::precheck_pkpass(&bytes) {
        return Err(ticket_precheck_response(&rejection));
    }
    parser
        .parse(user_id, TicketKind::Pkpass, bytes)
        .await
        .map_err(ticket_parse_failure_response)
}

fn ticket_precheck_response(rejection: &ticket_precheck::Rejection) -> (StatusCode, String) {
    let status = match rejection {
        ticket_precheck::Rejection::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        ticket_precheck::Rejection::WrongType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ticket_precheck::Rejection::Unacceptable(_) => StatusCode::UNPROCESSABLE_ENTITY,
    };
    (status, rejection.message().to_string())
}

/// `Busy` 503, `AlreadyParsing` 429, `TimedOut` 504, `Unparseable`/`ChildDied`
/// 422 (a file that crashes or exhausts the parser is a bad file, not a
/// server fault; the detail goes to the log), `Internal` 500.
fn ticket_parse_failure_response(failure: ParseFailure) -> (StatusCode, String) {
    match failure {
        ParseFailure::Busy => (
            StatusCode::SERVICE_UNAVAILABLE,
            "too many ticket uploads are being processed right now; please retry in a moment"
                .to_string(),
        ),
        ParseFailure::AlreadyParsing => (
            StatusCode::TOO_MANY_REQUESTS,
            "your last ticket upload is still being processed; please retry in a moment"
                .to_string(),
        ),
        ParseFailure::Unparseable(err) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("could not read this as a train .pkpass: {err}"),
        ),
        ParseFailure::TimedOut => (
            StatusCode::GATEWAY_TIMEOUT,
            "reading this ticket took too long; try a smaller or simpler file".to_string(),
        ),
        ParseFailure::ChildDied { status, stderr } => {
            tracing::warn!(
                %status,
                stderr = %stderr.trim(),
                "ticket parse child died (resource limit or crash)"
            );
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "could not read this as a train .pkpass: the file needed more memory or CPU \
                 than any ticket should"
                    .to_string(),
            )
        }
        ParseFailure::Internal(err) => {
            tracing::error!(error = ?err, "ticket parse child failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to parse the ticket file".to_string(),
            )
        }
    }
}

/// Wall-clock budget for one ticket parse -- generous for any legitimate
/// pass (well under a second). On expiry the child is `SIGKILLed` and
/// reaped, and its slot freed, before the 504 is sent.
const TICKET_PARSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The process-wide parser behind the upload route. Children are
/// re-executions of this very binary (`current_exe`, `/usr/local/bin/api`
/// in the image); see `data::ticket_subprocess`'s module doc.
static TICKET_PARSER: LazyLock<TicketParser> = LazyLock::new(|| {
    let exe = std::env::current_exe().unwrap_or_else(|err| {
        tracing::warn!(error = ?err, "current_exe failed; re-executing via /proc/self/exe");
        std::path::PathBuf::from("/proc/self/exe")
    });
    TicketParser::new(
        exe,
        TICKET_PARSE_PERMITS,
        TICKET_PARSE_TIMEOUT,
        ticket_subprocess::ChildLimits::default(),
    )
});

/// Live parse children allowed at once (M13, 2026-09-26 review). Beyond
/// this an upload is refused immediately with a 503, not queued -- same
/// shedding posture as `data::trip_plan_slots`. 4 bounds the worst case
/// at 4 x `ChildLimits::address_space_bytes` (256 MiB) = 1 GiB of memory.
/// Since the children are killed at [`TICKET_PARSE_TIMEOUT`], a flood of
/// pathological uploads can hold every slot for at most that long.
const TICKET_PARSE_PERMITS: usize = 4;

/// Reads the single multipart field named `field_name` into memory.
async fn read_single_file_field(
    multipart: &mut Multipart,
    field_name: &str,
) -> Result<Vec<u8>, (StatusCode, String)> {
    while let Some(field) = multipart
        .next_field()
        .await
        // `MultipartError::status` is 413 when the body hit
        // `DefaultBodyLimit`, 400 otherwise.
        .map_err(|err| (err.status(), format!("malformed upload: {err}")))?
    {
        if field.name() == Some(field_name) {
            let bytes = field
                .bytes()
                .await
                .map_err(|err| (err.status(), format!("failed to read upload: {err}")))?;
            return Ok(bytes.to_vec());
        }
    }
    Err((
        StatusCode::BAD_REQUEST,
        format!("no '{field_name}' field in upload"),
    ))
}

fn internal_error(operation: &'static str) -> impl Fn(anyhow::Error) -> (StatusCode, String) {
    move |err| {
        if let Some(unavailable) = crate::unavailable::response_for(&err) {
            return unavailable;
        }
        tracing::error!(error = ?err, operation, "journey ticket request failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to {operation}"),
        )
    }
}

// ---------------------------------------------------------------------------
// Delay Repay on a leg
// ---------------------------------------------------------------------------

/// A train leg's Delay Repay estimate, as `GET /Journeys/{id}` serves it
/// on each of the owner's tracked GB train legs (`delayRepay`). The same
/// fields the per-ticket route served until 2026-11.
#[derive(Debug, Clone, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "LegDelayRepay")]
#[schemars(rename = "LegDelayRepay")]
pub(crate) struct LegDelayRepay {
    /// The delay, where it was measured, the outcome at the destination,
    /// the scheme and the estimate, the claim link and the disclaimer.
    /// `claimUrl` and `disclaimer` are always populated, independent of
    /// `estimate`.
    #[serde(flatten)]
    pub delay_repay: delay_repay_rules::DelayRepayFields,
    /// `serviceMode`/`liveTracking` of the service.
    #[serde(flatten)]
    pub service: ServiceModeFields,
    /// Why there is no delay at all, when that is known up front: a bus or
    /// ferry is never reported live, so its delay cannot be measured.
    /// `None` for a train.
    pub unmeasurable_reason: Option<&'static str>,
    /// Whether the leg's ticket details say single or return; `false`
    /// means the 120-minute band shows both readings.
    pub ticket_known: bool,
    /// Where the passenger boards: the leg's origin, else the tracked
    /// train's pinned boarding station. `null` when neither is known
    /// (additive, DS-638).
    pub boarding_crs: Option<String>,
    /// When the train ACTUALLY left `boardingCrs`, as TRUST reported it
    /// (RFC 3339). `null` when no departure was reported there (TRUST only
    /// reports at timing points, so a boarding station that is not one never
    /// has one), for a bus or ferry, and for a leg whose train data was
    /// pruned. Never an estimate or the booked time.
    pub boarding_actual_departure: Option<DateTime<Utc>>,
    /// `boardingActualDeparture` minus the booked PUBLIC departure there, in
    /// whole minutes (positive is late, truncated toward zero). `null` when
    /// either is missing.
    pub boarding_delay_minutes: Option<i32>,
    /// Which baseline `boardingDelayMinutes` used, spelled as `delayBasis`;
    /// `null` exactly when `boardingDelayMinutes` is. It can differ from
    /// `delayBasis`: each is judged on its own station's times.
    pub boarding_delay_basis: Option<crate::data::stop_delay::DelayBasis>,
}

/// [`LegDelayRepay::unmeasurable_reason`] for a bus or ferry.
pub(crate) const TIMETABLE_ONLY_DELAY_REPAY_REASON: &str = "Buses and ferries aren't tracked \
    live, so we can't measure a delay on this leg. If it ran late, claim with the operator \
    using the times you recorded.";

/// What was read about one leg's train, for [`build_leg_delay_repay`].
#[derive(Debug, Default)]
pub(crate) struct DelayRepayReadings {
    /// The delay against the public arrival at `measured_at_crs`.
    pub delay: Option<crate::data::stop_delay::StopDelay>,
    pub outcome: Option<delay_repay_rules::Outcome>,
    /// The train's ATOC code, from its schedule.
    pub atoc_code: Option<String>,
    pub measured_at_crs: Option<String>,
    pub measured_at_name: Option<String>,
    /// The boarding station (`LegDelayRepay::boarding_crs`).
    pub boarding_crs: Option<String>,
    /// The train's reported departure from it, when there was one.
    pub boarding: Option<crate::data::boarding_departure::BoardingDeparture>,
}

/// Pure response assembly, given no I/O capability of any kind,
/// consistent with this whole feature's "the estimator's own call sites
/// stay provably read-only/pure" posture (`delay_repay_rules`' module
/// doc). A bus or ferry (`mode`) never has a delay or an outcome: they are
/// dropped, and the response says why in `unmeasurable_reason`.
pub(crate) fn build_leg_delay_repay(
    ticket: Option<&LegTicket>,
    readings: &DelayRepayReadings,
    mode: ServiceMode,
) -> LegDelayRepay {
    let live = mode.live_tracking();
    let ticket_type = ticket.map(LegTicket::kind_text);
    let boarding = readings.boarding.filter(|_| live);
    let boarding_delay = boarding.and_then(|b| b.delay);
    LegDelayRepay {
        delay_repay: delay_repay_rules::assess(delay_repay_rules::AssessInputs {
            operator: ticket.and_then(LegTicket::operator),
            ticket_type,
            atoc_code: readings.atoc_code.as_deref(),
            delay: readings.delay.filter(|_| live),
            outcome: readings.outcome.filter(|_| live),
            measured_at_crs: readings.measured_at_crs.as_deref(),
            measured_at_name: readings.measured_at_name.as_deref(),
        }),
        service: ServiceModeFields(mode),
        unmeasurable_reason: mode
            .is_timetable_only()
            .then_some(TIMETABLE_ONLY_DELAY_REPAY_REASON),
        ticket_known: delay_repay_rules::ticket_kind(ticket_type)
            != delay_repay_rules::TicketKind::Unknown,
        boarding_crs: readings.boarding_crs.clone(),
        boarding_actual_departure: boarding.map(|b| b.actual),
        boarding_delay_minutes: boarding_delay.map(|d| d.minutes),
        boarding_delay_basis: boarding_delay.map(|d| d.basis),
    }
}

/// Where the passenger boards: the leg's own origin, else the train's pin
/// origin (itself the train's origin when nothing was pinned).
pub(crate) fn boarding_crs(
    leg_origin: Option<&str>,
    state: &crate::data::train_tracking::TrackedTrainState,
) -> Option<String> {
    [leg_origin, state.pin_origin_crs.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|crs| !crs.is_empty())
        .map(str::to_uppercase)
}

/// Where Delay Repay is measured on a leg, and that station's name when
/// known: the leg's own destination (where the passenger gets off), else
/// the train's pin destination, else its terminus.
pub(crate) fn delay_repay_destination(
    leg_destination: (Option<&str>, Option<&str>),
    state: &crate::data::train_tracking::TrackedTrainState,
) -> Option<(String, Option<String>)> {
    [
        leg_destination,
        (
            state.pin_destination_crs.as_deref(),
            state.pin_destination_name.as_deref(),
        ),
        (
            state.schedule_destination_crs.as_deref(),
            state.schedule_destination_name.as_deref(),
        ),
    ]
    .into_iter()
    .filter_map(|(crs, name)| Some((crs?.trim(), name)))
    .find(|(crs, _)| !crs.is_empty())
    .map(|(crs, name)| (crs.to_uppercase(), name.map(str::to_string)))
}

/// One train leg [`leg_delay_repays`] estimates.
pub(crate) struct LegDelayRepayInput<'a> {
    pub leg_id: i64,
    pub state: &'a crate::data::train_tracking::TrackedTrainState,
    /// The leg's own destination CRS and name.
    pub destination: (Option<&'a str>, Option<&'a str>),
    /// The leg's own origin CRS (where it boards).
    pub origin_crs: Option<&'a str>,
    pub ticket: Option<&'a LegTicket>,
    /// The leg's recorded outcome (`leg_outcomes`), when it has one:
    /// `(delay at its destination, cancelled)`. It stands in for the
    /// train's live data once that is pruned.
    pub recorded: Option<(Option<i32>, Option<bool>)>,
}

/// Whether `state` is an Iarnród Éireann train: Delay Repay is a GB
/// scheme.
fn is_irish(state: &crate::data::train_tracking::TrackedTrainState) -> bool {
    state.irish_train.is_some()
        || state
            .train_uid
            .as_deref()
            .is_some_and(common::island_of_ireland::tracking::is_train_uid)
}

/// What was read live about one leg's train at its destination.
struct LiveReadings {
    /// `stop_delays` there: measured or projected, whatever the evidence.
    delay: Option<crate::data::stop_delay::StopDelay>,
    /// `delay_repay_outcome::outcomes`, which already counts an arrival or
    /// a departure only on the evidence.
    outcome: Option<delay_repay_rules::Outcome>,
    /// The evidence of arrival (`data::leg_arrival`).
    evidence: Option<crate::data::leg_arrival::Evidence>,
    working_delay: Option<i32>,
    train_completed: bool,
    /// The leg's train row is gone (pruned, or never matched).
    row_gone: bool,
    service_date: chrono::NaiveDate,
    /// The leg's own call there, on a train that calls twice
    /// (`data::leg_visit`).
    visit: Option<crate::data::leg_visit::LegVisit>,
}

/// The delay and outcome for a leg: the journey page's own judgement of
/// whether the passenger arrived (`data::leg_arrival::judge`), so Delay
/// Repay never serves a delay as final that the page does not.
///
/// - Arrived (the evidence, a trusted recorded outcome, or a finished
///   train): the delay is the measured one at the destination, else the
///   recorded one; the outcome is the live one, else `Arrived` when there
///   is a delay.
/// - Not arrived: the delay is the live forecast at the destination
///   (provisional), never a measured report made before boarding, such as
///   a circle train's own departure from where it started. The outcome is
///   the live one (not reached, or none yet); a recorded cancellation with
///   no delay means the train never got there.
fn judged(
    live: &LiveReadings,
    recorded: Option<(Option<i32>, Option<bool>)>,
) -> (
    Option<crate::data::stop_delay::StopDelay>,
    Option<delay_repay_rules::Outcome>,
) {
    let arrival = crate::data::leg_arrival::judge(
        recorded,
        live.evidence,
        live.delay,
        live.working_delay,
        live.train_completed,
        crate::data::leg_arrival::settled(live.row_gone, live.service_date),
        live.visit,
    );
    if arrival.arrived {
        return (
            arrival.delay,
            // An arrival saved for a leg stands even when its own call is now
            // known to be missed.
            live.outcome
                .filter(|outcome| {
                    live.visit.is_none() || *outcome != delay_repay_rules::Outcome::NotReached
                })
                .or_else(|| arrival.delay.map(|_| delay_repay_rules::Outcome::Arrived)),
        );
    }
    let never_got_there = recorded == Some((None, Some(true)));
    (
        arrival.delay,
        live.outcome
            .or_else(|| never_got_there.then_some(delay_repay_rules::Outcome::NotReached)),
    )
}

/// Each leg's boarding station and, for a leg with a matched train, the
/// train's reported departure from it (`data::boarding_departure`). Best
/// effort: a failed read leaves those legs without a departure.
async fn boarding_readings(
    app: &App,
    inputs: &[LegDelayRepayInput<'_>],
) -> Vec<(
    Option<String>,
    Option<crate::data::boarding_departure::BoardingDeparture>,
)> {
    let crs: Vec<Option<String>> = inputs
        .iter()
        .map(|input| boarding_crs(input.origin_crs, input.state))
        .collect();
    let targets: Vec<Option<crate::data::boarding_departure::BoardingTarget>> = inputs
        .iter()
        .zip(&crs)
        .map(|(input, crs)| {
            if is_irish(input.state) || input.state.service.0.is_timetable_only() {
                return None;
            }
            Some(crate::data::boarding_departure::BoardingTarget {
                trains_id: input.state.trains_id?,
                train_uid: input.state.train_uid.clone()?,
                service_date: input.state.service_date,
                crs: crs.clone()?,
            })
        })
        .collect();
    let wanted: Vec<crate::data::boarding_departure::BoardingTarget> =
        targets.iter().flatten().cloned().collect();
    let mut departures =
        crate::data::boarding_departure::boarding_departures(&app.database, &wanted)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(error = ?err, "could not read boarding departures for Delay Repay");
                vec![None; wanted.len()]
            })
            .into_iter();
    crs.into_iter()
        .zip(targets)
        .map(|(crs, target)| {
            let departure = if target.is_some() {
                departures.next().flatten()
            } else {
                None
            };
            (crs, departure)
        })
        .collect()
}

/// What was read live for each leg that has a train and a stop to measure
/// at, in order: the readings at its destination and the outcome there. Best
/// effort, as `leg_delay_repays`.
async fn read_live(
    app: &App,
    inputs: &[LegDelayRepayInput<'_>],
    targets: &[Option<crate::data::stop_delay::StopDelayTarget>],
) -> (
    Vec<crate::data::leg_arrival::LegReading>,
    Vec<Option<delay_repay_rules::Outcome>>,
) {
    let wanted: Vec<crate::data::stop_delay::StopDelayTarget> =
        targets.iter().flatten().cloned().collect();
    // The evidence the train got to each destination after the passenger
    // boarded, asked as the journey page asks it (`data::leg_arrival`).
    // Best effort: a failed read leaves every leg without evidence or a
    // delay, so none is served as measured.
    if wanted.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let queries: Vec<crate::data::leg_arrival::EvidenceQuery> = inputs
            .iter()
            .zip(targets)
            .filter_map(|(input, target)| {
                let target = target.as_ref()?;
                Some(crate::data::leg_arrival::EvidenceQuery::for_leg(
                    input.leg_id,
                    target.trains_id,
                    target.stop_crs.as_deref().unwrap_or_default(),
                    input.origin_crs,
                    input.state,
                ))
            })
            .collect();
        let readings = crate::data::leg_arrival::read_legs(&app.database, &queries, &wanted)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(error = ?err, "could not read leg arrivals for Delay Repay");
                vec![crate::data::leg_arrival::LegReading::default(); wanted.len()]
            });
        let outcome_targets: Vec<crate::data::delay_repay_outcome::OutcomeTarget> = wanted
            .iter()
            .zip(&readings)
            .map(
                |(target, reading)| crate::data::delay_repay_outcome::OutcomeTarget {
                    trains_id: target.trains_id,
                    train_uid: target.train_uid.clone(),
                    service_date: target.service_date,
                    destination_crs: target.stop_crs.clone().unwrap_or_default(),
                    evidence: reading.evidence,
                    visit: reading.visit,
                },
            )
            .collect();
        let outcomes = crate::data::delay_repay_outcome::outcomes(&app.database, &outcome_targets)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(error = ?err, "could not read leg outcomes for Delay Repay");
                vec![None; wanted.len()]
            });
        (readings, outcomes)
    }
}

/// Each leg's estimate (`None` for an Irish train), in two batched reads:
/// the delay at each destination and whether the train got there. The
/// operator comes from the state (`train_operator::attach_to_tracked_states`
/// has run). Best effort: a failed read leaves those legs without a delay.
pub(crate) async fn leg_delay_repays(
    app: &App,
    inputs: &[LegDelayRepayInput<'_>],
) -> Vec<Option<LegDelayRepay>> {
    let destinations: Vec<Option<(String, Option<String>)>> = inputs
        .iter()
        .map(|input| delay_repay_destination(input.destination, input.state))
        .collect();
    let targets: Vec<Option<crate::data::stop_delay::StopDelayTarget>> = inputs
        .iter()
        .zip(&destinations)
        .map(|(input, destination)| {
            if is_irish(input.state) || input.state.service.0.is_timetable_only() {
                return None;
            }
            crate::data::stop_delay::target(
                input.state.trains_id,
                input.state.train_uid.as_deref(),
                input.state.service_date,
                destination.as_ref().map(|(crs, _)| crs.as_str()),
                input.state.working_delay_minutes,
            )
            // No stop to measure at means no measurement, never the delay
            // at wherever the train happens to be.
            .filter(|target| target.stop_crs.is_some())
        })
        .collect();
    let boardings = boarding_readings(app, inputs).await;
    let (readings, outcomes) = read_live(app, inputs, &targets).await;
    let mut readings = readings.into_iter();
    let mut outcomes = outcomes.into_iter();
    inputs
        .iter()
        .zip(targets)
        .zip(destinations)
        .zip(boardings)
        .map(
            |(((input, target), destination), (boarding_crs, boarding))| {
                if is_irish(input.state) {
                    return None;
                }
                let (reading, live_outcome) = if target.is_some() {
                    (
                        readings.next().unwrap_or_default(),
                        outcomes.next().flatten(),
                    )
                } else {
                    (crate::data::leg_arrival::LegReading::default(), None)
                };
                // The departure from the call the leg boards at, when the
                // train calls there twice.
                let boarding = reading.visit.map_or(boarding, |visit| visit.boarding);
                // A leg with no destination was recorded, before 2026-11-17,
                // with the delay wherever its train last reported: not an
                // arrival there, so only its cancellation is read.
                let recorded = input.recorded.map(|(minutes, cancelled)| {
                    (minutes.filter(|_| destination.is_some()), cancelled)
                });
                let (delay, outcome) = judged(
                    &LiveReadings {
                        delay: reading.delay,
                        outcome: live_outcome,
                        evidence: reading.evidence,
                        working_delay: target.as_ref().and_then(|t| t.working_delay_minutes),
                        train_completed: input.state.status.as_deref() == Some("completed"),
                        row_gone: target.is_none(),
                        service_date: input.state.service_date,
                        visit: reading.visit,
                    },
                    recorded,
                );
                let (measured_at_crs, measured_at_name) = destination.unzip();
                Some(build_leg_delay_repay(
                    input.ticket,
                    &DelayRepayReadings {
                        delay,
                        outcome,
                        atoc_code: input.state.operator_code.clone(),
                        measured_at_crs,
                        measured_at_name: measured_at_name.flatten(),
                        boarding_crs,
                        boarding,
                    },
                    input.state.service.0,
                ))
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use axum::extract::FromRequest;

    use super::*;
    use crate::data::stop_delay::{DelayBasis, StopDelay};
    use crate::data::ticket_precheck::fixtures;

    fn fixed_instant() -> DateTime<Utc> {
        "2026-08-29T12:00:00Z".parse().unwrap()
    }

    fn ticket(ticket_type: TicketType, operator: Option<&str>) -> LegTicket {
        LegTicket {
            ticket_type,
            operator_only: operator.is_some(),
            operator_code: operator.map(str::to_string),
            name: None,
            source: TicketSource::Manual,
            departure_date: None,
            id: 1,
        }
    }

    fn readings(delay: Option<StopDelay>, atoc: Option<&str>) -> DelayRepayReadings {
        DelayRepayReadings {
            delay,
            atoc_code: atoc.map(str::to_string),
            measured_at_crs: Some("EDB".into()),
            ..DelayRepayReadings::default()
        }
    }

    fn arrived(minutes: i32) -> StopDelay {
        StopDelay {
            minutes,
            basis: DelayBasis::Public,
            provisional: false,
        }
    }

    fn projected(minutes: i32) -> StopDelay {
        StopDelay {
            minutes,
            basis: DelayBasis::PublicSchedule,
            provisional: true,
        }
    }

    fn state() -> crate::data::train_tracking::TrackedTrainState {
        let delay_minutes = None;
        crate::data::train_tracking::TrackedTrainState {
            service: ServiceModeFields::default(),
            id: 1,
            public_id: String::new(),
            service_date: "2026-08-29".parse().unwrap(),
            pin_origin_crs: Some("KGX".to_string()),
            pin_destination_crs: Some("EDB".to_string()),
            pin_scheduled_departure: Some(fixed_instant()),
            pin_origin_name: Some("London Kings Cross".to_string()),
            pin_destination_name: Some("Edinburgh Waverley".to_string()),
            resolution_status: "resolved".to_string(),
            train_uid: Some("A12345".to_string()),
            train_id: Some("1A23".to_string()),
            schedule_destination_crs: None,
            schedule_destination_name: None,
            schedule_calling_points: None,
            schedule_skipped_stations: vec![],
            schedule_platform: None,
            schedule_planned_platform: None,
            status: Some("late".to_string()),
            last_reported_location: Some("York".to_string()),
            last_event_type: Some("DEPARTURE".to_string()),
            delay_minutes,
            delay_basis: None,
            delay_provisional: false,
            working_delay_minutes: delay_minutes,
            next_calling_point: Some("Newcastle".to_string()),
            eta_next: Some(fixed_instant()),
            eta_source: Some("darwin-estimated".to_string()),
            custom_name: None,
            shared_group_count: 0,
            journey_ids: None,
            journey_public_ids: None,
            single_leg_journey_ids: None,
            single_leg_journey_public_ids: None,
            notifications_enabled: None,
            trains_id: Some(1),
            journey_stops: None,
            may_have_arrived: false,
            predicted_start: None,
            operator_code: None,
            operator_name: None,
            cancelled: false,
            cancel_reason_code: None,
            cancel_reason: None,
            change_of_origin_reason_code: None,
            change_of_origin_reason: None,
            cancellation: None,
            tracking_phase: None,
            first_report_expected_at: None,
            irish_train: None,
        }
    }

    /// No ticket needed: the train's own operator code picks the scheme,
    /// and a 2-hour delay shows both readings of the 120-minute band.
    #[test]
    fn a_leg_with_no_ticket_is_estimated_from_its_trains_operator() {
        let response = build_leg_delay_repay(
            None,
            &readings(Some(arrived(45)), Some("GR")),
            ServiceMode::Train,
        );
        let estimate = response.delay_repay.estimate.expect("45 minutes on LNER");
        assert_eq!(estimate.scheme, "DR30");
        assert_eq!(estimate.percentage, Some(50));
        assert_eq!(
            response.delay_repay.claim_url,
            "https://delayrepay.lner.co.uk/delayrepayV2/"
        );
        assert!(!response.ticket_known);

        let late = build_leg_delay_repay(
            None,
            &readings(Some(arrived(125)), Some("XC")),
            ServiceMode::Train,
        );
        let json = serde_json::to_value(&late).unwrap();
        assert_eq!(json["estimate"]["fareBasis"], "return");
        assert_eq!(json["estimate"]["ticketKind"], "unknown");
        assert_eq!(json["ticketKnown"], false);
    }

    /// A ticket type says single or return; a one-company ticket picks
    /// that company's scheme.
    #[test]
    fn a_ticket_type_refines_the_estimate() {
        for (kind, basis, known) in [
            (TicketType::Single, "single", true),
            (TicketType::Advance, "single", true),
            (TicketType::Return, "return", true),
            (TicketType::OffPeak, "return", false),
            (TicketType::Season, "return", false),
            (TicketType::Unknown, "return", false),
        ] {
            let response = build_leg_delay_repay(
                Some(&ticket(kind, None)),
                &readings(Some(arrived(125)), Some("XC")),
                ServiceMode::Train,
            );
            let json = serde_json::to_value(&response).unwrap();
            assert_eq!(json["estimate"]["fareBasis"], basis, "{kind:?}");
            assert_eq!(json["ticketKnown"], known, "{kind:?}");
        }
        let only = build_leg_delay_repay(
            Some(&ticket(TicketType::Single, Some("GR"))),
            &readings(Some(arrived(45)), Some("XC")),
            ServiceMode::Train,
        );
        assert_eq!(only.delay_repay.scheme_operator, Some("LNER"));
    }

    /// Design doc §9 decision 3: before the train reaches the destination
    /// the band is provisional, and says so; once it has, it is final.
    #[test]
    fn a_projected_delay_gives_a_provisional_estimate_and_an_arrival_a_final_one() {
        let response = build_leg_delay_repay(
            None,
            &readings(Some(projected(18)), Some("SE")),
            ServiceMode::Train,
        );
        assert!(response.delay_repay.provisional);
        let estimate = response.delay_repay.estimate.unwrap();
        assert!(estimate.provisional);
        assert_eq!(estimate.band_minutes, 15);
        assert_eq!(
            estimate.disclaimer,
            delay_repay_rules::PROVISIONAL_DISCLAIMER
        );
        let response = build_leg_delay_repay(
            None,
            &readings(Some(arrived(14)), Some("SE")),
            ServiceMode::Train,
        );
        assert!(!response.delay_repay.provisional);
        assert_eq!(response.delay_repay.estimate, None);
        assert_eq!(response.delay_repay.delay_minutes, Some(14));
    }

    /// The boarding fields are always on the object: the departure and its
    /// delay when TRUST reported one, `null` (never a guess) when not, and
    /// never for a bus or ferry.
    #[test]
    fn boarding_fields_are_present_and_null_when_unknown() {
        use crate::data::boarding_departure::BoardingDeparture;
        let actual: DateTime<Utc> = "2026-08-29T10:07:30Z".parse().unwrap();
        let with = |boarding| DelayRepayReadings {
            boarding_crs: Some("KGX".into()),
            boarding,
            ..readings(None, None)
        };
        let reported = build_leg_delay_repay(
            None,
            &with(Some(BoardingDeparture {
                actual,
                delay: Some(common::public_delay::MeasuredDelay {
                    minutes: 7,
                    basis: DelayBasis::PublicSchedule,
                }),
            })),
            ServiceMode::Train,
        );
        let json = serde_json::to_value(&reported).unwrap();
        assert_eq!(json["boardingCrs"], "KGX");
        assert_eq!(json["boardingActualDeparture"], "2026-08-29T10:07:30Z");
        assert_eq!(json["boardingDelayMinutes"], 7);
        assert_eq!(json["boardingDelayBasis"], "publicSchedule");

        // Reported, but no baseline: the time without a delay.
        let no_baseline = build_leg_delay_repay(
            None,
            &with(Some(BoardingDeparture {
                actual,
                delay: None,
            })),
            ServiceMode::Train,
        );
        let json = serde_json::to_value(&no_baseline).unwrap();
        assert_eq!(json["boardingActualDeparture"], "2026-08-29T10:07:30Z");
        assert!(json["boardingDelayMinutes"].is_null());
        assert!(json["boardingDelayBasis"].is_null());

        // Nothing reported: every key present, all null but the CRS.
        for (readings, mode) in [
            (with(None), ServiceMode::Train),
            (
                with(Some(BoardingDeparture {
                    actual,
                    delay: None,
                })),
                ServiceMode::Bus,
            ),
        ] {
            let json = serde_json::to_value(build_leg_delay_repay(None, &readings, mode)).unwrap();
            assert_eq!(json["boardingCrs"], "KGX");
            for key in [
                "boardingActualDeparture",
                "boardingDelayMinutes",
                "boardingDelayBasis",
            ] {
                assert!(
                    json.get(key).is_some_and(serde_json::Value::is_null),
                    "{key}"
                );
            }
        }
    }

    /// A bus or ferry leg is never measured: no delay, no estimate, a
    /// reason saying why, and still the claim link and disclaimer.
    #[test]
    fn a_bus_leg_says_its_delay_cannot_be_measured() {
        for mode in [
            ServiceMode::ReplacementBus,
            ServiceMode::Bus,
            ServiceMode::Ferry,
        ] {
            let response =
                build_leg_delay_repay(None, &readings(Some(arrived(45)), Some("GR")), mode);
            assert_eq!(response.delay_repay.delay_minutes, None);
            assert_eq!(response.delay_repay.estimate, None);
            assert_eq!(
                response.unmeasurable_reason,
                Some(TIMETABLE_ONLY_DELAY_REPAY_REASON)
            );
            assert_ne!(response.delay_repay.claim_url, "");
            let json = serde_json::to_value(&response).unwrap();
            assert_eq!(json["liveTracking"], false);
        }
    }

    /// A train that did not reach the destination has no delay or
    /// estimate but names the destination; nothing known at all still
    /// carries the claim link and disclaimer.
    #[test]
    fn not_reached_and_unknown_still_carry_the_claim_link() {
        let not_reached = build_leg_delay_repay(
            None,
            &DelayRepayReadings {
                delay: Some(projected(70)),
                outcome: Some(delay_repay_rules::Outcome::NotReached),
                atoc_code: Some("GR".into()),
                measured_at_crs: Some("EDB".into()),
                measured_at_name: Some("Edinburgh Waverley".into()),
                ..DelayRepayReadings::default()
            },
            ServiceMode::Train,
        );
        let json = serde_json::to_value(&not_reached).unwrap();
        assert_eq!(json["outcome"], "notReached");
        assert!(json["delayMinutes"].is_null() && json["estimate"].is_null());
        assert_eq!(json["measuredAtName"], "Edinburgh Waverley");
        let unknown = build_leg_delay_repay(None, &readings(None, None), ServiceMode::Train);
        assert_eq!(unknown.delay_repay.estimate, None);
        assert_eq!(
            unknown.delay_repay.claim_url,
            delay_repay_rules::GENERIC_CLAIM_URL
        );
        assert_ne!(unknown.delay_repay.disclaimer, "");
    }

    fn live(delay: Option<StopDelay>) -> LiveReadings {
        LiveReadings {
            delay,
            outcome: None,
            evidence: None,
            working_delay: None,
            train_completed: false,
            row_gone: false,
            service_date: crate::routes::london_today(),
            visit: None,
        }
    }

    fn working(minutes: i32) -> StopDelay {
        StopDelay {
            minutes,
            basis: DelayBasis::Working,
            provisional: true,
        }
    }

    #[test]
    fn a_recorded_outcome_stands_in_for_pruned_train_data() {
        use delay_repay_rules::Outcome;
        // Pruned, long past: the record is trusted.
        let pruned = LiveReadings {
            row_gone: true,
            service_date: "2026-08-29".parse().unwrap(),
            ..live(None)
        };
        let (delay, outcome) = judged(&pruned, Some((Some(42), Some(false))));
        assert_eq!(delay, Some(arrived(42)));
        assert_eq!(outcome, Some(Outcome::Arrived));
        let (delay, outcome) = judged(&pruned, Some((None, Some(true))));
        assert_eq!(delay, None);
        assert_eq!(outcome, Some(Outcome::NotReached));
        // Cancelled after reaching the destination (late there) is an
        // arrival only with the evidence, as on the journey page; a pruned
        // train has none, so the record alone is not served as measured.
        let (delay, outcome) = judged(&pruned, Some((Some(20), Some(true))));
        assert_eq!((delay, outcome), (None, None));
        let with_evidence = LiveReadings {
            evidence: Some(crate::data::leg_arrival::Evidence::Departure),
            ..pruned
        };
        let (delay, outcome) = judged(&with_evidence, Some((Some(20), Some(true))));
        assert_eq!(delay, Some(arrived(20)));
        assert_eq!(outcome, Some(Outcome::Arrived));
        assert_eq!(judged(&pruned, None), (None, None));
    }

    #[test]
    fn a_measured_delay_without_the_evidence_is_the_running_forecast() {
        // The train's own departure from where it started is a measured
        // report at a circle leg's destination: not an arrival.
        let readings = LiveReadings {
            working_delay: Some(7),
            ..live(Some(arrived(7)))
        };
        let (delay, outcome) = judged(&readings, None);
        assert_eq!(delay, Some(working(7)));
        assert_eq!(outcome, None);
        // Not even a recorded outcome on the day is an arrival.
        let (delay, outcome) = judged(&readings, Some((Some(7), Some(false))));
        assert_eq!(delay, Some(working(7)));
        assert_eq!(outcome, None);
        // With the evidence it is the measured delay.
        let evidenced = LiveReadings {
            evidence: Some(crate::data::leg_arrival::Evidence::Arrival(fixed_instant())),
            ..live(Some(arrived(2)))
        };
        let (delay, outcome) = judged(&evidenced, None);
        assert_eq!(delay, Some(arrived(2)));
        assert_eq!(outcome, Some(delay_repay_rules::Outcome::Arrived));
        // The live outcome (not reached) is kept.
        let skipped = LiveReadings {
            outcome: Some(delay_repay_rules::Outcome::NotReached),
            ..live(None)
        };
        assert_eq!(
            judged(&skipped, None).1,
            Some(delay_repay_rules::Outcome::NotReached)
        );
    }

    #[test]
    fn the_destination_is_the_legs_then_the_pins_then_the_terminus() {
        let mut state = state();
        state.pin_destination_crs = Some("EDB".into());
        state.pin_destination_name = Some("Edinburgh Waverley".into());
        state.schedule_destination_crs = Some("ABD".into());
        assert_eq!(
            delay_repay_destination((Some(" ncl "), Some("Newcastle")), &state),
            Some(("NCL".into(), Some("Newcastle".into())))
        );
        assert_eq!(
            delay_repay_destination((None, None), &state),
            Some(("EDB".into(), Some("Edinburgh Waverley".into())))
        );
        state.pin_destination_crs = None;
        assert_eq!(
            delay_repay_destination((None, None), &state).map(|(crs, _)| crs),
            Some("ABD".into())
        );
    }

    /// The date check reads the pass's departure on London's calendar, not
    /// UTC's: the last hour of a summer UTC day is already London's next
    /// day, and in winter the two calendars agree. Expectations are from the
    /// IANA rules (python zoneinfo).
    #[test]
    fn the_wallet_pass_date_check_reads_london_time() {
        let pass_at = |instant: &str| ticket_extraction::PartialTicket {
            operator: None,
            ticket_type: None,
            origin_crs: None,
            destination_crs: None,
            current_departure_date: Some(instant.parse().unwrap()),
            source: "pkpass-semantics",
        };
        // (instant, leg date, matches)
        let cases = [
            // BST: 23:30Z is 00:30 on the next London day.
            ("2026-06-30T22:59:00Z", "2026-06-30", true),
            ("2026-06-30T23:00:00Z", "2026-06-30", false),
            ("2026-06-30T23:00:00Z", "2026-07-01", true),
            ("2026-06-30T23:30:00Z", "2026-07-01", true),
            // GMT: the calendars agree.
            ("2026-01-15T23:30:00Z", "2026-01-15", true),
            ("2026-01-15T23:30:00Z", "2026-01-16", false),
            // The clock changes themselves.
            ("2026-03-28T23:30:00Z", "2026-03-28", true),
            ("2026-03-29T00:30:00Z", "2026-03-29", true),
            ("2026-03-29T23:00:00Z", "2026-03-30", true),
            ("2026-10-24T23:00:00Z", "2026-10-25", true),
            ("2026-10-25T23:30:00Z", "2026-10-25", true),
        ];
        for (instant, leg_date, matches) in cases {
            let got = prefill(&pass_at(instant), leg_date.parse().unwrap(), "t".into());
            assert_eq!(
                got.departure_date_matches_leg,
                Some(matches),
                "{instant} against leg date {leg_date}"
            );
        }
    }

    #[test]
    fn a_wallet_pass_prefills_the_type_and_checks_the_date() {
        let pass = ticket_extraction::PartialTicket {
            operator: Some("LNER".into()),
            ticket_type: Some("Off-Peak Return LNER only".into()),
            origin_crs: None,
            destination_crs: None,
            current_departure_date: Some(fixed_instant()),
            source: "pkpass-semantics",
        };
        let same_day = prefill(&pass, "2026-08-29".parse().unwrap(), "t".into());
        assert_eq!(same_day.ticket_type, TicketType::Return);
        assert!(same_day.operator_only);
        assert_eq!(same_day.departure_date_matches_leg, Some(true));
        let other_day = prefill(&pass, "2026-08-30".parse().unwrap(), "t".into());
        assert_eq!(other_day.departure_date_matches_leg, Some(false));
        let bare = prefill(
            &ticket_extraction::PartialTicket {
                ticket_type: None,
                current_departure_date: None,
                ..pass
            },
            "2026-08-29".parse().unwrap(),
            "t".into(),
        );
        assert_eq!(bare.ticket_type, TicketType::Unknown);
        assert!(!bare.operator_only);
        assert_eq!(bare.departure_date_matches_leg, None);
    }

    async fn multipart_with(bytes: &[u8]) -> Multipart {
        let boundary = "ticketboundary";
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"ticket\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let request = axum::http::Request::builder()
            .method("POST")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(axum::body::Body::from(body))
            .unwrap();
        Multipart::from_request(request, &()).await.unwrap()
    }

    /// The parse children's worst-case address space: 4 slots x 256 MiB =
    /// 1 GiB (2026-09-27 decision; was 8 slots, 2 GiB).
    #[test]
    fn ticket_parse_worst_case_is_one_gib() {
        assert_eq!(TICKET_PARSE_PERMITS, 4);
        let per_child = ticket_subprocess::ChildLimits::default().address_space_bytes;
        assert_eq!(per_child, 256 * 1024 * 1024);
        assert_eq!(TICKET_PARSE_PERMITS as u64 * per_child, 1024 * 1024 * 1024);
    }

    /// A parser that must never be reached: its executable doesn't exist.
    fn unreachable_parser(slots: usize) -> TicketParser {
        TicketParser::new(
            "/nonexistent/api".into(),
            slots,
            std::time::Duration::from_secs(1),
            ticket_subprocess::ChildLimits::default(),
        )
    }

    #[tokio::test]
    async fn every_slot_busy_is_a_503() {
        let parser = unreachable_parser(0);
        let multipart = multipart_with(&fixtures::train_pkpass()).await;
        let err = handle_pkpass_upload(&parser, "user", multipart)
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::SERVICE_UNAVAILABLE, "{}", err.1);
        assert!(err.1.contains("retry"), "{}", err.1);
    }

    #[tokio::test]
    async fn precheck_rejections_map_to_413_415_and_422_without_spawning() {
        let parser = unreachable_parser(1);
        let cases: Vec<(Vec<u8>, StatusCode)> = vec![
            (
                {
                    let mut big = fixtures::train_pkpass();
                    big.resize(ticket_precheck::MAX_PKPASS_UPLOAD_BYTES + 1, 0);
                    big
                },
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                b"%PDF-1.4\n%%EOF\n".to_vec(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (
                fixtures::zip_with(&[("readme.txt", b"x")]),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ];
        for (bytes, expected) in cases {
            let err = handle_pkpass_upload(&parser, "user", multipart_with(&bytes).await)
                .await
                .unwrap_err();
            assert_eq!(err.0, expected, "{}", err.1);
        }
        assert_eq!(parser.available_slots(), 1);
    }

    #[test]
    fn parse_failures_map_to_their_statuses() {
        let cases = [
            (ParseFailure::Busy, StatusCode::SERVICE_UNAVAILABLE),
            (ParseFailure::AlreadyParsing, StatusCode::TOO_MANY_REQUESTS),
            (ParseFailure::TimedOut, StatusCode::GATEWAY_TIMEOUT),
            (
                ParseFailure::Unparseable("nope".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                ParseFailure::ChildDied {
                    status: "signal 6".into(),
                    stderr: String::new(),
                },
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                ParseFailure::Internal(anyhow::anyhow!("boom")),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];
        for (failure, expected) in cases {
            assert_eq!(ticket_parse_failure_response(failure).0, expected);
        }
    }

    #[tokio::test]
    async fn only_the_429_carries_retry_after_and_its_body_stays_plain_text() {
        let failure = ticket_parse_failure_response(ParseFailure::AlreadyParsing);
        let message = failure.1.clone();
        let response = PkpassUploadError::from(failure).into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(body, message.as_bytes());

        let timed_out = ticket_parse_failure_response(ParseFailure::TimedOut);
        let response = PkpassUploadError::from(timed_out).into_response();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
    }

    #[test]
    fn router_builds_without_panicking() {
        let _ = router();
    }
}
