//! A tight connection's break lifecycle against a live database (DS-638),
//! with `JOURNEY_TIGHT_CONNECTIONS` pinned on: a late inbound train makes
//! the change `tight` (no break), the onward train leaving makes it
//! `missed` (one break), a one minute wobble of the estimate around the
//! minimum keeps that one break (the hysteresis rule), and the break ends
//! when the change recovers, or when the traveller takes a later train (a
//! new revision, the earlier ones untouched). `#[sqlx::test]` modules run
//! in the superuser pass only (`SQLX_TEST_SKIPS` in scripts/db-tests.py).

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::auth::hash_session_token;
use crate::data::journey_feasibility::{ConnectionRules, ConnectionState, pin_rules_for_tests};

const USER: &str = "TJ-OWNER";
/// Summer, so London is UTC+1; far enough ahead that nothing is real.
const DATE: &str = "2099-05-05";

fn date() -> NaiveDate {
    let date: NaiveDate = DATE.parse().expect("date");
    crate::test_support::assert_synthetic_date(date);
    date
}

/// `hour:minute` London on the fixture day.
fn london(hour: u32, minute: u32) -> DateTime<Utc> {
    crate::data::eta_blend::london_to_utc(date().and_hms_opt(hour, minute, 0).expect("time"))
        .expect("a London time")
}

fn tight() -> ConnectionRules {
    ConnectionRules {
        tight: true,
        extra_change_minutes: 0,
    }
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

/// ZJA (TJTSTA) to ZJB (TJTSTB): TJ0001 10:00 to 11:00. ZJB to ZJC
/// (TJTSTC): TJ0004 11:10 to 12:00 and TJ0005 11:40 to 12:30. ZJB's
/// minimum change time is the 5 minute default, so the booked change has
/// 10 minutes for the 5 it needs.
async fn seed_timetable(pool: &PgPool) {
    exec(
        pool,
        "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) VALUES \
         ('TJTSTA', 'ZJA', 'Tight A', 'TJA', 1), ('TJTSTB', 'ZJB', 'Tight B', 'TJB', 1), \
         ('TJTSTC', 'ZJC', 'Tight C', 'TJC', 1)",
    )
    .await;
    for (uid, from, from_crs, to, to_crs, dep, arr) in [
        ("TJ0001", "TJTSTA", "ZJA", "TJTSTB", "ZJB", "10:00", "11:00"),
        ("TJ0004", "TJTSTB", "ZJB", "TJTSTC", "ZJC", "11:10", "12:00"),
        ("TJ0005", "TJTSTB", "ZJB", "TJTSTC", "ZJC", "11:40", "12:30"),
    ] {
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_calling_points_full \
                     (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, \
                      booked_arrival, public_arrival, day_offset, can_board, can_alight) VALUES \
                 ('{DATE}', '{uid}', 1, '{from}', 'origin', '{dep}', '{dep}', NULL, NULL, 0, TRUE, TRUE), \
                 ('{DATE}', '{uid}', 2, '{to}', 'terminate', NULL, NULL, '{arr}', '{arr}', 0, TRUE, TRUE)"
            ),
        )
        .await;
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_destination_departures \
                     (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                      destination_arrival, operator_atoc, public_departure, \
                      public_destination_arrival) \
                 VALUES ('{DATE}', '{to_crs}', '{dep}', '{uid}', '{from_crs}', '{arr}', 'GR', \
                         '{dep}', '{arr}')"
            ),
        )
        .await;
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_services (service_date, uid, mode, stp, operator_atoc) \
                 VALUES ('{DATE}', '{uid}', 'train', 'P', 'GR')"
            ),
        )
        .await;
    }
}

async fn session(pool: &PgPool) -> String {
    exec(
        pool,
        &format!("INSERT INTO users (id, name) VALUES ('{USER}', '{USER}')"),
    )
    .await;
    let raw = format!("raw-tight-{USER}");
    sqlx::query(
        "INSERT INTO sessions (id, user_id, expires_at) VALUES ($1, $2, now() + INTERVAL '1 day')",
    )
    .bind(hash_session_token(&raw))
    .bind(USER)
    .execute(pool)
    .await
    .expect("insert session");
    raw
}

fn router(pool: PgPool) -> axum::Router {
    crate::app::Router::new()
        .merge(crate::routes::journeys::router())
        .with_state(crate::test_support::inert_app(pool))
}

