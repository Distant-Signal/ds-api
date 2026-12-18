//! A leg's delay on `GET /Journeys/{id}` is measured at the LEG's own
//! destination, not the subscription's pin destination, and the leg reports
//! whether it has arrived (`data::leg_arrival`), against a live database.
//! Every leg in the first test alights at ZLB while its subscription's pin
//! is the later ZLD, as a passenger who gets off before the train's end does.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::NaiveDate;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::auth::hash_session_token;

pub(super) const USER: &str = "TEST-LEG-ARRIVAL";
pub(super) const DATE: &str = "2026-01-14";

pub(super) async fn connect() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect to postgres")
}

pub(super) async fn cleanup(pool: &PgPool) {
    for sql in [
        "DELETE FROM journeys WHERE user_id = $1",
        "DELETE FROM train_subscriptions WHERE user_id = $1",
        "DELETE FROM sessions WHERE user_id = $1",
        "DELETE FROM users WHERE id = $1",
    ] {
        sqlx::query(sql).bind(USER).execute(pool).await.expect(sql);
    }
    sqlx::query("DELETE FROM trains WHERE train_uid LIKE 'LEGARR%'")
        .execute(pool)
        .await
        .expect("delete trains");
}

pub(super) async fn session(pool: &PgPool) -> String {
    sqlx::query("INSERT INTO users (id, name) VALUES ($1, $1) ON CONFLICT DO NOTHING")
        .bind(USER)
        .execute(pool)
        .await
        .expect("seed user");
    let raw = format!("raw-leg-arrival-{USER}");
    sqlx::query(
        "INSERT INTO sessions (id, user_id, expires_at) VALUES ($1, $2, now() + INTERVAL '1 day') \
         ON CONFLICT (id) DO UPDATE SET user_id = EXCLUDED.user_id, expires_at = EXCLUDED.expires_at",
    )
    .bind(hash_session_token(&raw))
    .bind(USER)
    .execute(pool)
    .await
    .expect("seed session");
    raw
}

pub(super) fn router(pool: PgPool) -> axum::Router {
    crate::app::Router::new()
        .merge(super::journeys::router())
        .with_state(crate::test_support::inert_app(pool))
}

pub(super) async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, format!("distant_signal_session={cookie}"));
    }
    if method == "POST" {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let body = if method == "POST" {
        Body::from("{}")
    } else {
        Body::empty()
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())),
    )
}

/// What a leg's train has done by the time of the read.
pub(super) struct Scenario {
    pub(super) uid: &'static str,
    /// The train's status, and TRUST's running delay.
    pub(super) status: &'static str,
    pub(super) running_delay: i32,
    /// The leg's own destination (`None`: only the pin names one) and the
    /// subscription's pin destination.
    pub(super) leg_destination: Option<&'static str>,
    pub(super) pin_destination: &'static str,
    /// An ARRIVAL at the leg's effective destination: minutes after its
    /// public time (negative is early).
    pub(super) arrival_variation: Option<i32>,
    /// `(final_arrival_delay_minutes, final_train_cancelled)` once the leg's
    /// outcome is recorded.
    pub(super) recorded: Option<(Option<i32>, bool)>,
}

/// Seeds one leg of `journey` for `scenario`; the public time at the
/// destination is 10:00 London (UTC in January).
pub(super) async fn seed_leg(pool: &PgPool, journey: i64, order: i32, scenario: &Scenario) -> i64 {
    let date: NaiveDate = DATE.parse().unwrap();
    let trains_id: i64 = sqlx::query_scalar(
        "INSERT INTO trains (train_uid, service_date, train_id, origin_crs, destination_crs) \
         VALUES ($1, $2, $3, 'ZLA', 'ZLD') RETURNING id",
    )
    .bind(scenario.uid)
    .bind(date)
    .bind(format!("9{order}00"))
    .fetch_one(pool)
    .await
    .expect("seed train");
    sqlx::query(
        "INSERT INTO train_current_state (trains_id, status, delay_minutes, updated_at) \
         VALUES ($1, $2, $3, now())",
    )
    .bind(trains_id)
    .bind(scenario.status)
    .bind(scenario.running_delay)
    .execute(pool)
    .await
    .expect("seed live state");
    let subscription: i64 = sqlx::query_scalar(
        "INSERT INTO train_subscriptions (user_id, service_date, resolution_status, trains_id, \
             pin_origin_crs, pin_destination_crs) \
         VALUES ($1, $2, 'resolved', $3, 'ZLA', $4) RETURNING id",
    )
    .bind(USER)
    .bind(date)
    .bind(trains_id)
    .bind(scenario.pin_destination)
    .fetch_one(pool)
    .await
    .expect("seed subscription");
    let leg: i64 = sqlx::query_scalar(
        "INSERT INTO journey_legs (journey_id, leg_order, service_date, origin_crs, \
             destination_crs, match_mode, train_subscription_id) \
         VALUES ($1, $2, $3, 'ZLA', $4, 'auto', $5) RETURNING id",
    )
    .bind(journey)
    .bind(order)
    .bind(date)
    .bind(scenario.leg_destination)
    .bind(subscription)
    .fetch_one(pool)
    .await
    .expect("seed leg");
    if let Some(variation) = scenario.arrival_variation {
        let stop = scenario.leg_destination.unwrap_or(scenario.pin_destination);
        let minute = 10 * 60 + variation;
        event(
            pool,
            trains_id,
            (&format!("legarr-{order}"), "ARRIVAL", stop),
            ("10:00", &format!("{:02}:{:02}", minute / 60, minute % 60)),
        )
        .await;
    }
    if let Some((delay, cancelled)) = scenario.recorded {
        sqlx::query(
            "UPDATE journey_legs SET final_arrival_delay_minutes = $2, \
                 final_train_cancelled = $3, final_recorded_at = now() WHERE id = $1",
        )
        .bind(leg)
        .bind(delay)
        .bind(cancelled)
        .execute(pool)
        .await
        .expect("record outcome");
    }
    leg
}

/// A TRUST movement of the train: public at `public` and reported at
/// `actual` (London time, which is UTC in January).
pub(super) async fn event(
    pool: &PgPool,
    trains_id: i64,
    (key, kind, crs): (&str, &str, &str),
    (public, actual): (&str, &str),
) {
    sqlx::query(
        "INSERT INTO train_movement_events \
            (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
             actual_timestamp, gbtt_timestamp, variation_status, raw_body) \
         VALUES ($1, $2, '0003', $3, $4, $5::timestamptz, $6::timestamptz, $5::timestamptz, \
                 'ON TIME', '{}'::jsonb)",
    )
    .bind(trains_id)
    .bind(key)
    .bind(kind)
    .bind(crs)
    .bind(format!("{DATE}T{public}:00Z"))
    .bind(format!("{DATE}T{actual}:00Z"))
    .execute(pool)
    .await
    .expect("seed event");
}

