use anyhow::Context;
use axum_prometheus::PrometheusMetricLayerBuilder;
use axum_prometheus::metrics_exporter_prometheus::PrometheusHandle;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;

use api::app::{App, AppState, Router};
use api::{data, routes};

/// What the per-request tracing span records as `uri` (API-3, LEG-7).
///
/// `TraceLayer::new_for_http()`'s default span logs the full request URI, and
/// every `warn!`/`error!` inside a request prints the span's fields. Several
/// URIs carry secrets or personal data:
///
/// - bearer tokens in the path: `/Journeys/shared/{token}` (a journey share
///   link) and `/public/groups/join/{token}` (a group invite, valid for 7
///   days; the tokens are hashed at rest, so the logs were the weakest copy);
/// - the query string: `/public/auth/callback?code=&state=` (OIDC) and
///   `lat`/`lon` on the nearby-stations lookup.
///
/// So a request that matched a route is logged by its route TEMPLATE
/// (`/public/groups/join/{token}`), never its concrete path or query. A
/// request that matched nothing is logged by its path, with the query string
/// dropped, the two token prefixes above redacted (a trailing-slash variant
/// of a real token URL is unmatched), and the length capped.
fn loggable_request_uri(
    uri: &axum::http::Uri,
    matched_path: Option<&axum::extract::MatchedPath>,
) -> String {
    if let Some(matched) = matched_path {
        return matched.as_str().to_string();
    }
    redact_unmatched_path(uri.path())
}

/// Longest unmatched path logged; scanners send arbitrarily long ones.
const MAX_LOGGED_UNMATCHED_PATH: usize = 200;

fn redact_unmatched_path(path: &str) -> String {
    const SECRET_PREFIXES: [&str; 3] = [
        "/Journeys/shared/",
        "/public/groups/join/",
        "/public/calendar/",
    ];
    for prefix in SECRET_PREFIXES {
        if let Some(rest) = path.strip_prefix(prefix)
            && !rest.is_empty()
        {
            return format!("{prefix}[REDACTED]");
        }
    }
    if path.len() <= MAX_LOGGED_UNMATCHED_PATH {
        return path.to_string();
    }
    let mut end = MAX_LOGGED_UNMATCHED_PATH;
    while !path.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}[...]", &path[..end])
}

/// The per-request span: method, [`loggable_request_uri`] and version.
fn request_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    tracing::info_span!(
        "request",
        method = %request.method(),
        uri = %loggable_request_uri(
            request.uri(),
            request.extensions().get::<axum::extract::MatchedPath>(),
        ),
        version = ?request.version(),
    )
}

/// Collapses every request that didn't match a registered route onto one
/// constant Prometheus `endpoint` label, instead of `axum_prometheus`'s
/// default behaviour of reporting the raw, verbatim request path.
///
/// **The bug this closes.** `axum_prometheus`'s `EndpointLabel::MatchedPath`
/// (the crate's own default, still in effect here until this function is
/// wired in below) tries `axum::extract::MatchedPath` first, but --
/// unavoidably, since a request that matches no route has no `MatchedPath`
/// at all -- falls back to `EndpointLabel::Exact`: the exact,
/// attacker/caller-controlled request URI, verbatim, as the `endpoint`
/// label on THREE metric families at once
/// (`distant_signal_http_requests_total`,
/// `distant_signal_http_requests_pending`,
/// `distant_signal_http_requests_duration_seconds`). `api`'s own listener
/// sits behind the chart's Ingress under a catch-all `path: /` rule (see
/// `spawn_metrics_listener`'s own doc comment above, which cites this same
/// fact for a different, already-fixed exposure), so it is reachable by
/// the ordinary background noise every public HTTP endpoint on the
/// internet receives -- scanners and bots probing `/wp-login.php`,
/// `/.env`, `/.git/config`, `/actuator/health`, random exploit paths, and
/// so on, none of which match any route this app registers. Each ONE of
/// those is a distinct string, so `metrics_exporter_prometheus`'s
/// in-process registry -- which never evicts a label set once created --
/// grows one brand-new permanent time series (three, actually: one per
/// metric family above, the two histograms carrying a full bucket array
/// each) for every distinct junk path the pod has ever been probed with,
/// for the rest of that process's life. That is unbounded memory growth
/// with no natural ceiling, driven entirely by traffic this app has zero
/// control over -- a textbook Prometheus/axum cardinality footgun, and a
/// highly plausible match for a live incident where `api` (1) sits over
/// its 1536Mi chart limit and (2) shows a restart cadence consistent with
/// "grows until OOM-killed, restarts, registry resets to empty, repeats."
///
/// `api` is the only one of this workspace's eight binaries that wires up
/// `axum_prometheus`'s per-HTTP-request auto-instrumentation at all (the
/// other seven have no comparable HTTP surface, per
/// docs/superpowers/specs/2026-08-29-metrics-design.md's own binary
/// table) -- so this is the only place in the workspace this footgun can
/// fire, and nothing in that spec's otherwise cardinality-conscious
/// review (it explicitly calls out and rejects per-line/per-station
/// labels elsewhere) considered THIS source of cardinality.
///
/// **The fix.** `axum_prometheus::EndpointLabel::MatchedPathWithFallbackFn`
/// makes the fallback a caller-supplied function instead of "verbatim
/// URI." Returning the same constant string for every input, regardless
/// of what was requested, bounds the `endpoint` label's cardinality to
/// "one entry per real route this app registers, plus exactly one more
/// for everything that didn't match" -- closing the leak without losing
/// any per-route granularity for legitimate traffic. A single shared
/// bucket for all unmatched paths is also strictly more useful for an
/// operator than either alternative: unlike `EndpointLabel::Exact`'s
/// per-junk-path explosion, "how many requests per second are hitting
/// nothing at all" is exactly the aggregate scanner-noise signal worth
/// having, and it costs three fixed time series total instead of three
/// per distinct probe.
fn unmatched_route_endpoint_label(_exact_path: &str) -> String {
    "/{unmatched}".to_string()
}

fn main() -> std::process::ExitCode {
    // `api parse-ticket pkpass`: the ticket-parse child process
    // (M13; see `data::ticket_subprocess`). Checked before anything else so
    // the child never starts a tokio runtime, reads `.env`, or parses the
    // server's own arguments.
    if let Some(code) = data::ticket_subprocess::maybe_run_child() {
        std::process::exit(code);
    }
    ds_runtime::service_args::exit_if_print_config_defaults(config_defaults);
    ds_runtime::logging::exit_code(server_main())
}

