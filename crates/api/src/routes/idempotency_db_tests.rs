//! A save sent again with its `Idempotency-Key`, against a live database:
//! `POST /Journeys`, `POST /Journeys/itinerary`, `POST /JourneyTemplates` and
//! `POST /Journeys/{id}/legs`. A delegated client's saves are in
//! `delegated_db_tests`, a move's retry in `journey_repeat_db_tests`.

use axum::body::Body;
use axum::extract::FromRequest;
use axum::http::{Request, StatusCode, header};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use super::idempotency::{KeyedJson, keep_resolution_status};
use crate::auth::hash_session_token;
use crate::data::users::insert_session;
use crate::test_support::{FixtureCleanup, lock_waiters_seen, wait_for_lock_waiters};
use crate::unavailable::UNAVAILABLE_BODY;

const USER: &str = "TEST-IDEMPOTENCY-USER";
const OTHER: &str = "TEST-IDEMPOTENCY-OTHER";
const CONFLICT: &str = "This Idempotency-Key was already used for a different request.";

async fn setup() -> (PgPool, FixtureCleanup, axum::Router) {
    let pool = ds_store::test_support::connect().await;
    let mut statements = Vec::new();
    for user in [USER, OTHER] {
        statements.extend([
            format!("DELETE FROM journeys WHERE user_id = '{user}'"),
            format!("DELETE FROM journey_templates WHERE user_id = '{user}'"),
            format!("DELETE FROM train_subscriptions WHERE user_id = '{user}'"),
            format!("DELETE FROM users WHERE id = '{user}'"),
        ]);
    }
    let cleanup = FixtureCleanup::new(&pool, statements).await;
    for user in [USER, OTHER] {
        sign_up(&pool, user).await;
    }
    let router = crate::app::Router::new()
        .merge(super::journeys::router())
        .merge(super::journey_templates::router())
        .merge(super::train::router())
        .with_state(crate::test_support::inert_app(pool.clone()));
    (pool, cleanup, router)
}

async fn sign_up(pool: &PgPool, user: &str) {
    sqlx::query("INSERT INTO users (id, name) VALUES ($1, $1)")
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    insert_session(pool, &hash_session_token(&cookie(user)), user, 14)
        .await
        .unwrap();
}

fn cookie(user: &str) -> String {
    format!("raw-token-of-{user}")
}

