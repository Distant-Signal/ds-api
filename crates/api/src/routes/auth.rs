//! `/public/auth/...`: OIDC login/callback/logout and session-status
//! check. Mounted under `/public` so the existing Next.js proxy forwards
//! `/api/auth/*` unmodified -- see
//! docs/superpowers/specs/2026-08-28-user-accounts-sso-design.md's Auth
//! routes section and Task 8's proxy fix (required for the redirects and
//! cookies this module issues to actually reach the browser).

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::{Deserialize, Serialize};

use crate::app::{App, Router};
use crate::auth::{self, AuthenticatedUser, SessionProbeUser};
use crate::data::users;

/// Suffix of `distant_signal_api_users_created_total`: incremented once per
/// brand-new `users` row, i.e. a first sign-in (`users::User::created`).
pub(crate) const USERS_CREATED_METRIC: &str = "api_users_created_total";

/// Registers [`USERS_CREATED_METRIC`] at 0 at startup, so an alert's
/// `increase()` sees the first sign-up after a restart.
pub fn register_user_metrics() {
    metrics::counter!(ds_runtime::metrics::metric_name(USERS_CREATED_METRIC)).increment(0);
    metrics::counter!(ds_runtime::metrics::metric_name(
        users::MISSING_NAME_CLAIMS_METRIC
    ))
    .increment(0);
}

pub fn router() -> Router {
    Router::new()
        .route("/auth/login", axum::routing::get(login))
        .route("/auth/callback", axum::routing::get(callback))
        .route("/auth/logout", axum::routing::post(logout))
        .route("/auth/session", axum::routing::get(session))
        .route(
            "/auth/sessions/revoke-others",
            axum::routing::post(revoke_other_sessions),
        )
        .route(
            "/auth/logout-everywhere",
            axum::routing::post(logout_everywhere),
        )
        .route(
            "/auth/backchannel-logout",
            axum::routing::post(backchannel_logout).layer(axum::extract::DefaultBodyLimit::max(
                BACKCHANNEL_MAX_BODY_BYTES,
            )),
        )
}

/// The session cookie's `Max-Age`: the absolute session cap
/// (`session_max_age_days`), not the idle timeout. The idle timeout slides
/// server-side (`auth::AuthenticatedUser`), but a slide can't reliably reach
/// the browser as a re-issued cookie: most authenticated requests are the
/// frontend's server-side fetches (`frontend/lib/api.ts`), whose
/// `Set-Cookie` never reaches the browser. A cookie that expired at the idle
/// timeout would still log out a user active every day; one that lasts to
/// the cap never ends before the server-side session can, and once the
/// session has ended the stale cookie only names a session that no longer
/// exists.
fn session_cookie_max_age_secs(app: &App) -> i64 {
    users::SessionLifetime::from_config(&app.config).cookie_max_age_secs()
}

/// Whether the `Secure` cookie attribute is appropriate for the browser
/// this app is actually serving. `sso_redirect_url` is the one config
/// value that's already the real, operator-set, browser-facing callback
/// origin (e.g. `http://localhost:3000/...` in local dev, a real
/// `https://...` URL in any deployed environment) -- a `Secure` cookie is
/// unconditionally rejected by the browser when the page isn't served
/// over HTTPS, confirmed live against local dev before this existed (every
/// `Set-Cookie` here used to hardcode `Secure`, so login could never
/// actually set a cookie over plain `http://localhost:3000`).
fn cookie_secure(app: &App) -> bool {
    app.config.sso_redirect_url.starts_with("https://")
}

#[derive(Deserialize)]
struct LoginParams {
    return_to: Option<String>,
    /// `1` or `true`: ask the identity provider for a new login
    /// (`prompt=login` and a short `max_age`). Used by the account deletion
    /// screen to satisfy `recent_login_required`.
    reauth: Option<String>,
    /// The way of logging in the user chose: `discord`, `google`,
    /// `microsoft` or `staff`. Anything else is ignored, and so is this
    /// with `reauth`.
    with: Option<String>,
}

/// Whether the login request asks for forced re-authentication.
fn wants_reauth(raw: Option<&str>) -> bool {
    matches!(raw, Some("1" | "true"))
}

/// The `return_to` to persist for this login attempt: the captured value
/// if it validates, else `None` -- silently discarded, never a reason to
/// fail the attempt (see this plan's Global Constraints: fallback is
/// always silent).
fn captured_return_to(raw: Option<&str>) -> Option<String> {
    raw.and_then(auth::validate_return_to)
}

#[expect(
    clippy::expect_used,
    reason = "cookie and filename header values are built from header-safe ASCII"
)]
async fn login(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    // A hard `Query<LoginParams>` extractor would reject the whole request
    // with a user-visible 400 on a malformed query string (e.g. a
    // duplicate `return_to`), which would abort the OIDC flow before this
    // body even runs -- a genuine regression, and a violation of "fallback
    // is always silent". Extracting as a `Result` instead means axum
    // always calls this handler; a malformed query string just becomes
    // `Err`, handled below identically to "no return_to was sent".
    params: Result<Query<LoginParams>, axum::extract::rejection::QueryRejection>,
) -> Response {
    // Defense in depth against the DB-write churn this route's own
    // `insert_login_state` sweep makes non-free (see that function's doc
    // comment): a genuine top-level navigation here (a user clicking a
    // real "Log in" link) legitimately carries NO `Origin` header at all --
    // browsers only attach `Origin` to a top-level GET navigation in a
    // handful of cross-site cases, unlike a POST, which always carries one
    // -- so this can't use the strict "Origin-or-Referer-required" check
    // `logout` below uses without rejecting real logins. What it CAN
    // reject without any false positives: an `Origin` header that IS
    // present but names a different site entirely, which is exactly the
    // shape a cross-origin `fetch`/XHR (as opposed to a real navigation)
    // hitting this endpoint would carry. Absence of `Origin` is therefore
    // treated as "can't tell, allow" here, not "reject" -- deliberately
    // asymmetric with `logout`'s own check.
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok())
        && Some(origin) != auth::expected_browser_origin(&app.config.sso_redirect_url).as_deref()
    {
        tracing::warn!(
            origin,
            "login rejected: Origin header names a different site"
        );
        return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
    }

    let params = params.ok().map(|Query(p)| p);
    let force_reauth = wants_reauth(params.as_ref().and_then(|p| p.reauth.as_deref()));
    // A forced login is for the account that is logged in here now. The
    // callback checks that it is the one that comes back.
    let mut account = None;
    if force_reauth {
        match session_owner(&app, &headers).await {
            Ok(Some(owner)) => account = Some(owner),
            Ok(None) => {
                let return_to = captured_return_to(params.and_then(|p| p.return_to).as_deref());
                return login_failed_redirect(&post_login_target(
                    return_to.as_deref(),
                    &app.config.sso_post_login_redirect_url,
                ));
            }
            Err(response) => return *response,
        }
    }
    let option = params
        .as_ref()
        .and_then(|p| p.with.as_deref())
        .and_then(auth::oidc::LoginOption::from_param);
    let (url, pkce_verifier, csrf_state, nonce) =
        match app.oidc.authorize_url(force_reauth, option).await {
            Ok(v) => v,
            Err(err) => {
                tracing::error!(error = ?err, "OIDC discovery/authorize_url failed");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "login temporarily unavailable",
                )
                    .into_response();
            }
        };

    // An invalid or malicious return_to -- including a query string that
    // failed to deserialize at all -- is discarded at the door and never
    // persisted: insert_login_state receives None for it, exactly as if
    // the parameter had never been sent.
    let return_to = captured_return_to(params.and_then(|p| p.return_to).as_deref());

    let stored_state = match account {
        Some(user_id) => auth::oidc::state_for_account(csrf_state.secret(), &user_id),
        None => csrf_state.secret().clone(),
    };
    let login_state_id = auth::generate_session_token();
    if let Err(err) = users::insert_login_state(
        &app.database,
        &login_state_id,
        pkce_verifier.secret(),
        nonce.secret(),
        &stored_state,
        return_to.as_deref(),
    )
    .await
    {
        if let Some(unavailable) = crate::unavailable::response_for(&err) {
            return unavailable.into_response();
        }
        tracing::error!(error = ?err, "failed to store login state");
        return (StatusCode::INTERNAL_SERVER_ERROR, "login failed").into_response();
    }

    let mut response = Redirect::temporary(url.as_str()).into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&auth::set_cookie_header(
            auth::LOGIN_STATE_COOKIE_NAME,
            &login_state_id,
            900,
            cookie_secure(&app),
        ))
        .expect("cookie header value is always valid ASCII"),
    );
    response
}

#[derive(Deserialize)]
struct CallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// The post-login redirect target: the stored `return_to` if it still
/// validates (re-checked here, defense in depth), else the operator's
/// static fallback.
fn post_login_target(stored_return_to: Option<&str>, fallback: &str) -> String {
    stored_return_to
        .and_then(auth::validate_return_to)
        .unwrap_or_else(|| fallback.to_string())
}

/// A `303` back to the site with `login=failed` appended, for a callback
/// that could not complete (the `IdP` reported an error, or the code
/// exchange failed). Not a `5xx`: both are reachable by an unauthenticated
/// visitor.
fn login_failed_redirect(target: &str) -> Response {
    let (base, fragment) = match target.split_once('#') {
        Some((base, fragment)) => (base, Some(fragment)),
        None => (target, None),
    };
    let separator = if base.contains('?') { '&' } else { '?' };
    let mut location = format!("{base}{separator}login=failed");
    if let Some(fragment) = fragment {
        location.push('#');
        location.push_str(fragment);
    }
    Redirect::to(&location).into_response()
}