pub(super) const SCENARIOS: [Scenario; 6] = [
    // Past the passenger's stop, still running to the pin: arrived, 3 early.
    Scenario {
        uid: "LEGARR01",
        status: "en_route",
        running_delay: 50,
        leg_destination: Some("ZLB"),
        pin_destination: "ZLD",
        arrival_variation: Some(-3),
        recorded: None,
    },
    // Not there yet: the forecast at ZLB.
    Scenario {
        uid: "LEGARR02",
        status: "en_route",
        running_delay: 12,
        leg_destination: Some("ZLB"),
        pin_destination: "ZLD",
        arrival_variation: None,
        recorded: None,
    },
    // Recorded outcome; the live state has no arrival event any more.
    Scenario {
        uid: "LEGARR03",
        status: "en_route",
        running_delay: 50,
        leg_destination: Some("ZLB"),
        pin_destination: "ZLD",
        arrival_variation: None,
        recorded: Some((Some(-3), false)),
    },
    // Cancelled after the passenger got off.
    Scenario {
        uid: "LEGARR04",
        status: "cancelled",
        running_delay: 0,
        leg_destination: Some("ZLB"),
        pin_destination: "ZLD",
        arrival_variation: Some(2),
        recorded: None,
    },
    // No destination of its own: the pin is the stop, as before.
    Scenario {
        uid: "LEGARR05",
        status: "en_route",
        running_delay: 50,
        leg_destination: None,
        pin_destination: "ZLB",
        arrival_variation: Some(4),
        recorded: None,
    },
    // A cancellation recorded with no delay: the passenger never arrived.
    Scenario {
        uid: "LEGARR06",
        status: "cancelled",
        running_delay: 0,
        leg_destination: Some("ZLB"),
        pin_destination: "ZLD",
        arrival_variation: None,
        recorded: Some((None, true)),
    },
];

pub(super) fn delay_fields(leg: &Value) -> Value {
    let state = &leg["trackedTrainState"];
    json!({
        "delayMinutes": state["delayMinutes"],
        "delayProvisional": state["delayProvisional"],
        "arrivedAtDestination": leg["arrivedAtDestination"],
        "arrivedAt": leg["arrivedAt"],
        "status": state["status"],
    })
}