async fn send(
    router: &axum::Router,
    user: &str,
    (method, uri): (&str, &str),
    key: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(
            header::COOKIE,
            format!("distant_signal_session={}", cookie(user)),
        )
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(key) = key {
        request = request.header("idempotency-key", key);
    }
    let request = request.body(Body::from(body.to_string())).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

async fn post(
    router: &axum::Router,
    user: &str,
    uri: &str,
    key: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    send(router, user, ("POST", uri), key, body).await
}

async fn count(pool: &PgPool, table: &str, user: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table} WHERE user_id = $1"))
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A Tube ride an hour from now, as either route takes it.
fn ride(tag: &str) -> Value {
    json!({
        tag: "untracked", "transitMode": "tube", "originName": "Euston",
        "destinationName": "Victoria", "plannedDeparture": Utc::now() + Duration::hours(1),
        "plannedArrival": Utc::now() + Duration::hours(2),
    })
}

/// The two ways to save a journey, and a body for each.
fn saves() -> [(&'static str, Value); 2] {
    [
        ("/Journeys", json!({ "leg": ride("mode") })),
        ("/Journeys/itinerary", json!({ "legs": [ride("kind")] })),
    ]
}

/// A regular journey with a return, from a plan.
fn there_and_back() -> Value {
    let usual = |uid: &str, from: &str, to: &str| {
        json!({"legs": [{"trainUid": uid, "originCrs": from, "destinationCrs": to,
                         "departs": "07:48"}]})
    };
    let target = json!({"kind": "depart_after", "time": "07:45"});
    json!({"mode": "plan", "originCrs": "WOK", "destinationCrs": "WAT",
        "target": target, "usualItinerary": usual("Z12345", "WOK", "WAT"), "daysOfWeek": 31,
        "return": {"target": target, "usualItinerary": usual("Z54321", "WAT", "WOK")}})
}

async fn exec(pool: &PgPool, sql: &'static str, id: i64) {
    sqlx::query(sql).bind(id).execute(pool).await.unwrap();
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_journey_sent_twice_with_one_key_is_one_journey() {
    let (pool, _cleanup, router) = setup().await;
    let today = crate::routes::london_today();
    let legs = [
        (
            "pin",
            json!({"mode": "pin", "originCrs": "WAT", "serviceDate": today,
                   "scheduledDeparture": Utc::now() + Duration::hours(1)}),
        ),
        (
            "known",
            json!({"mode": "knownTrain", "trainUid": "Z99901", "serviceDate": today}),
        ),
        (
            "window",
            json!({"mode": "window", "originCrs": "WAT", "destinationCrs": "RDG",
                   "serviceDate": today, "departWindow": {"after": "08:00:00"}}),
        ),
        ("ride", ride("mode")),
    ];
    for (saved, (key, leg)) in (0..).zip(legs) {
        let body = json!({"customName": "Trip", "leg": leg});
        let (status, first) = post(&router, USER, "/Journeys", Some(key), &body).await;
        assert_eq!(status, StatusCode::OK, "{key}: {first}");
        assert!(first["journeyPublicId"].as_str().unwrap().starts_with("j_"));
        assert!(first["legPublicId"].as_str().unwrap().starts_with("l_"));
        assert_eq!(first["trackingId"].is_i64(), saved < 2, "{first}");
        assert_eq!(first["trackingPublicId"].is_string(), saved < 2, "{first}");
        let again = post(&router, USER, "/Journeys", Some(key), &body).await;
        assert_eq!(again, (StatusCode::OK, first), "{key}");
        assert_eq!(count(&pool, "journeys", USER).await, saved + 1, "{key}");
    }

    // Another body, or another route.
    let body = json!({ "leg": ride("mode") });
    let refused = (StatusCode::CONFLICT, json!(CONFLICT));
    assert_eq!(
        post(&router, USER, "/Journeys", Some("ride"), &body).await,
        refused
    );
    let template =
        json!({"mode": "manual", "legs": [{"originCrs": "WAT", "destinationCrs": "RDG"}]});
    assert_eq!(
        post(&router, USER, "/JourneyTemplates", Some("ride"), &template).await,
        refused
    );
    assert_eq!(count(&pool, "journeys", USER).await, 4);

    // The key is the user's own.
    let (status, theirs) = post(&router, OTHER, "/Journeys", Some("ride"), &body).await;
    assert_eq!(status, StatusCode::OK, "{theirs}");
    assert_eq!(count(&pool, "journeys", OTHER).await, 1);

    // A refused request leaves its key unused; a malformed key is refused.
    let mut bad = body.clone();
    bad["leg"]["transitMode"] = json!("teleport");
    let (status, _) = post(&router, USER, "/Journeys", Some("new"), &bad).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post(&router, USER, "/Journeys", Some("two words"), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post(&router, USER, "/Journeys", Some("new"), &body).await;
    assert_eq!(status, StatusCode::OK);

    // Without a key, each request is a journey, as before.
    for _ in 0..2 {
        let (status, _) = post(&router, USER, "/Journeys", None, &body).await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(count(&pool, "journeys", USER).await, 7);
}

/// A pin's timetable match runs after the save: a retry gets its outcome.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_pins_later_status_is_kept_with_its_answer() {
    let (pool, _cleanup, router) = setup().await;
    let body = json!({ "leg": ride("mode") });
    let (_, first) = post(&router, USER, "/Journeys", Some("pin"), &body).await;
    let id = first["journeyId"].as_i64().unwrap();
    let request = Request::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header("idempotency-key", "pin")
        .body(Body::from(body.to_string()))
        .unwrap();
    let sent: KeyedJson<super::journeys::CreateJourneyRequest> =
        KeyedJson::from_request(request, &()).await.unwrap();
    for (journey, expected) in [(id + 1, Value::Null), (id, json!("schedule_matched"))] {
        keep_resolution_status(&pool, USER, sent.key.as_ref(), journey, "schedule_matched").await;
        let (_, again) = post(&router, USER, "/Journeys", Some("pin"), &body).await;
        assert_eq!(again["resolutionStatus"], expected, "{again}");
        assert_eq!(again["journeyId"], first["journeyId"]);
    }
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_key_whose_journey_is_gone_is_unused() {
    let (pool, _cleanup, router) = setup().await;
    for (uri, body) in saves() {
        let key = Some(uri);
        let (status, first) = post(&router, USER, uri, key, &body).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let path = format!("/Journeys/{}", first["journeyId"]);
        let (status, _) = send(&router, USER, ("DELETE", &path), None, &Value::Null).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Saved again, and that is the key's answer now.
        let (status, second) = post(&router, USER, uri, key, &body).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_ne!(second["journeyId"], first["journeyId"]);
        assert_eq!(count(&pool, "journeys", USER).await, 1, "{uri}");
        let again = post(&router, USER, uri, key, &body).await;
        assert_eq!(again, (StatusCode::OK, second.clone()));

        // A journey that isn't the person's any more is never named.
        sqlx::query("UPDATE journeys SET user_id = $1 WHERE user_id = $2")
            .bind(OTHER)
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
        let (status, third) = post(&router, USER, uri, key, &body).await;
        assert_eq!(status, StatusCode::OK, "{third}");
        assert_ne!(third["journeyId"], second["journeyId"]);
        assert_eq!(count(&pool, "journeys", USER).await, 1);

        // Unused means for any body, and the new one is bound to it.
        sqlx::query("DELETE FROM journeys WHERE user_id = $1")
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
        let mut other = body.clone();
        other["customName"] = json!("Another");
        let (status, fourth) = post(&router, USER, uri, key, &other).await;
        assert_eq!(status, StatusCode::OK, "{fourth}");
        let (status, _) = post(&router, USER, uri, key, &body).await;
        assert_eq!(status, StatusCode::CONFLICT);

        sqlx::query("DELETE FROM journeys WHERE user_id = $1")
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
    }
}

/// A retry that meets the delete half way waits for it, and answers by how
/// it ends.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_retry_during_the_delete_never_names_the_deleted_journey() {
    let (pool, _cleanup, router) = setup().await;
    for (uri, body) in saves() {
        for deleted in [false, true] {
            let key = format!("{uri}-{deleted}");
            let (_, first) = post(&router, USER, uri, Some(&key), &body).await;
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("DELETE FROM journeys WHERE id = $1")
                .bind(first["journeyId"].as_i64().unwrap())
                .execute(&mut *tx)
                .await
                .unwrap();
            let retry = {
                let (router, key, body) = (router.clone(), key.clone(), body.clone());
                tokio::spawn(async move { post(&router, USER, uri, Some(&key), &body).await })
            };
            wait_for_lock_waiters(&pool, 1).await;
            if deleted {
                tx.commit().await.unwrap();
            } else {
                tx.rollback().await.unwrap();
            }
            let (status, answer) = retry.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(answer["journeyId"] != first["journeyId"], deleted, "{uri}");
            let id = answer["journeyId"].as_i64().unwrap();
            let there: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM journeys WHERE id = $1)")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert!(there, "{uri}");
        }
        assert_eq!(count(&pool, "journeys", USER).await, 2);
        sqlx::query("DELETE FROM journeys WHERE user_id = $1")
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
    }
}

/// The same request twice at once is one journey, both for a new key and
/// for one whose journey was deleted.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_same_save_twice_at_once_is_one_journey() {
    let (pool, _cleanup, router) = setup().await;
    for (uri, body) in saves() {
        let mut last = Value::Null;
        for _ in 0..2 {
            let (one, two) = tokio::join!(
                post(&router, USER, uri, Some(uri), &body),
                post(&router, USER, uri, Some(uri), &body),
            );
            assert_eq!(one.0, StatusCode::OK, "{}", one.1);
            assert_eq!(one, two);
            assert_ne!(one.1["journeyId"], last);
            last = one.1["journeyId"].clone();
            assert_eq!(count(&pool, "journeys", USER).await, 1, "{uri}");
            sqlx::query("DELETE FROM journeys WHERE user_id = $1")
                .bind(USER)
                .execute(&pool)
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_regular_journey_sent_twice_with_one_key_is_one() {
    let (pool, _cleanup, router) = setup().await;
    let uri = "/JourneyTemplates";
    let window = json!({"leg": {"mode": "window", "originCrs": "WAT", "destinationCrs": "RDG",
        "serviceDate": crate::routes::london_today(), "departWindow": {"after": "08:00:00"}}});
    let (status, source) = post(&router, USER, "/Journeys", None, &window).await;
    assert_eq!(status, StatusCode::OK, "{source}");
    for (made, body) in [
        (
            1,
            json!({"mode": "manual", "legs": [{"originCrs": "WAT", "destinationCrs": "RDG"}]}),
        ),
        (
            1,
            json!({"mode": "fromJourney", "journeyId": source["journeyPublicId"]}),
        ),
        (2, there_and_back()),
    ] {
        let key = body["mode"].as_str().unwrap().to_owned();
        let (status, first) = post(&router, USER, uri, Some(&key), &body).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["returnTemplateId"].is_i64(), made == 2, "{first}");
        let again = post(&router, USER, uri, Some(&key), &body).await;
        assert_eq!(again, (StatusCode::OK, first.clone()));
        assert_eq!(count(&pool, "journey_templates", USER).await, made);

        let mut other = body.clone();
        other["customName"] = json!("Another");
        let refused = post(&router, USER, uri, Some(&key), &other).await;
        assert_eq!(refused, (StatusCode::CONFLICT, json!(CONFLICT)));

        // Deleted: the retry makes it again.
        sqlx::query("DELETE FROM journey_templates WHERE user_id = $1")
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
        let (status, second) = post(&router, USER, uri, Some(&key), &body).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_ne!(second["templateId"], first["templateId"]);
        assert_eq!(count(&pool, "journey_templates", USER).await, made);

        // Without a key, each request makes one.
        let (status, _) = post(&router, USER, uri, None, &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(count(&pool, "journey_templates", USER).await, 2 * made);
        sqlx::query("DELETE FROM journey_templates WHERE user_id = $1")
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
    }

    // The regular journey stands without the journey it was made from.
    let body = json!({"mode": "fromJourney", "journeyId": source["journeyPublicId"]});
    let (_, first) = post(&router, USER, uri, Some("from"), &body).await;
    sqlx::query("DELETE FROM journeys WHERE user_id = $1")
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    let again = post(&router, USER, uri, Some("from"), &body).await;
    assert_eq!(again, (StatusCode::OK, first));
}

/// With only one half of a regular journey left, a retry neither makes that
/// half twice nor names the other.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_regular_journey_with_one_half_deleted_is_not_made_twice() {
    const DELETE: &str = "DELETE FROM journey_templates WHERE id = $1";
    let (pool, _cleanup, router) = setup().await;
    let uri = "/JourneyTemplates";
    let body = there_and_back();
    let send = async || post(&router, USER, uri, Some("pair"), &body).await;
    let (status, first) = send().await;
    assert_eq!(status, StatusCode::OK, "{first}");

    // The return is gone: the outbound half is the answer, on its own.
    exec(&pool, DELETE, first["returnTemplateId"].as_i64().unwrap()).await;
    let mut alone = first.clone();
    alone["returnTemplateId"] = Value::Null;
    alone["returnTemplatePublicId"] = Value::Null;
    assert_eq!(send().await, (StatusCode::OK, alone));
    assert_eq!(count(&pool, "journey_templates", USER).await, 1);

    // Both are gone: both again.
    exec(&pool, DELETE, first["templateId"].as_i64().unwrap()).await;
    let (status, mut last) = send().await;
    assert_eq!(status, StatusCode::OK, "{last}");
    assert!(last["returnTemplateId"].is_i64(), "{last}");
    assert_eq!(count(&pool, "journey_templates", USER).await, 2);

    // The outbound half is gone: that half again, with the return there is.
    for _ in 0..2 {
        exec(&pool, DELETE, last["templateId"].as_i64().unwrap()).await;
        let mut other = body.clone();
        other["customName"] = json!("Another");
        let refused = post(&router, USER, uri, Some("pair"), &other).await;
        assert_eq!(refused, (StatusCode::CONFLICT, json!(CONFLICT)));

        let (one, two) = tokio::join!(send(), send());
        assert_eq!(one.0, StatusCode::OK, "{}", one.1);
        assert_eq!(one, two);
        let next = one.1;
        assert_ne!(next["templateId"], last["templateId"]);
        for field in ["returnTemplateId", "returnTemplatePublicId"] {
            assert_eq!(next[field], last[field]);
        }
        assert_eq!(count(&pool, "journey_templates", USER).await, 2);
        let (there, back) = (
            next["templateId"].as_i64().unwrap(),
            next["returnTemplateId"].as_i64().unwrap(),
        );
        let pairs: Vec<(i64, Option<i64>)> = sqlx::query_as(
            "SELECT id, paired_template_id FROM journey_templates WHERE user_id = $1 ORDER BY id",
        )
        .bind(USER)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(pairs, [(back, Some(there)), (there, Some(back))]);
        last = next;
    }
}

/// A regular journey with a return, saved with `key`, whose outbound half
/// was deleted and made again: so its id is the higher one.
async fn remade_pair(pool: &PgPool, router: &axum::Router, key: &str) -> (Value, i64, i64) {
    let body = there_and_back();
    let mut made = Value::Null;
    for again in [false, true] {
        let (status, answer) = post(router, USER, "/JourneyTemplates", Some(key), &body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        if !again {
            exec(
                pool,
                "DELETE FROM journey_templates WHERE id = $1",
                answer["templateId"].as_i64().unwrap(),
            )
            .await;
        }
        made = answer;
    }
    let there = made["templateId"].as_i64().unwrap();
    let back = made["returnTemplateId"].as_i64().unwrap();
    assert!(back < there);
    (made, there, back)
}

async fn pair_of(pool: &PgPool, id: i64) -> Option<i64> {
    sqlx::query_scalar("SELECT paired_template_id FROM journey_templates WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A retry takes the two halves in the order everything else does, and the
/// user before either: an edit of the pair or an account deletion that
/// meets it never gives way.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_retried_pair_locks_in_the_order_of_an_edit_and_a_deletion() {
    const LOCK: &str = "SELECT id FROM journey_templates WHERE id = $1 FOR UPDATE";
    let (pool, _cleanup, router) = setup().await;
    let body = there_and_back();
    let (made, there, back) = remade_pair(&pool, &router, "pair").await;
    let send = async || post(&router, USER, "/JourneyTemplates", Some("pair"), &body).await;

    // As `regular_journeys::lock_with_pair` takes them.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(LOCK)
        .bind(back)
        .execute(&mut *tx)
        .await
        .unwrap();
    let (answer, ()) = tokio::join!(send(), async {
        wait_for_lock_waiters(&pool, 1).await;
        sqlx::query("SET LOCAL lock_timeout = '1s'")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(LOCK)
            .bind(there)
            .execute(&mut *tx)
            .await
            .expect("the retry holds nothing");
        tx.rollback().await.unwrap();
    });
    assert_eq!(answer, (StatusCode::OK, made));

    // The deletion's cascade, in the opposite order.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(USER)
        .execute(&mut *tx)
        .await
        .unwrap();
    let (answer, ()) = tokio::join!(send(), async {
        wait_for_lock_waiters(&pool, 1).await;
        for id in [there, back] {
            sqlx::query(LOCK).bind(id).execute(&mut *tx).await.unwrap();
        }
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(USER)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    });
    assert_eq!(answer.0, StatusCode::UNAUTHORIZED, "{}", answer.1);
}

/// A pair shares its recurrence, so an outbound half made again is linked
/// only to a return that still runs when it does.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn an_outbound_half_made_again_is_not_linked_to_a_return_that_differs() {
    let (pool, _cleanup, router) = setup().await;
    for change in [
        "UPDATE journey_templates SET active = FALSE WHERE id = $1",
        "UPDATE journey_templates SET paused_until = CURRENT_DATE + 7 WHERE id = $1",
        "UPDATE journey_templates SET days_of_week = 1 WHERE id = $1",
        "UPDATE journey_templates SET ends_on = CURRENT_DATE + 7 WHERE id = $1",
        "UPDATE journey_templates SET skip_bank_holidays = FALSE WHERE id = $1",
        "UPDATE journey_templates SET destination_crs = 'GLD' WHERE id = $1",
        "INSERT INTO journey_template_extra_dates (template_id, service_date) \
         VALUES ($1, CURRENT_DATE + 7)",
    ] {
        let (made, there, back) = remade_pair(&pool, &router, "pair").await;
        assert_eq!(pair_of(&pool, there).await, Some(back));
        exec(&pool, "DELETE FROM journey_templates WHERE id = $1", there).await;
        exec(&pool, change, back).await;
        let body = there_and_back();
        let send = async || post(&router, USER, "/JourneyTemplates", Some("pair"), &body).await;
        let (status, next) = send().await;
        assert_eq!(status, StatusCode::OK, "{next}");
        assert_eq!(next["returnTemplateId"], made["returnTemplateId"]);
        let there = next["templateId"].as_i64().unwrap();
        assert_eq!(pair_of(&pool, there).await, None, "{change}");
        assert_eq!(pair_of(&pool, back).await, None, "{change}");
        // The return is still this save's: it is not made again.
        assert_eq!(send().await, (StatusCode::OK, next));
        assert_eq!(count(&pool, "journey_templates", USER).await, 2);
        sqlx::query("DELETE FROM journey_templates WHERE user_id = $1")
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
    }
}

/// Deleting both halves of a pair at once, and pausing one that is being
/// linked meanwhile.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn changes_to_both_halves_of_a_pair_at_once_wait_for_each_other() {
    let (pool, _cleanup, router) = setup().await;
    let (_, there, back) = remade_pair(&pool, &router, "pair").await;

    sqlx::query("UPDATE journey_templates SET paired_template_id = NULL WHERE user_id = $1")
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "UPDATE journey_templates SET paired_template_id = CASE id WHEN $1 THEN $2 ELSE $1 END \
         WHERE id IN ($1, $2)",
    )
    .bind(there)
    .bind(back)
    .execute(&mut *tx)
    .await
    .unwrap();
    let path = format!("/JourneyTemplates/{back}/active");
    let pause = json!({"active": false});
    let (paused, ()) = tokio::join!(send(&router, USER, ("PUT", &path), None, &pause), async {
        wait_for_lock_waiters(&pool, 1).await;
        tx.commit().await.unwrap();
    });
    assert_eq!(paused.0, StatusCode::OK, "{}", paused.1);
    assert_eq!(paused.1["templateIds"], json!([back, there]));

    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM journey_templates WHERE id = $1 FOR UPDATE")
        .bind(back)
        .execute(&mut *tx)
        .await
        .unwrap();
    let paths = [there, back].map(|id| format!("/JourneyTemplates/{id}"));
    let delete = async |path: &str| {
        send(&router, USER, ("DELETE", path), None, &Value::Null)
            .await
            .0
    };
    let (one, two, ()) = tokio::join!(delete(&paths[0]), delete(&paths[1]), async {
        wait_for_lock_waiters(&pool, 2).await;
        tx.rollback().await.unwrap();
    });
    assert_eq!([one, two], [StatusCode::NO_CONTENT; 2]);
    assert_eq!(count(&pool, "journey_templates", USER).await, 0);
}

/// The answer to `request` when `user`'s account is deleted while it runs,
/// step by step as `data::account::delete_account` does. The request must
/// wait for the deletion, and hold nothing the deletion needs.
async fn during_account_deletion(
    pool: &PgPool,
    user: &str,
    request: impl Future<Output = (StatusCode, Value)>,
) -> (StatusCode, Value) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(user)
        .execute(&mut *tx)
        .await
        .unwrap();
    let mut request = std::pin::pin!(request);
    let mut answer = None;
    let waited = tokio::select! {
        early = &mut request => {
            answer = Some(early);
            false
        }
        waited = lock_waiters_seen(pool, 1) => waited,
    };
    let failure = if waited {
        sqlx::query("SET LOCAL lock_timeout = '1s'")
            .execute(&mut *tx)
            .await
            .unwrap();
        let deleted = sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user)
            .execute(&mut *tx)
            .await;
        deleted
            .err()
            .map(|err| format!("the deletion gave way: {err}"))
    } else {
        Some("the request did not wait for the deletion".to_owned())
    };
    let Some(failure) = failure else {
        tx.commit().await.unwrap();
        return request.await;
    };
    // Every lock goes before the panic: the fixture cleanup it runs would
    // wait for one for ever.
    tx.rollback().await.unwrap();
    if answer.is_none() {
        answer = Some(request.await);
    }
    pool.close().await;
    panic!("{failure}, and got {answer:?}");
}

/// An account deleted while a save with a key runs: the save waits for it
/// holding nothing the deletion needs, and is then signed out.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_save_during_account_deletion_neither_blocks_it_nor_fails() {
    let (pool, _cleanup, router) = setup().await;
    // A key whose journey is gone, then a new one.
    for (user, used) in [(USER, true), (OTHER, false)] {
        let (uri, body) = ("/Journeys", json!({ "leg": ride("mode") }));
        if used {
            let (_, first) = post(&router, user, uri, Some("key"), &body).await;
            exec(
                &pool,
                "DELETE FROM journeys WHERE id = $1",
                first["journeyId"].as_i64().unwrap(),
            )
            .await;
        }
        let save = post(&router, user, uri, Some("key"), &body);
        assert_eq!(
            during_account_deletion(&pool, user, save).await,
            (
                StatusCode::UNAUTHORIZED,
                json!("session expired or unknown")
            )
        );
    }
}