/// The user whose live session this browser carries, if any. `Err` is the
/// response for a lookup that failed.
async fn session_owner(
    app: &App,
    headers: &axum::http::HeaderMap,
) -> Result<Option<String>, Box<Response>> {
    let Some(token) = auth::parse_cookie(headers, auth::SESSION_COOKIE_NAME) else {
        return Ok(None);
    };
    match users::get_session_with_user(&app.database, &auth::hash_session_token(&token)).await {
        Ok(user) => Ok(user.map(|user| user.id)),
        Err(err) => {
            if let Some(unavailable) = crate::unavailable::response_for(&err) {
                return Err(Box::new(unavailable.into_response()));
            }
            tracing::error!(error = ?err, "session lookup for a re-authentication failed");
            Err(Box::new(
                (StatusCode::INTERNAL_SERVER_ERROR, "login failed").into_response(),
            ))
        }
    }
}

/// [`login_failed_redirect`] for a callback whose login state is already
/// consumed: it goes to the stored `return_to` (re-validated) or the
/// operator's fallback, and clears the login-state cookie too.
#[expect(
    clippy::expect_used,
    reason = "cookie header values are built from header-safe ASCII"
)]
fn consumed_login_failed(app: &App, stored_return_to: Option<&str>) -> Response {
    let target = post_login_target(stored_return_to, &app.config.sso_post_login_redirect_url);
    let mut response = login_failed_redirect(&target);
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&auth::clear_cookie_header(
            auth::LOGIN_STATE_COOKIE_NAME,
            cookie_secure(app),
        ))
        .expect("cookie header value is always valid ASCII"),
    );
    response
}

/// Deliberately carries NO `Origin`/`Referer` check, unlike `login` and
/// `logout` in this same module (2026-09-25 Low-severity auth-core
/// review). The whole point of this route is that the browser arrives
/// here via a cross-origin, top-level GET redirect FROM the `IdP`
/// (Authentik) -- a legitimate callback's `Referer` therefore names
/// Authentik's own origin, never this app's, and `Origin` is essentially
/// never sent on a top-level GET navigation at all. A same-origin check
/// here would either always fail-reject genuine logins (if compared
/// against this app's own origin) or provide no real signal (if merely
/// checked for presence). This route's actual, and stronger, CSRF defense
/// is already in place: the `state` query parameter Authentik echoes back
/// must match `csrf_state`, a random value bound to the `login_state_id`
/// stored server-side and named only by the `HttpOnly`/`SameSite=Lax`
/// login-state cookie set by `login` above (see the `state_to_expect`
/// check below) -- functionally the `OAuth2` spec's own standard
/// answer to this exact CSRF concern, and strictly harder to forge than an
/// `Origin` header (which some HTTP clients let a caller set arbitrarily)
/// would add on top of it.
#[expect(
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "cookie and filename header values are built from header-safe ASCII; long but linear; splitting it would scatter its shared state across helpers"
)]
async fn callback(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Query(params): Query<CallbackParams>,
) -> Response {
    if let Some(error) = params.error {
        tracing::warn!(oidc_error = %error, "SSO server returned an error to the callback");
        // A redirect, not a 5xx: an unauthenticated visitor can supply any
        // `error` here, and must not be able to mint origin 5xx responses.
        return login_failed_redirect(&app.config.sso_post_login_redirect_url);
    }
    let (Some(code), Some(state)) = (params.code, params.state) else {
        return (StatusCode::BAD_REQUEST, "missing code or state").into_response();
    };

    let Some(login_state_id) = auth::parse_cookie(&headers, auth::LOGIN_STATE_COOKIE_NAME) else {
        return (StatusCode::BAD_REQUEST, "missing login state cookie").into_response();
    };
    // Peek (read-only) FIRST, and only actually consume (delete) the row
    // once `state` has been compared successfully below -- 2026-09-26
    // Repeater Signal review, L3. The previous ordering deleted the row
    // unconditionally before ever comparing it, so a cross-site top-level
    // GET to this callback (Lax cookies still ride along, carrying the
    // victim's own login-state cookie) with ANY `state` value -- the
    // attacker need not guess the correct one -- burned the victim's real,
    // in-flight login attempt for free, forcing them to restart it. See
    // `users::peek_login_state`'s own doc comment.
    let stored = match users::peek_login_state(&app.database, &login_state_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                "login state expired or already used",
            )
                .into_response();
        }
        Err(err) => {
            if let Some(unavailable) = crate::unavailable::response_for(&err) {
                return unavailable.into_response();
            }
            tracing::error!(error = ?err, "login state lookup failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "login failed").into_response();
        }
    };
    if auth::oidc::state_to_expect(&stored.csrf_state) != state {
        tracing::warn!("OIDC callback state mismatch -- possible CSRF attempt or stale link");
        // Deliberately does NOT consume the row: a mismatched `state` here
        // -- whether a stale link or a cross-site attempt that never had
        // to guess the real value -- must not cost the legitimate,
        // in-flight login attempt this row belongs to. Only a successful
        // comparison (below) consumes it.
        return (StatusCode::BAD_REQUEST, "state mismatch").into_response();
    }
    // The comparison succeeded -- now, and only now, actually consume the
    // row (single-use enforcement). `Ok(None)` here means it vanished
    // between the peek above and this delete (e.g. a concurrent duplicate
    // request, with the same valid state, already consumed it, or the
    // 15-minute window elapsed in between) -- treated identically to the
    // peek's own "expired or already used" case.
    match users::consume_login_state(&app.database, &login_state_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                "login state expired or already used",
            )
                .into_response();
        }
        Err(err) => {
            if let Some(unavailable) = crate::unavailable::response_for(&err) {
                return unavailable.into_response();
            }
            tracing::error!(error = ?err, "login state consumption failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "login failed").into_response();
        }
    }

    let exchange_result = app
        .oidc
        .exchange_code(
            code,
            openidconnect::PkceCodeVerifier::new(stored.pkce_verifier),
            &openidconnect::Nonce::new(stored.nonce),
        )
        .await;
    // The refresh token is deliberately dropped rather than persisted:
    // nothing in this plan consumes one (no silent renewal), and
    // `users::insert_session` explains why storing an unused live IdP
    // credential is not worth the blast radius. `exchange_code` still
    // surfaces it so the eventual refresh work has nothing to re-plumb.
    let exchanged = match exchange_result {
        Ok(result) => result,
        Err(err) => {
            tracing::warn!(error = ?err, "OIDC code exchange failed");
            return consumed_login_failed(&app, stored.return_to.as_deref());
        }
    };

    let auth::oidc::ExchangedLogin {
        identity,
        refresh_token: _refresh_token,
        auth_time,
    } = exchanged;

    // A login that forced re-authentication (`?reauth=1`, marked on its
    // `state`) has to be a new login at the provider, for the account that
    // was logged in here when it started. It is refused when the provider's
    // `auth_time` is missing, older than the recent-login window or well ahead
    // of our clock, when it is for another account, and when this browser has
    // been logged in to another account since. The session it started with may
    // have ended by now, which is no reason (`oidc::state_for_account`).
    if stored
        .csrf_state
        .starts_with(auth::oidc::REAUTH_STATE_PREFIX)
    {
        let window = chrono::Duration::minutes(app.config.session_recent_login_minutes);
        if !auth::oidc::auth_time_is_fresh(auth_time, chrono::Utc::now(), window) {
            tracing::warn!(
                "re-authentication refused: the provider's auth_time is missing or not recent"
            );
            return consumed_login_failed(&app, stored.return_to.as_deref());
        }
        if !auth::oidc::state_is_for_account(&stored.csrf_state, &identity.sub) {
            tracing::warn!("re-authentication refused: not the account that started it");
            return consumed_login_failed(&app, stored.return_to.as_deref());
        }
        match session_owner(&app, &headers).await {
            Ok(Some(owner)) if owner != identity.sub => {
                tracing::warn!("re-authentication refused: another account has logged in here");
                return consumed_login_failed(&app, stored.return_to.as_deref());
            }
            Ok(_) => {}
            Err(response) => return *response,
        }
    }

    // LEG-6: store only the groups something reads, not every group the
    // IdP asserts. Rows written before this are trimmed at the next login.
    let mut identity = identity;
    identity.groups =
        users::retain_allowed_groups(&identity.groups, &app.config.stored_group_allowlist());

    let user = match users::upsert_user(&app.database, &identity).await {
        Ok(u) => u,
        Err(err) => {
            if let Some(unavailable) = crate::unavailable::response_for(&err) {
                return unavailable.into_response();
            }
            tracing::error!(error = ?err, "failed to upsert user");
            return (StatusCode::INTERNAL_SERVER_ERROR, "login failed").into_response();
        }
    };
    if user.created {
        // Sign-up is open (Authentik's Discord source self-enrols anyone),
        // so this is the signal a signup-spike alert watches.
        metrics::counter!(ds_runtime::metrics::metric_name(USERS_CREATED_METRIC)).increment(1);
    }

    let session_token = auth::generate_session_token();
    // L6 (2026-09-26 review): the session this browser was already carrying
    // (if any) is ended in the same transaction, rather than left live for
    // the rest of its TTL behind the cookie this response overwrites. See
    // `users::replace_session`.
    let prior_session_hash = auth::parse_cookie(&headers, auth::SESSION_COOKIE_NAME)
        .map(|token| auth::hash_session_token(&token));
    let insert_result = users::replace_session(
        &app.database,
        prior_session_hash.as_deref(),
        &auth::hash_session_token(&session_token),
        &user.id,
        app.config.session_ttl_days,
        auth_time,
    )
    .await;
    match insert_result {
        Ok(replaced_owner) => {
            use crate::session_events::{
                CreateReason, RevokeReason, record_created, record_revoked,
            };
            let reason = if stored
                .csrf_state
                .starts_with(auth::oidc::REAUTH_STATE_PREFIX)
            {
                CreateReason::Reauth
            } else {
                CreateReason::Login
            };
            record_created(reason, &user.id);
            if let Some(owner) = replaced_owner {
                record_revoked(RevokeReason::LoginReplaced, Some(&owner), 1);
            }
        }
        Err(err) => {
            if let Some(unavailable) = crate::unavailable::response_for(&err) {
                return unavailable.into_response();
            }
            tracing::error!(error = ?err, "failed to create session");
            return (StatusCode::INTERNAL_SERVER_ERROR, "login failed").into_response();
        }
    }

    let max_age = session_cookie_max_age_secs(&app);
    // Re-validate stored.return_to again here (defense in depth -- cheap,
    // and guards against any future code path that might write to that
    // column without going through login()'s own validation), not just
    // trust that it was already validated once at insert time.
    let target = post_login_target(
        stored.return_to.as_deref(),
        &app.config.sso_post_login_redirect_url,
    );
    let mut response = Redirect::temporary(&target).into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&auth::set_cookie_header(
            auth::SESSION_COOKIE_NAME,
            &session_token,
            max_age,
            cookie_secure(&app),
        ))
        .expect("cookie header value is always valid ASCII"),
    );
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&auth::clear_cookie_header(
            auth::LOGIN_STATE_COOKIE_NAME,
            cookie_secure(&app),
        ))
        .expect("cookie header value is always valid ASCII"),
    );
    response
}