/// What `--print-config-defaults` prints (`ds_runtime::service_args`): the
/// clap settings `AppState::init` and `server_main` parse, and the
/// variables read outside clap (`default: null` where the default is not a
/// single exported value).
#[expect(
    clippy::too_many_lines,
    reason = "one builder chain, a line or so per setting"
)]
fn config_defaults() -> ds_runtime::service_args::ConfigDefaults {
    use clap::CommandFactory as _;
    let live = data::trip_plan_live::LiveConfig::default();
    let sweep = api::journey_break_sweep::SweepConfig::default();
    let plan_sweep = api::regular_plan_sweep::SweepConfig::default();
    let bank_holidays = api::bank_holidays_sync::SyncConfig::default();
    ds_runtime::service_args::ConfigDefaults::for_config::<data::config::ServiceArguments>("api")
        .args(&api::edge::EdgeSettings::command())
        .args(&api::rate_limit::RateLimitSettings::command())
        .args(&api::auth::delegated::DelegatedSettings::command())
        .args(&api::personal_tokens::PersonalTokenSettings::command())
        .args(&api::auth::test_auth::TestAuthSettings::command())
        .args(&data::tfl_arrivals::TflArrivalsSettings::command())
        .postgres_pool(api::app::DB_POOL_SIZE)
        .db_role(ds_store::schema::DbRole::Api.key())
        .env(data::config::STORED_GROUPS_EXTRA_ENV, None)
        .env(
            data::corpus_crosswalk::FALLBACK_ENV,
            Some(
                &ds_store::corpus::parse_fallback_flag(None)
                    .unwrap_or_default()
                    .to_string(),
            ),
        )
        .env(
            data::station_board::DARWIN_TURNAROUND_ENV,
            Some(data::station_board::DarwinTurnaround::default().as_str()),
        )
        .env(data::planner_snapshot::ENABLED_ENV, None)
        .env(data::planner_snapshot::MAX_AGE_ENV, None)
        .env(data::planner_snapshot::SPLIT_VERSION_ENV, None)
        .env(MIGRATE_ON_STARTUP_ENV, None)
        .env(ds_store::migrate::MIGRATION_LOCK_TIMEOUT_ENV, None)
        .env(ds_store::migrate::MIGRATION_STATEMENT_TIMEOUT_ENV, None)
        .env(api::readiness::CHECK_DATABASE_ENV, None)
        .env(data::transit_planning::SWITCH_ENV, None)
        .env(data::transit_planning::CHANGE_MINUTES_ENV, None)
        .env(data::trip_planning::ROAD_WATER_CHANGE_MINUTES_ENV, None)
        .env("SCHEDULE_PROVISIONAL_AFTER_DAYS", None)
        .env("TRIP_PLAN_MAX_WAYPOINTS", None)
        .env("TRIP_PLAN_MAX_OPTIONS_SEARCH_SIZE", None)
        .env(
            data::trip_planning_itinerary::DEFAULT_MAX_CHANGES_ENV,
            Some(&data::trip_planning_itinerary::DEFAULT_MAX_CHANGES.to_string()),
        )
        .env(
            data::trip_plan_slots::SLOTS_ENV,
            Some(&data::trip_plan_slots::DEFAULT_SLOTS.to_string()),
        )
        .env(data::trip_plan_slots::DEPARTURES_SLOTS_ENV, None)
        .env("TRIP_PLAN_GRAPH_CACHE_DATES", None)
        .env("TRIP_PLAN_GRAPH_CACHE_MAX_AGE_SECS", None)
        .env("TRIP_PLAN_GRAPH_PREWARM_INTERVAL_SECS", None)
        .env(data::trip_plan_departures::ENABLED_ENV, Some("false"))
        .env(
            data::trip_plan_departures::BUDGET_ENV,
            Some(&data::trip_plan_departures::DEFAULT_BUDGET_MS.to_string()),
        )
        .env(
            data::trip_plan_departures::PAGE_MINUTES_ENV,
            Some(&data::trip_plan_departures::DEFAULT_PAGE_MINUTES.to_string()),
        )
        .env("TRIP_PLAN_LIVE_ENABLED", Some(&live.enabled.to_string()))
        .env(
            "TRIP_PLAN_LIVE_MAX_REPLANS",
            Some(&live.max_replans.to_string()),
        )
        .env(
            "TRIP_PLAN_LIVE_MAX_REPLANS_OPTIONS",
            Some(&live.max_replans_options.to_string()),
        )
        .env(
            "TRIP_PLAN_LIVE_TRUST_MAX_AGE_MINUTES",
            Some(&live.trust_max_age_minutes.to_string()),
        )
        .env(
            "TRIP_PLAN_LIVE_HORIZON_MINUTES",
            Some(&live.horizon_minutes.to_string()),
        )
        .env(
            "TRIP_PLAN_LIVE_LOOKBACK_MINUTES",
            Some(&live.lookback_minutes.to_string()),
        )
        .env(
            "TRIP_PLAN_LIVE_MAX_TRAINS",
            Some(&live.max_trains.to_string()),
        )
        .env(
            "TRIP_PLAN_LIVE_IN_SEARCH",
            Some(&live.in_search.to_string()),
        )
        .env(
            "TRIP_PLAN_LIVE_SNAPSHOT_TTL_SECONDS",
            Some(&live.snapshot_ttl_seconds.to_string()),
        )
        .env(
            data::journey_feasibility::TIGHT_CONNECTIONS_ENV,
            Some(
                &data::journey_feasibility::ConnectionRules::default()
                    .tight
                    .to_string(),
            ),
        )
        .env("JOURNEY_BREAKS_ENABLED", Some(&sweep.enabled.to_string()))
        .env(
            "JOURNEY_BREAKS_INTERVAL_SECS",
            Some(&sweep.interval_secs.to_string()),
        )
        .env(
            "JOURNEY_BREAKS_MAX_JOURNEYS_PER_TICK",
            Some(&sweep.max_journeys_per_tick.to_string()),
        )
        .env("JOURNEY_BREAKS_SUGGESTIONS_MAX_AGE_SECS", None)
        .env(
            data::recurrence_pattern::RECURRENCE_ENABLED_ENV,
            Some("false"),
        )
        .env(
            data::day_overrides::DAY_OVERRIDES_ENABLED_ENV,
            Some("false"),
        )
        .env(data::live_stops::DARWIN_ENABLED_ENV, Some("false"))
        .env(data::live_stops::TRUST_ENABLED_ENV, Some("false"))
        .env(data::calendar_feed::CALENDAR_ENABLED_ENV, Some("false"))
        .env(data::webhooks::WEBHOOKS_ENABLED_ENV, Some("false"))
        .env(data::recently_deleted::ENABLED_ENV, Some("false"))
        .env(api::auth::logout_everywhere::ENABLED_ENV, Some("false"))
        .env(data::station_board::ENABLED_ENV, Some("false"))
        .env(
            data::unconfirmed_skip::UNCONFIRMED_SKIP_ENABLED_ENV,
            Some("false"),
        )
        .env(api::numeric_ids::REJECT_NUMERIC_IDS_ENV, Some("false"))
        // `false` is `off`; the switch also takes `shadow` and `on` (DS-937).
        .env(data::trip_planning::STATION_GROUPS_ENV, Some("false"))
        .env(data::trip_plan_shadow::SAMPLE_ENV, Some("0"))
        .env(data::trip_plan_shadow::CONCURRENCY_ENV, Some("1"))
        .env(data::trip_plan_shadow::TIMEOUT_MS_ENV, Some("3000"))
        .env(data::trip_plan_trim::ENABLED_ENV, Some("false"))
        .env(data::trip_plan_trim::CHECK_SAMPLE_ENV, Some("0"))
        .env(
            data::station_board::NO_BOOKED_PLATFORM_CRS_ENV,
            Some(&data::station_board::DEFAULT_NO_BOOKED_PLATFORM_CRS.join(",")),
        )
        .env(data::station_board_live::NOTE_ENV, Some("false"))
        .env(
            data::station_board_live::STALE_SECS_ENV,
            Some(&data::station_board_live::DEFAULT_STALE_SECS.to_string()),
        )
        .env(
            data::station_board_live::QUIET_WINDOW_ENV,
            Some(data::station_board_live::DEFAULT_QUIET_WINDOW),
        )
        .env(
            data::station_board_live::QUIET_STALE_SECS_ENV,
            Some(&data::station_board_live::DEFAULT_QUIET_STALE_SECS.to_string()),
        )
        .env(
            data::station_board_confidence::WEAK_OPERATORS_ENV,
            Some(&data::station_board_confidence::DEFAULT_WEAK_OPERATORS.join(",")),
        )
        .env(
            data::station_board_confidence::WEAK_CRS_ENV,
            Some(&data::station_board_confidence::DEFAULT_WEAK_CRS.join(",")),
        )
        .env(api::auth::logout_everywhere::END_SESSION_URL_ENV, None)
        .env(api::auth::logout_everywhere::BROWSER_LOGOUT_URL_ENV, None)
        .env(
            data::recently_deleted::RETENTION_DAYS_ENV,
            Some(&data::recently_deleted::DEFAULT_RETENTION_DAYS.to_string()),
        )
        .env(data::webhooks::SECRET_KEYS_ENV, None)
        .env(
            "REGULAR_PLAN_SWEEP_ENABLED",
            Some(&plan_sweep.enabled.to_string()),
        )
        .env(
            "REGULAR_PLAN_SWEEP_INTERVAL_SECS",
            Some(&plan_sweep.interval_secs.to_string()),
        )
        .env(
            "REGULAR_PLAN_SWEEP_MAX_OCCURRENCES_PER_TICK",
            Some(&plan_sweep.max_occurrences_per_tick.to_string()),
        )
        .env(
            "REGULAR_PLAN_SWEEP_MORNING_CHECK_HOUR",
            Some(&plan_sweep.morning_check_hour.to_string()),
        )
        .env(
            "BANK_HOLIDAYS_ENABLED",
            Some(&bank_holidays.enabled.to_string()),
        )
        .env(
            "BANK_HOLIDAYS_LOOP_ENABLED",
            Some(&bank_holidays.loop_enabled.to_string()),
        )
        .env("BANK_HOLIDAYS_URL", Some(&bank_holidays.url))
        .env(
            "BANK_HOLIDAYS_INTERVAL_HOURS",
            Some(&bank_holidays.interval_hours.to_string()),
        )
}

