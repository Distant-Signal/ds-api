//! `maintenance`: ONE pass of the api's user-data sweeps, then exit (spec
//! R3 and §12.3, plan 1B.8). The chart's hourly `api-maintenance` `CronJob`
//! runs it from the api image, as the api role:
//!
//! ```text
//!   DATABASE_URL=postgres://... maintenance
//! ```
//!
//! The pass is what `main.rs`'s `session_cleanup_sweep_loop` does each
//! hour, calling the same functions with the same settings:
//!
//! 1. `data::users::prune_expired_sessions`;
//! 2. `data::unlisted_links::prune_dead_links`;
//! 3. `data::retention::prune_personal_data`, with the retention limits
//!    from the api's own variables (`PAST_TRAVEL_RETENTION_DAYS`,
//!    `REGULAR_JOURNEY_RETENTION_DAYS`, `STALE_PUSH_SUBSCRIPTION_DAYS`,
//!    `INACTIVE_ACCOUNT_RETENTION_DAYS`, same defaults), which first
//!    records the final arrival of every train leg whose train is over
//!    (`data::leg_outcomes`);
//! 4. `data::delegated::run_sweep`: delegated-access grants unused for 90
//!    days, a connected app's `delegated_deletions` past 30 days, the
//!    user's own (Recently deleted) past `RECENTLY_DELETED_RETENTION_DAYS`
//!    (the api's variable and default, 7), expired idempotency keys and
//!    consent confirmation tokens;
//! 5. `data::journey_breaks::expire_finished`: open journey breaks whose
//!    journey is over, whether or not the break sweep is on;
//! 6. `data::personal_tokens::run_sweep`, only with
//!    `PERSONAL_TOKENS_ENABLED`: expired and idle personal API tokens end,
//!    and rows past `PERSONAL_TOKENS_REVOKED_RETENTION_DAYS` go.
//!
//! It connects with the shared retry (`ds_runtime::startup`), giving up after
//! `MAINTENANCE_CONNECT_DEADLINE_SECS` (default 120): a fresh pod on a
//! saturated node, or one whose `NetworkPolicy` is not programmed yet, would
//! otherwise fail on its first 5 s acquire.
//!
//! Each step runs even if an earlier one failed, as in the loop. The exit
//! status is 0 only if every step succeeded, so a failing step fails the
//! Job. Every step is idempotent. The loop stays in the api, behind
//! `API_BACKGROUND_LOOPS`, until the `CronJob` is on.

use clap::Parser;
use ds_runtime::secret::Secret;

use api::data::retention::{RetentionOutcome, RetentionPolicy};

/// `pg_stat_activity.application_name`.
const APPLICATION_NAME: &str = "distant-signal-api-maintenance";
/// The steps run one after another, so one connection is enough; the
/// second is headroom. Overridable with `DATABASE_MAX_CONNECTIONS`.
const DEFAULT_MAX_CONNECTIONS: u32 = 2;

/// The api's variables for these sweeps, same names and defaults as
/// `ServiceArguments` (checked by `the_settings_match_the_api_server`).
#[derive(Debug, Parser)]
#[command(name = "maintenance")]
struct Args {
    #[arg(long, env, hide_env_values = true)]
    database_url: Secret,
    #[arg(long, env, default_value_t = 548)]
    past_travel_retention_days: i64,
    #[arg(long, env, default_value_t = 0)]
    regular_journey_retention_days: i64,
    #[arg(long, env, default_value_t = 365)]
    stale_push_subscription_days: i64,
    #[arg(long, env, default_value_t = 0)]
    inactive_account_retention_days: i64,
    /// Days a revoked delegated-access grant is kept, as the api's
    /// `DELEGATED_REVOKED_GRANT_RETENTION_DAYS`.
    #[arg(long, env = "DELEGATED_REVOKED_GRANT_RETENTION_DAYS", default_value_t = api::data::delegated::DEFAULT_REVOKED_GRANT_RETENTION_DAYS)]
    delegated_revoked_grant_retention_days: i64,
    /// How long to keep retrying the first connection (a saturated node, a
    /// late `NetworkPolicy`) before exiting non-zero. Seconds, at least 1.
    #[arg(long, env, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..))]
    maintenance_connect_deadline_secs: u64,
}

impl Args {
    fn retention_policy(&self, personal_token_idle_days: i64) -> RetentionPolicy {
        RetentionPolicy {
            past_travel_days: self.past_travel_retention_days,
            regular_journey_days: self.regular_journey_retention_days,
            stale_push_subscription_days: self.stale_push_subscription_days,
            inactive_account_days: self.inactive_account_retention_days,
            personal_token_idle_days,
        }
    }
}

