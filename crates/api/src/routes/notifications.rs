//! `/public/notifications`: the two endpoints the browser-side push
//! subscribe flow needs. See
//! docs/superpowers/specs/2026-09-02-line-status-notifications-design.md's
//! Decision 6 for the frontend flow this serves.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;

use crate::app::{App, Router};
use crate::auth::AuthenticatedUser;
use crate::data::notifications;
use crate::routes::journey_ref::DeviceId;

pub fn router() -> Router {
    Router::new()
        .route(
            "/notifications/vapid-public-key",
            axum::routing::get(get_vapid_public_key),
        )
        .route(
            "/notifications/subscribe",
            axum::routing::post(post_subscribe).delete(delete_subscribe),
        )
        .route("/notifications/devices", axum::routing::get(get_devices))
        .route(
            "/notifications/devices/{id}",
            axum::routing::delete(delete_device),
        )
}

/// `GET /notifications/devices`: the caller's devices with push on, most
/// recently used first, for the Notifications page (DS-153). Each has a
/// label from its browser ("Chrome on Android", or `null`), when it was
/// added and last used, and `endpointSha256`, so the page can mark "this
/// device" by hashing its own endpoint. The endpoint itself and its keys
/// are never sent.
async fn get_devices(
    State(app): State<App>,
    user: AuthenticatedUser,
) -> Result<Json<Vec<notifications::PushDevice>>, (StatusCode, String)> {
    notifications::list_push_devices(&app.database, &user.id)
        .await
        .map(Json)
        .map_err(|err| device_error(&err, "failed to list push devices"))
}

/// `DELETE /notifications/devices/{id}`: stops pushes to one of the
/// caller's devices. 204; 404 when it is not theirs.
async fn delete_device(
    State(app): State<App>,
    user: AuthenticatedUser,
    DeviceId(id): DeviceId,
) -> Result<StatusCode, (StatusCode, String)> {
    match notifications::delete_push_device(&app.database, &user.id, id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err((
            StatusCode::NOT_FOUND,
            "That device isn't in your list.".to_string(),
        )),
        Err(err) => Err(device_error(&err, "failed to delete a push device")),
    }
}

fn device_error(err: &anyhow::Error, message: &'static str) -> (StatusCode, String) {
    if let Some(unavailable) = crate::unavailable::response_for(err) {
        return unavailable;
    }
    tracing::error!(error = ?err, "{message}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "operation failed".to_string(),
    )
}

/// `DELETE /notifications/subscribe` `{endpoint}`: "Turn off on this
/// device". The browser unsubscribes its own `PushSubscription`; this
/// forgets the server's copy so nothing is sent to it again.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UnsubscribeRequest {
    endpoint: String,
}

/// 204 once deleted; 404 when the caller has no subscription for that
/// endpoint (already removed, or never theirs).
async fn delete_subscribe(
    State(app): State<App>,
    user: AuthenticatedUser,
    Json(body): Json<UnsubscribeRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    super::validate_short_text("The push endpoint", &body.endpoint, MAX_PUSH_ENDPOINT_CHARS)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    match notifications::delete_push_subscription_by_endpoint(
        &app.database,
        &user.id,
        &body.endpoint,
    )
    .await
    {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err((
            StatusCode::NOT_FOUND,
            "No notifications are on for that device.".to_string(),
        )),
        Err(err) => {
            if let Some(unavailable) = crate::unavailable::response_for(&err) {
                return Err(unavailable);
            }
            tracing::error!(error = ?err, "failed to delete push subscription");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to turn off notifications".to_string(),
            ))
        }
    }
}