pub(super) async fn new_journey(pool: &PgPool) -> i64 {
    sqlx::query_scalar("INSERT INTO journeys (user_id) VALUES ($1) RETURNING id")
        .bind(USER)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_leg_is_judged_at_its_own_destination() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    for (index, scenario) in SCENARIOS.iter().enumerate() {
        seed_leg(&pool, journey, i32::try_from(index).unwrap() + 1, scenario).await;
    }
    let router = router(pool.clone());
    let (status, detail) = send(
        &router,
        "GET",
        &format!("/Journeys/{journey}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let legs = detail["legs"].as_array().unwrap();
    assert_eq!(legs.len(), SCENARIOS.len());

    // En route beyond the leg's destination: the arrival's variation, not
    // provisional and not the forecast to the pin.
    let arrived = delay_fields(&legs[0]);
    assert_eq!(arrived["delayMinutes"], -3, "{arrived}");
    assert_eq!(arrived["delayProvisional"], false);
    assert_eq!(arrived["arrivedAtDestination"], true);
    assert_eq!(arrived["status"], "en_route");
    assert_eq!(legs[0]["arrivedAt"], format!("{DATE}T09:57:00Z"));

    // Before the arrival: the forecast at the leg's destination.
    let before = delay_fields(&legs[1]);
    assert_eq!(before["delayMinutes"], 12, "{before}");
    assert_eq!(before["delayProvisional"], true);
    assert_eq!(before["arrivedAtDestination"], false);
    assert_eq!(before["arrivedAt"], Value::Null);

    // A recorded outcome is served, final, whatever the live state says.
    let recorded = delay_fields(&legs[2]);
    assert_eq!(recorded["delayMinutes"], -3, "{recorded}");
    assert_eq!(recorded["delayProvisional"], false);
    assert_eq!(recorded["arrivedAtDestination"], true);

    // Cancelled after the passenger got off: the leg arrived (the train's
    // own status stays `cancelled`, it is the whole train's).
    let after_cancel = delay_fields(&legs[3]);
    assert_eq!(after_cancel["delayMinutes"], 2, "{after_cancel}");
    assert_eq!(after_cancel["delayProvisional"], false);
    assert_eq!(after_cancel["arrivedAtDestination"], true);
    assert_eq!(after_cancel["status"], "cancelled");

    // No destination of its own: the pin's stop, measured there as before.
    let pinned = delay_fields(&legs[4]);
    assert_eq!(pinned["delayMinutes"], 4, "{pinned}");
    assert_eq!(pinned["delayProvisional"], false);
    assert_eq!(pinned["arrivedAtDestination"], true);

    // A recorded cancellation with no delay is not an arrival.
    let never = delay_fields(&legs[5]);
    assert_eq!(never["arrivedAtDestination"], false, "{never}");
    assert_eq!(never["status"], "cancelled");

    // The share link serves each leg the same delay and arrival.
    let (status, link) = send(
        &router,
        "POST",
        &format!("/Journeys/{journey}/share-link"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{link}");
    let token = link["token"].as_str().expect("token");
    let (status, shared) = send(&router, "GET", &format!("/Journeys/shared/{token}"), None).await;
    assert_eq!(status, StatusCode::OK, "{shared}");
    let shared_legs = shared["legs"].as_array().unwrap();
    for (owner, shared) in legs.iter().zip(shared_legs) {
        assert_eq!(delay_fields(owner), delay_fields(shared));
    }

    cleanup(&pool).await;
}

/// A train that runs ZLA, ZLB, ZLA (the loop's ends share a code), with its
/// live state (running 5 late), and two legs bound to one subscription: the
/// loop leg ZLA to ZLA, and ZLA to ZLB.
pub(super) async fn seed_loop_train(pool: &PgPool, journey: i64) -> i64 {
    let date: NaiveDate = DATE.parse().unwrap();
    let trains_id: i64 = sqlx::query_scalar(
        "INSERT INTO trains (train_uid, service_date, train_id, origin_crs, destination_crs) \
         VALUES ('LEGARR20', $1, '9200', 'ZLA', 'ZLA') RETURNING id",
    )
    .bind(date)
    .fetch_one(pool)
    .await
    .expect("seed train");
    sqlx::query(
        "INSERT INTO train_current_state (trains_id, status, delay_minutes, updated_at) \
         VALUES ($1, 'en_route', 5, now())",
    )
    .bind(trains_id)
    .execute(pool)
    .await
    .expect("seed live state");
    let subscription: i64 = sqlx::query_scalar(
        "INSERT INTO train_subscriptions (user_id, service_date, resolution_status, trains_id, \
             pin_origin_crs, pin_destination_crs) \
         VALUES ($1, $2, 'resolved', $3, 'ZLA', 'ZLA') RETURNING id",
    )
    .bind(USER)
    .bind(date)
    .bind(trains_id)
    .fetch_one(pool)
    .await
    .expect("seed subscription");
    for (order, destination) in [(1, "ZLA"), (2, "ZLB")] {
        sqlx::query(
            "INSERT INTO journey_legs (journey_id, leg_order, service_date, origin_crs, \
                 destination_crs, match_mode, train_subscription_id) \
             VALUES ($1, $2, $3, 'ZLA', $4, 'auto', $5)",
        )
        .bind(journey)
        .bind(order)
        .bind(date)
        .bind(destination)
        .bind(subscription)
        .execute(pool)
        .await
        .expect("seed leg");
    }
    trains_id
}

/// A loop leg (its destination code is its origin's) has not arrived at its
/// origin departure, and two legs on one train are each judged on their own
/// ends.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_loop_leg_arrives_only_at_the_final_arrival_and_legs_on_one_train_are_separate() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let trains_id = seed_loop_train(&pool, journey).await;
    let router = router(pool.clone());
    let uri = format!("/Journeys/{journey}");
    let read = || async {
        let (status, detail) = send(&router, "GET", &uri, Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        detail
    };

    // Departed ZLA on time (a report at the loop leg's destination code):
    // not arrived, a forecast from the running delay (5). The other leg is
    // not at ZLB yet either.
    event(
        &pool,
        trains_id,
        ("loop-dep", "DEPARTURE", "ZLA"),
        ("09:00", "09:00"),
    )
    .await;
    let detail = read().await;
    let looped = delay_fields(&detail["legs"][0]);
    assert_eq!(looped["arrivedAtDestination"], false, "{looped}");
    assert_eq!(looped["delayProvisional"], true);
    assert_eq!(looped["delayMinutes"], 5);
    assert_eq!(detail["legs"][1]["arrivedAtDestination"], false);

    // Reaches ZLB: the second leg has arrived, the loop leg has not.
    event(
        &pool,
        trains_id,
        ("mid-arr", "ARRIVAL", "ZLB"),
        ("09:30", "09:31"),
    )
    .await;
    let detail = read().await;
    assert_eq!(detail["legs"][0]["arrivedAtDestination"], false);
    let second = delay_fields(&detail["legs"][1]);
    assert_eq!(second["arrivedAtDestination"], true, "{second}");
    assert_eq!(second["delayProvisional"], false);

    // The final arrival back at ZLA, 2 late on its 10:00: the loop leg has
    // now arrived, measured there.
    event(
        &pool,
        trains_id,
        ("loop-arr", "ARRIVAL", "ZLA"),
        ("10:00", "10:02"),
    )
    .await;
    let detail = read().await;
    let looped = delay_fields(&detail["legs"][0]);
    assert_eq!(looped["arrivedAtDestination"], true, "{looped}");
    assert_eq!(looped["delayMinutes"], 2);
    assert_eq!(looped["delayProvisional"], false);
    assert_eq!(detail["legs"][0]["arrivedAt"], format!("{DATE}T10:02:00Z"));

    cleanup(&pool).await;
}

pub(super) fn today() -> NaiveDate {
    crate::routes::london_today()
}

/// A train with its live state (`status`, running delay) and a subscription
/// of `service_date` bound to a leg of `journey` (`leg_origin` to
/// `leg_destination`, in the journey's `order`); `trains_id` stays `None`
/// for a pruned train.
pub(super) struct Leg<'a> {
    pub(super) uid: &'a str,
    pub(super) train_ends: (&'a str, &'a str),
    pub(super) status: &'a str,
    pub(super) running_delay: i32,
    pub(super) ends: (&'a str, &'a str),
    pub(super) date: NaiveDate,
}

pub(super) async fn seed_train_leg(
    pool: &PgPool,
    journey: i64,
    order: i32,
    leg: &Leg<'_>,
) -> (i64, i64) {
    let trains_id: i64 = sqlx::query_scalar(
        "INSERT INTO trains (train_uid, service_date, train_id, origin_crs, destination_crs) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(leg.uid)
    .bind(leg.date)
    .bind(format!("9{order}50"))
    .bind(leg.train_ends.0)
    .bind(leg.train_ends.1)
    .fetch_one(pool)
    .await
    .expect("seed train");
    sqlx::query(
        "INSERT INTO train_current_state (trains_id, status, delay_minutes, updated_at) \
         VALUES ($1, $2, $3, now())",
    )
    .bind(trains_id)
    .bind(leg.status)
    .bind(leg.running_delay)
    .execute(pool)
    .await
    .expect("seed live state");
    let leg_id = seed_leg_row(pool, journey, order, leg, Some(trains_id)).await;
    (trains_id, leg_id)
}

pub(super) async fn seed_leg_row(
    pool: &PgPool,
    journey: i64,
    order: i32,
    leg: &Leg<'_>,
    trains_id: Option<i64>,
) -> i64 {
    let subscription: i64 = sqlx::query_scalar(
        "INSERT INTO train_subscriptions (user_id, service_date, resolution_status, trains_id, \
             pin_origin_crs, pin_destination_crs) \
         VALUES ($1, $2, 'resolved', $3, $4, $5) RETURNING id",
    )
    .bind(USER)
    .bind(leg.date)
    .bind(trains_id)
    .bind(leg.train_ends.0)
    .bind(leg.train_ends.1)
    .fetch_one(pool)
    .await
    .expect("seed subscription");
    sqlx::query_scalar(
        "INSERT INTO journey_legs (journey_id, leg_order, service_date, origin_crs, \
             destination_crs, match_mode, train_subscription_id) \
         VALUES ($1, $2, $3, $4, $5, 'auto', $6) RETURNING id",
    )
    .bind(journey)
    .bind(order)
    .bind(leg.date)
    .bind(leg.ends.0)
    .bind(leg.ends.1)
    .bind(subscription)
    .fetch_one(pool)
    .await
    .expect("seed leg")
}

/// A TRUST movement `public_ago` minutes before now by the public timetable,
/// reported `actual_ago` minutes before now.
pub(super) async fn event_ago(
    pool: &PgPool,
    trains_id: i64,
    (key, kind, crs): (&str, &str, &str),
    (public_ago, actual_ago): (i32, i32),
) {
    sqlx::query(
        "INSERT INTO train_movement_events \
            (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
             actual_timestamp, gbtt_timestamp, variation_status, raw_body) \
         VALUES ($1, $2, '0003', $3, $4, now() - make_interval(mins => $5), \
                 now() - make_interval(mins => $6), now() - make_interval(mins => $5), \
                 'ON TIME', '{}'::jsonb)",
    )
    .bind(trains_id)
    .bind(key)
    .bind(kind)
    .bind(crs)
    .bind(public_ago)
    .bind(actual_ago)
    .execute(pool)
    .await
    .expect("seed event");
}

pub(super) async fn set_status(pool: &PgPool, trains_id: i64, status: &str) {
    sqlx::query("UPDATE train_current_state SET status = $2 WHERE trains_id = $1")
        .bind(trains_id)
        .bind(status)
        .execute(pool)
        .await
        .expect("set status");
}

pub(super) async fn record_outcome(
    pool: &PgPool,
    leg_id: i64,
    delay: Option<i32>,
    cancelled: bool,
) {
    sqlx::query(
        "UPDATE journey_legs SET final_arrival_delay_minutes = $2, \
             final_train_cancelled = $3, final_recorded_at = now() WHERE id = $1",
    )
    .bind(leg_id)
    .bind(delay)
    .bind(cancelled)
    .execute(pool)
    .await
    .expect("record outcome");
}

pub(super) async fn read_detail(router: &axum::Router, cookie: &str, journey: i64) -> Value {
    let (status, detail) = send(router, "GET", &format!("/Journeys/{journey}"), Some(cookie)).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    detail
}

/// A circle train ZLA, ZLB, ZLA, and a leg ZLB to ZLA that ends at the
/// train's own origin: the origin departure (7 late) is a report at the
/// leg's destination, and neither it nor a sweep that recorded the leg on it
/// is an arrival, on the day. Only the real arrival is.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_leg_to_the_trains_origin_is_not_arrived_at_its_departure() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let (trains_id, leg_id) = seed_train_leg(
        &pool,
        journey,
        1,
        &Leg {
            uid: "LEGARR30",
            train_ends: ("ZLA", "ZLA"),
            status: "en_route",
            running_delay: 7,
            ends: ("ZLB", "ZLA"),
            date: today(),
        },
    )
    .await;
    let router = router(pool.clone());
    event_ago(
        &pool,
        trains_id,
        ("circle-dep", "DEPARTURE", "ZLA"),
        (67, 60),
    )
    .await;

    let probe = delay_fields(&read_detail(&router, &cookie, journey).await["legs"][0]);
    assert_eq!(probe["arrivedAtDestination"], false, "{probe}");
    assert_eq!(probe["delayMinutes"], 7);
    assert_eq!(probe["delayProvisional"], true);

    // The sweep records it on that departure: not trusted on the day.
    record_outcome(&pool, leg_id, Some(7), false).await;
    let recorded = delay_fields(&read_detail(&router, &cookie, journey).await["legs"][0]);
    assert_eq!(recorded["arrivedAtDestination"], false, "{recorded}");
    assert_eq!(recorded["delayProvisional"], true);

    // Cancelled mid-loop: not arrived, and the break logic still sees a
    // cancelled leg.
    set_status(&pool, trains_id, "cancelled").await;
    let cancelled = delay_fields(&read_detail(&router, &cookie, journey).await["legs"][0]);
    assert_eq!(cancelled["arrivedAtDestination"], false, "{cancelled}");
    assert_eq!(cancelled["status"], "cancelled");
    let analysis = super::journey_replan::analyse(
        &crate::test_support::inert_app(pool.clone()),
        journey,
        chrono::Utc::now(),
    )
    .await
    .expect("analyse");
    assert!(analysis.facts[0].whole_cancelled);

    // The real arrival at ZLA, 2 late on its public time.
    set_status(&pool, trains_id, "en_route").await;
    event_ago(&pool, trains_id, ("circle-arr", "ARRIVAL", "ZLA"), (12, 10)).await;
    let arrived = read_detail(&router, &cookie, journey).await;
    let arrived_fields = delay_fields(&arrived["legs"][0]);
    assert_eq!(
        arrived_fields["arrivedAtDestination"], true,
        "{arrived_fields}"
    );
    // The measured 2 late beats the 7 the sweep recorded on the departure.
    assert_eq!(arrived_fields["delayMinutes"], 2);
    assert_eq!(arrived_fields["delayProvisional"], false);
    assert!(arrived["legs"][0]["arrivedAt"].is_string());

    cleanup(&pool).await;
}

/// A train cancelled after the passenger got off: the page and the break
/// sweep's reading (`journey_replan::analyse`) agree that the leg is not a
/// cancelled one.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn the_page_and_the_break_analysis_agree_on_a_train_cancelled_after_alighting() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let (trains_id, _) = seed_train_leg(
        &pool,
        journey,
        1,
        &Leg {
            uid: "LEGARR31",
            train_ends: ("ZLA", "ZLD"),
            status: "cancelled",
            running_delay: 0,
            ends: ("ZLA", "ZLB"),
            date: today(),
        },
    )
    .await;
    event_ago(&pool, trains_id, ("dep", "DEPARTURE", "ZLA"), (50, 50)).await;
    event_ago(&pool, trains_id, ("arr", "ARRIVAL", "ZLB"), (30, 31)).await;
    let router = router(pool.clone());
    let detail = read_detail(&router, &cookie, journey).await;
    assert_eq!(detail["legs"][0]["arrivedAtDestination"], true);
    assert_eq!(
        detail["legs"][0]["trackedTrainState"]["status"],
        "cancelled"
    );
    let analysis = super::journey_replan::analyse(
        &crate::test_support::inert_app(pool.clone()),
        journey,
        chrono::Utc::now(),
    )
    .await
    .expect("analyse");
    assert!(!analysis.facts[0].whole_cancelled);
    cleanup(&pool).await;
}