/// What `POST /auth/logout` answers when logging out also ends the identity
/// provider's session in this browser. Without that, it is a `204`.
#[derive(Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LogoutResponse {
    /// The identity provider's page that ends its session in this browser
    /// and returns to the site: an absolute `https` URL with no query, the
    /// same for everyone.
    login_service_logout_url: String,
    /// Whether that page answered just now. If not, the person is logged out
    /// of Distant Signal but may still be logged in to the provider here, so
    /// say so instead of sending them there. Asking again is safe: logging
    /// out without a session answers the same.
    login_service_reachable: bool,
}

/// Ends the session this browser's cookie names, always first and whatever
/// the identity provider does. Then says where the provider's own session in
/// this browser is ended (`SSO_BROWSER_LOGOUT_URL`), so that the next person
/// at a shared computer can't get in with one press. Other devices and
/// connected apps are left alone (docs/session-revocation.md, "Log out").
async fn logout(State(app): State<App>, headers: axum::http::HeaderMap) -> Response {
    // Belt-and-suspenders CSRF defense in depth (2026-09-25 Low-severity
    // auth-core review), on top of the existing `SameSite=Lax` posture
    // `main.rs`'s CORS comment already relies on: `logout` is a `POST`
    // that acts on whatever session cookie the browser happens to attach,
    // exactly the shape a CSRF-vulnerable endpoint takes if `SameSite`
    // alone (enforced entirely client-side, nothing backing it up
    // server-side) is its only guard. Mirrors the retired frontend consent
    // bridge's `isSameOriginRequest` (see `auth::is_same_origin`) -- the
    // strict form (unlike `login` above): a
    // real POST always carries an `Origin` or `Referer` header, so
    // rejecting when neither is present has no legitimate-request cost
    // here the way it would on a plain top-level GET navigation.
    let expected_origin = auth::expected_browser_origin(&app.config.sso_redirect_url);
    if let Some(expected_origin) = expected_origin.as_deref()
        && !auth::is_same_origin(
            headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()),
            headers.get(header::REFERER).and_then(|v| v.to_str().ok()),
            expected_origin,
        )
    {
        tracing::warn!("logout rejected: Origin/Referer did not match this app's own origin");
        return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
    }

    // If the session cookie is missing or already invalid, logout is still a
    // no-op success (idempotent), not an error.
    let deleted = match auth::parse_cookie(&headers, auth::SESSION_COOKIE_NAME) {
        Some(token) => users::delete_session(&app.database, &auth::hash_session_token(&token))
            .await
            .map(|owner| {
                crate::session_events::record_revoked(
                    crate::session_events::RevokeReason::UserLogout,
                    owner.as_deref(),
                    u64::from(owner.is_some()),
                );
            }),
        None => Ok(()),
    };
    let next = match app.logout_everywhere.browser_logout() {
        // Only once the session here is gone: nothing below can keep it alive.
        Some(page) if deleted.is_ok() => Some(LogoutResponse {
            login_service_logout_url: page.url().to_string(),
            login_service_reachable: page.reachable().await,
        }),
        _ => None,
    };
    logout_response(deleted, next, cookie_secure(&app))
}

/// DB2-23: the cookie is cleared only once the server-side session row is
/// gone. Clearing it after a failed `delete_session` told the browser it was
/// logged out while the session stayed valid for the rest of its TTL to
/// anyone holding the token. A failure is a 500 with the cookie left in
/// place, so the user still sees they're logged in and can retry.
#[expect(
    clippy::expect_used,
    reason = "cookie and filename header values are built from header-safe ASCII"
)]
fn logout_response(
    deleted: anyhow::Result<()>,
    next: Option<LogoutResponse>,
    secure: bool,
) -> Response {
    if let Err(err) = deleted {
        if let Some(unavailable) = crate::unavailable::response_for(&err) {
            return unavailable.into_response();
        }
        tracing::error!(
            error = ?err,
            "failed to delete session on logout; keeping the cookie so the user can retry"
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "logout failed; please try again",
        )
            .into_response();
    }
    let mut response = match next {
        Some(next) => Json(next).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&auth::clear_cookie_header(
            auth::SESSION_COOKIE_NAME,
            secure,
        ))
        .expect("cookie header value is always valid ASCII"),
    );
    response
}

/// Optional body of `POST /auth/sessions/revoke-others`. Every flag is
/// off unless sent: a calendar feed link, a personal API token and the share
/// and invite links exist to keep working across the user's own logouts, so
/// ending other sessions leaves them alone by default.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent opt-in flags, one per kind of credential or link"
)]
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RevokeOthersRequest {
    /// Also revoke the calendar feed link.
    revoke_calendar_feed: bool,
    /// Also revoke every personal API token.
    revoke_personal_tokens: bool,
    /// Also revoke the journey share links the user created.
    revoke_share_links: bool,
    /// Also revoke the group invite links the user created.
    revoke_invite_links: bool,
}

/// "Log out everywhere" (M14/L6, 2026-09-26 Repeater Signal review): ends
/// every session the caller currently holds -- other devices/browsers
/// included -- and reissues a fresh one for the request making this call,
/// so the visitor isn't logged out of their own account-settings action
/// along with everything else. The real fix for two related gaps this
/// review found: authz data (`groups`) was frozen at login for the full
/// `session_ttl_days` session lifetime with no way to end it early, and
/// there was no user-reachable "log out everywhere" action at all -- only
/// waiting out a session's own TTL.
///
/// Same strict Origin/Referer CSRF guard as `logout` above, and for the
/// same reason: a state-changing `POST` acting on the caller's own
/// account, backed by nothing but `SameSite=Lax` otherwise.
#[expect(
    clippy::expect_used,
    reason = "cookie and filename header values are built from header-safe ASCII"
)]
async fn revoke_other_sessions(
    State(app): State<App>,
    user: AuthenticatedUser,
    headers: axum::http::HeaderMap,
    body: Option<Json<RevokeOthersRequest>>,
) -> Response {
    let expected_origin = auth::expected_browser_origin(&app.config.sso_redirect_url);
    if let Some(expected_origin) = expected_origin.as_deref()
        && !auth::is_same_origin(
            headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()),
            headers.get(header::REFERER).and_then(|v| v.to_str().ok()),
            expected_origin,
        )
    {
        tracing::warn!(
            "logout-everywhere rejected: Origin/Referer did not match this app's own origin"
        );
        return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
    }

    let body = body.map(|Json(body)| body).unwrap_or_default();
    let new_token = match users::invalidate_all_sessions_and_reissue(
        &app.database,
        &user.id,
        users::SessionLifetime::from_config(&app.config),
        user.login_at,
        user.authenticated_at,
        users::RevokeOthersOptions {
            calendar_feed: body.revoke_calendar_feed,
            personal_tokens: body.revoke_personal_tokens,
            share_links: body.revoke_share_links,
            invite_links: body.revoke_invite_links,
        },
    )
    .await
    {
        Ok(reissued) => {
            crate::session_events::record_revoked(
                crate::session_events::RevokeReason::RevokeOthers,
                Some(&user.id),
                reissued.sessions_deleted,
            );
            crate::session_events::record_created(
                crate::session_events::CreateReason::RevokeOthersReissue,
                &user.id,
            );
            reissued.token
        }
        Err(err) => {
            if let Some(unavailable) = crate::unavailable::response_for(&err) {
                return unavailable.into_response();
            }
            tracing::error!(error = ?err, "failed to invalidate and reissue sessions");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to log out other sessions",
            )
                .into_response();
        }
    };

    let max_age = session_cookie_max_age_secs(&app);
    let mut response = StatusCode::NO_CONTENT.into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&auth::set_cookie_header(
            auth::SESSION_COOKIE_NAME,
            &new_token,
            max_age,
            cookie_secure(&app),
        ))
        .expect("cookie header value is always valid ASCII"),
    );
    response
}

/// What `POST /auth/logout-everywhere` answers: where to send the browser
/// to end its identity provider session too.
#[derive(Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LogoutEverywhereResponse {
    /// The identity provider's end-session URL (`SSO_END_SESSION_URL`), an
    /// absolute `https` URL with no query. The site navigates the browser
    /// to it; the provider then ends this browser's login session and sends
    /// the back-channel logout.
    end_session_url: String,
    /// How many personal API tokens it revoked; 0 unless asked to.
    #[ts(type = "number")]
    personal_tokens_revoked: u64,
}

/// Optional body of `POST /auth/logout-everywhere`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LogoutEverywhereRequest {
    /// Also revoke every personal API token. Off unless sent: a token exists
    /// to keep a device working across the user's own logouts.
    revoke_personal_tokens: bool,
}