/// The same without a key, on every route that makes a journey or a regular
/// one (DS-1228).
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_save_without_a_key_during_account_deletion_is_signed_out() {
    use crate::data::account::{AccountDeleted, delete_account};
    use crate::data::journeys::{IrishTrainToTrack, track_irish_train_on_its_own};

    let (pool, _cleanup, router) = setup().await;
    let today = crate::routes::london_today();
    let departure = Utc::now() + Duration::hours(1);
    let pin = json!({"origin_crs": "WAT", "service_date": today, "scheduled_departure": departure});
    let template =
        json!({"mode": "manual", "legs": [{"originCrs": "WAT", "destinationCrs": "RDG"}]});
    let by_uid = format!("/Train/by-uid/Z99901/{today}/track");
    let mut requests = saves().to_vec();
    requests.extend([
        ("/JourneyTemplates", template),
        ("/Train/track", pin),
        (by_uid.as_str(), Value::Null),
    ]);
    for (uri, body) in requests {
        let save = post(&router, USER, uri, None, &body);
        let saved = during_account_deletion(&pool, USER, save).await;
        let signed_out = json!("session expired or unknown");
        assert_eq!(saved, (StatusCode::UNAUTHORIZED, signed_out), "{uri}");
        sign_up(&pool, USER).await;
        // The request itself is a good one.
        let (status, saved) = post(&router, USER, uri, None, &body).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {saved}");
        delete_account(&pool, USER).await.unwrap();
        sign_up(&pool, USER).await;
    }

    let train = IrishTrainToTrack {
        train_uid: "ie:ZI99",
        service_date: today,
        origin_name: "Dublin Connolly",
        destination_name: "Cork",
        scheduled_departure: None,
        pin_origin_ref: None,
    };
    let err = track_irish_train_on_its_own(&pool, "TEST-IDEMPOTENCY-NOBODY", &train)
        .await
        .unwrap_err();
    assert!(err.is::<AccountDeleted>(), "{err:?}");
}

