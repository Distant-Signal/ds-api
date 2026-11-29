//! `GET /Trips/plan` with the traveller's extra minutes to change trains
//! (DS-798): who gets the stored setting, the explicit parameter, the echo,
//! the switch and the cache header, against a live database.
//!
//! A train ZCA (TCXA) 08:00 to ZCM (TCXM, no change time record: 5
//! minutes) 08:50, and three onward trains to ZCB (TCXB): TCX855 at 08:55
//! (a 5 minute change), TCX905 at 09:05 (15) and TCX925 at 09:25 (35).

use axum::http::header;

use super::*;
use crate::auth::hash_session_token;
use crate::data::journey_feasibility::{ConnectionRules, pin_rules_for_tests};

const DATE: &str = "2099-06-19";
const USERS: [(&str, i16); 3] = [
    ("test-ds798-ten", 10),
    ("test-ds798-none", 0),
    ("test-ds798-thirty", 30),
];
const TIGHT: ConnectionRules = ConnectionRules {
    tight: true,
    extra_change_minutes: 0,
};

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

async fn cleanup(pool: &PgPool) {
    for sql in [
        format!("DELETE FROM schedule_calling_points_full WHERE service_date = '{DATE}'"),
        format!("DELETE FROM schedule_services WHERE service_date = '{DATE}'"),
        "DELETE FROM stanox_crs WHERE stanox LIKE 'TESTDS798-%'".to_string(),
        "DELETE FROM sessions WHERE user_id LIKE 'test-ds798-%'".to_string(),
        "DELETE FROM users WHERE id LIKE 'test-ds798-%'".to_string(),
    ] {
        sqlx::query(&sql).execute(pool).await.ok();
    }
}

/// The network, and a user with a session per [`USERS`] entry.
async fn seed(pool: &PgPool) {
    crate::test_support::assert_synthetic_date(DATE.parse().expect("date"));
    cleanup(pool).await;
    exec(
        pool,
        "INSERT INTO stanox_crs (stanox, crs, tiploc, station_name, source_sequence) VALUES \
         ('TESTDS798-A', 'ZCA', 'TCXA', 'Test change A', 1), \
         ('TESTDS798-M', 'ZCM', 'TCXM', 'Test change M', 1), \
         ('TESTDS798-B', 'ZCB', 'TCXB', 'Test change B', 1) \
         ON CONFLICT (stanox) DO NOTHING",
    )
    .await;
    for (uid, from, to, dep, arr) in [
        ("TCXIN", "TCXA", "TCXM", "08:00", "08:50"),
        ("TCX855", "TCXM", "TCXB", "08:55", "09:30"),
        ("TCX905", "TCXM", "TCXB", "09:05", "09:40"),
        ("TCX925", "TCXM", "TCXB", "09:25", "10:00"),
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
                "INSERT INTO schedule_services (service_date, uid, mode, stp, operator_atoc) \
                 VALUES ('{DATE}', '{uid}', 'train', 'P', 'SW')"
            ),
        )
        .await;
    }
    for (id, extra) in USERS {
        sqlx::query("INSERT INTO users (id, name, change_extra_minutes) VALUES ($1, $1, $2)")
            .bind(id)
            .bind(extra)
            .execute(pool)
            .await
            .expect("insert user");
        sqlx::query(
            "INSERT INTO sessions (id, user_id, expires_at) \
             VALUES ($1, $2, now() + INTERVAL '1 day')",
        )
        .bind(hash_session_token(&cookie(id)))
        .bind(id)
        .execute(pool)
        .await
        .expect("insert session");
    }
}

/// The raw session cookie value of a [`USERS`] entry.
fn cookie(user_id: &str) -> String {
    format!("raw-{user_id}")
}

/// What one plan answered.
#[derive(Debug, PartialEq, Eq)]
struct Planned {
    /// The onward train's UID.
    onward: String,
    /// `appliedExtraChangeMinutes`, `None` when absent.
    applied: Option<u64>,
    cache_control: Option<String>,
}

async fn plan(
    router: &axum::Router,
    query: &str,
    user: Option<&str>,
    bearer: bool,
) -> (StatusCode, Result<Planned, String>) {
    let mut request = Request::builder().uri(format!(
        "/Trips/plan?origin=ZCA&destination=ZCB&date={DATE}&departAfter=07:30&live=false{query}"
    ));
    if let Some(user) = user {
        request = request.header(
            header::COOKIE,
            format!("{}={}", crate::auth::SESSION_COOKIE_NAME, cookie(user)),
        );
    }
    if bearer {
        request = request.header(header::AUTHORIZATION, "Bearer not-a-session");
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::empty()).expect("request"))
        .await
        .expect("oneshot");
    let status = response.status();
    let cache_control = response
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
        return (status, Err(String::from_utf8_lossy(&bytes).into_owned()));
    };
    let onward = body["segments"][0]["itineraries"][0]["legs"][1]["trainUid"]
        .as_str()
        .unwrap_or_else(|| panic!("a change onto a second train: {body}"))
        .to_string();
    (
        status,
        Ok(Planned {
            onward,
            applied: body
                .get("appliedExtraChangeMinutes")
                .map(|value| value.as_u64().expect("a number")),
            cache_control,
        }),
    )
}