/// A leg whose train row has been pruned, with a recorded outcome, is still
/// arrived, and one with no outcome is not.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_pruned_leg_with_a_recorded_outcome_is_arrived() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let old = Leg {
        uid: "",
        train_ends: ("ZLA", "ZLD"),
        status: "",
        running_delay: 0,
        ends: ("ZLA", "ZLB"),
        date: "2026-01-14".parse().unwrap(),
    };
    let recorded = seed_leg_row(&pool, journey, 1, &old, None).await;
    seed_leg_row(&pool, journey, 2, &old, None).await;
    record_outcome(&pool, recorded, Some(-3), false).await;
    let router = router(pool.clone());
    let detail = read_detail(&router, &cookie, journey).await;
    let done = delay_fields(&detail["legs"][0]);
    assert_eq!(done["arrivedAtDestination"], true, "{done}");
    assert_eq!(done["delayMinutes"], -3);
    assert_eq!(done["delayProvisional"], false);
    assert_eq!(detail["legs"][0]["arrivedAt"], Value::Null);
    assert_eq!(detail["legs"][1]["arrivedAtDestination"], false);
    cleanup(&pool).await;
}

/// A station that reports only a departure: that counts as arrival for a
/// leg that is neither a loop nor ends at the train's origin, but not when
/// it is before the leg's boarding (the subscription's scheduled departure
/// stands in for an unreported origin departure).
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_departure_after_boarding_counts_and_a_report_before_boarding_does_not() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let leg = |uid| Leg {
        uid,
        train_ends: ("ZLA", "ZLD"),
        status: "en_route",
        running_delay: 1,
        ends: ("ZLB", "ZLC"),
        date: today(),
    };
    // Leg 1: boards at ZLB (departure reported), then a departure at ZLC.
    let (first, _) = seed_train_leg(&pool, journey, 1, &leg("LEGARR32")).await;
    event_ago(&pool, first, ("a-dep-b", "DEPARTURE", "ZLB"), (40, 40)).await;
    event_ago(&pool, first, ("a-dep-c", "DEPARTURE", "ZLC"), (20, 20)).await;
    // Leg 2: ZLC was reported 3 hours ago, the subscription's scheduled
    // departure was 1 hour ago and the origin departure was never reported.
    let mut leg_two_ends = leg("LEGARR33");
    leg_two_ends.ends = ("ZLA", "ZLC");
    let (second, leg_two) = seed_train_leg(&pool, journey, 2, &leg_two_ends).await;
    event_ago(&pool, second, ("b-arr-c", "ARRIVAL", "ZLC"), (180, 180)).await;
    sqlx::query(
        "UPDATE train_subscriptions SET pin_scheduled_departure = now() - INTERVAL '1 hour' \
         WHERE id = (SELECT train_subscription_id FROM journey_legs WHERE id = $1)",
    )
    .bind(leg_two)
    .execute(&pool)
    .await
    .unwrap();
    let router = router(pool.clone());
    let detail = read_detail(&router, &cookie, journey).await;
    assert_eq!(detail["legs"][0]["arrivedAtDestination"], true, "{detail}");
    assert_eq!(detail["legs"][0]["arrivedAt"], Value::Null);
    assert_eq!(detail["legs"][1]["arrivedAtDestination"], false, "{detail}");
    cleanup(&pool).await;
}