/// "Log out everywhere" (docs/session-revocation.md): ends every session the
/// caller holds, this browser's included, clears the session cookie and
/// returns the identity provider's end-session URL for the site to navigate
/// to. `404` while `LOGOUT_EVERYWHERE_ENABLED` is off.
///
/// Same strict Origin/Referer guard as `logout` and cookie-session auth
/// (`AuthenticatedUser`; delegated and personal tokens are not accepted: the
/// route is not in `DELEGATED_ROUTES`). Connected apps' grants are kept but
/// refuse tokens issued before now (`users::end_all_sessions`); the
/// back-channel logout the provider sends next revokes them. That call finds
/// no sessions left and still answers `200`.
#[expect(
    clippy::expect_used,
    reason = "cookie and filename header values are built from header-safe ASCII"
)]
async fn logout_everywhere(
    State(app): State<App>,
    user: AuthenticatedUser,
    headers: axum::http::HeaderMap,
    body: Option<Json<LogoutEverywhereRequest>>,
) -> Response {
    let Some(end_session_url) = app.logout_everywhere.end_session_url() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let expected_origin = auth::expected_browser_origin(&app.config.sso_redirect_url);
    if let Some(expected_origin) = expected_origin.as_deref()
        && !auth::is_same_origin(
            headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()),
            headers.get(header::REFERER).and_then(|v| v.to_str().ok()),
            expected_origin,
        )
    {
        tracing::warn!(
            "log out everywhere rejected: Origin/Referer did not match this app's own origin"
        );
        return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
    }

    let revoke_personal_tokens = body.is_some_and(|Json(body)| body.revoke_personal_tokens);
    let ended = match users::end_all_sessions(&app.database, &user.id, revoke_personal_tokens).await
    {
        Ok(ended) => ended,
        Err(err) => {
            if let Some(unavailable) = crate::unavailable::response_for(&err) {
                return unavailable.into_response();
            }
            tracing::error!(error = ?err, "failed to end all sessions");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to log out everywhere",
            )
                .into_response();
        }
    };
    crate::session_events::record_revoked(
        crate::session_events::RevokeReason::LogoutEverywhere,
        Some(&user.id),
        ended.sessions_deleted,
    );
    if ended.tokens_revoked > 0 {
        tracing::info!(
            audit = true,
            event = "personal_token_revoked",
            reason = "user",
            user_id = %user.id,
            count = ended.tokens_revoked,
            "a user revoked personal API tokens with log out everywhere"
        );
    }

    let mut response = Json(LogoutEverywhereResponse {
        end_session_url: end_session_url.to_string(),
        personal_tokens_revoked: ended.tokens_revoked,
    })
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&auth::clear_cookie_header(
            auth::SESSION_COOKIE_NAME,
            cookie_secure(&app),
        ))
        .expect("cookie header value is always valid ASCII"),
    );
    response
}

/// The unauthenticated back-channel logout endpoint's body cap. A real
/// logout JWT is a few KiB; the form wrapper adds almost nothing.
const BACKCHANNEL_MAX_BODY_BYTES: usize = 32 * 1024;

/// Longest `logout_token` verified; longer values are refused with 400
/// before any parsing or key lookup.
const BACKCHANNEL_MAX_TOKEN_BYTES: usize = 16 * 1024;

#[derive(Deserialize)]
struct BackchannelLogoutForm {
    logout_token: String,
}

/// A back-channel logout response: `Cache-Control: no-store` on every
/// outcome (spec §2.8), with a JSON `error` on failure.
fn backchannel_response(status: StatusCode, error: Option<&str>) -> Response {
    let mut response = match error {
        Some(error) => (status, Json(serde_json::json!({ "error": error }))).into_response(),
        None => status.into_response(),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `OpenID` Connect Back-Channel Logout 1.0 receiver (M14, 2026-09-27).
/// Authentik POSTs `logout_token=<signed JWT>` here
/// (`application/x-www-form-urlencoded`) when an Authentik session that
/// logged in to this app ends: the user logs out, an admin deletes the
/// session, or the user is deactivated (which deletes all their sessions).
/// Reached through the frontend proxy at `<site>/api/auth/backchannel-logout`;
/// see docs/session-revocation.md for the Authentik provider settings.
///
/// Server-to-server, so no cookie and no Origin check: the router-wide L4
/// guard only acts on cookie-bearing requests, and the signed token is the
/// authentication. See `auth::backchannel_logout` for what is verified.
///
/// **Revocation is per user, not per session.** A token with `sub` ends
/// EVERY session that user holds here (marker + delete,
/// `users::revoke_all_sessions`), even though Authentik sends one token per
/// Authentik session and also includes `sid`. This app doesn't store the
/// `sid` its sessions were born from, and ending everything is the safe
/// reading for the case that matters most, a deactivated user: Authentik
/// only notifies for sessions whose access token is still unexpired, so a
/// per-`sid` revocation would leave the user's older sessions alive. The
/// cost is that logging out of Authentik on one device also logs that user
/// out of this app on the others. A token with only `sid` can't be mapped to
/// a user and is refused with `400` (Authentik 2026.8 always sends `sub`).
///
/// `200` for a valid token, whether or not the user has any sessions (or
/// exists at all) -- there is nothing left to log out either way. `400` for
/// an invalid token, `500` if the database write fails (Authentik retries).
async fn backchannel_logout(
    State(app): State<App>,
    form: Result<
        axum::extract::Form<BackchannelLogoutForm>,
        axum::extract::rejection::FormRejection,
    >,
) -> Response {
    let form = match form {
        Ok(axum::extract::Form(form)) => form,
        Err(rejection) => {
            // The route's body cap answers 413 (the rejection says so); every
            // other failure is a missing or malformed `logout_token`.
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                tracing::warn!("back-channel logout rejected: body too large");
                crate::session_events::record_backchannel_rejected(
                    crate::session_events::BackchannelRejectReason::Other,
                );
                return backchannel_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Some("invalid_request"),
                );
            }
            tracing::warn!("back-channel logout rejected: no logout_token form field");
            crate::session_events::record_backchannel_rejected(
                crate::session_events::BackchannelRejectReason::Other,
            );
            return backchannel_response(StatusCode::BAD_REQUEST, Some("invalid_request"));
        }
    };
    if form.logout_token.len() > BACKCHANNEL_MAX_TOKEN_BYTES {
        tracing::warn!("back-channel logout rejected: logout_token too long");
        crate::session_events::record_backchannel_rejected(
            crate::session_events::BackchannelRejectReason::InvalidToken,
        );
        return backchannel_response(StatusCode::BAD_REQUEST, Some("invalid_request"));
    }
    let subject = match app.oidc.verify_logout_token(&form.logout_token).await {
        Ok(subject) => subject,
        Err(reason) => {
            tracing::warn!(
                ?reason,
                "back-channel logout rejected: invalid logout token"
            );
            crate::session_events::record_backchannel_rejected(
                crate::session_events::BackchannelRejectReason::InvalidToken,
            );
            return backchannel_response(StatusCode::BAD_REQUEST, Some("invalid_request"));
        }
    };
    let Some(sub) = subject.sub else {
        tracing::warn!(
            "back-channel logout rejected: token names only a sid, which this app cannot map \
             to a user"
        );
        crate::session_events::record_backchannel_rejected(
            crate::session_events::BackchannelRejectReason::InvalidToken,
        );
        return backchannel_response(StatusCode::BAD_REQUEST, Some("invalid_request"));
    };
    // Also ends the user's delegated-access grants (D-7 path 1, spec
    // 2026-10-14 §5.9): an Authentik logout revokes the grant, not just the
    // live tokens.
    match users::revoke_all_sessions(
        &app.database,
        &sub,
        crate::data::delegated::RevokeReason::Backchannel,
    )
    .await
    {
        Ok(revoked) => {
            match revoked {
                Some(r) => crate::session_events::record_revoked(
                    crate::session_events::RevokeReason::Backchannel,
                    Some(&sub),
                    r.sessions_deleted,
                ),
                // A valid token for a user this app has never seen: answered
                // 200, counted so a misrouted provider shows up.
                None => crate::session_events::record_backchannel_rejected(
                    crate::session_events::BackchannelRejectReason::UnknownUser,
                ),
            }
            tracing::info!(
                audit = true,
                event = "backchannel_logout",
                user_id = %sub,
                known_user = revoked.is_some(),
                sessions_deleted = revoked.map_or(0, |r| r.sessions_deleted),
                grants_revoked = revoked.map_or(0, |r| r.grants_revoked),
                "IdP back-channel logout ended the user's sessions and app grants"
            );
            backchannel_response(StatusCode::OK, None)
        }
        Err(err) => {
            // Keep this endpoint's own no-store JSON shape; the IdP may retry
            // a 503 (`Retry-After` comes from `unavailable::annotate_unavailable`).
            if crate::unavailable::response_for(&err).is_some() {
                return backchannel_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("service_unavailable"),
                );
            }
            tracing::error!(error = ?err, "back-channel logout: failed to revoke sessions");
            backchannel_response(StatusCode::INTERNAL_SERVER_ERROR, Some("server_error"))
        }
    }
}