/// What one pass did. A step that failed has `None` and is named in
/// `failed`.
#[derive(Debug, Default)]
struct PassReport {
    expired_sessions: Option<u64>,
    dead_links: Option<u64>,
    personal_data: Option<RetentionOutcome>,
    delegated: Option<api::data::delegated::SweepOutcome>,
    expired_breaks: Option<u64>,
    personal_tokens: Option<api::data::personal_tokens::SweepOutcome>,
    failed: Vec<&'static str>,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    ds_runtime::logging::exit_code(run().await)
}

async fn run() -> anyhow::Result<()> {
    let args = Args::parse();
    // The api's own personal-token settings (`PERSONAL_TOKENS_*`, read the
    // same way, from the environment only): the token sweep runs only while
    // the feature is on.
    let personal_tokens = api::personal_tokens::PersonalTokenSettings::from_env()?;
    // `RECENTLY_DELETED_RETENTION_DAYS`, read and checked as the api reads
    // it; the sweep uses it whether or not the feature is on.
    let recently_deleted = api::data::recently_deleted::Settings::from_env()?;
    // `JOURNEY_TRAIN_RECORDS_SINCE`, as the api: this pass writes most of them.
    api::data::journey_train_records::init_from_env()?;
    ds_runtime::logging::init_with_filter(
        "api-maintenance",
        ds_runtime::logging::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| ds_runtime::logging::EnvFilter::new("info")),
    );
    let settings =
        ds_runtime::pg::PoolSettings::from_env(APPLICATION_NAME, DEFAULT_MAX_CONNECTIONS)?;
    // Retried, within MAINTENANCE_CONNECT_DEADLINE_SECS: one 5 s acquire
    // (DATABASE_ACQUIRE_TIMEOUT_SECS) is not enough on a saturated node.
    let pool = ds_runtime::startup::retry_until_ready_within(
        "postgres",
        ds_runtime::startup::CONNECT_BACKOFF,
        std::time::Duration::from_secs(args.maintenance_connect_deadline_secs),
        || settings.connect(args.database_url.expose()),
    )
    .await?;
    let mut report = run_pass(
        &pool,
        args.retention_policy(personal_tokens.idle_days),
        args.delegated_revoked_grant_retention_days,
        recently_deleted.retention_days,
        chrono::Utc::now(),
    )
    .await;
    if personal_tokens.enabled {
        report.personal_tokens = api::data::personal_tokens::run_sweep(
            &pool,
            chrono::Utc::now(),
            personal_tokens.idle_days,
            personal_tokens.revoked_retention_days,
        )
        .await;
        if report.personal_tokens.is_none() {
            report.failed.push("personal_tokens");
        }
    }
    pool.close().await;
    tracing::info!(
        expired_sessions = report.expired_sessions,
        dead_links = report.dead_links,
        personal_data = ?report.personal_data,
        delegated = ?report.delegated,
        expired_breaks = report.expired_breaks,
        personal_tokens = ?report.personal_tokens,
        failed = ?report.failed,
        "maintenance pass finished"
    );
    anyhow::ensure!(
        report.failed.is_empty(),
        "maintenance steps failed: {:?}",
        report.failed
    );
    Ok(())
}