fn planned(onward: &str, applied: Option<u64>, cache_control: Option<&str>) -> Planned {
    Planned {
        onward: onward.to_string(),
        applied,
        cache_control: cache_control.map(str::to_string),
    }
}

/// The plan route as `main.rs` serves it, with the default private
/// `Cache-Control` for a request with credentials.
fn router(pool: PgPool) -> axum::Router {
    test_router(test_app(pool)).layer(axum::middleware::from_fn(
        crate::cache_control::default_private,
    ))
}

const PRIVATE: Option<&str> = Some("private, no-store");

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn the_extra_change_minutes_are_the_parameter_else_a_sessions_own_setting() {
    let pool = connect().await;
    seed(&pool).await;
    let router = router(pool.clone());
    let _rules = pin_rules_for_tests(TIGHT);
    let ok = |result: (StatusCode, Result<Planned, String>)| {
        assert_eq!(result.0, StatusCode::OK, "{:?}", result.1);
        result.1.expect("a plan")
    };

    // Anonymous: the 5 minute change, nothing applied, publicly cacheable
    // as before (no `Cache-Control` of its own).
    assert_eq!(
        ok(plan(&router, "", None, false).await),
        planned("TCX855", None, None)
    );
    // Anonymous with the parameter: it applies and is echoed.
    assert_eq!(
        ok(plan(&router, "&extraChangeMinutes=10", None, false).await),
        planned("TCX905", Some(10), None)
    );
    // A session: its own setting, echoed, private.
    assert_eq!(
        ok(plan(&router, "", Some("test-ds798-ten"), false).await),
        planned("TCX905", Some(10), PRIVATE)
    );
    // The parameter overrides it, 0 included.
    assert_eq!(
        ok(plan(
            &router,
            "&extraChangeMinutes=0",
            Some("test-ds798-ten"),
            false
        )
        .await),
        planned("TCX855", None, PRIVATE)
    );
    assert_eq!(
        ok(plan(
            &router,
            "&extraChangeMinutes=30",
            Some("test-ds798-ten"),
            false
        )
        .await),
        planned("TCX925", Some(30), PRIVATE)
    );
    // Another user on the same cached day graph gets their own, and the
    // first user's plan is unchanged after it: nothing is cached per user.
    assert_eq!(
        ok(plan(&router, "", Some("test-ds798-thirty"), false).await),
        planned("TCX925", Some(30), PRIVATE)
    );
    assert_eq!(
        ok(plan(&router, "", Some("test-ds798-none"), false).await),
        planned("TCX855", None, PRIVATE)
    );
    assert_eq!(
        ok(plan(&router, "", Some("test-ds798-ten"), false).await),
        planned("TCX905", Some(10), PRIVATE)
    );
    // With an `Authorization` header (a personal token or a delegated
    // client), the stored setting is never applied, so the plan cannot
    // reveal it; the parameter still works.
    assert_eq!(
        ok(plan(&router, "", Some("test-ds798-ten"), true).await),
        planned("TCX855", None, PRIVATE)
    );
    assert_eq!(
        ok(plan(&router, "&extraChangeMinutes=10", None, true).await),
        planned("TCX905", Some(10), PRIVATE)
    );
    // An unknown session is anonymous.
    assert_eq!(
        ok(plan(&router, "", Some("test-ds798-nobody"), false).await),
        planned("TCX855", None, PRIVATE)
    );

    cleanup(&pool).await;
}

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn with_tight_connections_off_the_planner_ignores_the_extra() {
    let pool = connect().await;
    seed(&pool).await;
    let router = router(pool.clone());
    let _rules = pin_rules_for_tests(ConnectionRules::default());
    for (query, user) in [
        ("", Some("test-ds798-ten")),
        ("&extraChangeMinutes=30", None),
        ("&extraChangeMinutes=30", Some("test-ds798-none")),
    ] {
        let (status, result) = plan(&router, query, user, false).await;
        assert_eq!(status, StatusCode::OK, "{result:?}");
        let result = result.expect("a plan");
        assert_eq!(result.onward, "TCX855", "{query} {user:?}");
        assert_eq!(result.applied, None, "{query} {user:?}");
    }
    // Still validated.
    let (status, body) = plan(&router, "&extraChangeMinutes=31", None, false).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body.expect_err("plain text"),
        "extraChangeMinutes must be a whole number from 0 to 30, not '31'"
    );

    cleanup(&pool).await;
}

/// A bad value is a 400 before any database read: the pool connects
/// nowhere.
#[tokio::test]
async fn a_bad_extra_change_minutes_is_a_400_before_any_read() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://nobody@127.0.0.1:1/none")
        .expect("lazy pool");
    let router = test_router(test_app(pool));
    for bad in ["-1", "31", "2.5", "ten"] {
        let (status, body) = get(
            router.clone(),
            format!("/Trips/plan?origin=ZCA&destination=ZCB&date={DATE}&extraChangeMinutes={bad}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body:?}");
        assert_eq!(
            body.as_str(),
            Some(
                format!("extraChangeMinutes must be a whole number from 0 to 30, not '{bad}'")
                    .as_str()
            )
        );
    }
}
