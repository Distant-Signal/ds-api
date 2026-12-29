//! `Idempotency-Key`, for the routes that make a journey or a regular
//! journey: a request sent again with the same key and body gets the first
//! answer, and makes nothing more. Keys are the user's, across routes, and
//! last 24 hours (`data::delegated::claim_idempotency_key`). Without a key
//! each request is a new one.
//!
//! `POST /Journeys`, `POST /Journeys/{id}/legs` and `POST /JourneyTemplates`
//! take their body as a [`KeyedJson`] and make their rows between [`begin`]
//! and [`commit`].
//! `POST /Journeys/itinerary` and the replan routes, which answer a
//! delegated client or keep more with the key, share [`key_of`] and
//! [`hash`] and claim the key themselves.

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Request};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};

use crate::data::account::{self, NO_ACCOUNT};
use crate::data::delegated::{self, IdempotencyClaim};

/// The longest `Idempotency-Key` accepted (the column's own limit).
pub(crate) const MAX_KEY_LENGTH: usize = 200;

type Refused = (StatusCode, String);

/// The `Idempotency-Key` header: `Ok(None)` when absent, a sentence when
/// present but empty, too long or not visible ASCII.
pub(crate) fn key_of(headers: &HeaderMap) -> Result<Option<String>, String> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let key = value.to_str().unwrap_or_default().trim();
    if key.is_empty() || key.len() > MAX_KEY_LENGTH || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "Idempotency-Key must be 1 to {MAX_KEY_LENGTH} visible ASCII characters."
        ));
    }
    Ok(Some(key.to_owned()))
}

/// What a key is bound to: `request` names the route as well as the body.
pub(crate) fn hash(request: &impl Serialize) -> serde_json::Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(request)?)
    ))
}

/// A body that may come with an `Idempotency-Key`.
pub(crate) trait Keyed: DeserializeOwned {
    /// The route's name in the hash, so that a key used on one route is not
    /// replayed on another.
    const ROUTE: &'static str;
}

/// A request's key and what it is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestKey {
    key: String,
    hash: String,
}

impl RequestKey {
    /// The key of a request that is more than its body: `what` is bound to
    /// it too.
    pub(crate) fn bound_to(self, what: &impl Serialize) -> Result<Self, Refused> {
        let hash = hash(&(self.hash, what)).map_err(|err| failed("hash request")(err.into()))?;
        Ok(Self { hash, ..self })
    }
}

/// `axum::Json`, refusing exactly what it refuses, with the request's key.
/// The hash is of the JSON as sent, not of `T`, so a field added to `T`
/// never changes the hash of a request already answered.
#[derive(Debug)]
pub(crate) struct KeyedJson<T> {
    pub(crate) body: T,
    pub(crate) key: Option<RequestKey>,
}

impl<S: Send + Sync, T: Keyed> FromRequest<S> for KeyedJson<T> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        let key = key_of(request.headers())
            .map_err(|message| (StatusCode::BAD_REQUEST, message).into_response())?;
        let Some(key) = key else {
            let Json(body) = Json::<T>::from_request(request, state)
                .await
                .map_err(IntoResponse::into_response)?;
            return Ok(Self { body, key: None });
        };
        let (parts, body) = request.into_parts();
        let sent = Bytes::from_request(Request::from_parts(parts.clone(), body), state)
            .await
            .map_err(IntoResponse::into_response)?;
        let again = Request::from_parts(parts, Body::from(sent.clone()));
        let Json(body) = Json::<T>::from_request(again, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let hash = serde_json::from_slice::<serde_json::Value>(&sent)
            .and_then(|sent| hash(&(T::ROUTE, sent)))
            .map_err(|err| failed("hash request")(err.into()).into_response())?;
        Ok(Self {
            body,
            key: Some(RequestKey { key, hash }),
        })
    }
}