/// The five sweeps, in the loop's order, each logged and attempted
/// whatever the others did.
async fn run_pass(
    pool: &sqlx::PgPool,
    policy: RetentionPolicy,
    revoked_grant_retention_days: i64,
    web_deletion_retention_days: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> PassReport {
    let mut report = PassReport::default();
    match api::data::users::prune_expired_sessions(pool).await {
        Ok(deleted) => report.expired_sessions = Some(deleted),
        Err(err) => {
            tracing::error!(error = ?err, "expired-session prune failed");
            report.failed.push("expired_sessions");
        }
    }
    match api::data::unlisted_links::prune_dead_links(pool).await {
        Ok(deleted) => report.dead_links = Some(deleted),
        Err(err) => {
            tracing::error!(error = ?err, "dead-link prune failed");
            report.failed.push("dead_links");
        }
    }
    match api::data::retention::prune_personal_data(pool, policy, now).await {
        Ok(outcome) => report.personal_data = Some(outcome),
        Err(err) => {
            tracing::error!(error = ?err, "personal-data retention sweep failed");
            report.failed.push("personal_data");
        }
    }
    report.delegated = api::data::delegated::run_sweep(
        pool,
        now,
        revoked_grant_retention_days,
        web_deletion_retention_days,
    )
    .await;
    if report.delegated.is_none() {
        report.failed.push("delegated");
    }
    match api::data::journey_breaks::expire_finished(pool).await {
        Ok(expired) => report.expired_breaks = Some(expired),
        Err(err) => {
            tracing::error!(error = ?err, "journey break expiry failed");
            report.failed.push("expired_breaks");
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    /// The `CronJob` gets the api's values (plan 1B.8), so each setting must
    /// read the same variable with the same default as the server's.
    #[test]
    fn the_settings_match_the_api_server() {
        let ours = Args::command();
        let server = api::data::config::ServiceArguments::command();
        for id in [
            "database_url",
            "past_travel_retention_days",
            "regular_journey_retention_days",
            "stale_push_subscription_days",
            "inactive_account_retention_days",
        ] {
            let find = |command: &clap::Command| {
                let arg = command
                    .get_arguments()
                    .find(|arg| arg.get_id() == id)
                    .unwrap_or_else(|| panic!("no {id}"));
                (
                    arg.get_env().map(std::ffi::OsStr::to_os_string),
                    arg.get_default_values().to_vec(),
                )
            };
            assert_eq!(find(&ours), find(&server), "{id}");
        }
    }

    /// The revoked-grant retention reads the api's own variable, with the
    /// api's default (365 days).
    #[test]
    fn the_revoked_grant_retention_matches_the_api_server() {
        let find = |command: clap::Command, id: &str| {
            let arg = command
                .get_arguments()
                .find(|arg| arg.get_id() == id)
                .unwrap_or_else(|| panic!("no {id}"));
            (
                arg.get_env().map(std::ffi::OsStr::to_os_string),
                arg.get_default_values().to_vec(),
            )
        };
        let ours = find(Args::command(), "delegated_revoked_grant_retention_days");
        assert_eq!(
            ours,
            find(
                api::auth::delegated::DelegatedSettings::command(),
                "revoked_grant_retention_days"
            )
        );
        assert_eq!(ours.1, ["365"]);
    }

    /// The chart sets `MAINTENANCE_CONNECT_DEADLINE_SECS`
    /// (`apiMaintenance.database.connectDeadlineSecs`, default 120); 0 is
    /// refused rather than meaning "no wait at all".
    #[test]
    fn the_connect_deadline_reads_its_variable() {
        let arg = Args::command()
            .get_arguments()
            .find(|arg| arg.get_id() == "maintenance_connect_deadline_secs")
            .cloned()
            .unwrap();
        assert_eq!(
            arg.get_env(),
            Some(std::ffi::OsStr::new("MAINTENANCE_CONNECT_DEADLINE_SECS"))
        );
        assert_eq!(arg.get_default_values(), ["120"]);
        let url = "--database-url=postgres://unused";
        let parsed =
            Args::try_parse_from(["maintenance", url, "--maintenance-connect-deadline-secs=30"]);
        assert_eq!(parsed.unwrap().maintenance_connect_deadline_secs, 30);
        assert!(
            Args::try_parse_from(["maintenance", url, "--maintenance-connect-deadline-secs=0"])
                .is_err()
        );
    }

    async fn count(pool: &sqlx::PgPool, sql: &str, key: &str) -> i64 {
        sqlx::query_scalar(sql)
            .bind(key)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn cleanup(pool: &sqlx::PgPool, user: &str) {
        for sql in [
            "DELETE FROM sessions WHERE user_id = $1",
            "DELETE FROM unlisted_links WHERE created_by = $1",
            "DELETE FROM train_subscriptions WHERE user_id = $1",
            "DELETE FROM users WHERE id = $1",
        ] {
            sqlx::query(sql).bind(user).execute(pool).await.unwrap();
        }
    }

    /// One pass prunes what the hourly loop prunes: an expired session, a
    /// link dead for over 30 days and past travel beyond the retention,
    /// keeping their live counterparts.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api --bin maintenance \
                -- --ignored --test-threads=1`"]
    async fn one_pass_prunes_what_the_loop_prunes() {
        const USER: &str = "TEST-API-MAINTENANCE";
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::PgPool::connect(&database_url).await.unwrap();
        cleanup(&pool, USER).await;
        sqlx::query("INSERT INTO users (id, name) VALUES ($1, $1)")
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
        for (id, expires) in [
            ("test-maintenance-expired", "NOW() - INTERVAL '1 day'"),
            ("test-maintenance-live", "NOW() + INTERVAL '1 day'"),
        ] {
            sqlx::query(&format!(
                "INSERT INTO sessions (id, user_id, refresh_token, created_at, expires_at) \
                 VALUES ($1, $2, NULL, NOW() - INTERVAL '2 days', {expires})"
            ))
            .bind(id)
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
        }
        for (token, revoked_days_ago) in [
            ("test-maintenance-dead", Some(31)),
            ("test-maintenance-link", None),
        ] {
            sqlx::query(
                "INSERT INTO unlisted_links \
                    (token_hash, resource_type, resource_id, created_by, revoked_at) \
                 VALUES ($1, 'widget-maintenance', $1, $2, NOW() - make_interval(days => $3))",
            )
            .bind(token)
            .bind(USER)
            .bind(revoked_days_ago)
            .execute(&pool)
            .await
            .unwrap();
        }
        for (days_ago, label) in [(600, "old"), (0, "new")] {
            sqlx::query(
                "INSERT INTO train_subscriptions \
                    (user_id, service_date, resolution_status, custom_name) \
                 VALUES ($1, CURRENT_DATE - $2::int, 'pending', $3)",
            )
            .bind(USER)
            .bind(days_ago)
            .bind(label)
            .execute(&pool)
            .await
            .unwrap();
        }

        // The defaults minus the push-subscription limit, so the pass
        // touches nothing but this test's rows and other tests' leftovers.
        let policy = RetentionPolicy {
            past_travel_days: 548,
            stale_push_subscription_days: 0,
            inactive_account_days: 0,
            personal_token_idle_days: 90,
            regular_journey_days: 0,
        };
        let report = run_pass(&pool, policy, 365, 7, chrono::Utc::now()).await;
        assert!(report.failed.is_empty(), "{report:?}");
        assert!(report.expired_sessions >= Some(1), "{report:?}");
        assert!(report.dead_links >= Some(1), "{report:?}");
        assert!(
            report
                .personal_data
                .as_ref()
                .is_some_and(|outcome| outcome.tracked_trains >= 1),
            "{report:?}"
        );

        let sessions = "SELECT COUNT(*) FROM sessions WHERE user_id = $1";
        let links = "SELECT COUNT(*) FROM unlisted_links WHERE created_by = $1";
        let trains = "SELECT COUNT(*) FROM train_subscriptions WHERE user_id = $1";
        assert_eq!(count(&pool, sessions, USER).await, 1, "the live session");
        assert_eq!(count(&pool, links, USER).await, 1, "the live link");
        assert_eq!(count(&pool, trains, USER).await, 1, "today's train");
        let kept: String =
            sqlx::query_scalar("SELECT custom_name FROM train_subscriptions WHERE user_id = $1")
                .bind(USER)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kept, "new");

        // Idempotent: a second pass finds nothing more of ours.
        let again = run_pass(&pool, policy, 365, 7, chrono::Utc::now()).await;
        assert!(again.failed.is_empty(), "{again:?}");
        assert_eq!(count(&pool, sessions, USER).await, 1);
        assert_eq!(count(&pool, links, USER).await, 1);
        assert_eq!(count(&pool, trains, USER).await, 1);

        cleanup(&pool, USER).await;
    }

    /// The pass ends an open journey break once its journey is over, with
    /// the break sweep off (it is never started here), and leaves one on a
    /// journey still running.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api --bin maintenance \
                -- --ignored --test-threads=1`"]
    async fn one_pass_expires_the_breaks_of_finished_journeys() {
        const USER: &str = "TEST-API-MAINTENANCE-BREAKS";
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::PgPool::connect(&database_url).await.unwrap();
        let wipe = "DELETE FROM journeys WHERE user_id = $1";
        sqlx::query(wipe).bind(USER).execute(&pool).await.unwrap();
        cleanup(&pool, USER).await;
        sqlx::query("INSERT INTO users (id, name) VALUES ($1, $1)")
            .bind(USER)
            .execute(&pool)
            .await
            .unwrap();
        let mut breaks = Vec::new();
        for days_ago in [3, 0] {
            let journey: i64 = sqlx::query_scalar(
                "INSERT INTO journeys (user_id, custom_name) VALUES ($1, 'Trip') RETURNING id",
            )
            .bind(USER)
            .fetch_one(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO journey_legs (journey_id, leg_order, service_date) \
                 VALUES ($1, 0, CURRENT_DATE - $2::int)",
            )
            .bind(journey)
            .bind(days_ago)
            .execute(&pool)
            .await
            .unwrap();
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO journey_breaks \
                    (journey_id, user_id, cause, fault, severity, break_position, fingerprint) \
                 VALUES ($1, $2, 'cancelled', 'operator', 3, 1, 'f') RETURNING id",
            )
            .bind(journey)
            .bind(USER)
            .fetch_one(&pool)
            .await
            .unwrap();
            breaks.push(id);
        }

        let policy = RetentionPolicy {
            past_travel_days: 548,
            stale_push_subscription_days: 0,
            inactive_account_days: 0,
            personal_token_idle_days: 90,
            regular_journey_days: 0,
        };
        let report = run_pass(&pool, policy, 365, 7, chrono::Utc::now()).await;
        assert!(report.failed.is_empty(), "{report:?}");
        assert!(report.expired_breaks >= Some(1), "{report:?}");
        let statuses: Vec<String> =
            sqlx::query_scalar("SELECT status FROM journey_breaks WHERE id = ANY($1) ORDER BY id")
                .bind(&breaks)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(statuses, ["expired", "open"]);

        sqlx::query(wipe).bind(USER).execute(&pool).await.unwrap();
        cleanup(&pool, USER).await;
    }
}