#[tokio::main]
#[expect(
    clippy::too_many_lines,
    reason = "long but linear; splitting it would scatter its shared state across helpers"
)]
async fn server_main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    // API-1: tracing FIRST, so nothing logged during `AppState::init` (the
    // INF-5 Postgres wait included), the migrations or a sweep's first tick
    // is dropped.
    ds_runtime::logging::init("api");

    let app = AppState::init().await?;
    // CORPUS_FALLBACK_ENABLED (default off): see `data::corpus_crosswalk`.
    data::corpus_crosswalk::init_fallback_from_env()?;
    // API_TRIP_PLAN_TRANSIT_NETWORKS (default empty): an unknown network
    // fails startup. See `data::transit_planning`.
    data::transit_planning::check_switch_from_env()?;
    tracing::info!(
        enabled = data::unconfirmed_skip::init_from_env(),
        "journey marks for stops only Darwin has cancelled ({})",
        data::unconfirmed_skip::UNCONFIRMED_SKIP_ENABLED_ENV
    );
    let recurrence = data::recurrence_pattern::init_from_env();
    tracing::info!(
        enabled = recurrence,
        "regular journey recurrence patterns ({})",
        data::recurrence_pattern::RECURRENCE_ENABLED_ENV
    );
    let day_overrides = data::day_overrides::init_from_env();
    tracing::info!(
        enabled = day_overrides,
        "regular journey different times on some days ({})",
        data::day_overrides::DAY_OVERRIDES_ENABLED_ENV
    );

    // DARWIN_STOPS_FALLBACK_ENABLED and TRUST_STOPS_FALLBACK_ENABLED (both
    // default off): stops for live-only trains. See `data::live_stops`.
    let live_stops = data::live_stops::init_from_env();
    tracing::info!(
        darwin = live_stops.darwin,
        trust = live_stops.trust,
        "live-only train stops fallbacks ({}, {})",
        data::live_stops::DARWIN_ENABLED_ENV,
        data::live_stops::TRUST_ENABLED_ENV
    );

    // JOURNEY_TIGHT_CONNECTIONS (default off): see `data::journey_feasibility`.
    tracing::info!(
        enabled = data::journey_feasibility::connection_rules().tight,
        "tight connections ({})",
        data::journey_feasibility::TIGHT_CONNECTIONS_ENV
    );

    // STATION_BOARD_ENABLED (default off),
    // STATION_BOARD_NO_BOOKED_PLATFORM_CRS (default none) and the
    // `platformConfidence` lists STATION_BOARD_WEAK_PREDICTION_OPERATORS and
    // STATION_BOARD_WEAK_PREDICTION_CRS (built-in defaults); a bad code
    // fails startup. See `data::station_board` and
    // `data::station_board_confidence`.
    let station_board = data::station_board::init_from_env()?;
    tracing::info!(
        enabled = station_board.enabled,
        no_booked_platform_crs = ?station_board.no_booked_platform_crs,
        darwin_turnaround = station_board.darwin_turnaround.as_str(),
        weak_prediction_operators = ?station_board.confidence.weak_operators,
        weak_prediction_crs = ?station_board.confidence.weak_crs,
        live_stale_note = station_board.live_note.enabled,
        "public station board ({}, {}, {}, {}, {}, {})",
        data::station_board::ENABLED_ENV,
        data::station_board::DARWIN_TURNAROUND_ENV,
        data::station_board::NO_BOOKED_PLATFORM_CRS_ENV,
        data::station_board_confidence::WEAK_OPERATORS_ENV,
        data::station_board_confidence::WEAK_CRS_ENV,
        data::station_board_live::NOTE_ENV
    );

    let calendar_feed = data::calendar_feed::init_from_env();
    tracing::info!(
        enabled = calendar_feed,
        "journey calendar feed ({})",
        data::calendar_feed::CALENDAR_ENABLED_ENV
    );
    let webhooks = data::webhooks::init_from_env();
    tracing::info!(
        enabled = webhooks,
        "outbound webhook settings ({}, with {})",
        data::webhooks::WEBHOOKS_ENABLED_ENV,
        data::webhooks::SECRET_KEYS_ENV
    );
    // RECENTLY_DELETED_ENABLED (default off) and
    // RECENTLY_DELETED_RETENTION_DAYS (7 to 31, default 7; anything else
    // fails startup). See `data::recently_deleted`.
    let recently_deleted = data::recently_deleted::init_from_env()?;
    tracing::info!(
        enabled = recently_deleted.enabled,
        retention_days = recently_deleted.retention_days,
        "recently deleted journeys ({}, {})",
        data::recently_deleted::ENABLED_ENV,
        data::recently_deleted::RETENTION_DAYS_ENV
    );
    // JOURNEY_TRAIN_RECORDS_SINCE (default off); anything but a time fails
    // startup. See `data::journey_train_records`.
    tracing::info!(
        since = ?data::journey_train_records::init_from_env()?,
        "records of what a changed journey's trains did ({})",
        data::journey_train_records::SINCE_ENV
    );

    // Permissive ORIGIN, deliberately non-credentialed. The four
    // line-status endpoints and /public/health are intentionally public.
    //
    // READ THIS BEFORE CHANGING THE TWO LINES BELOW. /public/* now also
    // carries cookie-based session auth (the `distant_signal_session` cookie, see
    // crates/api/src/auth.rs), including endpoints that mutate a user's
    // data. What keeps `allow_origin(Any)` from being a cross-origin
    // request-forgery hole is exactly two things, both load-bearing:
    //
    //   1. `allow_credentials(true)` is NOT set. Without it a browser
    //      refuses to attach cookies to a cross-origin XHR/fetch at all,
    //      and refuses to expose the response — so a hostile page can
    //      neither read a victim's preferences nor act as them here. Note
    //      that setting it alongside `allow_origin(Any)` is not even
    //      legal per the CORS spec, and tower-http panics on the
    //      combination; do not "fix" that panic by pinning an origin
    //      allowlist and enabling credentials without re-deriving this
    //      whole comment.
    //   2. Only GET is allowed. This does NOT mean every session-
    //      authenticated mutation's preflight is rejected outright, though
    //      an earlier version of this comment claimed exactly that — it's
    //      only true for a mutation whose body forces a genuinely
    //      "non-simple" request (per the Fetch spec's CORS-safelisted
    //      request-header rules), e.g. `Content-Type: application/json`.
    //      A handful of real routes — group promote/demote
    //      (`routes::groups::promote_member`/`demote_member`), group join
    //      (`routes::groups::post_join`), invite-link create/revoke
    //      (`routes::groups::create_invite_link`/`revoke_invite_link`), and
    //      journey share-link create/revoke
    //      (`routes::journeys::create_journey_share_link`/
    //      `revoke_journey_share_link`) — are POST/DELETE with NO JSON (or
    //      any other) body at all, sent with no extra headers, which makes
    //      each one a "simple request" under the CORS spec: the browser
    //      never sends a preflight for it in the first place, so a method
    //      allowlist here has nothing to intercept, and this config would
    //      let the ACTUAL request straight through to the handler
    //      regardless of Origin (only withholding `Access-Control-Allow-*`
    //      response headers, which stops a cross-origin page from reading
    //      the response body, not from having already caused the mutation).
    //      Adding a method here does still widen the permissive-origin
    //      envelope for the genuinely non-simple (JSON-body) mutations, so
    //      the caution stands — just not for the reason originally given.
    //
    // What actually protects those no-body routes is two independent
    // layers, neither of which is this CORS config:
    //   1. The session cookie is `SameSite=Lax`
    //      (`auth::set_cookie_header`), which stops the browser from
    //      attaching it to a cross-SITE (not just cross-origin) POST/PUT/
    //      DELETE at all — a genuinely cross-site attacker's request
    //      reaches `api` with no session, so it 401s regardless of what
    //      CORS would have allowed through.
    //   2. `frontend/app/api/[...path]/route.ts`'s own
    //      `hasAcceptableOriginForMutation` Origin check, added because
    //      `SameSite=Lax` alone doesn't cover a same-SITE sibling
    //      subdomain or a future XSS — either can still issue a same-site
    //      request that carries the cookie. Every one of the no-body
    //      routes above is only ever called by the frontend through that
    //      proxy (never fetched directly against this service's own
    //      origin from a browser).
    //   3. (L4, 2026-09-27) `auth::reject_cross_origin_cookie_mutation`,
    //      layered below: the same Origin/Referer check at the api layer
    //      itself, so a deployment that exposes this service directly
    //      (`ingress.api.enabled`) isn't back to `SameSite=Lax` alone.
    let cors = CorsLayer::new()
        .allow_methods([axum::http::Method::GET])
        .allow_origin(Any);

    // `with_default_metrics`' recorder plus the shared per-metric buckets
    // (the pool's acquire time); see `api::route_metrics::install_recorder`.
    let recorder_handle = api::route_metrics::install_recorder()?;
    let (metrics_layer, metrics_handle) = PrometheusMetricLayerBuilder::new()
        .with_prefix("distant_signal")
        .with_metrics_from_fn(|| recorder_handle)
        // Unbounded Prometheus label cardinality fix (found investigating a
        // live 2026-09-26 OOM incident: the `api` pod running over its
        // 1536Mi chart limit and cycling through repeated restarts). See
        // `unmatched_route_endpoint_label`'s own doc comment for the full
        // mechanism -- this line is what actually installs the bounded
        // fallback instead of `axum_prometheus`'s default
        // `EndpointLabel::MatchedPath`, which silently falls back to
        // `EndpointLabel::Exact` (the raw, unbounded request URI) for any
        // request that doesn't match a route at all.
        .with_endpoint_label_type(axum_prometheus::EndpointLabel::MatchedPathWithFallbackFn(
            unmatched_route_endpoint_label,
        ))
        .build_pair();

    // API-2: a whole-request time limit, body reads included. The HTTP/1
    // header-read timeout is on the listener itself; see `api::edge`.
    let edge_settings = api::edge::EdgeSettings::from_env()?;
    let rate_limit_settings = api::rate_limit::RateLimitSettings::from_env()?;
    tracing::info!(?rate_limit_settings, "api rate limits");
    // The MCP is recognised by an internal OAuth bearer verified with the
    // `AppState::internal_oauth_verifier` (its JWKS cache); an empty
    // INTERNAL_OAUTH_GROUP_MCP leaves this inert.
    let service_callers = api::rate_limit::ServiceCallerAuth::new(
        app.clone() as std::sync::Arc<dyn api::rate_limit::ServiceTokenCheck>,
        &app.config.internal_oauth_group_mcp,
    );
    if service_callers.is_some() {
        tracing::info!(
            mcp_group = %app.config.internal_oauth_group_mcp,
            "MCP service caller recognised on public rate-limited routes (own budget, key svc:mcp)"
        );
    } else {
        tracing::info!("INTERNAL_OAUTH_GROUP_MCP is empty: no MCP service-caller budget");
    }
    let rate_limiter =
        api::rate_limit::RateLimiter::with_service_callers(rate_limit_settings, service_callers);
    // Graceful shutdown (2026-10-08): one flag, set on SIGTERM, that the
    // listener (stop accepting, drain), `/public/ready` (503) and the
    // background loops (stop, release their locks) all watch. See
    // `api::shutdown`.
    let shutdown = api::shutdown::ShutdownSignal::new();
    // `/public/ready`: the readiness probe (503 while draining, and, only
    // with API_READINESS_CHECKS_DB=true, while the database is unreachable);
    // `/public/health` stays the liveness probe. See `api::readiness`.
    let readiness_checks_db = api::readiness::check_database_from_env()?;
    tracing::info!(readiness_checks_db, "api readiness");
    let readiness =
        api::readiness::Readiness::new(app.database.clone(), shutdown.clone(), readiness_checks_db);
    let mut router = Router::new()
        .merge(routes::line_status::router())
        .merge(routes::train::router())
        .merge(routes::journeys::router())
        .merge(routes::journey_templates::router())
        .merge(routes::trips::router())
        // `POST /delegated-grants/revoke`: a delegated client's service
        // identity revokes a user's grant on logout (spec 2026-10-14 §5.9).
        // Root-mounted, so the frontend proxy never reaches it.
        .merge(routes::connected_apps::service_router())
        .nest(
            "/public",
            routes::public_router().merge(api::readiness::router(readiness)),
        )
        // A NUL in a JSON body or the URI is a `400`, not a Postgres 500.
        .layer(axum::middleware::from_fn(
            api::text_guard::reject_nul_input,
        ))
        .layer(edge_settings.public_timeout_layer());
    // Stage 2b of the opaque ids (DS-534): with API_SERVE_NUMERIC_IDS=false
    // every JSON response serves `0` for a numeric id that has an opaque one.
    // Innermost on purpose: the delegated listener's copy of this router
    // (below) carries it too, and nothing outside it sees a numeric id.
    let numeric_ids = api::numeric_ids::NumericIds::from_env()?;
    tracing::info!(mode = numeric_ids.mode(), "api numeric ids in responses");
    numeric_ids.register_metrics();
    // Stage 3 (DS-534): API_REJECT_NUMERIC_IDS=true refuses numeric ids in
    // requests. Off by default.
    let reject_numeric_ids = api::numeric_ids::RejectNumericIds::from_env()?;
    tracing::info!(reject = reject_numeric_ids.0, "api numeric ids in requests");
    reject_numeric_ids.apply();
    if !numeric_ids.serves() {
        router = router.layer(axum::middleware::from_fn_with_state(
            numeric_ids,
            api::numeric_ids::withhold_numeric_ids,
        ));
    }

    // Unlike the other seven binaries, api's own PUBLIC listener stays up
    // either way -- metrics_enabled only decides whether requests are
    // counted at all and whether the separate internal-only /metrics
    // listener below is started. See `metrics_enabled`/`metrics_port` in
    // crates/api/src/data/config.rs for the full "why a second listener,
    // not a route on this router" rationale (2026-09-25 Signal Box Audit
    // Low finding: /metrics used to be a route on THIS router, sharing
    // api's public port -- and therefore the public Ingress's catch-all
    // `path: /` rule -- with no authentication of its own).
    if app.config.metrics_enabled {
        router = router.layer(metrics_layer);
        spawn_metrics_listener(app.config.metrics_port, metrics_handle);
        routes::auth::register_user_metrics();
        // Session lifecycle counters at 0 (DS-638).
        api::session_events::register();
        // Before the migrations, so a database that goes away while they
        // run (or right after) already shows as distant_signal_api_db_up 0.
        data::db_health::register_metrics();
        // Key routes' request series (and the graph-cache outcomes) at 0, so
        // a rare route's first request after a restart is visible to
        // increase()/rate(). See `api::route_metrics`.
        api::route_metrics::register();
        // The rate limiter's counters at 0 (a limit's first hit after a
        // restart is then visible to increase()) and its per-class fill
        // gauges, refreshed every 15 s. See `api::rate_limit`.
        api::rate_limit::register_metrics();
        rate_limiter.spawn_fill_gauges();
        api::edge::register_panic_metric();
        // Requests that name an object by its numeric id, per kind: the
        // gate for refusing numeric ids (DS-534).
        data::public_id::register_metrics();
        // The trip-plan graph builds' counter and timing (DS-225).
        routes::trips::register_graph_metrics();
        routes::trips::register_replan_metrics();
        // Plans whose live times Darwin filled in where TRUST had none (DS-591).
        data::trip_plan_darwin::register_metrics();
        // Stored boards of tracked stops that don't decode (DS-1381).
        data::stop_board::register_metrics();
        // The planner station groups shadow's series at 0 (DS-937).
        data::trip_plan_shadow::register_metrics();
        // "I missed this train" confirmations, by what the train had done.
        routes::journey_replan::register_metrics();
        // Usage analytics' feature and event counters at 0 (DS-190).
        api::usage_events::register();
        tokio::spawn(data::db_health::probe_loop(app.database.clone()));
    }
    data::trip_plan_slots::start();
    data::trip_plan_departures::start();
    data::trip_plan_compare::start();
    data::trip_plan_trim::start();

    // L4 (2026-09-26 review): api-layer Origin check on every
    // session-cookie-bearing mutation, so the no-body routes described in
    // the CORS comment above no longer rely on `SameSite=Lax` alone when
    // this service is reached directly rather than through the frontend
    // proxy. See `auth::reject_cross_origin_cookie_mutation`.
    let expected_browser_origin: Option<std::sync::Arc<str>> =
        api::auth::expected_browser_origin(&app.config.sso_redirect_url).map(Into::into);
    let router = router
        // 2026-10-01 outage follow-up: a route that could not reach the
        // database answers 503 + Retry-After (JSON body), not 500. See
        // `api::unavailable`.
        .layer(axum::middleware::from_fn_with_state(
            edge_settings.unavailable_retry_after(),
            api::unavailable::annotate_unavailable,
        ))
        .layer(axum::middleware::from_fn_with_state(
            expected_browser_origin,
            api::auth::reject_cross_origin_cookie_mutation,
        ))
        .layer(cors)
        // Per-client-IP limits on login, /Trips/plan, /Train/by-uid and
        // public writes. See `api::rate_limit`.
        .layer(axum::middleware::from_fn_with_state(
            rate_limiter,
            api::rate_limit::enforce,
        ))
        // Delegated access, ahead of the rate limiter: routes a delegated
        // bearer to its client's verifier (D-14: only on the delegated
        // listener). Inert while DELEGATED_CLIENTS is empty. See
        // `api::auth::delegated`.
        .layer(axum::middleware::from_fn_with_state(
            app.delegated.clone(),
            api::auth::delegated::gate,
        ))
        // A personal API token (`dsp_...`) is refused here, on the public
        // and delegated listeners, before anything else reads the bearer:
        // it works only on the token listener (D-14 as amended,
        // docs/specs/personal-api-tokens.md §3.3). Always on.
        .layer(axum::middleware::from_fn(
            api::personal_tokens::refuse_on_main_listener,
        ))
        // A panicking handler answers 500 (no detail) rather than dropping
        // the connection. See `api::edge::catch_panic_layer`.
        .layer(api::edge::catch_panic_layer())
        // `private, no-store` on personal responses that set no
        // Cache-Control of their own. See `api::cache_control`.
        .layer(axum::middleware::from_fn(
            api::cache_control::default_private,
        ))
        // Test credentials likewise: a bearer naming their issuer or
        // audience is refused here, on the public and delegated listeners,
        // whether or not the feature is on (docs/test-auth.md). Always on.
        .layer(axum::middleware::from_fn_with_state(
            app.personal_tokens.test_auth.clone(),
            api::auth::test_auth::refuse_off_token_listener,
        ))
        .layer(TraceLayer::new_for_http().make_span_with(request_span))
        .with_state(app.clone());
    // The token listener's router: its own allowlisted `/v1` routes, not a
    // copy of the router above. Built only while the feature is on.
    let token_listener = app.personal_tokens.listen_addr().map(|addr| {
        let mut token_router = api::personal_tokens::router(&app, &edge_settings);
        if !numeric_ids.serves() {
            token_router = token_router.layer(axum::middleware::from_fn_with_state(
                numeric_ids,
                api::numeric_ids::withhold_numeric_ids,
            ));
        }
        (
            addr.to_string(),
            token_router
                .layer(api::edge::catch_panic_layer())
                .layer(axum::middleware::from_fn(
                    api::cache_control::default_private,
                ))
                .layer(TraceLayer::new_for_http().make_span_with(request_span))
                .with_state(app.clone()),
        )
    });
    if let Some((addr, _)) = &token_listener {
        tracing::info!(
            listen_addr = %addr,
            public_base_url = %app.personal_tokens.settings.public_base_url,
            trust_cf_connecting_ip = app.personal_tokens.settings.trust_cf_connecting_ip,
            "personal API tokens enabled: accepted only on this listener"
        );
        if !app.personal_tokens.settings.trust_cf_connecting_ip {
            // Not a startup error: a dev stack legitimately runs without a
            // trusted proxy. Behind a shared proxy every client then shares
            // one failed-authentication bucket (keyed on the socket peer).
            tracing::warn!(
                "PERSONAL_TOKENS_TRUST_CF_CONNECTING_IP is false: the failed-authentication \
                 bucket is keyed on the socket peer, which behind a proxy is one shared address"
            );
        }
    } else {
        tracing::info!("PERSONAL_TOKENS_ENABLED is false: personal API tokens are off");
    }
    if app.personal_tokens.test_auth.enabled() {
        let settings = &app.personal_tokens.test_auth.settings;
        tracing::warn!(
            issuer = %settings.issuer,
            audience = %settings.audience,
            required_group = %settings.required_group,
            "test credentials enabled: accepted only on the personal-token listener, \
             reference routes only"
        );
    } else {
        tracing::info!("TEST_AUTH_ENABLED is false: test credentials are off");
    }
    // The delegated listener's copy of the router: the same routes, with
    // every request marked as having arrived there. Only that mark lets
    // `gate` accept a delegated bearer; the public listener never sets it.
    let delegated_listener = app.delegated.listen_addr().map(|addr| {
        (
            addr.to_string(),
            api::auth::delegated::delegated_listener_router(router.clone()),
        )
    });
    if let Some((addr, _)) = &delegated_listener {
        tracing::info!(
            listen_addr = %addr,
            clients = ?app.delegated,
            "delegated access enabled: delegated bearers are accepted only on this listener"
        );
    } else if app.delegated.is_inert() {
        tracing::info!("DELEGATED_CLIENTS is empty: delegated access is off");
    } else {
        tracing::warn!(
            clients = ?app.delegated,
            "every delegated client is disabled: delegated bearers are refused and the \
             delegated listener is not bound"
        );
    }

    // Report the admin group at startup (not secret): an empty value means
    // the admin session-revocation endpoint refuses everyone.
    if app.config.admin_group.trim().is_empty() {
        tracing::info!("ADMIN_GROUP is empty: admin session revocation is disabled");
    } else {
        tracing::info!(
            admin_group = %app.config.admin_group,
            "admin session revocation enabled for this Authentik group"
        );
    }

    // MUST stay immediately before the migrations (`ds_store::migrate::run`),
    // never after.
    // `migrations/20260906140000_drop_legacy_columns.sql` IRREVERSIBLY drops
    // `train_movement_events.tracked_train_id`, `train_current_state.tracked_train_id`
    // and `tracked_trains.train_uid` -- the only columns from which a
    // pre-existing row's shared-train identity can still be recovered. On a
    // database that has not yet applied that migration and still has rows
    // whose `trains_id` was never backfilled, this refuses to start and
    // names the fix (`ds-migrate backfill-trains`), rather than
    // letting the migration run and silently lose the link. On every
    // already-contracted database -- which is every environment this plan
    // has already touched -- it is a single `_sqlx_migrations` lookup that
    // returns immediately. See
    // `crates/ds-store/src/migrate/legacy_backfill.rs`'s module doc for the full
    // required deploy sequence and for why this check cannot live inside
    // the migration file itself. `ds-migrate run` (the chart's migrate Job)
    // runs the same two steps.
    //
    // The migrations then run on their own connection, not the request
    // pool: lock_timeout 10s and a statement_timeout under the startup
    // probe's 900s budget instead of the pool's 60s, after dropping any
    // INVALID index a failed CREATE INDEX CONCURRENTLY left behind. See
    // `ds_store::migrate`.
    let migrate = || async {
        ds_store::migrate::ensure_ready_for_contract_migration(&app.database).await?;
        // MIGRATION_DATABASE_URL (the schema owner) when set, else
        // DATABASE_URL. See `ds_store::migrate::migration_url`.
        let (migration_url, migration_url_var) = ds_store::migrate::migration_url(
            &app.config.database_url,
            app.config.migration_database_url.as_deref(),
        );
        let migration_options: sqlx::postgres::PgConnectOptions = migration_url
            .parse()
            .with_context(|| format!("could not parse {migration_url_var}"))?;
        ds_store::migrate::run(
            api::app::with_dead_client_detection(migration_options),
            ds_store::migrate::MigrationSettings::from_env()?,
        )
        .await?;
        anyhow::Ok(())
    };
    // Plan task 1B.3: with API_MIGRATE_ON_STARTUP=false (the chart's
    // `api.migrateOnStartup: false`, allowed only with its migrate hook Job)
    // the Job migrates, and the api waits on its own pool for the schema and
    // grants it was built for: the schema gate (`ds_store::schema`, spec
    // §12.2). The legacy-backfill check above is the migrator's, so it is
    // skipped too.
    let gate = || async {
        ds_store::schema::wait_for_schema(&app.database, ds_store::schema::DbRole::Api, None)
            .await
            .map(drop)
    };
    let migrate_on_startup =
        parse_migrate_on_startup(std::env::var(MIGRATE_ON_STARTUP_ENV).ok().as_deref())?;
    let bind_url = app.config.bind_url.clone();
    let header_read_timeout = edge_settings.header_read_timeout();
    let drain_deadline = edge_settings.shutdown_drain();
    let loops_shutdown = shutdown.clone();
    run_startup(
        prepare_schema(migrate_on_startup, migrate, gate),
        || spawn_background_loops(&app, &loops_shutdown),
        |loops| async move {
            let listener = tokio::net::TcpListener::bind(&bind_url).await?;
            let delegated = match delegated_listener {
                Some((addr, delegated_router)) => Some((
                    tokio::net::TcpListener::bind(&addr).await?,
                    delegated_router,
                )),
                None => None,
            };
            let tokens = match token_listener {
                Some((addr, token_router)) => {
                    Some((tokio::net::TcpListener::bind(&addr).await?, token_router))
                }
                None => None,
            };
            // Installed only now: until the listener is up, SIGTERM keeps
            // its default action, so a pod stopped mid-migration or at the
            // schema gate exits at once.
            let trigger = shutdown.clone();
            tokio::spawn(async move {
                api::shutdown::wait_for_os_signal().await;
                tracing::info!("shutdown signal received");
                trigger.trigger();
            });
            serve_until_shutdown(
                listener,
                router,
                SideListeners { delegated, tokens },
                header_read_timeout,
                &shutdown,
                drain_deadline,
                loops,
            )
            .await
        },
    )
    .await
}

