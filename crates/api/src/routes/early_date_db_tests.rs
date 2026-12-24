//! A date before 4713 BC, which Postgres cannot hold, is a 400 and not a
//! server error on the routes that look up or save a date the caller chose.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use ds_store::test_support::transit;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::auth::hash_session_token;
use crate::unavailable::{DATE_TOO_EARLY, response_for};

const EARLY: &str = "-9999-01-01";
const EARLY_TIME: &str = "-9999-01-01T00:00:00Z";
const NETWORK: &str = "test-early-date";
const USER: &str = "early-date-user";
const COOKIE: &str = "raw-early-date-session";

async fn connect() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect to postgres")
}

async fn cleanup(pool: &PgPool) {
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(USER)
        .execute(pool)
        .await
        .expect("delete the fixture user");
}

/// A transit network whose timetable has no first day: with one, a date
/// before it is answered without asking the database.
async fn seed_network(pool: &PgPool) {
    transit::seed(
        pool,
        NETWORK,
        NaiveDate::from_ymd_opt(2026, 10, 14).unwrap(),
    )
    .await;
    let owner = ds_store::test_support::schedule_fixture_pool(pool).await;
    sqlx::query("UPDATE transit_feed_versions SET horizon_from = NULL WHERE network = $1")
        .bind(NETWORK)
        .execute(&owner)
        .await
        .expect("open the horizon");
}

/// The ids of what [`seed`] made for the user.
struct Fixture {
    template: i64,
    journey: i64,
    /// A leg with a time window.
    leg: i64,
    /// A leg with a train.
    train_leg: i64,
}

/// The user, a session, a regular journey and a journey with two legs.
async fn seed(pool: &PgPool) -> Fixture {
    sqlx::query("INSERT INTO users (id, name) VALUES ($1, $1)")
        .bind(USER)
        .execute(pool)
        .await
        .expect("seed the user");
    sqlx::query(
        "INSERT INTO sessions (id, user_id, expires_at) VALUES ($1, $2, now() + INTERVAL '1 day')",
    )
    .bind(hash_session_token(COOKIE))
    .bind(USER)
    .execute(pool)
    .await
    .expect("seed the session");
    let template = sqlx::query_scalar(
        "INSERT INTO journey_templates (user_id, days_of_week, active) \
         VALUES ($1, 127, TRUE) RETURNING id",
    )
    .bind(USER)
    .fetch_one(pool)
    .await
    .expect("seed the regular journey");
    let journey = sqlx::query_scalar("INSERT INTO journeys (user_id) VALUES ($1) RETURNING id")
        .bind(USER)
        .fetch_one(pool)
        .await
        .expect("seed the journey");
    let leg = sqlx::query_scalar(
        "INSERT INTO journey_legs \
             (journey_id, leg_order, origin_crs, destination_crs, service_date, depart_after, \
              match_mode) \
         VALUES ($1, 1, 'ZQA', 'ZQB', '2099-01-05', '08:00', 'unmatched') RETURNING id",
    )
    .bind(journey)
    .fetch_one(pool)
    .await
    .expect("seed the leg");
    let subscription = ds_store::test_support::seed_tracked_train(pool, USER).await;
    let train_leg = sqlx::query_scalar(
        "INSERT INTO journey_legs \
             (journey_id, leg_order, origin_crs, destination_crs, service_date, \
              train_subscription_id, match_mode) \
         VALUES ($1, 2, 'ZQB', 'ZQC', '2026-09-02', $2, 'manual') RETURNING id",
    )
    .bind(journey)
    .bind(subscription)
    .fetch_one(pool)
    .await
    .expect("seed the leg with a train");
    Fixture {
        template,
        journey,
        leg,
        train_leg,
    }
}