/// A circle train's leg ZLB to ZLA dated yesterday, whose only report at ZLA
/// is the origin departure (7 late), recorded by the sweep: neither a
/// recorded cancellation nor a premature record on a train still running
/// after midnight is an arrival, since "before today" is not "over".
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_premature_record_on_a_circle_leg_dated_yesterday_is_not_an_arrival() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let yesterday = today() - chrono::Days::new(1);
    let circle = |order, uid, status, record: (i32, bool)| {
        let leg = Leg {
            uid,
            train_ends: ("ZLA", "ZLA"),
            status,
            running_delay: 7,
            ends: ("ZLB", "ZLA"),
            date: yesterday,
        };
        let pool = pool.clone();
        async move {
            let (trains_id, leg_id) = seed_train_leg(&pool, journey, order, &leg).await;
            event_ago(&pool, trains_id, (uid, "DEPARTURE", "ZLA"), (67, 60)).await;
            record_outcome(&pool, leg_id, Some(record.0), record.1).await;
        }
    };
    // Cancelled, recorded cancelled with the origin departure's delay.
    circle(1, "LEGARR40", "cancelled", (7, true)).await;
    // Still running after midnight, recorded on the departure.
    circle(2, "LEGARR41", "en_route", (7, false)).await;
    let router = router(pool.clone());
    let detail = read_detail(&router, &cookie, journey).await;
    for index in 0..2 {
        let leg = delay_fields(&detail["legs"][index]);
        assert_eq!(leg["arrivedAtDestination"], false, "{index}: {leg}");
    }
    let analysis = super::journey_replan::analyse(
        &crate::test_support::inert_app(pool.clone()),
        journey,
        chrono::Utc::now(),
    )
    .await
    .expect("analyse");
    assert!(analysis.facts[0].whole_cancelled);
    cleanup(&pool).await;
}

// ---------------------------------------------------------------------------
// Delay Repay on a leg (`delayRepay`) uses the same evidence of arrival
// ---------------------------------------------------------------------------

/// What `delayRepay` serves for a leg, with the page's own delay beside it:
/// the two must agree on the delay and whether it is a forecast.
fn repay(leg: &Value) -> Value {
    let repay = &leg["delayRepay"];
    let state = &leg["trackedTrainState"];
    assert_eq!(
        repay["delayMinutes"], state["delayMinutes"],
        "page and Delay Repay disagree: {leg}"
    );
    assert_eq!(
        repay["provisional"], state["delayProvisional"],
        "page and Delay Repay disagree: {leg}"
    );
    json!({
        "delayMinutes": repay["delayMinutes"],
        "provisional": repay["provisional"],
        "outcome": repay["outcome"],
    })
}

async fn cancel_reason(pool: &PgPool, trains_id: i64, canx_type: &str) {
    sqlx::query(
        "INSERT INTO train_reasons (trains_id, msg_type, reason_code, canx_type) \
         VALUES ($1, '0002', 'TG', $2)",
    )
    .bind(trains_id)
    .bind(canx_type)
    .execute(pool)
    .await
    .expect("seed cancellation");
}