/// The listeners beside the public one, each bound only while its feature
/// is on: the delegated listener (D-14) and the personal-token listener
/// (D-14 as amended, docs/specs/personal-api-tokens.md).
struct SideListeners {
    delegated: Option<(tokio::net::TcpListener, axum::Router)>,
    tokens: Option<(tokio::net::TcpListener, axum::Router)>,
}

/// Serves until `shutdown` fires, then drains the connections and stops the
/// background loops side by side, both within `drain_deadline`, so the
/// loops' advisory locks are released while the last requests finish
/// rather than after.
async fn serve_until_shutdown(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    side: SideListeners,
    header_read_timeout: std::time::Duration,
    shutdown: &api::shutdown::ShutdownSignal,
    drain_deadline: std::time::Duration,
    loops: BackgroundLoops,
) -> anyhow::Result<()> {
    let stop_loops = async {
        shutdown.triggered().await;
        if tokio::time::timeout(drain_deadline, loops.stopped())
            .await
            .is_err()
        {
            tracing::warn!("the background loops did not stop within the drain deadline");
        } else {
            tracing::info!("background loops stopped; their locks are released");
        }
    };
    // The delegated listener (when bound) drains alongside the public one.
    let SideListeners { delegated, tokens } = side;
    let serve_delegated = async {
        match delegated {
            Some((listener, router)) => api::edge::serve_with_shutdown(
                listener,
                router,
                header_read_timeout,
                shutdown.triggered(),
                drain_deadline,
            )
            .await
            .map(drop),
            None => Ok(()),
        }
    };
    // So does the personal-token listener.
    let serve_tokens = async {
        match tokens {
            Some((listener, router)) => api::edge::serve_with_shutdown(
                listener,
                router,
                header_read_timeout,
                shutdown.triggered(),
                drain_deadline,
            )
            .await
            .map(drop),
            None => Ok(()),
        }
    };
    let (served, delegated_outcome, tokens_outcome, ()) = tokio::join!(
        api::edge::serve_with_shutdown(
            listener,
            router,
            header_read_timeout,
            shutdown.triggered(),
            drain_deadline,
        ),
        serve_delegated,
        serve_tokens,
        stop_loops,
    );
    served?;
    delegated_outcome?;
    tokens_outcome?;
    tracing::info!("api shut down");
    Ok(())
}