#[derive(Serialize, ts_rs::TS)]
#[ts(rename = "SessionInfo")]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "a wire response: each flag is an independent fact for the client"
)]
pub(crate) struct SessionResponse {
    authenticated: bool,
    id: Option<String>,
    name: Option<String>,
    /// The user's own username (`preferred_username`), the self-view
    /// fallback label when `name` is empty. Replaced `email` (2026-09-30),
    /// which this app no longer requests or stores.
    username: Option<String>,
    /// Always present, empty when logged out or when the logged-in user
    /// asserted no groups -- never omitted, so a consumer (Task 9's
    /// adapter, in distant-signal-mcp's own separate repository) can
    /// always treat this as a plain string array rather than an optional
    /// field. See
    /// docs/superpowers/specs/2026-09-02-mcp-server-oauth-access-groups-design.md
    /// Decision 2's "one existing read-back point" framing.
    groups: Vec<String>,
    /// The user's usage-analytics choice (DS-190); `false` when logged
    /// out, where the browser keeps its own choice.
    analytics_opt_in: bool,
    /// Whether personal API tokens are on (`PERSONAL_TOKENS_ENABLED`), so
    /// the account menu can offer "Revoke all API tokens"; `false` when
    /// logged out.
    personal_tokens_enabled: bool,
    /// Whether regular journeys can repeat every few weeks or on chosen
    /// dates (`REGULAR_JOURNEY_RECURRENCE_ENABLED`, R2), so the form offers
    /// it; `false` when logged out.
    regular_journey_recurrence_enabled: bool,
    /// Whether a regular journey can have a different time on some days
    /// (`REGULAR_JOURNEY_DAY_OVERRIDES_ENABLED`, R3), so the form offers
    /// it; `false` when logged out.
    regular_journey_day_overrides_enabled: bool,
    /// Whether the journey calendar feed and downloads are on
    /// (`CALENDAR_FEED_ENABLED`), so Preferences offers them; `false`
    /// when logged out.
    calendar_feed_enabled: bool,
    /// Whether outbound webhooks can be set up (`WEBHOOKS_ENABLED`), so
    /// the notification settings offer them; `false` when logged out.
    webhooks_enabled: bool,
    /// Whether deleted journeys are kept for a while to save again
    /// (`RECENTLY_DELETED_ENABLED`), so the journeys page links to the
    /// Recently deleted list; `false` when logged out.
    recently_deleted_enabled: bool,
    /// Whether "Log out everywhere" is on (`LOGOUT_EVERYWHERE_ENABLED`), so
    /// the account menu offers it; `false` when logged out.
    logout_everywhere_enabled: bool,
    /// Whether making a personal API token and connecting an app need a
    /// recent login (`CONFIRM_LASTING_ACCESS_ENABLED`), so the site can say
    /// so; `false` when logged out.
    confirm_lasting_access: bool,
}

