//! "Confirm it's you" (docs/session-revocation.md, "Recent login"): some
//! actions need a login at most `SESSION_RECENT_LOGIN_MINUTES` old.
//!
//! Deleting the account always does. Making a personal API token and
//! connecting an app do with `CONFIRM_LASTING_ACCESS_ENABLED`, because the
//! access they give outlives the session it was made in. That switch stays
//! off until a new login leaves the person's other sessions and connected
//! apps alone: today they can end with it.

use axum::http::StatusCode;
use axum::response::Response;

use super::AuthenticatedUser;
use super::delegated::error_response;
use crate::app::AppState;
use crate::data::users;

/// Asks for a recent login before a personal API token is made or an app is
/// connected (default false).
pub const CONFIRM_LASTING_ACCESS_ENV: &str = "CONFIRM_LASTING_ACCESS_ENABLED";

/// The `error` code of the `403` an action answers while the session's login
/// is too old for it: the client sends the user through
/// `GET /public/auth/login?reauth=1` and retries.
pub const RECENT_LOGIN_REQUIRED: &str = "recent_login_required";

/// Reads [`CONFIRM_LASTING_ACCESS_ENV`].
pub fn lasting_access_from_env() -> bool {
    let enabled = crate::data::trip_plan_live::env_bool(CONFIRM_LASTING_ACCESS_ENV, false);
    tracing::info!(
        enabled,
        "recent login for new tokens and connected apps ({CONFIRM_LASTING_ACCESS_ENV})"
    );
    enabled
}

/// The `403` for a login that isn't recent, or `None` when it is.
pub fn refusal(app: &AppState, user: &AuthenticatedUser, message: &str) -> Option<Response> {
    let recent = users::login_is_recent(
        user.authenticated_at,
        chrono::Utc::now(),
        app.config.session_recent_login_minutes,
    );
    (!recent).then(|| error_response(StatusCode::FORBIDDEN, RECENT_LOGIN_REQUIRED, message))
}

/// [`refusal`] for giving access that outlives the session; always `None`
/// with the switch off.
pub fn lasting_access_refusal(
    app: &AppState,
    user: &AuthenticatedUser,
    message: &str,
) -> Option<Response> {
    if !app.confirm_lasting_access {
        return None;
    }
    let refused = refusal(app, user, message);
    if refused.is_some() {
        tracing::info!(
            audit = true,
            event = "lasting_access_refused",
            reason = RECENT_LOGIN_REQUIRED,
            user_id = %user.id,
            "a new token or connected app needs a recent login"
        );
    }
    refused
}