/// API-1: the startup order, isolated so it is testable. The schema first
/// ([`prepare_schema`]: migrate, or wait at the schema gate); only then the
/// background sweeps (whose first `interval` tick fires at once, so
/// spawning them earlier ran DML against a possibly un-migrated schema
/// while the migrator held its locks); only then the listener (so the
/// startup/readiness probes only pass on a ready schema). A failed
/// migration or gate starts nothing.
async fn run_startup<M, S, T, B, BF>(schema: M, spawn_background: S, serve: B) -> anyhow::Result<()>
where
    M: Future<Output = anyhow::Result<()>>,
    S: FnOnce() -> T,
    B: FnOnce(T) -> BF,
    BF: Future<Output = anyhow::Result<()>>,
{
    schema.await?;
    let background = spawn_background();
    serve(background).await
}

/// `API_MIGRATE_ON_STARTUP`: whether the api migrates at startup (plan task
/// 1B.3). Default true, as before; the chart sets it to false only with its
/// migrate hook Job (`api.migrateOnStartup`).
const MIGRATE_ON_STARTUP_ENV: &str = "API_MIGRATE_ON_STARTUP";

/// Unset or empty is true (the default); otherwise `true` or `false`, in
/// any case. Anything else is an error, so a typo cannot silently skip the
/// migrations.
fn parse_migrate_on_startup(value: Option<&str>) -> anyhow::Result<bool> {
    match value.map(str::trim) {
        None | Some("") => Ok(true),
        Some(v) if v.eq_ignore_ascii_case("true") => Ok(true),
        Some(v) if v.eq_ignore_ascii_case("false") => Ok(false),
        Some(v) => anyhow::bail!("{MIGRATE_ON_STARTUP_ENV} must be true or false, got {v:?}"),
    }
}

/// The schema step of [`run_startup`]: `migrate` when `migrate_on_startup`,
/// else the schema gate (`gate`). Only the chosen one is built and run.
async fn prepare_schema<M, MF, G, GF>(
    migrate_on_startup: bool,
    migrate: M,
    gate: G,
) -> anyhow::Result<()>
where
    M: FnOnce() -> MF,
    MF: Future<Output = anyhow::Result<()>>,
    G: FnOnce() -> GF,
    GF: Future<Output = anyhow::Result<()>>,
{
    if migrate_on_startup {
        migrate().await
    } else {
        tracing::info!("{MIGRATE_ON_STARTUP_ENV}=false: not migrating; waiting at the schema gate");
        gate().await
    }
}