/// A save that would wait too long for another request's row gives its
/// connection back with a retryable 503, and leaves the key as it was.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_save_does_not_wait_long_for_another_request() {
    let (pool, _cleanup, router) = setup().await;
    let busy: Value = serde_json::from_str(UNAVAILABLE_BODY).unwrap();
    for (uri, body) in saves() {
        let send = async || post(&router, USER, uri, Some(uri), &body).await;

        // The first request with the key is still running.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO journey_idempotency_keys (user_id, idempotency_key, request_hash) \
             VALUES ($1, $2, repeat('0', 64))",
        )
        .bind(USER)
        .bind(uri)
        .execute(&mut *tx)
        .await
        .unwrap();
        assert_eq!(
            send().await,
            (StatusCode::SERVICE_UNAVAILABLE, busy.clone())
        );
        tx.rollback().await.unwrap();
        let first = send().await;
        assert_eq!(first.0, StatusCode::OK, "{}", first.1);

        // Its journey is being changed.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM journeys WHERE user_id = $1 FOR UPDATE")
            .bind(USER)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            send().await,
            (StatusCode::SERVICE_UNAVAILABLE, busy.clone())
        );
        tx.rollback().await.unwrap();
        assert_eq!(send().await, first);
        assert_eq!(count(&pool, "journeys", USER).await, 1);
        sqlx::query("DELETE FROM journeys WHERE user_id = $1")
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
    }
}

