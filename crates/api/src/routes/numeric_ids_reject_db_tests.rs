//! Stage 3 of DS-534's opaque ids against a live database: with
//! `API_REJECT_NUMERIC_IDS` on (`numeric_ids::RejectNumericIds`) a numeric
//! journey id in a path is a `400` that names the opaque form, the opaque id
//! still answers, and the attempt is counted in
//! `distant_signal_legacy_id_requests_total`. With it off, the numeric id
//! answers as it always did.
//!
//! Fixtures come from `data::journey_follows::db_tests`, under the
//! `rej-*` user prefix. The setting is per thread in tests
//! ([`RejectNumericGuard`]) and these run on a current-thread runtime.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::auth::hash_session_token;
use crate::data::journey_follows::db_tests::{cleanup, exec, seed_journey};
use crate::data::public_id::RejectNumericGuard;

async fn connect() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect to postgres")
}

async fn session(pool: &PgPool, user: &str) -> String {
    let raw = format!("raw-rej-{user}");
    sqlx::query(
        "INSERT INTO sessions (id, user_id, expires_at) VALUES ($1, $2, now() + INTERVAL '1 day') \
         ON CONFLICT (id) DO UPDATE SET user_id = EXCLUDED.user_id, expires_at = EXCLUDED.expires_at",
    )
    .bind(hash_session_token(&raw))
    .bind(user)
    .execute(pool)
    .await
    .expect("seed session");
    raw
}

async fn get(pool: &PgPool, uri: &str, cookie: &str) -> (StatusCode, String) {
    let router = crate::app::Router::new()
        .merge(super::journeys::router())
        .with_state(crate::test_support::inert_app(pool.clone()));
    let request = Request::builder()
        .uri(uri)
        .header(header::COOKIE, format!("distant_signal_session={cookie}"))
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api numeric_ids_reject -- --ignored --test-threads=1`"]
async fn stage_3_refuses_a_numeric_journey_id_and_still_counts_it() {
    let pool = connect().await;
    let prefix = "rej-jr";
    sqlx::query("DELETE FROM sessions WHERE user_id LIKE $1")
        .bind(format!("{prefix}-%"))
        .execute(&pool)
        .await
        .unwrap();
    cleanup(&pool, prefix).await;
    let owner = format!("{prefix}-owner");
    exec(
        &pool,
        "INSERT INTO users (id, name) VALUES ($1, $1)",
        &[owner.as_str()],
    )
    .await;
    let journey = seed_journey(&pool, &owner, 2).await;
    let public: String = sqlx::query_scalar("SELECT public_id FROM journeys WHERE id = $1")
        .bind(journey)
        .fetch_one(&pool)
        .await
        .unwrap();
    let cookie = session(&pool, &owner).await;

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _metrics = metrics::set_default_local_recorder(&recorder);

    // Off: today's behaviour, numeric and opaque both answer.
    {
        let _off = RejectNumericGuard::new(false);
        let (status, _) = get(&pool, &format!("/Journeys/{journey}"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = get(&pool, &format!("/Journeys/{public}"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
    }
    let after_off = handle.render();
    assert!(
        after_off.contains(r#"distant_signal_legacy_id_requests_total{kind="journey"} 1"#),
        "{after_off}"
    );

    // On: the number is refused, the opaque id is not.
    let on = RejectNumericGuard::new(true);
    let (status, body) = get(&pool, &format!("/Journeys/{journey}"), &cookie).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.contains("a journey id is a j_ id (numeric ids are no longer accepted)"),
        "{body}"
    );
    let (status, body) = get(&pool, &format!("/Journeys/{public}"), &cookie).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(&public), "{body}");
    // Someone else's or unknown opaque ids are still the usual 404.
    let (status, _) = get(
        &pool,
        "/Journeys/j_00000000000000000000000000000000",
        &cookie,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let counted = handle.render();
    assert!(
        counted.contains(r#"distant_signal_legacy_id_requests_total{kind="journey"} 2"#),
        "the refused attempt is counted too: {counted}"
    );

    drop(on);
    sqlx::query("DELETE FROM sessions WHERE user_id LIKE $1")
        .bind(format!("{prefix}-%"))
        .execute(&pool)
        .await
        .unwrap();
    cleanup(&pool, prefix).await;
}