async fn session(
    State(app): State<App>,
    SessionProbeUser(user): SessionProbeUser,
) -> Json<SessionResponse> {
    let personal_tokens_enabled = app.personal_tokens.enabled();
    match user {
        Some(u) => Json(SessionResponse {
            authenticated: true,
            id: Some(u.id),
            name: u.name,
            username: u.username,
            groups: u.groups,
            analytics_opt_in: u.analytics_opt_in,
            personal_tokens_enabled,
            regular_journey_recurrence_enabled: crate::data::recurrence_pattern::enabled(),
            regular_journey_day_overrides_enabled: crate::data::day_overrides::enabled(),
            calendar_feed_enabled: crate::data::calendar_feed::enabled(),
            webhooks_enabled: crate::data::webhooks::enabled(),
            recently_deleted_enabled: crate::data::recently_deleted::enabled(),
            logout_everywhere_enabled: app.logout_everywhere.enabled(),
            confirm_lasting_access: app.confirm_lasting_access,
        }),
        None => Json(SessionResponse {
            authenticated: false,
            id: None,
            name: None,
            username: None,
            groups: vec![],
            analytics_opt_in: false,
            personal_tokens_enabled: false,
            regular_journey_recurrence_enabled: false,
            regular_journey_day_overrides_enabled: false,
            calendar_feed_enabled: false,
            webhooks_enabled: false,
            recently_deleted_enabled: false,
            logout_everywhere_enabled: false,
            confirm_lasting_access: false,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_or_true_asks_for_reauthentication() {
        assert!(wants_reauth(Some("1")));
        assert!(wants_reauth(Some("true")));
        assert!(!wants_reauth(Some("0")));
        assert!(!wants_reauth(Some("")));
        assert!(!wants_reauth(None));
    }

    #[test]
    fn revoke_others_body_defaults_to_revoking_nothing_extra() {
        let none: RevokeOthersRequest = serde_json::from_str("{}").unwrap();
        assert!(!none.revoke_calendar_feed && !none.revoke_personal_tokens);
        let both: RevokeOthersRequest =
            serde_json::from_str(r#"{"revokeCalendarFeed": true, "revokePersonalTokens": true}"#)
                .unwrap();
        assert!(both.revoke_calendar_feed && both.revoke_personal_tokens);
        assert!(!both.revoke_share_links && !both.revoke_invite_links);
        let links: RevokeOthersRequest =
            serde_json::from_str(r#"{"revokeShareLinks": true, "revokeInviteLinks": true}"#)
                .unwrap();
        assert!(links.revoke_share_links && links.revoke_invite_links);
        assert!(!links.revoke_calendar_feed && !links.revoke_personal_tokens);
    }

    /// The sign-up and missing-name-claims counters exist at 0 from
    /// startup, under their full names.
    #[test]
    fn the_login_counters_are_registered_at_zero() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);
        register_user_metrics();
        let rendered = handle.render();
        for series in [
            "distant_signal_api_users_created_total 0",
            "distant_signal_api_login_missing_name_claims_total 0",
        ] {
            assert!(
                rendered.contains(series),
                "{series} missing from {rendered}"
            );
        }
    }

    /// DB2-23: a failed session delete keeps the cookie and says so.
    #[test]
    fn a_failed_session_delete_keeps_the_cookie() {
        let response = logout_response(Err(anyhow::anyhow!("db down")), None, true);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
    }

    #[test]
    fn a_successful_logout_clears_the_cookie() {
        let response = logout_response(Ok(()), None, true);
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .expect("the session cookie is cleared")
            .to_str()
            .unwrap();
        assert!(cookie.starts_with(auth::SESSION_COOKIE_NAME), "{cookie}");
        assert!(cookie.contains("Max-Age=0"), "{cookie}");
    }

    #[test]
    fn captured_return_to_discards_an_invalid_return_to_rather_than_erroring() {
        assert_eq!(captured_return_to(Some("https://evil.com")), None);
    }

    #[test]
    fn captured_return_to_keeps_a_valid_return_to() {
        assert_eq!(
            captured_return_to(Some("/lines/some-line")),
            Some("/lines/some-line".to_string())
        );
    }

    #[test]
    fn captured_return_to_treats_no_return_to_the_same_as_an_invalid_one() {
        assert_eq!(captured_return_to(None), None);
    }

    #[test]
    fn login_failed_redirect_is_a_303_with_the_marker_appended() {
        let response = login_failed_redirect("https://rail.example.com/");
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            "https://rail.example.com/?login=failed"
        );
        let response = login_failed_redirect("/lines/x?tab=history#top");
        assert_eq!(
            response.headers()[header::LOCATION],
            "/lines/x?tab=history&login=failed#top"
        );
    }

    #[test]
    fn post_login_target_uses_the_stored_return_to_when_valid() {
        let target = post_login_target(
            Some("/lines/some-line?tab=history"),
            "https://rail.example.com/",
        );
        assert_eq!(target, "/lines/some-line?tab=history");
    }

    #[test]
    fn post_login_target_falls_back_when_return_to_is_none() {
        let fallback = "https://rail.example.com/";
        assert_eq!(post_login_target(None, fallback), fallback);
    }

    #[test]
    fn post_login_target_falls_back_when_the_stored_return_to_fails_revalidation() {
        // Defense-in-depth case: a stored value that, hypothetically, didn't
        // go through login()'s own validation (e.g. a future code path with a
        // bug) must still be caught here, not trusted blindly.
        let fallback = "https://rail.example.com/";
        assert_eq!(
            post_login_target(Some("https://evil.com"), fallback),
            fallback
        );
    }

    #[test]
    fn session_response_serializes_groups_as_a_plain_camel_case_array() {
        let response = SessionResponse {
            authenticated: true,
            id: Some("user-123".to_string()),
            name: Some("Ada Rider".to_string()),
            username: Some("ada".to_string()),
            groups: vec!["mcp-users".to_string(), "mcp-live-boards".to_string()],
            analytics_opt_in: true,
            personal_tokens_enabled: true,
            regular_journey_recurrence_enabled: false,
            regular_journey_day_overrides_enabled: false,
            calendar_feed_enabled: false,
            webhooks_enabled: false,
            recently_deleted_enabled: false,
            logout_everywhere_enabled: false,
            confirm_lasting_access: false,
        };
        let json = serde_json::to_value(&response).expect("serializes");
        assert_eq!(
            json["groups"],
            serde_json::json!(["mcp-users", "mcp-live-boards"])
        );
        assert_eq!(json["analyticsOptIn"], serde_json::json!(true));
    }

    #[test]
    fn session_response_groups_is_an_empty_array_not_null_when_logged_out() {
        let response = SessionResponse {
            authenticated: false,
            id: None,
            name: None,
            username: None,
            groups: vec![],
            analytics_opt_in: false,
            personal_tokens_enabled: false,
            regular_journey_recurrence_enabled: false,
            regular_journey_day_overrides_enabled: false,
            calendar_feed_enabled: false,
            webhooks_enabled: false,
            recently_deleted_enabled: false,
            logout_everywhere_enabled: false,
            confirm_lasting_access: false,
        };
        let json = serde_json::to_value(&response).expect("serializes");
        assert_eq!(json["groups"], serde_json::json!([]));
    }
}

/// `GET /auth/login`, through the real router: what of its query reaches the
/// login service. `#[sqlx::test]` modules run in the superuser pass only
/// (`SQLX_TEST_SKIPS` in scripts/db-tests.py).
#[cfg(test)]
mod login_db_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use sqlx::PgPool;
    use tower::ServiceExt;

    use crate::auth::oidc::{OidcClient, OidcConfig};
    use crate::auth::{LOGIN_STATE_COOKIE_NAME, SESSION_COOKIE_NAME, hash_session_token};

    /// Leaves one session, an hour old: `owner`'s, for the cookie `old`.
    async fn session(pool: &PgPool, owner: &str) {
        sqlx::query("INSERT INTO users (id) VALUES ($1) ON CONFLICT DO NOTHING")
            .bind(owner)
            .execute(pool)
            .await
            .expect("user");
        sqlx::query("DELETE FROM sessions")
            .execute(pool)
            .await
            .expect("no sessions");
        sqlx::query(
            "INSERT INTO sessions (id, user_id, created_at, expires_at) \
             VALUES ($1, $2, NOW() - INTERVAL '1 hour', NOW() + INTERVAL '13 days')",
        )
        .bind(hash_session_token("old"))
        .bind(owner)
        .execute(pool)
        .await
        .expect("session");
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_known_option_is_passed_on_and_any_other_is_ignored(pool: PgPool) {
        let (server, _) = crate::auth::internal_oauth::test_support::mock_authentik().await;
        let mut app = crate::test_support::inert_app(pool.clone());
        std::sync::Arc::get_mut(&mut app)
            .expect("the app is not shared yet")
            .oidc = OidcClient::new(OidcConfig {
            issuer_url: server.uri(),
            client_id: "test-client".to_string(),
            client_secret: "test-secret".to_string(),
            redirect_url: "https://example.invalid/callback".to_string(),
        })
        .expect("oidc client");
        let router = super::router().with_state(app);
        session(&pool, "ada").await;

        for (query, option, prompt) in [
            ("?with=discord&return_to=%2Flines", Some("discord"), None),
            ("?reauth=1&with=staff", None, Some("login")),
            ("?with=github&return_to=%2Flines", None, None),
            ("?reauth=1&with=", None, Some("login")),
            ("", None, None),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/auth/login{query}"))
                        .header(header::COOKIE, format!("{SESSION_COOKIE_NAME}=old"))
                        .body(Body::empty())
                        .expect("request"),
                )
                .await
                .expect("login");
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT, "{query}");
            let location = response.headers()[header::LOCATION]
                .to_str()
                .expect("ascii");
            let url = openidconnect::url::Url::parse(location).expect("url");
            let value = |name: &str| {
                url.query_pairs()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.into_owned())
            };
            assert_eq!(value("ds_login").as_deref(), option, "{query}");
            assert_eq!(value("prompt").as_deref(), prompt, "{query}");
        }
        let kept: i64 =
            sqlx::query_scalar("SELECT count(*) FROM oidc_login_state WHERE return_to = '/lines'")
                .fetch_one(&pool)
                .await
                .expect("count");
        assert_eq!(kept, 2, "the option leaves return_to alone");
    }

    /// A login that a browser with the session cookie `old` has started, and
    /// that the login service will answer with a login by `ada`.
    struct Started {
        app: crate::app::App,
        server: wiremock::MockServer,
        /// The `state` the browser comes back with.
        state: String,
        /// The login-state cookie.
        cookie: String,
    }

    /// An app with a login service of its own, which has to outlive the login.
    async fn app_with_login_service(pool: &PgPool) -> (crate::app::App, wiremock::MockServer) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let (server, _) = crate::auth::internal_oauth::test_support::mock_authentik().await;
        let issuer = server.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": issuer,
                "authorization_endpoint": format!("{issuer}/authorize"),
                "token_endpoint": format!("{issuer}/token"),
                "jwks_uri": format!("{issuer}/jwks"),
                "response_types_supported": ["code"],
                "subject_types_supported": ["public"],
                "id_token_signing_alg_values_supported": ["RS256"],
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        let mut app = crate::test_support::inert_app(pool.clone());
        std::sync::Arc::get_mut(&mut app)
            .expect("the app is not shared yet")
            .oidc = OidcClient::new(OidcConfig {
            issuer_url: issuer,
            client_id: "test-client".to_string(),
            client_secret: "test-secret".to_string(),
            redirect_url: "https://example.invalid/callback".to_string(),
        })
        .expect("oidc client");
        (app, server)
    }

    async fn send(app: &crate::app::App, request: Request<Body>) -> axum::response::Response {
        super::router()
            .merge(crate::routes::account::router())
            .with_state(app.clone())
            .oneshot(request)
            .await
            .expect("response")
    }

    fn get(uri: &str, cookie: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .expect("request")
    }

    /// The value a response sets the cookie `name` to.
    fn cookie_set(response: &axum::response::Response, name: &str) -> Option<String> {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok()?.strip_prefix(name)?.strip_prefix('='))
            .filter_map(|rest| rest.split(';').next())
            .find(|value| !value.is_empty())
            .map(str::to_string)
    }

    /// Starts a login (`query`), whose ID token will carry `auth_time`.
    async fn start(pool: &PgPool, query: &str, auth_time: Option<i64>) -> Started {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        use crate::auth::internal_oauth::test_support::{sign_token, valid_claims};

        let (app, server) = app_with_login_service(pool).await;
        let uri = format!("/auth/login?return_to=%2Faccount{query}");
        let response = send(&app, get(&uri, &format!("{SESSION_COOKIE_NAME}=old"))).await;
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT, "{query}");
        let location = response.headers()[header::LOCATION]
            .to_str()
            .expect("ascii");
        let url = openidconnect::url::Url::parse(location).expect("url");
        let value = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
                .expect(name)
        };
        let id_token = sign_token(&valid_claims(&server.uri(), |claims| {
            claims["sub"] = "ada".into();
            claims["aud"] = "test-client".into();
            claims["iat"] = chrono::Utc::now().timestamp().into();
            claims["nonce"] = value("nonce").into();
            if let Some(auth_time) = auth_time {
                claims["auth_time"] = auth_time.into();
            }
        }));
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "access",
                "token_type": "Bearer",
                "id_token": id_token,
            })))
            .mount(&server)
            .await;
        Started {
            state: value("state"),
            cookie: cookie_set(&response, LOGIN_STATE_COOKIE_NAME).expect("login-state cookie"),
            app,
            server,
        }
    }

    impl Started {
        /// The browser is back, with its login-state cookie and the session
        /// cookie it started with.
        async fn come_back(&self) -> axum::response::Response {
            let cookies = format!(
                "{LOGIN_STATE_COOKIE_NAME}={}; {SESSION_COOKIE_NAME}=old",
                self.cookie
            );
            self.come_back_with(&cookies).await
        }

        async fn come_back_with(&self, cookies: &str) -> axum::response::Response {
            let uri = format!("/auth/callback?code=code&state={}", self.state);
            send(&self.app, get(&uri, cookies)).await
        }

        /// The login service tells the api that `ada` logged out.
        async fn end_adas_sessions(&self) {
            use crate::auth::backchannel_logout::test_support::logout_claims;
            use crate::auth::internal_oauth::test_support::sign_token_with_typ;

            let claims = logout_claims(&self.server.uri(), "ada", |_| {});
            let token = sign_token_with_typ(&claims, "logout+jwt");
            let request = Request::builder()
                .method("POST")
                .uri("/auth/backchannel-logout")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("logout_token={token}")))
                .expect("request");
            assert_eq!(send(&self.app, request).await.status(), StatusCode::OK);
        }
    }

    fn location(response: &axum::response::Response) -> &str {
        response.headers()[header::LOCATION]
            .to_str()
            .expect("ascii")
    }

    /// Whether the login was let through: to the page it was for, with a new
    /// session of `ada`'s. A refused one goes there with `login=failed` and
    /// sets no session.
    async fn let_in(pool: &PgPool, response: &axum::response::Response) -> bool {
        let Some(token) = cookie_set(response, SESSION_COOKIE_NAME) else {
            assert_eq!(location(response), "/account?login=failed");
            return false;
        };
        assert_eq!(location(response), "/account");
        let session =
            crate::data::users::get_session_with_user(pool, &hash_session_token(&token)).await;
        assert_eq!(session.expect("lookup").expect("live").id, "ada");
        true
    }

    async fn end_every_session(pool: &PgPool) {
        sqlx::query("DELETE FROM sessions")
            .execute(pool)
            .await
            .expect("no sessions");
    }

    fn just_now() -> i64 {
        chrono::Utc::now().timestamp() - 5
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_reauthentication_needs_a_recent_auth_time(pool: PgPool) {
        let now = chrono::Utc::now().timestamp();
        for (query, auth_time, expected) in [
            ("&reauth=1", Some(now - 5), true),
            ("&reauth=1", Some(now + 5), true),
            ("&reauth=1", Some(now - 3600), false),
            ("&reauth=1", Some(now + 3600), false),
            ("&reauth=1", None, false),
            // An ordinary login may use the login service's own older session.
            ("", Some(now - 3600), true),
            ("", None, true),
        ] {
            session(&pool, "ada").await;
            let back = start(&pool, query, auth_time).await.come_back().await;
            let let_in = let_in(&pool, &back).await;
            assert_eq!(let_in, expected, "{query} {auth_time:?}");
            if let_in {
                let kept: Option<chrono::DateTime<chrono::Utc>> =
                    sqlx::query_scalar("SELECT authenticated_at FROM sessions")
                        .fetch_one(&pool)
                        .await
                        .expect("the new session");
                let kept = kept.map(|at| at.timestamp());
                if auth_time > Some(now) {
                    // One a little ahead of our clock is kept as now.
                    let now = chrono::Utc::now().timestamp();
                    assert!(kept.is_some_and(|kept| kept <= now), "{query}");
                } else {
                    assert_eq!(kept, auth_time, "{query}");
                }
            }
        }
    }

    /// A back-channel logout ends the user's sessions before the browser is
    /// back.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_reauthentication_works_when_the_old_session_has_ended(pool: PgPool) {
        session(&pool, "ada").await;
        let started = start(&pool, "&reauth=1", Some(just_now())).await;
        started.end_adas_sessions().await;
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(left, 0);

        let back = started.come_back().await;
        assert!(let_in(&pool, &back).await);
        // The browser's new session is a recent login: the account can go.
        let token = cookie_set(&back, SESSION_COOKIE_NAME).expect("session");
        let delete = Request::builder()
            .method("DELETE")
            .uri("/account")
            .header(header::COOKIE, format!("{SESSION_COOKIE_NAME}={token}"))
            .header(header::ORIGIN, "https://example.invalid")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"confirm": "delete my account"}"#))
            .expect("request");
        let deleted = send(&started.app, delete).await;
        assert!(deleted.status().is_success(), "{}", deleted.status());
        let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(users, 0);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_reauthentication_is_for_the_account_that_started_it(pool: PgPool) {
        // `grace` starts it and `ada` comes back, with grace's session there
        // or ended since.
        session(&pool, "grace").await;
        let started = start(&pool, "&reauth=1", Some(just_now())).await;
        assert!(!let_in(&pool, &started.come_back().await).await);
        let started = start(&pool, "&reauth=1", Some(just_now())).await;
        end_every_session(&pool).await;
        assert!(!let_in(&pool, &started.come_back().await).await);

        // `ada` does both, but grace has logged in here in between.
        session(&pool, "ada").await;
        let started = start(&pool, "&reauth=1", Some(just_now())).await;
        session(&pool, "grace").await;
        assert!(!let_in(&pool, &started.come_back().await).await);

        // An ordinary login needs no session, and may switch accounts.
        let started = start(&pool, "", Some(just_now())).await;
        assert!(let_in(&pool, &started.come_back().await).await);
        end_every_session(&pool).await;
        let started = start(&pool, "", Some(just_now())).await;
        assert!(let_in(&pool, &started.come_back().await).await);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_reauthentication_finishes_once_and_in_the_browser_that_started_it(pool: PgPool) {
        session(&pool, "ada").await;
        let started = start(&pool, "&reauth=1", Some(just_now())).await;
        let elsewhere = start(&pool, "&reauth=1", Some(just_now())).await;
        let another_login = format!("{LOGIN_STATE_COOKIE_NAME}={}", elsewhere.cookie);
        for cookies in ["", another_login.as_str()] {
            let back = started.come_back_with(cookies).await;
            assert_eq!(back.status(), StatusCode::BAD_REQUEST, "{cookies}");
            assert_eq!(cookie_set(&back, SESSION_COOKIE_NAME), None);
        }
        // Neither attempt used it up. What is stored names the account, which
        // the browser and the login service never see.
        let stored: Vec<String> = sqlx::query_scalar("SELECT csrf_state FROM oidc_login_state")
            .fetch_all(&pool)
            .await
            .expect("stored");
        assert_eq!(stored.len(), 2);
        assert!(!stored.contains(&started.state));
        let with_the_mark = stored
            .iter()
            .find(|stored| stored.starts_with(&started.state))
            .expect("this login");
        let uri = format!("/auth/callback?code=code&state={with_the_mark}");
        let cookies = format!("{LOGIN_STATE_COOKIE_NAME}={}", started.cookie);
        let back = send(&started.app, get(&uri, &cookies)).await;
        assert_eq!(back.status(), StatusCode::BAD_REQUEST);
        assert!(let_in(&pool, &started.come_back().await).await);
        let again = started.come_back().await;
        assert_eq!(again.status(), StatusCode::BAD_REQUEST);
        assert_eq!(cookie_set(&again, SESSION_COOKIE_NAME), None);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_reauthentication_does_not_start_without_a_session(pool: PgPool) {
        let (app, _server) = app_with_login_service(&pool).await;
        session(&pool, "ada").await;
        sqlx::query("UPDATE sessions SET expires_at = NOW() - INTERVAL '1 minute'")
            .execute(&pool)
            .await
            .expect("expired");
        for cookie in ["", "distant_signal_session=old"] {
            let response = send(
                &app,
                get("/auth/login?reauth=1&return_to=%2Faccount", cookie),
            )
            .await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER, "{cookie}");
            assert_eq!(location(&response), "/account?login=failed", "{cookie}");
        }
        let started: i64 = sqlx::query_scalar("SELECT count(*) FROM oidc_login_state")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(started, 0);
    }
}