fn failed(operation: &'static str) -> impl Fn(anyhow::Error) -> Refused {
    move |err| {
        if let Some(unavailable) = crate::unavailable::response_for(&err) {
            return unavailable;
        }
        if let Some(deleted) = account::deleted_response_for(&err) {
            return deleted;
        }
        tracing::error!(error = ?err, operation, "idempotent request failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to {operation}"),
        )
    }
}

/// The answer a key already has: the first one, the 409 for another
/// request, or the 401 for a deleted account. `None`: go ahead.
fn answered(claim: IdempotencyClaim) -> Result<Option<Response>, Refused> {
    match claim {
        IdempotencyClaim::Fresh => Ok(None),
        IdempotencyClaim::Replay(answer) => Ok(Some(Json(answer).into_response())),
        IdempotencyClaim::Conflict => Err((
            StatusCode::CONFLICT,
            "This Idempotency-Key was already used for a different request.".to_owned(),
        )),
        IdempotencyClaim::NoAccount => Err((StatusCode::UNAUTHORIZED, NO_ACCOUNT.to_owned())),
    }
}

/// The answer an earlier request with `key` got, before anything else is
/// checked: a retry gets it even when the request would be refused by now
/// (a cap reached, a journey since deleted). [`begin`] still decides.
pub(crate) async fn earlier_answer(
    pool: &PgPool,
    user_id: &str,
    key: Option<&RequestKey>,
) -> Result<Option<Response>, Refused> {
    let Some(RequestKey { key, hash }) = key else {
        return Ok(None);
    };
    let claim = delegated::peek_idempotency_key(pool, user_id, key, hash)
        .await
        .map_err(failed("read idempotency key"))?;
    answered(claim)
}

/// What [`begin`] did.
pub(crate) enum Begun {
    /// The transaction to write on, which holds the key.
    Fresh(Transaction<'static, Postgres>),
    /// A request with the same key was answered meanwhile.
    Answered(Response),
}

/// Starts the write, claiming `key`. A request with the same key still
/// running is waited for.
pub(crate) async fn begin(
    pool: &PgPool,
    user_id: &str,
    key: Option<&RequestKey>,
) -> Result<Begun, Refused> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|err| failed("start transaction")(err.into()))?;
    if let Some(RequestKey { key, hash }) = key {
        let claim = delegated::claim_idempotency_key(&mut tx, user_id, key, hash)
            .await
            .map_err(failed("claim idempotency key"))?;
        let answer = match answered(claim) {
            Ok(None) => return Ok(Begun::Fresh(tx)),
            Ok(Some(answer)) => Ok(Begun::Answered(answer)),
            Err(refused) => Err(refused),
        };
        tx.rollback()
            .await
            .map_err(|err| failed("release idempotency key")(err.into()))?;
        return answer;
    }
    // The claim holds the account; without one, this does.
    account::require_account(&mut tx, user_id)
        .await
        .map_err(failed("read the account"))?;
    Ok(Begun::Fresh(tx))
}

/// The return journey a regular journey sent again still has
/// (`delegated::kept_return`), on [`begin`]'s transaction.
pub(crate) async fn kept_return(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    key: Option<&RequestKey>,
) -> Result<Option<i64>, Refused> {
    match key {
        Some(RequestKey { key, .. }) => delegated::kept_return(tx, user_id, key)
            .await
            .map_err(failed("read the kept return journey")),
        None => Ok(None),
    }
}

/// Commits what [`begin`] started, keeping `answer` for a retry.
pub(crate) async fn commit<T: Serialize + Sync>(
    mut tx: Transaction<'_, Postgres>,
    user_id: &str,
    key: Option<&RequestKey>,
    answer: &T,
) -> Result<(), Refused> {
    if let Some(RequestKey { key, .. }) = key {
        let answer =
            serde_json::to_value(answer).map_err(|err| failed("encode response")(err.into()))?;
        delegated::record_idempotent_response(&mut tx, user_id, key, &answer)
            .await
            .map_err(failed("record idempotency key"))?;
    }
    tx.commit()
        .await
        .map_err(|err| failed("commit")(err.into()))
}