/// The api's background loops (the session-cleanup one also runs the
/// dead-link prune and the personal-data retention sweep). Only called once
/// migrations have run -- see [`run_startup`].
///
/// `API_BACKGROUND_LOOPS=false` (plan 1B.7) starts none of them: the
/// ingest-writer's loops and the `apiMaintenance` `CronJob` run them instead.
///
/// The schedule-match, reconciliation and backlog-match sweeps and the
/// one-shot CORPUS crosswalk check are `ds_store::loops`, the same loops the
/// ingest-writer runs, under the same advisory locks: on one lock connection
/// held out of the api's own pool (`LockSession::from_pool`, so the
/// connection budgets are unchanged), each runs only while this process
/// holds its lock, so with the writer's loops on too each sweep runs in one
/// process at a time (spec §12.3). A held lock is kept until the process
/// is shut down (`shutdown`), when every loop stops and the lock session
/// is closed (`pg_advisory_unlock_all`), so the ingest-writer or the next
/// api pod takes the locks on its next tick. The CORPUS check takes its
/// lock only for the one run, so the writer's 10-minute loop is never kept
/// off it.
fn spawn_background_loops(app: &App, shutdown: &api::shutdown::ShutdownSignal) -> BackgroundLoops {
    // The journey break sweep plans with the api's own graph cache, so it
    // runs here whatever API_BACKGROUND_LOOPS says (the ingest-writer
    // cannot run it).
    let break_sweep = spawn_journey_break_sweep(app, shutdown);
    // The regular journeys plan sweep plans with the same graph cache, so
    // it too runs here whatever API_BACKGROUND_LOOPS says.
    let plan_sweep = spawn_regular_plan_sweep(app, shutdown);
    // The bank holidays sync is the api's own (only the api writes
    // bank_holidays), so it too runs whatever API_BACKGROUND_LOOPS says.
    let bank_holidays = spawn_bank_holidays_sync(app, shutdown);
    // Today's and tomorrow's trip-plan graphs, built ahead of requests in
    // this process's own cache (DS-225), whatever API_BACKGROUND_LOOPS says.
    let prewarm = tokio::spawn(routes::trips::prewarm_graphs(
        app.clone(),
        shutdown.triggered(),
    ));
    // The station CRS groups (`station_crs_groups`, DS-638): read now and
    // every five minutes, whatever API_BACKGROUND_LOOPS says (every api
    // process reads them; an unreadable or empty table leaves the boards,
    // filters and search as they were).
    let crs_groups = tokio::spawn(data::crs_groups::refresh_loop(
        app.database.clone(),
        shutdown.triggered(),
    ));
    // The gauge of timetable operator codes with no display name, whatever
    // API_BACKGROUND_LOOPS says (read-only, every process reports its own).
    let unnamed_operators = tokio::spawn(data::operator_groups::unnamed_gauge_loop(
        app.database.clone(),
        shutdown.triggered(),
    ));
    let break_sweep: Vec<tokio::task::JoinHandle<()>> = break_sweep
        .into_iter()
        .chain(plan_sweep)
        .chain(bank_holidays)
        .chain(std::iter::once(prewarm))
        .chain(std::iter::once(crs_groups))
        .chain(std::iter::once(unnamed_operators))
        .collect();
    if !app.config.background_loops {
        tracing::info!(
            "API_BACKGROUND_LOOPS is false: the api runs no background loops \
             (the ingest-writer and the api-maintenance CronJob run them)"
        );
        return BackgroundLoops(break_sweep);
    }
    let runner = api_loop_runner(app);
    let session = std::sync::Arc::clone(runner.session());
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = break_sweep;
    // The periodic sweeps, until shutdown; then the lock session is closed.
    tasks.push(tokio::spawn(
        runner
            .spawn(BACKGROUND_LOOP_STALL_AFTER)
            .run_until(shutdown.triggered()),
    ));
    // No lock: dropping a sweep mid-statement rolls that statement back,
    // and every step is idempotent.
    let stop = shutdown.triggered();
    let cleanup_app = app.clone();
    tasks.push(tokio::spawn(async move {
        tokio::select! {
            () = session_cleanup_sweep_loop(cleanup_app) => {}
            () = stop => {}
        }
    }));
    // One-shot, alongside them: rebuilds the CORPUS crosswalk if the stored
    // one predates the newest delivery or this build's rules (one MAX()
    // when no CORPUS), then seeds the CORPUS freshness gauge from the
    // durable marker, so the staleness alert survives restarts between
    // monthly deliveries -- unless the ingest-writer holds the loop's lock
    // (it does both every 10 minutes).
    let pool = app.database.clone();
    let stop = shutdown.triggered();
    tasks.push(tokio::spawn(async move {
        let corpus =
            ds_store::loops::corpus_crosswalk(ds_store::loops::CORPUS_CROSSWALK_DEFAULT_INTERVAL);
        tokio::select! {
            outcome = ds_store::loops::runner::run_once(&pool, &session, &corpus) => {
                if outcome == ds_store::loops::TickOutcome::Skipped {
                    tracing::info!(
                        "CORPUS crosswalk startup check skipped: another process holds its lock"
                    );
                }
            }
            // Its lock is on the shared session, which the runner task
            // closes.
            () = stop => {}
        }
    }));
    BackgroundLoops(tasks)
}

/// The journey break sweep (`api::journey_break_sweep`), when
/// `JOURNEY_BREAKS_ENABLED`: its own runner and lock session (a session
/// remembers the locks it holds, so two runners must not share one),
/// stopped by the shutdown signal like the others.
fn spawn_journey_break_sweep(
    app: &App,
    shutdown: &api::shutdown::ShutdownSignal,
) -> Option<tokio::task::JoinHandle<()>> {
    let config = api::journey_break_sweep::SweepConfig::from_env();
    tracing::info!(
        enabled = config.enabled,
        interval_secs = config.interval_secs,
        "journey break sweep (JOURNEY_BREAKS_ENABLED)"
    );
    if !config.enabled {
        return None;
    }
    let pool = app.database.clone();
    let mut runner = ds_store::loops::LoopRunner::new(
        pool.clone(),
        ds_store::loops::LockSession::from_pool(pool),
    );
    if let Err(err) = runner.register(api::journey_break_sweep::loop_spec(app.clone(), &config)) {
        tracing::error!(error = ?err, "journey break sweep not started");
        return None;
    }
    Some(tokio::spawn(
        runner
            .spawn(BACKGROUND_LOOP_STALL_AFTER)
            .run_until(shutdown.triggered()),
    ))
}

/// The regular journeys plan sweep (`api::regular_plan_sweep`), when
/// `REGULAR_PLAN_SWEEP_ENABLED`: its own runner and lock session, as the
/// break sweep has.
fn spawn_regular_plan_sweep(
    app: &App,
    shutdown: &api::shutdown::ShutdownSignal,
) -> Option<tokio::task::JoinHandle<()>> {
    let config = api::regular_plan_sweep::SweepConfig::from_env();
    tracing::info!(
        enabled = config.enabled,
        interval_secs = config.interval_secs,
        "regular plan sweep (REGULAR_PLAN_SWEEP_ENABLED)"
    );
    if !config.enabled {
        return None;
    }
    let pool = app.database.clone();
    let mut runner = ds_store::loops::LoopRunner::new(
        pool.clone(),
        ds_store::loops::LockSession::from_pool(pool),
    );
    if let Err(err) = runner.register(api::regular_plan_sweep::loop_spec(app.clone(), &config)) {
        tracing::error!(error = ?err, "regular plan sweep not started");
        return None;
    }
    Some(tokio::spawn(
        runner
            .spawn(BACKGROUND_LOOP_STALL_AFTER)
            .run_until(shutdown.triggered()),
    ))
}

/// The bank holidays sync (`api::bank_holidays_sync`), when
/// `BANK_HOLIDAYS_ENABLED`: its own runner and lock session, as the plan
/// sweep has.
fn spawn_bank_holidays_sync(
    app: &App,
    shutdown: &api::shutdown::ShutdownSignal,
) -> Option<tokio::task::JoinHandle<()>> {
    let config = api::bank_holidays_sync::SyncConfig::from_env();
    tracing::info!(
        enabled = config.enabled,
        loop_enabled = config.loop_enabled,
        interval_hours = config.interval_hours,
        "bank holidays sync (BANK_HOLIDAYS_ENABLED, BANK_HOLIDAYS_LOOP_ENABLED)"
    );
    match config.mode() {
        api::bank_holidays_sync::Mode::Off => return None,
        // The bank_holidays_sync CronJob fetches: no lock and no loop
        // cycle here, only the gauges, read from the table.
        api::bank_holidays_sync::Mode::GaugesOnly => {
            tracing::info!(
                "BANK_HOLIDAYS_LOOP_ENABLED is false: the api does not fetch bank \
                 holidays (the bank_holidays_sync CronJob does)"
            );
            return Some(tokio::spawn(api::bank_holidays_sync::gauge_loop(
                app.database.clone(),
                shutdown.triggered(),
            )));
        }
        api::bank_holidays_sync::Mode::Loop => {}
    }
    let pool = app.database.clone();
    let mut runner = ds_store::loops::LoopRunner::new(
        pool.clone(),
        ds_store::loops::LockSession::from_pool(pool.clone()),
    );
    let registered =
        api::bank_holidays_sync::loop_spec(pool, &config).and_then(|spec| runner.register(spec));
    if let Err(err) = registered {
        tracing::error!(error = ?err, "bank holidays sync not started");
        return None;
    }
    Some(tokio::spawn(
        runner
            .spawn(BACKGROUND_LOOP_STALL_AFTER)
            .run_until(shutdown.triggered()),
    ))
}

/// The tasks [`spawn_background_loops`] started; each ends once the
/// shutdown signal fires.
#[derive(Default)]
struct BackgroundLoops(Vec<tokio::task::JoinHandle<()>>);

impl BackgroundLoops {
    /// Resolves once every task has ended (after the shutdown signal).
    async fn stopped(self) {
        for task in self.0 {
            if let Err(err) = task.await {
                tracing::error!(error = ?err, "a background loop task ended abnormally");
            }
        }
    }
}

/// The api has no per-loop liveness (its `/livez` is the HTTP listener), so
/// the runner's stall tracking is unused; any value works.
const BACKGROUND_LOOP_STALL_AFTER: std::time::Duration = std::time::Duration::from_secs(3600);

/// The api's runner with its three periodic sweeps registered: the same
/// `ds_store::loops` specs, intervals and locks as the ingest-writer's.
fn api_loop_runner(app: &App) -> ds_store::loops::LoopRunner {
    let pool = app.database.clone();
    let mut runner = ds_store::loops::LoopRunner::new(
        pool.clone(),
        ds_store::loops::LockSession::from_pool(pool),
    );
    let index: ds_store::loops::CrsLineIndex =
        std::sync::Arc::new(app.schedule_crs_line_index.clone());
    let intervals = ds_store::loops::TrainLoopIntervals {
        schedule_match: std::time::Duration::from_secs(app.config.schedule_match_interval_secs),
        reconciliation: std::time::Duration::from_secs(
            app.config.reconciliation_sweep_interval_secs,
        ),
        schedule_enrichment_grace: chrono::Duration::minutes(
            app.config.schedule_enrichment_grace_minutes,
        ),
        backlog_match: std::time::Duration::from_secs(app.config.backlog_match_sweep_interval_secs),
    };
    for spec in ds_store::loops::periodic_sweeps(intervals, &index) {
        // A zero interval: the old loops panicked in `tokio::time::interval`
        // at once; now that sweep is logged and left off.
        if let Err(err) = runner.register(spec) {
            tracing::error!(error = ?err, "background loop not started");
        }
    }
    // The api's track routes queue backlog replays in train_event_outbox
    // (DS-118), which the writer's outbox loop applies. Where the api still
    // runs the loops (no writer loops), it applies them itself, under the
    // writer's lock, so with both on one process applies at a time. Not
    // with a narrowed api role: that needs API_BACKGROUND_LOOPS=false.
    if let Err(err) = runner.register(ds_store::loops::train_event_outbox(
        ds_store::loops::TRAIN_EVENT_OUTBOX_DEFAULT_INTERVAL,
        ds_store::tracking::outbox::OutboxPolicy::default(),
    )) {
        tracing::error!(error = ?err, "train-event outbox loop not started");
    }
    runner
}