/// Unauthenticated on purpose -- the browser needs this key BEFORE it has
/// established any session-gated call, to construct the
/// `PushManager.subscribe({ applicationServerKey })` call itself (Decision
/// 6). It is public key material; there is nothing to protect here.
async fn get_vapid_public_key(State(app): State<App>) -> String {
    app.config.vapid_public_key.clone()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscribeRequest {
    endpoint: String,
    keys: SubscribeKeys,
}

#[derive(Debug, Deserialize)]
struct SubscribeKeys {
    p256dh: String,
    auth: String,
}

/// Real push endpoints are well under 1 KB (FCM, Mozilla autopush and
/// Apple's web push all issue a few hundred characters).
const MAX_PUSH_ENDPOINT_CHARS: usize = 2048;
/// Longer than any real `p256dh` or `auth` (87 and 22 characters), so an
/// oversized one is refused before it is decoded.
const MAX_P256DH_CHARS: usize = 128;
const MAX_AUTH_CHARS: usize = 64;

/// What every refused push endpoint is told (scheme, address, DNS alike).
const PUSH_ENDPOINT_REFUSED: &str =
    "That push address can't be used. It must be a public https address.";

/// Runs the SSRF guard on `endpoint`. One message for every refusal:
/// telling "does not resolve" from "resolves to a disallowed address" would
/// let a caller probe the cluster's internal DNS. The reason stays in the
/// log, without the URL.
async fn check_push_endpoint(endpoint: &str) -> Result<(), (StatusCode, String)> {
    notifications::validate_push_endpoint(endpoint)
        .await
        .map_err(|reason| {
            tracing::info!(reason, "refused a push endpoint");
            (StatusCode::BAD_REQUEST, PUSH_ENDPOINT_REFUSED.to_string())
        })
}

/// Whether `p256dh` is an uncompressed P-256 point (65 bytes, the first
/// 0x04) and `auth` a 16-byte secret, both unpadded base64url: what the Push
/// API gives (RFC 8291 §2.1, §3.2) and what the notifier encrypts with.
fn are_push_keys(p256dh: &str, auth: &str) -> bool {
    let decode = |value: &str| URL_SAFE_NO_PAD.decode(value).unwrap_or_default();
    let point = decode(p256dh);
    point.len() == 65 && point[0] == 0x04 && decode(auth).len() == 16
}

/// Size and shape checks on the subscription body (API-7). Without them
/// the keys went into TEXT columns unbounded.
fn validate_subscribe_request(body: &SubscribeRequest) -> Result<(), String> {
    super::validate_short_text("The push endpoint", &body.endpoint, MAX_PUSH_ENDPOINT_CHARS)?;
    super::validate_short_text("The push key", &body.keys.p256dh, MAX_P256DH_CHARS)?;
    super::validate_short_text("The push secret", &body.keys.auth, MAX_AUTH_CHARS)?;
    if !are_push_keys(&body.keys.p256dh, &body.keys.auth) {
        return Err("The push subscription keys aren't in the expected format.".to_string());
    }
    Ok(())
}

/// Authenticated (Decision 6: a 401 here is what the frontend's
/// `useNeedsLogin()` reacts to). Body shape matches the Push API's own
/// `PushSubscription.toJSON()` output directly, so the frontend can pass
/// it through with no reshaping.
async fn post_subscribe(
    State(app): State<App>,
    user: AuthenticatedUser,
    headers: axum::http::HeaderMap,
    Json(body): Json<SubscribeRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let result = subscribe(&app, &user, &headers, body).await;
    // Usage analytics, phase 1 (DS-190).
    crate::usage_events::FeatureEvent::record_result(
        &result,
        |_| crate::usage_events::FeatureEvent::NotificationSubscribeSucceeded,
        crate::usage_events::FeatureEvent::NotificationSubscribeRejected,
        crate::usage_events::FeatureEvent::NotificationSubscribeError,
    );
    result
}

/// [`post_subscribe`]'s work.
async fn subscribe(
    app: &App,
    user: &AuthenticatedUser,
    headers: &axum::http::HeaderMap,
    body: SubscribeRequest,
) -> Result<StatusCode, (StatusCode, String)> {
    // SECURITY (2026-09 review): rejects a non-`https` endpoint or one
    // whose host resolves to a private/loopback/link-local/multicast IP,
    // BEFORE it ever reaches the database -- see
    // `notifications::validate_push_endpoint`'s own doc comment. Without
    // this, any logged-in user could register an arbitrary internal URL
    // as their push endpoint, and `crates/notifier/src/send.rs` would
    // later issue a VAPID-signed POST to it from inside the cluster on
    // every notification: an SSRF vector.
    validate_subscribe_request(&body).map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    check_push_endpoint(&body.endpoint).await?;

    // The device list's label ("Chrome on Android"); only the label is kept.
    let device_label = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .and_then(notifications::device_label);
    match notifications::upsert_push_subscription(
        &app.database,
        &user.id,
        &body.endpoint,
        &body.keys.p256dh,
        &body.keys.auth,
        device_label.as_deref(),
    )
    .await
    {
        Ok(notifications::PushSubscriptionUpsert::Saved) => Ok(StatusCode::NO_CONTENT),
        // SECURITY (2026-09 review): rejected, not silently reassigned --
        // see `upsert_push_subscription`'s own doc comment.
        Ok(notifications::PushSubscriptionUpsert::EndpointOwnedByAnotherUser) => Err((
            StatusCode::CONFLICT,
            "that push endpoint is already registered to a different account".to_string(),
        )),
        Err(err) => {
            if let Some(unavailable) = crate::unavailable::response_for(&err) {
                return Err(unavailable);
            }
            tracing::error!(error = ?err, "failed to upsert push subscription");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to save subscription".to_string(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(endpoint: &str, p256dh: &str, auth: &str) -> SubscribeRequest {
        SubscribeRequest {
            endpoint: endpoint.to_string(),
            keys: SubscribeKeys {
                p256dh: p256dh.to_string(),
                auth: auth.to_string(),
            },
        }
    }

    const REAL_P256DH: &str =
        "BNcRdreALRFXTkOOUHK1EtK2wtaz5Ry4YfYCA_0QTpQtUbVlUls0VJXg7A8u-Ts1XbjhazAkj7I99e8QcYP7DkM";
    const REAL_AUTH: &str = "tBHItJI5svbpez7KI4CCXg";

    /// A scheme, a private address, a loopback address and a name that does
    /// not resolve all get the same answer.
    #[tokio::test]
    async fn every_refused_endpoint_gets_the_same_message() {
        let mut answers = Vec::new();
        for endpoint in [
            "http://93.184.216.34/ep",
            "https://10.0.0.7/ep",
            "https://[::1]/ep",
            "https://no-such-host.invalid/ep",
            "not-a-url",
        ] {
            answers.push(check_push_endpoint(endpoint).await.unwrap_err());
        }
        for answer in &answers {
            assert_eq!(answer.0, StatusCode::BAD_REQUEST);
            assert_eq!(answer.1, PUSH_ENDPOINT_REFUSED);
        }
        assert!(!PUSH_ENDPOINT_REFUSED.contains("resolve"));
        assert!(!PUSH_ENDPOINT_REFUSED.contains("disallowed"));
    }

    #[test]
    fn a_real_browser_subscription_is_accepted() {
        let body = request(
            "https://fcm.googleapis.com/fcm/send/abc",
            REAL_P256DH,
            REAL_AUTH,
        );
        assert!(validate_subscribe_request(&body).is_ok());
    }

    #[test]
    fn oversized_keys_and_endpoints_are_rejected() {
        let huge = "A".repeat(1_000_000);
        for body in [
            request("https://push.example/x", &huge, REAL_AUTH),
            request("https://push.example/x", REAL_P256DH, &huge),
            request(
                &format!("https://push.example/{huge}"),
                REAL_P256DH,
                REAL_AUTH,
            ),
        ] {
            let err = validate_subscribe_request(&body).unwrap_err();
            assert!(err.contains("too long"), "{err}");
        }
    }

    #[test]
    fn keys_in_another_format_are_rejected() {
        let encode = |bytes: &[u8]| URL_SAFE_NO_PAD.encode(bytes);
        let point = URL_SAFE_NO_PAD.decode(REAL_P256DH).expect("base64url");
        let mut other_prefix = point.clone();
        other_prefix[0] = 0x05;
        let mut long = point.clone();
        long.push(0);
        for (p256dh, auth) in [
            (REAL_P256DH, "not base64!"),
            ("<script>", REAL_AUTH),
            ("", REAL_AUTH),
            (REAL_P256DH, ""),
            (encode(&point[..64]).as_str(), REAL_AUTH),
            (encode(&long).as_str(), REAL_AUTH),
            (encode(&other_prefix).as_str(), REAL_AUTH),
            (REAL_P256DH, encode(&[7; 15]).as_str()),
            (REAL_P256DH, encode(&[7; 17]).as_str()),
        ] {
            assert!(
                validate_subscribe_request(&request("https://push.example/x", p256dh, auth))
                    .is_err(),
                "{p256dh:?}/{auth:?} should be rejected"
            );
        }
    }
}