/// A circle train ZLA, ZLB, ZLA and a leg ZLB to ZLA: the train's own
/// departure from ZLA (7 late) is a report at the leg's destination, which
/// used to be served as `departedOnly`, "the delay is final", while the
/// passenger was still on the way. Only the real arrival is final.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_circle_leg_is_not_final_at_the_trains_own_departure() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let (trains_id, leg_id) = seed_train_leg(
        &pool,
        journey,
        1,
        &Leg {
            uid: "LEGARR50",
            train_ends: ("ZLA", "ZLA"),
            status: "en_route",
            running_delay: 7,
            ends: ("ZLB", "ZLA"),
            date: today(),
        },
    )
    .await;
    let router = router(pool.clone());
    event_ago(&pool, trains_id, ("c-dep", "DEPARTURE", "ZLA"), (67, 60)).await;

    let before = repay(&read_detail(&router, &cookie, journey).await["legs"][0]);
    assert_eq!(before["outcome"], Value::Null, "{before}");
    assert_eq!(before["delayMinutes"], 7);
    assert_eq!(before["provisional"], true);

    // The sweep's old premature record on that departure is not trusted.
    record_outcome(&pool, leg_id, Some(7), false).await;
    let recorded = repay(&read_detail(&router, &cookie, journey).await["legs"][0]);
    assert_eq!(recorded["outcome"], Value::Null, "{recorded}");
    assert_eq!(recorded["provisional"], true);

    // Cancelled mid-loop: not reached, no delay served.
    set_status(&pool, trains_id, "cancelled").await;
    cancel_reason(&pool, trains_id, "ON CALL").await;
    let cancelled = read_detail(&router, &cookie, journey).await;
    assert_eq!(cancelled["legs"][0]["delayRepay"]["outcome"], "notReached");
    assert_eq!(cancelled["legs"][0]["delayRepay"]["estimate"], Value::Null);
    sqlx::query("DELETE FROM train_reasons WHERE trains_id = $1")
        .bind(trains_id)
        .execute(&pool)
        .await
        .unwrap();
    set_status(&pool, trains_id, "en_route").await;

    // The real arrival, 2 late: that delay, final.
    event_ago(&pool, trains_id, ("c-arr", "ARRIVAL", "ZLA"), (12, 10)).await;
    let detail = read_detail(&router, &cookie, journey).await;
    let arrived = repay(&detail["legs"][0]);
    assert_eq!(arrived["outcome"], "arrived", "{arrived}");
    assert_eq!(arrived["delayMinutes"], 2);
    assert_eq!(arrived["provisional"], false);

    // A share link serves no Delay Repay (the owner's only).
    let (_, link) = send(
        &router,
        "POST",
        &format!("/Journeys/{journey}/share-link"),
        Some(&cookie),
    )
    .await;
    let token = link["token"].as_str().expect("token");
    let (_, shared) = send(&router, "GET", &format!("/Journeys/shared/{token}"), None).await;
    assert_eq!(shared["legs"][0]["delayRepay"], Value::Null);
    assert_eq!(
        shared["legs"][0]["trackedTrainState"]["delayMinutes"],
        detail["legs"][0]["trackedTrainState"]["delayMinutes"]
    );
    cleanup(&pool).await;
}

/// A loop leg ZLA to ZLA on a train ZLA, ZLB, ZLA, and a second leg ZLA to
/// ZLB on the same subscription: each is judged on its own evidence.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn two_legs_on_one_subscription_each_have_their_own_delay_repay() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let trains_id = seed_loop_train(&pool, journey).await;
    let router = router(pool.clone());
    event(
        &pool,
        trains_id,
        ("loop-dep", "DEPARTURE", "ZLA"),
        ("09:00", "09:00"),
    )
    .await;
    let detail = read_detail(&router, &cookie, journey).await;
    assert_eq!(repay(&detail["legs"][0])["outcome"], Value::Null);
    assert_eq!(repay(&detail["legs"][1])["outcome"], Value::Null);
    assert_eq!(repay(&detail["legs"][0])["provisional"], true);

    event(
        &pool,
        trains_id,
        ("mid-arr", "ARRIVAL", "ZLB"),
        ("09:30", "09:31"),
    )
    .await;
    let detail = read_detail(&router, &cookie, journey).await;
    assert_eq!(repay(&detail["legs"][0])["outcome"], Value::Null);
    let second = repay(&detail["legs"][1]);
    assert_eq!(second["outcome"], "arrived", "{second}");
    assert_eq!(second["delayMinutes"], 1);
    assert_eq!(second["provisional"], false);

    event(
        &pool,
        trains_id,
        ("loop-arr", "ARRIVAL", "ZLA"),
        ("10:00", "10:02"),
    )
    .await;
    let detail = read_detail(&router, &cookie, journey).await;
    let looped = repay(&detail["legs"][0]);
    assert_eq!(looped["outcome"], "arrived", "{looped}");
    assert_eq!(looped["delayMinutes"], 2);
    assert_eq!(repay(&detail["legs"][1])["delayMinutes"], 1);
    cleanup(&pool).await;
}

/// A station the train calls at twice, ZLB (leg ZLC to ZLB is the second
/// visit): the first visit's arrival is before the passenger boarded at ZLC
/// and is no evidence. (Limit: a leg boarding at a station the train also
/// visits earlier uses the first departure from it.)
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_stop_called_twice_needs_the_arrival_after_boarding() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let (trains_id, _) = seed_train_leg(
        &pool,
        journey,
        1,
        &Leg {
            uid: "LEGARR51",
            train_ends: ("ZLA", "ZLD"),
            status: "en_route",
            running_delay: 6,
            ends: ("ZLC", "ZLB"),
            date: today(),
        },
    )
    .await;
    let router = router(pool.clone());
    // First visit to ZLB, then boarding at ZLC.
    event_ago(&pool, trains_id, ("t-arr-b1", "ARRIVAL", "ZLB"), (100, 100)).await;
    event_ago(&pool, trains_id, ("t-dep-b1", "DEPARTURE", "ZLB"), (95, 95)).await;
    event_ago(&pool, trains_id, ("t-dep-c", "DEPARTURE", "ZLC"), (60, 60)).await;
    let before = repay(&read_detail(&router, &cookie, journey).await["legs"][0]);
    assert_eq!(before["outcome"], Value::Null, "{before}");
    assert_eq!(before["provisional"], true);
    // The second visit.
    event_ago(&pool, trains_id, ("t-arr-b2", "ARRIVAL", "ZLB"), (20, 18)).await;
    let after = repay(&read_detail(&router, &cookie, journey).await["legs"][0]);
    assert_eq!(after["outcome"], "arrived", "{after}");
    assert_eq!(after["provisional"], false);
    cleanup(&pool).await;
}

