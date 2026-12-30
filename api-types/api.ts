// Generated from the api's Rust types by ts-rs (crates/api/src/api_types.rs).
// Do not edit: regenerate with `UPDATE_API_TYPES=1 cargo test -p api api_types`.

/**
 * `POST /Journeys/{id}/replan/accept`'s body.
 */
export type AcceptSuggestionRequest = { breakId: number | string, suggestionId: string, 
/**
 * The suggestions' fingerprint the page showed.
 */
fingerprint?: string | null, };

/**
 * How a candidate was found.
 */
export type AccessBasis = "hub" | "line" | "walk" | "nearest";

/**
 * One National Rail station a stop can be left for (or reached from).
 */
export type AccessCandidate = { crs: string, 
/**
 * `TUBE`, `METRO` or `WALK`.
 */
mode: string, 
/**
 * The estimate (see the module doc).
 */
minutes: number, basis: AccessBasis, 
/**
 * The line ridden (`Metropolitan`), for a ride.
 */
line?: string, 
/**
 * The stop at the station's end of a ride (`Harrow-on-the-Hill`).
 */
stationStop?: TflStopSummary, 
/**
 * Along the line for a ride, in a straight line for a walk.
 */
distanceMetres: number, 
/**
 * Stops ridden to the far end, for a ride measured along the line's
 * routes (absent for a spanning-tree estimate or a walk).
 */
stopCount?: number, 
/**
 * Where a ride changes trains between two branches of its line
 * (`Harrow-on-the-Hill`); its `minutes` include the change.
 */
changeAt?: TflStopSummary, 
/**
 * Where the ride is boarded, when that is not the plan's own stop but
 * another stop area of its station ([`with_siblings`]: Paddington
 * (H&C Line) for Paddington); `minutes` include the walk to it.
 */
boardStop?: TflStopSummary, 
/**
 * Where the ride is left, when that is not the plan's own stop but
 * another stop area of its station; `minutes` include the walk from it.
 */
alightStop?: TflStopSummary, };

/**
 * On a `/Trips/plan` transfer leg that is an access or egress leg: which
 * end, how it was found, and how far it goes. Its `minutes` are an
 * estimate.
 */
export type AccessLeg = { end: AccessLegEnd, basis: AccessBasis, distanceMetres: number, 
/**
 * See [`AccessCandidate::change_at`].
 */
changeAt?: TflStopSummary, 
/**
 * See [`AccessCandidate::board_stop`].
 */
boardStop?: TflStopSummary, 
/**
 * See [`AccessCandidate::alight_stop`].
 */
alightStop?: TflStopSummary, };

/**
 * Which end of the journey an access leg is at.
 */
export type AccessLegEnd = "origin" | "destination" | "both";

/**
 * `GET /Trips/plan`'s top-level `access`: each stop end with its
 * candidates, `null` for a station end.
 */
export type AccessResponse = { origin: StopAccess | null, destination: StopAccess | null, };

/**
 * Where an actual time came from.
 */
export type ActualSource = "trust" | "darwin";

export type AddJourneyLegResponse = { legId: number, legPublicId: string, 
/**
 * `Some` only for a `knownTrain`-mode leg -- mirrors
 * `CreateJourneyResponse::tracking_id`'s own `None`-for-window
 * convention exactly.
 */
trackingId: number | null, trackingPublicId: string | null, };

/**
 * `POST /JourneyTemplates/{id}/extra-dates`'s body.
 */
export type AddTemplateExtraDateRequest = { serviceDate: string, };

/**
 * One affected route of a [`DisruptionJson`], by CRS.
 */
export type AffectedRoute = { from: string, to: string, };

/**
 * Why alternatives are wanted from a leg (`?cause=`), and the `cause` of
 * `POST .../legs/{legId}/replace`.
 */
export type AlternativesCause = "missed" | "cancelled" | "connection" | "choice";

/**
 * What the replaced leg's train had done (the facts a "did you really miss
 * it?" check shows; DS data never blocks the traveller's word).
 */
export type AlternativesLegFacts = { 
/**
 * The train has left the leg's boarding station (its live departure
 * has passed). A leg with no train yet has not.
 */
departed: boolean, 
/**
 * The train ran to the leg's alighting station (never true for a
 * cancelled train).
 */
arrived: boolean, };

/**
 * `journey_templates.auto_commit_rule` (its CHECK constraint).
 */
export type AutoCommitRule = "earliest" | "nearest_to_now";

/**
 * `users.bank_holiday_division` and `bank_holidays.division` (their CHECK
 * constraints; `ds_store::bank_holidays::DIVISIONS`).
 */
export type BankHolidayDivision = "england-and-wales" | "scotland" | "northern-ireland";

/**
 * `PUT /preferences/bank-holiday-division` `{division}`: whose bank
 * holidays the caller's regular journeys skip, `"england-and-wales"`,
 * `"scotland"` or `"northern-ireland"`, or `null` to go back to the
 * default (England and Wales). 204; 400 for another value. Unknown fields
 * are refused.
 */
export type BankHolidayDivisionUpdate = { division: BankHolidayDivision | null, };

/**
 * One `callingPoints` entry of [`StationDepartureJson`]. `st`/`et`/`at`
 * are LDBWS's own strings: `"HH:MM"` London local time, or for `et` a
 * status word ("On time", "Delayed", "Cancelled").
 */
export type BoardCallingPoint = { crs: string, locationName: string | null, st: string | null, et: string | null, at: string | null, isCancelled: boolean, };

/**
 * How a live board row travels when it is not a train.
 */
export type BoardMode = "bus" | "ferry" | "other";

/**
 * `journey_breaks.cause` (its CHECK constraint).
 */
export type BreakCause = "cancelled" | "part_cancelled" | "connection_missed" | "user_missed" | "skipped_stop";

/**
 * `journey_breaks.fault` (its CHECK constraint).
 */
export type BreakFault = "operator" | "user" | "unknown";

/**
 * `journey_breaks.opened_via` (its CHECK constraint).
 */
export type BreakOpenedVia = "push" | "in_app";

/**
 * A break with its suggestions, as the break routes answer.
 */
export type BreakResponse = { id: number, publicId: string, journeyId: number, journeyPublicId: string, cause: BreakCause, fault: BreakFault, severity: number, status: BreakStatus, triggerLegId: number | null, triggerLegPublicId: string | null, detectedAt: string, openedVia: BreakOpenedVia | null, 
/**
 * Why the fault is what it is, when the data overrode the traveller
 * (§14 Q5): "Your earlier train was late, so this counts as a missed
 * connection."
 */
faultNote: string | null, suggestions: SuggestionSet | null, stale: boolean, };

/**
 * `journey_breaks.status` (its CHECK constraint).
 */
export type BreakStatus = "open" | "accepted" | "dismissed" | "recovered" | "expired";

/**
 * `POST /public/account/calendar-feed`: the only response that carries
 * the token.
 */
export type CalendarFeedCreated = { 
/**
 * The secret. The feed is `/api/calendar/{token}.ics` on the site.
 */
token: string, };

/**
 * `GET /public/account/calendar-feed`.
 */
export type CalendarFeedStatus = { 
/**
 * Whether the caller has a working feed link. The link itself is
 * never shown again after it is made.
 */
active: boolean, };

/**
 * A schedule calling point's `kind`, as `schedule-query` writes it.
 */
export type CallingPointKind = "Origin" | "Intermediate" | "Terminate";

export type Cancellation = { kind: CancellationKind, 
/**
 * The first call still served, when the train starts short of its
 * booked origin (a change of origin, or cancelled at the start).
 */
startsFrom: CancellationStop | null, 
/**
 * The last call still served, when the train terminates short of its
 * booked destination.
 */
terminatesAt: CancellationStop | null, 
/**
 * The only section's `from`, or `null` with several.
 */
from: CancellationStop | null, 
/**
 * The only section's `to`, or `null` with several.
 */
to: CancellationStop | null, 
/**
 * In route order; empty when the train has no calling points.
 */
sections: Array<CancelledSection>, reason: CancellationReason | null, 
/**
 * When the cancellation (else the change of origin) was made.
 */
at: string | null, };

/**
 * Whether every public call is cancelled.
 */
export type CancellationKind = "full" | "partial";

/**
 * A place a [`CancellationSummary`] names. No `stopIndex`: a list row
 * carries no stops to index.
 */
export type CancellationPlace = { crs: string | null, name: string | null, };

export type CancellationReason = { 
/**
 * The source's own code: a TRUST delay attribution code (`"JP"`), or
 * `null` for LDBWS, which serves text only.
 */
code: string | null, 
/**
 * Passenger-readable text: Darwin's own sentence for `ldbws`, the
 * glossary description for `trust`. `null` for a TRUST code with no
 * text (`PD`, `ZW`, or one missing from the 2021 glossary).
 */
text: string | null, source: ReasonSource, };

/**
 * A call named by a cancellation.
 */
export type CancellationStop = { crs: string | null, name: string | null, 
/**
 * Index into the response's `journeyStops`.
 */
stopIndex: number, };

/**
 * The compact form of a [`Cancellation`] for rows that carry no stops
 * (`GET /Journeys/mine`, `GET /Train/mine`) and for push copy: enough to
 * say "Terminates at York" or "Starts from York" rather than plain
 * "Cancelled", and why.
 */
export type CancellationSummary = { kind: CancellationKind, startsFrom: CancellationPlace | null, terminatesAt: CancellationPlace | null, reason: CancellationReason | null, };

/**
 * A part of the route the train does not run: the calls strictly between
 * `from` and `to` are cancelled, and so is `from` at the origin end or `to`
 * at the destination end.
 */
export type CancelledSection = { from: CancellationStop, to: CancellationStop, };

/**
 * `PUT /preferences/change-time` `{extraMinutes}`: the minutes the caller
 * allows on top of a station's minimum change time to change trains
 * (DS-757), 0 to 30 whole minutes (0 is none). 204; 400 for another
 * number, a missing or unknown field or a body that is not JSON. It is
 * applied to the caller's own journeys while `JOURNEY_TIGHT_CONNECTIONS`
 * is on. The session user only; never logged.
 */
export type ChangeTimeUpdate = { extraMinutes: number, };

/**
 * How sure the prediction is. Ordered: `Low < Medium < High`.
 */
export type Confidence = "low" | "medium" | "high";

export type ConnectAppConsent = { client: ConnectableApp, 
/**
 * Who is signed in, so the page can say whose account this is.
 */
username: string | null, name: string | null, confirmationToken: string, expiresAt: string, existingGrant: ConnectedAppGrant | null, };

/**
 * A client the user could connect.
 */
export type ConnectableApp = { name: string, displayName: string, scopes: Array<ConnectedAppScope>, };

/**
 * A delegated delete, as the Connected apps page lists it.
 */
export type ConnectedAppDeletion = { id: number, publicId: string, client: string, deletedAt: string, 
/**
 * What the journey was, as [`delete_journey_delegated`] stored it.
 */
summary: DeletedJourneySummary, };

/**
 * A grant as the page shows it.
 */
export type ConnectedAppGrant = { client: string, displayName: string, scopes: Array<ConnectedAppScope>, createdAt: string, lastUsedAt: string | null, 
/**
 * `false` when Distant Signal has turned this client off (the kill
 * switch) or no longer lists it: the grant then does nothing.
 */
clientEnabled: boolean, };

export type ConnectedAppNotice = { notice: ConnectedAppGrant | null, 
/**
 * The newest personal API token created in the last 7 days, while
 * personal tokens are on (docs/specs/personal-api-tokens.md §15
 * decision 3). Additive.
 */
tokenNotice: PersonalTokenRow | null, };

/**
 * A scope a delegated client may hold (§5.5). `journeys:read_shared` is
 * Phase 3 and not accepted yet.
 */
export type ConnectedAppScope = "journeys:read" | "journeys:write" | "journeys:delete" | "preferences:read";

export type ConnectedAppsData = { grants: Array<ConnectedAppGrant>, available: Array<ConnectableApp>, recentDeletions: Array<ConnectedAppDeletion>, };

/**
 * How one change between two consecutive legs stands.
 */
export type ConnectionState = "ok" | "atRisk" | "tight" | "missed" | "unknown";

export type CreateGrantRequest = { scopes: Array<ConnectedAppScope>, confirmationToken: string, };

/**
 * Three mutually-exclusive leg-creation shapes, discriminated by an
 * explicit `mode` field on the wire (`"pin" | "knownTrain" | "window"`,
 * `#[serde(tag = "mode", rename_all = "camelCase")]`) rather than an
 * untagged enum -- an untagged enum's default serde error
 * ("data did not match any variant of untagged enum...") is exactly the
 * kind of internal, non-actionable message this codebase's
 * `validate_pin`/`validate_custom_name` family of user-facing errors
 * deliberately avoids; a missing/invalid `mode` instead gets serde's own
 * "unknown variant" message naming the three real, meaningful wire
 * values. See this plan's own Judgment Call 3 for why THREE shapes, not
 * two.
 *
 * `rename_all_fields = "camelCase"`, ADDITIONALLY to the container-level
 * `rename_all` above, is load-bearing and not redundant with it: serde's
 * enum-level `rename_all` only renames the *variant* identifiers used for
 * the `mode` tag ("Pin" -> "pin" etc.) -- it does NOT cascade into the
 * fields of a struct-shaped variant the way it would for a plain struct.
 * Without `rename_all_fields` too, every field below (`originCrs`,
 * `scheduledDeparture`, `trainUid`, `departWindow`, the `skippedStations`
 * field this finding adds, ...) would only deserialize off a `snake_case`
 * wire key, which nothing that calls `POST /Journeys` (`TrackTrainForm.tsx`,
 * `TrackThisTrainButton.tsx`, this file's own `db_tests`) ever sends --
 * confirmed by writing `wire_format_tests` below against the *actual*
 * enum (not just believing the doc comments): every field failed to
 * deserialize with "missing field" until this attribute was added.
 */
export type CreateJourneyLegRequest = { "mode": "pin", originCrs: string, scheduledDeparture: string, serviceDate: string, destinationCrs?: string | null, operator?: string | null, 
/**
 * Field-for-field the same as `common::TrackPinRequest::skipped_stations`
 * (same name, same default-empty-list semantics via
 * `#[serde(default)]`) -- `TrackTrainForm.tsx`'s departure-board
 * picker (`pickDeparture`) is the only producer of this signal
 * anywhere in the codebase, and it's wired straight through to the
 * `TrackPinRequest` built below, the same way it always reached
 * `train_tracking::create_pin` via the legacy `POST /Train/track`
 * route.
 */
skippedStations?: Array<string>, 
/**
 * Darwin's CURRENT platform for the picked departure-board row, and
 * the earliest platform this poller had seen for it, both captured
 * by `TrackTrainForm.tsx`'s `pickDeparture` exactly as
 * `skipped_stations` above is. Field-for-field the same as
 * `common::TrackPinRequest::platform`/`planned_platform`, which is
 * where they are forwarded below.
 *
 * Integration note (2026-09-22): these arrived with the legacy
 * `POST /Train/track` body, which this route replaced. Without them
 * here the pin-mode leg would deserialize fine but silently drop
 * the platform snapshot, so the journey page would show no platform
 * for the origin calling point of any journey pinned this way.
 * `#[serde(default)]` for the same reason as `skipped_stations`:
 * the CIF-picker and manual-entry paths have no platform signal at
 * all, and an older frontend build omits the fields entirely.
 */
platform?: string | null, plannedPlatform?: string | null, } | { "mode": "knownTrain", trainUid: string, serviceDate: string, originCrs?: string | null, destinationCrs?: string | null, 
/**
 * The timetabled times of the calls picked, as the train's row
 * showed them, for a train that calls twice at a station (additive,
 * 2026-12-24; `data::booked_call`). Either alone will do; both need
 * `originCrs` and `destinationCrs`.
 */
bookedDeparture?: string | null, bookedArrival?: string | null, } | { "mode": "window", originCrs: string, destinationCrs: string, serviceDate: string, departWindow?: TimeWindow, arriveWindow?: TimeWindow, } | { "mode": "untracked" } & UntrackedLegRequest;

export type CreateJourneyRequest = { customName?: string | null, leg: CreateJourneyLegRequest, };

export type CreateJourneyResponse = { journeyId: number, journeyPublicId: string, legId: number, legPublicId: string, 
/**
 * `None` only for a `window`-mode leg -- no train is bound yet.
 */
trackingId: number | null, trackingPublicId: string | null, 
/**
 * Mirrors `train::TrackPinResponse::resolution_status` for a
 * `pin`-mode leg; `None` for `knownTrain`/`window` modes, neither of
 * which has an equivalent synchronous-match-attempt outcome to report
 * (a `knownTrain` leg is resolved eagerly, immediately, below; a
 * `window` leg has no train at all yet).
 */
resolutionStatus: ResolutionStatus | null, };

/**
 * `POST /JourneyTemplates`'s two mutually-exclusive creation shapes --
 * mirrors `journeys::CreateJourneyLegRequest`'s own tagged-enum shape and
 * serde attributes exactly (same `rename_all_fields` requirement, same
 * reasoning).
 */
export type CreateJourneyTemplateRequest = { "mode": "manual", customName?: string | null, legs: Array<TemplateLegRequest>, } | { "mode": "fromJourney", customName?: string | null, journeyId: number | string, } | { "mode": "plan", customName?: string | null, originCrs: string, destinationCrs: string, target: TemplateTarget, planOptions?: PlanOptions | null, usualItinerary: UsualItinerary, 
/**
 * The days it recurs on; absent or `null` for none, a saved
 * route that only runs when the owner adds a date.
 */
daysOfWeek?: number | null, startsOn?: string | null, endsOn?: string | null, 
/**
 * `manual` (the default: remind me to pick) or `auto`.
 */
defaultMatchMode?: TemplateMatchMode | null, return?: ReturnJourneyRequest | null, 
/**
 * Minutes to get to `originCrs` (0 to 120), margin included: the
 * leave-by is the first departure less this. `null` for none.
 */
stationBufferMinutes?: number | null, 
/**
 * Skip the bank holidays of the caller's division (phase 5),
 * for the return journey too. Default true.
 */
skipBankHolidays?: boolean | null, 
/**
 * The recurrence pattern (R2; `data::recurrence_pattern`), for
 * the return journey too: `"weekly"` (default) or `"dates"`.
 * Refused while `REGULAR_JOURNEY_RECURRENCE_ENABLED` is off.
 */
recurrenceKind?: RecurrenceKind | null, 
/**
 * Every this many weeks, 1 to 4; above 1 needs `anchorWeek`.
 */
intervalWeeks?: number | null, 
/**
 * A day of a week that runs; stored as its Monday.
 */
anchorWeek?: string | null, 
/**
 * Dates it also runs on (for `"dates"`, its only ones).
 */
extraDates?: Array<string> | null, 
/**
 * A different time on some days (R3; `data::day_overrides`): per
 * ISO weekday, its own target and usual train. The outbound's
 * only; `return` takes its own. Refused while
 * `REGULAR_JOURNEY_DAY_OVERRIDES_ENABLED` is off.
 */
dayOverrides?: Array<DayOverrideRequest> | null, };

export type CreateJourneyTemplateResponse = { templateId: number, templatePublicId: string, 
/**
 * The return journey's template, for a `plan` create with `return`;
 * `null` otherwise.
 */
returnTemplateId: number | null, returnTemplatePublicId: string | null, };

export type CreatePersonalTokenRequest = { name: string, scopes: Array<string>, lifetimeDays: number, };

export type CreateWebhookRequest = { kind: string, name: string, url: string, secret: string | null, };

/**
 * `POST /public/account/personal-tokens`: the only response that ever
 * carries the token itself.
 */
export type CreatedPersonalTokenResponse = { 
/**
 * The token. Shown once; Distant Signal keeps only its hash.
 */
token: string, id: number, publicId: string, name: string, 
/**
 * The token's last 4 characters, shown as `dsp_...hint`.
 */
hint: string, scopes: Array<string>, createdAt: string, expiresAt: string, lastUsedAt: string | null, };

/**
 * `POST /public/account/webhooks`: the only response that carries a
 * generated signing secret.
 */
export type CreatedWebhookResponse = { 
/**
 * The generated signing secret of a `generic` destination, shown
 * once. Absent for the other presets.
 */
secret: string | null, destination: WebhookDestination, };

/**
 * Full custom-line record, returned by `GET /lines/{id}` to pre-populate
 * an edit form. `LineSummary` (above) is deliberately a smaller
 * projection used by the list endpoint for both catalogue and custom
 * lines — it lacks `stations`/`headcodePrefixes`/`destinationCrsFilter`,
 * which only exist for custom lines and are exactly what an edit form
 * needs to pre-fill.
 *
 * `isOwner` exists again, and this is load-bearing. The 2026-08-31
 * privacy hardening removed it on the (then true) grounds that "a `200`
 * from this endpoint is by construction always the real owner's own
 * line." Custom-line group sharing
 * (docs/superpowers/specs/2026-09-12-custom-line-group-sharing-design.md)
 * made that false: a granted group member now gets a `200` here too, with
 * the same full detail (§3.5 -- full detail or nothing; a custom line has
 * no private per-viewer overlay to withhold). `frontend/app/lines/[id]/page.tsx`
 * had come to use "did `getCustomLine` succeed" as its ownership gate for
 * the Edit/Delete controls, so without this flag a granted member would
 * be shown mutation controls for someone else's line whose only possible
 * outcome is a `404`. The backend is still the authority
 * (`update_line`/`delete_line` are completely grant-blind and unchanged);
 * this is the "never render a control that can only fail" half.
 *
 * `sharedWithGroups` is populated ONLY when `isOwner` is true, and is
 * `[]` for every other caller -- that, not a query-level scope, is what
 * keeps a fellow group member from learning which OTHER groups the owner
 * shared this line into (design §3.5). For the owner it lists every group
 * the line is currently granted into, including one they have since left
 * (which keeps its grant, per §2.7) -- hiding a live grant from the
 * person entitled to revoke it would be the real privacy failure. See
 * `groups::groups_shared_with_line`.
 */
export type CustomLineDetail = { id: string, name: string, operators: Array<string>, stations: Array<string>, headcodePrefixes: Array<string>, destinationCrsFilter: Array<string>, isOwner: boolean, sharedWithGroups: Array<LineGroupRef>, };

/**
 * One day of a line's full-coverage stats.
 */
export type DailyCoverageStats = { day: string, resolvedWindows: number, 
/**
 * The credits the line's data needs (`render::line_attribution`): on
 * the line routes, absent from the operator and network ones.
 */
attribution?: Array<TransitAttribution>, total: number, delayed: number, cancelled: number, skipped: number, avgDelayMinutes: number, delayRate: number, cancellationRate: number, skipRate: number, };

/**
 * One day of a line's (or operator's, or the network's) sampled stats.
 */
export type DailyStats = { day: string, sampleCycles: number, 
/**
 * The credits the line's data needs (`render::line_attribution`): on
 * the line routes, absent from the operator and network ones.
 */
attribution?: Array<TransitAttribution>, total: number, delayed: number, cancelled: number, skipped: number, avgDelayMinutes: number, delayRate: number, cancellationRate: number, skipRate: number, };

export type DataFreshness = { stations: string | null, tocs: string | null, incidents: string | null, 
/**
 * When `TfL` line status last landed: the `tfl` `ingest_freshness`
 * marker, the "data as of" time of the newest reports applied (recorded
 * only when the reports list is non-empty, so an empty report does not
 * move it).
 */
tfl: string | null, 
/**
 * When the newest CIF SCHEDULE feed delivery arrived: the newest
 * `schedule_feed_ingests.delivered_at`, written into the database by
 * `schedule-ingest` when it records a delivery.
 */
schedule_feed: string | null, 
/**
 * When the Network Rail CORPUS extract was last delivered:
 * `GREATEST(MAX(delivered_at), MAX(redelivered_at))` over
 * `corpus_deliveries` (the same read as
 * `ds_store::corpus::last_corpus_delivery`). Extracts arrive weekly,
 * but this is the time the newest copy was last (re)delivered: a
 * redelivery of an identical extract moves `redelivered_at` forward,
 * so the value can read younger than the extract itself. `None` until the
 * first load, and for as long as `scheduleFeed.corpus.enabled` stays off.
 */
corpus: string | null, 
/**
 * When the Republic of Ireland timetable (Irish Rail's services from
 * the National Transport Authority's GTFS, poller-irish-rail-gtfs,
 * daily) last landed: the newer of its stations and lines
 * `ingest_freshness` sources. `None` until its first delivery, and
 * for as long as the feed is off on this install, so a client can
 * leave it out.
 */
irish_rail_timetable: string | null, 
/**
 * When the Irish Rail live departure boards (poller-irish-rail-live,
 * every 5 minutes) were last polled: the newest Republic of Ireland
 * station sample's `polled_at`. `None` until the first poll, and while
 * the feed is off.
 */
irish_rail_live: string | null, 
/**
 * When the Northern Ireland stations and lines (Translink's, from
 * `OpenDataNI`, poller-nir-stations, daily) last landed, as
 * `irish_rail_timetable`. `None` until the first delivery, and while
 * the feed is off.
 */
northern_ireland_stations: string | null, 
/**
 * When live train data last arrived from the Darwin Push Port: the
 * newest Darwin message time across its topics, from the
 * `ingest_freshness` marker (source `common::darwin::FRESHNESS_SOURCE`,
 * clamped by the writer to its clock plus two minutes), the same marker
 * the station board's live data note reads. `None` until the feed first
 * reports; after that the last message time, however old (at most two
 * minutes in the future: treat a future value as "just now").
 */
darwin_pushport: string | null, 
/**
 * When the LDBWS station samples (the delay and cancellation data on
 * every station board) last arrived: the `station-samples`
 * `ingest_freshness` marker (`ds_store::samples::sources`), the
 * "data as of" time of the newest applied snapshot, clamped by the
 * writer to its clock plus two minutes and never moving backwards.
 * `None` until the feed first reports; after that the last time,
 * however old (at most two minutes in the future: treat a future value
 * as "just now").
 */
station_samples: string | null, 
/**
 * When the trip planner's timetable data was last published:
 * `MAX(schedule_reference_publishes.completed_at)`, the moment
 * `schedule-reference` finished publishing a whole delivery's derived
 * tables. A row is written when a delivery finishes publishing and is
 * updated (`completed_at = now()`) if the same delivery is published
 * again, so the value can move forward without a new timetable. Unlike
 * `schedule_feed`, the arrival of the CIF file, this is when the data
 * the planner searches became current. It is a different clock from
 * the `DistantSignalScheduleReferencePublishStale` alert (which uses
 * the delivery's own timestamp) and the same read as the planner graph
 * cache's `latest_schedule_publish`. `None` until the first publish;
 * after that the last time, however old.
 */
timetables_published: string | null, };

/**
 * How confident are we in this status?
 */
export type DataQuality = "knowledgebase" | "ldbws-inferred" | "trust-inferred" | "planned" | "tfl" | "transit";

/**
 * One weekday's different time, as `GET /JourneyTemplates/{id}` serves it.
 */
export type DayOverride = { 
/**
 * ISO weekday: 1 Monday to 7 Sunday.
 */
weekday: number, target: TemplateTarget, usualItinerary: UsualItinerary | null, };

/**
 * One weekday's different time, as a create or a `PUT` gives it.
 */
export type DayOverrideRequest = { 
/**
 * ISO weekday: 1 Monday to 7 Sunday (not `daysOfWeek`'s bits). An
 * override for a day the journey doesn't run on has no effect.
 */
weekday: number, 
/**
 * That day's target.
 */
target: TemplateTarget, 
/**
 * The train picked for that day's target, as `usualItinerary`: the
 * day's template legs come from it.
 */
usualItinerary: UsualItinerary, };

/**
 * One weekday's different time as the list serves it: no itinerary.
 */
export type DayOverrideSummary = { 
/**
 * ISO weekday: 1 Monday to 7 Sunday.
 */
weekday: number, target: TemplateTarget, };

/**
 * Which baseline a delay was measured against. See the module doc.
 */
export type DelayBasis = "public" | "publicSchedule" | "working";

/**
 * A rough eligibility estimate for a Delay Repay claim -- never a
 * guarantee, never proof of travel, never a claim itself. `disclaimer` is
 * intentionally NOT optional: every estimate carries its own caveat text
 * baked in, so a caller serializing this type cannot accidentally display
 * a bare percentage with no caveat attached.
 *
 * The delay it is computed from is the train's delay against the PUBLIC
 * arrival at the ticket's destination (design doc §9 decision 3), which
 * is what operators pay Delay Repay on. Before the train has arrived there
 * that delay is a projection, and the estimate says so: `provisional` is
 * `true` and `disclaimer` is [`PROVISIONAL_DISCLAIMER`]. It becomes final
 * (`provisional: false`, [`DISCLAIMER`]) once the train has arrived.
 */
export type DelayRepayEstimate = { 
/**
 * `DR15`, `DR30` or `HX` (Heathrow Express's own scheme).
 */
scheme: DelayRepayScheme, 
/**
 * The band the delay fell into: 15, 30, 60 or 120 (`HX`: 30 or 60,
 * meaning "more than").
 */
bandMinutes: number, 
/**
 * Rough percentage of `fare_basis`. `None` exactly when `borderline`:
 * the band could go either way, so no figure is shown.
 */
percentage: number | null, 
/**
 * Which fare `percentage` is of: `single` (the single fare, or half a
 * return) below 120 minutes and for a single at 120+; `return` (the
 * whole return fare) at 120+ for a return or an unknown ticket (see
 * `ticket_kind`); `ticket` (the ticket price) for Heathrow Express.
 */
fareBasis: FareBasis, 
/**
 * What the ticket's type says it is; the 120-minute band's wording
 * depends on it.
 */
ticketKind: TicketKind, 
/**
 * Caledonian Sleeper only: the percentage of the room supplement
 * (50 at 30-59 minutes, 100 at 60+). `None` otherwise, and when
 * `borderline`.
 */
roomSupplementPercentage: number | null, 
/**
 * `true` while provisional and the projection is less than
 * [`BORDERLINE_MINUTES`] above `threshold_minutes`.
 */
borderline: boolean, 
/**
 * The band threshold a `borderline` projection is just above; `None`
 * when not borderline.
 */
thresholdMinutes: number | null, 
/**
 * `true` while the train has not reached the ticket's destination yet.
 */
provisional: boolean, disclaimer: string, };

/**
 * The Delay Repay fields both a leg's `delayRepay` (`GET /Journeys/{id}`)
 * and `GET /Journeys/reliability` serve (flattened into each), so the two
 * have one shape. Both make the same arrival and delay judgement, on the
 * same evidence (`data::leg_arrival`); `outcome` `notReached` is decided by
 * each route's own rule.
 */
export type DelayRepayFields = { 
/**
 * The delay against the PUBLIC arrival at `measured_at_crs` (design
 * doc §9 decision 3): measured once the train has arrived (or, at a
 * departure-only station, departed), projected before then
 * (`provisional`). `None` when `outcome` is `notReached`.
 */
delayMinutes: number | null, 
/**
 * `true` while `delay_minutes` (and `estimate`) are a projection.
 */
provisional: boolean, 
/**
 * See `common::public_delay::DelayBasis`; `None` exactly when
 * `delay_minutes` is.
 */
delayBasis: DelayBasis | null, 
/**
 * Where the delay was measured: the leg's destination, else the pin
 * destination, else the terminus (a journey's: its booked final
 * station). Set when `delay_minutes` is, and
 * when `outcome` is `notReached` (the destination not reached).
 */
measuredAtCrs: string | null, 
/**
 * `measured_at_crs`'s station name, when known.
 */
measuredAtName: string | null, 
/**
 * See [`Outcome`]; `None` while not known yet.
 */
outcome: Outcome | null, 
/**
 * `true` for an operator running its own compensation scheme: no
 * percentage, just the claim link.
 */
ownScheme: boolean, 
/**
 * The scheme's operator, when it is one in [`OPERATORS`] (else `None`:
 * the ticket's own `operator` text is the best name).
 */
schemeOperator: string | null, estimate: DelayRepayEstimate | null, 
/**
 * Always populated, independent of `estimate`: no caller is ever left
 * with nowhere real to go.
 */
claimUrl: string, 
/**
 * Always populated, independent of `estimate`.
 */
disclaimer: string, 
/**
 * [`RULES_CHECKED_ON`].
 */
rulesCheckedOn: string, };

/**
 * A Delay Repay estimate's `scheme`: `delay_repay_rules::Scheme::as_str`
 * of every scheme with bands (an own scheme has no estimate).
 */
export type DelayRepayScheme = "DR15" | "DR30" | "HX";

/**
 * One leg of a [`DeletedJourneySummary`].
 */
export type DeletedJourneyLeg = { serviceDate?: string | null, originCrs?: string | null, destinationCrs?: string | null, trainUid?: string | null, kind?: JourneyLegKind | null, transitMode?: TransitMode | null, originName?: string | null, destinationName?: string | null, lineName?: string | null, plannedDeparture?: string | null, 
/**
 * Kept since 2026-11-11 (DS-474), for "Save again".
 */
plannedArrival?: string | null, originStopId?: string | null, destinationStopId?: string | null, 
/**
 * The timetabled times of the calls picked (kept since 2026-12-24), for
 * "Save again".
 */
bookedDeparture?: string | null, bookedArrival?: string | null, };

/**
 * `delegated_deletions.summary`: the journey a connected app or (Recently
 * deleted) the user deleted, as `recently_deleted::journey_summary`
 * stores it. Rows written before a field existed lack it.
 */
export type DeletedJourneySummary = { customName?: string | null, legs?: Array<DeletedJourneyLeg> | null, };

/**
 * A status's disruption detail.
 */
export type Disruption = { category: string, description: string, affectedStops: Array<string>, affectedRoutes: Array<AffectedRoute>, source: string | null, impactType: string | null, };

/**
 * Where an estimate came from: `train_current_state.eta_source` (its
 * CHECK constraint) and `ds_store::trains::predicted_start::BASIS`.
 */
export type EtaSource = "trust-propagated" | "darwin-estimated" | "previous-working";

/**
 * A Delay Repay estimate's `fareBasis`: `delay_repay_rules::estimate_delay_repay`.
 */
export type FareBasis = "single" | "return" | "ticket";

/**
 * [`FetchFailure`] as served: `fetchFailure` on the departures envelope.
 */
export type FetchFailureJson = { 
/**
 * When the current run of failed fetches began, RFC 3339.
 */
firstFailedAt: string, 
/**
 * The latest failed fetch, RFC 3339.
 */
lastFailedAt: string, 
/**
 * Failed fetches in a row since the last good board.
 */
consecutiveFailures: number, 
/**
 * Why the latest fetch failed: `network`, `timeout`, `rate_limited`,
 * `upstream_error` or `other`. A client must tolerate a word it does
 * not know.
 */
reason: string, };

/**
 * How well one alternative fits the ticket (§17.3, step 3).
 */
export type Fit = "covered" | "coveredIfCancelled" | "check" | "likelyNewTicket";

/**
 * How a follow reached the journey.
 */
export type FollowVia = "group" | "link";

/**
 * Who shared a followed journey and how, for the "Shared by ..." label.
 * Only what the share already shows: a group member sees the sharer's
 * name in the group, so a group follow carries it (by the same rule as
 * every other member label, `users::MemberDisplay`) and the group's name;
 * a share link shows nothing about its owner, so a link follow carries
 * neither.
 */
export type FollowedFrom = { via: FollowVia, 
/**
 * The owner's display name; `None` for a link, or when no name is on
 * file (then `owner_tag` is set, as `GroupJourney.addedByTag`).
 */
ownerName: string | null, ownerTag: string | null, 
/**
 * The group the journey was followed through; `None` for a link.
 */
groupId: string | null, groupName: string | null, followedAt: string, };

/**
 * A frequency band's name: `read::FREQUENCY_BANDS`.
 */
export type FrequencyBandName = "early" | "morning-peak" | "daytime" | "evening-peak" | "evening" | "late";

/**
 * Why `fullCoverageStats` is (or isn't) there:
 * `common::FullCoverageAvailability` without its stats.
 */
export type FullCoverageAvailability = { "state": "not-enabled" } | { "state": "pending" } | { "state": "available" };

/**
 * A custom line granted into a group, as `GET /groups/{id}/lines/custom`
 * returns it.
 *
 * Deliberately carries only the line's identity and its attribution --
 * no stations, operators, headcode filters or status. Not because those
 * are secret from a granted member (they explicitly are not, design
 * §3.5: full detail or nothing), but because the group page reads them
 * through the ordinary `/lines/{id}` and `GET /Line/{ids}/Status` routes
 * this feature already widened, rather than duplicating a second,
 * parallel status-rendering path into the groups module that would then
 * have to be kept in sync with the first.
 */
export type GroupCustomLine = { lineId: string, lineName: string, 
/**
 * Deprecated (DS-534 L12): the account id of the member who shared it, present
 * ONLY when that member is the caller and `null` for everybody else.
 * Use `grantedByMemberId` and `grantedByIsMe`. Removed in a later release.
 */
grantedBy: string | null, 
/**
 * The opaque, per-group id of the member who shared it
 * (`group_members.public_id`); `null` when they have since left.
 */
grantedByMemberId: string | null, 
/**
 * Whether the member who shared it is the caller.
 */
grantedByIsMe: boolean, grantedByName: string | null, 
/**
 * Same contract, same derivation, as `GroupTrain.added_by_tag`: set
 * only when there is no showable name, so a group whose `IdP` can name
 * nobody still tells its members' shares apart.
 */
grantedByTag: string | null, };

