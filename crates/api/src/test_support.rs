//! The api's own DB-test fixtures. The shared ones (the scoped-cleanup
//! guard [`FixtureCleanup`], [`assert_synthetic_date`], and the fixtures
//! the api's and `ds-store`'s tests both use) live in
//! `ds_store::test_support` (ingest architecture plan 1A, unit F), whose
//! module doc has the rules they back; the api's dev-dependency on
//! `ds-store` turns its `test-support` feature on.
//!
//! New test modules should prefer `#[sqlx::test]` (a throwaway database per
//! test) instead; this is for the existing shared-database modules.

pub(crate) use ds_store::test_support::{FixtureCleanup, assert_synthetic_date};
use sqlx::PgPool;

/// Waits until `count` other connections to this database wait for a lock.
pub(crate) async fn wait_for_lock_waiters(pool: &PgPool, count: i64) {
    assert!(lock_waiters_seen(pool, count).await, "nothing waited");
}

/// Whether `count` other connections to this database come to wait for a lock
/// within five seconds.
///
/// For a test that lets go of its own locks before it fails: after a panic
/// that holds one, [`FixtureCleanup`]'s deletes can wait for it for ever.
pub(crate) async fn lock_waiters_seen(pool: &PgPool, count: i64) -> bool {
    for _ in 0..200 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity \
             WHERE wait_event_type = 'Lock' AND datname = current_database() \
               AND pid <> pg_backend_pid()",
        )
        .fetch_one(pool)
        .await
        .expect("read pg_stat_activity");
        if waiting >= count {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    false
}

/// The fabricated train UIDs the journeys and train route/data tests create
/// `trains` rows for (through `find_or_create_train` and the known-train
/// leg paths), on the service date they use. Those tests cleaned up their
/// users, journeys and subscriptions but never the `trains` row itself, so
/// every run left ~30 of them behind (Train Register verification
/// 2026-10-01, "Newly found" 1).
///
/// 2026-09-22 is a real date, so this names each UID rather than clearing
/// the day. `TEST-TRAIN-...` and `SHARE1`-style UIDs cannot be real (a CIF
/// UID is a letter and five digits), and the repeated-digit ones
/// (`A11111`, ...) are fixtures only these tests use.
const FIXTURE_TRAIN_UIDS_2026_09_22: &[&str] = &[
    "A11111", "A22222", "A33333", "A44444", "A55555", "A66666", "A77777", "A88888", "A99999",
    "D11111", "D22222", "D33333", "D44444", "E11111", "E22222", "E33333", "E44444", "SGC001",
    "SHARE1", "SHARE2", "SHARE3", "SHARE4", "SHARE5", "SHARE6",
];

/// Deletes the `trains` rows of [`FIXTURE_TRAIN_UIDS_2026_09_22`] (plus any
/// `TEST-TRAIN-%` row on that day) and the far-future `CTCHG1`/`CTCHG2`
/// change-train fixtures, now and again on drop. Their subscriptions and
/// legs go with them (`ON DELETE CASCADE` / `SET NULL`).
pub(crate) async fn fixture_trains_cleanup(pool: &PgPool) -> FixtureCleanup {
    let uids = FIXTURE_TRAIN_UIDS_2026_09_22
        .iter()
        .map(|uid| format!("'{uid}'"))
        .collect::<Vec<_>>()
        .join(", ");
    FixtureCleanup::new(
        pool,
        [
            format!(
                "DELETE FROM trains WHERE service_date = '2026-09-22' \
                 AND (train_uid IN ({uids}) OR train_uid LIKE 'TEST-TRAIN-%')"
            ),
            "DELETE FROM trains WHERE service_date = '2099-04-17' \
             AND train_uid IN ('CTCHG1', 'CTCHG2')"
                .to_string(),
        ],
    )
    .await
}

/// An `App` whose every field is an inert placeholder except `database`,
/// for tests that only need a route's own database access (the same
/// placeholders as `routes::departures`' test module, which predates this
/// helper).
pub(crate) fn inert_app(pool: PgPool) -> crate::app::App {
    inert_app_with_lines(pool, Vec::new())
}

/// [`inert_app`] with `lines` as the line catalogue.
pub(crate) fn inert_app_with_lines(
    pool: PgPool,
    lines: Vec<common::LineDefinition>,
) -> crate::app::App {
    use crate::auth::oidc::{OidcClient, OidcConfig};
    use crate::data::config::{LineCatalogue, ServiceArguments};

    let config = ServiceArguments {
        bind_url: "0.0.0.0:0".to_string(),
        database_url: String::new(),
        migration_database_url: None,
        internal_oauth_issuer_url: "https://example.invalid".to_string(),
        internal_oauth_client_id: "test-internal-oauth-client".to_string(),
        internal_oauth_group_mcp: "srv-ds-mcp".to_string(),
        transit_networks: Vec::new(),
        source_images_file: None,
        admin_group: String::new(),
        sso_issuer_url: "https://example.invalid".to_string(),
        sso_client_id: "test-client".to_string(),
        sso_client_secret: "test-secret".to_string(),
        sso_redirect_url: "https://example.invalid/callback".to_string(),
        sso_post_login_redirect_url: "https://example.invalid/".to_string(),
        session_ttl_days: 14,
        session_max_age_days: 90,
        session_extend_throttle_hours: 24,
        session_recent_login_minutes: 15,
        history_retention_days: 7,
        daily_stats_retention_days: 300,
        half_hourly_stats_retention_hours: 840,
        metrics_enabled: false,
        metrics_port: 9091,
        defaults_file: None,
        lines: LineCatalogue(lines),
        vapid_public_key: "test-vapid-public-key".to_string(),
        full_coverage_enabled_default: false,
        schedule_match_interval_secs: 300,
        reconciliation_sweep_interval_secs: 300,
        schedule_enrichment_grace_minutes: 30,
        backlog_match_sweep_interval_secs: 300,
        session_cleanup_interval_secs: 3600,
        background_loops: true,
        past_travel_retention_days: 548,
        regular_journey_retention_days: 0,
        stale_push_subscription_days: 365,
        inactive_account_retention_days: 0,
    };
    std::sync::Arc::new(crate::app::AppState {
        line_matcher: common::matcher::LineMatcher::new(&config.lines),
        config,
        database: pool,
        oidc: OidcClient::new(OidcConfig {
            issuer_url: "https://example.invalid".to_string(),
            client_id: "test-client".to_string(),
            client_secret: "test-secret".to_string(),
            redirect_url: "https://example.invalid/callback".to_string(),
        })
        .expect("construct placeholder oidc client"),
        internal_oauth_verifier: crate::auth::internal_oauth::ServiceTokenVerifier::new(
            "https://example.invalid".to_string(),
            "test-internal-oauth-client".to_string(),
        )
        .expect("construct placeholder internal-oauth verifier"),
        delegated: std::sync::Arc::default(),
        tfl_arrivals: std::sync::Arc::default(),
        personal_tokens: std::sync::Arc::default(),
        logout_everywhere: crate::auth::logout_everywhere::LogoutEverywhere::default(),
        confirm_lasting_access: false,
        no_trains: std::sync::Arc::default(),
        schedule_crs_line_index: std::collections::HashMap::new(),
    })
}