/// Starts api's own internal-only `/metrics` listener on a SEPARATE port
/// from the public one `bind_url` binds -- see `metrics_port`'s own doc
/// comment in crates/api/src/data/config.rs for the full "why a second
/// listener" rationale (2026-09-25 Signal Box Audit Low finding: /metrics
/// used to be a route on the public router, reachable through the chart's
/// Ingress with no auth of its own whenever both `metrics_enabled` and
/// `ingress.api.enabled` were set).
///
/// `metrics_handle` is the SAME `PrometheusHandle` `PrometheusMetricLayerBuilder::build_pair`
/// handed back to `main` -- the request-counting `metrics_layer` stays on
/// the public router (that's what actually observes real traffic); this
/// listener only renders the shared recorder's current text exposition.
///
/// Best-effort, matching `crates/health-http::spawn_with_state`'s own
/// posture for its (also best-effort, also internal-only) `/healthz`
/// listener: a bind failure here logs and returns rather than taking down
/// the whole process -- `/metrics` is a scrape target, not something the
/// rest of `api` depends on to function.
fn spawn_metrics_listener(port: u16, metrics_handle: PrometheusHandle) {
    tokio::spawn(async move {
        let metrics_router = axum::Router::new().route(
            "/metrics",
            axum::routing::get(move || {
                let metrics_handle = metrics_handle.clone();
                async move { metrics_handle.render() }
            }),
        );
        let bind_addr = format!("0.0.0.0:{port}");
        let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
            Ok(listener) => listener,
            Err(err) => {
                tracing::error!(
                    error = ?err,
                    bind_addr,
                    "failed to bind api's internal /metrics listener"
                );
                return;
            }
        };
        if let Err(err) = axum::serve(listener, metrics_router).await {
            tracing::error!(error = ?err, "api's internal /metrics listener stopped");
        }
    });
}