/// Asks every route with a date Postgres cannot hold, and returns the answers
/// that are not the expected 400.
async fn wrong_answers(pool: PgPool) -> Vec<String> {
    let Fixture {
        template,
        journey,
        leg,
        train_leg,
    } = seed(&pool).await;
    seed_network(&pool).await;
    let mut app =
        Arc::try_unwrap(crate::test_support::inert_app(pool.clone())).expect("a fresh app");
    app.config.transit_networks = vec![NETWORK.to_string()];
    // What a pass dated so early would give its owner to save it with.
    let prefill = crate::ticket_prefill::issue(
        &app.config.sso_client_secret,
        USER,
        train_leg,
        Some(EARLY_TIME.parse().unwrap()),
        Utc::now(),
    );
    let router = crate::app::Router::new()
        .merge(super::train::router())
        .merge(super::journeys::router())
        .merge(super::journey_templates::router())
        .merge(super::trips::router())
        .nest("/public", super::public_router())
        .with_state(Arc::new(app));

    let window = json!({
        "mode": "window",
        "originCrs": "ZQA",
        "destinationCrs": "ZQB",
        "serviceDate": EARLY,
        "departWindow": { "after": "08:00:00" },
    });
    let train = json!({ "mode": "knownTrain", "trainUid": "Z99999", "serviceDate": EARLY });
    let pin = json!({
        "mode": "pin",
        "originCrs": "ZQA",
        "scheduledDeparture": Utc::now(),
        "serviceDate": EARLY,
    });
    let get = |uri: String| ("GET", uri, None);
    let requests: Vec<(&str, String, Option<Value>)> = vec![
        get(format!("/public/lines/c2c/schedule?date={EARLY}")),
        get(format!("/public/lines/c2c/trains?date={EARLY}")),
        get(format!(
            "/public/lines/c2c/trains?view=summary&date={EARLY}"
        )),
        get(format!("/public/lines/c2c/timetable?date={EARLY}")),
        get(format!(
            "/Trips/plan?origin=ZQA&destination=ZQB&date={EARLY}"
        )),
        get(format!("/Train/by-uid/Z99999/{EARLY}")),
        get(format!("/public/island-of-ireland/trains/A999/{EARLY}")),
        get(format!(
            "/Journeys/{journey}/legs/{leg}/candidates?origin=ZQA&destination=ZQB\
             &departAfter=08:00&serviceDate={EARLY}"
        )),
        get(format!("/public/transit/{NETWORK}/lines/blue?date={EARLY}")),
        get(format!(
            "/public/transit/{NETWORK}/lines/blue/timetable?date={EARLY}"
        )),
        get(format!(
            "/public/transit/{NETWORK}/stops/{}?date={EARLY}",
            transit::A
        )),
        get(format!(
            "/public/transit/{NETWORK}/stops/{}/departures?date={EARLY}",
            transit::A
        )),
        (
            "PUT",
            format!("/Journeys/{journey}/legs/{train_leg}/ticket"),
            Some(json!({
                "ticketType": "single",
                "source": "wallet",
                "departureDate": EARLY_TIME,
                "prefillToken": prefill,
            })),
        ),
        (
            "PUT",
            format!("/JourneyTemplates/{template}"),
            Some(json!({
                "legs": [{
                    "originCrs": "ZQA",
                    "destinationCrs": "ZQB",
                    "departWindow": { "after": "08:00:00" },
                }],
                "active": true,
                "startsOn": EARLY,
                "defaultMatchMode": "manual",
            })),
        ),
        ("POST", "/Journeys".into(), Some(json!({ "leg": window }))),
        ("POST", "/Journeys".into(), Some(json!({ "leg": train }))),
        ("POST", "/Journeys".into(), Some(json!({ "leg": pin }))),
        (
            "POST",
            format!("/Journeys/{journey}/legs"),
            Some(train.clone()),
        ),
        (
            "POST",
            "/Journeys/itinerary".into(),
            Some(json!({ "legs": [{ "trainUid": "Z99999", "serviceDate": EARLY }] })),
        ),
        (
            "POST",
            format!("/JourneyTemplates/{template}/materialize"),
            Some(json!({ "serviceDate": EARLY })),
        ),
        (
            "DELETE",
            format!("/JourneyTemplates/{template}/skip/{EARLY}"),
            None,
        ),
        (
            "DELETE",
            format!("/JourneyTemplates/{template}/extra-dates/{EARLY}"),
            None,
        ),
    ];

    let mut wrong = Vec::new();
    for (method, uri, body) in requests {
        let request = Request::builder()
            .method(method)
            .uri(&uri)
            .header(header::COOKIE, format!("distant_signal_session={COOKIE}"))
            .header(header::ORIGIN, "https://example.invalid")
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let answer = String::from_utf8_lossy(&bytes);
        if status != StatusCode::BAD_REQUEST || !answer.contains(DATE_TOO_EARLY) {
            wrong.push(format!("{method} {uri}: {status} {answer}"));
        }
    }
    wrong
}

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::early_date_db_tests -- --ignored --test-threads=1`"]
async fn a_date_before_postgres_can_hold_is_a_400() {
    let pool = connect().await;
    cleanup(&pool).await;
    // In its own task, so that a panic there does not skip the cleanup.
    let wrong = tokio::spawn(wrong_answers(pool.clone())).await;
    transit::cleanup(&pool, NETWORK).await;
    cleanup(&pool).await;
    let wrong = wrong.expect("every request is answered");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Only a parameter Postgres refused is the caller's date. Every other date
/// it finds out of range, such as a stored text cast to one, is our fault.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::early_date_db_tests -- --ignored --test-threads=1`"]
async fn a_bad_date_of_our_own_stays_a_server_error() {
    let pool = connect().await;
    let instant: DateTime<Utc> = EARLY_TIME.parse().unwrap();
    let date: NaiveDate = EARLY.parse().unwrap();
    let local: NaiveDateTime = instant.naive_utc();
    for refused in [
        sqlx::query("SELECT $1::date").bind(date),
        sqlx::query("SELECT $1::timestamptz").bind(instant),
        sqlx::query("SELECT $1::timestamp").bind(local),
    ] {
        let err = anyhow::Error::from(refused.execute(&pool).await.unwrap_err()).context("read");
        assert_eq!(
            response_for(&err),
            Some((StatusCode::BAD_REQUEST, DATE_TOO_EARLY.to_string())),
            "{err:?}"
        );
    }
    for ours in [
        // As `incident_state_sql` casts a stored period.
        "SELECT (v ->> 'from_date')::timestamptz \
         FROM jsonb_array_elements('[{\"from_date\": \"2026-13-45T00:00:00Z\"}]') AS v",
        "SELECT '2026-13-45'::date",
        "SELECT '9999999-01-01'::date",
        "SELECT '9999999-01-01'::timestamptz",
        // The same words as a refused parameter.
        "SELECT '2026-01-01'::date - 99999999",
        "SELECT '2026-01-01'::timestamptz - INTERVAL '9999999 years'",
    ] {
        let err = sqlx::query(ours).execute(&pool).await.unwrap_err();
        let code = err
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code);
        assert_eq!(code.as_deref(), Some("22008"), "{ours}");
        assert_eq!(response_for(&err.into()), None, "{ours}");
    }
}