export type GroupDetailResponse = { id: string, name: string, 
/**
 * Deprecated (DS-534 L12): the owner's account id, present ONLY when
 * the caller is the owner and `null` otherwise. Use `ownerMemberId`.
 * Removed in a later release.
 */
ownerId: string | null, 
/**
 * The owner's opaque id in this group; compare it with the member
 * list's `memberId`.
 */
ownerMemberId: string, 
/**
 * The caller's own opaque id in this group (the member list's row with
 * `isMe`).
 */
memberId: string, ownerName: string | null, 
/**
 * Present only when `owner_name` is absent -- the distinguishing
 * suffix for the generic placeholder; see
 * `groups::GroupMember.display_tag`.
 */
ownerTag: string | null, memberCount: number, role: GroupRole, inviteLink: InviteLink | null, };

export type GroupIdentityResponse = { id: string, name: string, };

/**
 * A shared journey's display shape for `GET /groups/{id}/journeys` --
 * `GroupTrain`'s direct analogue, one level up. Carries the current leg's
 * identity/live-status fields (`data::current_leg`) so the group page can
 * render something useful without duplicating a
 * worst-status-across-legs rollup that belongs to the journey's own
 * detail page instead. `legCount` lets the row at least signal "there's
 * more" for a multi-leg journey once Phase 2 ships.
 *
 * Same hard privacy constraint `GroupTrain` documents: no ticket field,
 * no `notificationsEnabled`/exact `addedAt` -- a shared journey's group
 * row must never widen past what `group_trains` already decided was safe
 * to show a fellow member for the underlying tracked-train resource.
 */
export type GroupJourney = { journeyId: number, journeyPublicId: string, customName: string | null, legCount: number, pinOriginCrs: string | null, pinDestinationCrs: string | null, pinOriginName: string | null, pinDestinationName: string | null, pinScheduledDeparture: string | null, 
/**
 * The journey's own ends, for naming it: the first leg's planned
 * origin and the LAST leg's planned destination (`journey_legs`, not
 * the first leg's train pin above, which is empty until that leg is
 * matched and names only that leg). Names via `stations`, `None` when
 * unresolved. Additive (2026-10-20).
 */
firstOriginCrs: string | null, firstOriginName: string | null, lastDestinationCrs: string | null, lastDestinationName: string | null, serviceDate: string, resolutionStatus: ResolutionStatus | null, trainUid: string | null, status: JourneyStatus | null, 
/**
 * The delay at the sharer's own stop (their pin destination), against
 * the public timetable; see `TrackedTrainState::delay_minutes`.
 */
delayMinutes: number | null, 
/**
 * See `TrackedTrainState::delay_basis`.
 */
delayBasis: DelayBasis | null, 
/**
 * See `TrackedTrainState::delay_provisional`.
 */
delayProvisional: boolean, 
/**
 * Deprecated (DS-534 L12): the account id of the member who added it, present
 * ONLY when that member is the caller and `null` for everybody else.
 * Use `addedByMemberId` and `addedByIsMe`. Removed in a later release.
 */
addedBy: string | null, 
/**
 * The opaque, per-group id of the member who added it
 * (`group_members.public_id`); `null` when they have since left.
 */
addedByMemberId: string | null, 
/**
 * Whether the member who added it is the caller.
 */
addedByIsMe: boolean, addedByName: string | null, 
/**
 * Same contract as `GroupTrain.added_by_tag`.
 */
addedByTag: string | null, 
/**
 * The summarised leg's `trackingPhase` (see
 * `TrackedTrainState::tracking_phase`); `None` for an open or
 * untracked leg. Additive (2026-10-20).
 */
trackingPhase: TrackingPhase | null, 
/**
 * See `TrackedTrainState::first_report_expected_at`.
 */
firstReportExpectedAt: string | null, 
/**
 * The summarised leg's kind: `train` or `untracked`. The row
 * summarises the journey's current leg (since 2026-12-25; before, its
 * first train leg, else its first leg): the earliest leg that isn't
 * over, else the last. A walk or a Tube ride before the first train is
 * left out, unlike on `GET /Journeys/mine`, so the row shows that train.
 * `untracked` is one after a train, or in a journey with no train leg.
 * Additive (2026-10-20).
 */
kind: JourneyLegKind, 
/**
 * The untracked leg's mode (`tube`, `walk`, ...); `None` on a train
 * leg.
 */
transitMode: TransitMode | null, 
/**
 * The untracked leg's planned times; `None` on a train leg.
 */
plannedDeparture: string | null, plannedArrival: string | null, 
/**
 * The untracked leg's clock-only state; `None` on a train leg.
 */
untrackedStatus: UntrackedStatus | null, 
/**
 * Whether the CALLER follows this journey (DS-146,
 * `journey_follows`); set by the route, `false` here.
 */
following: boolean, 
/**
 * Set for an Iarnród Éireann train (`data::irish_trains`): its code
 * and service date, for the Irish train page; `null` otherwise.
 * Additive (2026-11-06).
 */
irishTrain: IrishTrain | null, 
/**
 * Where the summarised train leg's detail comes from (additive,
 * 2026-11-24), as on `GET /Journeys/mine`: `live` while the train's
 * data is held; `snapshot` once it is pruned but the leg kept its own
 * copy; `unavailable` when pruned and no copy was kept. `null` for an
 * open or untracked leg. For `snapshot` and `unavailable` the leg's
 * recorded outcome, when there is one, fills `status` (`completed` or
 * `cancelled`) and `delayMinutes`. Only the outcome is read: never the
 * copy's document.
 */
trainDetail: TrainDetail | null, 
/**
 * When the leg's copy was last written; set only with `snapshot`.
 */
snapshotAt: string | null, 
/**
 * Whether the passenger has got to the summarised train leg's own
 * destination (additive, 2026-12-18), judged as on `GET
 * /Journeys/{id}` (`legs[].arrivedAtDestination`,
 * `data::leg_arrival`). `delayMinutes` is the delay at that
 * destination, not at the subscription's pin. `false` for an
 * untracked leg and one with no matched train or no trusted outcome.
 */
arrivedAtDestination: boolean, 
/**
 * When the train reported its arrival at the leg's destination, when
 * known; `null` before it, and for a leg recorded without one.
 */
arrivedAt: string | null, 
/**
 * The service date of the leg the row summarises (additive,
 * 2026-12-24): the journey's current leg (see `kind`). For
 * a leg with a train it is the date that train runs under, which for
 * one running past midnight is the day it started. `serviceDate` is
 * the journey's first leg's date, which can be earlier. An earlier
 * `legServiceDate` alone does not mean the train has finished: check
 * `status` too. Never `null`, as a journey always has a leg.
 */
legServiceDate: string, serviceMode?: ServiceMode, liveTracking?: boolean, };

/**
 * Deliberately no `email` field, and `display_name` is deliberately never
 * an email either: `GET /groups/{id}/members` returns this to every
 * current member, and a joined-via-link member has no other relationship
 * with the rest of the group -- shipping their verified email to everyone
 * (as a field of its own, OR quietly as the `displayName` fallback for a
 * member whose `IdP` sent no name) leaks more than the feature needs. The
 * fallback is their `username` instead. `None` means "neither on file",
 * which the frontend renders as its own generic "A member" placeholder.
 * Same rule, same helper (`users::MemberDisplay`), as
 * `GroupTrain.added_by_name` one struct away.
 */
export type GroupMember = { 
/**
 * Deprecated (DS-534 L12): the account id, present ONLY on the
 * caller's own row and `null` on everybody else's. Use `memberId` and
 * `isMe`. Removed in a later release.
 */
userId: string | null, 
/**
 * The member's opaque id within this group (`group_members.public_id`):
 * stable for the membership, different in every group, and not an
 * account id. The `{member}` of the member routes.
 */
memberId: string, 
/**
 * Whether this is the caller's own membership.
 */
isMe: boolean, displayName: string | null, 
/**
 * Set when -- and only when -- `display_name` is `None`: six hex
 * characters the frontend appends to its own placeholder, so a group
 * whose `IdP` gives this app no showable name for anybody (Entra ID,
 * where `preferred_username` is the email-shaped UPN) renders "A
 * member (#a1b2c3)" per member instead of the same "A member" on
 * every single row. Derived from this group's id and the member's
 * account id, so the same person has a different tag in every group,
 * and never from an email -- see `users::MemberDisplay`.
 */
displayTag: string | null, role: GroupRole, joinedAt: string, };

/**
 * The three-tier role stored in `group_members.role` -- see the design
 * doc's §2.1 for why there are three tiers, not two: the creator is a
 * PERMANENT `owner`, distinct from a promotable `admin`, so an `admin`
 * can never remove/demote/act on the `owner` row itself.
 */
export type GroupRole = "owner" | "admin" | "member";

export type GroupSummary = { id: string, name: string, role: GroupRole, memberCount: number, };

/**
 * A shared train's display shape for `GET /groups/{id}/trains`. Carries
 * exactly the fields `frontend/lib/trackingName.ts`'s
 * `trackedTrainDisplayName` needs to compute the tracker's default name
 * the same way the tracker themselves would see it (spec §4: "never
 * stored, always computed"), plus live status and attribution.
 *
 * Deliberately carries NO ticket field, and NO `notificationsEnabled`/
 * exact `trackedAt` field -- spec §4's "Never shown" list. This is a
 * hard constraint: no future edit to this struct or to `list_group_trains`'s
 * query may join `tracked_train_tickets` or select
 * `train_subscriptions.notifications_enabled`/`tracked_at`.
 */