/// A normal leg: nothing before the arrival is final; a station that
/// reports only a departure is `departedOnly` with its delay; an arrival
/// is `arrived`. A train cancelled after the passenger got off keeps the
/// arrival; one cancelled before the destination is not reached.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_normal_leg_and_cancellations_keep_their_delay_repay_states() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let leg = |uid, status, ends| Leg {
        uid,
        train_ends: ("ZLA", "ZLD"),
        status,
        running_delay: 4,
        ends,
        date: today(),
    };
    // 0: on the way. 1: departure-only at ZLC. 2: arrived at ZLB, then
    // cancelled. 3: cancelled before ZLB.
    let (running, _) = seed_train_leg(
        &pool,
        journey,
        1,
        &leg("LEGARR52", "en_route", ("ZLA", "ZLB")),
    )
    .await;
    event_ago(&pool, running, ("n-dep", "DEPARTURE", "ZLA"), (50, 50)).await;
    let (departed, _) = seed_train_leg(
        &pool,
        journey,
        2,
        &leg("LEGARR53", "en_route", ("ZLA", "ZLC")),
    )
    .await;
    event_ago(&pool, departed, ("d-dep-a", "DEPARTURE", "ZLA"), (50, 50)).await;
    event_ago(&pool, departed, ("d-dep-c", "DEPARTURE", "ZLC"), (20, 18)).await;
    let (after, _) = seed_train_leg(
        &pool,
        journey,
        3,
        &leg("LEGARR54", "cancelled", ("ZLA", "ZLB")),
    )
    .await;
    event_ago(&pool, after, ("x-dep", "DEPARTURE", "ZLA"), (50, 50)).await;
    event_ago(&pool, after, ("x-arr", "ARRIVAL", "ZLB"), (30, 28)).await;
    let (before, _) = seed_train_leg(
        &pool,
        journey,
        4,
        &leg("LEGARR55", "cancelled", ("ZLA", "ZLB")),
    )
    .await;
    event_ago(&pool, before, ("y-dep", "DEPARTURE", "ZLA"), (50, 50)).await;
    cancel_reason(&pool, before, "ON CALL").await;

    let router = router(pool.clone());
    let detail = read_detail(&router, &cookie, journey).await;
    let legs = detail["legs"].as_array().unwrap();
    let on_the_way = repay(&legs[0]);
    assert_eq!(on_the_way["outcome"], Value::Null, "{on_the_way}");
    assert_eq!(on_the_way["provisional"], true);
    let only_departed = repay(&legs[1]);
    assert_eq!(only_departed["outcome"], "departedOnly", "{only_departed}");
    assert_eq!(only_departed["delayMinutes"], 2);
    assert_eq!(only_departed["provisional"], false);
    let cancelled_after = repay(&legs[2]);
    assert_eq!(cancelled_after["outcome"], "arrived", "{cancelled_after}");
    assert_eq!(cancelled_after["delayMinutes"], 2);
    assert_eq!(cancelled_after["provisional"], false);
    assert_eq!(legs[3]["delayRepay"]["outcome"], "notReached");
    assert_eq!(legs[3]["delayRepay"]["delayMinutes"], Value::Null);
    cleanup(&pool).await;
}

// ---------------------------------------------------------------------------
// `GET /Journeys/reliability` judges a leg's arrival on the same evidence
// ---------------------------------------------------------------------------

async fn reliability(router: &axum::Router, cookie: &str) -> Value {
    let (status, body) = send(router, "GET", "/Journeys/reliability", Some(cookie)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The reliability train and journey entries of `journey`.
fn rollup(body: &Value, journey: i64) -> (Value, Value) {
    let pick = |key: &str| {
        body[key]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["journeyId"] == journey)
            .cloned()
            .unwrap_or(Value::Null)
    };
    (pick("trains"), pick("journeys"))
}

/// A leg of `journey` bound to the subscription of `leg_id`'s leg (one
/// subscription serving two journeys' legs), to `destination`.
async fn share_subscription(pool: &PgPool, leg_id: i64, journey: i64, destination: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO journey_legs (journey_id, leg_order, service_date, origin_crs, \
             destination_crs, match_mode, train_subscription_id) \
         SELECT $2, 1, service_date, origin_crs, $3, 'auto', train_subscription_id \
         FROM journey_legs WHERE id = $1 RETURNING id",
    )
    .bind(leg_id)
    .bind(journey)
    .bind(destination)
    .fetch_one(pool)
    .await
    .expect("share subscription")
}

/// The circle leg of `a_circle_leg_is_not_final_at_the_trains_own_departure`
/// on the rollup: a row the sweep recorded on the train's own departure
/// (7 late) is not a final estimate (the page shows none), and the real
/// arrival is, with the measured delay, as on the page.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn the_rollup_does_not_trust_a_circle_row_recorded_at_the_departure() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let (trains_id, leg_id) = seed_train_leg(
        &pool,
        journey,
        1,
        &Leg {
            uid: "LEGARR60",
            train_ends: ("ZLA", "ZLA"),
            status: "en_route",
            running_delay: 7,
            ends: ("ZLB", "ZLA"),
            date: today(),
        },
    )
    .await;
    event_ago(&pool, trains_id, ("r-dep", "DEPARTURE", "ZLA"), (67, 60)).await;
    record_outcome(&pool, leg_id, Some(7), false).await;
    let router = router(pool.clone());

    let page = &read_detail(&router, &cookie, journey).await["legs"][0];
    assert_eq!(page["arrivedAtDestination"], false);
    let (train, journey_entry) = rollup(&reliability(&router, &cookie).await, journey);
    assert_eq!(train["recorded"], false, "{train}");
    assert_eq!(
        train["delayMinutes"],
        page["trackedTrainState"]["delayMinutes"]
    );
    assert_eq!(train["delayProvisional"], true, "{train}");
    assert_eq!(journey_entry["provisional"], true, "{journey_entry}");

    // The real arrival, 2 late: final, and the measured delay, not the 7.
    event_ago(&pool, trains_id, ("r-arr", "ARRIVAL", "ZLA"), (12, 10)).await;
    let (train, journey_entry) = rollup(&reliability(&router, &cookie).await, journey);
    assert_eq!(train["recorded"], true, "{train}");
    assert_eq!(train["delayMinutes"], 2);
    assert_eq!(train["delayProvisional"], false, "{train}");
    assert_eq!(journey_entry["provisional"], false, "{journey_entry}");
    assert_eq!(journey_entry["delayMinutes"], 2);
    cleanup(&pool).await;
}

/// The live fallback (not recorded yet): a report at the destination made
/// before boarding is not a measured arrival.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn the_rollups_live_fallback_needs_the_evidence_too() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let yesterday = today() - chrono::Days::new(1);
    let (trains_id, _) = seed_train_leg(
        &pool,
        journey,
        1,
        &Leg {
            uid: "LEGARR61",
            train_ends: ("ZLA", "ZLA"),
            status: "en_route",
            running_delay: 7,
            ends: ("ZLB", "ZLA"),
            date: yesterday,
        },
    )
    .await;
    event_ago(&pool, trains_id, ("l-dep", "DEPARTURE", "ZLA"), (67, 60)).await;
    let router = router(pool.clone());
    let (train, journey_entry) = rollup(&reliability(&router, &cookie).await, journey);
    assert_eq!(train["recorded"], false, "{train}");
    assert_eq!(journey_entry["provisional"], true);
    event_ago(&pool, trains_id, ("l-arr", "ARRIVAL", "ZLA"), (12, 11)).await;
    let (_, journey_entry) = rollup(&reliability(&router, &cookie).await, journey);
    assert_eq!(journey_entry["provisional"], false);
    assert_eq!(journey_entry["delayMinutes"], 1);
    cleanup(&pool).await;
}