/// Puts what became of a pinned train after the commit in the answer kept
/// for journey `journey_id`. Best effort: without it a retry says
/// `pending`, which was true at the commit.
pub(crate) async fn keep_resolution_status(
    pool: &PgPool,
    user_id: &str,
    key: Option<&RequestKey>,
    journey_id: i64,
    status: &str,
) {
    let Some(RequestKey { key, .. }) = key else {
        return;
    };
    let kept = sqlx::query(
        "UPDATE journey_idempotency_keys \
         SET response = jsonb_set(response, '{resolutionStatus}', to_jsonb($4::text)) \
         WHERE user_id = $1 AND idempotency_key = $2 \
           AND response->'journeyId' = to_jsonb($3::bigint)",
    )
    .bind(user_id)
    .bind(key)
    .bind(journey_id)
    .bind(status)
    .execute(pool)
    .await;
    if let Err(err) = kept {
        tracing::warn!(error = ?err, journey_id, "couldn't keep a pin's status with its answer");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Thing {
        name: String,
    }

    impl Keyed for Thing {
        const ROUTE: &'static str = "thing";
    }

    #[derive(Debug, Deserialize)]
    struct Other {}

    impl Keyed for Other {
        const ROUTE: &'static str = "other";
    }

    fn request(key: Option<&str>, content_type: &str, body: &str) -> Request {
        let mut builder = Request::builder()
            .method("POST")
            .header("content-type", content_type);
        if let Some(key) = key {
            builder = builder.header("idempotency-key", key);
        }
        builder.body(Body::from(body.to_owned())).unwrap()
    }

    async fn hash_of<T: Keyed>(body: &str) -> String {
        KeyedJson::<T>::from_request(request(Some("k"), "application/json", body), &())
            .await
            .ok()
            .and_then(|keyed| keyed.key)
            .expect("a key")
            .hash
    }

    #[tokio::test]
    async fn a_key_is_bound_to_its_route_and_body() {
        let first = hash_of::<Thing>(r#"{"name": "a", "more": 1}"#).await;
        assert_eq!(first.len(), 64);
        assert_eq!(hash_of::<Thing>(r#"{"more":1,"name":"a"}"#).await, first);
        assert_ne!(hash_of::<Thing>(r#"{"name": "b", "more": 1}"#).await, first);
        assert_ne!(hash_of::<Other>(r#"{"name": "a", "more": 1}"#).await, first);

        let keyless = KeyedJson::<Thing>::from_request(
            request(None, "application/json", r#"{"name": "a"}"#),
            &(),
        )
        .await
        .unwrap();
        assert_eq!((keyless.body.name.as_str(), keyless.key), ("a", None));
    }

    /// With or without a key, a bad body is refused as `Json` refuses it.
    #[tokio::test]
    async fn a_bad_body_is_refused_as_json_refuses_it() {
        for (content_type, body) in [
            ("text/plain", r#"{"name": "a"}"#),
            ("application/json", "{"),
            ("application/json", "{}"),
        ] {
            let expected = Json::<Thing>::from_request(request(None, content_type, body), &())
                .await
                .unwrap_err()
                .into_response()
                .status();
            for key in [None, Some("k")] {
                let refused =
                    KeyedJson::<Thing>::from_request(request(key, content_type, body), &())
                        .await
                        .unwrap_err();
                assert_eq!(refused.status(), expected, "{key:?} {content_type} {body}");
            }
        }
        let long = "k".repeat(MAX_KEY_LENGTH + 1);
        for key in [" ", "two words", long.as_str()] {
            let refused = KeyedJson::<Thing>::from_request(
                request(Some(key), "application/json", r#"{"name": "a"}"#),
                &(),
            )
            .await
            .unwrap_err();
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{key}");
        }
    }
}