async fn call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("distant_signal_session={token}"));
    let request = match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => builder.body(Body::empty()),
    }
    .expect("request");
    let response = router.clone().oneshot(request).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

/// The two-leg journey TJ0001 then TJ0004, saved as the planner saves one
/// (at 08:00 London, before either train). Its id and its legs' ids.
async fn create_journey(pool: &PgPool, router: &axum::Router, token: &str) -> (i64, Vec<i64>) {
    let _clock = crate::routes::pin_london_now_for_tests(london(8, 0));
    let (status, body) = call(
        router,
        "POST",
        "/Journeys/itinerary",
        token,
        Some(json!({
            "legs": [
                { "trainUid": "TJ0001", "serviceDate": DATE, "originCrs": "ZJA", "destinationCrs": "ZJB" },
                { "trainUid": "TJ0004", "serviceDate": DATE, "originCrs": "ZJB", "destinationCrs": "ZJC" }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let journey = body["journeyId"].as_i64().expect("journeyId");
    let legs: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM journey_legs WHERE journey_id = $1 ORDER BY leg_order")
            .bind(journey)
            .fetch_all(pool)
            .await
            .expect("leg ids");
    assert_eq!(legs.len(), 2);
    (journey, legs)
}

/// TJ0001 running `delay` minutes late, as TRUST last said a minute before
/// `now`.
async fn inbound_late(pool: &PgPool, delay: i32, now: DateTime<Utc>) {
    let train =
        format!("SELECT id FROM trains WHERE service_date = '{DATE}' AND train_uid = 'TJ0001'");
    exec(
        pool,
        &format!("DELETE FROM train_current_state WHERE trains_id IN ({train})"),
    )
    .await;
    sqlx::query(&format!(
        "INSERT INTO train_current_state (trains_id, status, delay_minutes, updated_at) \
         SELECT id, 'en_route', $1, $2 FROM ({train}) t"
    ))
    .bind(delay)
    .bind(now - chrono::Duration::minutes(1))
    .execute(pool)
    .await
    .expect("seed live state");
}

/// TRUST's report of TJ0004 leaving ZJB on time at 11:10 London.
async fn onward_departs(pool: &PgPool) {
    let trains_id: i64 = sqlx::query_scalar(
        "SELECT id FROM trains WHERE service_date = $1 AND train_uid = 'TJ0004'",
    )
    .bind(date())
    .fetch_one(pool)
    .await
    .expect("TJ0004's trains row");
    let at = london(11, 10);
    sqlx::query(
        "INSERT INTO train_movement_events \
            (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
             actual_timestamp, gbtt_timestamp, variation_status, raw_body, received_at) \
         VALUES ($1, 'tj-dep', '0003', 'DEPARTURE', 'ZJB', $2, $2, $2, 'ON TIME', '{}'::jsonb, $2)",
    )
    .bind(trains_id)
    .bind(at)
    .execute(pool)
    .await
    .expect("seed departure");
}

/// The journey's breaks: (all of them, the open ones).
async fn breaks(pool: &PgPool, journey: i64) -> (i64, i64) {
    sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE status = 'open') FROM journey_breaks \
         WHERE journey_id = $1",
    )
    .bind(journey)
    .fetch_one(pool)
    .await
    .expect("count breaks")
}

/// The change onto the second leg as the break logic judges it at `now`.
async fn judged(app: &crate::app::App, journey: i64, now: DateTime<Utc>) -> ConnectionState {
    let analysis = super::journey_replan::analyse(app, journey, now)
        .await
        .expect("analyse");
    analysis.timings.expect("timings").connections[1]
        .as_ref()
        .expect("a connection")
        .state
}

/// One sweep at `now`, then the journey's open break (id, cause, trigger
/// leg), checking there is never more than one open.
async fn sweep(
    app: &crate::app::App,
    pool: &PgPool,
    journey: i64,
    now: DateTime<Utc>,
) -> Option<(i64, String, Option<i64>)> {
    crate::journey_break_sweep::run_sweep(app, now)
        .await
        .expect("sweep");
    let (_, open) = breaks(pool, journey).await;
    assert!(open <= 1, "at most one open break per journey");
    crate::data::journey_breaks::open_break(pool, journey)
        .await
        .expect("read open break")
        .map(|row| (row.id, row.cause, row.trigger_leg_id))
}

async fn break_status(pool: &PgPool, id: i64) -> String {
    sqlx::query_scalar("SELECT status FROM journey_breaks WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("break status")
}

#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn a_tight_change_goes_missed_holds_through_a_wobble_and_recovers(pool: PgPool) {
    let rules_pin = pin_rules_for_tests(tight());
    seed_timetable(&pool).await;
    let token = session(&pool).await;
    let router = router(pool.clone());
    let (journey, legs) = create_journey(&pool, &router, &token).await;
    let app = crate::test_support::inert_app(pool.clone());

    // 10:30, TJ0001 on time: 10 minutes for the 5 needed.
    let early = london(10, 30);
    inbound_late(&pool, 0, early).await;
    assert_eq!(judged(&app, journey, early).await, ConnectionState::Ok);
    assert_eq!(sweep(&app, &pool, journey, early).await, None);

    // 8 late: 2 minutes for the 5 needed, and TJ0004 is still there.
    // Tight: no break, no push.
    inbound_late(&pool, 8, early).await;
    assert_eq!(judged(&app, journey, early).await, ConnectionState::Tight);
    assert_eq!(sweep(&app, &pool, journey, early).await, None);
    assert_eq!(breaks(&pool, journey).await, (0, 0));

    // 11:11: TJ0004 has left. Missed, one break on the second leg.
    let now = london(11, 11);
    onward_departs(&pool).await;
    inbound_late(&pool, 8, now).await;
    assert_eq!(judged(&app, journey, now).await, ConnectionState::Missed);
    let (id, cause, trigger) = sweep(&app, &pool, journey, now).await.expect("a break");
    assert_eq!(cause, "connection_missed");
    assert_eq!(trigger, Some(legs[1]));
    assert_eq!(
        sweep(&app, &pool, journey, now).await.map(|b| b.0),
        Some(id)
    );

    // The estimate wobbles around the minimum: 5 late is exactly the 5
    // needed (held missed), 6 late is short again. One break throughout,
    // never ended and reopened.
    for delay in [5, 6, 5, 6, 5] {
        inbound_late(&pool, delay, now).await;
        assert_eq!(
            judged(&app, journey, now).await,
            ConnectionState::Missed,
            "{delay} late"
        );
        assert_eq!(
            sweep(&app, &pool, journey, now).await.map(|b| b.0),
            Some(id),
            "{delay} late"
        );
        assert_eq!(breaks(&pool, journey).await, (1, 1), "{delay} late");
    }

    // The page agrees with the sweep while the change is held.
    {
        let _clock = crate::routes::pin_london_now_for_tests(now);
        let (status, detail) = call(
            &router,
            "GET",
            &format!("/Journeys/{journey}"),
            &token,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(
            detail["legs"][1]["connection"]["state"], "missed",
            "{detail}"
        );
        assert_eq!(detail["legs"][1]["connection"]["gapMinutes"], 5, "{detail}");
        assert_eq!(
            detail["openBreak"]["cause"], "connection_missed",
            "{detail}"
        );
    }
    assert_eq!(breaks(&pool, journey).await, (1, 1));

    // 4 late: a minute to spare, past the margin. Recovered.
    inbound_late(&pool, 4, now).await;
    assert_eq!(judged(&app, journey, now).await, ConnectionState::AtRisk);
    assert_eq!(sweep(&app, &pool, journey, now).await, None);
    assert_eq!(break_status(&pool, id).await, "recovered");
    assert_eq!(breaks(&pool, journey).await, (1, 0));

    // Back to exactly the minimum: nothing holds it now, so it is at risk,
    // not a new break.
    inbound_late(&pool, 5, now).await;
    assert_eq!(judged(&app, journey, now).await, ConnectionState::AtRisk);
    assert_eq!(sweep(&app, &pool, journey, now).await, None);
    assert_eq!(breaks(&pool, journey).await, (1, 0));

    // Short again (a move of two minutes from the recovery): a new break.
    inbound_late(&pool, 6, now).await;
    let (again, _, _) = sweep(&app, &pool, journey, now).await.expect("a new break");
    assert_ne!(again, id);
    assert_eq!(breaks(&pool, journey).await, (2, 1));

    // With the switch off the same journey is judged as it always was: no
    // hold, exactly the minimum reads at risk.
    drop(rules_pin);
    let _off = pin_rules_for_tests(ConnectionRules::default());
    inbound_late(&pool, 5, now).await;
    assert_eq!(judged(&app, journey, now).await, ConnectionState::AtRisk);
}

/// The fields of a journey's revisions that must never change once
/// written (the fate stamp and the compensation baseline may).
async fn revision_history(pool: &PgPool, journey: i64) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('revision', r.revision_no, 'reason', r.reason, \
                 'cause', r.cause, 'fault', r.fault, 'position', l.position, \
                 'train', l.train_uid, 'date', l.service_date, 'from', l.origin_crs, \
                 'to', l.destination_crs, 'departs', l.booked_departure, \
                 'arrives', l.booked_arrival) \
         FROM journey_revisions r JOIN journey_revision_legs l ON l.revision_id = r.id \
         WHERE r.journey_id = $1 ORDER BY r.revision_no, l.position",
    )
    .bind(journey)
    .fetch_all(pool)
    .await
    .expect("revision history")
}

#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn taking_a_later_train_ends_a_missed_tight_change_and_appends_a_revision(pool: PgPool) {
    let _rules = pin_rules_for_tests(tight());
    seed_timetable(&pool).await;
    let token = session(&pool).await;
    let router = router(pool.clone());
    let (journey, legs) = create_journey(&pool, &router, &token).await;
    let app = crate::test_support::inert_app(pool.clone());

    // 11:11: TJ0001 8 late into ZJB, TJ0004 gone. The page opens the break.
    let now = london(11, 11);
    onward_departs(&pool).await;
    inbound_late(&pool, 8, now).await;
    let _clock = crate::routes::pin_london_now_for_tests(now);
    let uri = format!("/Journeys/{journey}");
    let (status, detail) = call(&router, "GET", &uri, &token, None).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["legs"][1]["connection"]["state"], "missed",
        "{detail}"
    );
    assert_eq!(
        detail["openBreak"]["cause"], "connection_missed",
        "{detail}"
    );
    assert_eq!(detail["openBreak"]["triggerLegId"], legs[1], "{detail}");
    let break_id = detail["openBreak"]["id"].as_i64().expect("break id");
    let before = revision_history(&pool, journey).await;

    // The alternatives start from the delayed ready time (11:08 plus 5):
    // TJ0005 at 11:40 is offered, the gone TJ0004 is not.
    let (status, preview) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/replan/preview"),
        &token,
        Some(json!({ "breakId": break_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let suggestions = preview["suggestions"]["suggestions"]
        .as_array()
        .expect("suggestions");
    assert!(
        suggestions
            .iter()
            .all(|s| s["legs"][0]["trainUid"] != "TJ0004"),
        "{preview}"
    );
    let pick = suggestions
        .iter()
        .find(|s| s["legs"][0]["trainUid"] == "TJ0005")
        .expect("TJ0005 offered")
        .clone();
    let (status, body) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/replan/accept"),
        &token,
        Some(json!({ "breakId": break_id, "suggestionId": pick["id"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(break_status(&pool, break_id).await, "accepted");
    assert_eq!(breaks(&pool, journey).await, (1, 0));

    // A revision more; every row written before is still there, unchanged:
    // the booked plan first, then the replacement with TJ0005.
    let after = revision_history(&pool, journey).await;
    assert!(after.len() > before.len(), "{after:?}");
    assert_eq!(
        after[..before.len()],
        before[..],
        "revisions are append-only"
    );
    let trains_of = |revision: i64| -> Vec<&str> {
        after
            .iter()
            .filter(|row| row["revision"] == revision)
            .filter_map(|row| row["train"].as_str())
            .collect()
    };
    assert_eq!(after[0]["reason"], "booked", "{after:?}");
    assert_eq!(trains_of(1), ["TJ0001", "TJ0004"], "{after:?}");
    let last = after
        .iter()
        .filter_map(|row| row["revision"].as_i64())
        .max()
        .expect("a revision");
    assert!(last >= 2, "{after:?}");
    assert!(trains_of(last).contains(&"TJ0005"), "{after:?}");

    // The new plan works (11:08 into ZJB, 11:40 out): the sweep and the
    // page find nothing to break, and no second break opens.
    assert_eq!(sweep(&app, &pool, journey, now).await, None);
    let (_, detail) = call(&router, "GET", &uri, &token, None).await;
    assert!(detail["openBreak"].is_null(), "{detail}");
    assert_eq!(detail["legs"][1]["connection"]["state"], "ok", "{detail}");
    assert_eq!(breaks(&pool, journey).await, (1, 0));
    // Judging the journey again rewrites no history.
    assert_eq!(revision_history(&pool, journey).await, after);
}