/// A recorded outcome is trusted as the page trusts it: a finished train, or
/// settled data (the date over a day old), without evidence; a pruned
/// cancellation that carries a delay is a cancelled train whose arrival is
/// unknown (no estimate, as the page); a pruned plain record, and a
/// cancellation with no delay, stand as they were.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn the_rollup_trusts_a_recorded_outcome_as_the_page_does() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let circle = |uid, status, date| Leg {
        uid,
        train_ends: ("ZLA", "ZLA"),
        status,
        running_delay: 7,
        ends: ("ZLB", "ZLA"),
        date,
    };
    // Held, no evidence, recorded on the departure: completed train;
    // service date three days old; yesterday (still possibly running).
    let mut held = Vec::new();
    for (uid, status, date) in [
        ("LEGARR62", "completed", today()),
        ("LEGARR63", "en_route", today() - chrono::Days::new(3)),
        ("LEGARR64", "en_route", today() - chrono::Days::new(1)),
    ] {
        let journey = new_journey(&pool).await;
        let (trains_id, leg_id) =
            seed_train_leg(&pool, journey, 1, &circle(uid, status, date)).await;
        event_ago(&pool, trains_id, (uid, "DEPARTURE", "ZLA"), (67, 60)).await;
        record_outcome(&pool, leg_id, Some(7), false).await;
        held.push(journey);
    }
    // Pruned: a plain record, a cancellation with a delay, one without.
    let old = Leg {
        uid: "",
        train_ends: ("ZLA", "ZLD"),
        status: "",
        running_delay: 0,
        ends: ("ZLA", "ZLB"),
        date: "2026-01-14".parse().unwrap(),
    };
    let mut pruned = Vec::new();
    for (delay, cancelled) in [(Some(-3), false), (Some(20), true), (None, true)] {
        let journey = new_journey(&pool).await;
        let leg_id = seed_leg_row(&pool, journey, 1, &old, None).await;
        record_outcome(&pool, leg_id, delay, cancelled).await;
        pruned.push(journey);
    }
    let router = router(pool.clone());
    let body = reliability(&router, &cookie).await;

    for journey in &held[..2] {
        let (train, entry) = rollup(&body, *journey);
        assert_eq!(train["recorded"], true, "{train}");
        assert_eq!(train["delayMinutes"], 7);
        assert_eq!(entry["provisional"], false, "{entry}");
    }
    let (train, entry) = rollup(&body, held[2]);
    assert_eq!(train["recorded"], false, "{train}");
    assert_eq!(entry["provisional"], true, "{entry}");

    let (train, entry) = rollup(&body, pruned[0]);
    assert_eq!(train["delayMinutes"], -3);
    assert_eq!(entry["provisional"], false, "{entry}");

    // As the page: not arrived, so no delay and no estimate.
    let page = read_detail(&router, &cookie, pruned[1]).await;
    assert_eq!(page["legs"][0]["arrivedAtDestination"], false);
    let (train, entry) = rollup(&body, pruned[1]);
    assert_eq!(train["cancelled"], true, "{train}");
    assert_eq!(train["delayMinutes"], Value::Null);
    assert_eq!(entry, Value::Null, "no estimate, not `notReached`");

    let (train, entry) = rollup(&body, pruned[2]);
    assert_eq!(train["cancelled"], true);
    assert_eq!(entry["outcome"], "notReached", "{entry}");

    // Held, cancelled, recorded with a delay before the sweep needed the
    // evidence (3 days old, no arrival): the page's `delayRepay` says
    // `notReached`, and so does the rollup (a possible claim, not lost).
    let journey = new_journey(&pool).await;
    let held_leg = Leg {
        uid: "LEGARR66",
        train_ends: ("ZLA", "ZLD"),
        status: "cancelled",
        running_delay: 0,
        ends: ("ZLA", "ZLB"),
        date: today() - chrono::Days::new(3),
    };
    let (trains_id, leg_id) = seed_train_leg(&pool, journey, 7, &held_leg).await;
    event_ago(&pool, trains_id, ("h-dep", "DEPARTURE", "ZLA"), (50, 50)).await;
    cancel_reason(&pool, trains_id, "ON CALL").await;
    record_outcome(&pool, leg_id, Some(5), true).await;
    let page = read_detail(&router, &cookie, journey).await;
    assert_eq!(
        page["legs"][0]["delayRepay"]["outcome"], "notReached",
        "{page}"
    );
    let body = reliability(&router, &cookie).await;
    let (train, entry) = rollup(&body, journey);
    assert_eq!(train["cancelled"], true, "{train}");
    assert_eq!(train["delayMinutes"], Value::Null);
    assert_eq!(
        entry["outcome"], page["legs"][0]["delayRepay"]["outcome"],
        "{entry}"
    );
    cleanup(&pool).await;
}

/// Two legs of two journeys on one subscription, to different stops, are
/// judged on their own ends: the one whose destination the train reached
/// is final, the later one a forecast.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn the_rollup_judges_two_legs_on_one_subscription_separately() {
    let pool = connect().await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let first = new_journey(&pool).await;
    let second = new_journey(&pool).await;
    let (trains_id, leg_id) = seed_train_leg(
        &pool,
        first,
        1,
        &Leg {
            uid: "LEGARR65",
            train_ends: ("ZLA", "ZLD"),
            status: "en_route",
            running_delay: 9,
            ends: ("ZLA", "ZLB"),
            date: today() - chrono::Days::new(1),
        },
    )
    .await;
    share_subscription(&pool, leg_id, second, "ZLD").await;
    event_ago(&pool, trains_id, ("s-dep", "DEPARTURE", "ZLA"), (50, 50)).await;
    event_ago(&pool, trains_id, ("s-arr", "ARRIVAL", "ZLB"), (30, 28)).await;
    record_outcome(&pool, leg_id, Some(2), false).await;
    let router = router(pool.clone());
    let body = reliability(&router, &cookie).await;
    let (train, entry) = rollup(&body, first);
    assert_eq!(train["recorded"], true, "{train}");
    assert_eq!(entry["provisional"], false, "{entry}");
    assert_eq!(entry["delayMinutes"], 2);
    // The second journey's leg, to ZLD, has no evidence yet: the forecast.
    let (train, entry) = rollup(&body, second);
    assert_eq!(train["recorded"], false, "{train}");
    assert_eq!(train["delayMinutes"], 9);
    assert_eq!(entry["provisional"], true, "{entry}");
    assert_eq!(entry["provisional"], true);
    cleanup(&pool).await;
}