export type GroupTrain = { trainSubscriptionId: number, trainSubscriptionPublicId: string, pinOriginCrs: string | null, pinDestinationCrs: string | null, pinOriginName: string | null, pinDestinationName: string | null, pinScheduledDeparture: string | null, serviceDate: string, resolutionStatus: ResolutionStatus, trainUid: string | null, status: JourneyStatus | null, 
/**
 * The delay at the sharer's own stop (their pin destination), against
 * the public timetable; see `TrackedTrainState::delay_minutes`.
 */
delayMinutes: number | null, 
/**
 * See `TrackedTrainState::delay_basis`.
 */
delayBasis: DelayBasis | null, 
/**
 * See `TrackedTrainState::delay_provisional`.
 */
delayProvisional: boolean, customName: string | null, 
/**
 * Deprecated (DS-534 L12): the account id of the member who added it, present
 * ONLY when that member is the caller and `null` for everybody else.
 * Use `addedByMemberId` and `addedByIsMe`. Removed in a later release.
 */
addedBy: string | null, 
/**
 * The opaque, per-group id of the member who added it
 * (`group_members.public_id`); `null` when they have since left.
 */
addedByMemberId: string | null, 
/**
 * Whether the member who added it is the caller.
 */
addedByIsMe: boolean, addedByName: string | null, 
/**
 * Set only when `added_by_name` is `None`, and appended by the
 * frontend to its "a member" placeholder so two sharers whose `IdP`
 * gives this app no showable name are still told apart. Same
 * contract, same derivation, as `GroupMember.display_tag`.
 */
addedByTag: string | null, 
/**
 * See `TrackedTrainState::tracking_phase`. Derived from the
 * subscription's resolution and live status and public timetable data
 * only, so it widens nothing past the "Never shown" list. Additive
 * (2026-10-20).
 */
trackingPhase: TrackingPhase | null, 
/**
 * See `TrackedTrainState::first_report_expected_at`.
 */
firstReportExpectedAt: string | null, 
/**
 * Set for an Iarnród Éireann train (`data::irish_trains`): its code
 * and service date, for the Irish train page; `null` otherwise.
 * Additive (2026-11-06).
 */
irishTrain: IrishTrain | null, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * One half hour of a line's full-coverage stats.
 */
export type HalfHourlyCoverageStats = { halfHourStart: string, resolvedWindows: number, 
/**
 * The credits the line's data needs (`render::line_attribution`): on
 * the line routes, absent from the operator and network ones.
 */
attribution?: Array<TransitAttribution>, total: number, delayed: number, cancelled: number, skipped: number, avgDelayMinutes: number, delayRate: number, cancellationRate: number, skipRate: number, };

/**
 * One half hour of sampled stats.
 */
export type HalfHourlyStats = { halfHourStart: string, sampleCycles: number, 
/**
 * The credits the line's data needs (`render::line_attribution`): on
 * the line routes, absent from the operator and network ones.
 */
attribution?: Array<TransitAttribution>, total: number, delayed: number, cancelled: number, skipped: number, avgDelayMinutes: number, delayRate: number, cancellationRate: number, skipRate: number, };

export type HistoryRetention = { historyRetentionDays: number, dailyStatsRetentionDays: number, halfHourlyStatsRetentionHours: number, };

/**
 * What caused an incident: `data::incident_cause::CAUSES`.
 */
export type IncidentCause = "signal_failure" | "points_failure" | "track_fault" | "power_supply_failure" | "level_crossing_failure" | "train_fault" | "engineering_works" | "bridge_strike" | "landslip" | "flooding" | "severe_weather" | "obstruction_on_line" | "animal_on_line" | "trespass" | "fire" | "emergency_services_incident" | "vandalism" | "industrial_action" | "staff_shortage" | "operational_incident";

/**
 * Renders `serde_json::Value` field-by-field via `json!()`, exactly like
 * `crates/api/src/render.rs::status_to_json` -- deliberately NOT
 * `#[derive(Serialize)] #[serde(rename_all = "camelCase")]` on a struct
 * that embeds `validity_periods` directly, because `rename_all` is not
 * inherited into a nested type. See this plan's Status note Correction A
 * and Global Constraints for the concrete failure mode that would produce
 * (a response that's camelCase at the top level but `snake_case` inside
 * every validity period). Pure function, no I/O -- unit-testable without
 * a database, matching `to_tfl_shape`'s own testable shape in `render.rs`.
 * `GET /public/incidents/{incidentId}`. `description` is raw HTML.
 * `currentlyAffectsLines` is computed per request and may be empty.
 */
export type IncidentDetail = { incidentId: string, summary: string, description: string, operators: Array<string>, affectedStations: Array<string>, priority: number, 
/**
 * As [`IncidentSummaryJson::cause`].
 */
cause: IncidentCause | null, validityPeriods: Array<ValidityPeriod>, isPlanned: boolean, isCleared: boolean, firstSeenAt: string, fetchedAt: string, sourceRemovedAt: string | null, currentlyAffectsLines: Array<IncidentLineRef>, history: Array<IncidentHistoryEntry>, state: IncidentState, startsAt: string | null, validityEndedAt: string | null, };

/**
 * One earlier version of an incident, as the feed published it.
 */
export type IncidentHistoryEntry = { summary: string, description: string, operators: Array<string>, affectedStations: Array<string>, priority: number, validityPeriods: Array<ValidityPeriod>, isPlanned: boolean, isCleared: boolean, recordedAt: string, };

/**
 * One item of `GET /public/incidents/recently-cleared`; see
 * docs/api-changelog.md (2026-10-12) for the shape. `affectedLines` names
 * catalogue lines only (all `affected_lines` can hold), so no private
 * custom line can appear.
 * A line an incident affects, by catalogue id and name.
 */
export type IncidentLineRef = { id: string, name: string, };

/**
 * `GET /public/incidents`: a page of matches, newest first.
 */
export type IncidentSearchResponse = { results: Array<IncidentSummary>, 
/**
 * Pass back as `after` for the next page; `null` on the last. A search
 * by a saved line can have one with a short or empty page.
 */
nextCursor: string | null, 
/**
 * Every match across all pages; first page only, `null` with `after`.
 */
total: number | null, 
/**
 * With `cause`: how many incidents match the other filters but have no
 * known cause, so aren't in the results. First page only; `null` with
 * `after`, without `cause`, when `cause` includes `none`, or beside
 * `totalAtLeast`, when they are not all counted.
 */
withoutCause: number | null, 
/**
 * In place of `total`, when a search by a saved line stopped before the
 * end of the archive: there are this many matches or more.
 */
totalAtLeast: number | null, };

/**
 * Where an incident stands: `queries::IncidentState::as_str`.
 */
export type IncidentState = "active" | "upcoming" | "ended" | "cleared";

/**
 * One row of `GET /public/incidents`: lighter than [`IncidentDetailJson`]
 * (no description, validity periods, history or current lines).
 */
export type IncidentSummary = { incidentId: string, summary: string, operators: Array<string>, affectedStations: Array<string>, affectedLines: Array<string>, priority: number, 
/**
 * What caused it, read by software from the operator's text; `null`
 * when that isn't known.
 */
cause: IncidentCause | null, isPlanned: boolean, isCleared: boolean, firstSeenAt: string, fetchedAt: string, sourceRemovedAt: string | null, 
/**
 * Why it is on the saved line searched for: `places` when it names
 * places on the line, `operator` when it is about the operator as a
 * whole or doesn't say where it is. `null` in any other search.
 */
savedLineMatch: SavedLineMatch | null, state: IncidentState, startsAt: string | null, validityEndedAt: string | null, };

/**
 * `state`, `startsAt` and `validityEndedAt` (2026-10-20), shared by a list
 * row and the detail so the two can't disagree. See
 * `queries::IncidentState` for the rule.
 * Where an incident stands (2026-10-20, `queries::IncidentState`): its
 * `state`, when its next validity window starts (for `upcoming`), and when
 * its last one finished (once every one has). Times RFC 3339 (`+00:00`).
 */
export type IncidentTiming = { state: IncidentState, startsAt: string | null, validityEndedAt: string | null, };

export type InviteLink = { 
/**
 * `Some` only when this value came straight from
 * [`rotate_invite_link`] -- tokens are stored hashed (2026-09-26 review,
 * L14; `unlisted_links::hash_link_token`, the same SHA-256 scheme
 * `sessions.id` uses), so [`get_active_invite_link`] can report that a
 * link is active and when it expires, but can never recover its token.
 */
token: string | null, expiresAt: string, };

/**
 * `irishTrain` on a tracked train, a journey or a group row: which Irish
 * train page it is (`/island-of-ireland/iarnrod-eireann/trains/{trainCode}/{serviceDate}`).
 */
export type IrishTrain = { 
/**
 * The train code, like `A120`.
 */
trainCode: string, 
/**
 * The day the train started (`Traindate`), `YYYY-MM-DD`.
 */
serviceDate: string, };

/**
 * One row of `GET /public/island-of-ireland/stations/{id}/arrivals`: the
 * trains the board shows arriving, with the arrival times as the feed's
 * `HH:MM` strings and as instants with the Irish offset. Every absent
 * value is a present `null`.
 */
export type IslandOfIrelandArrivalResponse = { trainCode: string, origin: string, destination: string, 
/**
 * `HH:MM`, Irish local time.
 */
scheduledArrival: string, expectedArrival: string | null, 
/**
 * The same times as RFC 3339 instants with the local offset
 * (`2026-11-29T23:58:00+00:00`). `null` when the time has no instant
 * that day (a time in the hour the clocks skip).
 */
scheduledArrivalAt: string | null, expectedArrivalAt: string | null, 
/**
 * Minutes late (negative: early), the feed's own.
 */
lateMinutes: number, status: string, dueInMinutes: number | null, 
/**
 * The day the train started (`YYYY-MM-DD`): with `trainCode`, its
 * train page. `null` until the poller sends it.
 */
trainDate: string | null, 
/**
 * When the train leaves its origin and reaches its destination,
 * `HH:MM`.
 */
originTime: string | null, destinationTime: string | null, 
/**
 * The feed's last report, e.g. `Departed Dundalk`; `null` when none.
 */
lastLocation: string | null, };

/**
 * `GET /public/island-of-ireland/stations/{id}/arrivals`.
 */
export type IslandOfIrelandArrivals = { 
/**
 * When the board was polled, RFC 3339 (the `X-Polled-At` header).
 */
polledAt: string, 
/**
 * Iarnród Éireann's realtime credit: republish it with the data.
 */
attribution: Array<TransitAttribution>, 
/**
 * In arrival order: expected arrival (else the booked one), then
 * booked arrival, then train code. A train with no arrival time is
 * not listed; one whose time has no instant comes last.
 */
arrivals: Array<IslandOfIrelandArrivalResponse>, };

/**
 * One row of `GET /public/island-of-ireland/stations/{id}/departures`:
 * camelCase, matching `render::station_departure_json`'s convention for a
 * public departures endpoint, every absent value a present `null`. Times
 * are the upstream's own `HH:MM` strings, and also (`...At`) instants with
 * the Irish offset.
 */
export type IslandOfIrelandDepartureResponse = { trainCode: string, origin: string, destination: string, scheduledArrival: string | null, scheduledDeparture: string | null, expectedArrival: string | null, expectedDeparture: string | null, lateMinutes: number, status: string, dueInMinutes: number | null, 
/**
 * The day the train started (`YYYY-MM-DD`): with `trainCode`, its
 * train page. `null` until the poller sends it.
 */
trainDate: string | null, 
/**
 * When the train leaves its origin and reaches its destination,
 * `HH:MM`.
 */
originTime: string | null, destinationTime: string | null, 
/**
 * The feed's last report, e.g. `Departed Dundalk`; `null` when none.
 */
lastLocation: string | null, 
/**
 * The four times above as RFC 3339 instants with the local offset
 * (`2026-11-29T23:58:00+00:00`), read against the board's poll time so
 * a time after midnight is the next day's. `null` where the time is
 * absent, the feed's `00:00` ("no time") or in the hour the clocks
 * skip.
 */
scheduledArrivalAt: string | null, scheduledDepartureAt: string | null, expectedArrivalAt: string | null, expectedDepartureAt: string | null, };

/**
 * `GET /public/island-of-ireland/stations/{id}/departures?envelope=` as
 * an object.
 */
export type IslandOfIrelandDepartures = { 
/**
 * When the board was polled, RFC 3339 (the `X-Polled-At` header).
 */
polledAt: string, 
/**
 * Iarnród Éireann's realtime credit: republish it with the data.
 */
attribution: Array<TransitAttribution>, departures: Array<IslandOfIrelandDepartureResponse>, };

/**
 * One row of `GET /public/island-of-ireland/lines`.
 */
export type IslandOfIrelandLineResponse = { 
/**
 * The line id; a corridor the GTFS feed splits by direction has one
 * row (`DUB-BFT`, not `DUB-BFT-I`/`DUB-BFT-O`).
 */
id: string, 
/**
 * The display name, e.g. `Dublin - Belfast`.
 */
name: string, 
/**
 * The feed's short name, when it has one.
 */
shortName: string | null, network: "northern-ireland" | "republic-of-ireland", 
/**
 * The operator's name.
 */
agency: string | null, 
/**
 * `#RRGGBB`, from the feed; `null` when it gives none.
 */
color: string | null, 
/**
 * `#RRGGBB` text colour to draw on `color`.
 */
textColor: string | null, 
/**
 * Ordered catalogue station ids.
 */
stations: Array<string>, };

/**
 * One row of `GET /public/island-of-ireland/stations`.
 */
export type IslandOfIrelandStationResponse = { 
/**
 * The catalogue id: a GTFS `stop_id` (`7020IR2162`) or an NIR slug
 * (`nir-bangor`).
 */
id: string, 
/**
 * The display name.
 */
name: string, network: "northern-ireland" | "republic-of-ireland", latitude: number | null, longitude: number | null, 
/**
 * Iarnród Éireann's live-board `StationCode` (`BFSTC`), or `null`
 * when the station has no live board or no confident match.
 */
liveCode: string | null, 
/**
 * The source's own name when `name` is a tidied form of it
 * (`HOLLYWOOD RAIL HALT`), else `null`.
 */
rawName: string | null, };

/**
 * `GET /public/island-of-ireland/stations?envelope=true` as an object.
 */
export type IslandOfIrelandStations = { 
/**
 * The catalogue's credits: the NTA's timetable and Translink's data
 * (via `OpenDataNI`), for the networks asked about.
 */
attribution: Array<TransitAttribution>, stations: Array<IslandOfIrelandStationResponse>, };

/**
 * One station whose board showed the train, with that board's times
 * (`HH:MM`, Irish local time; `null` where the board had none).
 */
export type IslandOfIrelandTrainCall = { 
/**
 * The live board's `StationCode`.
 */
stationCode: string, 
/**
 * The catalogue station (its page), when one has this live code.
 */
stationId: string | null, 
/**
 * The catalogue name, else the live list's; `null` when neither knows
 * the code.
 */
name: string | null, scheduledArrival: string | null, scheduledDeparture: string | null, expectedArrival: string | null, expectedDeparture: string | null, };

/**
 * The train's state as the boards show it (`train_state::interpret`).
 */
export type IslandOfIrelandTrainLive = { state: LiveState, 
/**
 * Minutes late (negative: early), only while the train reports;
 * `null` otherwise. Never a guess.
 */
lateMinutes: number | null, lastLocation: LastLocation | null, 
/**
 * When a board last showed the train.
 */
observedAt: string, };

/**
 * `GET /public/island-of-ireland/trains/{trainCode}/{date}`.
 */
export type IslandOfIrelandTrainResponse = { network: "northern-ireland" | "republic-of-ireland", trainCode: string, 
/**
 * The day the train started, `YYYY-MM-DD`.
 */
serviceDate: string, origin: string, destination: string, 
/**
 * `HH:MM`, Irish local time; `null` when the boards didn't say.
 */
originTime: string | null, destinationTime: string | null, live: IslandOfIrelandTrainLive, 
/**
 * The stations whose boards showed it, in running order.
 */
calls: Array<IslandOfIrelandTrainCall>, 
/**
 * When a board first and last showed the train.
 */
firstSeenAt: string, lastSeenAt: string, };

/**
 * One leg, a train leg or (`kind: "untracked"`) an untracked one. Flat
 * rather than a tagged enum so a body from before untracked legs existed
 * (no `kind`) still parses, and errors stay sentences.
 *
 * **Field order and `skip_serializing_if` are load-bearing.** The
 * idempotency hash covers this struct's own serialisation, and keys are
 * remembered across a deploy: a train leg must serialise byte for byte as
 * it did when `trainUid`/`serviceDate` were required and these four were
 * the only fields (`a_train_leg_hashes_as_it_did_before_untracked_legs`).
 */
export type ItineraryLegRequest = { trainUid?: string | null, serviceDate?: string | null, originCrs?: string | null, destinationCrs?: string | null, kind?: JourneyLegKind | null, transitMode?: TransitMode | null, originName?: string | null, destinationName?: string | null, lineName?: string | null, plannedDeparture?: string | null, plannedArrival?: string | null, 
/**
 * An untracked leg's `TfL` stops (additive, 2026-10-20). Skipped when
 * absent, so a body without them hashes as before.
 */
originStopId?: string | null, destinationStopId?: string | null, 
/**
 * A timetabled leg's network ride (DS-237, additive; skipped when
 * absent, so older bodies hash as before):
 * `journeys::attach_leg_timetable`.
 */
transitNetwork?: string | null, transitLineId?: string | null, headsign?: string | null, 
/**
 * A train leg's timetabled times at the calls picked, from the plan
 * (additive, 2026-12-24; `data::booked_call`). Skipped when absent, so a
 * body without them hashes as before.
 */
bookedDeparture?: string | null, bookedArrival?: string | null, };

export type ItineraryLegResponse = { legId: number, legPublicId: string, 
/**
 * `None` (`null`) for an untracked leg, which tracks no train.
 */
trackingId: number | null, trackingPublicId: string | null, 
/**
 * `train` or `untracked`. Absent from a response stored before
 * 2026-10-20 and replayed (always a train leg then).
 */
kind: JourneyLegKind, 
/**
 * Why something sent for this Tube, DLR or tram ride was not saved: its
 * `transitNetwork`, `transitLineId` and `headsign`, and with
 * `stop_unknown` the stop id we don't know. Absent when all of it was
 * (additive, 2026-12-29).
 */
timetableNotSaved?: TimetableNotSaved, };

/**
 * The request body. `Serialize` too: its canonical JSON is what the
 * idempotency hash covers, so key order and whitespace never matter.
 */
export type ItineraryRequest = { customName?: string | null, legs: Array<ItineraryLegRequest>, 
/**
 * The plan's operator filter (additive, 2026-10-31). Last, and skipped
 * when absent, so a body without it hashes as before.
 */
operatorFilter?: OperatorFilterRequest | null, };

/**
 * A superset of `POST /Journeys`' response, so the web planner's
 * `onCreated` handler takes either: `legId` is the first leg's,
 * `trackingId` the first TRAIN leg's, `null` when there is none.
 */
export type ItineraryResponse = { journeyId: number, journeyPublicId: string, legId: number, legPublicId: string, trackingId: number | null, trackingPublicId: string | null, resolutionStatus: ResolutionStatus | null, legs: Array<ItineraryLegResponse>, createdVia: string, };

export type JoinPreview = { groupId: string, groupName: string, memberCount: number, };

export type JoinResponse = { groupId: string, };

export type JourneyDetailResponse = { id: number, publicId: string, customName: string | null, createdAt: string, legs: Array<JourneyLegDetailResponse>, 
/**
 * `'web'`, or the delegated client that saved it (spec 2026-10-14
 * §5.8). Only for the journey's owner: absent from the public
 * share-link route and from a group member's view, which have no use
 * for how the owner saved it.
 */
createdVia?: string, 
/**
 * Whether the CALLER owns this journey, as opposed to reading it via a
 * group it's been shared into (`journey_readable_by`). The frontend
 * gates every owner-only action (share-to-group button, unmatched-leg
 * candidate picker, matched-leg "Change train") on this flag -- the
 * backend still refuses all three regardless for a non-owner, but
 * showing them at all to a fellow group member who can only ever get a
 * 404 is its own bug. See this plan's final-review findings (I1).
 */
isOwner: boolean, 
/**
 * Whether the journey has an open break (`openBreak` is not `null`),
 * for a reader who is not given the break itself: the share-link view
 * serves `openBreak: null` and `disrupted: true`. Additive
 * (2026-11-17).
 */
disrupted: boolean, 
/**
 * The journey's currently-active unlisted share link, if any --
 * `Some` only when `is_owner` is `true` (see `build_journey_detail_response`).
 * A non-owner (a fellow group member, or a visitor who reached this
 * journey via the share link itself) never sees a live, usable token
 * this way -- design doc §4.
 */
shareLink: ShareLinkResponse | null, 
/**
 * The groups this journey is shared into, alphabetically: the owner's
 * own view, so the share menu can show where it already is and offer
 * to stop. Empty for everyone but the owner (a fellow group member
 * must not learn which OTHER groups the owner shared it into), for a
 * share-link visitor and for a delegated caller, and only ever lists
 * groups the owner is a member of. Additive (2026-12-11).
 */
sharedWithGroups: Array<LineGroupRef>, 
/**
 * Set when the caller follows this journey (DS-146): who shared it and
 * how. Session callers only; absent otherwise.
 */
followedFrom?: FollowedFrom, 
/**
 * Whether the caller could follow this journey through a group it is
 * shared into (DS-146), i.e. `POST /Journeys/{id}/follow` with no body
 * would succeed. Session callers who don't own or already follow it;
 * absent (false) otherwise. A share-link visitor follows with the
 * link's token instead.
 */
canFollow?: boolean, 
/**
 * The regular journey (`journey_templates.id`) this journey was made
 * from: the page links to it and offers "Skip". Owner only; `null`
 * for anyone else, when it wasn't made from one, or when that was
 * deleted. Additive (2026-11-06).
 */
sourceTemplateId: number | null, sourceTemplatePublicId: string | null, 
/**
 * The day's train the regular journeys plan sweep chose for this
 * occurrence: the choice, up to four alternatives and where it stands.
 * Owner only; `null` for anyone else and when it was never planned.
 * Additive (2026-11-06).
 */
regularPlan: RegularPlan | null, 
/**
 * Minutes to get to the station, for the leave-by. Owner only; `null`
 * for anyone else or with none set. Additive (2026-11-06).
 */
stationBufferMinutes: number | null, 
/**
 * When to leave (see `JourneyListItem.leaveBy`). Owner only; still
 * served after the first train has left (the page hides it).
 * Additive (2026-11-06).
 */
leaveBy: LeaveBy | null, 
/**
 * The open break, `null` when the journey works.
 */
openBreak: OpenBreakSummary | null, 
/**
 * How many plans the journey has had (1: only the booked one).
 */
revisionCount: number, 
/**
 * Suggestion pushes muted for this journey (owner only).
 */
suggestionsMuted?: boolean, 
/**
 * The `/plan` operator filter the journey keeps (owner only; additive,
 * 2026-10-31). Absent when it has none.
 */
operatorFilter?: JourneyOperatorFilter, };

export type JourneyLegDetailResponse = { id: number, publicId: string, originCrs: string | null, 
/**
 * `None` whenever `origin_crs` is `None`, or there is no `stations`
 * reference row for the code (a real, if rare, gap) -- see
 * `data::journeys::JourneyLegWithNamesRow`'s own doc comment.
 */
originName: string | null, destinationCrs: string | null, 
/**
 * See `origin_name`'s doc comment -- same mechanism, joined on
 * `destination_crs`.
 */
destinationName: string | null, serviceDate: string, departAfter: string | null, departBefore: string | null, arriveAfter: string | null, arriveBefore: string | null, matchMode: MatchMode, 
/**
 * Whether this leg was ever created via a window search -- `true` for
 * a `window`-mode leg (even one with all four `depart_*`/`arrive_*`
 * bounds left unset, a deliberate "any train, any time" search) or a
 * template-materialized leg (always a search); `false` for a
 * `pin`/`knownTrain`-mode leg, which never had a window to search.
 * Backs `JourneyLegCard.tsx`'s `hasWindow`/"Change train" gate --
 * 19-pass security/bug review, journeys area, Medium finding 1. See
 * `data::journeys::JourneyLegRow::window_searched`'s own doc comment
 * for the full "why a fourth NULL-checkable field isn't enough"
 * reasoning.
 */
windowSearched: boolean, 
/**
 * `Some` once a train is bound -- the EXACT same shape
 * `GET /Train/{trackingId}` returns
 * (`train_tracking::TRACKED_TRAIN_STATE_SELECT`, `attach_journey_stops`,
 * `blend_darwin_eta`, all reused unchanged; design doc §4). `None`
 * for an unmatched (`train_subscription_id IS NULL`) leg.
 */
trackedTrainState: TrackedTrainState | null, 
/**
 * Where a matched train leg's `trackedTrainState` detail comes from
 * (additive, 2026-11-21): `live` while the train's data is held;
 * `snapshot` once it is pruned but the leg kept its own copy (booked
 * stops, platform and the recorded outcome, no live movements); and
 * `unavailable` when it is pruned and no copy was kept. `null` on a leg
 * with no matched train yet and on an untracked leg.
 */
trainDetail: TrainDetail | null, 
/**
 * When the leg's copy was last written; set only when `trainDetail` is
 * `snapshot`. Additive, 2026-11-21.
 */
snapshotAt: string | null, 
/**
 * Whether the passenger has got to this leg's own destination
 * (additive, 2026-12-16), by `data::leg_arrival`: the train reported
 * an arrival there after the leg's boarding (a departure from there,
 * for a leg that is not a loop and does not end at its train's
 * origin), or the leg's outcome is recorded and can be trusted: with
 * such a report, or the train completed, or its data settled (pruned
 * and past, or over a day old); a recorded cancellation only with
 * such a report. A recorded `completed` train with no delay counts,
 * the train is over. It holds after the `trains` row is pruned. It
 * does not wait for the whole train to finish, and a train cancelled
 * or still running beyond the destination does not undo it. `false`
 * for an untracked leg, one with no destination, and one with no
 * matched train and no trusted recorded outcome.
 */
arrivedAtDestination: boolean, 
/**
 * When the train reported its arrival at the leg's destination, when
 * known; `null` before it, and for a leg recorded without one.
 */
arrivedAt: string | null, 
/**
 * Which of the train's calls the leg boards and ends at (additive,
 * 2026-12-24), when the train calls twice at either station: the calls
 * picked, else the ones `data::leg_visit` chooses. `arrivedAt` and
 * `connection` are about these. `null` when the stations already say
 * which calls, and with no train or no calls of it held.
 */
calls: LegCalls | null, 
/**
 * `null` when the leg has no matched train yet, or no known
 * origin/destination to check against (nothing to report -- not
 * "checked and clean"). See `station_skip.rs` and this plan's §5.2.
 */
legSkip: LegSkipResponse | null, 
/**
 * Which of the leg's two stops only an early, unconfirmed report says
 * the train will not call at. Show it on the leg; it opens no break and
 * sends nothing. Left out when neither, once confirmed (`legSkip` or a
 * break then says so), and while the setting is off (the default).
 */
unconfirmedSkip?: LegSkipResponse, 
/**
 * `train` or `untracked` (spec 2026-10-20 §2.4). Read this before
 * treating `trackedTrainState: null` as "needs a train": an untracked
 * leg never has one. For an untracked leg, `originName`/
 * `destinationName` are its place names and the fields below are set;
 * for a train leg they are `null`.
 */
kind: JourneyLegKind, transitMode: TransitMode | null, lineName: string | null, plannedDeparture: string | null, plannedArrival: string | null, 
/**
 * The untracked leg's clock-only state at read time.
 */
untrackedStatus: UntrackedStatus | null, 
/**
 * The `TfL` stop ids of an untracked leg's places, when they were
 * picked from `GET /tfl/stops` (additive, 2026-10-20); `null` for free
 * text and on a train leg.
 */
originStopId: string | null, destinationStopId: string | null, 
/**
 * A window leg's search filters (DS-215, additive 2026-10-31): the
 * Between stations filters its candidates apply,
 * `journeys::LegSearchFilters`'s camelCase keys, unset ones absent;
 * `null` when it has none.
 */
searchFilters: LegSearchFilters | null, 
/**
 * The change onto this leg from the one before, judged server-side on
 * live times with the station's minimum change time (spec 2026-10-22
 * §5.1, `data::journey_feasibility`). `null` on the first leg; absent
 * altogether when it couldn't be worked out (the frontend then falls
 * back to its own gap check). Additive, 2026-10-22.
 */
connection?: LegConnection | null | null, 
/**
 * The legs of the plan before the latest change that this leg
 * replaced (additive, 2026-10-23); empty for a leg the latest change
 * kept or for a journey never changed.
 */
replacesLegIds: Array<number>, replacesLegPublicIds: Array<string>, 
/**
 * A timetabled untracked leg's network ride, as saved (DS-237,
 * additive): its network (`tfl`), its line's local id (`victoria`)
 * and its headsign; `null` on every other leg.
 */
transitNetwork: string | null, transitLineId: string | null, headsign: string | null, 
/**
 * What the network's active timetable says about that ride now
 * (`data::timetabled_legs::LegTimetable`): scheduled times only,
 * never live. Absent on other legs, and when it couldn't be read.
 */
timetable?: LegTimetable, 
/**
 * The leg's ticket details (`data::leg_tickets`, additive 2026-11-06):
 * the owner's train legs only; `null` with none saved, on any other
 * leg and for anyone else.
 */
ticket: LegTicket | null, 
/**
 * The leg's Delay Repay estimate (additive 2026-11-06), with or
 * without a ticket: the owner's tracked GB train legs only; `null` on
 * any other leg and for anyone else.
 */
delayRepay: LegDelayRepay | null, };

/**
 * `journey_legs.kind` (its CHECK constraint).
 */
export type JourneyLegKind = "train" | "untracked";

/**
 * One row of `GET /Journeys/mine` -- deliberately lighter than the full
 * `GET /Journeys/{id}` detail (`routes::journeys::JourneyDetailResponse`),
 * mirroring `TrackedTrainListItem`'s own "list is lighter than detail"
 * split. This surfaces a single leg's fields directly, not a nested array
 * -- the "current leg" (`data::current_leg`: the earliest leg that isn't
 * over, or the journey's LAST leg if every leg is). A genuine
 * multi-leg rollup (design doc §3's "worst status across legs" idiom) is a
 * later phase's job.
 */
export type JourneyListItem = { id: number, publicId: string, customName: string | null, createdAt: string, 
/**
 * `'web'`, or the delegated client that saved the journey (spec
 * 2026-10-14 §5.8). A delegated client may delete only its own
 * (§5.5a), so its list needs this. Absent on a followed journey's row:
 * how its owner saved it is not the follower's business.
 */
createdVia?: string, legId: number, legPublicId: string, originCrs: string | null, destinationCrs: string | null, 
/**
 * The current leg's own `journey_legs.service_date` -- the date the
 * traveller is travelling, NOT `created_at` (the date they set the
 * journey up, which can be weeks earlier). A list row cannot name
 * which journey it is without it; `/track/mine`'s tracked-train rows
 * beside it have printed a real service date since they shipped.
 */
serviceDate: string, 
/**
 * Resolved display names for `origin_crs`/`destination_crs`, via the
 * same `LEFT JOIN stations ... ON s.crs = UPPER(...)` mechanism
 * `train_tracking::list_tracked_trains_for_user` already uses (see
 * its comment for why `UPPER` is mandatory). `None` when the code is
 * itself `None`, or when no reference row exists for it --
 * `lib/stationLabel.ts`'s `routeLabel` degrades both ends to bare
 * codes together in that case, rather than mixing one resolved name
 * with one bare code.
 */
originName: string | null, destinationName: string | null, 
/**
 * The whole journey's ends, for naming it: the FIRST leg's origin and
 * the LAST leg's destination (by `leg_order`), whatever the current
 * leg is. `origin_crs`/`destination_crs` above are the current leg's
 * own ends, which for a journey not yet under way are the first
 * leg's -- naming a planned three-leg journey from them showed it
 * ending at its first change. Names resolve as above. Additive
 * (2026-10-20).
 */
firstOriginCrs: string | null, firstOriginName: string | null, lastDestinationCrs: string | null, lastDestinationName: string | null, 
/**
 * The first leg's `service_date`: the day the journey starts, which
 * is what names it. `service_date` above is the current leg's.
 */
firstServiceDate: string, 
/**
 * How many legs the journey has.
 */
legCount: number, matchMode: MatchMode, trainSubscriptionId: number | null, trainSubscriptionPublicId: string | null, resolutionStatus: ResolutionStatus | null, status: JourneyStatus | null, 
/**
 * The delay at the passenger's own stop, against the PUBLIC timetable
 * (`data::stop_delay`, design doc §9 decision 2): the current leg's destination. `None` until
 * known.
 */
delayMinutes: number | null, 
/**
 * What `delay_minutes` was measured against (`public`, `publicSchedule`
 * or `working`, see `common::public_delay::DelayBasis`); `None` exactly
 * when `delay_minutes` is.
 */
delayBasis: DelayBasis | null, 
/**
 * `true` while `delay_minutes` is a forecast (the train has not reported
 * at that stop yet).
 */
delayProvisional: boolean, 
/**
 * Where the current train leg's detail comes from (additive,
 * 2026-11-22), as on `GET /Journeys/{id}`'s legs (`TrainDetail`):
 * `live` while the train's data is held; `snapshot` once it is pruned
 * but the leg kept its own copy; `unavailable` when pruned and no copy
 * was kept. `null` for an open or untracked leg. For `snapshot` and
 * `unavailable` the leg's recorded outcome, when there is one, fills
 * `status` (`completed` or `cancelled`) and `delayMinutes`; there is
 * nothing live to say beyond it.
 */
trainDetail: TrainDetail | null, 
/**
 * When the leg's copy was last written; set only with `snapshot`.
 */
snapshotAt: string | null, 
/**
 * The current leg's kind: `train` or `untracked` (spec 2026-10-20
 * §2.4). For an untracked leg `originName`/`destinationName` carry its
 * place names, and the five fields below are set.
 */
kind: JourneyLegKind, transitMode: TransitMode | null, lineName: string | null, plannedDeparture: string | null, plannedArrival: string | null, 
/**
 * The untracked leg's clock-only state; `None` for a train leg.
 */
untrackedStatus: UntrackedStatus | null, 
/**
 * The current train leg's `trackingPhase` (see
 * `train_tracking::TrackedTrainState::tracking_phase`); `None` for an
 * open or untracked leg.
 */
trackingPhase: TrackingPhase | null, firstReportExpectedAt: string | null, 
/**
 * The whole journey, not just the current leg (additive, 2026-10-21):
 * how many legs are train legs, have a cancelled train, are train legs
 * with no train picked, are over and have started. A train leg is over
 * once its train is `completed` or has reached the leg's destination
 * per `travel_order::train_arrived_sql`; an untracked leg once its
 * planned arrival has passed. A leg the traveller has arrived on
 * (`arrivedAtDestination` on `GET /Journeys/{id}`) has started and is
 * over, and is not cancelled, whatever its train did next (since
 * 2026-12-25).
 */
trainLegCount: number, 
/**
 * Whether the journey is over, by the same rule that splits the
 * list's travel order (`travel_order`): the last leg has actually
 * arrived (a cancelled last train once its departure has passed), or
 * every leg is finished. Rows come still-to-come first, so the first
 * `true` is where past journeys begin.
 */
travelled: boolean, 
/**
 * The list's sort key (DS-178): when the journey sets off, its first
 * leg's departure (see [`list_journeys_for_user`] for the fallbacks),
 * so a client merging rows from another list (a train tracked on its
 * own) can place them without re-deriving it. Additive, 2026-10-26.
 */
departsAt: string | null, cancelledLegCount: number, unmatchedLegCount: number, finishedLegCount: number, startedLegCount: number, 
/**
 * The delay at the journey's final arrival: the last train leg's
 * public delay at its own destination. A journey is on time or late
 * by this, not by an earlier leg. `None` when not known, when the
 * journey has no train leg, or when that train was cancelled before the
 * traveller arrived on it (since 2026-12-25; before, whenever it was).
 */
finalArrivalDelayMinutes: number | null, finalArrivalDelayProvisional: boolean, 
/**
 * The journey's open break (mid-journey changes spec 2026-10-22 §7),
 * `None` when it works. Additive, 2026-10-23.
 */
openBreakId: number | null, openBreakPublicId: string | null, 
/**
 * The current leg's train's compact cancellation
 * (`data::cancellation`'s list form): full or partial, where it now
 * starts or terminates, and why. `null` when no part of its run is
 * cancelled, and for an open or untracked leg. Additive (2026-10-27).
 */
cancellation: CancellationSummary | null, 
/**
 * Set on a journey the caller follows rather than owns (DS-146,
 * `include=followed` only): who shared it and how. Such a row is
 * read-only. Absent on the caller's own journeys.
 */
followedFrom?: FollowedFrom, 
/**
 * The regular journey (`journey_templates.id`) this journey was made
 * from, so the card can link to it and offer "Skip". Only on the
 * caller's own journeys: `null` on a followed or shared one, and when
 * it wasn't made from one or that was deleted. Additive (2026-11-06).
 */
sourceTemplateId: number | null, sourceTemplatePublicId: string | null, 
/**
 * Minutes to get to the station (regular journeys' leave-by). Only on
 * the caller's own journeys; `null` otherwise. Additive (2026-11-06).
 */
stationBufferMinutes: number | null, 
/**
 * When to leave: the first timed leg's booked departure (or, with the
 * first train cancelled, the break's covered suggestion) less
 * `stationBufferMinutes`. `null` with no buffer, no timed leg, a
 * cancelled first train with nothing suggested, or on a journey the
 * caller doesn't own. Additive (2026-11-06).
 */
leaveBy: LeaveBy | null, 
/**
 * Set on a journey another member shared into one or more of the
 * caller's groups (DS-178, `include=shared` only): one entry per such
 * group, newest share first. Such a row is read-only. Absent on the
 * caller's own journeys; a followed journey that is also shared into
 * one of their groups carries both.
 */
sharedVia?: Array<SharedVia>, 
/**
 * Set when this row's leg is an Iarnród Éireann train (an `ie:`
 * uid): its code and service date, for the Irish train page; `null`
 * otherwise (`data::irish_trains`). Additive (2026-11-06).
 */
irishTrain: IrishTrain | null, };

/**
 * A stored filter, as `GET /Journeys/{id}` serves it.
 */
export type JourneyOperatorFilter = { 
/**
 * `only`, `avoid` or `prefer`.
 */
mode: OperatorMode, 
/**
 * The operators as applied, groups expanded.
 */
codes: Array<string>, 
/**
 * As chosen (`group:GTR`).
 */
entries: Array<string>, };

/**
 * `GET /Journeys/{id}/repeat`'s body.
 */
export type JourneyRepeatResponse = { status: JourneyRepeatStatus, 
/**
 * Why, when `status` is `unsupported`.
 */
unsupported: JourneyRepeatUnsupported | null, 
/**
 * The day and London time planned (the defaults when not asked for).
 */
date: string, 
/**
 * `HH:MM`.
 */
time: string, 
/**
 * The first ride's London time in the plan read, `HH:MM`: the first
 * train's booked one, or the planned one of a Tube, DLR or tram ride
 * before it. `null` when unsupported.
 */
originalTime: string | null, 
/**
 * As a regular plan's: `usual` (the same trains), `same_operator` or
 * `best`, which is also what a journey with no train gets.
 */
reason: RegularPlanReason | null, 
/**
 * Ready to save: train legs as `POST /Journeys/itinerary` takes them
 * (`trainUid`, `serviceDate`, `originCrs`, `destinationCrs`), the
 * Tube, DLR and tram rides and walks between them, and the untracked
 * legs before and after, moved with them.
 */
choice: RegularPlanOption | null, 
/**
 * Other ways there: first the other route's best, or the one that arrives
 * first, then the rest by departure. When `status` is `no_service`, or
 * `pending` for a ride between two trains, there is no `choice` but these
 * may still be ways that leave after the night ends: show them.
 */
alternatives: Array<RegularPlanOption>, 
/**
 * The stations the plan went via (the original changes); empty when
 * it was planned without them.
 */
via: Array<string>, 
/**
 * When `status` is `pending`, the timetables that don't have the day:
 * the trains' first, then each network's. Empty otherwise, or when they
 * couldn't be told.
 */
missing: Array<MissingTimetable>, 
/**
 * The most changes a way there may have, when that left out a faster one
 * than `choice`, or than the first of the `alternatives` without one:
 * `maxChanges` in the regular journey's `planOptions`, or more when this
 * journey or a usual itinerary for the day has. With `no_service` and no
 * `alternatives`, every way that can still be caught has more. `null` when
 * it left out none.
 */
changeLimit: number | null, 
/**
 * `null` when `unsupported`.
 */
search: JourneyRepeatSearch | null, };

/**
 * What was searched, for a search of one's own (`GET /Trips/plan`) without the
 * limit on changes.
 */
export type JourneyRepeatSearch = { 
/**
 * Where the plan read starts and ends, as `origin` and `destination` take
 * it: a CRS, or a Tube, DLR or tram station's code.
 */
origin: string, destination: string, 
/**
 * The regular journey's `planOptions`, without `maxChanges` and `transit`.
 * Only for the journey's owner in the web app: a connected app gets `null`,
 * as when there are none.
 */
planOptions: PlanOptions | null, };

/**
 * What `GET /Journeys/{id}/repeat` found.
 */
export type JourneyRepeatStatus = "planned" | "pending" | "no_service" | "unsupported";

/**
 * Why a journey can't be planned again.
 */
export type JourneyRepeatUnsupported = "irish" | "transit" | "waypoints" | "incomplete";

/**
 * `train_current_state.status` (its CHECK constraint): a train's own
 * status, served as `status` on train and journey responses.
 */
export type JourneyStatus = "awaiting_activation" | "en_route" | "cancelled" | "completed";

/**
 * One calling point of a train's journey, booked schedule merged with the
 * latest reported live data for that location -- see this module's own
 * doc comment and the design doc §2/§3.
 */
export type JourneyStop = { crs: string | null, 
/**
 * The stop's display name: the station's name for a station, else the
 * `tiploc_locations` (or CORPUS) name -- `Heathrow Terminal 3 (bus
 * stop)`, `Marylebone 10 Signal`. `None` only for a TIPLOC no source
 * knows.
 */
name: string | null, 
/**
 * What kind of place this is (`station`, `bus_stop`, `ferry_terminal`,
 * `junction`, `siding`, `passing_point`, `other`); `station` whenever
 * `crs` is set, `None` when nothing is known.
 */
locationType: LocationType | null, 
/**
 * For a bus stop or ferry terminal, the station it belongs to (a
 * `stations` CRS), to link to instead of a page of its own.
 */
parentCrs: string | null, tiploc: string | null, kind: "Origin" | "Intermediate" | "Terminate" | null, actualArrival: string | null, actualDeparture: string | null, 
/**
 * `true` exactly when `actual_arrival` was set from a TRUST movement
 * report (a PASS's time included); `false` when it is `None`. Always
 * present: `false` means "no recorded actual", never "on time" and
 * never "estimated" (`estimated_arrival` is the estimate). `false` on a
 * freshly-built stop, until the movement overlay sets it (DS-638).
 */
actualArrivalIsActual: boolean, 
/**
 * As `actual_arrival_is_actual`, for `actual_departure`.
 */
actualDepartureIsActual: boolean, 
/**
 * The working time to the minute (`timetable.working_minute_arrival`)
 * plus the train's current overall delay, filled in by
 * `apply_delay_estimates` (below) ONLY while `actual_arrival` is still
 * `None` -- i.e. only for a stop live movement data hasn't reported an
 * actual arrival for yet. Always `None` on a freshly-built stop, same
 * as `actual_arrival`/`actual_departure` above, until that pass runs.
 */
estimatedArrival: string | null, 
/**
 * See `estimated_arrival`'s own doc comment -- same contract, gated on
 * `actual_departure` instead.
 */
estimatedDeparture: string | null, 
/**
 * Where `estimated_arrival`/`estimated_departure` came from when it is
 * not the train's own TRUST delay: `"previous-working"` when they are a
 * predicted late start from the incoming train (DS-127). `None` for
 * the existing estimate (and for a stop with none).
 */
estimateSource: "previous-working" | null, lastEventType: string | null, variationStatus: string | null, 
/**
 * How late the train was at this stop, in whole minutes (negative is
 * early), measured against the PUBLIC timetable on the side the stop's
 * latest TRUST report was for (an arrival against the public arrival,
 * a departure against the public departure). `delay_basis` says which
 * public time was used, or that none was known and the working
 * timetable was used instead; see `common::public_delay` (design doc
 * §9 decision 2, §11). `None` until the train reports here.
 *
 * See `apply_stop_status`'s own doc comment for the one exception:
 * cleared to `None` for a [`StopStatus::Skipped`] stop even when a
 * TRUST `PASS` event supplied a value here first.
 */
delayMinutes: number | null, 
/**
 * The baseline `delay_minutes` was measured against: `public` (TRUST's
 * own public time), `publicSchedule` (the CIF public time, when TRUST
 * sent none, e.g. a movement matched from the backlog) or `working`
 * (no public time in that direction: a pass, or the departure of a
 * set-down-only stop). `None` exactly when `delay_minutes` is.
 */
delayBasis: DelayBasis | null, 
/**
 * See [`StopStatus`]'s own doc comment. Computed by `apply_stop_status`,
 * after the live movement overlay -- always `StopStatus::Unknown` on a
 * freshly-built stop, same "None/default until the relevant pass runs"
 * contract every other computed field on this struct already has.
 */
stopStatus: StopStatus, 
/**
 * `Some` only when `stop_status` is [`StopStatus::Skipped`] -- see
 * [`SkipSource`]'s own doc comment for why this lives here rather than
 * nested inside `stop_status` itself.
 */
skipSource: SkipSource | null, 
/**
 * The CURRENT (live/expected) Darwin platform for this stop, from two
 * sources: the origin's pin-time snapshot (`apply_origin_platform`)
 * and, for ANY departing calling point whose station `poller-ldbws`
 * samples, this train's row on that station's current departure board
 * (`stop_board::apply_station_sample_board`, the same unique match as
 * `board`, which wins when its row has a platform; a cancelled row's
 * platform is served with `platform_status` `Cancelled`).
 * Darwin/LDBWS's board only ever reports a station's OWN platform
 * for a service departing FROM it
 * (`poller-ldbws/src/schema.rs`'s `RdmCallingPoint` carries no
 * platform field at all), so a terminating stop, a stop at an
 * unsampled station, a stop whose board row is ambiguous or more than
 * 10 minutes old, or a service that has already left a station's
 * board is `None` -- exactly "not known", never a fabricated value and
 * never another train's platform.
 */
platform: string | null, 
/**
 * The EARLIEST Darwin platform observed for this stop, reconstructing
 * "planned" the same way `common::StationDeparture.planned_platform`
 * does -- see that field's own doc comment. NOT the CIF timetable's
 * booked platform. `None` under the same conditions as `platform`
 * above.
 */
plannedPlatform: string | null, 
/**
 * Whether the live `platform` differs from the one the stop was meant
 * to use. Since DS-127 the comparison is against the timetable's
 * `booked_platform` whenever both are known (catching a change made
 * before the poller first saw the row, and surviving poller
 * restarts), ignoring case, spaces and a sub-platform letter on one
 * side only ("4" against "4A"). Without a booked platform it falls
 * back to `platform` against `planned_platform` (the first platform
 * the poller saw). Always `false` for a stop with no live platform.
 */
platformChanged: boolean, 
/**
 * Whether the train still calls at `platform`: `Some` exactly when
 * `platform` is, `None` otherwise. See [`PlatformStatus`].
 */
platformStatus: PlatformStatus | null, 
/**
 * The TIMETABLED platform from the CIF schedule itself
 * (`schedule_query::CallingPoint::platform`: `LO`/`LT` `19..22`, `LI`
 * `33..36`), independent of any Darwin data -- known for every calling
 * point whose CIF record carries one, including stops at stations
 * `poller-ldbws` never samples and the terminating stop. Deliberately a
 * SEPARATE field from `planned_platform` (Darwin's earliest-observed
 * reconstruction) and never folded into `platform_changed`: the two
 * "planned" notions come from different systems, and a CIF platform
 * can legitimately differ in form from Darwin's (e.g. a sub-platform
 * suffix), so comparing them would risk a false "platform changed".
 * `None` when the CIF field is blank, or the schedule row predates this
 * field -- "not known", never guessed. Since DS-127 it is what
 * `platform_changed` compares against when both are known.
 */
bookedPlatform: string | null, 
/**
 * What `display_platform` rests on (DS-127): `confirmed` when
 * `platform_evidence` is set (DS-180, or Darwin's confirmation, DS-152; `platform` is then that
 * platform), else `board` when a live board shows `platform`, `booked`
 * when only `booked_platform` is known (show it as provisional),
 * `None` when none is. Set by
 * `api::data::journey::apply_platform_basis`.
 */
platformBasis: PlatformBasis | null, 
/**
 * Darwin's Push Port has a platform for this stop but suppresses it
 * from public display (`platsup`, or a station CIS's `cisPlatsup`;
 * DS-152). That platform is not served: `platform` stays as any board
 * shows it (boards hide it too), and `displayPlatform` falls back to
 * the booked one. So "hidden" and "not allocated" differ: `true` here
 * means a platform exists but is not yet public.
 */
platformSuppressed: boolean, 
/**
 * The platform to show (DS-127): the live `platform` when known, else
 * `booked_platform`. A server-side convenience so every client applies
 * the same precedence; `platform` and `booked_platform` keep their
 * meanings.
 */
displayPlatform: string | null, 
/**
 * LDBWS-style live status of this stop (`OnTime`, `Late`, `Cancelled`,
 * `NoReport`, `Arrived`, `Departed`, `Scheduled`), served as `status`.
 * See `data::stop_live_status` for the mapping. Computed last, by the
 * train-detail routes once the train's own status is known, so it is
 * `None` on a freshly built stop.
 */
status: LiveStopStatus | null, 
/**
 * How many minutes late this stop is expected to be; `Some` only when
 * `live_status` is `Late`.
 */
lateMinutes: number | null, 
/**
 * Whether this call is in a cancelled part of the train's run (DS-181):
 * the train is cancelled, terminated short before it, starts after it,
 * or is cancelled between two stations around it. Set with
 * `live_status` by the train-detail routes from the train's
 * `cancellation` (`api::data::cancellation`); `false` on a freshly built
 * stop. A skipped call (`stop_status` `Skipped`) is not counted here.
 */
cancelled: boolean, 
/**
 * This train's row on the stop's current LDBWS departure board
 * (Darwin's `delayReason`/`cancelReason`/`isCancelled`/`etd`), or
 * `None` when there is no unique fresh match. Set by
 * `stop_board::apply_station_sample_board`; see that module's doc for
 * the matching rules and when it is null. Serialized as `null`, never
 * omitted.
 */
board: StopBoard | null, scheduledArrival: string | null, scheduledDeparture: string | null, publicArrival: string | null, publicDeparture: string | null, workingArrival: string | null, workingDeparture: string | null, workingPass: string | null, canBoard: boolean, canAlight: boolean, requestStop: boolean, passingPoint: boolean, };

/**
 * `GET /JourneyTemplates/{id}`'s response. `daysOfWeek`/`active`/
 * `startsOn`/`endsOn`/`defaultMatchMode`/`autoCommitRule` are all real,
 * round-tripped fields (so a future Phase C edit UI has somewhere to
 * read/write) -- this plan's own frontend (Task 8) renders NONE of them
 * as editable controls; see that task's own scope note.
 */
export type JourneyTemplateDetailResponse = { id: number, publicId: string, customName: string | null, createdAt: string, updatedAt: string, daysOfWeek: number | null, active: boolean, startsOn: string | null, endsOn: string | null, defaultMatchMode: TemplateMatchMode, autoCommitRule: AutoCommitRule | null, legs: Array<JourneyTemplateLegDetailResponse>, 
/**
 * Regular journeys (additive): `null` for a template without a
 * target. See `JourneyTemplateListItem` for `nextDate` and
 * `skippedDates`.
 */
originCrs: string | null, originName: string | null, destinationCrs: string | null, destinationName: string | null, target: TemplateTarget | null, planOptions: PlanOptions | null, usualItinerary: UsualItinerary | null, pairedTemplateId: number | null, pairedTemplatePublicId: string | null, nextDate: string | null, skippedDates: Array<string>, 
/**
 * Minutes to get to the station, for the leave-by (additive); `null`
 * for none.
 */
stationBufferMinutes: number | null, 
/**
 * Bank holidays (additive): see `JourneyTemplateListItem`.
 */
skipBankHolidays: boolean, nextSkips: Array<NextSkip>, 
/**
 * See `JourneyTemplateListItem` (additive).
 */
upcomingDates: Array<UpcomingDate>, 
/**
 * See `JourneyTemplateListItem` (additive).
 */
pausedUntil: string | null, 
/**
 * See `JourneyTemplateListItem` (additive).
 */
recurrenceKind: RecurrenceKind, intervalWeeks: number, anchorWeek: string | null, extraDates: Array<string>, 
/**
 * A different time on some days (R3, additive): each weekday's own
 * target and usual train, weekday order; empty for none. `legs` are
 * the template's own; a journey on one of these weekdays is made from
 * that day's usual train instead.
 */
dayOverrides: Array<DayOverride>, };

export type JourneyTemplateLegDetailResponse = { originCrs: string | null, originName: string | null, destinationCrs: string | null, destinationName: string | null, departAfter: string | null, departBefore: string | null, arriveAfter: string | null, arriveBefore: string | null, };

/**
 * One row of `GET /JourneyTemplates/mine` -- deliberately lighter than the
 * full detail response, mirroring `journeys::JourneyListItem`'s own
 * "list is lighter than detail" split. Summarizes a multi-leg template as
 * "first leg's origin -> last leg's destination," the same rollup
 * `app/journeys/[id]/page.tsx`'s `defaultJourneyTitle` computes client-side
 * for a journey with no `customName` -- computed server-side here instead
 * since a list row has no per-leg detail to compute it from client-side.
 */
export type JourneyTemplateListItem = { id: number, publicId: string, customName: string | null, createdAt: string, legCount: number, firstOriginCrs: string | null, firstOriginName: string | null, lastDestinationCrs: string | null, lastDestinationName: string | null, active: boolean, daysOfWeek: number | null, 
/**
 * `"manual"` or `"auto"`, as `GET /JourneyTemplates/{id}` serves it.
 */
defaultMatchMode: TemplateMatchMode, 
/**
 * The next London date the sweep will add this template's journey on:
 * `None` when it is paused, not recurring, past its `endsOn`, or has
 * no matching day left (`regular_journeys::TemplateDates::next_run_on`).
 */
nextRunOn: string | null, 
/**
 * Whether any leg has no departure or arrival time at all. Such a leg
 * gets no reminder and can't be picked for automatically, so the list
 * asks for times.
 */
hasOpenLegs: boolean, 
/**
 * Regular journeys (phase 1, additive): the target's stations (with
 * names), the target, the paired return template, the recurrence
 * window, the next date and the skipped dates. The target fields are
 * `null` for a template without a target.
 */
originCrs: string | null, originName: string | null, destinationCrs: string | null, destinationName: string | null, target: TemplateTarget | null, pairedTemplateId: number | null, pairedTemplatePublicId: string | null, startsOn: string | null, endsOn: string | null, 
/**
 * The next due date on or after London's today that isn't skipped,
 * and isn't today once today's journey has started: the date "Skip
 * next" skips. `None` when paused, not recurring or past `endsOn`.
 */
nextDate: string | null, 
/**
 * Skipped dates from today on, ascending.
 */
skippedDates: Array<string>, 
/**
 * Bank holidays (phase 5, additive): whether the template skips the
 * bank holidays of its owner's division (default true), and the dates
 * it passes over before `nextDate`, ascending, with why
 * (`regular_journeys::TemplateDates::next_skips`).
 */
skipBankHolidays: boolean, nextSkips: Array<NextSkip>, 
/**
 * The next 8 scheduled dates from today, due or skipped, each with
 * its skip reason or `null` (additive; a superset of `nextSkips`).
 * The reasons may grow: show one you don't know as skipped.
 */
upcomingDates: Array<UpcomingDate>, 
/**
 * Paused until this date (additive): no journey is made for a date
 * before it, and it runs again on it with nothing to do. `null` when
 * not paused that way (`active: false` is the pause with no end).
 */
pausedUntil: string | null, 
/**
 * The recurrence pattern (R2, additive): `"weekly"` (the weekdays)
 * or `"dates"` (only `extraDates`); every `intervalWeeks` weeks from
 * the week of `anchorWeek` (a Monday, `null` every week); and the
 * dates it also runs on, from today on. A kind this client doesn't
 * know: show its next dates, not its days.
 */
recurrenceKind: RecurrenceKind, intervalWeeks: number, anchorWeek: string | null, extraDates: Array<string>, 
/**
 * A different time on some days (R3, additive): each weekday's own
 * target, weekday order; empty for none. See
 * `data::day_overrides`.
 */
dayOverrides: Array<DayOverrideSummary>, };

export type JsonValue = number | string | boolean | Array<JsonValue> | { [key in string]: JsonValue } | null;

/**
 * `Lastlocation` read: `"Departed Dundalk"` is `Departed` at `"Dundalk"`.
 */
export type LastLocation = { event: LastLocationEvent, place: string, };

/**
 * What `Lastlocation` says happened.
 */
export type LastLocationEvent = "departed" | "arrived";

/**
 * A change that works only because the train it changes onto is running
 * late (DS-141): served as a train leg's `live.reliesOnLateDeparture` on
 * `/Trips/plan` (`T` a local clock time), and as a saved journey's
 * `connection.reliesOnLateDeparture` and an alternative's train leg's
 * (`T` an instant). Absent otherwise.
 *
 * The live overlay keeps a late train late (no recovery is modelled), so
 * such a change is offered, but the train could make up time and leave
 * nearer its booked time, before the traveller can reach it.
 */
export type LateDepartureReliance<T> = { 
/**
 * The onward train's timetabled (public, else working) departure.
 */
scheduledDeparture: T, 
/**
 * Its expected (live) departure, which the change was judged on.
 */
expectedDeparture: T, 
/**
 * `expected_departure` less `scheduled_departure`, in minutes.
 */
delayMinutes: number, 
/**
 * The spare minutes the change would have, after its minimum change
 * time, were the train to leave on time: always negative (that many
 * minutes short).
 */
slackIfOnTimeMinutes: number, };

/**
 * When to leave for a journey.
 */
export type LeaveBy = { 
/**
 * `departure` less the station buffer.
 */
at: string, 
/**
 * The departure it is timed from: the first timed leg's booked
 * departure, or the suggestion's (a cancelled train's replacement, or
 * the plan sweep's for a train nobody has picked).
 */
departure: string, basis: LeaveByBasis, };

/**
 * What a leave-by is timed from.
 */
export type LeaveByBasis = "booked" | "suggestion" | "usual" | "closest";

/**
 * The calls a leg boards and ends at, on a train that calls twice at either
 * of its stations: positions in the leg's `trackedTrainState.journeyStops`
 * (from 0) and those calls' timetabled times.
 */
export type LegCalls = { boardStop: number, alightStop: number, departure: string | null, arrival: string | null, };

/**
 * One row of `GET .../legs/{legId}/candidates`: the shared calling-point
 * row (`render::calling_point_departure_json`) at the leg's origin, plus
 * where the LEG ends and when ([`leg_candidate_json`]), and the train's
 * service mode.
 */
export type LegCandidate = { legOriginCrs: string, legDestinationCrs: string, 
/**
 * The public arrival at the leg's destination, else the working one;
 * `null` when the schedule records neither.
 */
legDestinationArrival: string | null, legDestinationArrivalDayOffset: number, legPublicDestinationArrival: string | null, legWorkingDestinationArrival: string | null, 
/**
 * Days after the service date's midnight at which `scheduled` falls
 * (additive, 2026-12-11): `1` for a departure after midnight that is
 * still the same train day, `0` otherwise. Rows come in train-day
 * order, so the after-midnight ones are last.
 */
dayOffset: number, 
/**
 * The train's live state on the search's service date, as on
 * `/public/trains/search` rows: its status, delay (in minutes, at its
 * last report, not at this leg's stations) and whether it is
 * cancelled. `null` with no live state: a future day, a train not yet
 * running, or a failed read.
 */
live: LineTrainSummaryLive | null, 
/**
 * A predicted late start from the incoming working (DS-127), as the
 * train view serves it: `null` unless the train has no TRUST report
 * yet, is within three hours of departure, its previous working's
 * delay is more than the booked turnaround absorbs, and Darwin has no
 * forecast for this departure of its own (Darwin's supersedes it).
 * Medium or high confidence carries `lateMinutes`; show it hedged,
 * never as an expected time.
 */
predictedStart: PredictedStart | null, 
/**
 * `null` only for a stored row without one, which `schedule-reference`
 * never writes: typed as always set.
 */
uid: string, scheduled: string | null, 
/**
 * The CRS of the station the call is at: the station asked for, or
 * on a platform group's search (St Pancras `STP`, Paddington `PAD`)
 * the member the train calls at (`SPL`, `SPX`, `PDX`).
 */
stationCrs: string, 
/**
 * A short label for a member's calls on its group's search
 * ("Eurostar", "Crossrail platforms", "High level"), read from the
 * member's name; `null` for the group's own calls, on a station that
 * is not a group's, and for a member whose name says nothing to tell
 * it apart (then `stationCrs` is all there is).
 */
stationLabel: string | null, originCrs: string | null, destinationCrs: string | null, destinationName: string | null, destinationArrival: string | null, destinationArrivalDayOffset: number, publicDeparture: string | null, publicDestinationArrival: string | null, workingDeparture: string | null, workingDestinationArrival: string | null, 
/**
 * The operator's ATOC code.
 */
operator: string | null, 
/**
 * The CIF Train Identity (headcode, e.g. `1S00`).
 */
identity: string | null, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * `GET .../legs/{legId}/candidates`'s body.
 */
export type LegCandidatesResponse = { results: Array<LegCandidate>, nextCursor: string | null, 
/**
 * With `?earlier=N` on the first page (additive, 2026-11-18): up to N
 * trains leaving just before the search's earliest departure, in
 * departure order, that the traveller can still catch (not already
 * gone today, and after they are ready from the previous leg). Absent
 * when none are asked for or found.
 */
earlier?: Array<LegCandidate>, };

/**
 * The change onto a leg from the one before it (`connection` on every
 * leg of `GET /Journeys/{id}` after the first).
 */
export type LegConnection = { 
/**
 * Minutes from the previous leg's expected arrival (reported, else
 * estimated, else timetabled) to this leg's expected departure.
 * Negative when this leg leaves first. `null` when either is unknown.
 */
gapMinutes: number | null, 
/**
 * The time the change needs: the boarding station's minimum change
 * time, a fixed link's minutes plus that, or 0 staying on one train;
 * for the journey's owner reading with their session, plus their own
 * extra change minutes (`extraMinutes`).
 * `null` when not known (see [`ConnectionState::Unknown`]) or when the
 * next leg is untracked (a walk or a Tube ride starts when you do).
 */
minimumChangeMinutes: number | null, state: ConnectionState, 
/**
 * Set when the change works only because the next train is running
 * late (additive, DS-141; absent otherwise): it would not, on the
 * next train's timetabled departure. The state is judged as before
 * (usually `ok`); this says the train could leave earlier than
 * expected. See [`trip_plan_live::LateDepartureReliance`].
 */
reliesOnLateDeparture?: LateDepartureReliance<string>, 
/**
 * Onto a timetabled leg (DS-237, additive; absent otherwise): the
 * ride its timetable has first from when the traveller gets there,
 * when that is not the planned one (the traveller arrives late, or
 * the timetable has moved it). The changes after it are judged from
 * its arrival. Scheduled times, never live.
 */
nextTimetabled?: TimetabledRide, 
/**
 * The traveller's own extra minutes to change trains that are in
 * `minimumChangeMinutes` (additive, DS-757; `PUT
 * /preferences/change-time`), so a client can say "needs M, including E
 * extra". Absent when there is none, on a change that needs no time,
 * and on every read but the journey owner's own session read (a group
 * member, a share link and a delegated caller get neither it nor the
 * extra in `minimumChangeMinutes`). Absent too with
 * `JOURNEY_TIGHT_CONNECTIONS` off, when it is not applied.
 */
extraMinutes?: number, };

/**
 * A train leg's Delay Repay estimate, as `GET /Journeys/{id}` serves it
 * on each of the owner's tracked GB train legs (`delayRepay`). The same
 * fields the per-ticket route served until 2026-11.
 */
export type LegDelayRepay = { 
/**
 * Why there is no delay at all, when that is known up front: a bus or
 * ferry is never reported live, so its delay cannot be measured.
 * `None` for a train.
 */
unmeasurableReason: string | null, 
/**
 * Whether the leg's ticket details say single or return; `false`
 * means the 120-minute band shows both readings.
 */
ticketKnown: boolean, 
/**
 * Where the passenger boards: the leg's origin, else the tracked
 * train's pinned boarding station. `null` when neither is known
 * (additive, DS-638).
 */
boardingCrs: string | null, 
/**
 * When the train ACTUALLY left `boardingCrs`, as TRUST reported it
 * (RFC 3339). `null` when no departure was reported there (TRUST only
 * reports at timing points, so a boarding station that is not one never
 * has one), for a bus or ferry, and for a leg whose train data was
 * pruned. Never an estimate or the booked time.
 */
boardingActualDeparture: string | null, 
/**
 * `boardingActualDeparture` minus the booked PUBLIC departure there, in
 * whole minutes (positive is late, truncated toward zero). `null` when
 * either is missing.
 */
boardingDelayMinutes: number | null, 
/**
 * Which baseline `boardingDelayMinutes` used, spelled as `delayBasis`;
 * `null` exactly when `boardingDelayMinutes` is. It can differ from
 * `delayBasis`: each is judged on its own station's times.
 */
boardingDelayBasis: DelayBasis | null, 
/**
 * The delay against the PUBLIC arrival at `measured_at_crs` (design
 * doc §9 decision 3): measured once the train has arrived (or, at a
 * departure-only station, departed), projected before then
 * (`provisional`). `None` when `outcome` is `notReached`.
 */
delayMinutes: number | null, 
/**
 * `true` while `delay_minutes` (and `estimate`) are a projection.
 */
provisional: boolean, 
/**
 * See `common::public_delay::DelayBasis`; `None` exactly when
 * `delay_minutes` is.
 */
delayBasis: DelayBasis | null, 
/**
 * Where the delay was measured: the leg's destination, else the pin
 * destination, else the terminus (a journey's: its booked final
 * station). Set when `delay_minutes` is, and
 * when `outcome` is `notReached` (the destination not reached).
 */
measuredAtCrs: string | null, 
/**
 * `measured_at_crs`'s station name, when known.
 */
measuredAtName: string | null, 
/**
 * See [`Outcome`]; `None` while not known yet.
 */
outcome: Outcome | null, 
/**
 * `true` for an operator running its own compensation scheme: no
 * percentage, just the claim link.
 */
ownScheme: boolean, 
/**
 * The scheme's operator, when it is one in [`OPERATORS`] (else `None`:
 * the ticket's own `operator` text is the best name).
 */
schemeOperator: string | null, estimate: DelayRepayEstimate | null, 
/**
 * Always populated, independent of `estimate`: no caller is ever left
 * with nowhere real to go.
 */
claimUrl: string, 
/**
 * Always populated, independent of `estimate`.
 */
disclaimer: string, 
/**
 * [`RULES_CHECKED_ON`].
 */
rulesCheckedOn: string, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * A train leg's live status, served as the leg's `live`.
 */
export type LegLive = { 
/**
 * `Cancelled`, `Departed`, `Late`, `Delayed`, `OnTime` or `Scheduled`
 * -- the `stop_live_status` vocabulary, for the boarding call.
 */
status: LegLiveStatus, 
/**
 * The train does not call at the boarding or alighting stop today.
 */
cancelled: boolean, 
/**
 * Minutes late departing the boarding stop, when known or propagated.
 */
delayMinutes: number | null, 
/**
 * Minutes late arriving at the alighting stop, when known or propagated.
 */
arrivalDelayMinutes: number | null, 
/**
 * The alighting stop's arrival is an actual: the train has reached
 * (or passed) it and `arrivalDelayMinutes` is how late it was. Absent
 * when the arrival is an estimate, a forecast or a delay carried from
 * an earlier call (additive, DS-534).
 */
arrivalIsActual?: boolean, 
/**
 * Darwin's cancel/delay text, else TRUST's cancellation reason.
 */
reason: string | null, 
/**
 * `darwin` or `trust`, when `reason` is set.
 */
reasonSource: string | null, 
/**
 * Live platform at the boarding stop (fresh board only).
 */
platform: string | null, 
/**
 * When the newest fact behind this was observed.
 */
observedAt: string | null, 
/**
 * Whether the change onto this leg from the previous train leg still
 * works on live times; `None` for the first train leg.
 */
interchangeFeasible: boolean | null, 
/**
 * Set when that change works only because this train is running late
 * (additive, DS-141; absent otherwise): see [`LateDepartureReliance`].
 */
reliesOnLateDeparture?: LateDepartureReliance<string>, };

/**
 * A trip plan train leg's live `status`: `trip_plan_live`'s boarding-call
 * status.
 */
export type LegLiveStatus = "Cancelled" | "Departed" | "Delayed" | "Late" | "OnTime" | "Scheduled";

/**
 * A window leg's search filters (DS-215): the Trains section's Between
 * stations filters, saved with the leg's window so its candidates list
 * only the trains they allow. Each value is the text
 * `GET /public/trains/search` takes for the same filter (`operator`,
 * `origin` as `startsAt`, `terminates_at`, `previously_calls_at`,
 * `previously_stops_at`, `calls_at`, `via`, `avoid`, `avoid_stop`), so the
 * same parsers check it (`routes::trains::leg_filters`). `startsAt` is
 * that search's `origin`, renamed here because a leg's `origin` is where
 * the traveller boards. The wire shape and the
 * `journey_legs.search_filters` column's JSON are both this struct.
 */
export type LegSearchFilters = { operator?: string, startsAt?: string, terminatesAt?: string, previouslyCallsAt?: string, previouslyStopsAt?: string, callsAt?: string, via?: string, avoid?: string, avoidStop?: string, };

export type LegSkipResponse = { originSkipped: boolean, destinationSkipped: boolean, };

/**
 * A leg's ticket details, as `GET /Journeys/{id}` serves them on each of
 * the owner's train legs and `PUT .../ticket` answers.
 */
export type LegTicket = { ticketType: LegTicketType, 
/**
 * Valid on [`Self::operator_code`]'s trains only.
 */
operatorOnly: boolean, 
/**
 * The train company it is limited to (an ATOC code), set exactly when
 * `operator_only` is.
 */
operatorCode: string | null, name: string | null, source: LegTicketSource, 
/**
 * The departure the Wallet pass gave, when it gave one.
 */
departureDate: string | null, };

/**
 * What a Wallet pass says, for the leg's ticket form to show before the
 * owner saves it. Nothing is stored.
 */
export type LegTicketPrefill = { ticketType: LegTicketType, 
/**
 * The pass's ticket type says it is for one company only.
 */
operatorOnly: boolean, 
/**
 * The ticket type as the pass printed it.
 */
ticketTypeText: string | null, 
/**
 * The departure the pass gives, when it gives one.
 */
departureDate: string | null, 
/**
 * Whether that departure is on the leg's own date (London); `null`
 * when the pass gives none.
 */
departureDateMatchesLeg: boolean | null, 
/**
 * Send this back with `source: "wallet"` and the `departureDate` above
 * to save the pass's details as from a pass; good for an hour, for
 * this leg only.
 */
prefillToken: string, };

/**
 * `PUT /Journeys/{id}/legs/{legId}/ticket`'s body.
 */
export type LegTicketRequest = { ticketType: LegTicketType, 
/**
 * Valid on the leg's train company's trains only.
 */
operatorOnly: boolean, 
/**
 * Absent, `null` or blank: no name.
 */
name?: string | null, 
/**
 * `wallet` when the details came from a Wallet pass prefill (with its
 * `prefillToken`, or when re-saving a ticket already saved from a
 * pass); `manual` when absent.
 */
source?: LegTicketSource | null, 
/**
 * The prefill's departure, kept with a `wallet` source only.
 */
departureDate?: string | null, 
/**
 * The `prefillToken` the pass upload for this leg answered with; what
 * a `wallet` source and `departureDate` are checked against.
 */
prefillToken?: string | null, };

/**
 * Where a leg's ticket details came from.
 */
export type LegTicketSource = "manual" | "wallet";

/**
 * The kind of ticket, as far as Delay Repay and the alternatives care.
 */
export type LegTicketType = "single" | "return" | "advance" | "offPeak" | "season" | "unknown";

/**
 * A leg's `timetable` on `GET /Journeys/{id}`: what the network's active
 * timetable says about it now. Scheduled times only.
 */
export type LegTimetable = { network: string, 
/**
 * `null` when the active feed no longer has the line.
 */
line: LineView | null, state: MatchState, 
/**
 * The ride found (`matched` or `retimed`); else `null`.
 */
scheduledDeparture: string | null, scheduledArrival: string | null, headsign: string | null, 
/**
 * Boarding to alighting; empty without a ride.
 */
calls: Array<TimetabledCall>, 
/**
 * How often the line runs between the two stations around the
 * planned time; absent with too few rides to say.
 */
headwayMinutes?: number, 
/**
 * Current disruption on the line (the plan's transit leg notices).
 */
notices: Array<TransitLegNotice>, 
/**
 * On a network whose stations are `TfL`'s stops (`tfl`, phase C), so
 * with `TfL`'s live arrivals: which of
 * the boarding stop's predictions are for this ride's line and reach
 * the alighting stop. Absent elsewhere, and when no pattern of the
 * line serves the two stops.
 */
liveArrivals?: LiveArrivalsFilter, };

/**
 * What a leg's train did, on each leg of `GET /Journeys/{id}/revisions`.
 */
export type LegTrainRecord = { 
/**
 * `following` until the train is over, which is a day or two after it
 * ran. It does not mean that the train is still running: `status` says.
 */
state: TrainRecordState, 
/**
 * `rebuilt` when it was put together afterwards.
 */
provenance: TrainRecordProvenance, sources: Array<TrainRecordSource>, 
/**
 * What wasn't kept; empty while `following`.
 */
missing: Array<TrainRecordGap>, capturedAt: string, completedAt: string | null, 
/**
 * The day the train started, which can be the day before the leg's
 * `serviceDate`.
 */
trainDate: string | null, 
/**
 * The train's last status; `null` when it was never reported.
 */
status: string | null, cancellation: RecordedCancellation | null, stops: Array<RecordedStop>, 
/**
 * The stops of the leg, as indices into `stops`; `null` when they can't be
 * told.
 */
boardingIndex: number | null, alightingIndex: number | null, 
/**
 * How late the train was at the leg's last stop, in minutes; `null` when it
 * did not arrive there or that isn't known.
 */
arrivalDelayMinutes: number | null, };

/**
 * A leg a move saved without its timetable link, as `POST
 * /Journeys/itinerary` says it in a leg's `timetableNotSaved`.
 */
export type LegWithoutTimetable = { legPublicId: string, reason: TimetableNotSaved, };

export type LineCatalogueStation = { crs: string, name: string | null, role: string, };

/**
 * Minimal cross-source projection — just enough to answer "what stations
 * and operators does this line cover", for both catalogue and custom
 * lines alike. Deliberately separate from `CustomLineDetail`/`get_line`:
 * that endpoint is custom-only by design (its 404-for-a-catalogue-id
 * behavior is how the frontend detail page tells custom and catalogue
 * lines apart — see `frontend/app/lines/[id]/page.tsx`'s `isCustom`
 * check), so extending it to also serve catalogue lines would silently
 * break that detection instead of adding a tooltip.
 */
export type LineDefinitionSummary = { stations: Array<string>, operators: Array<string>, };

/**
 * A line train's `direction` by the line's catalogue order.
 */
export type LineDirection = "up" | "down" | "loop";

/**
 * `lineDue`: Europe/London local `HH:MM:SS`, `dayOffset` days after the
 * service date.
 */
export type LineDue = { time: string, dayOffset: number, };

/**
 * A group a custom line is shared into, as the line's OWNER sees it on
 * their own edit page ("Shared with: Family, Commute Buddies").
 */
export type LineGroupRef = { id: string, name: string, };

/**
 * Where a `GET /public/lines` row comes from: `routes::lines::list_lines`.
 */
export type LineSource = "catalogue" | "custom" | "tfl";

export type LineStationRef = { crs: string, name: string | null, };

/**
 * One status of a [`LineStatusReportJson`].
 */
export type LineStatus = { statusSeverity: number, statusSeverityDescription: string, reason: string, dataQuality: DataQuality, validityPeriods: Array<ValidityPeriod>, sampleStats?: SampleStats, sampleAvailability: SampleAvailability, fullCoverageStats?: SampleStats, fullCoverageAvailability: FullCoverageAvailability, 
/**
 * Only with `?detail=true` (and always on `StopPoint`).
 */
disruption?: Disruption, };

/**
 * A line's status report, TfL-shaped: `GET /Line/Mode/{mode}/Status`,
 * `GET /Line/{ids}/Status`, `GET /StopPoint/{crs}/Disruption` and the
 * status history.
 */
export type LineStatusReport = { $type: "DistantSignal.LineStatusReport", id: string, name: string, modeName: string, operators: Array<string>, 
/**
 * RFC 3339, `+00:00`.
 */
computedAt: string, lineStatuses: Array<LineStatus>, 
/**
 * A line with a `TfL` counterpart merged away from `/public/lines`:
 * the counterpart's current statuses (see
 * [`to_tfl_shape_with_overlay`]). Absent otherwise.
 */
tflStatus?: Array<LineStatus>, 
/**
 * The current-status routes' disruptions announced for the line that
 * have not started yet ([`upcoming_json`]). Absent from the history
 * and `StopPoint` routes.
 */
upcoming?: Array<UpcomingDisruption>, 
/**
 * The published timetable has no trains for the line today. Absent
 * when it has some, and when that isn't known: no timetable for the
 * day, one that couldn't be read, or a live train. Not part of
 * `lineStatuses`, which can still have a disruption. Absent from the
 * history routes.
 */
noTrains?: NoTrains, 
/**
 * The credits the line's data needs ([`line_attribution`]), plus
 * `TfL`'s with a `tflStatus` overlay.
 */
attribution: Array<TransitAttribution>, };

export type LineSummary = { id: string, name: string, category: string, operators: Array<string>, source: LineSource, };

/**
 * A time with its day offset, as the API writes `lineDue`.
 */
export type LineTime = { time: string, dayOffset: number, };

export type LineTimetablePage = { lineId: string, date: string, scopeApplied: boolean, scopes: Array<LineTrainScope>, directions: Array<LineDirection> | null, from: string | null, to: string | null, at: string | null, stations: Array<LineCatalogueStation>, 
/**
 * The day's trains under `scope`, `from` and `to`, per scope and
 * direction (`none` without one) -- before `dir`, `at` and the
 * cursor: the direction tabs' counts.
 */
counts: { [key in string]: { [key in string]: number } }, trains: Array<LineTimetableTrain>, 
/**
 * Pass back as `after` for the next page; `null` on the last.
 */
nextCursor: string | null, 
/**
 * The published timetable has no trains for the line on `date`,
 * whatever the filters. Absent when it has some or that isn't known,
 * and on a page with trains.
 */
noTrains?: NoTrains, };

export type LineTimetableTrain = { 
/**
 * When the train is listed: its departure from `from`, else its time
 * on the line (`lineDue`).
 */
time: LineTime, 
/**
 * Its arrival at `to`, when `to` was given.
 */
arrival: LineTime | null, uid: string, operator: string | null, scope: LineTrainScope | null, direction: LineDirection | null, lineDue: LineTime | null, origin: LineStationRef | null, destination: LineStationRef | null, onLineStops: Array<LineTrainStop>, live: LineTrainSummaryLive | null, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * One calling point of a `schedule_line_population` entry, served
 * verbatim as a line train's `callingPoints`: `schedule-query`'s
 * `records::CallingPoint` serialization (snake case, times `HH:MM:SS`),
 * which the api never parses. A field added there is added here.
 */
export type LineTrainCallingPoint = { tiploc: string, kind: CallingPointKind, booked_arrival: string | null, booked_departure: string | null, is_half_minute_arrival: boolean, is_half_minute_departure: boolean, day_offset: number, 
/**
 * CIF's packed activity codes.
 */
activity: string, public_arrival: string | null, public_departure: string | null, platform: string | null, 
/**
 * A passing point's booked pass; absent at a call.
 */
booked_pass?: string, };

/**
 * One `GET /public/lines/{id}/trains` result entry, as built by
 * [`line_train_json`]. Same wire shape the route has always had (it used
 * to be a `json!` object with exactly these keys).
 */
export type LineTrainEntry = { uid: string, 
/**
 * The population entry's own calling points, verbatim.
 */
callingPoints: Array<LineTrainCallingPoint> | null, scheduleOriginCrs: string | null, scheduleOriginName: string | null, scheduleDestinationCrs: string | null, scheduleDestinationName: string | null, liveStatus: LineTrainLiveStatus | null, scope?: LineTrainScope, direction?: LineDirection, runFirstCrs?: string, runLastCrs?: string, lineDue?: LineDue, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * A line train's live state, when a `trains` row exists for it: a
 * hand-picked subset of `PublicTrainState` (no calling points or journey
 * stops).
 */
export type LineTrainLiveStatus = { trainsId: number, trainId: string | null, originCrs: string | null, originName: string | null, destinationCrs: string | null, destinationName: string | null, scheduledDeparture: string | null, status: JourneyStatus | null, lastReportedLocation: string | null, lastEventType: string | null, delayMinutes: number | null, delayBasis: DelayBasis | null, delayProvisional: boolean, nextCallingPoint: string | null, etaNext: string | null, etaSource: EtaSource | null, operatorCode: string | null, operatorName: string | null, cancelled: boolean, cancelReasonCode: string | null, cancelReason: string | null, changeOfOriginReasonCode: string | null, changeOfOriginReason: string | null, };

/**
 * A line train's `scope`: `schedule_line_population`'s membership
 * (`data::queries` population entries; line membership design).
 */
export type LineTrainScope = "line" | "shared" | "touch";

export type LineTrainStop = { crs: string, time: string, dayOffset: number, };

export type LineTrainSummary = { uid: string, operator: string | null, scope: LineTrainScope | null, direction: LineDirection | null, lineDue: LineTime | null, origin: LineStationRef | null, destination: LineStationRef | null, onLineStops: Array<LineTrainStop>, live: LineTrainSummaryLive | null, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * The compact live status the summary carries.
 */
export type LineTrainSummaryLive = { status: JourneyStatus | null, delayMinutes: number | null, delayProvisional: boolean, cancelled: boolean, 
/**
 * The cancellation's TRUST glossary text while `cancelled` (DS-181;
 * `PublicTrainState::cancel_reason`), `null` without one. These rows
 * have no calling points to place a partial cancellation on.
 */
cancelReason: string | null, lastReportedLocation: string | null, };

/**
 * The whole summary body.
 */
export type LineTrainsSummary = { lineId: string, date: string, scopeApplied: boolean, scopes: Array<LineTrainScope>, window: LineTrainsWindow | null, at: string | null, directions: Array<LineDirection> | null, stations: Array<LineCatalogueStation>, 
/**
 * Trains in the window, per scope and direction (`none` for a train
 * without one), before the `direction` filter -- for tab counts.
 */
counts: { [key in string]: { [key in string]: number } }, truncated: boolean, trains: Array<LineTrainSummary>, 
/**
 * Only with `at`.
 */
running: Array<LineTrainSummary> | null, };

export type LineTrainsWindow = { from: string, to: string, };

/**
 * A ride's line, as a plan's transit leg shows it.
 */
export type LineView = { 
/**
 * The public id, `tfl:victoria`, `metrolink:blue`.
 */
id: string, name: string, colour: string | null, 
/**
 * `tube`, `dlr`, `tram` (a line's own, else the network's).
 */
mode: string | null, 
/**
 * Who runs the line (additive, DS-522): `LT` for the Underground,
 * `ds:DLR`, `ds:METROLINK` and so on, the planner's operator codes
 * (`planner_operators::transit_operator`). Absent when none is known.
 */
operator?: string, };

/**
 * What a client picks from `GET /public/tfl/stops/{stopId}/arrivals` for
 * a timetabled leg (DS-237, phase C): the groups of `lineId`, and in them
 * the trains whose destination is one of `destinations`, the last stations
 * of the line's timetabled patterns from the boarding stop through the
 * alighting one. Indicative: a prediction is not the leg's ride.
 */
export type LiveArrivalsFilter = { 
/**
 * The boarding stop, `TfL`'s spelling (`940GZZLUEUS`).
 */
stopId: string, 
/**
 * `TfL`'s line id (`victoria`; the network's local ids are `TfL`'s).
 */
lineId: string, 
/**
 * Station names, as the timetable names them, sorted.
 */
destinations: Array<string>, };

/**
 * A train's live state, as far as the boards show it.
 */
export type LiveState = "noReport" | "running" | "arrived" | "notSeenRecently";

/**
 * See the module doc for each value's meaning. `PascalCase` on the wire,
 * like `StopStatus` beside it.
 */
export type LiveStopStatus = "OnTime" | "Late" | "Cancelled" | "NoReport" | "Arrived" | "Departed" | "Scheduled";

/**
 * A non-station location suggestion's `kind`:
 * `reference::Suggestion::from_location`.
 */
export type LocationSuggestionKind = "bus" | "ferry";

/**
 * What kind of place a TIPLOC is, as far as a passenger cares.
 *
 * Derived by `schedule-reference` from, in order: whether the TIPLOC is a
 * station (a STANOX and a bookable CRS), which kinds of service call there
 * (CIF train status: bus or ship services only), then name heuristics
 * ([`classify_name`]), then whether rail services only ever pass it.
 */
export type LocationType = "station" | "bus_stop" | "ferry_terminal" | "junction" | "siding" | "passing_point" | "other";

/**
 * What `POST /auth/logout-everywhere` answers: where to send the browser
 * to end its identity provider session too.
 */
export type LogoutEverywhereResponse = { 
/**
 * The identity provider's end-session URL (`SSO_END_SESSION_URL`), an
 * absolute `https` URL with no query. The site navigates the browser
 * to it; the provider then ends this browser's login session and sends
 * the back-channel logout.
 */
endSessionUrl: string, };

/**
 * What `POST /auth/logout` answers when logging out also ends the identity
 * provider's session in this browser. Without that, it is a `204`.
 */
export type LogoutResponse = { 
/**
 * The identity provider's page that ends its session in this browser
 * and returns to the site: an absolute `https` URL with no query, the
 * same for everyone.
 */
loginServiceLogoutUrl: string, 
/**
 * Whether that page answered just now. If not, the person is logged out
 * of Distant Signal but may still be logged in to the provider here, so
 * say so instead of sending them there. Asking again is safe: logging
 * out without a session answers the same.
 */
loginServiceReachable: boolean, };

/**
 * `journey_legs.match_mode` (its CHECK constraint).
 */
export type MatchMode = "unmatched" | "manual" | "auto";

/**
 * How the leg's ride stands in today's timetable.
 */
export type MatchState = "matched" | "retimed" | "notInTimetable" | "noService" | "noTimetable";

export type MaterializeTemplateRequest = { 
/**
 * Required, no server-side default -- matches
 * `journeys::CreateJourneyLegRequest`'s own convention that every
 * leg-creation wire type takes an explicit `serviceDate`, never an
 * implicit "today". The frontend's "Run now" button (Task 9) defaults
 * its own date field to today client-side and lets the user change
 * it before submitting, the same "user is present and picks a date"
 * posture the design doc's §1 describes for the whole "reusable"
 * trigger mechanism.
 */
serviceDate: string, };

export type MaterializeTemplateResponse = { journeyId: number, journeyPublicId: string, legIds: Array<number>, legPublicIds: Array<string>, };

/**
 * A timetable a `pending` answer waits for.
 */
export type MissingTimetable = { 
/**
 * The Tube, DLR or tram network, as a leg's `transitNetwork`; `null`
 * for trains.
 */
network: string | null, 
/**
 * `not_out_yet` (an earlier date may do), `ended` (its last day has
 * gone, so no date will) or `absent` (there is none, or it has nothing
 * on that day).
 */
reason: MissingTimetableReason, };

/**
 * Why there is no timetable for a day.
 */
export type MissingTimetableReason = "not_out_yet" | "ended" | "absent";

/**
 * `POST /Journeys/{id}/move`'s body.
 */
export type MoveJourneyRequest = { 
/**
 * The journey's new legs, each as `POST /Journeys/itinerary` takes
 * them (a `GET .../repeat?basis=current` option's legs).
 */
legs: Array<ItineraryLegRequest>, };

/**
 * A station returned by [`nearest_stations`]: the same `code`/`name` shape
 * as [`Suggestion`] plus the great-circle distance from the caller's point,
 * in kilometres (this app has no other established distance unit anywhere
 * in its schema or docs -- see `docs/superpowers/specs/2026-08-31-other-uk-
 * transit-networks-research.md` and `2026-09-05-ireland-vs-northern-
 * ireland-friction-research.md`, both of which quote UK/Ireland network
 * distances in km -- so km is the default for a UK-facing app rather than
 * miles).
 */
export type NearbyStation = { code: string, name: string, distanceKm: number, };

/**
 * Two of `CreateJourneyLegRequest`'s three shapes (no `Pin` -- spec §3's
 * "add a leg" only offers a direct known-train pick or an open
 * time-window search), for `POST /Journeys/{journeyId}/legs` (Phase 2).
 * Field names and the `mode` tag are IDENTICAL to the matching
 * `CreateJourneyLegRequest` variants on purpose -- same wire shape, same
 * serde gotcha applies: `rename_all_fields = "camelCase"` is REQUIRED in
 * addition to the container-level `rename_all`, or every field below
 * fails to deserialize off camelCase JSON (see `CreateJourneyLegRequest`'s
 * own doc comment for the full explanation; this plan's `wire_format_tests`
 * step below reproduces that same regression test against this enum).
 */
export type NewJourneyLegRequest = { "mode": "knownTrain", trainUid: string, serviceDate: string, originCrs?: string | null, destinationCrs?: string | null, 
/**
 * The timetabled times of the calls picked, as the train's row
 * showed them, for a train that calls twice at a station (additive,
 * 2026-12-24; `data::booked_call`). Either alone will do; both need
 * `originCrs` and `destinationCrs`.
 */
bookedDeparture?: string | null, bookedArrival?: string | null, } | { "mode": "window", originCrs: string, destinationCrs: string, serviceDate: string, departWindow?: TimeWindow, arriveWindow?: TimeWindow, filters?: LegSearchFilters | null, } | { "mode": "untracked" } & UntrackedLegRequest;

/**
 * One date a template passes over before its next date.
 */
export type NextSkip = { date: string, 
/**
 * `"paused"`, `"away"`, `"skipped"` or `"bank_holiday"`, the first
 * that applies in that order.
 */
reason: NextSkipReason, };

/**
 * Why a regular journey passes over a date (`nextSkips`,
 * `upcomingDates`; `ds_store::recurrence::SkipReason`). When more than
 * one applies: `paused`, then `away`, then `skipped`, then
 * `bank_holiday`. More may follow: show one you don't know as skipped.
 */
export type NextSkipReason = "paused" | "away" | "skipped" | "bank_holiday";

/**
 * Which constraint made a trip-plan segment infeasible:
 * `trip_planning_itinerary::NoResultReason::constraint`.
 */
export type NoResultConstraint = "maxChanges" | "avoid" | "avoidStop" | "avoidChange" | "avoidCombined" | "via" | "departAfter" | "arriveBy" | "noRoute" | "previousSegment" | "nextSegment" | "operator" | "avoidOperator";

/**
 * Why a segment has no itineraries -- served as the segment's
 * `noResultReason` (absent when it has some). Adapted from `train-mcp`'s
 * `ConstraintFailure` (`src/timetable/plan/constraints.ts`): "no journey
 * found" is nearly useless once several constraints are in play, so this
 * names the one that made the query infeasible.
 *
 * `constraint` is one of:
 *
 * - `maxChanges` (`results=options`): itineraries exist, but every one
 *   needs more changes than the cap;
 * - `avoid`, `avoidStop`, `avoidChange`: an itinerary exists without that
 *   list (`values`), none with it;
 * - `avoidCombined`: one exists without the avoid lists, but dropping any
 *   single list is not enough (`values` is every avoided code);
 * - `via` (2026-10-06): one exists without the pass-through vias; `values`
 *   is the single via whose removal alone is enough, or every via when no
 *   single one is (every segment carries it);
 * - `departAfter` / `arriveBy`: nothing leaves late enough / arrives early
 *   enough (`values` is the time, `HH:MM`), though something runs that day;
 * - `noRoute`: nothing reaches the destination that service day at all
 *   (under the avoid lists, if any);
 * - `previousSegment` / `nextSegment`: a waypoint segment that was not
 *   searched, because the one it chains from found nothing;
 * - `operator` / `avoidOperator` (2026-10-31, `?operator=` /
 *   `?avoidOperator=`): an itinerary exists without the operator filter,
 *   none with it (`values` is the filter's codes; `linkOperators` names
 *   the operators whose links or connecting rides, rather than trains,
 *   the route needs). `operator` also when none of the chosen operators
 *   runs that day. A filter that only fails together with the avoid lists
 *   is `avoidCombined`, its `values` then holding the operator codes too.
 */
export type NoResultReason = { constraint: NoResultConstraint, values: Array<string>, message: string, 
/**
 * `operator` / `avoidOperator` only (2026-10-31): the operators whose
 * links or connecting rides, not trains, made the difference (`["LT"]`:
 * crossing London needs the Tube). Absent otherwise.
 */
linkOperators?: Array<string>, };

/**
 * A day on which the published timetable has no trains for a line.
 */
export type NoTrains = { 
/**
 * The day, `YYYY-MM-DD` in London.
 */
date: string, 
/**
 * The next day with trains. Absent when it isn't known.
 */
nextDate?: string, 
/**
 * Buses run along at least part of the line that day.
 */
buses: boolean, };

/**
 * `GET`/`PUT /public/preferences/notifications`: the user's push
 * settings beyond the browser's own permission (mid-journey changes spec
 * 2026-10-22 §6.5; DS-153). A switch per kind of push, each on unless
 * turned off: `journeySuggestions` (suggested trains when a journey
 * breaks), `lineStatus`, `trainDelay`, `trainCancel`, `predictedStart`,
 * `stationSkip` and `templateAttention`; `delayThresholdMinutes` (5, 10,
 * 15 or 30; `null` for the default, 15); `quietHours` (`{start, end,
 * timezone}`, `HH:MM` local times and an IANA zone, or `null` for none);
 * `snoozedUntil` (pushes held until then as in quiet hours, at most a
 * week ahead; `null` when not snoozed). Regular journeys (additive,
 * 2026-11-06): `leaveBy` (the leave-by push, on), `leaveByQuietHours`
 * (it still comes in quiet hours, on), `leaveByLeadMinutes` (0 to 5
 * minutes early, 0) and `morningSummary` (off).
 */
export type NotificationPreferences = { journeySuggestions: boolean, lineStatus: boolean, trainDelay: boolean, trainCancel: boolean, predictedStart: boolean, stationSkip: boolean, templateAttention: boolean, leaveBy: boolean, leaveByQuietHours: boolean, leaveByLeadMinutes: 0 | 1 | 2 | 3 | 4 | 5, morningSummary: boolean, delayThresholdMinutes: 5 | 10 | 15 | 30 | null, quietHours: QuietHours | null, snoozedUntil: string | null, };

/**
 * A `PUT` body: only the fields present change, so a client that knows
 * only `journeySuggestions` keeps working. `null` clears the threshold
 * (back to the default) or the quiet hours. Unknown fields are refused.
 */
export type NotificationPreferencesUpdate = { journeySuggestions?: boolean, lineStatus?: boolean, trainDelay?: boolean, trainCancel?: boolean, predictedStart?: boolean, stationSkip?: boolean, templateAttention?: boolean, leaveBy?: boolean, leaveByQuietHours?: boolean, leaveByLeadMinutes?: 0 | 1 | 2 | 3 | 4 | 5, morningSummary?: boolean, delayThresholdMinutes?: 5 | 10 | 15 | 30 | null, quietHours?: QuietHours | null, snoozedUntil?: string | null, };

/**
 * The open break as `GET /Journeys/{id}` serves it.
 */
export type OpenBreakSummary = { id: number, publicId: string, cause: BreakCause, fault: BreakFault, severity: number, triggerLegId: number | null, triggerLegPublicId: string | null, detectedAt: string, suggestionsReady: boolean, stale: boolean, 
/**
 * The sheet's headline facts, when suggestions are stored: where, to
 * where, and the best option's arrival.
 */
stationName: string | null, destinationName: string | null, suggestionCount: number, firstArrival: string | null, };

/**
 * The request shape (`POST /Journeys/itinerary`'s `operatorFilter`, and
 * the `PUT` body's): a mode and the entries as `/Trips/plan` takes them.
 */
export type OperatorFilterRequest = { mode: OperatorMode, entries: Array<string>, };

/**
 * `GET /Trips/operator-groups`'s body.
 */
export type OperatorGroupsCatalogue = { groups: Array<PlannerOperatorGroup>, dsOperators: Array<PlannerOperator<string>>, names: { [key in string]: string }, };

/**
 * `journeys.operator_filter_mode` (its CHECK constraint).
 */
export type OperatorMode = "only" | "avoid" | "prefer";

/**
 * One operator's status rollup: `GET /public/operators` and
 * `GET /public/operators/{code}`. `sampleStats` is the stats (camelCase)
 * rendered by `render::sample_stats_json`, absent when there are none.
 */
export type OperatorSummary = { code: string, name: string, lineIds: Array<string>, worstSeverity: number, reason: string, worstLineId: string | null, worstLineName: string | null, computedAt: string | null, sampleStats?: SampleStats, };

/**
 * One label of a `results=options` journey (DS-196), served as
 * `{"kind": "fastest"}`, `{"kind": "leavesLatest"}`,
 * `{"kind": "fewestChanges"}` or `{"kind": "alternative", "viaCrs": "MYB"}`
 * (`viaCrs` may be `null`).
 */
export type OptionLabel = { "kind": "fastest" } | { "kind": "leavesLatest" } | { "kind": "fewestChanges" } | { "kind": "alternative", 
/**
 * The station that tells it apart from the fastest option.
 */
viaCrs: string | null, } | { "kind": "operatorOnly", 
/**
 * The preferred operators' codes.
 */
operators: Array<string>, } | { "kind": "otherOperator", 
/**
 * The code of that operator.
 */
operators: Array<string>, } | { "kind": "moreTimeToChange" } | { "kind": "laterTrain" } | { "kind": "earlierTrain" };

/**
 * Whether the train got the passenger to the ticket's destination, from
 * TRUST and Darwin (`data::delay_repay_outcome`).
 */
export type Outcome = "arrived" | "departedOnly" | "notReached";

/**
 * A scope the page can offer.
 */
export type PersonalScopeView = { 
/**
 * `journeys:read`, `lines:read`, `trains:read` or `preferences:read`.
 */
name: string, };

/**
 * A token as the Connected apps page and the account export show it.
 * Never carries the hash.
 */
export type PersonalTokenRow = { id: number, publicId: string, name: string, 
/**
 * The token's last 4 characters, shown as `dsp_...hint`.
 */
hint: string, scopes: Array<string>, createdAt: string, expiresAt: string, lastUsedAt: string | null, };

/**
 * `GET /public/account/personal-tokens`.
 */
export type PersonalTokensResponse = { 
/**
 * The API hostname's base URL, for the page to show (empty when the
 * operator has not set one).
 */
apiBaseUrl: string, scopes: Array<PersonalScopeView>, 
/**
 * The lifetimes a token may have, in days.
 */
lifetimes: Array<number>, defaultLifetimeDays: number, maxActive: number, tokens: Array<PersonalTokenRow>, };

/**
 * One of the badged picks (§17.6), in display order.
 */
export type Pick = "recommended" | "fastest" | "fewestChanges" | "sameOperator" | "noTube" | "rejoin";

/**
 * `PUT /preferences/pinned-lines/{lineId}/alerts` `{notify}`: whether a
 * pinned line's status changes are pushed (DS-153). Pinning and alerting
 * are separate: a line can stay on the home page without pushes. 204;
 * 404 when the caller has not pinned that line. Unknown fields are
 * refused.
 */
export type PinnedLineAlerts = { notify: boolean, };

/**
 * The `/Trips/plan` options a regular journey was planned with, as that
 * route's query parameters take them, so a later plan for the same target
 * can repeat them. Unknown keys are dropped.
 */
export type PlanOptions = { waypoints?: string | null, via?: string | null, avoid?: string | null, avoidStop?: string | null, avoidChange?: string | null, maxChanges?: number | null, transit?: string | null, operator?: string | null, avoidOperator?: string | null, preferOperator?: string | null, };

export type PlannedItinerary = { legs: Array<PlannedLeg>, 
/**
 * Changes between National Rail trains (rides less one): what
 * `maxChanges`, `exceedsRecommendedChanges` and the options' change
 * trade-off count.
 */
changeCount: number, 
/**
 * Changes made within `TfL` access legs (additive, 2026-10-30): one
 * per access leg with `access.changeAt` (Uxbridge to Heathrow changes
 * at Acton Town). Not part of `change_count`; a client wanting every
 * change adds the two. Set by [`count_access_changes`] once the legs
 * are final.
 */
accessChangeCount: number, totalDurationMinutes: number, 
/**
 * `results=fastest` only -- see this plan's Judgment Call 3.
 */
exceedsRecommendedChanges?: boolean, 
/**
 * Live overlay only (absent otherwise): no cancelled leg and no change
 * that live times make impossible.
 */
liveFeasible?: boolean, 
/**
 * The first leg is the same train the previous segment's itinerary rode
 * into the waypoint: the traveller stays aboard and makes no change
 * there (additive, 2026-09-29; always `false` for the first segment).
 */
continuesPreviousTrain: boolean, 
/**
 * Only on a request planned with transit networks (`transit=true` or a
 * tram stop end; additive, 2026-10-24, DS-164): whether any leg is
 * `kind: "transit"`, so its times are scheduled, not live. Absent
 * otherwise.
 */
scheduledOnly?: boolean, 
/**
 * `results=options` only (additive, 2026-10-30, DS-196): what this
 * option is -- see [`OptionLabel`]. The same on every segment's part
 * of one journey. Absent in `fastest` mode.
 */
labels?: Array<OptionLabel>, };

/**
 * [`PlannedLeg`]'s wire shape for its generated TypeScript (`api_types`):
 * the derived `train` and `transfer` legs, or a `transit` leg, which its
 * `Serialize` writes in a train leg's place.
 */
export type PlannedLeg = PlannedRailOrTransferLeg | TransitLeg;

export type PlannedRailOrTransferLeg = { "kind": "train", trainUid: string, serviceDate: string, originCrs: string | null, destinationCrs: string | null, 
/**
 * Local civil clock time, matching this app's established
 * "CIF times are Europe/London local, rendered as HH:MM, never
 * converted to UTC on this wire shape" convention (e.g.
 * `schedule_query::ScheduleDeparture::scheduled`).
 *
 * The PUBLIC departure at the boarding call (arrival at the
 * alighting call), falling back to the working time where the call
 * has none in that direction -- the times the search planned on.
 * The working times until `trip_leg_details::attach_leg_details`
 * fills the public ones in. Working (WTT) on the wire until
 * 2026-10-20 (design doc §9 decision 1); see `working_*`.
 */
scheduledDeparture: string, scheduledArrival: string, 
/**
 * How many calendar days past `service_date` `scheduled_departure`
 * actually falls on (additive, 2026-09-28): a later waypoint
 * segment now searches from the previous segment's arrival, so an
 * onward train can board after midnight on a service that started
 * the evening before -- this says so rather than leaving a bare
 * `00:30` that reads as the morning of `service_date`.
 */
departureDayOffset: number, 
/**
 * How many calendar days past `service_date` `scheduled_arrival`
 * actually falls on -- same field, same meaning, as
 * `schedule_query::records::CallingPoint::day_offset`.
 */
arrivalDayOffset: number, 
/**
 * The working-timetable (WTT) departure at the boarding call and
 * arrival at the alighting call, truncated to the minute, and their
 * days past `service_date` (additive, 2026-10-20: what
 * `scheduled_*` served until then). What
 * `trip_leg_details::attach_leg_details` finds the calls by.
 */
workingDeparture: string, workingArrival: string, workingDepartureDayOffset: number, workingArrivalDayOffset: number, 
/**
 * CIF booked (timetabled) platform at the boarding calling point,
 * and at the alighting one -- `schedule_calling_points_full.platform`.
 * Never live/Darwin. `None` until `trip_leg_details::attach_leg_details`
 * fills them in; stays `None` when the CIF field is blank.
 */
bookedDeparturePlatform: string | null, bookedArrivalPlatform: string | null, 
/**
 * The public (GBTT) departure at the boarding call and arrival at
 * the alighting call -- what the passenger timetable and station
 * screens show, and what the planner searched on (falling back to
 * the working time for a call with none). `scheduled_departure`/
 * `scheduled_arrival` are the same times with that fallback filled
 * in. `None` until
 * `trip_leg_details::attach_leg_details` fills them in, and when the
 * CIF has no public time there (or the schedule predates the
 * column). Local clock time, like `scheduled_*`.
 */
publicDeparture: string | null, publicArrival: string | null, 
/**
 * Days past `service_date` of `public_departure`/`public_arrival`.
 * Usually the WTT time's own offset; differs when rounding crosses
 * midnight (a 23:59H WTT arrival is a 00:00 public one).
 */
publicDepartureDayOffset: number | null, publicArrivalDayOffset: number | null, 
/**
 * The schedule's `BX` ATOC operator code (e.g. `"SW"`), via
 * `schedule_services.operator_atoc` (buses and ferries too, since
 * 2026-10-31). Filled in by
 * `trip_leg_details::attach_leg_details`; `None` when unknown.
 */
operator: string | null, 
/**
 * The schedule's CIF `BS` Train Identity -- the 4-character
 * signalling headcode (e.g. `"1S00"`), via
 * `schedule_destination_departures.headcode`. Filled in by
 * `trip_leg_details::attach_leg_details`; `None` when unknown or
 * when the stored rows disagree. NOT the TRUST 10-char train id.
 */
headcode: string | null, 
/**
 * The live overlay's view of this leg (`data::trip_plan_live`):
 * absent unless the overlay was applied (so `live=false` is the
 * pre-overlay shape exactly), then `null` (nothing known, or
 * outside the live window) or a [`crate::data::trip_plan_live::LegLive`].
 */
live?: LegLive | null | null, serviceMode: ServiceMode, liveTracking: boolean, } | { "kind": "transfer", mode: string, originCrs: string | null, destinationCrs: string | null, minutes: number, 
/**
 * The line ridden (`Victoria`), where it is known (additive,
 * 2026-10-21): the curated link's own line
 * (`crates/common/reference-data/supplementary-fixed-links.csv`), else the one
 * line `originStop` and `destinationStop` share. Absent otherwise.
 * Filled in by `tfl_stops::attach_transfer_lines`. Two transfers
 * that are one ride on one line, carrying on the same way through
 * the stop between them (Euston to Victoria, Victoria to Vauxhall),
 * are served as one leg (2026-10-22, `tfl_stops::merge_transfer_rides`).
 */
line?: string, 
/**
 * For a `TUBE` or `METRO` transfer, the `TfL` stop at each end
 * (`{id, name, modes, lines}`; additive, 2026-10-20, docs/superpowers/
 * specs/2026-10-20-tfl-stop-lookup-design.md §5), so a client saving
 * the transfer as an untracked leg can send its `originStopId` and
 * place name. Absent when unknown. Filled in by
 * `tfl_stops::attach_transfer_stops`.
 */
originStop?: TflStopSummary, destinationStop?: TflStopSummary, 
/**
 * Present only on an access or egress leg between a `TfL` stop end
 * and a National Rail station (additive, 2026-10-23, DS-135): which
 * end, how the station was found and how far the leg goes. Its
 * `minutes` are an estimate. Filled in by
 * `tfl_access::AccessEnds::finish_legs`.
 */
access?: AccessLeg, 
/**
 * Present only on a walk between a National Rail station and a
 * transit network's tram stop (additive, 2026-10-24, DS-164): the
 * stop, and the walk's own estimated minutes (`minutes` also
 * holds the tram-side change time). The tram end's `*Crs` is then
 * `null`. Filled in by `transit_planning` dressing.
 */
transitWalk?: TransitWalk, 
/**
 * Present only on a Tube hop between two National Rail stations
 * naming both its Tube stations (additive, 2026-11-02): the walks
 * between each station and its Tube station that `minutes`
 * include (`originMinutes`, `destinationMinutes`), so the ride is
 * the rest. Filled in by `tube_link_walks::attach_station_walks`.
 */
stationWalks?: StationWalks, 
/**
 * Who runs the link (additive, 2026-10-31): `LT` for a Tube link
 * or ride, `ds:DLR` and so on (planner operator filtering spec
 * §6.5). Absent for a walk or when no operator is known.
 */
operator?: string, 
/**
 * `true` for an estimated walk standing in for the Tube, which only
 * a plan whose operator filter rules the Tube out uses (additive,
 * 2026-10-31, spec §5.1). Absent otherwise.
 */
estimatedWalk?: boolean, };

/**
 * An operator by code and name.
 */
export type PlannerOperator<N> = { code: string, name: N, };

/**
 * `GET /Trips/operators`'s body.
 */
export type PlannerOperatorCatalogue = { groups: Array<PlannerOperatorGroup>, dsOperators: Array<PlannerOperator<string>>, 
/**
 * The timetable's operators, `name` `null` when none is known.
 */
operators: Array<PlannerOperator<string | null>>, };

/**
 * One named operator group: its members as API codes.
 */
export type PlannerOperatorGroup = { code: string, name: string, members: Array<string>, };

/**
 * `JourneyStop.platformBasis` (DS-127): what the stop's `displayPlatform`
 * rests on. Serialized lowercase; `null` when there is no platform at
 * all. Clients must treat an unknown value as `board`.
 */
export type PlatformBasis = "booked" | "board" | "confirmed";

/**
 * `JourneyStop.platformStatus`: what the stop's `platform` means for a
 * passenger. Serialized lowercase (`"active"`, `"cancelled"`); `null` when
 * there is no platform.
 *
 * A string enum rather than a `platformCancelled` boolean so that further
 * states (e.g. "provisional" before Darwin confirms an allocation) can be
 * added without another field; clients should render an unknown value as
 * `active`. "Changed" is deliberately not a state: `platformChanged` is
 * orthogonal (a cancelled call can also have changed platform) and is
 * already served.
 */
export type PlatformStatus = "active" | "cancelled";

/**
 * A train's `predictedStart` (spec section 7). Additive and nullable on
 * the wire: absent knowledge is `null`, never a guess of "on time".
 */
export type PredictedStart = { 
/**
 * Minutes late T is expected to start; `None` at low confidence.
 */
lateMinutes: number | null, confidence: Confidence, 
/**
 * Always [`BASIS`].
 */
basis: string, computedAt: string, previousWorking: PreviousWorking, };

/**
 * `GET /Trips/plan`'s `preferOperatorResult`:
 * `trip_planning_itinerary::PREFER_OUTCOMES`.
 */
export type PreferOperatorResult = "none" | "tooSlow" | "noRoom" | "labelled" | "added";

export type Preferences = { pinnedLines: Array<string>, pinnedStations: Array<string>, pinnedOperators: Array<string>, 
/**
 * Of `pinned_lines`, the ones whose status pushes are off
 * (`PUT /preferences/pinned-lines/{lineId}/alerts`, DS-153). Additive.
 */
silentPinnedLines: Array<string>, 
/**
 * Whose bank holidays the caller's regular journeys skip
 * (`PUT /preferences/bank-holiday-division`; regular journeys phase
 * 5). `null` until chosen, when England and Wales's are used. Additive.
 */
bankHolidayDivision: BankHolidayDivision | null, 
/**
 * The extra minutes the caller allows to change trains
 * (`PUT /preferences/change-time`, DS-757): 0 when none. Additive.
 * Present for the signed-in user's own session only; absent for a
 * delegated client or a personal token, which never learn it.
 */
changeExtraMinutes?: number, };

/**
 * `POST /JourneyTemplates/preview-dates`'s body: a recurrence not saved
 * yet, as the create and edit forms hold it.
 */
export type PreviewDatesRequest = { 
/**
 * Mon = 1 to Sun = 64, as `daysOfWeek` everywhere. May be absent for
 * `recurrenceKind: "dates"` (additive).
 */
daysOfWeek?: number | null, startsOn?: string | null, endsOn?: string | null, 
/**
 * Default true, as for a new regular journey.
 */
skipBankHolidays?: boolean | null, 
/**
 * How many dates (1 to [`MAX_PREVIEW_DATES`]); default
 * `regular_journeys::UPCOMING_DATES`.
 */
count?: number | null, 
/**
 * `"weekly"` (the weekdays, the default) or `"dates"` (only
 * `extraDates`).
 */
recurrenceKind?: RecurrenceKind | null, 
/**
 * Every this many weeks, 1 to 4 (default 1). Above 1 needs
 * `anchorWeek`.
 */
intervalWeeks?: number | null, 
/**
 * A day of a week that runs ("Starting this week" sends this week's
 * Monday). Stored as that week's Monday.
 */
anchorWeek?: string | null, 
/**
 * Dates it also runs on (for `"dates"`, its only dates), from today
 * to 400 days ahead, at most 100. Replaces the stored list.
 */
extraDates?: Array<string> | null, };

/**
 * `POST /JourneyTemplates/preview-dates`'s response.
 */
export type PreviewDatesResponse = { 
/**
 * The first due date from London's today, or `null`.
 */
nextDate: string | null, 
/**
 * The next scheduled dates from today, due or skipped, as
 * `upcomingDates` on a saved regular journey.
 */
upcomingDates: Array<UpcomingDate>, };

/**
 * `predictedStart.previousWorking`: the incoming train the prediction
 * rests on.
 */
export type PreviousWorking = { trainUid: string, serviceDate: string, 
/**
 * [`LINK_INFERRED`] (the platform sequence) or [`LINK_ASSOCIATION`]
 * (Darwin's live next-working link).
 */
link: PreviousWorkingLink, 
/**
 * P's `train_current_state.status` (`en_route`, `completed`,
 * `awaiting_activation`), `None` without a state row.
 */
status: JourneyStatus | null, 
/**
 * P's current TRUST delay, against the working timetable.
 */
delayMinutes: number | null, 
/**
 * When P's state was last reported.
 */
observedAt: string | null, bookedTurnaroundMinutes: number, };

/**
 * How a predicted start found its previous working:
 * `trains::predicted_start::LINK_INFERRED` and `LINK_ASSOCIATION`.
 */
export type PreviousWorkingLink = "inferred" | "association";

/**
 * `GET /Train/by-uid/{uid}/{date}`'s body: the [`PublicTrainState`]
 * fields, plus `provisional`/`provisionalFrom` for the service date
 * (2026-10-08, see `routes::provisional`). Flattened, so the existing
 * fields keep their names and place.
 *
 * [`PublicTrainState`]: crate::data::trains::PublicTrainState
 */
export type PublicTrainResponse = { 
/**
 * Where `journeyStops` came from: `cif` (the timetable), `darwin` (the
 * Darwin Push Port's schedule, for a train the timetable lacks, such
 * as a late-added special or charter) or `trust` (only the stops the
 * train has reported so far; none ahead are known). `null` when there
 * are no stops. `darwin` and `trust` are off unless the api's
 * `DARWIN_STOPS_FALLBACK_ENABLED`/`TRUST_STOPS_FALLBACK_ENABLED` are
 * set (`data::live_stops`).
 */
scheduleSource: ScheduleSource | null, 
/**
 * Where the detail comes from (additive, 2026-11-22), as on a journey
 * leg: `live` when the shared `trains` row is held (its stops come from
 * the row even once the timetable rows are gone); `snapshot` when it is
 * gone and the body is a journey leg's own copy made for a caller who
 * may read that leg (booked stops, platform, ends and the recorded
 * outcome; no live data, reasons or operator); `null` for a timetable
 * that no train has reported on yet.
 */
trainDetail: TrainDetail | null, 
/**
 * When the leg's copy was last written; set only with `snapshot`.
 */
snapshotAt: string | null, 
/**
 * The SHARED `trains` row's own surrogate key, serialized as
 * `trainsId`. Deliberately NOT named `id`, which is what this struct
 * used to call it: every `/Train/{trackingId}` route in this app
 * interprets its path id as a `train_subscriptions.id`, a completely
 * different `BIGSERIAL` space that also starts at 1 -- and the
 * frontend page for this route was feeding this field straight into
 * `RenameTrainButton`/`DeleteTrainButton`/`TicketPanel` as a
 * `trackingId`, so a logged-in visitor could rename or delete an
 * unrelated subscription of their OWN that happened to share the
 * number. Ownership scoping made cross-user damage impossible, but not
 * same-user damage. The name is the fix on this side; the frontend no
 * longer renders those controls on this page at all (see
 * `frontend/app/train/[uid]/[date]/page.tsx`).
 */
trainsId: number, trainUid: string, serviceDate: string, originCrs: string | null, originName: string | null, destinationCrs: string | null, destinationName: string | null, scheduledDeparture: string | null, callingPoints: JsonValue | null, 
/**
 * TRUST's 10-character movement-feed train id (`trains.train_id`, e.g.
 * `"721S00MF25"`) -- set on TRUST activation. NOT the headcode, even
 * though it embeds one; see `headcode` below for that.
 */
trainId: string | null, 
/**
 * The CIF `BS` Train Identity -- the 4-character signalling headcode
 * (e.g. `"1S00"`) -- read from the published schedule
 * (`schedule_destination_departures.headcode`), not from TRUST. `None`
 * when no row carries one or the rows disagree. The one exception is a
 * live-only train (a `trains` row with no schedule row at all, such as a
 * late STP or VSTP working absent from the full timetable): its headcode
 * is the one embedded in `train_id`, the
 * only identity it has. A CIF headcode is never overridden, and
 * schedule rows that disagree stay `None`.
 */
headcode: string | null, status: JourneyStatus | null, lastReportedLocation: string | null, lastEventType: string | null, 
/**
 * The delay at the passenger's own stop, against the PUBLIC timetable
 * (`data::stop_delay`, design doc §9 decision 2): a public train page has no stop of the passenger's own, so this is the delay at the latest call the train reported at, else (nothing reported at a call yet) TRUST's running delay with `delay_basis: working`. `None` until
 * known.
 */
delayMinutes: number | null, 
/**
 * What `delay_minutes` was measured against (`public`, `publicSchedule`
 * or `working`, see `common::public_delay::DelayBasis`); `None` exactly
 * when `delay_minutes` is.
 */
delayBasis: DelayBasis | null, 
/**
 * `true` while `delay_minutes` is a forecast (the train has not reported
 * at that stop yet).
 */
delayProvisional: boolean, nextCallingPoint: string | null, etaNext: string | null, etaSource: EtaSource | null, 
/**
 * See `train_tracking::TrackedTrainState::journey_stops`'s doc
 * comment -- same contract, populated the same "read row, then
 * overlay" way by `routes::train::get_by_uid_and_date`. This struct
 * already carries `trains_id` on the wire (unlike `TrackedTrainState`,
 * where it's an internal-only addition), so no extra field is needed
 * to know which `trains_id` to key the overlay query on. `#[sqlx(skip)]`,
 * not `#[sqlx(default)]` -- see
 * `train_tracking::TrackedTrainState::journey_stops`'s doc comment for
 * why: `JourneyStop` doesn't implement `sqlx::Type`/`Decode`, and
 * `#[sqlx(default)]`'s generated code still needs that bound even
 * though this column is never selected.
 */
journeyStops: Array<JourneyStop> | null, 
/**
 * See `train_tracking::TrackedTrainState::may_have_arrived`'s own doc
 * comment -- same contract, populated the same "read row, then
 * overlay" way by `routes::train::attach_journey_stops_public`.
 */
mayHaveArrived: boolean, 
/**
 * A predicted late start from the incoming train (DS-127,
 * `ds_store::trains::predicted_start`), served as `predictedStart`:
 * `null` unless the train has no TRUST report yet, is within 3 hours
 * of departure, has a previous working whose delay the booked
 * turnaround cannot absorb, and the origin's board shows no time of
 * its own. Filled by `routes::train::attach_journey_stops(_public)`.
 */
predictedStart: PredictedStart | null, 
/**
 * The operating company's ATOC code (for example `"SW"`), from the CIF
 * schedule. Serialized as `operatorCode`. Filled after the read by
 * `data::train_operator`, hence `#[sqlx(skip)]`. `None` when no single
 * code is known; see that module's doc for when that happens.
 */
operatorCode: string | null, 
/**
 * The `tocs` display name for `operator_code` (for example
 * `"South Western Railway"`). Serialized as `operatorName`. `None` when
 * `operator_code` is `None` or the code has no `tocs` row.
 */
operatorName: string | null, 
/**
 * Whether the train is cancelled: `status == "cancelled"`. Filled
 * after the read by `data::train_reasons`, like every field below.
 */
cancelled: boolean, 
/**
 * The TRUST cancellation reason code (e.g. `"TG"`), only while
 * `cancelled` is true.
 */
cancelReasonCode: string | null, 
/**
 * `cancel_reason_code`'s delay attribution glossary text (e.g.
 * `"Driver"`). `None` for a code the glossary lacks or a system code
 * (`PD`, `ZW`). There is no delay-reason equivalent: TRUST carries none.
 */
cancelReason: string | null, 
/**
 * The TRUST change-of-origin reason code, when the train's origin was
 * changed.
 */
changeOfOriginReasonCode: string | null, 
/**
 * Its glossary text, under the same rules as `cancel_reason`.
 */
changeOfOriginReason: string | null, 
/**
 * What part of the run is cancelled and why (DS-181): full or partial,
 * the cancelled sections, terminated short or started short, and the
 * best reason with its source. `null` when nothing is cancelled,
 * including after a reinstatement. Filled with the fields above; see
 * `data::cancellation`. The older `cancelled`/`cancelReason*` fields
 * stay for compatibility.
 */
cancellation: Cancellation | null, serviceMode: ServiceMode, liveTracking: boolean, provisional: boolean, provisionalFrom: string, trackingPhase: TrackingPhase | null, firstReportExpectedAt: string | null, };

/**
 * One of a user's devices with push on, for the Notifications page.
 */
export type PushDevice = { id: number, publicId: string, 
/**
 * "Chrome on Android"; `None` when it could not be worked out.
 */
label: string | null, createdAt: string, 
/**
 * The later of the last push delivered to it and the last time it
 * subscribed.
 */
lastUsedAt: string, 
/**
 * The SHA-256 of the push endpoint, hex: the page hashes its own
 * endpoint to mark "this device" without the endpoint being sent back.
 */
endpointSha256: string, };

/**
 * `PUT /JourneyTemplates/{id}`'s body -- full-resource replace (Judgment
 * Calls 1 and 4). Same `TemplateLegRequest` shape as the `Manual` create
 * variant; no `mode` tag needed since there's only one shape for an edit.
 *
 * `defaultMatchMode: "auto"` is refused (400) while any leg has no time at
 * all (`journey_templates::validate_auto_mode_legs`).
 *
 * The six recurrence fields (`days_of_week` through `auto_commit_rule`)
 * are deliberately REQUIRED here, unlike `custom_name`'s
 * `#[serde(default)]` -- this is a full-resource-replace endpoint (every
 * save resends the whole `legs` list too), so making these required means
 * a caller can never accidentally wipe out a template's recurrence config
 * by omitting them from a plain name/leg edit. The frontend always
 * populates every field from the currently-loaded template before
 * submitting.
 */
export type PutJourneyTemplateRequest = { customName?: string | null, legs: Array<TemplateLegRequest>, daysOfWeek: number | null, active: boolean, startsOn: string | null, endsOn: string | null, defaultMatchMode: TemplateMatchMode, autoCommitRule: AutoCommitRule | null, 
/**
 * Regular journeys (additive): each optional, and an absent one keeps
 * the stored value. `target` needs `originCrs` and `destinationCrs`
 * unless the template already has a target; `planOptions` and
 * `usualItinerary` need a target.
 */
originCrs?: string, destinationCrs?: string, target?: TemplateTarget, planOptions?: PlanOptions, usualItinerary?: UsualItinerary, 
/**
 * Minutes to get to the station (0 to 120); `null` clears it, absent
 * keeps it (additive, leave by).
 */
stationBufferMinutes?: number | null, 
/**
 * Whether it skips the bank holidays of the caller's division; absent
 * keeps it (additive, bank holidays).
 */
skipBankHolidays?: boolean, 
/**
 * A different time on some days (R3, additive): this template only,
 * not its pair. Absent keeps them; a list replaces them (empty clears
 * them). Needs a target, and is refused while
 * `REGULAR_JOURNEY_DAY_OVERRIDES_ENABLED` is off.
 */
dayOverrides?: Array<DayOverrideRequest>, 
/**
 * `"weekly"` (the weekdays, the default) or `"dates"` (only
 * `extraDates`).
 */
recurrenceKind?: RecurrenceKind | null, 
/**
 * Every this many weeks, 1 to 4 (default 1). Above 1 needs
 * `anchorWeek`.
 */
intervalWeeks?: number | null, 
/**
 * A day of a week that runs ("Starting this week" sends this week's
 * Monday). Stored as that week's Monday.
 */
anchorWeek?: string | null, 
/**
 * Dates it also runs on (for `"dates"`, its only dates), from today
 * to 400 days ahead, at most 100. Replaces the stored list.
 */
extraDates?: Array<string> | null, };

export type QuietHours = { start: string, end: string, timezone: string, };

/**
 * Where a cancellation's reason came from; see the module doc for the
 * precedence.
 */
export type ReasonSource = "darwin" | "ldbws" | "trust";

/**
 * One item of `GET /public/incidents/recently-cleared` (2026-10-12): an
 * incident National Rail has cleared but still lists.
 */
export type RecentlyClearedIncident = { incidentId: string, summary: string, description: string, operators: Array<string>, affectedLines: Array<IncidentLineRef>, clearedAt: string, lastListedAt: string, 
/**
 * The end time the last live text stated, if any.
 */
expectedUntil: string | null, 
/**
 * The last live text said "expected until the end of the day".
 */
expectedUntilEndOfDay: boolean, };

/**
 * `GET /public/incidents/recently-cleared`'s body.
 */
export type RecentlyClearedResponse = { results: Array<RecentlyClearedIncident>, };

/**
 * One recently deleted journey, as the list shows it.
 */
export type RecentlyDeletedJourney = { id: number, publicId: string, 
/**
 * `web` for the user's own delete, else the connected app's name.
 */
client: string, deletedAt: string, 
/**
 * When the sweep deletes the row for good.
 */
expiresAt: string, summary: DeletedJourneySummary, };

/**
 * `GET /Journeys/recently-deleted`'s body.
 */
export type RecentlyDeletedResponse = { 
/**
 * Days the caller's own deletes are kept
 * (`RECENTLY_DELETED_RETENTION_DAYS`).
 */
retentionDays: number, 
/**
 * Days a connected app's deletes are kept (30).
 */
connectedAppRetentionDays: number, items: Array<RecentlyDeletedJourney>, };

/**
 * A recorded train's cancellation. The stops it took away are the ones marked
 * `cancelled`.
 */
export type RecordedCancellation = { 
/**
 * Whether every stop was cancelled, or only some.
 */
full: boolean, reasonCode: string | null, 
/**
 * `null` when the reason isn't known in words.
 */
reasonText: string | null, at: string | null, };

/**
 * One stop of a recorded train. A place it only passes is left out. Every
 * field is `null` when it isn't known.
 */
export type RecordedStop = { crs: string | null, tiploc: string | null, name: string | null, 
/**
 * The public times; `workingArrival` and `workingDeparture` are the
 * railway's own, to the minute.
 */
publicArrival: string | null, publicDeparture: string | null, workingArrival: string | null, workingDeparture: string | null, actualArrival: string | null, actualArrivalSource: ActualSource | null, actualDeparture: string | null, actualDepartureSource: ActualSource | null, 
/**
 * Darwin's last forecast.
 */
forecastArrival: string | null, forecastDeparture: string | null, 
/**
 * Whole minutes against the public time (else the working one); negative
 * is early.
 */
arrivalDelayMinutes: number | null, departureDelayMinutes: number | null, 
/**
 * The timetable's platform, and the one Darwin last gave.
 */
bookedPlatform: string | null, platform: string | null, 
/**
 * The train ran past without stopping.
 */
skipped: boolean, cancelled: boolean, };

/**
 * `journey_templates.recurrence_kind` as the api accepts it (R2):
 * `weekly` (the weekdays) or `dates` (only the extra dates). `cycle` is
 * kept for shift rotas and not offered.
 */
export type RecurrenceKind = "weekly" | "dates";

/**
 * `GET /Journeys/{id}`'s `regularPlan` (owner only): the day's train for
 * a regular journey's occurrence.
 */
export type RegularPlan = { 
/**
 * `pending`, `suggested`, `committed` or `no_service`.
 */
status: RegularPlanStatus, 
/**
 * When it was planned: what `POST .../regular-plan/accept` echoes
 * back.
 */
plannedAt: string | null, 
/**
 * `null` while `pending` or `no_service`, and while `committed` when no
 * option goes with the legs the owner added or deleted.
 */
reason: RegularPlanReason | null, choice: RegularPlanOption | null, alternatives: Array<RegularPlanOption>, 
/**
 * The option the owner accepted (0: the choice), `null` until then.
 */
acceptedIndex: number | null, };

/**
 * `POST /Journeys/{id}/regular-plan/accept`'s body.
 */
export type RegularPlanAcceptRequest = { 
/**
 * 0: the choice; 1 to 4: the alternatives, in order (up to
 * `regular_plan::MAX_ALTERNATIVES`, four, since DS-398).
 */
index: number, 
/**
 * `regularPlan.plannedAt` as read: a 409 when the plan changed since.
 */
plannedAt: string, };

/**
 * One leg of a planned option: a train to track, or a Tube ride, bus or
 * walk saved as an untracked leg (as `POST /Journeys/itinerary` takes
 * it). Times are the timetable's (the booked plan).
 */
export type RegularPlanLeg = { "kind": "train", trainUid: string, serviceDate: string, originCrs: string | null, originName: string | null, destinationCrs: string | null, destinationName: string | null, departure: string, arrival: string, operator: string | null, operatorName: string | null, } | { "kind": "untracked", transitMode: TransitMode, originName: string | null, destinationName: string | null, lineName: string | null, originStopId: string | null, destinationStopId: string | null, plannedDeparture: string, plannedArrival: string, 
/**
 * The ride's timetable link, as `POST /Journeys/itinerary` takes it
 * (`transitLineId` without the network in front); left out when the
 * ride isn't from a transit network's timetable.
 */
transitNetwork?: string, transitLineId?: string, headsign?: string, };

/**
 * One way to make the day's journey.
 */
export type RegularPlanOption = { departure: string, arrival: string, changeCount: number, legs: Array<RegularPlanLeg>, };

/**
 * Why the choice was made.
 */
export type RegularPlanReason = "usual" | "same_operator" | "best";

/**
 * `journeys.regular_plan_status` (its CHECK constraint): where a regular
 * journey's day stands (`data::regular_plan`).
 */
export type RegularPlanStatus = "pending" | "suggested" | "committed" | "no_service";

/**
 * One finished journey's Delay Repay estimate.
 */
export type ReliabilityJourney = { journeyId: number, journeyPublicId: string, customName: string | null, 
/**
 * The last train leg's date.
 */
serviceDate: string, 
/**
 * Where the delay is measured: the booked plan's final station.
 */
destinationCrs: string | null, destinationName: string | null, 
/**
 * The baseline's booked (public) arrival there, when known.
 */
bookedArrival: string | null, 
/**
 * The arrival there on the current plan, when known. DERIVED, never a
 * time TRUST reported: the last leg's booked public arrival plus its
 * measured or forecast delay in whole minutes. `isMeasured` says which.
 */
actualArrival: string | null, 
/**
 * `true` only when `actualArrival` rests on a delay that was MEASURED
 * (the train reported at the destination, or the leg recorded its
 * outcome there). `false` when `actualArrival` is `null`, when the delay
 * is a forecast (`provisional`), when the train did not reach the
 * destination (`outcome` `notReached`) and when the current plan ends
 * somewhere else (`differentDestination`). Always present (additive,
 * DS-638).
 */
isMeasured: boolean, 
/**
 * Measured against the booked plan after the railway changed it.
 */
againstBookedPlan: boolean, 
/**
 * The current plan ends somewhere else: no percentage.
 */
differentDestination: boolean, 
/**
 * The delay against the PUBLIC arrival at `measured_at_crs` (design
 * doc §9 decision 3): measured once the train has arrived (or, at a
 * departure-only station, departed), projected before then
 * (`provisional`). `None` when `outcome` is `notReached`.
 */
delayMinutes: number | null, 
/**
 * `true` while `delay_minutes` (and `estimate`) are a projection.
 */
provisional: boolean, 
/**
 * See `common::public_delay::DelayBasis`; `None` exactly when
 * `delay_minutes` is.
 */
delayBasis: DelayBasis | null, 
/**
 * Where the delay was measured: the leg's destination, else the pin
 * destination, else the terminus (a journey's: its booked final
 * station). Set when `delay_minutes` is, and
 * when `outcome` is `notReached` (the destination not reached).
 */
measuredAtCrs: string | null, 
/**
 * `measured_at_crs`'s station name, when known.
 */
measuredAtName: string | null, 
/**
 * See [`Outcome`]; `None` while not known yet.
 */
outcome: Outcome | null, 
/**
 * `true` for an operator running its own compensation scheme: no
 * percentage, just the claim link.
 */
ownScheme: boolean, 
/**
 * The scheme's operator, when it is one in [`OPERATORS`] (else `None`:
 * the ticket's own `operator` text is the best name).
 */
schemeOperator: string | null, estimate: DelayRepayEstimate | null, 
/**
 * Always populated, independent of `estimate`: no caller is ever left
 * with nowhere real to go.
 */
claimUrl: string, 
/**
 * Always populated, independent of `estimate`.
 */
disclaimer: string, 
/**
 * [`RULES_CHECKED_ON`].
 */
rulesCheckedOn: string, };

/**
 * `GET /Journeys/reliability`'s body.
 */
export type ReliabilityResponse = { 
/**
 * Newest first.
 */
trains: Array<ReliabilityTrain>, 
/**
 * One per finished journey whose arrival is known, newest first.
 */
journeys: Array<ReliabilityJourney>, };

/**
 * One train the caller took, or was booked on until the railway let
 * them down.
 */
export type ReliabilityTrain = { journeyId: number, journeyPublicId: string, 
/**
 * The current plan's leg; `null` for a replaced booked train.
 */
legId: number | null, legPublicId: string | null, trainUid: string | null, serviceDate: string, originCrs: string | null, destinationCrs: string | null, destinationName: string | null, 
/**
 * The public delay at the leg's destination, in minutes; `null` when
 * not known, or for a cancellation.
 */
delayMinutes: number | null, cancelled: boolean, 
/**
 * `true` when `delayMinutes` is the train's running delay, a forecast
 * (a leg not recorded, or recorded without the evidence of arrival, or
 * the train not at its destination yet), not a measured one. Always
 * present (additive, DS-966).
 */
delayProvisional: boolean, 
/**
 * `true` when this is the leg's recorded outcome; `false` when it was
 * read from the train's live state (not recorded yet).
 */
recorded: boolean, 
/**
 * Set for a booked train the railway's fault replaced: the cause of
 * the change (`cancelled`, `part_cancelled`, `connection_missed` or
 * `skipped_stop`). It counts as a cancellation.
 */
replacedBecause: RevisionCause | null, };

export type RenameRequest = { 
/**
 * Absent, JSON `null`, or an empty/whitespace-only string all mean
 * "clear the custom name" -- see `train_tracking::validate_custom_name`.
 */
customName?: string | null, };

export type RenameResponse = { 
/**
 * The normalized value actually stored -- `None` if the name was
 * cleared, `Some(trimmed)` otherwise. Never echoes back an
 * un-normalized value the caller sent.
 */
customName: string | null, };

/**
 * `POST /Journeys/{id}/legs/{legId}/replace`'s body.
 */
export type ReplaceRequest = { cause: AlternativesCause, legs: Array<ItineraryLegRequest>, throughLegId?: number | string | null, };

/**
 * What a replacement answers (`POST .../replan/accept`, `.../replace`,
 * `.../revert`, `POST /Journeys/{id}/move`), and what an `Idempotency-Key`
 * replays.
 */
export type ReplaceResponse = { journeyId: number, journeyPublicId: string, 
/**
 * The revision now current (1 when revision 1 was refreshed).
 */
revisionNo: number, newLegIds: Array<number>, newLegPublicIds: Array<string>, 
/**
 * The revision an Undo goes back to; `None` when the change refreshed
 * the booked plan (nothing to undo to).
 */
undoRevisionNo: number | null, 
/**
 * The new legs whose Tube, DLR or tram ride was saved without its
 * timetable, as the timetable doesn't have it now. Absent when there
 * are none; only a move has it (additive, 2026-12-29).
 */
timetableNotSaved?: Array<LegWithoutTimetable>, };

/**
 * One ranked alternative.
 */
export type ReplanSuggestion = { 
/**
 * Stable within its set (`s1`, `s2`, ...): what an accept names.
 */
id: string, departure: string, arrival: string, changeCount: number, 
/**
 * Minutes after the booked arrival at the same destination; `None`
 * when the booked arrival is unknown or the destination differs.
 */
delayMinutes: number | null, 
/**
 * The last current leg this alternative replaces.
 */
throughLegId: number, throughLegPublicId: string, 
/**
 * The later booked leg it gets you to in time for, kept (§5.5).
 */
rejoinsLegId: number | null, rejoinsLegPublicId: string | null, legs: Array<ReplanSuggestionLeg>, cost: number, fit: Fit | null, fitLabel: string | null, fitReason: string | null, picks: Array<Pick>, pickLabels: Array<string>, 
/**
 * One of the (at most three) cards; the rest are "More options".
 */
card: boolean, 
/**
 * The best route on only the journey's preferred operators
 * (additive, 2026-10-31): their codes. Absent otherwise.
 */
operatorOnly?: Array<string>, 
/**
 * The journey's operator filter left no suggestion, so this one uses
 * other operators (additive, 2026-10-31). Absent when `false`.
 */
outsideOperatorFilter?: boolean, };

/**
 * One leg of an alternative: a train to track, or a Tube ride, bus or
 * walk saved as an untracked leg (as `POST /Journeys/itinerary` takes it).
 */
export type ReplanSuggestionLeg = { "kind": "train", trainUid: string, serviceDate: string, originCrs: string | null, originName: string | null, destinationCrs: string | null, destinationName: string | null, 
/**
 * Live (else timetabled) times at the leg's two calls.
 */
departure: string, arrival: string, 
/**
 * Timetabled (public) times, for "+N min".
 */
scheduledDeparture: string, scheduledArrival: string, operator: string | null, operatorName: string | null, platform: string | null, cancelled: boolean, 
/**
 * Set when the change onto this train works only because it is
 * running late (additive, DS-141): it could leave earlier. Absent
 * otherwise, and from a set saved before.
 */
reliesOnLateDeparture?: LateDepartureReliance<string>, } | { "kind": "untracked", transitMode: TransitMode, originName: string | null, destinationName: string | null, lineName: string | null, originStopId: string | null, destinationStopId: string | null, plannedDeparture: string, plannedArrival: string, 
/**
 * The ride's timetable link, as `POST /Journeys/itinerary` takes it
 * (`transitLineId` without the network in front); left out when the
 * ride isn't from a transit network's timetable.
 */
transitNetwork?: string, transitLineId?: string, headsign?: string, };

/**
 * `train_subscriptions.resolution_status` (its CHECK constraint).
 */
export type ResolutionStatus = "pending" | "schedule_matched" | "resolved" | "unresolved";

/**
 * How `GET /public/trains/resolve` matched: `train_resolve::MatchedOn`.
 */
export type ResolveMatchedOn = "rsid" | "rsidPrefix" | "timetable";

/**
 * `POST /Journeys/recently-deleted/{id}/restore`'s body.
 */
export type RestoreDeletedJourneyResponse = { 
/**
 * The new journey.
 */
journeyId: number, journeyPublicId: string, legs: Array<RestoredLeg>, };

/**
 * One leg in `POST .../restore`'s body.
 */
export type RestoredLeg = { 
/**
 * Its position in the deleted journey, from 1.
 */
leg: number, outcome: RestoredLegOutcome, reason?: RestoredLegReason | null, };

/**
 * What happened to one leg on "Save again".
 */
export type RestoredLegOutcome = "tracked" | "untracked" | "without_train" | "left_out";

/**
 * Why a leg came back without its train, or not at all.
 */
export type RestoredLegReason = "no_train" | "train_gone" | "train_changed" | "too_far_ahead" | "too_old" | "incomplete";

/**
 * The return journey of a plan-mode create: its own target, options and
 * usual itinerary.
 */
export type ReturnJourneyRequest = { customName?: string | null, target: TemplateTarget, planOptions?: PlanOptions | null, usualItinerary: UsualItinerary, 
/**
 * Minutes to get to the return journey's origin (0 to 120).
 */
stationBufferMinutes?: number | null, 
/**
 * The return journey's own different time on some days (R3).
 */
dayOverrides?: Array<DayOverrideRequest> | null, };

/**
 * `journey_revisions.actor` (its CHECK constraint).
 */
export type RevisionActor = "owner" | "system";

/**
 * `journey_revisions.cause` (its CHECK constraint): a break's causes
 * ([`BreakCause`]) and `user_choice`.
 */
export type RevisionCause = "cancelled" | "part_cancelled" | "connection_missed" | "user_missed" | "user_choice" | "skipped_stop";

/**
 * `journey_revisions.fault` (its CHECK constraint): a break's faults
 * ([`BreakFault`]) and `none`.
 */
export type RevisionFault = "operator" | "user" | "none" | "unknown";

/**
 * One revision leg as served by `GET /Journeys/{id}/revisions`.
 */
export type RevisionLeg = { position: number, sourceLegId: number | null, sourceLegPublicId: string | null, kind: JourneyLegKind, trainUid: string | null, serviceDate: string, atocCode: string | null, originCrs: string | null, originName: string | null, destinationCrs: string | null, destinationName: string | null, bookedDeparture: string | null, bookedArrival: string | null, transitMode: TransitMode | null, originPlace: string | null, destinationPlace: string | null, lineName: string | null, plannedDeparture: string | null, plannedArrival: string | null, fate: RevisionLegFate, 
/**
 * An untracked leg's stops and network ride (DS-237, additive), so
 * going back to this plan keeps them; `null` otherwise and on a
 * revision written before them.
 */
originStopId: string | null, destinationStopId: string | null, transitNetwork: string | null, transitLineId: string | null, headsign: string | null, 
/**
 * The time window of a leg to be matched to a train, in London's time;
 * all `null` when it had none, or the plan is from before they were kept
 * (DS-1373).
 */
departAfter: string | null, departBefore: string | null, arriveAfter: string | null, arriveBefore: string | null, 
/**
 * What the leg's train really did. `null` for a leg with no train
 * (`trainUid` is `null`: which train it was isn't known), for a journey
 * with a single plan, and when nothing has been recorded.
 */
record: LegTrainRecord | null, };

/**
 * `journey_revision_legs.fate` (its CHECK constraint).
 */
export type RevisionLegFate = "planned" | "travelled" | "missed" | "cancelled" | "part_cancelled" | "not_used";

/**
 * `journey_revisions.reason` (its CHECK constraint).
 */
export type RevisionReason = "booked" | "replace" | "auto_shift" | "revert";

/**
 * One plan as `GET /Journeys/{id}/revisions` serves it.
 */
export type RevisionResponse = { 
/**
 * Whether the plan can be gone back to ([`revert_allowed`]); never
 * the current one.
 */
canRevert: boolean, revisionNo: number, createdAt: string, reason: RevisionReason, cause: RevisionCause | null, fault: RevisionFault | null, breakId: number | null, breakPublicId: string | null, actor: RevisionActor, isCompensationBaseline: boolean, legs: Array<RevisionLeg>, };

/**
 * `GET /Journeys/{id}/revisions`'s body: every plan, newest first.
 */
export type RevisionsResponse = { revisions: Array<RevisionResponse>, };

/**
 * The body both role-changing routes return: the member whose role
 * changed, and the role they now hold. One struct rather than one per
 * direction -- `promote` and `demote` are exact inverses and their
 * responses were byte-identical in shape, so a second copy would only be
 * a thing to keep in sync.
 */
export type RoleChangeResponse = { 
/**
 * Deprecated (DS-534 L12): always `null` (the target of a role change
 * is never the caller). Use `memberId`. Removed in a later release.
 */
userId: string | null, 
/**
 * The opaque id of the member whose role changed.
 */
memberId: string, role: GroupRole, };

/**
 * Why `sampleStats` is (or isn't) there: `common::SampleAvailability`
 * without its stats, which `sampleStats` already carries.
 */
export type SampleAvailability = { "state": "no-coverage" } | { "state": "below-threshold", observed: number, required: number, } | { "state": "available" };

/**
 * A status's sample: `common::SampleStats` on the wire.
 */
export type SampleStats = { total: number, delayed: number, cancelled: number, skipped: number, avgDelayMinutes: number, };

/**
 * Why an incident is on the saved line searched for:
 * `data::saved_line_incidents::SavedLineMatch::as_str`.
 */
export type SavedLineMatch = "places" | "operator";

/**
 * One row of `GET /public/stations/{crs}/schedule-departures`
 * ([`schedule_departure_json`]): the timetabled departure, the train's true
 * origin and its live state and service mode, which the route fills in.
 */
export type ScheduleDepartureRow = { 
/**
 * `null` only for a stored row without one, which `schedule-reference`
 * never writes: typed as always set.
 */
uid: string, 
/**
 * `null` only for a stored row with no departure time, which a
 * departure row always has: typed as always set.
 */
scheduled: string, publicDeparture: string | null, workingDeparture: string | null, workingDayOffset: number, dayOffset: number, 
/**
 * The CRS of the station the departure is from: the station asked
 * for, or on a platform group's board (St Pancras `STP`) the member
 * the train departs from (`SPL`, `SPX`). The route fills it in:
 * typed as always set.
 */
stationCrs: string, 
/**
 * A short label for a member's departures on its group's board
 * ("Eurostar", "Crossrail platforms"), read from the member's name;
 * `null` for the group's own departures, on a station that is not a
 * group's, and for a member whose name says nothing to tell it apart.
 */
stationLabel: string | null, destinationCrs: string | null, destinationName: string | null, originCrs: string | null, originName: string | null, live: LineTrainSummaryLive | null, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * Where a train's stops came from, served as `scheduleSource`.
 */
export type ScheduleSource = "cif" | "darwin" | "trust";

/**
 * A time on the plan's clock: `time` (`HH:MM:SS`) and how many days after
 * `date` it falls (`dayOffset`).
 */
export type SegmentClock = { time: string, dayOffset: number, };

/**
 * What kind of vehicle a schedule is. The stored spelling is
 * [`Self::as_db_str`] (`replacement_bus`), the wire spelling camelCase
 * (`replacementBus`).
 */
export type ServiceMode = "train" | "replacementBus" | "bus" | "ferry";

export type SessionInfo = { authenticated: boolean, id: string | null, name: string | null, 
/**
 * The user's own username (`preferred_username`), the self-view
 * fallback label when `name` is empty. Replaced `email` (2026-09-30),
 * which this app no longer requests or stores.
 */
username: string | null, 
/**
 * Always present, empty when logged out or when the logged-in user
 * asserted no groups -- never omitted, so a consumer (Task 9's
 * adapter, in distant-signal-mcp's own separate repository) can
 * always treat this as a plain string array rather than an optional
 * field. See
 * docs/superpowers/specs/2026-09-02-mcp-server-oauth-access-groups-design.md
 * Decision 2's "one existing read-back point" framing.
 */
groups: Array<string>, 
/**
 * The user's usage-analytics choice (DS-190); `false` when logged
 * out, where the browser keeps its own choice.
 */
analyticsOptIn: boolean, 
/**
 * Whether personal API tokens are on (`PERSONAL_TOKENS_ENABLED`), so
 * the account menu can offer "Revoke all API tokens"; `false` when
 * logged out.
 */
personalTokensEnabled: boolean, 
/**
 * Whether regular journeys can repeat every few weeks or on chosen
 * dates (`REGULAR_JOURNEY_RECURRENCE_ENABLED`, R2), so the form offers
 * it; `false` when logged out.
 */
regularJourneyRecurrenceEnabled: boolean, 
/**
 * Whether a regular journey can have a different time on some days
 * (`REGULAR_JOURNEY_DAY_OVERRIDES_ENABLED`, R3), so the form offers
 * it; `false` when logged out.
 */
regularJourneyDayOverridesEnabled: boolean, 
/**
 * Whether the journey calendar feed and downloads are on
 * (`CALENDAR_FEED_ENABLED`), so Preferences offers them; `false`
 * when logged out.
 */
calendarFeedEnabled: boolean, 
/**
 * Whether outbound webhooks can be set up (`WEBHOOKS_ENABLED`), so
 * the notification settings offer them; `false` when logged out.
 */
webhooksEnabled: boolean, 
/**
 * Whether deleted journeys are kept for a while to save again
 * (`RECENTLY_DELETED_ENABLED`), so the journeys page links to the
 * Recently deleted list; `false` when logged out.
 */
recentlyDeletedEnabled: boolean, 
/**
 * Whether "Log out everywhere" is on (`LOGOUT_EVERYWHERE_ENABLED`), so
 * the account menu offers it; `false` when logged out.
 */
logoutEverywhereEnabled: boolean, };

export type SetTemplateActiveRequest = { active: boolean, };

/**
 * `PUT /JourneyTemplates/{id}/active`'s response.
 */
export type SetTemplateActiveResponse = { 
/**
 * The template and, if it has one, its pair.
 */
templateIds: Array<number>, templatePublicIds: Array<string>, 
/**
 * Untouched journeys a pause deleted.
 */
deletedJourneyIds: Array<number>, deletedJourneyCount: number, };

/**
 * `PUT /JourneyTemplates/{id}/paused-until`'s body.
 */
export type SetTemplatePausedUntilRequest = { 
/**
 * The date it runs again on: no journey is made for a date before it.
 * `null` ends the pause.
 */
pausedUntil: string | null, };

/**
 * The unlisted share link `unlisted_links::UnlistedLink` mapped onto the
 * wire -- deliberately its own type rather than reusing `UnlistedLink`
 * directly, so this route's response shape doesn't change if that
 * module's internal shape ever does.
 */
export type ShareLinkResponse = { 
/**
 * `Some` ONLY in the response to the `POST .../share-link` that just
 * minted it. Tokens are stored hashed (2026-09-26 review, L14,
 * `unlisted_links::hash_link_token`), so `GET /Journeys/{id}` can say
 * that an active link exists and when it expires, but can never show
 * its URL again -- the owner regenerates to get a fresh copyable one.
 */
token: string | null, expiresAt: string | null, };

/**
 * One custom line granted into one group the CALLER is a member of --
 * [`GroupCustomLine`] plus the two fields that only make sense once rows
 * from several groups land in one list (`group_id`/`group_name`, the
 * "from <group>" tag the home page renders).
 */
export type SharedCustomLine = { groupId: string, groupName: string, lineId: string, lineName: string, 
/**
 * Deprecated (DS-534 L12): the account id of the member who shared it, present
 * ONLY when that member is the caller and `null` for everybody else.
 * Use `grantedByMemberId` and `grantedByIsMe`. Removed in a later release.
 */
grantedBy: string | null, 
/**
 * The opaque, per-group id of the member who shared it
 * (`group_members.public_id`); `null` when they have since left.
 */
grantedByMemberId: string | null, 
/**
 * Whether the member who shared it is the caller.
 */
grantedByIsMe: boolean, grantedByName: string | null, 
/**
 * Same contract as `GroupCustomLine.granted_by_tag`.
 */
grantedByTag: string | null, };

/**
 * One journey shared into one group the CALLER is a member of --
 * [`GroupJourney`] plus the two fields that only make sense once rows
 * from several groups land in one list, mirroring [`SharedTrain`]
 * exactly. Not consumed by any frontend page in this phase -- see this
 * feature's plan, Judgment Call 4 -- but built now for parity with
 * `group_trains`'s own route/function set, per spec §6.
 */
export type SharedJourney = { groupId: string, groupName: string, journeyId: number, journeyPublicId: string, customName: string | null, legCount: number, pinOriginCrs: string | null, pinDestinationCrs: string | null, pinOriginName: string | null, pinDestinationName: string | null, pinScheduledDeparture: string | null, 
/**
 * The journey's own ends, for naming it: the first leg's planned
 * origin and the LAST leg's planned destination (`journey_legs`, not
 * the first leg's train pin above, which is empty until that leg is
 * matched and names only that leg). Names via `stations`, `None` when
 * unresolved. Additive (2026-10-20).
 */
firstOriginCrs: string | null, firstOriginName: string | null, lastDestinationCrs: string | null, lastDestinationName: string | null, serviceDate: string, resolutionStatus: ResolutionStatus | null, trainUid: string | null, status: JourneyStatus | null, 
/**
 * The delay at the sharer's own stop (their pin destination), against
 * the public timetable; see `TrackedTrainState::delay_minutes`.
 */
delayMinutes: number | null, 
/**
 * See `TrackedTrainState::delay_basis`.
 */
delayBasis: DelayBasis | null, 
/**
 * See `TrackedTrainState::delay_provisional`.
 */
delayProvisional: boolean, 
/**
 * Deprecated (DS-534 L12): the account id of the member who added it, present
 * ONLY when that member is the caller and `null` for everybody else.
 * Use `addedByMemberId` and `addedByIsMe`. Removed in a later release.
 */
addedBy: string | null, 
/**
 * The opaque, per-group id of the member who added it
 * (`group_members.public_id`); `null` when they have since left.
 */
addedByMemberId: string | null, 
/**
 * Whether the member who added it is the caller.
 */
addedByIsMe: boolean, addedByName: string | null, addedByTag: string | null, 
/**
 * The summarised leg's `trackingPhase` (see
 * `TrackedTrainState::tracking_phase`); `None` for an open or
 * untracked leg. Additive (2026-10-20).
 */
trackingPhase: TrackingPhase | null, 
/**
 * See `TrackedTrainState::first_report_expected_at`.
 */
firstReportExpectedAt: string | null, 
/**
 * The summarised leg's kind: `train` or `untracked`. The row
 * summarises the journey's current leg (since 2026-12-25; before, its
 * first train leg, else its first leg): the earliest leg that isn't
 * over, else the last. A walk or a Tube ride before the first train is
 * left out, unlike on `GET /Journeys/mine`, so the row shows that train.
 * `untracked` is one after a train, or in a journey with no train leg.
 * Additive (2026-10-20).
 */
kind: JourneyLegKind, 
/**
 * The untracked leg's mode (`tube`, `walk`, ...); `None` on a train
 * leg.
 */
transitMode: TransitMode | null, 
/**
 * The untracked leg's planned times; `None` on a train leg.
 */
plannedDeparture: string | null, plannedArrival: string | null, 
/**
 * The untracked leg's clock-only state; `None` on a train leg.
 */
untrackedStatus: UntrackedStatus | null, 
/**
 * Whether the CALLER follows this journey (DS-146,
 * `journey_follows`); set by the route, `false` here.
 */
following: boolean, 
/**
 * Set for an Iarnród Éireann train (`data::irish_trains`): its code
 * and service date, for the Irish train page; `null` otherwise.
 * Additive (2026-11-06).
 */
irishTrain: IrishTrain | null, 
/**
 * Where the summarised train leg's detail comes from (additive,
 * 2026-11-24), as on `GET /Journeys/mine`: `live` while the train's
 * data is held; `snapshot` once it is pruned but the leg kept its own
 * copy; `unavailable` when pruned and no copy was kept. `null` for an
 * open or untracked leg. For `snapshot` and `unavailable` the leg's
 * recorded outcome, when there is one, fills `status` (`completed` or
 * `cancelled`) and `delayMinutes`. Only the outcome is read: never the
 * copy's document.
 */
trainDetail: TrainDetail | null, 
/**
 * When the leg's copy was last written; set only with `snapshot`.
 */
snapshotAt: string | null, 
/**
 * Whether the passenger has got to the summarised train leg's own
 * destination (additive, 2026-12-18), judged as on `GET
 * /Journeys/{id}` (`legs[].arrivedAtDestination`,
 * `data::leg_arrival`). `delayMinutes` is the delay at that
 * destination, not at the subscription's pin. `false` for an
 * untracked leg and one with no matched train or no trusted outcome.
 */
arrivedAtDestination: boolean, 
/**
 * When the train reported its arrival at the leg's destination, when
 * known; `null` before it, and for a leg recorded without one.
 */
arrivedAt: string | null, 
/**
 * The service date of the leg the row summarises (additive,
 * 2026-12-24): the journey's current leg (see `kind`). For
 * a leg with a train it is the date that train runs under, which for
 * one running past midnight is the day it started. `serviceDate` is
 * the journey's first leg's date, which can be earlier. An earlier
 * `legServiceDate` alone does not mean the train has finished: check
 * `status` too. Never `null`, as a journey always has a leg.
 */
legServiceDate: string, serviceMode?: ServiceMode, liveTracking?: boolean, };

/**
 * One train shared into one group the CALLER is a member of -- `GroupTrain`
 * (the per-group `GET /groups/{id}/trains` shape) plus the two fields that
 * only make sense once rows from several groups land in one list:
 * `group_id`/`group_name`, the "from <group>" attribution
 * `/track/mine` tags each row with.
 *
 * Inherits `GroupTrain`'s hard privacy constraint verbatim (spec §4's
 * "Never shown" list): no ticket field, no `notificationsEnabled`, no
 * exact `trackedAt`. This shape is strictly MORE exposed than
 * `GroupTrain` -- it reaches a member without them opening the group at
 * all -- so no future edit may widen it past what the group detail page
 * already shows the same member.
 */
export type SharedTrain = { groupId: string, groupName: string, trainSubscriptionId: number, trainSubscriptionPublicId: string, pinOriginCrs: string | null, pinDestinationCrs: string | null, pinOriginName: string | null, pinDestinationName: string | null, pinScheduledDeparture: string | null, serviceDate: string, resolutionStatus: ResolutionStatus, trainUid: string | null, status: JourneyStatus | null, 
/**
 * The delay at the sharer's own stop (their pin destination), against
 * the public timetable; see `TrackedTrainState::delay_minutes`.
 */
delayMinutes: number | null, 
/**
 * See `TrackedTrainState::delay_basis`.
 */
delayBasis: DelayBasis | null, 
/**
 * See `TrackedTrainState::delay_provisional`.
 */
delayProvisional: boolean, customName: string | null, 
/**
 * Deprecated (DS-534 L12): the account id of the member who added it, present
 * ONLY when that member is the caller and `null` for everybody else.
 * Use `addedByMemberId` and `addedByIsMe`. Removed in a later release.
 */
addedBy: string | null, 
/**
 * The opaque, per-group id of the member who added it
 * (`group_members.public_id`); `null` when they have since left.
 */
addedByMemberId: string | null, 
/**
 * Whether the member who added it is the caller.
 */
addedByIsMe: boolean, addedByName: string | null, 
/**
 * Same contract as `GroupTrain.added_by_tag`.
 */
addedByTag: string | null, 
/**
 * See `TrackedTrainState::tracking_phase`. Derived from the
 * subscription's resolution and live status and public timetable data
 * only, so it widens nothing past the "Never shown" list. Additive
 * (2026-10-20).
 */
trackingPhase: TrackingPhase | null, 
/**
 * See `TrackedTrainState::first_report_expected_at`.
 */
firstReportExpectedAt: string | null, 
/**
 * Set for an Iarnród Éireann train (`data::irish_trains`): its code
 * and service date, for the Irish train page; `null` otherwise.
 * Additive (2026-11-06).
 */
irishTrain: IrishTrain | null, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * One group a journey reached the caller through (`GET /Journeys/mine`'s
 * `sharedVia`, DS-178): the same attribution a group's own shared row
 * shows (`GroupJourney.addedByName`/`addedByTag`), and no more.
 */
export type SharedVia = { groupId: string, groupName: string, 
/**
 * The sharer's display name (`users::MemberDisplay`); `None` when no
 * name is on file, then `added_by_tag` is set.
 */
addedByName: string | null, addedByTag: string | null, addedAt: string, };

/**
 * Which signal(s) support a [`StopStatus::Skipped`] verdict -- carried as
 * a SIBLING field on [`JourneyStop`] (`skip_source`), never nested inside
 * `StopStatus` itself. That mirrors this app's existing "surface
 * provenance as its own field, never collapse it into the primary value"
 * convention -- `EtaBadge.tsx`'s `etaSource` badge, shown alongside (never
 * instead of) the ETA it qualifies, is the precedent this follows -- so a
 * `Skipped` stop's `stop_status` always serializes as the same flat
 * string regardless of source, and a consumer that only cares "was this
 * stop skipped" never has to pattern-match a nested value to find out.
 *
 * The two sources are not equally trustworthy, and this type exists so
 * that difference is never silently flattened away:
 *
 * - `Darwin` is Darwin/LDBWS's own explicit per-calling-point
 *   `isCancelled` flag for this specific service
 *   (`common::StationDeparture.skipped_stations`) -- the operator's own
 *   timetable system stating outright that this call will not happen
 *   today. Treated as authoritative.
 * - `Trust` is inferred purely from a reported TRUST `PASS` event at a
 *   booked stop -- real running data, but an INFERENCE about what a
 *   `PASS` message means for a public calling point, not a first-party
 *   "this call was withdrawn" signal (see
 *   docs/superpowers/specs/2026-09-04-option-b-live-consumer-design.md's
 *   still-open PASS-mapping caveat). A consumer must word this more
 *   softly than the `Darwin` case.
 * - `Both` is the two signals independently agreeing -- as confident as
 *   `Darwin` alone, just worth surfacing that TRUST's own running data
 *   corroborates it.
 */
export type SkipSource = "Darwin" | "Trust" | "Both";

export type SkipTemplateDateRequest = { 
/**
 * Default: the template's `nextDate`.
 */
serviceDate?: string | null, 
/**
 * Several dates at once (additive), with `serviceDate` if given too;
 * at most [`MAX_SKIP_DATES`]. All are skipped or, when one is
 * refused, none.
 */
serviceDates?: Array<string> | null, 
/**
 * Skip the paired return journey's date too.
 */
pair?: boolean | null, };

/**
 * `POST /JourneyTemplates/{id}/skip`'s response.
 */
export type SkipTemplateDateResponse = { 
/**
 * The first date skipped.
 */
serviceDate: string, 
/**
 * Every date skipped, ascending (additive).
 */
serviceDates: Array<string>, templateIds: Array<number>, templatePublicIds: Array<string>, 
/**
 * Journeys already added for that date, now deleted.
 */
deletedJourneyIds: Array<number>, deletedJourneyCount: number, };

/**
 * `GET /public/stations/{crs}/accessibility`: the station's RDM
 * accessibility JSON filtered to `reference::ACCESSIBILITY_KEYS` (each
 * present only when the feed published it, non-null), every value the
 * feed's own JSON, untouched.
 */
export type StationAccessibility = { stationAccessibility?: JsonValue, staffAssistance?: JsonValue, toiletsAndChanging?: JsonValue, lifts?: JsonValue, transportLinks?: JsonValue, cycling?: JsonValue, carParks?: JsonValue, dropOffPickUp?: JsonValue, platformFacilities?: JsonValue, stationFacilities?: JsonValue, helpAndSupport?: JsonValue, loungesAndWaiting?: JsonValue, };

/**
 * The body of the route.
 */
export type StationBoard = { crs: string, name: string | null, 
/**
 * Present when `crs` is a member of a platform group (`SPL`, `PDX`):
 * the group's public CRS, whose board has this station's calls and the
 * other members' (link to it). This board stays this member's alone.
 */
parentCrs?: string, serviceDate: string, 
/**
 * When this board was built, RFC 3339 UTC.
 */
generatedAt: string, 
/**
 * Which board this is: the `board` asked for.
 */
board: StationBoardKind, 
/**
 * The departures board's rows; empty on the arrivals board.
 */
departures: Array<StationBoardDeparture>, 
/**
 * The arrivals board's rows; absent on the departures board.
 */
arrivals?: Array<StationBoardArrival>, 
/**
 * More rows are on the board than the `limit` served, in the window
 * asked for: upcoming ones after the last one shown, or late ones left
 * out to make room for those. A larger `limit` (at most 30) shows more
 * of them; there is no cursor.
 */
hasMore: boolean, 
/**
 * Whether the board's live times can be trusted: `false` when the
 * Darwin feed has been silent past the stale limit (outside its normal
 * nightly gap), so `booked` rows mean "no live word", not "on time".
 * Always `true` while `STATION_BOARD_LIVE_STALE_NOTE` is off.
 */
liveDataAvailable: boolean, 
/**
 * When the newest live message was received, RFC 3339 UTC; present
 * only with the note on and a marker to report.
 */
liveDataAsOf?: string, 
/**
 * The credits the data needs; republish them with it.
 */
attribution: Array<TransitAttribution>, };

/**
 * One row of the arrivals board: a [`StationBoardDepartureJson`]'s fields,
 * with the origin, and `scheduled` / `expected` the arrival.
 */
export type StationBoardArrival = { 
/**
 * The CIF train UID, for `GET /Train/by-uid/{uid}/{serviceDate}`.
 */
uid: string, serviceDate: string, 
/**
 * The booked ARRIVAL shown to the public, `HH:MM`, on day `dayOffset`
 * (1 after the service date's midnight).
 */
scheduled: string, dayOffset: number, 
/**
 * Darwin's actual or forecast arrival, `HH:MM`; `null` with no live
 * data.
 */
expected: string | null, expectedDayOffset: number | null, 
/**
 * The station the arrival is at, as on a departure.
 */
stationCrs: string, 
/**
 * As on a departure: a member's label on its group's board, else `null`.
 */
stationLabel: string | null, 
/**
 * Where the train started its journey.
 */
originCrs: string | null, originName: string | null, 
/**
 * Where the train ends its journey: this station's own code when it
 * terminates here.
 */
destinationCrs: string | null, destinationName: string | null, 
/**
 * For a loop (circular) working, whose origin is also its destination,
 * the apex of the loop (see the departures row's `via`); else `null`.
 */
via: string | null, 
/**
 * The train ends its journey at this station.
 */
terminates: boolean, 
/**
 * ATOC code.
 */
operator: string | null, operatorName: string | null, headcode: string | null, 
/**
 * As on a departure: never a platform Darwin hides; `likely` is a
 * prediction.
 */
platform: string | null, platformStatus: StationBoardPlatformStatus, 
/**
 * What a `likely` platform rests on; `null` for every other status.
 */
platformBasis: StationBoardPlatformBasis | null, 
/**
 * How far to trust a `likely` platform, as on a departure; `null` for
 * every other status.
 */
platformConfidence: StationBoardPlatformConfidence | null, status: StationBoardStatus, delayMinutes: number | null, 
/**
 * Darwin's last forecast time has passed with no report since, so
 * `expected` and `delayMinutes` are `null`. Tells a `booked` row that
 * was running to time from one with no live data (`false`).
 */
overdue: boolean, isCancelled: boolean, cancelReason: string | null, serviceMode?: ServiceMode, liveTracking?: boolean, };

/**
 * One row of the board.
 */
export type StationBoardDeparture = { 
/**
 * The CIF train UID, for `GET /Train/by-uid/{uid}/{serviceDate}`.
 */
uid: string, serviceDate: string, 
/**
 * The booked time shown to the public, `HH:MM`, on day `dayOffset`
 * (1 after the service date's midnight).
 */
scheduled: string, dayOffset: number, 
/**
 * Darwin's actual or forecast time, `HH:MM`; `null` with no live data.
 */
expected: string | null, expectedDayOffset: number | null, 
/**
 * The CRS of the station the call is at: the board's own CRS, or on a
 * platform group's board (St Pancras `STP`, Paddington `PAD`) the
 * member the train calls at (`SPL`, `SPX`, `PDX`).
 */
stationCrs: string, 
/**
 * A short label for a member's calls on its group's board
 * ("Eurostar", "Crossrail platforms", "High level"), read from the
 * member's name; `null` for the group's own calls, on a board that is
 * not a group's, and for a member whose name says nothing to tell it
 * apart (then `stationCrs` is all there is). Show it beside the row.
 */
stationLabel: string | null, destinationCrs: string | null, destinationName: string | null, 
/**
 * For a loop (circular) working, the apex of the loop, e.g. "Hounslow"
 * for a "London Waterloo" departure from London Waterloo: render
 * "London Waterloo via Hounslow". Derived from the timetable's calling
 * pattern; `null` for every other service (and when none can be found).
 */
via: string | null, 
/**
 * ATOC code.
 */
operator: string | null, operatorName: string | null, headcode: string | null, 
/**
 * Never a platform Darwin hides from the public for this call. With
 * `platformStatus` `likely` it is a prediction, not an announcement:
 * show it labelled as such.
 */
platform: string | null, platformStatus: StationBoardPlatformStatus, 
/**
 * What a `likely` platform rests on (`inbound`: the working that forms
 * this service arrives there; `booked`: the timetable's plan); `null`
 * for every other status.
 */
platformBasis: StationBoardPlatformBasis | null, 
/**
 * How far to trust a `likely` platform (`strong`: the inbound working's
 * platform and the timetable's agree; `weak`: the timetable's alone,
 * where it is often wrong; `standard`: any other prediction); `null`
 * for every other status.
 */
platformConfidence: StationBoardPlatformConfidence | null, status: StationBoardStatus, delayMinutes: number | null, 
/**
 * Darwin's last forecast time has passed with no report since, so
 * `expected` and `delayMinutes` are `null`. Tells a `booked` row that
 * was running to time from one with no live data (`false`).
 */
overdue: boolean, isCancelled: boolean, cancelReason: string | null, serviceMode?: ServiceMode, liveTracking?: boolean, };

/**
 * Which board: the services leaving the station or the ones arriving.
 */
export type StationBoardKind = "departures" | "arrivals";

/**
 * What a `likely` platform rests on.
 */
export type StationBoardPlatformBasis = "inbound" | "booked";

/**
 * How far to trust a `likely` platform.
 */
export type StationBoardPlatformConfidence = "strong" | "standard" | "weak";

/**
 * What a row's `platform` rests on.
 */
export type StationBoardPlatformStatus = "confirmed" | "expected" | "booked" | "likely" | "toBeAnnounced" | "none";

/**
 * Where a row stands.
 */
export type StationBoardStatus = "cancelled" | "delayed" | "onTime" | "booked";

/**
 * `GET /JourneyTemplates/station-buffer`'s response.
 */
export type StationBufferPrefill = { minutes: number | null, };

/**
 * `PUT /Journeys/{id}/station-buffer`'s body: the minutes to get to the
 * station for this journey only, 0 to 120, or `null` for no leave-by.
 */
export type StationBufferRequest = { minutes: number | null, };

/**
 * `PUT /Journeys/{id}/station-buffer`'s response, and
 * `GET /JourneyTemplates/station-buffer`'s `minutes`.
 */
export type StationBufferResponse = { stationBufferMinutes: number | null, leaveBy: LeaveBy | null, };

/**
 * `GET /public/stations/codes`'s body.
 */
export type StationCodes = { codes: Array<string>, };

/**
 * One row of `GET /public/stations/{crs}/departures`: a live board row,
 * every absent value a present `null`, except `mode`, which is absent for
 * a train. `scheduled`/`estimated` are LDBWS's own strings.
 */
export type StationDeparture = { serviceId: string, operator: string, destinationCrs: string, destinationName: string | null, scheduled: string, estimated: string, isCancelled: boolean, delayMinutes: number, cancelReason: string | null, delayReason: string | null, skippedStations: Array<string>, platform: string | null, plannedPlatform: string | null, platformChanged: boolean, rsid: string | null, callingPoints: Array<BoardCallingPoint>, mode?: BoardMode, };

/**
 * `GET /public/stations/{crs}/departures?envelope=true`: the board with
 * its age and its labelled gaps beside it.
 */
export type StationDepartures = { 
/**
 * When the board was polled, RFC 3339 (the `X-Generated-At` header);
 * for a platform group's merged board, the oldest member's poll.
 */
polledAt: string, 
/**
 * Present only when the board was fetched with a reduced `numRows`
 * (LDBWS answered 503 to the full request): the rows may be missing
 * later services. Absent for a full board.
 */
truncatedTo?: number, 
/**
 * Present only while the latest fetch after `polledAt` failed: this is
 * the last good board and it is going stale.
 */
fetchFailure?: FetchFailureJson, departures: Array<StationDeparture>, };

/**
 * One group as `GET /Trips/station-groups` serves it.
 */
export type StationGroup = { 
/**
 * The group's name in a request: `LON`.
 */
group: string, 
/**
 * The entry that names it in `via`, `waypoints` or an avoid list:
 * `group:LON`.
 */
code: string, 
/**
 * What a person calls it: `London Terminals` (the code when unnamed).
 */
name: string, 
/**
 * In file order.
 */
members: Array<StationGroupMember>, };

/**
 * One member of a [`GroupInfo`].
 */
export type StationGroupMember = { crs: string, 
/**
 * The CSV's name for it; `null` when it gives none.
 */
name: string | null, };

/**
 * `GET /Trips/station-groups`'s body.
 */
export type StationGroupsResponse = { groups: Array<StationGroup>, };

/**
 * `GET /public/stations/index`'s body.
 */
export type StationIndex = { stations: Array<StationIndexEntry>, };

/**
 * One station of `GET /public/stations/index`.
 */
export type StationIndexEntry = { 
/**
 * The three-letter CRS code, upper case.
 */
crs: string, name: string, 
/**
 * Whether the station's page has real content: a catalogue line lists
 * the station (line-status coverage), or a train in the published
 * timetable calls there on one of the next [`STATION_INDEX_DAYS`] days.
 */
served: boolean, };

/**
 * One operator's row of `GET /public/stations/{crs}/sample-stats`.
 * `sampleAvailability` is never `no-coverage` here (the route's own
 * invariant); `fullCoverageAvailability` is always present.
 */
export type StationOperatorSampleStats = { operator: string, sampleAvailability: SampleAvailability, sampleStats?: SampleStats, fullCoverageStats?: SampleStats, fullCoverageAvailability: FullCoverageAvailability, };

/**
 * A station search result's `mode`, on a stop with no `stations` row:
 * `reference::Suggestion::mode`.
 */
export type StationSearchMode = "rail" | "metro" | "underground" | "bus";

/**
 * The walks a Tube transfer leg's `minutes` include, at each end
 * (additive, 2026-11-02).
 */
export type StationWalks = { 
/**
 * From the National Rail station to the Tube station.
 */
originMinutes: number, 
/**
 * From the Tube station to the National Rail station.
 */
destinationMinutes: number, };

/**
 * One end of a plan that is a `TfL` stop, and its candidates.
 */
export type StopAccess = { stop: TflStopSummary, candidates: Array<AccessCandidate>, };

/**
 * `journeyStops[].board`. See the module doc.
 */
export type StopBoard = { 
/**
 * Darwin's passenger delay text, verbatim.
 */
delayReason: string | null, 
/**
 * Darwin's passenger cancellation text, verbatim.
 */
cancelReason: string | null, 
/**
 * The whole service is cancelled at this station.
 */
isCancelled: boolean, 
/**
 * `etd - std` in minutes (0 for early), when `etd` is a time or
 * "On time"; `null` when it is a status word ("Delayed",
 * "Cancelled"), so an unknown delay never reads as on time.
 */
delayMinutes: number | null, 
/**
 * LDBWS `etd`, verbatim: `"HH:MM"` (London local), `"On time"`,
 * `"Delayed"` or `"Cancelled"`.
 */
estimated: string, 
/**
 * When the board was polled (`station_samples.polled_at`).
 */
observedAt: string, };

/**
 * Whether -- and to what degree of confidence -- a stop was actually
 * called at, independent of (but computed from) `actual_arrival`/
 * `actual_departure`/`last_event_type` on [`JourneyStop`]. Exists because
 * those fields alone can no longer safely distinguish, for a genuine
 * booked calling point, "not yet reached" from "the train ran through
 * without calling" -- both now leave `actual_arrival`/`actual_departure`
 * `None` (see `overlay_movement_events`'s own doc comment on its `"PASS"`
 * arm, the fix this type is the planned follow-up to). `apply_stop_status`
 * (below) is the only place this is computed.
 *
 * `Unknown` covers every stop this whole distinction does not apply to at
 * all: an `Origin`/`Terminate` call (no two-sided booked stop to begin
 * with) or an `Intermediate` entry missing a scheduled arrival or
 * departure (a CIF timing point with a blank public time, never a real
 * calling point) -- the exact same `booked_calling_point` gate
 * `overlay_movement_events`'s `"PASS"` arm already uses, so the two can
 * never disagree about which stops this applies to. Whether such a stop
 * was "reached" is still answered by `actual_arrival`/`actual_departure`
 * alone, exactly as before this type existed.
 *
 * Plain `PascalCase` variant names on the wire, no `rename_all` override --
 * matching `schedule_query::CallingPointKind`'s own convention, the field
 * this one sits right next to on every `JourneyStop`
 * (`frontend/lib/types.ts`'s `JourneyStopKind` mirrors it the same way).
 */
export type StopStatus = "Unknown" | "Scheduled" | "Called" | "Skipped";

/**
 * One hourly or six-hourly bucket of sampled stats.
 */
export type SubDailyStats = { bucketStart: string, sampleCycles: number, 
/**
 * The credits the line's data needs (`render::line_attribution`): on
 * the line routes, absent from the operator and network ones.
 */
attribution?: Array<TransitAttribution>, total: number, delayed: number, cancelled: number, skipped: number, avgDelayMinutes: number, delayRate: number, cancellationRate: number, skipRate: number, };

export type Suggestion = { code: string, name: string, 
/**
 * Only on a `?stops=true` station search's bus stops and ferry
 * terminals: `bus` or `ferry`. Absent for a station or operator.
 */
kind?: LocationSuggestionKind, 
/**
 * The stop's parent station, when it has one (same rule as
 * `JourneyStop.parentCrs`).
 */
parentCrs?: string, 
/**
 * Only on a station search result that has no `stations` row: a stop
 * the timetable calls at (a Tyne and Wear Metro stop, an Underground
 * stop, a rail replacement bus stop, a rail platform group): `rail`,
 * `metro`, `underground` or `bus`. Absent for a National Rail station
 * and for an operator. `GET /public/stations/{crs}/board` serves the
 * stop's code.
 */
mode?: StationSearchMode, };

/**
 * The alternatives for one break point, as served and stored.
 */
export type SuggestionSet = { generatedAt: string, 
/**
 * The break's fingerprint when planned (§5.4); empty with no break.
 */
fingerprint: string, 
/**
 * The first leg replaced.
 */
fromLegId: number, fromLegPublicId: string, originCrs: string, originName: string | null, destinationCrs: string, destinationName: string | null, departAfter: string, 
/**
 * The booked arrival at the destination (the compensation baseline's).
 */
bookedArrival: string | null, 
/**
 * The sheet's one-line ticket hint (§17.5).
 */
hint: string | null, 
/**
 * The leg's train, when it is a train leg.
 */
trigger: TriggerTrain | null, 
/**
 * Cards first, then the rest by cost.
 */
suggestions: Array<ReplanSuggestion>, 
/**
 * Set by the route on read: stored suggestions that need a re-plan.
 */
stale: boolean, 
/**
 * What the leg's train had done when `GET .../alternatives` planned
 * these, so the app can word a confirmation for "I missed this train"
 * (DS-534). Facts only: they never refuse a request. `null` on a
 * break's stored suggestions.
 */
leg: AlternativesLegFacts | null, };

/**
 * The body of `409 suggestion_stale`: the coded error, with the break's
 * fresh suggestions.
 */
export type SuggestionStaleResponse = { error: "suggestion_stale", message: string, break: BreakResponse, };

/**
 * One manually-entered template leg on the wire -- shared by
 * `CreateJourneyTemplateRequest::Manual` and `PutJourneyTemplateRequest`.
 * Field-for-field the `window`-mode shape of `journeys::CreateJourneyLegRequest`
 * minus `service_date` (a template leg is date-less) and minus `mode`
 * itself (there's only one leg shape here, no pin/knownTrain equivalent
 * for a template -- see this plan's Judgment Call 2 for why that's fine).
 */
export type TemplateLegRequest = { originCrs: string, destinationCrs: string, departWindow?: TimeWindow, arriveWindow?: TimeWindow, };

/**
 * `journey_templates.default_match_mode` (its CHECK constraint).
 */
export type TemplateMatchMode = "manual" | "auto";

/**
 * A regular journey's target: leave after, or arrive by, a London clock
 * time, on the service date or (`dayOffset` 1) the day after it, as
 * `/Trips/plan`'s `dayOffset`.
 */
export type TemplateTarget = { 
/**
 * `depart_after` or `arrive_by`.
 */
kind: TemplateTargetKind, 
/**
 * `HH:MM` (seconds optional).
 */
time: string, 
/**
 * 0 or 1. Absent means 0.
 */
dayOffset: number, };

/**
 * `journey_templates.target_kind` (its CHECK constraint): a regular
 * journey's target.
 */
export type TemplateTargetKind = "depart_after" | "arrive_by";

/**
 * One arrival as the api serves it.
 */
export type TflArrival = { 
/**
 * `TfL`'s prediction id: stable across refreshes, a list key.
 */
id: string, 
/**
 * `Cockfosters`; `TfL`'s `towards` when it names no destination.
 */
destination: string, expectedArrival: string, 
/**
 * Seconds from the response's `now` to `expectedArrival`, never
 * negative (a train due now is 0).
 */
timeToStationSecs: number, 
/**
 * `Between Holborn and Russell Square`, when `TfL` says.
 */
currentLocation?: string, };

/**
 * The arrivals at one platform of one line.
 */
export type TflArrivalGroup = { lineId: string, lineName: string, 
/**
 * `Westbound - Platform 1`; empty when `TfL` names none.
 */
platformName: string, 
/**
 * `inbound` / `outbound`, when `TfL` says.
 */
direction?: string, 
/**
 * Soonest first, at most [`MAX_PER_GROUP`].
 */
arrivals: Array<TflArrival>, };

/**
 * `GET /public/tfl/stops/{id}/arrivals`.
 */
export type TflStopArrivals = { stopId: string, 
/**
 * When `TfL` was asked (the cache's age shows here).
 */
fetchedAt: string, 
/**
 * By line name, then platform name.
 */
groups: Array<TflArrivalGroup>, };

/**
 * `GET /public/tfl/stops/{id}`.
 */
export type TflStopDetail = { id: string, name: string, modes: Array<string>, lines: Array<TflStopLine>, 
/**
 * The National Rail stations at this stop, best first
 * (`tfl_stops::rail_crs_for_stops`: the termini overrides, the hub
 * crosswalk, then the nearest station within 300 m). Often empty.
 */
railStations: Array<TflStopRailStation>, };

/**
 * `GET /public/tfl/stops/ids`'s body: every Tube, DLR and tram stop id.
 */
export type TflStopIds = { ids: Array<string>, };

/**
 * One line serving a stop.
 */
export type TflStopLine = { 
/**
 * `TfL`'s line id (`victoria`, `dlr`, `tram`).
 */
id: string, 
/**
 * `TfL`'s line name (`Victoria`).
 */
name: string, };

/**
 * A National Rail station at the stop.
 */
export type TflStopRailStation = { crs: string, 
/**
 * `null` when the station has no reference row.
 */
name: string | null, };

/**
 * One stop as the api serves it.
 */
export type TflStopSummary = { 
/**
 * The `NaPTAN` id (`940GZZLUEUS`): what a leg stores.
 */
id: string, 
/**
 * `Euston`.
 */
name: string, 
/**
 * `tube`, `dlr`, `tram`.
 */
modes: Array<string>, lines: Array<TflStopLine>, };

/**
 * Whether a ticket is a single or a return, as far as its free-text
 * `ticket_type` clearly says.
 */
export type TicketKind = "single" | "return" | "unknown";

/**
 * One period, as `GET /preferences/time-away` serves it.
 */
export type TimeAwayPeriod = { id: number, publicId: string, 
/**
 * The first date away (a London date).
 */
startsOn: string, 
/**
 * The last date away, inclusive.
 */
endsOn: string, 
/**
 * The user's own name for it, or `null`.
 */
label: string | null, };

/**
 * `POST`/`PUT /public/preferences/time-away`'s body.
 */
export type TimeAwayRequest = { 
/**
 * The first date away (a London date).
 */
startsOn: string, 
/**
 * The last date away, inclusive.
 */
endsOn: string, 
/**
 * The user's own name for it, up to 60 characters.
 */
label?: string | null, };

/**
 * `POST`/`PUT /public/preferences/time-away`'s response.
 */
export type TimeAwayResponse = { period: TimeAwayPeriod, 
/**
 * Journeys already added for those dates that nobody had touched, now
 * deleted.
 */
deletedJourneyIds: Array<number>, deletedJourneyCount: number, };

/**
 * A reusable, named "after/before" bound pair on a `NaiveTime` --
 * closes a real, named gap
 * (docs/superpowers/specs/2026-09-22-journey-tracking-design.md §0.5,
 * §2.1): every existing before/after pair in this codebase (e.g.
 * `queries::search_schedule_calling_point_departures`'s own
 * `scheduled_from`/`to_time` and `stop_arrival_from`/`stop_arrival_to`
 * parameters, `TrainSearchParams::from`/`to`/`arrival_from`/`arrival_to`)
 * is two sibling `Option<NaiveTime>` fields, duplicated at each layer
 * rather than named once. Used by `CreateJourneyLegRequest::Window`
 * (`crates/api/src/routes/journeys.rs`) for its `departWindow`/
 * `arriveWindow` fields -- the request-body/write side only. The read
 * side (`JourneyLegDetailResponse`, same file) deliberately flattens back
 * to four individual `departAfter`/`departBefore`/`arriveAfter`/
 * `arriveBefore` fields, matching how every other optional time pair in
 * this codebase's existing wire responses is already shaped, rather than
 * introducing a new nested-object convention on the read side too.
 */
export type TimeWindow = { after?: string | null, before?: string | null, };

/**
 * What was left out when a Tube, DLR or tram ride was saved: something it
 * names is well formed but not in the data at the moment.
 */
export type TimetableNotSaved = "network_unavailable" | "line_unknown" | "stop_unknown";

/**
 * One timetabled call of the ride, from boarding to alighting.
 */
export type TimetabledCall = { 
/**
 * The station, in the network's public spelling.
 */
stopId: string, name: string, 
/**
 * The platform's indicator (`To Bury`), when known.
 */
platform: string | null, 
/**
 * `null` at the boarding call.
 */
scheduledArrival: string | null, 
/**
 * `null` at the alighting call.
 */
scheduledDeparture: string | null, };

/**
 * A ride of a timetabled leg, by its scheduled times.
 */
export type TimetabledRide = { departure: string, arrival: string, };

/**
 * `POST /Journeys/irish-train`'s body.
 */
export type TrackIrishTrainRequest = { 
/**
 * The train code, like `A120` (trimmed and upper-cased).
 */
trainCode: string, 
/**
 * The day the train started, `YYYY-MM-DD`: Dublin's today or
 * yesterday.
 */
serviceDate: string, 
/**
 * The live `StationCode` of the board it was tracked from, like
 * `CNLLY`: one the train was seen at. Optional.
 */
fromStation?: string, };

/**
 * `POST /Journeys/irish-train`'s response: the one-leg journey and the
 * tracked train (`GET /Train/{trackingId}`).
 */
export type TrackIrishTrainResponse = { journeyId: number, journeyPublicId: string, trackingId: number, trackingPublicId: string, };

/**
 * Pin-creation payload for `POST /Train/track` (`crates/api/src/routes/train.rs`).
 * Deliberately does NOT include `train_uid` -- per the design doc's
 * Tracking semantics, the pinned service is only ever known by what a
 * departure-board view already has (RDM's ephemeral `serviceID`-adjacent
 * fields), never by a durable train identity at pin time. Resolution to
 * `(train_uid, service_date)` happens later, out of band: api's
 * schedule-first match (`crates/api/src/data/schedule_matching.rs`), or
 * trust-consumer's live TRUST matching (`crates/trust-consumer/src/matching.rs`).
 */
export type TrackPinRequest = { service_date: string, origin_crs: string, scheduled_departure: string, destination_crs?: string | null, operator?: string | null, 
/**
 * CRS codes of scheduled calling points the departure-board row the
 * user picked (`TrackTrainForm.tsx`'s `pickDeparture`) reported as
 * skipped TODAY, per Darwin's own per-calling-point `isCancelled` flag
 * -- a same-shape copy of `StationDeparture.skipped_stations`' own
 * doc comment, carried through this request so the pin's snapshot of
 * that signal survives past the moment the picker's live board result
 * itself expires. `#[serde(default)]` so an older frontend build (or
 * the CIF-picker/manual-entry path, which has no such signal at all)
 * omitting this field entirely still deserializes, as an empty list --
 * "no known skip" -- rather than failing the whole pin. See
 * `data::trains::find_or_create_train_with_schedule_match`'s own doc
 * comment for where this ends up.
 */
skipped_stations: Array<string>, 
/**
 * Same idea as `skipped_stations` immediately above, for Darwin's
 * platform signal instead of its skip signal: the CURRENT platform the
 * picked departure-board row reported (`DepartureRow.platform`),
 * carried through so the journey page can show the origin calling
 * point's platform once a `trains` row exists. See
 * `StationDeparture.platform`'s own doc comment for why this is only
 * ever "current", never a distinct "planned" value from Darwin's own
 * API.
 */
platform?: string | null, 
/**
 * The EARLIEST platform this poller process had observed for the
 * picked row's service at pin time (`DepartureRow.plannedPlatform`),
 * carried through the same way. See
 * `StationDeparture.planned_platform`'s own doc comment.
 */
planned_platform?: string | null, };

export type TrackPinResponse = { trackingId: number, trackingPublicId: string, resolutionStatus: ResolutionStatus, 
/**
 * The one-leg journey the pin now belongs to (DS-124). Additive
 * (2026-10-22).
 */
journeyId: number, journeyPublicId: string, };

/**
 * A user's own tracked-train list, lighter than `TrackedTrainState`
 * (Decision 1 of the design spec) -- excludes live movement detail
 * (`train_id`, `last_reported_location`, `last_event_type`,
 * `next_calling_point`, `eta_next`, `eta_source`), which belongs on the
 * single-train detail page, not a multi-row list. `pin_scheduled_departure`
 * is new here -- no other existing route selects it (Finding 4 of the
 * design spec). Lives API-crate-side only, same as `TrackedTrainState`/
 * `TrackedTrainTicket` -- never sent between Rust services, only
 * serialized to JSON for the frontend.
 */
export type TrackedTrainListItem = { id: number, publicId: string, serviceDate: string, 
/**
 * `Option`, not `String` -- see `TrackedTrainState::pin_origin_crs`'s
 * own doc comment for the full reasoning. `GET /Train/mine` returns
 * EVERY one of a user's subscriptions, so a single NR-primary
 * subscription with no schedule data yet used to fail the whole list
 * request, not merely omit itself from it.
 */
pinOriginCrs: string | null, pinDestinationCrs: string | null, 
/**
 * See `TrackedTrainState::pin_origin_name`'s doc comment -- same
 * `LEFT JOIN stations` mechanism, same `None`-means-no-reference-row
 * contract.
 */
pinOriginName: string | null, pinDestinationName: string | null, 
/**
 * `Option` for the same reason as `pin_origin_crs` directly above --
 * the two columns were relaxed together by
 * `20260906130000_nullable_pin_columns.sql` and are written (or not)
 * together by `create_subscription_for_train`.
 */
pinScheduledDeparture: string | null, resolutionStatus: ResolutionStatus, trainUid: string | null, status: JourneyStatus | null, 
/**
 * The delay at the passenger's own stop, against the PUBLIC timetable
 * (`data::stop_delay`, design doc §9 decision 2): see `TrackedTrainState::delay_minutes`. `None` until
 * known.
 */
delayMinutes: number | null, 
/**
 * What `delay_minutes` was measured against (`public`, `publicSchedule`
 * or `working`, see `common::public_delay::DelayBasis`); `None` exactly
 * when `delay_minutes` is.
 */
delayBasis: DelayBasis | null, 
/**
 * `true` while `delay_minutes` is a forecast (the train has not reported
 * at that stop yet).
 */
delayProvisional: boolean, trackedAt: string, customName: string | null, 
/**
 * See `TrackedTrainState::shared_group_count`'s doc comment -- same
 * correlated-subquery mechanism, same reason (letting
 * `/train/[uid]/[date]`'s tracking overlay, which reads this list
 * rather than `GET /Train/{trackingId}`, warn on delete too).
 */
sharedGroupCount: number, 
/**
 * See `TrackedTrainState::tracking_phase`.
 */
trackingPhase: TrackingPhase | null, 
/**
 * See `TrackedTrainState::first_report_expected_at`.
 */
firstReportExpectedAt: string | null, 
/**
 * The caller's journeys this train belongs to, ascending; empty for a
 * train tracked on its own. A journey counts when ANY of its legs (not
 * just the current one) is bound to this subscription, or to another of
 * the caller's subscriptions on the same physical train (`trains_id`):
 * a pin tracked separately that later resolved to a journey leg's train
 * is the same service, shown once, under the journey. `/track/mine`
 * folds these rows into their journey instead of listing them as
 * standalone tracked trains. Additive (2026-10-20).
 */
journeyIds: Array<number>, journeyPublicIds: Array<string>, 
/**
 * Of `journey_ids`, the train's own journeys: the caller's one-leg
 * journeys whose leg is bound to this subscription itself. "Stop
 * tracking" (`DELETE /Train/{trackingId}`) deletes these; a train in
 * any other of `journey_ids` stays tracked there (DS-124). Additive
 * (2026-10-22).
 */
singleLegJourneyIds: Array<number>, singleLegJourneyPublicIds: Array<string>, 
/**
 * Whether the train is over, by the rule that splits this list's
 * travel order (`travel_order`): `completed`, or it has actually
 * reached its destination. Rows come still-to-come first, so the first
 * `true` is where past trains begin. Additive (2026-10-21).
 */
travelled: boolean, 
/**
 * The list's sort key (DS-178): the departure `pinScheduledDeparture`
 * serves, else the London start of `serviceDate`, so a client merging
 * these rows with `GET /Journeys/mine`'s (whose `departsAt` is the
 * same kind of key) can place them. Additive (2026-10-26).
 */
departsAt: string, 
/**
 * The train's compact cancellation (`data::cancellation`'s list
 * form): full or partial, where it now starts or terminates, and why.
 * `null` when no part of its run is cancelled. Additive (2026-10-27).
 */
cancellation: CancellationSummary | null, 
/**
 * See `TrackedTrainState::irish_train`. Additive (2026-11-06).
 */
irishTrain: IrishTrain | null, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * The public read-model for a tracked train, returned directly as JSON by
 * `crates/api/src/routes/train.rs`'s `GET /Train/{trackingId}` (via
 * `get_by_tracking_id` below). Unlike `TrackedTrainRow`/`TrackedTrainRef`
 * above (poller-facing, private), this never leaks the raw `user_id`
 * column -- see Task 5's brief for why that read deliberately stays
 * public/unscoped despite `tracked_trains` having a real owner.
 *
 * This module used to have a second `TRACKED_TRAIN_STATE_SELECT` reader,
 * `get_by_uid_and_date`, keyed only on `(train_uid, service_date)` with no
 * `user_id` filter at all. `GET /Train/by-uid/{uid}/{date}` stopped calling
 * it as of Task 19 (it reads `trains::get_public_train_state` instead),
 * which left it with zero callers anywhere in the workspace -- confirmed
 * again by the 19-pass Signal Box Audit's trains-area Low finding. Unlike
 * `get_by_tracking_id`, that query could match more than one
 * `train_subscriptions` row (multiple users can each pin the same
 * `train_uid`/`service_date`), so `fetch_optional` would return whichever
 * one row Postgres happened to pick -- silently handing back that OTHER
 * user's `custom_name`/`shared_group_count` (both genuinely per-user,
 * despite this struct never exposing `user_id` itself) to whatever caller
 * eventually got reconnected to it. Deleted outright rather than fixed,
 * since dead code carrying a latent cross-user leak serves no purpose
 * sitting around waiting to be reconnected.
 */
export type TrackedTrainState = { id: number, publicId: string, serviceDate: string, 
/**
 * `Option`, not `String`. `20260906130000_nullable_pin_columns.sql`
 * dropped this column's `NOT NULL`, and
 * `create_subscription_for_train` (the NR-primary path behind
 * `POST /Train/by-uid/{uid}/{date}/track`) sources it via
 * `INSERT ... SELECT` from the linked `trains` row -- which leaves it
 * `NULL` whenever that row has no schedule data yet. That is the
 * DEFAULT outcome of the new endpoint, not an edge case, so decoding
 * this as a bare `String` made `GET /Train/{trackingId}` fail outright
 * ("unexpected null; try decoding as an Option") for exactly the
 * subscriptions this whole redesign exists to create. See
 * `get_by_tracking_id_returns_a_row_with_null_pins_for_an_nr_primary_subscription`.
 *
 * Read as `COALESCE(pin, trains.origin_crs)` (likewise the destination
 * and `pin_scheduled_departure`): the stored pin is a snapshot taken
 * when the subscription was created, and nothing rewrites it once the
 * shared `trains` row learns its timetable moments later. Without the
 * fallback every train tracked by UID or picked for a journey leg kept
 * a `NULL` origin for good and the home page and journey view labelled
 * it "Unknown station" (DS-111). A pin the user chose still wins.
 */
pinOriginCrs: string | null, pinDestinationCrs: string | null, 
/**
 * `None` whenever the `LEFT JOIN` below found no `stations` row for
 * `pin_origin_crs` (an unrecognised code, or reference data that
 * hasn't caught up) -- see Decision 3 of the plan this join
 * implements. Every frontend consumer must fall back to the bare CRS
 * code rather than assume this is always present.
 */
pinOriginName: string | null, pinDestinationName: string | null, resolutionStatus: ResolutionStatus, trainUid: string | null, trainId: string | null, 
/**
 * The matched schedule's own terminus CRS (Decision 3 step 4 of
 * docs/superpowers/specs/2026-09-05-schedule-first-train-tracking-design.md),
 * `None` until schedule-matched (or if the terminus TIPLOC never
 * resolved to a CRS -- see `schedule_matching::attempt_schedule_match`).
 */
scheduleDestinationCrs: string | null, 
/**
 * See `pin_origin_name`'s own doc comment -- same
 * `LEFT JOIN stations` mechanism, joined on `schedule_destination_crs`.
 */
scheduleDestinationName: string | null, 
/**
 * Opaque JSONB relay of the matched entry's calling points, already
 * camelCase-shaped at write time
 * (`schedule_matching::ScheduleCallingPointDto`) -- this crate does
 * not deserialize it again on the way out.
 */
scheduleCallingPoints: JsonValue | null, status: JourneyStatus | null, lastReportedLocation: string | null, lastEventType: string | null, 
/**
 * The delay at the passenger's own stop, against the PUBLIC timetable
 * (`data::stop_delay`, design doc §9 decision 2): the pin destination, measured once the train has reported there and forecast before then. `None` until
 * known.
 */
delayMinutes: number | null, 
/**
 * What `delay_minutes` was measured against (`public`, `publicSchedule`
 * or `working`, see `common::public_delay::DelayBasis`); `None` exactly
 * when `delay_minutes` is.
 */
delayBasis: DelayBasis | null, 
/**
 * `true` while `delay_minutes` is a forecast (the train has not reported
 * at that stop yet).
 */
delayProvisional: boolean, nextCallingPoint: string | null, etaNext: string | null, etaSource: EtaSource | null, customName: string | null, 
/**
 * How many groups (`crate::data::groups`) this subscription is
 * currently shared into, via `group_trains.train_subscription_id` --
 * `0` if it isn't shared anywhere. Read via a correlated `COUNT(*)`
 * subquery directly in `TRACKED_TRAIN_STATE_SELECT` below, the same
 * "attach a count to the row that owns it" shape
 * `groups::GroupSummary`/`groups::GroupDetail` already use for their
 * own `member_count` (`SELECT ... (SELECT COUNT(*) FROM group_members
 * gm2 WHERE gm2.group_id = g.id) AS member_count ...`) -- deliberately
 * NOT a separate `count_groups_containing_train` query invoked per row
 * from a route handler, which would turn `GET /Train/mine` (a
 * potentially-many-row list) into an N+1. Exists so the frontend's
 * delete-confirmation modal (`DeleteTrainButton`) can warn "this train
 * is shared in N group(s)" without a second round-trip.
 *
 * Since DS-124 a train is shared through its own journey
 * (`group_journeys` on a one-leg journey bound to this subscription)
 * as well as through a remaining `group_trains` row: this counts the
 * distinct groups across both ([`shared_group_count_sql!`]).
 */
sharedGroupCount: number, 
/**
 * The caller's journeys this train belongs to (any leg), and of
 * those, the train's own: one-leg journeys whose leg is bound to this
 * subscription, which "Stop tracking" deletes (DS-124). Filled only by
 * the owner's `GET /Train/{trackingId}` (`attach_journey_ids`), never
 * on a journey's or a group's view of the train, which must not show
 * the owner's other journeys; absent from the JSON otherwise.
 * Additive (2026-10-22).
 */
journeyIds?: Array<number>, journeyPublicIds?: Array<string>, 
/**
 * See `journey_ids`.
 */
singleLegJourneyIds?: Array<number>, singleLegJourneyPublicIds?: Array<string>, 
/**
 * Whether this subscription's delay, cancellation and skipped-stop
 * pushes are on (`train_subscriptions.notifications_enabled`, set by
 * `PATCH /Train/{trackingId}`). Owner's view only, like `journey_ids`;
 * absent from the JSON otherwise. Additive (2026-10-23).
 */
notificationsEnabled?: boolean, 
/**
 * The merged scheduled-timetable + live-overlay stop list -- `None`
 * until `train_uid` is known, or if neither backing source has
 * anything for this train (see
 * docs/superpowers/specs/2026-09-08-journey-timetable-overlay-design.md
 * §1). Populated by `routes::train`'s handlers AFTER this struct is
 * read from the DB (same "read row, then overlay a computed field"
 * pattern `blend_darwin_eta` already uses for `eta_next`/`eta_source`
 * on this same struct) -- never selected directly by
 * `TRACKED_TRAIN_STATE_SELECT`, hence `#[sqlx(skip)]`. NOT
 * `#[sqlx(default)]`: the derived `FromRow` impl still emits a
 * `try_get::<#ty, _>(..)` call for a `#[sqlx(default)]` field and only
 * swallows the resulting `ColumnNotFound` error at runtime, so it
 * still requires `JourneyStop: sqlx::Type<Postgres> +
 * sqlx::Decode<Postgres>` at compile time -- a bound this
 * never-decoded, pure computed/serialization type deliberately
 * doesn't satisfy. `#[sqlx(skip)]` instead emits a bare
 * `Default::default()` with no such bound, which is what "this column
 * is never in the SELECT" actually needs.
 */
journeyStops: Array<JourneyStop> | null, 
/**
 * Server-side replacement for the frontend's old client-only "may have
 * finished" heuristic -- `true` once now is more than 15 minutes past
 * the ESTIMATED arrival at `journey_stops`'s final calling point (see
 * `journey::may_have_arrived`). Populated the same "read row, then
 * overlay a computed field" way as `journey_stops` itself, by
 * `routes::train::attach_journey_stops`, hence `#[sqlx(skip)]` here
 * too -- defaults to `false` (never a stale true) whenever there are
 * no `journey_stops` to compute it from at all (pending/unresolved, or
 * neither backing schedule source had anything).
 */
mayHaveArrived: boolean, 
/**
 * A predicted late start from the incoming train (DS-127,
 * `ds_store::trains::predicted_start`), served as `predictedStart`:
 * `null` unless the train has no TRUST report yet, is within 3 hours
 * of departure, has a previous working whose delay the booked
 * turnaround cannot absorb, and the origin's board shows no time of
 * its own. Filled by `routes::train::attach_journey_stops(_public)`.
 */
predictedStart: PredictedStart | null, 
/**
 * The operating company's ATOC code (for example `"SW"`), from the CIF
 * schedule. Serialized as `operatorCode`. Filled after the read by
 * `data::train_operator`, hence `#[sqlx(skip)]`. `None` when no single
 * code is known; see that module's doc for when that happens.
 */
operatorCode: string | null, 
/**
 * The `tocs` display name for `operator_code` (for example
 * `"South Western Railway"`). Serialized as `operatorName`. `None` when
 * `operator_code` is `None` or the code has no `tocs` row.
 */
operatorName: string | null, 
/**
 * Whether the train is cancelled: `status == "cancelled"`. Filled
 * after the read by `data::train_reasons`, like every field below.
 */
cancelled: boolean, 
/**
 * The TRUST cancellation reason code (e.g. `"TG"`), only while
 * `cancelled` is true.
 */
cancelReasonCode: string | null, 
/**
 * `cancel_reason_code`'s delay attribution glossary text (e.g.
 * `"Driver"`). `None` for a code the glossary lacks or a system code
 * (`PD`, `ZW`). There is no delay-reason equivalent: TRUST carries none.
 */
cancelReason: string | null, 
/**
 * The TRUST change-of-origin reason code, when the train's origin was
 * changed.
 */
changeOfOriginReasonCode: string | null, 
/**
 * Its glossary text, under the same rules as `cancel_reason`.
 */
changeOfOriginReason: string | null, 
/**
 * What part of the run is cancelled and why (DS-181): full or partial,
 * the cancelled sections, terminated short or started short, and the
 * best reason with its source. `null` when nothing is cancelled,
 * including after a reinstatement. Filled with the fields above; see
 * `data::cancellation`. The older `cancelled`/`cancelReason*` fields
 * stay for compatibility.
 */
cancellation: Cancellation | null, 
/**
 * Planned, waiting for its first report, live, not in the timetable
 * or timetable-only (`data::tracking_phase`, spec 2026-10-20 §4.3).
 * Filled after the read by `tracking_phase::attach`; `None` (`null`)
 * when that lookup did not run or failed, which reads as today's
 * display.
 */
trackingPhase: TrackingPhase | null, 
/**
 * When Network Rail's first report is (or was) expected: the
 * Activation before it is activated, the origin departure after.
 * `None` once live, or when the origin departure is unknown.
 */
firstReportExpectedAt: string | null, 
/**
 * Set for an Iarnród Éireann train (an `ie:` uid): its code and
 * service date, for the Irish train page. `null` for every GB train.
 * Filled after the read by `data::irish_trains::attach`. Additive
 * (2026-11-06).
 */
irishTrain: IrishTrain | null, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * The traveller-facing phase of a tracked train (spec §4.3), evaluated in
 * declaration order.
 */
export type TrackingPhase = "timetableOnly" | "live" | "noTimetable" | "planned" | "awaitingReport";

/**
 * One row of `GET /public/trains/arrivals`: the search's row plus the
 * arrival at the station. For a train terminating there, `scheduled`,
 * `publicDeparture` and `workingDeparture` are `null` (there is no
 * departure onward) and `dayOffset` is absent.
 */
export type TrainArrivalResult = { 
/**
 * `"HH:MM"`, the public arrival, else the working one.
 */
arrival: string, arrivalDayOffset: number, terminates: boolean, 
/**
 * The row's service date: the searched date, or with
 * `across_midnight` the day before.
 */
serviceDate: string, originName: string | null, live: LineTrainSummaryLive | null, 
/**
 * Days after `serviceDate` that `scheduled` falls on. Absent for a
 * train terminating at an arrivals board's station.
 */
dayOffset?: number, 
/**
 * `workingDeparture`'s day offset (the search only).
 */
workingDayOffset?: number, 
/**
 * The search with `stops_at`: the arrival there (public, `HH:MM`),
 * its day offset, and the same for the working arrival. `null`
 * together when the call has no such time.
 */
stopsAtArrival?: string | null, stopsAtArrivalDayOffset?: number | null, stopsAtWorkingArrival?: string | null, stopsAtWorkingArrivalDayOffset?: number | null, 
/**
 * `null` only for a stored row without one, which `schedule-reference`
 * never writes: typed as always set.
 */
uid: string, scheduled: string | null, 
/**
 * The CRS of the station the call is at: the station asked for, or
 * on a platform group's search (St Pancras `STP`, Paddington `PAD`)
 * the member the train calls at (`SPL`, `SPX`, `PDX`).
 */
stationCrs: string, 
/**
 * A short label for a member's calls on its group's search
 * ("Eurostar", "Crossrail platforms", "High level"), read from the
 * member's name; `null` for the group's own calls, on a station that
 * is not a group's, and for a member whose name says nothing to tell
 * it apart (then `stationCrs` is all there is).
 */
stationLabel: string | null, originCrs: string | null, destinationCrs: string | null, destinationName: string | null, destinationArrival: string | null, destinationArrivalDayOffset: number, publicDeparture: string | null, publicDestinationArrival: string | null, workingDeparture: string | null, workingDestinationArrival: string | null, 
/**
 * The operator's ATOC code.
 */
operator: string | null, 
/**
 * The CIF Train Identity (headcode, e.g. `1S00`).
 */
identity: string | null, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * `GET /public/trains/arrivals`'s body.
 */
export type TrainArrivalsPage = { results: Array<TrainArrivalResult>, nextCursor: string | null, serviceDate: string, window: TrainArrivalsWindow, provisional: boolean, provisionalFrom: string, };

/**
 * The arrivals board's `window` as applied: `to` is `null` when
 * unbounded.
 */
export type TrainArrivalsWindow = { from: WindowBound, to: WindowBound | null, };

/**
 * What the journey routes say about where a train leg's detail comes from
 * (`trainDetail`).
 */
export type TrainDetail = "live" | "snapshot" | "unavailable";

/**
 * `GET /public/trains/by-headcode`'s body.
 */
export type TrainHeadcodePage = { results: Array<TrainSearchResult>, serviceDate: string, provisional: boolean, provisionalFrom: string, };

/**
 * One of `journey_train_records.missing` (its CHECK constraint).
 */
export type TrainRecordGap = "timetable" | "actual_times" | "forecasts" | "platforms" | "reasons";

/**
 * `journey_train_records.provenance` (its CHECK constraint).
 */
export type TrainRecordProvenance = "recorded" | "rebuilt";

/**
 * One of `journey_train_records.sources` (its CHECK constraint).
 */
export type TrainRecordSource = "trust" | "darwin" | "timetable" | "archive";

/**
 * `journey_train_records.state` (its CHECK constraint).
 */
export type TrainRecordState = "following" | "final" | "not_kept";

/**
 * `GET /public/trains/resolve`'s 200 body: the live board row's train, as
 * `GET /Train/by-uid/{uid}/{date}` (`href`) keys it.
 */
export type TrainResolveResult = { href: string, trainUid: string, serviceDate: string, matchedOn: ResolveMatchedOn, };

/**
 * `GET /public/trains/search/dates`'s body.
 */
export type TrainSearchDates = { from: string, to: string, publishedFrom: string | null, publishedTo: string | null, provisionalFrom: string, };

/**
 * An operator the search's `operator` can name; `name` is `null` for a
 * code neither `tocs` nor `operator-names.csv` names.
 */
export type TrainSearchOperator = { code: string, name: string | null, };

/**
 * `GET /public/trains/search/operators`'s body.
 */
export type TrainSearchOperators = { operators: Array<TrainSearchOperator>, };

/**
 * `GET /public/trains/search`'s body.
 */
export type TrainSearchPage = { results: Array<TrainSearchResult>, nextCursor: string | null, serviceDate: string, window: TrainSearchWindow, acrossMidnight: boolean, serviceDates: Array<string>, provisional: boolean, provisionalFrom: string, };

/**
 * One row of the train search, arrivals and headcode boards
 * (`routes::trains`): the calling-point departure and what every board
 * adds to it. The board-specific fields are absent elsewhere.
 */
export type TrainSearchResult = { 
/**
 * The row's service date: the searched date, or with
 * `across_midnight` the day before.
 */
serviceDate: string, originName: string | null, live: LineTrainSummaryLive | null, 
/**
 * Days after `serviceDate` that `scheduled` falls on. Absent for a
 * train terminating at an arrivals board's station.
 */
dayOffset?: number, 
/**
 * `workingDeparture`'s day offset (the search only).
 */
workingDayOffset?: number, 
/**
 * The search with `stops_at`: the arrival there (public, `HH:MM`),
 * its day offset, and the same for the working arrival. `null`
 * together when the call has no such time.
 */
stopsAtArrival?: string | null, stopsAtArrivalDayOffset?: number | null, stopsAtWorkingArrival?: string | null, stopsAtWorkingArrivalDayOffset?: number | null, 
/**
 * `null` only for a stored row without one, which `schedule-reference`
 * never writes: typed as always set.
 */
uid: string, scheduled: string | null, 
/**
 * The CRS of the station the call is at: the station asked for, or
 * on a platform group's search (St Pancras `STP`, Paddington `PAD`)
 * the member the train calls at (`SPL`, `SPX`, `PDX`).
 */
stationCrs: string, 
/**
 * A short label for a member's calls on its group's search
 * ("Eurostar", "Crossrail platforms", "High level"), read from the
 * member's name; `null` for the group's own calls, on a station that
 * is not a group's, and for a member whose name says nothing to tell
 * it apart (then `stationCrs` is all there is).
 */
stationLabel: string | null, originCrs: string | null, destinationCrs: string | null, destinationName: string | null, destinationArrival: string | null, destinationArrivalDayOffset: number, publicDeparture: string | null, publicDestinationArrival: string | null, workingDeparture: string | null, workingDestinationArrival: string | null, 
/**
 * The operator's ATOC code.
 */
operator: string | null, 
/**
 * The CIF Train Identity (headcode, e.g. `1S00`).
 */
identity: string | null, serviceMode: ServiceMode, liveTracking: boolean, };

/**
 * The search's `window`: `from`/`to` bound the departure from `station`,
 * `arrivalFrom`/`arrivalTo` the arrival at `stops_at`; `null` where
 * unbounded.
 */
export type TrainSearchWindow = { from: WindowBound, to: WindowBound | null, arrivalFrom: WindowBound | null, arrivalTo: WindowBound | null, };

/**
 * The body of a successful transfer.
 */
export type TransferOwnershipResponse = { 
/**
 * The new owner's opaque id in this group.
 */
ownerMemberId: string, 
/**
 * The caller's own opaque id in this group.
 */
memberId: string, 
/**
 * The caller's role now: always `member`.
 */
role: GroupRole, };

/**
 * A line a situation changes the status of, and to what.
 */
export type TransitAffectedLine = { 
/**
 * The public id (`metrolink:blue`).
 */
id: string, name: string, 
/**
 * A `common::Severity` number.
 */
severity: number, description: string, };

/**
 * The licence notice a network's data needs (spec §12.3).
 */
export type TransitAttribution = { 
/**
 * SPDX-style id (`OGL-UK-3.0`).
 */
licence: string, text: string, };

/**
 * `GET /public/transit/{network}/stops/{stop}/departures`'s body.
 */
export type TransitBoard = { date: string, departures: Array<TransitDeparture>, 
/**
 * Pass back as `cursor` for the next page.
 */
nextCursor: string | null, 
/**
 * The date is outside the stored horizon: no rows, not "no service".
 */
outsideHorizon: boolean, realtime: false, kind: "scheduled", };

/**
 * One scheduled departure.
 */
export type TransitDeparture = { 
/**
 * London local time, RFC 3339 with its offset.
 */
scheduledDeparture: string, tripId: string, 
/**
 * `None` for a replacement bus.
 */
line: TransitLine | null, destination: string, platformId: string, platform: string | null, replacementBus: boolean, };

/**
 * A pattern's direction: `transit_patterns.direction` (its CHECK
 * constraint).
 */
export type TransitDirection = "outbound" | "inbound";

/**
 * One direction's frequency summary, at its busiest station.
 */
export type TransitDirectionFrequency = { 
/**
 * `outbound` or `inbound`.
 */
direction: TransitDirection, 
/**
 * The station measured: the direction's with the most departures.
 */
station: TransitStationRef, 
/**
 * `HH:MM` London time: the first and last departure from it.
 */
first: string, last: string, bands: Array<TransitFrequencyBand>, };

/**
 * One band of a direction's frequency summary.
 */
export type TransitFrequencyBand = { 
/**
 * `early`, `morning-peak`, `daytime`, `evening-peak`, `evening`,
 * `late`.
 */
band: FrequencyBandName, 
/**
 * `HH:MM`, its start and end (`24:00` style ends are `00:00`).
 */
from: string, to: string, 
/**
 * Departures in the band from the station.
 */
departures: number, 
/**
 * The shortest and longest gap in whole minutes between one departure
 * in the band and the next; `None` with fewer than two.
 */
minGapMinutes: number | null, maxGapMinutes: number | null, };

/**
 * A `transit` leg's TypeScript, named `TransitLeg`: `TransitLeg`'s own
 * derive takes its name from its tag value, `transit`.
 */
export type TransitLeg = { "kind": "transit", network: string, serviceMode: TransitServiceMode, liveTracking: boolean, realtime: boolean, serviceDate: string, scheduledDeparture: string, scheduledArrival: string, departureDayOffset: number, arrivalDayOffset: number, line: TransitLegLine | null, headsign: string | null, originCrs: string | null, destinationCrs: string | null, originStop: TransitLegStop, destinationStop: TransitLegStop, 
/**
 * The median gap between departures of the same line and direction
 * from the boarding platform in the hour around this one; absent with
 * fewer than three ([`headway_minutes`]).
 */
headwayMinutes?: number, notices: Array<TransitLegNotice>, };

/**
 * A transit leg's `line`: `null` for a replacement bus.
 */
export type TransitLegLine = { 
/**
 * The public id, `metrolink:blue`.
 */
id: string, name: string, colour: string | null, };

/**
 * A notice on a transit leg (spec §7.3): a current disruption on its line.
 */
export type TransitLegNotice = { 
/**
 * `disruption`.
 */
kind: string, lineId: string, 
/**
 * A `common::Severity` number.
 */
severity: number, 
/**
 * The severity's name (`Minor Delays`).
 */
description: string, 
/**
 * "Disruption reported on the Blue Line".
 */
message: string, 
/**
 * The situation's text.
 */
reason: string, 
/**
 * The situation behind it, for its page (`/transit/{network}/incidents/{id}`);
 * absent for a status from `TfL`, whose line page has the detail
 * (additive, DS-237).
 */
situationId?: string, };

/**
 * A transit leg's `originStop` or `destinationStop`.
 */
export type TransitLegStop = { 
/**
 * The station, in the network's public spelling.
 */
id: string, name: string, 
/**
 * The platform's indicator (`To Bury`), when known.
 */
platform: string | null, };

/**
 * A line.
 */
export type TransitLine = { 
/**
 * The public id, `<network>:<line>`.
 */
id: string, 
/**
 * The local id, the route's path segment.
 */
lineId: string, name: string, colour: string | null, 
/**
 * The line's own mode (`tube`, `dlr`, `tram`), else its network's
 * (the `TfL` design §6).
 */
mode: string, 
/**
 * The `line_status` id its status is read from, and that a pin of it
 * stores: its own public id, or for a network whose status is `TfL`'s
 * (`common::transit::status_from_tfl`) `TfL`'s line (`tfl-victoria`).
 */
statusLineId: string, };

/**
 * One branch of a line: a run of stations that at least
 * [`BRANCH_MIN_SHARE_PERCENT`] of a direction's trips make (a trip making
 * part of a longer run counts for the longer one).
 */
export type TransitLineBranch = { 
/**
 * `<direction>-<n>`, stable for a feed version: the timetable's
 * `branch`.
 */
id: string, 
/**
 * `outbound` or `inbound`.
 */
direction: TransitDirection, 
/**
 * `Edgware to Morden`, with `via <station>` when two branches share
 * their ends.
 */
name: string, stations: Array<TransitStationRef>, 
/**
 * Its share of the direction's trips, whole percent.
 */
sharePercent: number, };

/**
 * `GET /public/transit/{network}/lines/{line}`'s body.
 */
export type TransitLineDetail = { status: TransitLineStatus, situations: TransitSituations, frequency: TransitLineFrequency | null, statusSource: TransitStatusSource, directions: Array<TransitLineDirection>, 
/**
 * The line's branches (the `TfL` design §8.3): the station runs its
 * trips make, each direction's in order of their share of its trips.
 */
branches: Array<TransitLineBranch>, 
/**
 * The public id, `<network>:<line>`.
 */
id: string, 
/**
 * The local id, the route's path segment.
 */
lineId: string, name: string, colour: string | null, 
/**
 * The line's own mode (`tube`, `dlr`, `tram`), else its network's
 * (the `TfL` design §6).
 */
mode: string, 
/**
 * The `line_status` id its status is read from, and that a pin of it
 * stores: its own public id, or for a network whose status is `TfL`'s
 * (`common::transit::status_from_tfl`) `TfL`'s line (`tfl-victoria`).
 */
statusLineId: string, };

/**
 * One direction of a line, its stations in order.
 */
export type TransitLineDirection = { 
/**
 * `outbound` or `inbound`.
 */
direction: TransitDirection, headsign: string | null, stations: Array<TransitStationRef>, };

/**
 * A line's frequency summary for a date.
 */
export type TransitLineFrequency = { date: string, directions: Array<TransitDirectionFrequency>, 
/**
 * The date is outside the timetable's horizon (no directions).
 */
outsideHorizon: boolean, };

/**
 * A line's status as the api shows it.
 */
export type TransitLineStatus = { state: TransitStatusState, 
/**
 * The situations marker.
 */
asOf: string | null, 
/**
 * Worst first; the first is the headline. Empty unless `current`.
 */
statuses: Array<TransitStatusEntry>, 
/**
 * Empty unless `current`.
 */
upcoming: Array<TransitUpcomingEntry>, };

/**
 * `GET /public/transit/{network}/lines/{line}/timetable`'s body.
 */
export type TransitLineTimetable = { date: string, direction: TransitDirection, 
/**
 * The branch shown (`LineBranch::id`), when one was asked for and is
 * the direction's: its stations are the rows, and only trips that
 * stay on it are listed.
 */
branch: string | null, stations: Array<TransitStationRef>, trips: Array<TransitTimetableTrip>, outsideHorizon: boolean, realtime: false, kind: "scheduled", };

/**
 * How a transit stop links to a rail station: `transit_rail_links.kind`
 * (its CHECK constraint).
 */
export type TransitLinkKind = "interchange" | "nearby";

/**
 * An untracked leg's `transit_mode`: `data::journeys::TRANSIT_MODES`,
 * checked on every write.
 */
export type TransitMode = "tube" | "dlr" | "bus" | "tram" | "metro" | "rail" | "walk" | "transfer" | "ferry" | "taxi" | "cycle" | "other";

/**
 * A National Rail catalogue line a `TfL` network page links to.
 */
export type TransitNationalRailLine = { id: string, name: string, };

/**
 * One network of [`TransitNetworksResponse`].
 */
export type TransitNetwork = { 
/**
 * Whether `/Trips/plan` plans with the network; absent while no
 * network is planned with.
 */
tripPlanning?: boolean, id: string, name: string, mode: string, attribution: TransitAttribution, feedVersion: string, horizonFrom: string | null, horizonTo: string | null, 
/**
 * The timetable's freshness marker (its last applied commit).
 */
timetableAsOf: string | null, 
/**
 * The situations' marker (batch 4; `None` until then).
 */
situationsAsOf: string | null, };

/**
 * `GET /public/transit/{network}`'s body.
 */
export type TransitNetworkDetail = { 
/**
 * The `TfL` network's lines that are National Rail catalogue lines
 * here (the `TfL` design §8.2); absent on other networks.
 */
nationalRailLines?: Array<TransitNationalRailLine>, lines: Array<TransitNetworkLine>, status: TransitStatusAsOf, statusSource: TransitStatusSource, id: string, name: string, mode: string, attribution: TransitAttribution, feedVersion: string, horizonFrom: string | null, horizonTo: string | null, 
/**
 * The timetable's freshness marker (its last applied commit).
 */
timetableAsOf: string | null, 
/**
 * The situations' marker (batch 4; `None` until then).
 */
situationsAsOf: string | null, };

/**
 * A line of [`TransitNetworkDetailResponse`], with its status.
 */
export type TransitNetworkLine = { status: TransitLineStatus, 
/**
 * The public id, `<network>:<line>`.
 */
id: string, 
/**
 * The local id, the route's path segment.
 */
lineId: string, name: string, colour: string | null, 
/**
 * The line's own mode (`tube`, `dlr`, `tram`), else its network's
 * (the `TfL` design §6).
 */
mode: string, 
/**
 * The `line_status` id its status is read from, and that a pin of it
 * stores: its own public id, or for a network whose status is `TfL`'s
 * (`common::transit::status_from_tfl`) `TfL`'s line (`tfl-victoria`).
 */
statusLineId: string, };

/**
 * `GET /public/transit/networks`'s body.
 */
export type TransitNetworksResponse = { networks: Array<TransitNetwork>, };

/**
 * A time window; `end: None` is open-ended.
 */
export type TransitPeriod = { start: string, end: string | null, };

/**
 * One of `GET /Trips/plan`'s `transitNotices` (spec §7.3): a network left
 * out of the plan.
 */
export type TransitPlanNotice = { network: string, 
/**
 * Always `noTimetable` so far.
 */
reason: string, message: string, };

/**
 * A platform of a station.
 */
export type TransitPlatform = { id: string, indicator: string | null, };

/**
 * A link to a National Rail station.
 */
export type TransitRailLink = { crs: string, tiploc: string, 
/**
 * `interchange` or `nearby`.
 */
kind: TransitLinkKind, note: string | null, 
/**
 * The National Rail station's name (`Manchester Piccadilly`), when
 * the station list has the CRS.
 */
stationName: string | null, };

/**
 * `GET /public/transit/rail-links`'s body: the transit stops linked to a
 * station.
 */
export type TransitRailLinksResponse = { links: Array<TransitStationLink>, };

/**
 * A transit leg's `serviceMode`.
 */
export type TransitServiceMode = "tram" | "replacementBus" | "tube" | "dlr";

/**
 * A situation as the api shows it.
 */
export type TransitSituation = { id: string, summary: string, 
/**
 * Plain text, as published; a client must render it as text.
 */
description: string | null, infoUrl: string | null, planned: boolean, reason: string | null, 
/**
 * `line`, `stop` or `network`.
 */
scope: TransitSituationScope, 
/**
 * Public line ids (`metrolink:blue`).
 */
lines: Array<string>, 
/**
 * Station ids.
 */
stops: Array<string>, 
/**
 * Advice from its consequences, deduplicated.
 */
advice: Array<string>, validity: Array<TransitPeriod>, 
/**
 * The upcoming period's start, for an upcoming situation.
 */
starts: string | null, };

/**
 * `GET /public/transit/{network}/situations/{situation}`'s body.
 */
export type TransitSituationDetail = { status: TransitStatusAsOf, state: TransitSituationState, 
/**
 * Its worst status over the lines it affects (`Information` when it
 * changes none: a stop notice). A `common::Severity` number.
 */
severity: number, severityDescription: string, 
/**
 * Worst first, then by name. Empty for a stop notice or a
 * network-wide one.
 */
affects: Array<TransitAffectedLine>, firstSeenAt: string, 
/**
 * The snapshot that last listed it.
 */
updatedAt: string, 
/**
 * When the snapshots stopped listing it (so it is `ended`).
 */
endedAt: string | null, 
/**
 * For `ended` while still listed: when its last validity period ended.
 */
validityEndedAt: string | null, id: string, summary: string, 
/**
 * Plain text, as published; a client must render it as text.
 */
description: string | null, infoUrl: string | null, planned: boolean, reason: string | null, 
/**
 * `line`, `stop` or `network`.
 */
scope: TransitSituationScope, 
/**
 * Public line ids (`metrolink:blue`).
 */
lines: Array<string>, 
/**
 * Station ids.
 */
stops: Array<string>, 
/**
 * Advice from its consequences, deduplicated.
 */
advice: Array<string>, validity: Array<TransitPeriod>, 
/**
 * The upcoming period's start, for an upcoming situation.
 */
starts: string | null, };

/**
 * What a situation affects (spec §10.2).
 */
export type TransitSituationScope = "line" | "stop" | "network";

/**
 * Where a situation stands, for its own page: the incident pages' words.
 */
export type TransitSituationState = "active" | "upcoming" | "ended";

/**
 * Current and upcoming situations.
 */
export type TransitSituations = { state: TransitStatusState, asOf: string | null, 
/**
 * Ordered by validity start, then id.
 */
current: Array<TransitSituation>, 
/**
 * Ordered by start, then id.
 */
upcoming: Array<TransitSituation>, };

/**
 * A transit stop linked to a National Rail station
 * (`/public/transit/rail-links?crs=`).
 */
export type TransitStationLink = { network: string, networkName: string, 
/**
 * The transit station's id and name.
 */
stopId: string, stopName: string, 
/**
 * `interchange` or `nearby`.
 */
kind: TransitLinkKind, note: string | null, };

/**
 * A station, as a list entry or a reference.
 */
export type TransitStationRef = { id: string, name: string, };

/**
 * A network's status feed: its `state` and when it was last read.
 */
export type TransitStatusAsOf = { state: TransitStatusState, asOf: string | null, };

/**
 * One status of a line.
 */
export type TransitStatusEntry = { 
/**
 * A `common::Severity` number.
 */
severity: number, 
/**
 * The severity's name (`Minor Delays`).
 */
description: string, reason: string, 
/**
 * The situation behind it; `None` for "No reported disruption".
 */
situationId: string | null, };

/**
 * Where a transit network's line status comes from:
 * `routes::transit::status_source`.
 */
export type TransitStatusSource = "tfl" | "situations";

/**
 * What the situations' freshness allows to be shown.
 */
export type TransitStatusState = "current" | "unavailable" | "none";

/**
 * A station with the lines calling there and its rail links.
 */
export type TransitStop = { id: string, name: string, lat: number | null, lon: number | null, 
/**
 * Public line ids, in line order.
 */
lines: Array<string>, railLinks: Array<TransitRailLink>, };

/**
 * `GET /public/transit/{network}/stops/{stop}`'s body.
 */
export type TransitStopDetail = { 
/**
 * The current situations naming this stop.
 */
notices: Array<TransitSituation>, firstLast: Array<TransitStopFirstLast>, platforms: Array<TransitPlatform>, id: string, name: string, lat: number | null, lon: number | null, 
/**
 * Public line ids, in line order.
 */
lines: Array<string>, railLinks: Array<TransitRailLink>, };

/**
 * A stop's first and last departure of the day on one line, one way
 * (the `TfL` design §8.4).
 */
export type TransitStopFirstLast = { line: TransitLine, 
/**
 * `outbound` or `inbound`.
 */
direction: TransitDirection, 
/**
 * Where that direction goes: its headsign, else its last station.
 */
towards: string | null, 
/**
 * `HH:MM` London time.
 */
first: string, last: string, };

/**
 * `GET /public/transit/{network}/stops`'s body.
 */
export type TransitStopsResponse = { stops: Array<TransitStop>, };

/**
 * One trip of a line timetable: its time at each station (`None` where it
 * does not call).
 */
export type TransitTimetableTrip = { tripId: string, headsign: string | null, 
/**
 * `HH:MM` London time, one per station.
 */
times: Array<string | null>, };

/**
 * An announced situation that has not started.
 */
export type TransitUpcomingEntry = { from: string, to: string | null, summary: string, situationId: string, };

/**
 * On a rail-link walk (`kind: "transfer"`, `mode: "WALK"`): the tram stop
 * at one end and the estimated walk alone (Q2). The transfer's own
 * `minutes` also hold the tram-side change buffer.
 */
export type TransitWalk = { network: string, stop: TransitWalkStop, 
/**
 * Walking from the station to the tram stop.
 */
towardsStop: boolean, walkMinutes: number, 
/**
 * Always `true`: worked out from coordinates.
 */
estimated: boolean, };

export type TransitWalkStop = { id: string, name: string, 
/**
 * A `TfL` station's `tfl_stops` modes (`tube`, `dlr`, `tram`), so a
 * client can say which kind of station the walk reaches (DS-239);
 * left out when none are known (another network's stop).
 */
modes?: Array<string>, };

/**
 * The train whose leg no longer works, as the sheet and the push name it
 * ("the 10:16 to Charing Cross").
 */
export type TriggerTrain = { legId: number, legPublicId: string, 
/**
 * Its timetabled departure from the leg's boarding station.
 */
departure: string | null, originName: string | null, 
/**
 * The leg's own alighting station.
 */
destinationName: string | null, 
/**
 * The train's own destination (what a train is named by).
 */
trainDestinationName: string | null, };

/**
 * One whole journey across every segment.
 */
export type TripPlanJourney = { changeCount: number, 
/**
 * Additive (2026-10-30): changes within `TfL` access legs, not in
 * `changeCount`.
 */
accessChangeCount: number, departure: SegmentClock, arrival: SegmentClock, totalDurationMinutes: number, exceedsRecommendedChanges?: boolean, liveFeasible?: boolean, 
/**
 * Additive (2026-10-30, DS-196), `results=options` only: what this
 * option is (`fastest` or `leavesLatest`, `fewestChanges`,
 * `alternative` with its `viaCrs`). With `results=departures` only
 * `alternative` is given: those journeys are other routes, listed after
 * the departures and not part of their order or of `resumeFrom`.
 */
labels?: Array<OptionLabel>, 
/**
 * Additive (2026-10-06), with `via` only: for each via in order, the
 * leg that passed it.
 */
viaSatisfiedBy?: Array<ViaSatisfied>, 
/**
 * Additive (2026-10-07), only when a waypoint is an OR choice: for
 * each waypoint in order, where the journey stopped for it.
 */
waypointSatisfiedBy?: Array<WaypointSatisfied>, };

/**
 * The live overlay's outcome: `applied` with what it did, or why not
 * (`reason`: `disabled`, `outsideLiveWindow`, ...). The counts are present
 * only when it applied.
 */
export type TripPlanLive = { applied: boolean, reason: string | null, replans?: number, trainsRead?: number, adjustedTrains?: number, inSearch?: boolean, snapshotTrains?: number, };

/**
 * `GET /Trips/plan`'s body. Fields marked additive were added after the
 * first release, on the date given; an optional one is absent, not
 * `null`, when its condition does not hold.
 */
export type TripPlanResponse = { 
/**
 * `fastest`, `options` or `departures`, as asked.
 */
results: TripPlanResults, maxChanges: number, 
/**
 * Additive (2026-09-29): the arrive-by deadline, `null` for a
 * depart-after request.
 */
arriveBy: SegmentClock | null, 
/**
 * Additive (2026-10-19): the effective depart-after start (00:00 when
 * none was given), `null` for an arrive-by request.
 */
departAfter: SegmentClock | null, 
/**
 * Additive (2026-10-20): the service dates whose trains were searched:
 * `[date]`, or `[date, date + 1]` with `acrossMidnight`. Every time in
 * this body is on `date`'s clock; each train leg also names its own
 * `serviceDate`.
 */
serviceDates: Array<string>, 
/**
 * Additive (2026-09-29): the avoid lists as applied.
 */
avoid: Array<string>, avoidStop: Array<string>, avoidChange: Array<string>, 
/**
 * Additive (2026-10-06): the pass-through vias as applied.
 */
via: Array<string>, 
/**
 * Additive (2026-10-07): each station group the request named
 * (`group:NAME` in `via`, `waypoints` or an avoid list) to its member
 * CRS codes, as expanded. `{}` when none.
 */
stationGroups: { [key in string]: Array<string> }, 
/**
 * Additive (2026-10-31): the operator filter as applied, each list
 * expanded to its operators (`[]` when unused), the groups it named
 * (`{}` when none), and the chosen operators that run nothing on
 * `date`.
 */
operator: Array<string>, avoidOperator: Array<string>, preferOperator: Array<string>, operatorGroups: { [key in string]: Array<string> }, operatorsNotRunning: Array<string>, segments: Array<TripPlanSegment>, 
/**
 * Additive (2026-09-29): the whole journeys, aligned with every
 * segment's `itineraries` (journey `j` is `itineraries[j]` of each
 * segment), with their end-to-end change count.
 */
journeys: Array<TripPlanJourney>, 
/**
 * With `live` asked for (the default): whether the live overlay
 * applied, and what it did.
 */
live?: TripPlanLive, 
/**
 * Additive (2026-10-31), with `preferOperator` only: what the extra
 * search did (`added`, `labelled`, `tooSlow` or `none`).
 */
preferOperatorResult?: PreferOperatorResult, 
/**
 * Additive (2026-10-23, DS-135), only when an end is a `TfL` stop:
 * each stop end with its access candidates (`null` for a station end).
 */
access?: AccessResponse, 
/**
 * Additive (2026-10-24, DS-164), only when planned with transit
 * networks: each network whose timetable does not cover the date, so
 * the plan was made without it.
 */
transitNotices?: Array<TransitPlanNotice>, 
/**
 * Additive (2026-11-07, DS-398), with `count` only: the count asked
 * for. The segment has at most this many itineraries, in departure
 * order; fewer when fewer trains run. Always with `results=departures`
 * (5 unless asked), where a walk, trains sharing the last one's minute
 * and the `alternative` journeys come on top. With `results=options`
 * (2026-12-29, DS-1223), the number of options asked for: more only when
 * that many differ in time and changes alone, and not in departure order.
 */
count?: number, 
/**
 * Additive (2026-11-08, DS-398), with `direct=all` only: `"all"`.
 */
direct?: string, 
/**
 * Additive (2026-12-28, DS-1067), with `count` or
 * `results=departures` only: where to page on
 * from, the `departAfter` (or, for an arrive-by plan, the `arriveBy`)
 * of the next request. It can find a journey already listed again.
 * Absent when there is nothing more to find on the service date.
 */
resumeFrom?: SegmentClock, 
/**
 * Additive (2026-12-28, DS-1068), with `results=departures` only, and
 * only when true: the search reached a limit before it had `count`
 * departures. `resumeFrom` goes on from there. Not for a page that ends
 * with its share of the day: that has a `resumeFrom` alone.
 */
searchCutShort?: boolean, 
/**
 * Additive (2026-11-29, DS-798): the extra minutes to change trains
 * every change was planned with (`extraChangeMinutes`, or the signed-in
 * caller's stored setting), only when more than 0. Absent with
 * `JOURNEY_TIGHT_CONNECTIONS` off, and for a caller who neither asked
 * for any nor has a setting a session may use.
 */
appliedExtraChangeMinutes?: number, 
/**
 * Additive (2026-12-29, DS-1224): the name of each station code in the
 * segments, legs, `via`, labels, `matchedCrs` and `noResultReason`, by
 * that code. A platform code has its station's (`SPL`, "London St
 * Pancras International"). A code with no name is left out. Absent only
 * when the names could not be read.
 */
stationNames?: { [key in string]: string }, provisional: boolean, provisionalFrom: string, };

/**
 * `GET /Trips/plan`'s `results`, checked by `plan_trip_request`.
 */
export type TripPlanResults = "fastest" | "options" | "departures";

/**
 * One segment of a plan: origin to the first waypoint, waypoint to
 * waypoint, or the last waypoint to the destination.
 */
export type TripPlanSegment = { originCrs: string, destinationCrs: string, itineraries: Array<PlannedItinerary>, cappedByMaxChanges: boolean, 
/**
 * Additive (2026-09-28): when this segment was searched from:
 * `departAfter` for the first, the previous segment's arrival plus the
 * waypoint's change time for later ones; `null` when the previous
 * segment found nothing to chain from, and for an arrive-by request.
 */
departAfter: SegmentClock | null, 
/**
 * Additive (2026-09-29), arrive-by only: the latest arrival this
 * segment was searched for; `null` otherwise.
 */
arriveBy: SegmentClock | null, 
/**
 * Additive (2026-09-29): why `itineraries` is empty; `null` when it is
 * not.
 */
noResultReason: NoResultReason | null, };

/**
 * The fields of an untracked leg, shared by `POST /Journeys` and `POST
 * /Journeys/{id}/legs` (`mode: "untracked"`).
 */
export type UntrackedLegRequest = { transitMode: TransitMode, originName?: string | null, destinationName?: string | null, lineName?: string | null, plannedDeparture?: string | null, plannedArrival?: string | null, 
/**
 * The `TfL` stop each place was picked from (`GET /tfl/stops`), when it
 * was (spec 2026-10-20-tfl-stop-lookup-design.md §4).
 */
originStopId?: string | null, destinationStopId?: string | null, 
/**
 * The network ride it is (DS-237, additive): a plan's transit leg's
 * `network`, its line's local id and its headsign. Checked by
 * `journeys::attach_leg_timetable`.
 */
transitNetwork?: string | null, transitLineId?: string | null, headsign?: string | null, };

/**
 * An untracked leg's state, from the clock alone (spec §2.2).
 */
export type UntrackedStatus = "planned" | "inProgress" | "done";

/**
 * One of a template's next scheduled dates (`upcomingDates`).
 */
export type UpcomingDate = { date: string, 
/**
 * `null` when a journey is made for it; otherwise why not, as
 * [`NextSkip::reason`].
 */
skipReason: NextSkipReason | null, };

/**
 * One of a line's `upcoming` notes (2026-10-06): a disruption announced
 * for the line that has not started yet. `to` is exclusive and may be
 * `null` (no stated end); both RFC 3339 (`+00:00`).
 */
export type UpcomingDisruption = { from: string, to: string | null, summary: string, incidentId: string, };

export type UpdateWebhookRequest = { enabled: boolean, };

/**
 * The itinerary the user picked when they made the regular journey,
 * trimmed to what a later day needs: clock times, not instants, since the
 * template has no date.
 */
export type UsualItinerary = { legs: Array<UsualItineraryLeg>, };

/**
 * One leg of a [`UsualItinerary`]. A train leg (`kind` absent or `train`)
 * has a train UID, its stations and its booked departure; an untracked
 * leg (`kind: "untracked"`) its mode, places and minutes.
 */
export type UsualItineraryLeg = { 
/**
 * `train` or `untracked`.
 */
kind: JourneyLegKind, trainUid?: string | null, 
/**
 * The planned date the train was picked on. Request only: the
 * train's calls are checked against that day's timetable, and it is
 * not stored.
 */
serviceDate?: string | null, 
/**
 * The operator's two-character code.
 */
atocCode?: string | null, originCrs?: string | null, destinationCrs?: string | null, 
/**
 * London clock time of the booked departure from the leg's origin.
 */
departs?: string | null, 
/**
 * Days after the service date `departs` falls on (0 or 1).
 */
departsDayOffset: number, arrives?: string | null, arrivesDayOffset: number, transitMode?: TransitMode | null, originName?: string | null, destinationName?: string | null, lineName?: string | null, 
/**
 * An untracked leg's length.
 */
minutes?: number | null, };

/**
 * A status's validity window, times RFC 3339 (`+00:00`).
 */
export type ValidityPeriod = { fromDate: string, toDate: string | null, isNow: boolean, };

/**
 * How a trip plan passed a via (`ViaSatisfied::how`, from
 * `trip_planner::ViaHow`).
 */
export type ViaHow = "call" | "pass" | "walk";

/**
 * Which leg passed one via: served per journey as
 * `journeys[j].viaSatisfiedBy[k]` for the request's `via[k]`.
 */
export type ViaSatisfied = { 
/**
 * The via, as requested (`KGX|EUS` or `group:LON` for an OR choice).
 */
crs: string, 
/**
 * The station that satisfied it (2026-10-07): for an OR choice, the
 * member the journey passed; otherwise the via itself. A CRS, or a
 * `tiploc:` code for a bus stop or ferry terminal; `null` only if the
 * `TIPLOC` has no code (not expected).
 */
matchedCrs: string | null, 
/**
 * Index into `segments` (the part of the journey).
 */
segment: number, 
/**
 * Index into that segment's `itineraries[j].legs`.
 */
leg: number, 
/**
 * `call` (the train called there: the traveller stayed aboard, boarded
 * or alighted), `pass` (it ran through without calling, or past a
 * call the live overlay cancelled) or `walk` (a transfer leg into it).
 */
how: ViaHow, };

/**
 * Where a trip plan stopped for a waypoint choice
 * (`WaypointSatisfied::how`).
 */
export type WaypointHow = "call" | "walk" | "origin" | "destination";

/**
 * Where a journey stopped for one requested waypoint (2026-10-07): served
 * as `journeys[j].waypointSatisfiedBy[k]` for `waypoints[k]` when any
 * waypoint is an OR choice.
 */
export type WaypointSatisfied = { 
/**
 * The waypoint as requested (`KGX`, `KGX|EUS`, `group:LON`).
 */
crs: string, 
/**
 * The station the journey stopped at for it: the member, for a choice.
 * `null` only if its `TIPLOC` has no code (not expected).
 */
matchedCrs: string | null, 
/**
 * The segment that ends there (the next one starts there). For one
 * satisfied at the origin, 0 (which starts there); at the destination,
 * the last segment.
 */
segment: number, 
/**
 * `call` (a train took the traveller there: they alighted, or stayed
 * aboard when the next segment `continuesPreviousTrain`), `walk` (a
 * transfer leg into it), `origin` or `destination` (an end of the trip
 * is a member; see [`waypoints_at_ends`]).
 */
how: WaypointHow, };

/**
 * A destination as the settings page shows it. Never carries the secret,
 * only whether one is set.
 */
export type WebhookDestination = { id: number, publicId: string, 
/**
 * `generic`, `ntfy` or `gotify`.
 */
kind: string, name: string, url: string, 
/**
 * Whether a secret (a signing secret, or a token) is stored.
 */
hasSecret: boolean, enabled: boolean, 
/**
 * Why it was turned off, when the notifier did that after repeated
 * failures.
 */
disabledReason: string | null, lastSuccessAt: string | null, lastFailureAt: string | null, 
/**
 * A short reason for the last failed delivery.
 */
lastError: string | null, createdAt: string, };

/**
 * A preset the page can offer.
 */
export type WebhookKindView = { 
/**
 * `generic`, `ntfy` or `gotify`.
 */
kind: string, 
/**
 * Whether a secret is asked for: `none` (a generated signing secret
 * is shown once), `optional` or `required`.
 */
secret: string, };

/**
 * `GET /public/account/webhooks`.
 */
export type WebhooksResponse = { kinds: Array<WebhookKindView>, maxDestinations: number, destinations: Array<WebhookDestination>, };

/**
 * One end of a board's window as applied: `"HH:MM"` on day `dayOffset`
 * of the train day.
 */
export type WindowBound = { time: string, dayOffset: number, };

/**
 * The data sources a personal-token response credits, in the
 * website's own words (personal API tokens spec §5.2).
 */
export const ATTRIBUTION_SOURCES = {
  "irishRailRealtime": {
    "name": "Iarnród Éireann",
    "notice": "Live Irish Rail data from Iarnród Éireann, provided \"as is\".",
    "url": "https://api.irishrail.ie/realtime/"
  },
  "nationalRail": {
    "name": "National Rail",
    "notice": "powered by NationalRail (Train Information Services Ltd)",
    "url": "https://www.nationalrail.co.uk"
  },
  "networkRail": {
    "name": "Network Rail",
    "notice": "Contains Information of Network Rail Infrastructure Limited licensed under the following licence",
    "url": "https://www.networkrail.co.uk/who-we-are/transparency-and-ethics/transparency/open-data-feeds/network-rail-infrastructure-limited-data-feeds-licence/"
  },
  "railDeliveryGroup": {
    "name": "Rail Delivery Group",
    "notice": "Incidents from the Knowledgebase, published by Rail Delivery Group"
  },
  "rsp": {
    "name": "RSP",
    "notice": "Source: RSP"
  },
  "tfl": {
    "name": "Transport for London",
    "notice": "Powered by TfL Open Data",
    "url": "https://tfl.gov.uk/corporate/terms-and-conditions/transport-data-service"
  }
} as const;

/**
 * The non-affiliation statement every personal-token response carries.
 */
export const NON_AFFILIATION = "Distant Signal is an independent, unofficial service and is not affiliated with or endorsed by National Rail, Network Rail, Rail Delivery Group, TfL, the National Transport Authority, Iarnród Éireann, Translink or any train operator." as const;

/**
 * What `POST /public/events` accepts: anything else is dropped.
 */
export const USAGE_EVENTS = {
  "apiErrorStatuses": [
    "4xx",
    "5xx",
    "network"
  ],
  "displayModes": [
    "standalone",
    "browser"
  ],
  "emptyStateKinds": [
    "trains_station_board_none",
    "trains_between_none",
    "trains_headcode_none",
    "station_search_no_results",
    "departures_none",
    "journeys_none",
    "groups_none",
    "line_trains_none"
  ],
  "events": [
    "page_view",
    "display_mode",
    "feature",
    "empty_state",
    "api_error",
    "error_boundary",
    "offline_shown"
  ],
  "featureSteps": {
    "chat": [
      "opened",
      "message_sent"
    ],
    "compare_options": [
      "searched",
      "alternative_selected",
      "alternative_saved",
      "operator_option_selected"
    ],
    "connected_app": [
      "enabled",
      "revoked"
    ],
    "group_join": [
      "joined",
      "failed"
    ],
    "journey_start": [
      "plan",
      "known",
      "untracked"
    ],
    "leg_stops": [
      "earlier_expanded",
      "later_expanded"
    ],
    "notifications": [
      "prompted",
      "granted",
      "denied",
      "subscribed",
      "failed"
    ],
    "plan": [
      "searched",
      "results",
      "no_route",
      "failed",
      "saved_journey"
    ],
    "plan_filters": [
      "operator_only",
      "operator_avoid",
      "operator_prefer",
      "operator_add_underground",
      "journey_operator_filter_changed",
      "journey_operator_filter_removed"
    ],
    "share_link": [
      "created",
      "copied"
    ],
    "shared_journeys": [
      "shown",
      "opened"
    ],
    "stop_finder": [
      "stop_opened",
      "all_matches_opened"
    ],
    "track_train": [
      "submitted",
      "succeeded",
      "failed"
    ],
    "trains": [
      "station_departures",
      "station_arrivals",
      "between",
      "headcode",
      "uid",
      "results",
      "no_results",
      "failed"
    ],
    "trains_filters": [
      "calls_at",
      "via",
      "avoid",
      "avoid_stop",
      "previously_calls_at",
      "previously_stops_at",
      "origin",
      "terminates_at"
    ]
  },
  "features": [
    "track_train",
    "plan",
    "share_link",
    "notifications",
    "group_join",
    "chat",
    "connected_app",
    "trains",
    "trains_filters",
    "plan_filters",
    "compare_options",
    "shared_journeys",
    "leg_stops",
    "journey_start",
    "stop_finder"
  ],
  "routeTemplates": [
    "/",
    "/_not-found",
    "/accessibility",
    "/account",
    "/account/connected-apps",
    "/account/connected-apps/[client]",
    "/account/deleted",
    "/account/notifications",
    "/account/preferences",
    "/attribution",
    "/chat",
    "/chat/callback",
    "/connect-claude",
    "/connect-claude/authorize",
    "/contact",
    "/cookies",
    "/developers",
    "/developers/api",
    "/groups",
    "/groups/[id]",
    "/groups/join/[token]",
    "/groups/new",
    "/incidents",
    "/incidents/[id]",
    "/island-of-ireland",
    "/island-of-ireland/[network]",
    "/island-of-ireland/[network]/lines/[line]",
    "/island-of-ireland/[network]/stations/[station]",
    "/island-of-ireland/[network]/trains/[train]/[date]",
    "/journeys",
    "/journeys/[id]",
    "/journeys/recently-deleted",
    "/journeys/regular",
    "/journeys/regular/[id]",
    "/journeys/regular/new",
    "/journeys/shared/[token]",
    "/lines",
    "/lines/[id]",
    "/lines/[id]/edit",
    "/lines/[id]/history",
    "/lines/[id]/timetable",
    "/lines/new",
    "/logged-out",
    "/network/history",
    "/offline",
    "/operators",
    "/operators/[code]/history",
    "/plan",
    "/privacy",
    "/stations",
    "/stations/[crs]",
    "/status",
    "/terms",
    "/tfl/stops/[id]",
    "/track",
    "/track/mine/add-ticket",
    "/train/[uid]/[date]",
    "/train/by-id/[trackingId]",
    "/trains",
    "/transit",
    "/transit/[network]",
    "/transit/[network]/incidents/[id]",
    "/transit/[network]/lines/[line]",
    "/transit/[network]/lines/[line]/timetable",
    "/transit/[network]/stops",
    "/transit/[network]/stops/[stop]"
  ]
} as const;