/// The wait's limit ends with the claim: the write after it has the
/// connection's own.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_short_wait_is_the_claims_only() {
    let (pool, _cleanup, _router) = setup().await;
    let mut tx = pool.begin().await.unwrap();
    let limit = "SELECT current_setting('lock_timeout')";
    let before: String = sqlx::query_scalar(limit).fetch_one(&mut *tx).await.unwrap();
    crate::data::delegated::claim_idempotency_key(&mut tx, USER, "key", &"0".repeat(64))
        .await
        .unwrap();
    let after: String = sqlx::query_scalar(limit).fetch_one(&mut *tx).await.unwrap();
    assert_eq!(after, before);
    tx.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_leg_added_twice_with_one_key_is_one_leg() {
    let (pool, _cleanup, router) = setup().await;
    let today = crate::routes::london_today();
    let mut journeys = Vec::new();
    for _ in 0..2 {
        let body = json!({ "leg": ride("mode") });
        let (status, made) = post(&router, USER, "/Journeys", None, &body).await;
        assert_eq!(status, StatusCode::OK, "{made}");
        journeys.push(made);
    }
    let journey = journeys[0]["journeyId"].as_i64().unwrap();
    let uri = format!("/Journeys/{journey}/legs");
    let legs = async || -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM journey_legs WHERE journey_id = $1")
            .bind(journey)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let bodies = [
        (
            "known",
            json!({"mode": "knownTrain", "trainUid": "Z99901", "serviceDate": today}),
        ),
        (
            "window",
            json!({"mode": "window", "originCrs": "WAT", "destinationCrs": "RDG",
                   "serviceDate": today, "departWindow": {"after": "08:00:00"}}),
        ),
        ("ride", ride("mode")),
    ];
    for (added, (key, body)) in (2..).zip(&bodies) {
        let (one, two) = tokio::join!(
            post(&router, USER, &uri, Some(key), body),
            post(&router, USER, &uri, Some(key), body),
        );
        assert_eq!(one.0, StatusCode::OK, "{key}: {}", one.1);
        assert_eq!(one, two, "{key}");
        assert!(one.1["legPublicId"].as_str().unwrap().starts_with("l_"));
        assert_eq!(one.1["trackingId"].is_i64(), *key == "known", "{}", one.1);
        assert_eq!(post(&router, USER, &uri, Some(key), body).await, one);
        assert_eq!(legs().await, added, "{key}");
    }

    // The key is the journey's, the place's and the body's.
    let (key, body) = &bodies[2];
    let refused = (StatusCode::CONFLICT, json!(CONFLICT));
    let elsewhere = format!("/Journeys/{}/legs", journeys[1]["journeyId"]);
    let before = format!(
        "{uri}?before={}",
        journeys[0]["legPublicId"].as_str().unwrap()
    );
    for (uri, body) in [(&elsewhere, body), (&before, body), (&uri, &bodies[1].1)] {
        assert_eq!(post(&router, USER, uri, Some(key), body).await, refused);
    }
    let (status, _) = post(&router, OTHER, &uri, Some(key), body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A refused leg leaves its key unused.
    let nowhere = format!("{elsewhere}?before={}", journeys[0]["legId"]);
    let (status, _) = post(&router, USER, &nowhere, Some("new"), body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, first) = post(&router, USER, &before, Some("new"), body).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(legs().await, 5);

    // Deleted: the retry adds it again, while the journey is there.
    let path = format!("{uri}/{}", first["legId"]);
    let (status, _) = send(&router, USER, ("DELETE", &path), None, &Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, second) = post(&router, USER, &before, Some("new"), body).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_ne!(second["legId"], first["legId"]);
    assert_eq!(legs().await, 5);
    for added in [6, 7] {
        let (status, _) = post(&router, USER, &uri, None, body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(legs().await, added);
    }
    exec(&pool, "DELETE FROM journeys WHERE id = $1", journey).await;
    let (status, _) = post(&router, USER, &uri, Some(key), body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