/// Builds a background-sweep-loop `tokio::time::Interval`, ticking every
/// `interval_secs` -- with `MissedTickBehavior::Delay` rather than the
/// default `Burst`. Used by `session_cleanup_sweep_loop`; the three
/// train-domain sweeps' runner (`ds_store::loops`) sets `Delay` the same
/// way.
///
/// `Burst` fires every missed tick back-to-back with zero gap once a cycle
/// overruns its own interval (a slow DB sweep query, a stuck connection) --
/// exactly when the database is already struggling, it would pile up a
/// burst of immediate follow-up sweeps instead of settling back into its
/// normal cadence. `Delay` instead waits a fresh `interval_secs` from
/// whenever the overrun tick actually completes, so a slow cycle degrades
/// to a slower cadence, never a thundering-herd burst. Same fix, same
/// rationale, as `common::poller_loop`'s own
/// `poll_interval_with_delay_on_overrun`/`aggregator`'s own
/// `cycle_interval`/`enricher`'s own `ticking_interval`. Split into its own
/// function so the configuration is directly assertable in a unit test via
/// `Interval::missed_tick_behavior()`, since the missed-tick BEHAVIOR
/// itself (skipping ticks under a real overrun) isn't practically
/// observable without a slow, flaky, real-time test.
fn sweep_interval(interval_secs: u64) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// Periodic sweep deleting `sessions` rows past their `expires_at`
/// (`data::users::prune_expired_sessions`) -- part of the fix for "no
/// server-side session revocation" (2026-09-25 security review): an
/// expired row was already excluded from every lookup
/// (`get_session_with_user`'s own `WHERE expires_at > NOW()`), but
/// nothing ever actually deleted it, so the table only ever grew.
/// Same "a request/response server also runs a background interval loop"
/// pattern as the three train-domain sweeps (`ds_store::loops`). Unlike
/// those three, it takes no advisory lock: every api replica runs it (as
/// before), and the `apiMaintenance` `CronJob` replaces it (plan 1B.8),
/// behind `API_BACKGROUND_LOOPS`. This
/// sweep never resolves anything a user is waiting on, so its own
/// `session_cleanup_interval_secs` defaults to a much coarser cadence
/// (1 hour) than theirs (5 minutes).
async fn session_cleanup_sweep_loop(app: App) {
    let mut interval = sweep_interval(app.config.session_cleanup_interval_secs);
    let retention_policy = data::retention::RetentionPolicy {
        past_travel_days: app.config.past_travel_retention_days,
        regular_journey_days: app.config.regular_journey_retention_days,
        stale_push_subscription_days: app.config.stale_push_subscription_days,
        inactive_account_days: app.config.inactive_account_retention_days,
        personal_token_idle_days: app.personal_tokens.settings.idle_days,
    };
    loop {
        interval.tick().await;
        match data::users::prune_expired_sessions(&app.database).await {
            Ok(deleted) if deleted > 0 => {
                tracing::info!(deleted, "session-cleanup sweep pruned expired sessions");
            }
            Ok(_) => {}
            Err(err) => {
                tracing::error!(error = ?err, "session-cleanup sweep failed; will retry next interval");
            }
        }
        // Same hourly cadence, same "cheap, idempotent, nobody is waiting
        // on it" reasoning -- see `unlisted_links::prune_dead_links`.
        match data::unlisted_links::prune_dead_links(&app.database).await {
            Ok(deleted) if deleted > 0 => {
                tracing::info!(
                    deleted,
                    "session-cleanup sweep pruned dead share/invite links"
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::error!(error = ?err, "dead-link prune failed; will retry next interval");
            }
        }
        // Personal-data retention (UK legal audit LEG-5): past travel,
        // stale push subscriptions and (only if enabled) inactive accounts.
        // Same hourly cadence and "idempotent, retried next tick" posture.
        // See `data::retention`.
        match data::retention::prune_personal_data(
            &app.database,
            retention_policy,
            chrono::Utc::now(),
        )
        .await
        {
            Ok(outcome) if outcome.total() > 0 => {
                tracing::info!(
                    ?outcome,
                    "personal-data retention sweep pruned expired rows"
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::error!(error = ?err, "personal-data retention sweep failed; will retry next interval");
            }
        }
        // Delegated access (spec 2026-10-14 §5.3, §5.5a): grants unused for
        // 90 days, a connected app's `delegated_deletions` past 30 days,
        // the user's own (Recently deleted) past
        // RECENTLY_DELETED_RETENTION_DAYS, whether or not that feature is
        // on, expired idempotency keys and confirmation tokens. Same hourly
        // cadence.
        data::delegated::run_sweep(
            &app.database,
            chrono::Utc::now(),
            app.delegated.revoked_grant_retention_days,
            data::recently_deleted::retention_days(),
        )
        .await;
        // Personal API tokens (docs/specs/personal-api-tokens.md §8.5):
        // expired and idle tokens end, and rows a year past their end go.
        // Only while the feature is on, so turning it off and on again
        // keeps the tokens that have not expired.
        if app.personal_tokens.enabled() {
            let settings = &app.personal_tokens.settings;
            data::personal_tokens::run_sweep(
                &app.database,
                chrono::Utc::now(),
                settings.idle_days,
                settings.revoked_retention_days,
            )
            .await;
        }
        // Open journey breaks whose journey is over end here too, whether
        // or not the break sweep (`JOURNEY_BREAKS_ENABLED`) runs, so none
        // lingers on a journey page with the sweep off.
        match data::journey_breaks::expire_finished(&app.database).await {
            Ok(expired) if expired > 0 => {
                tracing::info!(expired, "maintenance sweep expired finished journey breaks");
            }
            Ok(_) => {}
            Err(err) => {
                tracing::error!(error = ?err, "journey break expiry failed; will retry next interval");
            }
        }
    }
}

#[cfg(test)]
mod run_startup_tests {
    use std::cell::RefCell;

    use super::{parse_migrate_on_startup, prepare_schema, run_startup};

    /// Runs the startup with `migrate_on_startup`, a migration and a gate
    /// that record themselves and return `migrate`/`gate`; returns the
    /// recorded steps and the startup's result.
    async fn startup(
        migrate_on_startup: bool,
        migrate: anyhow::Result<()>,
        gate: anyhow::Result<()>,
    ) -> (Vec<&'static str>, anyhow::Result<()>) {
        let steps = RefCell::new(Vec::new());
        let result = run_startup(
            prepare_schema(
                migrate_on_startup,
                || async {
                    steps.borrow_mut().push("migrate");
                    migrate
                },
                || async {
                    steps.borrow_mut().push("gate");
                    gate
                },
            ),
            || steps.borrow_mut().push("spawn sweeps"),
            // The spawn step's result is handed to the serve step.
            |()| async {
                steps.borrow_mut().push("bind");
                Ok(())
            },
        )
        .await;
        (steps.into_inner(), result)
    }

    /// API-1: migrate, then spawn the sweeps, then bind (the default).
    #[tokio::test]
    async fn migrations_run_before_the_sweeps_and_the_listener() {
        let (steps, result) = startup(true, Ok(()), Ok(())).await;
        result.unwrap();
        assert_eq!(steps, ["migrate", "spawn sweeps", "bind"]);
    }

    #[tokio::test]
    async fn a_failed_migration_starts_nothing() {
        let (steps, result) = startup(true, Err(anyhow::anyhow!("migration failed")), Ok(())).await;
        assert!(result.is_err());
        assert_eq!(steps, ["migrate"]);
    }

    /// 1B.3: with `API_MIGRATE_ON_STARTUP=false`, the schema gate (and no
    /// migration), then the sweeps, then bind.
    #[tokio::test]
    async fn the_gate_runs_before_the_sweeps_and_the_listener() {
        let (steps, result) = startup(false, Ok(()), Ok(())).await;
        result.unwrap();
        assert_eq!(steps, ["gate", "spawn sweeps", "bind"]);
    }

    #[tokio::test]
    async fn a_failed_gate_starts_nothing() {
        let (steps, result) = startup(false, Ok(()), Err(anyhow::anyhow!("timed out"))).await;
        assert!(result.is_err());
        assert_eq!(steps, ["gate"]);
    }

    /// The chart checks its values against this list, so a switch read
    /// outside clap must be named here (both default off).
    #[test]
    fn the_reject_numeric_ids_and_station_group_switches_are_listed_off() {
        let json = super::config_defaults().to_json();
        for env in ["API_REJECT_NUMERIC_IDS", "TRIP_PLAN_STATION_GROUPS"] {
            assert_eq!(json["env"][env]["default"], "false", "{env}");
        }
    }

    /// The chart's `api.tripPlanDefaultMaxChanges` is checked against this
    /// list: the default for an omitted `maxChanges` is the code default.
    #[test]
    fn the_default_max_changes_is_listed_with_its_code_default() {
        let json = super::config_defaults().to_json();
        let env = super::data::trip_planning_itinerary::DEFAULT_MAX_CHANGES_ENV;
        assert_eq!(env, "TRIP_PLAN_DEFAULT_MAX_CHANGES");
        assert_eq!(
            json["env"][env]["default"],
            super::data::trip_planning_itinerary::DEFAULT_MAX_CHANGES.to_string()
        );
    }

    /// The shadow's settings are listed with the code defaults: no sampling.
    #[test]
    fn the_station_groups_shadow_settings_are_listed_with_their_defaults() {
        let json = super::config_defaults().to_json();
        let defaults = super::data::trip_plan_shadow::Settings::default();
        assert_eq!(
            json["env"][super::data::trip_plan_shadow::SAMPLE_ENV]["default"],
            defaults.sample.to_string()
        );
        assert_eq!(
            json["env"][super::data::trip_plan_shadow::CONCURRENCY_ENV]["default"],
            defaults.concurrency.to_string()
        );
        assert_eq!(
            json["env"][super::data::trip_plan_shadow::TIMEOUT_MS_ENV]["default"],
            defaults.timeout.as_millis().to_string()
        );
    }

    /// Trimmed searches are listed, neither used nor checked (DS-1238).
    #[test]
    fn the_trimmed_search_settings_are_listed_off() {
        let json = super::config_defaults().to_json();
        for (env, name, default) in [
            (
                super::data::trip_plan_trim::ENABLED_ENV,
                "TRIP_PLAN_TRIM_ENABLED",
                "false",
            ),
            (
                super::data::trip_plan_trim::CHECK_SAMPLE_ENV,
                "TRIP_PLAN_TRIM_CHECK_SAMPLE",
                "0",
            ),
        ] {
            assert_eq!(env, name);
            assert_eq!(json["env"][env]["default"], default);
        }
        assert!(!super::data::trip_plan_trim::enabled());
        assert!(super::data::trip_plan_trim::check_sample() <= 0.0);
    }

    /// The Darwin turnaround switch is listed, off (DS-914).
    #[test]
    fn the_darwin_turnaround_switch_is_listed_off() {
        let json = super::config_defaults().to_json();
        let env = super::data::station_board::DARWIN_TURNAROUND_ENV;
        assert_eq!(env, "STATION_BOARD_DARWIN_TURNAROUND");
        assert_eq!(json["env"][env]["default"], "off");
    }

    /// The stale-Darwin note's switch and limits are listed with the code
    /// defaults (the switch off).
    #[test]
    fn the_station_board_live_note_settings_are_listed_with_their_defaults() {
        use super::data::station_board_live as live;
        let json = super::config_defaults().to_json();
        for (env, default) in [
            (live::NOTE_ENV, "false"),
            (live::STALE_SECS_ENV, "900"),
            (live::QUIET_WINDOW_ENV, "02:00-03:00"),
            (live::QUIET_STALE_SECS_ENV, "5400"),
        ] {
            assert_eq!(json["env"][env]["default"], default, "{env}");
        }
    }

    #[test]
    fn migrate_on_startup_defaults_to_true_and_rejects_typos() {
        assert!(parse_migrate_on_startup(None).unwrap());
        assert!(parse_migrate_on_startup(Some("")).unwrap());
        assert!(parse_migrate_on_startup(Some("true")).unwrap());
        assert!(parse_migrate_on_startup(Some("TRUE")).unwrap());
        assert!(!parse_migrate_on_startup(Some("false")).unwrap());
        assert!(!parse_migrate_on_startup(Some(" False ")).unwrap());
        assert!(parse_migrate_on_startup(Some("flase")).is_err());
        assert!(parse_migrate_on_startup(Some("0")).is_err());
    }
}

#[cfg(test)]
mod sweep_interval_tests {
    use super::sweep_interval;

    /// Regression for the "L1 -- `MissedTickBehavior::Burst` still default"
    /// finding: `session_cleanup_sweep_loop` must opt into `Delay`, not
    /// leave `Burst` as the default, so an overrun sweep doesn't fire a
    /// burst of back-to-back catch-up cycles against the database (the
    /// train-domain sweeps' runner, `ds_store::loops::runner::run_loop`,
    /// does the same).
    #[tokio::test]
    async fn sweep_interval_defaults_to_delay_not_burst_on_a_missed_tick() {
        let interval = sweep_interval(60);
        assert_eq!(
            interval.missed_tick_behavior(),
            tokio::time::MissedTickBehavior::Delay
        );
    }
}

#[cfg(test)]
mod unmatched_route_endpoint_label_tests {
    use super::unmatched_route_endpoint_label;

    // 2026-09-26 unbounded-metric-cardinality regression: the whole point
    // of this function is that its OUTPUT never varies with its input --
    // that's what caps the `endpoint` label to one extra value instead of
    // one per distinct request path a caller can make up.
    #[test]
    fn always_returns_the_same_constant_label() {
        let inputs = [
            "/",
            "/wp-login.php",
            "/.env",
            "/.git/config",
            "/actuator/health",
            "/Journeys/shared/some-real-looking-token",
            "",
        ];
        let labels: std::collections::HashSet<String> = inputs
            .iter()
            .map(|path| unmatched_route_endpoint_label(path))
            .collect();
        assert_eq!(
            labels.len(),
            1,
            "every distinct unmatched path must collapse to the same label, got {labels:?}"
        );
    }

    #[test]
    fn does_not_echo_a_long_adversarial_path_into_the_label() {
        // A caller can make the raw request path arbitrarily long (up to
        // whatever axum/hyper's own URI-length limits allow) -- proving
        // this stays a short constant, not something sized by the input,
        // is the other half of "bounded," not just "same for every input."
        let adversarial = "/".to_string() + &"x".repeat(8192);
        let label = unmatched_route_endpoint_label(&adversarial);
        assert_eq!(label, "/{unmatched}");
        assert!(label.len() < 32);
    }
}

#[cfg(test)]
mod request_span_tests {
    use std::sync::{Arc, Mutex};

    use axum::routing::{get, post};
    use tower::ServiceExt;

    use super::{loggable_request_uri, redact_unmatched_path, request_span};

    /// Runs `uri` through a router shaped like the real one (the same
    /// `Router::layer` placement, nested `/public`) and returns what the
    /// span recorded as `uri`.
    async fn logged_uri(method: &str, uri: &str) -> String {
        let seen = Arc::new(Mutex::new(None::<String>));
        let seen_in_layer = seen.clone();
        let public = axum::Router::new()
            .route("/groups/join/{token}", get(|| async {}).post(|| async {}))
            .route("/auth/callback", get(|| async {}))
            .route("/reference/stations/nearest", get(|| async {}));
        let router = axum::Router::new()
            .route("/Journeys/shared/{token}", get(|| async {}))
            .route("/Journeys/{id}", post(|| async {}))
            .nest("/public", public)
            .layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let seen = seen_in_layer.clone();
                    async move {
                        *seen.lock().unwrap() = Some(loggable_request_uri(
                            request.uri(),
                            request.extensions().get::<axum::extract::MatchedPath>(),
                        ));
                        // The real span builder must accept the same request.
                        let _span = request_span(&request);
                        next.run(request).await
                    }
                },
            ));
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        router.oneshot(request).await.unwrap();
        seen.lock().unwrap().clone().expect("the layer ran")
    }

    /// API-3: a group invite token never reaches the log.
    #[tokio::test]
    async fn a_group_join_token_is_logged_as_the_route_template() {
        for method in ["GET", "POST"] {
            let logged = logged_uri(method, "/public/groups/join/secret-invite-123").await;
            assert_eq!(logged, "/public/groups/join/{token}");
        }
    }

    #[tokio::test]
    async fn a_journey_share_token_is_logged_as_the_route_template() {
        let logged = logged_uri("GET", "/Journeys/shared/super-secret-token-123").await;
        assert_eq!(logged, "/Journeys/shared/{token}");
    }

    /// API-3: the OIDC code and state are in the query string, which is never
    /// logged.
    #[tokio::test]
    async fn the_oidc_callback_query_is_not_logged() {
        let logged = logged_uri("GET", "/public/auth/callback?code=abc123&state=xyz789").await;
        assert_eq!(logged, "/public/auth/callback");
    }

    /// LEG-7: coordinates in the query string are never logged.
    #[tokio::test]
    async fn coordinates_in_the_query_are_not_logged() {
        let logged = logged_uri(
            "GET",
            "/public/reference/stations/nearest?lat=51.5074&lon=-0.1278",
        )
        .await;
        assert!(!logged.contains("51.5074"), "{logged}");
        assert!(!logged.contains('?'), "{logged}");
    }

    #[tokio::test]
    async fn an_unmatched_path_is_logged_without_its_query() {
        let logged = logged_uri("GET", "/wp-login.php?user=admin").await;
        assert_eq!(logged, "/wp-login.php");
    }

    /// A trailing-slash variant of a real token URL matches no route, so it
    /// takes the unmatched branch; the token is still redacted.
    #[tokio::test]
    async fn an_unmatched_token_url_is_still_redacted() {
        let logged = logged_uri("GET", "/public/groups/join/secret-invite-123/").await;
        assert_eq!(logged, "/public/groups/join/[REDACTED]");
        assert!(!logged.contains("secret-invite-123"));
        let logged = logged_uri("GET", "/Journeys/shared/tok/extra").await;
        assert_eq!(logged, "/Journeys/shared/[REDACTED]");
    }

    #[test]
    fn a_long_unmatched_path_is_capped() {
        let long = "/".to_string() + &"x".repeat(5000);
        let logged = redact_unmatched_path(&long);
        assert!(logged.len() < 220, "{}", logged.len());
        assert!(logged.ends_with("[...]"));
    }

    #[test]
    fn the_bare_share_prefix_is_left_alone() {
        assert_eq!(
            redact_unmatched_path("/Journeys/shared/"),
            "/Journeys/shared/"
        );
    }
}