/// `POST /auth/logout-everywhere` and the `GET /auth/session` field, through
/// the real router against real rows. `#[sqlx::test]` modules run in the
/// superuser pass only (`SQLX_TEST_SKIPS` in scripts/db-tests.py).
#[cfg(test)]
mod logout_everywhere_db_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use sqlx::PgPool;
    use tower::ServiceExt;

    use crate::auth::logout_everywhere::LogoutEverywhere;
    use crate::auth::{SESSION_COOKIE_NAME, hash_session_token};
    use crate::data::users;

    const ORIGIN: &str = "https://example.invalid";
    const END_SESSION_URL: &str = "https://sso.example.invalid/application/o/ds/end-session/";

    async fn user(pool: &PgPool, id: &str) {
        sqlx::query("INSERT INTO users (id) VALUES ($1)")
            .bind(id)
            .execute(pool)
            .await
            .expect("insert user");
    }

    async fn session(pool: &PgPool, token: &str, user_id: &str) {
        sqlx::query(
            "INSERT INTO sessions (id, user_id, created_at, expires_at) \
             VALUES ($1, $2, NOW() - INTERVAL '1 hour', NOW() + INTERVAL '13 days')",
        )
        .bind(hash_session_token(token))
        .bind(user_id)
        .execute(pool)
        .await
        .expect("insert session");
    }

    fn app(pool: PgPool, enabled: bool) -> crate::app::App {
        let mut app = crate::test_support::inert_app(pool);
        if enabled {
            std::sync::Arc::get_mut(&mut app)
                .expect("the app is not shared yet")
                .logout_everywhere = LogoutEverywhere::for_tests(END_SESSION_URL);
        }
        app
    }

    fn post(origin: Option<&str>, token: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/auth/logout-everywhere");
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("{SESSION_COOKIE_NAME}={token}"));
        }
        builder.body(Body::empty()).expect("request")
    }

    async fn json(response: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_switch_off_answers_404_and_ends_nothing(pool: PgPool) {
        user(&pool, "LE-OFF").await;
        session(&pool, "le-off-1", "LE-OFF").await;
        let app = app(pool.clone(), false);
        let router = super::router().with_state(app);

        let response = router
            .clone()
            .oneshot(post(Some(ORIGIN), Some("le-off-1")))
            .await
            .expect("logout-everywhere");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
        assert_eq!(users::count_sessions(&pool, "LE-OFF").await.unwrap(), 1);

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/auth/session")
                    .header(header::COOKIE, format!("{SESSION_COOKIE_NAME}=le-off-1"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("session");
        let body = json(response).await;
        assert_eq!(body["authenticated"], serde_json::json!(true));
        assert_eq!(body["logoutEverywhereEnabled"], serde_json::json!(false));
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn on_it_ends_every_session_of_the_caller_and_only_theirs(pool: PgPool) {
        let rec = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = rec.handle();
        let _guard = metrics::set_default_local_recorder(&rec);
        user(&pool, "LE-A").await;
        user(&pool, "LE-B").await;
        session(&pool, "le-a-this", "LE-A").await;
        session(&pool, "le-a-other", "LE-A").await;
        session(&pool, "le-b-only", "LE-B").await;
        sqlx::query(
            "INSERT INTO delegated_grants \
                 (user_id, client, client_display_name, scopes, not_before) \
             VALUES ('LE-A', 'le-client', 'App', '{journeys:read}', NOW() - INTERVAL '1 day')",
        )
        .execute(&pool)
        .await
        .expect("insert grant");
        let app = app(pool.clone(), true);
        let router = super::router().with_state(app);

        // The switch is visible on the session response.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/auth/session")
                    .header(header::COOKIE, format!("{SESSION_COOKIE_NAME}=le-a-this"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("session");
        assert_eq!(
            json(response).await["logoutEverywhereEnabled"],
            serde_json::json!(true)
        );

        let response = router
            .clone()
            .oneshot(post(Some(ORIGIN), Some("le-a-this")))
            .await
            .expect("logout-everywhere");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .expect("a cleared cookie")
            .to_string();
        assert!(
            cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=;")),
            "{cookie}"
        );
        assert!(cookie.contains("Max-Age=0"), "{cookie}");
        assert!(cookie.contains("Secure"), "{cookie}");
        assert_eq!(
            json(response).await,
            serde_json::json!({ "endSessionUrl": END_SESSION_URL, "personalTokensRevoked": 0 })
        );

        assert_eq!(users::count_sessions(&pool, "LE-A").await.unwrap(), 0);
        assert_eq!(users::count_sessions(&pool, "LE-B").await.unwrap(), 1);
        let marker: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT sessions_invalidated_at FROM users WHERE id = 'LE-A'")
                .fetch_one(&pool)
                .await
                .expect("marker");
        assert!(marker.is_some());
        // The grant is kept, but refuses tokens issued before now.
        let (revoked, refuses_older): (bool, bool) = sqlx::query_as(
            "SELECT revoked_at IS NOT NULL, not_before > NOW() - INTERVAL '1 minute' \
             FROM delegated_grants WHERE user_id = 'LE-A'",
        )
        .fetch_one(&pool)
        .await
        .expect("grant");
        assert!(!revoked);
        assert!(refuses_older);

        let rendered = handle.render();
        for line in [
            r#"distant_signal_api_session_events_total{event="revoked",reason="logout_everywhere"} 1"#,
            r#"distant_signal_api_sessions_deleted_total{reason="logout_everywhere"} 2"#,
        ] {
            assert!(rendered.contains(line), "{line} missing from {rendered}");
        }

        // The cookie the browser still holds is now refused.
        let response = router
            .oneshot(post(Some(ORIGIN), Some("le-a-this")))
            .await
            .expect("second logout-everywhere");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // The provider's back-channel logout that follows finds no
        // sessions: a no-op success that still revokes the grant.
        let revoked = users::revoke_all_sessions(
            &pool,
            "LE-A",
            crate::data::delegated::RevokeReason::Backchannel,
        )
        .await
        .expect("back-channel revoke")
        .expect("the user exists");
        assert_eq!(revoked.sessions_deleted, 0);
        assert_eq!(revoked.grants_revoked, 1);
        let again = users::revoke_all_sessions(
            &pool,
            "LE-A",
            crate::data::delegated::RevokeReason::Backchannel,
        )
        .await
        .expect("repeat back-channel revoke")
        .expect("the user exists");
        assert_eq!(again.sessions_deleted, 0);
        assert_eq!(again.grants_revoked, 0);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn it_revokes_personal_tokens_only_when_asked(pool: PgPool) {
        user(&pool, "LE-T").await;
        user(&pool, "LE-U").await;
        for (owner, hash) in [("LE-T", 1_u8), ("LE-T", 2), ("LE-U", 3)] {
            sqlx::query(
                "INSERT INTO personal_api_tokens \
                     (user_id, name, token_hash, hint, scopes, expires_at) \
                 VALUES ($1, 'Display', $2, 'abcd', '{lines:read}', NOW() + INTERVAL '1 day')",
            )
            .bind(owner)
            .bind(vec![hash; 32])
            .execute(&pool)
            .await
            .expect("insert token");
        }
        let live = async |owner: &str| -> i64 {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM personal_api_tokens \
                 WHERE user_id = $1 AND revoked_at IS NULL",
            )
            .bind(owner)
            .fetch_one(&pool)
            .await
            .expect("count tokens")
        };
        let router = super::router().with_state(app(pool.clone(), true));
        let call = async |body: Option<&str>| {
            // The call before this one also refuses sessions older than itself.
            sqlx::query("UPDATE users SET sessions_invalidated_at = NULL WHERE id = 'LE-T'")
                .execute(&pool)
                .await
                .expect("clear the marker");
            session(&pool, "le-t-1", "LE-T").await;
            let mut request = post(Some(ORIGIN), Some("le-t-1"));
            if let Some(body) = body {
                request
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
                *request.body_mut() = Body::from(body.to_string());
            }
            router.clone().oneshot(request).await.expect("call")
        };

        for body in [None, Some("{}"), Some(r#"{"revokePersonalTokens":false}"#)] {
            let response = call(body).await;
            assert_eq!(response.status(), StatusCode::OK, "{body:?}");
            assert_eq!(json(response).await["personalTokensRevoked"], 0);
            assert_eq!(live("LE-T").await, 2, "{body:?}");
        }

        // A body it can't read ends nothing, rather than leaving the tokens
        // out without saying so.
        let response = call(Some(r#"{"revokePersonalTokens":"#)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(users::count_sessions(&pool, "LE-T").await.unwrap(), 1);
        users::end_all_sessions(&pool, "LE-T", false).await.unwrap();

        let response = call(Some(r#"{"revokePersonalTokens":true}"#)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json(response).await["personalTokensRevoked"], 2);
        assert_eq!(live("LE-T").await, 0);
        assert_eq!(live("LE-U").await, 1);
        assert_eq!(users::count_sessions(&pool, "LE-T").await.unwrap(), 0);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_cross_origin_post_and_an_anonymous_one_are_refused(pool: PgPool) {
        user(&pool, "LE-C").await;
        session(&pool, "le-c-1", "LE-C").await;
        let app = app(pool.clone(), true);
        let router = super::router().with_state(app);

        for origin in [Some("https://evil.invalid"), None] {
            let response = router
                .clone()
                .oneshot(post(origin, Some("le-c-1")))
                .await
                .expect("cross-origin logout-everywhere");
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin:?}");
            assert!(response.headers().get(header::SET_COOKIE).is_none());
        }
        assert_eq!(users::count_sessions(&pool, "LE-C").await.unwrap(), 1);

        let response = router
            .clone()
            .oneshot(post(Some(ORIGIN), None))
            .await
            .expect("anonymous logout-everywhere");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = router
            .oneshot(post(Some(ORIGIN), Some("never-existed")))
            .await
            .expect("unknown cookie logout-everywhere");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(users::count_sessions(&pool, "LE-C").await.unwrap(), 1);
    }
}

/// `POST /auth/logout` with a page to end the identity provider's session,
/// through the real router against real rows. Superuser pass only, as above.
#[cfg(test)]
mod logout_db_tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use sqlx::PgPool;
    use tower::ServiceExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::auth::logout_everywhere::LogoutEverywhere;
    use crate::auth::{SESSION_COOKIE_NAME, hash_session_token};
    use crate::data::users;

    const ORIGIN: &str = "https://example.invalid";

    async fn seed(pool: &PgPool, user_id: &str, tokens: &[&str]) {
        sqlx::query("INSERT INTO users (id) VALUES ($1)")
            .bind(user_id)
            .execute(pool)
            .await
            .expect("insert user");
        for token in tokens {
            sqlx::query(
                "INSERT INTO sessions (id, user_id, created_at, expires_at) \
                 VALUES ($1, $2, NOW() - INTERVAL '1 hour', NOW() + INTERVAL '13 days')",
            )
            .bind(hash_session_token(token))
            .bind(user_id)
            .execute(pool)
            .await
            .expect("insert session");
        }
    }

    fn router(pool: PgPool, page: Option<&str>) -> axum::Router {
        let mut app = crate::test_support::inert_app(pool);
        if let Some(page) = page {
            std::sync::Arc::get_mut(&mut app)
                .expect("the app is not shared yet")
                .logout_everywhere =
                LogoutEverywhere::browser_logout_for_tests(page, Duration::from_millis(300));
        }
        super::router().with_state(app)
    }

    fn post(origin: &str, token: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            // An address in the request must not end up in the answer.
            .uri("/auth/logout?return_to=https://evil.invalid/&url=https://evil.invalid/")
            .header(header::ORIGIN, origin);
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("{SESSION_COOKIE_NAME}={token}"));
        }
        builder.body(Body::empty()).expect("request")
    }

    async fn json(response: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    /// The provider's log-out page, answering with `template`.
    async fn provider(template: ResponseTemplate) -> (MockServer, String) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/log-out/"))
            .respond_with(template)
            .mount(&server)
            .await;
        let url = format!("{}/log-out/", server.uri());
        (server, url)
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn it_ends_this_browsers_session_only_and_says_where_to_go_on(pool: PgPool) {
        seed(&pool, "LO-A", &["lo-a-this", "lo-a-phone"]).await;
        sqlx::query(
            "INSERT INTO delegated_grants \
                 (user_id, client, client_display_name, scopes, not_before) \
             VALUES ('LO-A', 'lo-client', 'App', '{journeys:read}', NOW() - INTERVAL '1 day')",
        )
        .execute(&pool)
        .await
        .expect("insert grant");
        let (server, url) = provider(ResponseTemplate::new(200)).await;
        let router = router(pool.clone(), Some(&url));

        let response = router
            .clone()
            .oneshot(post(ORIGIN, Some("lo-a-this")))
            .await
            .expect("logout");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.contains("Max-Age=0"), "{cookie}");
        let expected = serde_json::json!({
            "loginServiceLogoutUrl": url,
            "loginServiceReachable": true,
        });
        assert_eq!(json(response).await, expected);
        assert_eq!(users::count_sessions(&pool, "LO-A").await.unwrap(), 1);
        let (live, not_moved): (bool, bool) = sqlx::query_as(
            "SELECT revoked_at IS NULL, not_before < NOW() - INTERVAL '1 hour' \
             FROM delegated_grants WHERE user_id = 'LO-A'",
        )
        .fetch_one(&pool)
        .await
        .expect("grant");
        assert!(live && not_moved);

        // Again, with the ended session's cookie and with none: the same.
        for token in [Some("lo-a-this"), None] {
            let response = router
                .clone()
                .oneshot(post(ORIGIN, token))
                .await
                .expect("logout again");
            assert_eq!(json(response).await, expected);
        }
        // The provider is asked without anything of the visitor's.
        for request in server.received_requests().await.expect("requests") {
            assert!(request.headers.get("cookie").is_none());
            assert_eq!(request.url.query(), None);
        }
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_provider_that_is_slow_down_or_missing_the_page_still_logs_out(pool: PgPool) {
        seed(
            &pool,
            "LO-B",
            &["slow", "error", "missing", "moved", "down"],
        )
        .await;
        let slow = ResponseTemplate::new(200).set_delay(Duration::from_secs(20));
        let moved = ResponseTemplate::new(302).insert_header("location", "https://evil.invalid/");
        let mut left = 5;
        for (token, template) in [
            ("slow", Some(slow)),
            ("error", Some(ResponseTemplate::new(503))),
            ("missing", Some(ResponseTemplate::new(404))),
            ("moved", Some(moved)),
            ("down", None),
        ] {
            let (_server, url) = match template {
                Some(template) => {
                    let (server, url) = provider(template).await;
                    (Some(server), url)
                }
                // Port 1: nothing listens there.
                None => (None, "http://127.0.0.1:1/log-out/".to_string()),
            };
            let started = std::time::Instant::now();
            let response = router(pool.clone(), Some(&url))
                .oneshot(post(ORIGIN, Some(token)))
                .await
                .expect("logout");
            assert!(started.elapsed() < Duration::from_secs(10), "{token}");
            assert_eq!(response.status(), StatusCode::OK, "{token}");
            assert!(response.headers().contains_key(header::SET_COOKIE));
            assert_eq!(
                json(response).await,
                serde_json::json!({
                    "loginServiceLogoutUrl": url,
                    "loginServiceReachable": false,
                }),
                "{token}"
            );
            left -= 1;
            assert_eq!(users::count_sessions(&pool, "LO-B").await.unwrap(), left);
        }
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn another_site_cant_log_anyone_out(pool: PgPool) {
        seed(&pool, "LO-C", &["lo-c"]).await;
        let (server, url) = provider(ResponseTemplate::new(200)).await;
        let response = router(pool.clone(), Some(&url))
            .oneshot(post("https://evil.invalid", Some("lo-c")))
            .await
            .expect("logout");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        assert_eq!(users::count_sessions(&pool, "LO-C").await.unwrap(), 1);
        assert_eq!(server.received_requests().await.map(|r| r.len()), Some(0));
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn without_a_page_it_is_a_204_as_before(pool: PgPool) {
        seed(&pool, "LO-D", &["lo-d"]).await;
        let response = router(pool.clone(), None)
            .oneshot(post(ORIGIN, Some("lo-d")))
            .await
            .expect("logout");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(users::count_sessions(&pool, "LO-D").await.unwrap(), 0);
    }
}
