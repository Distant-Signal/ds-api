//! `schedule-reference`: a sibling container in the `schedulefeed` Pod.
//! Once `schedule-ingest` has extracted a verified-stable delivery into
//! `storage_dir/<timestamp>/` (see
//! `docs/superpowers/specs/2026-09-03-schedule-feed-zip-delivery-correction.md`),
//! reads that delivery's `RJTTF*MCA.txt` (`TI` records) and `RJTTF*MSN.txt`
//! (`A` records) directly off the already-local, read-only-mounted PVC,
//! resolves a STANOX->CRS table and the other schedule products, and
//! writes them to Postgres (`sink`; until release B, ingest phase 5,
//! through `api`'s `/private` routes). See
//! docs/superpowers/specs/2026-09-01-schedule-ingest-stanox-crs-table-design.md.
//!
//! Two ways to run (docs/scheduled-jobs.md, "schedule-reference"): a loop
//! polling every `POLL_INTERVAL_SECS` (the Deployment), or, with
//! `RUN_ONCE=true`, one run of a Kubernetes `CronJob` ([`run_once`]). Either
//! way a cycle publishes only while it holds the run lock
//! (`ds_store::schedule::reference_signals::RunLock`).
//!
//! A once-mode run has two kinds, picked by `RUN_ONCE_MODE`
//! ([`OnceMode`]): `publish` (the default, [`run_once`]) and `check`
//! ([`run_check`]), a cheap pre-check that only says, by its exit status,
//! whether a delivery is waiting to be published (0: nothing new; 10,
//! [`DELIVERY_WAITING_EXIT`]: a delivery is waiting). It lists the
//! delivery directories and reads the marker and the `settled` signal; it
//! never opens a CIF file or builds the schedule index, so it runs in tens
//! of MiB, where a publish needs about 1.4 GiB. The chart can then request
//! the heavy run's memory only when there is something to publish
//! (ds-deploy's docs/scheduled-jobs.md, "schedule-reference", Capacity).

mod alf;
mod config;
mod discovery;
mod locations;
mod parser;
mod shutdown;
mod sink;
mod stanox_tiebreak;
mod unchanged;

use std::time::Duration;

use clap::Parser;
use config::Config;
use sink::{ChunkPart, DatedProduct, DbSink, LinePopulation, PublishSink, RunLockLost, SinkError};

/// A publish failure that must NOT be retried within this cycle -- see
/// [`publish_with_retry`] and [`SinkError::defers_final_chunk`].
/// Still an ordinary retryable failure for [`CycleOutcome`]: the next cycle
/// republishes the product.
#[derive(Debug)]
struct DeferToNextCycle(String);

impl std::fmt::Display for DeferToNextCycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (not retried within this cycle)", self.0)
    }
}

impl std::error::Error for DeferToNextCycle {}

/// What [`post_date_scoped_row_stream`] does when a date has no rows at all
/// (PL-14).
#[derive(Debug, Clone, Copy)]
enum EmptyPublish {
    /// Publish the empty date, so `api` deletes that date's previous rows.
    Clear(chrono::NaiveDate),
    /// Send nothing and fail with [`RefusedToClear`]: used when EVERY date of
    /// the publish window is empty, which is far more likely a broken
    /// delivery than a network with no trains for weeks.
    Refuse,
}

/// See [`EmptyPublish::Refuse`]. Recorded as a permanent failure for the
/// delivery: re-reading the same delivery finds the same nothing.
#[derive(Debug)]
struct RefusedToClear(String);

impl std::fmt::Display for RefusedToClear {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RefusedToClear {}

/// Builds the poll-cycle `tokio::time::Interval`, ticking every
/// `poll_interval` -- with `MissedTickBehavior::Delay` rather than the
/// default `Burst`.
///
/// `Burst` fires every missed tick back-to-back with zero gap once a cycle
/// overruns `poll_interval` (a slow PVC read, a slow publish) --
/// exactly when the dependency it's calling is already struggling, it
/// would pile up a burst of immediate follow-up cycles instead of
/// settling back into its normal cadence. `Delay` instead waits a fresh
/// `poll_interval` from whenever the overrun tick actually completes, so a
/// slow cycle degrades to a slower cadence, never a thundering-herd burst.
/// Same fix, same rationale, as `common::poller_loop`'s own
/// `poll_interval_with_delay_on_overrun`/`aggregator`'s own
/// `cycle_interval`/`enricher`'s own `ticking_interval`. Split into its
/// own function so the configuration is directly assertable in a unit
/// test via `Interval::missed_tick_behavior()`, since the missed-tick
/// BEHAVIOR itself (skipping ticks under a real overrun) isn't
/// practically observable without a slow, flaky, real-time test.
fn poll_interval(poll_interval_secs: u64) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(Duration::from_secs(poll_interval_secs));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// What `--print-config-defaults` prints (`ds_runtime::service_args`).
fn config_defaults() -> ds_runtime::service_args::ConfigDefaults {
    ds_runtime::service_args::ConfigDefaults::for_config::<Config>("schedule-reference")
        .postgres_pool(config::DB_POOL_SIZE)
        .env(
            ds_store::corpus::FALLBACK_ENV,
            Some(
                &ds_store::corpus::parse_fallback_flag(None)
                    .unwrap_or_default()
                    .to_string(),
            ),
        )
        .db_role(ds_store::schema::DbRole::ScheduleReference.key())
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    ds_runtime::service_args::exit_if_print_config_defaults(config_defaults);
    match run().await {
        // Not an error: a check run's answer (`run_check`), so it is not
        // logged as a fatal error.
        Ok(RunOutcome::DeliveryWaiting { delivery }) => {
            tracing::info!(
                delivery,
                exit_status = DELIVERY_WAITING_EXIT,
                "a delivery is waiting to be published; a publish run is needed"
            );
            std::process::ExitCode::from(DELIVERY_WAITING_EXIT)
        }
        result => ds_runtime::logging::exit_code(result.map(drop)),
    }
}

/// `RUN_ONCE_MODE`: which kind of once-mode run this is ([`OnceMode`]).
const RUN_ONCE_MODE_ENV: &str = "RUN_ONCE_MODE";

/// The exit status of a check run ([`run_check`]) that found a delivery
/// waiting to be published.
///
/// Chosen not to collide with any status the scheduled Jobs' pod failure
/// policy or the runtime gives a meaning to (ds-deploy's
/// docs/scheduled-jobs.md, "How a run behaves"): 1 (a transient failure,
/// retried), 2 (clap's usage error), 3 (`ExitStatus::REJECTED`, fails the
/// Job at once), 137 (OOM-killed) and 143 (SIGTERM, retried); nor with the
/// shell's 126/127 or the 128+signal range. It is still a non-zero exit,
/// so a pod whose main container exits 10 counts as failed: the check
/// `CronJob` must read the status itself (an init container that records it)
/// rather than let the Job's failure policy see it.
const DELIVERY_WAITING_EXIT: u8 = 10;

/// What a once-mode run does (`RUN_ONCE_MODE`, read only with
/// `RUN_ONCE=true`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnceMode {
    /// `publish`, or unset: publish the newest delivery if it is new
    /// ([`run_once`]).
    Publish,
    /// `check`: only say whether a delivery is waiting ([`run_check`]).
    Check,
}

impl OnceMode {
    /// `None` for the Deployment's loop (`once` false and no mode), else
    /// the mode. An unknown value, or a mode without `RUN_ONCE=true` (a
    /// loop that would ignore it), is a startup error.
    fn from_lookup(once: bool, value: Option<&str>) -> anyhow::Result<Option<Self>> {
        let mode = match value.map(str::trim) {
            None | Some("") => None,
            Some("publish") => Some(Self::Publish),
            Some("check") => Some(Self::Check),
            Some(other) => {
                anyhow::bail!("{RUN_ONCE_MODE_ENV} must be publish or check, not {other:?}")
            }
        };
        match (once, mode) {
            (false, None) => Ok(None),
            (false, Some(_)) => anyhow::bail!(
                "{RUN_ONCE_MODE_ENV} is only read in once mode; set RUN_ONCE=true or unset it"
            ),
            (true, mode) => Ok(Some(mode.unwrap_or(Self::Publish))),
        }
    }

    fn from_env(once: bool) -> anyhow::Result<Option<Self>> {
        let value = match std::env::var(RUN_ONCE_MODE_ENV) {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(err @ std::env::VarError::NotUnicode(_)) => {
                anyhow::bail!("{RUN_ONCE_MODE_ENV}: {err}")
            }
        };
        Self::from_lookup(once, value.as_deref())
    }
}

/// What [`run`] ended with, when it ended without an error: always
/// [`RunOutcome::Done`] except for a check run that found a delivery
/// waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RunOutcome {
    /// The loop stopped, a publish run finished, or a check run found
    /// nothing to publish: exit 0.
    Done,
    /// A check run found `delivery` waiting to be published: exit
    /// [`DELIVERY_WAITING_EXIT`].
    DeliveryWaiting { delivery: String },
}

async fn run() -> anyhow::Result<RunOutcome> {
    dotenvy::dotenv().ok();
    ds_runtime::logging::init("schedule-reference");
    // Before the first publish: each publish's freed peak goes back to the
    // kernel (`ds_runtime::heap`, [`ReleaseAfterPublish`]).
    ds_runtime::heap::pin_mmap_threshold();

    let config = Config::parse();
    config.validate()?;
    let once = common::poller_loop::RunOnce::from_env()?;
    let mode = OnceMode::from_env(once.is_some())?;
    if config.metrics.metrics_enabled {
        ds_runtime::metrics::install(config.metrics_port)?;
    }
    let progress = health_http::spawn_liveness(&config.health);
    tracing::info!("schedule-reference starting");
    let pool = connect_db(&config, &progress).await?;
    sink::db::register_metrics();
    let sink = DbSink::new(pool, &config.lines);
    match mode {
        Some(OnceMode::Check) => run_check(&sink, &config).await,
        Some(OnceMode::Publish) => run_once(&sink, &config).await.map(|()| RunOutcome::Done),
        None => run_with(&sink, &config, &progress)
            .await
            .map(|()| RunOutcome::Done),
    }
}

/// `pg_stat_activity.application_name` of the sink's pool.
const DB_APPLICATION_NAME: &str = "distant-signal-schedule-reference";

/// The sink's pool (ingest architecture plan 2a.3): waits for Postgres
/// (INF-5, like the other DB services), connects as `DATABASE_URL`'s role
/// with [`config::DB_POOL_SIZE`] connections, and passes the schema gate
/// (spec §12.2) before the first poll -- so a binary newer than the
/// database waits for its migration instead of publishing into an old
/// schema. The CORPUS fallback flag is read as the api reads it, so the
/// population's train summaries are derived the same way.
async fn connect_db(
    config: &Config,
    progress: &health_http::Progress,
) -> anyhow::Result<sqlx::PgPool> {
    let url = config.database_url()?;
    ds_store::corpus::init_fallback_from_env()?;
    let pool = ds_store::pool::PoolSettings::from_env(DB_APPLICATION_NAME, config::DB_POOL_SIZE)?
        .connect_until_ready(url, Some(progress))
        .await?;
    ds_store::pool::register_metrics();
    ds_store::schema::wait_for_schema(
        &pool,
        ds_store::schema::DbRole::ScheduleReference,
        Some(progress),
    )
    .await?;
    Ok(pool)
}

/// The service loop over whichever [`PublishSink`] `run` built: seed the
/// dedup marker, then one [`poll_once`] per interval, forever.
async fn run_with(
    sink: &impl PublishSink,
    config: &Config,
    progress: &health_http::Progress,
) -> anyhow::Result<()> {
    let mut interval = poll_interval(config.poll_interval_secs);
    let mut state = PublishState {
        // Waiting (with backoff) for the marker read is not a stall.
        last_processed_delivery: progress.idle(seed_and_report(sink, config)).await,
        settled: None,
        partial: None,
    };
    record_signal(
        sink,
        sink::Signal::Seeded,
        "",
        state.last_processed_delivery.as_deref(),
    )
    .await;
    if let Some(delivery) = &state.last_processed_delivery {
        tracing::info!(
            delivery = %delivery,
            "seeded last_processed_delivery from this service's OWN persisted publish-completion \
             marker; will not redundantly republish this delivery after a restart"
        );
    } else {
        tracing::info!(
            "no completed schedule-reference publish cycle recorded yet; will process the next delivery poll_once finds (first-run behavior)"
        );
    }

    // From here SIGTERM stops the loop between cycles (`shutdown.rs`);
    // before it, SIGTERM's default action still stops a waiting pod at once.
    let shutdown = shutdown::Shutdown::on_sigterm();

    while !shutdown.is_requested() {
        tokio::select! {
            biased;
            () = shutdown.requested() => break,
            _ = progress.idle(interval.tick()) => {}
        }
        let cycle_start = std::time::Instant::now();
        // The run lock, for this cycle only: a CronJob run alive at the
        // same time (the mode being switched, a manual Job) publishes
        // alone, and this cycle waits for the next interval.
        match sink.try_lock_run().await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    "another schedule-reference run holds the run lock; skipping this cycle"
                );
                progress.beat();
                continue;
            }
            Err(err) => {
                tracing::error!(error = ?err, "could not take the run lock; will retry next interval");
                progress.beat();
                continue;
            }
        }
        let result = poll_once(sink, config, &mut state).await.map(drop);
        sink.unlock_run().await;
        progress.beat();
        metrics::histogram!(ds_runtime::metrics::metric_name(
            "schedule_reference_cycle_duration_seconds"
        ))
        .record(cycle_start.elapsed().as_secs_f64());
        if let Err(err) = result {
            tracing::error!(error = ?err, "schedule-reference cycle failed; will retry next interval");
        }
    }
    tracing::info!("schedule-reference stopped between cycles on SIGTERM");
    Ok(())
}

/// How many times a once-mode run reads its completion marker before it
/// gives up and exits 1 (the Job retries): [`Config::startup_backoff`]
/// from 1 s, about a minute in all. The Deployment waits for it forever
/// instead ([`seed_last_processed_delivery`]).
const ONCE_SEED_ATTEMPTS: u32 = 7;

/// One publish run of the `CronJob` (`RUN_ONCE=true`, `RUN_ONCE_MODE` unset
/// or `publish`; ds-deploy's docs/scheduled-jobs.md,
/// "schedule-reference"). Exits:
///
/// - 0: another run holds the run lock; no complete delivery, or the newest
///   is already published (its completion marker) or settled; or this run
///   published every product and wrote the marker;
/// - 1 (the Job retries, then the next scheduled run): the marker could not
///   be read, or a product failed in a way a retry could fix. Nothing of
///   the delivery is remembered between runs (no in-memory resume), so the
///   next run republishes it in full; every product's publish is
///   idempotent (an upsert and prune, a full replace, or a per-date diff
///   publish under a new publish id);
/// - 3 (the Job fails without retrying): a product was refused as bad data
///   or its input can't be published (e.g. an ALF file with no links). The
///   delivery is recorded as settled, so later runs skip it until a newer
///   one lands, as the Deployment's in-memory marker does; its previous
///   rows stay.
async fn run_once(sink: &impl PublishSink, config: &Config) -> anyhow::Result<()> {
    if !sink.try_lock_run().await? {
        tracing::info!("another schedule-reference run holds the run lock; nothing to do");
        return Ok(());
    }
    let result = run_once_locked(sink, config).await;
    sink.unlock_run().await;
    result
}

/// [`run_once`]'s work, under the run lock.
async fn run_once_locked(sink: &impl PublishSink, config: &Config) -> anyhow::Result<()> {
    let mut state = once_state(sink, config).await?;
    let report = match poll_once(sink, config, &mut state).await {
        Ok(report) => report,
        Err(err) => {
            return Err(match sink::classify(&err) {
                common::ingest::FailureClass::Rejected => {
                    err.context(ds_runtime::logging::ExitStatus::REJECTED)
                }
                common::ingest::FailureClass::Transient => err,
            });
        }
    };
    match report {
        CycleReport::NothingNew => {
            tracing::info!("no new delivery to publish");
            Ok(())
        }
        CycleReport::Published { delivery } => {
            tracing::info!(delivery, "published every product of the delivery");
            Ok(())
        }
        CycleReport::Incomplete { delivery, failed } => Err(anyhow::anyhow!(
            "{} product(s) of delivery {delivery} failed to publish ({failed:?}); the next \
             attempt republishes the delivery in full",
            failed.len()
        )),
        CycleReport::Settled { delivery, failed } => {
            record_signal(sink, sink::Signal::Settled, "", Some(&delivery)).await;
            Err(anyhow::anyhow!(
                "{} product(s) of delivery {delivery} failed in a way this delivery can't fix \
                 ({failed:?}); later runs skip it until a newer delivery lands",
                failed.len()
            )
            .context(ds_runtime::logging::ExitStatus::REJECTED))
        }
    }
}

/// What a once-mode run starts from, under the run lock, the same for a
/// publish and a check run: the completion marker ([`seed_once`]), the
/// `seeded` signal recorded (`DistantSignalScheduleReferenceNotSeeded`
/// expects one an hour, so a check run must record it as a publish run
/// does), and the settled delivery.
async fn once_state(sink: &impl PublishSink, config: &Config) -> anyhow::Result<PublishState> {
    let last_processed_delivery = seed_once(sink, config).await?;
    record_signal(
        sink,
        sink::Signal::Seeded,
        "",
        last_processed_delivery.as_deref(),
    )
    .await;
    let settled = sink.settled_delivery().await?;
    Ok(PublishState {
        last_processed_delivery,
        settled,
        partial: None,
    })
}

/// A check run (`RUN_ONCE=true`, `RUN_ONCE_MODE=check`): would a publish
/// run started now publish anything? It makes the same decision
/// [`run_once`] does, through the same code ([`once_state`] and
/// [`delivery_to_publish`], which [`poll_once`] uses), so the two can't
/// disagree, and stops there: it lists `storage_dir`'s delivery
/// directories but never opens a CIF file, builds nothing and publishes
/// nothing. Its only writes are the `seeded` signal (as every run records
/// it) and the run lock's session.
///
/// Exits (the status is the answer, see [`DELIVERY_WAITING_EXIT`]):
///
/// - 0: nothing to publish: no complete delivery (none yet, or the newest
///   is still being extracted), or the newest is the one the marker names,
///   or the one an earlier run settled; or another run holds the run lock.
///   A held lock is a publish under way (it writes the marker when it
///   finishes, and a second publish would only find the lock held too) or
///   another check (which answers for itself), so there is nothing to start;
/// - 10 ([`DELIVERY_WAITING_EXIT`]): a delivery is waiting, so a publish
///   run should be started;
/// - 1: the marker or the settled delivery could not be read, or the
///   storage directory could not be listed (as for [`run_once`]).
///
/// The lock is released before the process exits, so a publish run the
/// result starts never finds it held by this check.
async fn run_check(sink: &impl PublishSink, config: &Config) -> anyhow::Result<RunOutcome> {
    if !sink.try_lock_run().await? {
        tracing::info!(
            "another schedule-reference run holds the run lock; no publish run is needed"
        );
        return Ok(RunOutcome::Done);
    }
    let result = run_check_locked(sink, config).await;
    sink.unlock_run().await;
    result
}

/// [`run_check`]'s work, under the run lock.
async fn run_check_locked(sink: &impl PublishSink, config: &Config) -> anyhow::Result<RunOutcome> {
    let state = once_state(sink, config).await?;
    Ok(match delivery_to_publish(config, &state)? {
        None => {
            tracing::info!("no new delivery to publish");
            RunOutcome::Done
        }
        // Logged by `main`, which exits with it.
        Some(delivery) => RunOutcome::DeliveryWaiting {
            delivery: delivery.dir_name,
        },
    })
}

/// The completion marker, read up to [`ONCE_SEED_ATTEMPTS`] times.
async fn seed_once(sink: &impl PublishSink, config: &Config) -> anyhow::Result<Option<String>> {
    let mut failures: u32 = 0;
    loop {
        match sink.last_completed_publish().await {
            Ok(delivery) => return Ok(delivery),
            Err(err) if failures + 1 < ONCE_SEED_ATTEMPTS => {
                let delay = config.startup_backoff.delay(failures);
                failures += 1;
                tracing::warn!(
                    error = ?err,
                    failed_attempts = failures,
                    retry_in = ?delay,
                    "could not read this service's own last completed publish; retrying"
                );
                tokio::time::sleep(delay).await;
            }
            Err(err) => {
                return Err(anyhow::Error::new(err).context(format!(
                    "could not read this service's own last completed publish after \
                     {ONCE_SEED_ATTEMPTS} attempts"
                )));
            }
        }
    }
}

/// Streams `path` line-by-line, keeping only lines starting with `prefix`
/// -- so the real 707MB `RJTTF<n>MCA.txt` is never held in memory whole,
/// only its ~12,085 `TI` lines (the `RJTTF<n>MSN.txt` file, at ~340KB
/// total, is small enough that this matters far less for it, but the same
/// function is reused for both for one consistent code path).
fn read_prefixed_lines(path: &std::path::Path, prefix: &str) -> anyhow::Result<String> {
    read_prefixed_lines_multi(path, &[prefix])
}

/// As `read_prefixed_lines`, but matching any of `prefixes` -- added for
/// Task 7's CIF `SCHEDULE` read (`BS`/`BX`/`LO`/`LI`/`CR`/`LT`), which
/// needs several record types kept, not just one. `read_prefixed_lines`
/// itself (the `TI`/`A` single-prefix reads) stays untouched as a thin
/// wrapper over this, so neither existing call site changes shape.
fn read_prefixed_lines_multi(path: &std::path::Path, prefixes: &[&str]) -> anyhow::Result<String> {
    use std::io::BufRead;
    let file = std::fs::File::open(path)?;
    let reader = std::io::BufReader::new(file);
    let mut out = String::new();
    for line in reader.lines() {
        let line = line?;
        if prefixes.iter().any(|prefix| line.starts_with(prefix)) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    Ok(out)
}

/// Builds the whole-network `ScheduleIndex` from the `MCA` file at `path`,
/// one line at a time, never holding the file's text in memory.
///
/// **Why (2026-09-26 production OOM).** This used to be
/// `read_prefixed_lines_multi(path, &["BS", "BX", "LO", "LI", "CR", "LT"])`
/// followed by `ScheduleIndex::from_text`, which kept ~700MB of schedule
/// text (plus `String` doubling slack) alive for the whole of
/// `publish_cif_derived_products` -- index build, every per-date publish and
/// all -- on top of the index itself. With the index at ~2.3GiB that put the
/// `reference` container over its 3Gi limit on every run.
///
/// Every line is fed to the parser unfiltered: it already ignores every
/// record type other than `BS`/`BX`/`LO`/`LI`/`LT` (`CR` included), so the old
/// prefix filter changed nothing but cost a copy. Line terminators are
/// stripped exactly as `BufRead::lines` did (`\n`, then one `\r`), and a
/// non-UTF-8 line is still an error for the whole read, as it was.
///
/// The same pass also collects the `AA` association records
/// ([`schedule_query::AssociationIndex`], DS-152), which the schedule
/// index ignores, so the file is still read once.
fn build_schedule_index_from_file(
    path: &std::path::Path,
) -> anyhow::Result<(
    schedule_query::ScheduleIndex,
    schedule_query::AssociationIndex,
)> {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut builder = schedule_query::ScheduleIndexBuilder::default();
    let mut associations = schedule_query::AssociationIndexBuilder::default();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.strip_suffix('\n').unwrap_or(&line);
        let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
        if trimmed.starts_with("AA") {
            associations.push_line(trimmed);
        } else {
            builder.push_line(trimmed);
        }
    }
    Ok((builder.finish(), associations.finish()))
}

/// Every product one delivery's publish cycle is responsible for, and what
/// happened to it -- the bookkeeping that decides whether
/// `last_processed_delivery` may advance.
///
/// **The bug this type exists to fix.** `last_processed_delivery` used to be
/// advanced immediately after the FIRST of seven publishes (`stanox_crs`),
/// before any of the other six ran. Each of those six logged
/// `"...; will retry next cycle"` on failure -- and none of them ever did:
/// the very next cycle saw `last_processed_delivery == delivery.dir_name`,
/// short-circuited on "no new delivery since last successful parse", and did
/// not try again until a genuinely NEW delivery directory appeared, roughly
/// 24 hours later. An `api` pod restarting mid-cycle, the client's 30s
/// `REQUEST_TIMEOUT` expiring on a large body, one Postgres deadlock or one
/// 413 was enough to lose a whole day of one (or several) products, with a
/// single `error!` line and a log message that actively asserted the
/// opposite.
///
/// So failures are now classified, because "retry the whole delivery next
/// cycle" is only the right answer for some of them:
///
/// * `retryable` -- a later attempt at the SAME delivery could plausibly
///   succeed: every HTTP publish failure (`api` unreachable or restarting, a
///   timeout, a 413, a deadlock), and a failure to read the delivery's own
///   files (a transient PVC/NFS blip). Each publish is first retried in place
///   (`publish_with_retry`); one that still fails holds
///   `last_processed_delivery` where it was, so the next cycle reprocesses
///   the delivery -- publishing only the products still missing (see
///   "Per-product completion" below; after a restart, all of them). That is
///   safe because every one of the seven publishes is
///   idempotent at the `api` end -- verified, not assumed: `upsert_stanox_crs`
///   and `upsert_tiploc_crs` are per-key `INSERT ... ON CONFLICT DO UPDATE`;
///   `upsert_fixed_links` is a whole-table `DELETE` + re-`INSERT` in one
///   transaction; `upsert_schedule_line_population` is a per-`(line_id,
///   service_date)` upsert; `upsert_schedule_network_departures` is a
///   per-`(crs, service_date)` upsert; and
///   `upsert_schedule_destination_departures`/
///   `upsert_schedule_calling_points_full` each converge their own
///   `service_date` to exactly the published set (a diff publish keyed by a
///   per-publish `publish_id`, see `post_date_scoped_rows_in_chunks`). None of them appends, none of them
///   increments, none of them has a side effect outside its own table -- so
///   re-publishing an already-successful product costs only the work, never
///   correctness.
/// * `permanent` -- a later attempt at the SAME delivery would fail
///   identically, because the input itself is the problem (this delivery's
///   ALF member parses to zero fixed links). Retrying that every 30 minutes
///   for a day would re-parse a 700MB+ file and rebuild ~1.7M+ rows over and
///   over to reach the same conclusion, so these are logged loudly and do
///   NOT hold the marker back.
///
/// A delivery with no ALF file at all is neither: it is a legitimate,
/// recorded state of that delivery (see `poll_once`'s own `warn!`), not a
/// failure of this cycle.
///
/// **Per-product completion (2026-09-26).** A retryable failure used to mean
/// "republish the WHOLE delivery next cycle", including every product that had
/// already published fine -- after that day's node reboot, an SSO outage failed
/// a handful of small products and the next cycle rebuilt the ~2.3GiB
/// `ScheduleIndex` and re-sent eight dates of both per-date products for them.
/// So the outcome now also carries the set of products (see [`product`]) this
/// delivery has published so far, seeded from the previous cycle's
/// [`PartialDelivery`]: a product already in it is skipped, and the set is
/// handed back to [`PublishState`] when the cycle cannot advance the marker.
/// The bar for advancing is unchanged -- every product must have published,
/// just not necessarily in the same cycle.
#[derive(Debug, Default)]
struct CycleOutcome {
    retryable_failures: Vec<String>,
    permanent_failures: Vec<String>,
    /// Products `api` refused as bad data (400/413/422) for this delivery,
    /// this cycle or an earlier one: counted in `permanent_failures` (so the
    /// in-memory marker may advance but the durable one is not written) and
    /// skipped by later cycles of the same delivery (DQ6/SCHED-1).
    rejected: std::collections::HashSet<String>,
    /// Every product key published for this delivery, this cycle or an
    /// earlier one in this process.
    published: std::collections::HashSet<String>,
    /// The products refused this cycle, each recorded as a
    /// `rejected` run signal once the cycle's publishes are done.
    newly_rejected: Vec<String>,
    /// The run lock's connection went ([`RunLockLost`]): the cycle publishes
    /// nothing more and [`poll_once`] fails, writing no marker.
    lock_lost: bool,
}

impl CycleOutcome {
    /// Starts a cycle for a delivery that has already published `published`
    /// and had `rejected` refused by `api` (see [`Self::rejected`]).
    fn resuming(
        published: std::collections::HashSet<String>,
        rejected: std::collections::HashSet<String>,
    ) -> Self {
        Self {
            published,
            permanent_failures: rejected.iter().cloned().collect(),
            rejected,
            ..Self::default()
        }
    }

    /// Whether this cycle can skip `product`: it was already published for
    /// this delivery, or `api` already rejected it (retrying the same data
    /// would be rejected the same way).
    fn is_published(&self, product: &str) -> bool {
        self.published.contains(product) || self.rejected.contains(product)
    }

    /// Records a failed publish of `product`, classified (DQ6/SCHED-1 of the
    /// 2026-09-27 review): a 400/413/422 from `api` is a rejection of the
    /// data itself, permanent for this delivery (see [`Self::rejected`]);
    /// anything else (a timeout, 5xx, 409, auth failure, connection error)
    /// is retryable.
    fn failed(&mut self, product: impl Into<String>, err: &anyhow::Error) {
        let product = product.into();
        if err.downcast_ref::<RunLockLost>().is_some() {
            // Not the product's fault, so neither retryable nor permanent
            // against it: the run stops, and the next one starts over.
            tracing::error!(error = %err, product, "stopping: the run lock is gone");
            self.lock_lost = true;
            return;
        }
        if err.downcast_ref::<RefusedToClear>().is_some() {
            tracing::error!(error = %err, product, "refusing to clear this product's date");
            self.permanent(product);
            return;
        }
        match sink::classify(err) {
            common::ingest::FailureClass::Rejected => {
                tracing::error!(
                    error = ?err,
                    product,
                    "this product's data was refused; NOT retrying it for this delivery, and \
                     the durable completion marker will not be written"
                );
                telemetry::record(&product, telemetry::REJECTED);
                self.permanent_failures.push(product.clone());
                self.newly_rejected.push(product.clone());
                self.rejected.insert(product);
            }
            common::ingest::FailureClass::Transient => {
                tracing::error!(
                    error = ?err,
                    product,
                    "failed to publish this product after retrying; it will be retried next cycle"
                );
                self.retryable(product);
            }
        }
    }

    /// Checks the run lock ahead of a publish step that has no
    /// [`publish_with_retry`] of its own: `false` (and the cycle is marked
    /// lost) once its connection has gone. Sticky, so a lost lock is not
    /// asked about again.
    async fn run_lock_held(&mut self, sink: &impl PublishSink) -> bool {
        if !self.lock_lost && sink.ensure_run_lock_held().await.is_err() {
            tracing::error!("stopping: the run lock is gone");
            self.lock_lost = true;
        }
        !self.lock_lost
    }

    /// Records a successful publish of `product`.
    fn succeeded(&mut self, product: impl Into<String>) {
        let product = product.into();
        telemetry::record(&product, telemetry::PUBLISHED);
        self.published.insert(product);
    }

    /// Records a failure a later attempt at the same delivery could fix --
    /// the classification that holds `last_processed_delivery` back.
    fn retryable(&mut self, product: impl Into<String>) {
        let product = product.into();
        telemetry::record(&product, telemetry::RETRYABLE);
        self.retryable_failures.push(product);
    }

    /// Records a failure that is deterministic in this delivery's own input
    /// -- logged, but never worth reprocessing the delivery for.
    fn permanent(&mut self, product: impl Into<String>) {
        let product = product.into();
        telemetry::record(&product, telemetry::PERMANENT);
        self.permanent_failures.push(product);
    }

    /// Whether this delivery may be marked processed. Deliberately keyed on
    /// `retryable_failures` alone -- see this type's own doc comment.
    fn may_advance_marker(&self) -> bool {
        self.retryable_failures.is_empty()
    }

    /// Whether every single product published, with nothing logged against
    /// it -- the only state that justifies writing the DURABLE completion
    /// marker (`POST /private/schedule-reference-publishes`), as opposed to
    /// merely advancing this process's in-memory marker.
    ///
    /// The two are not the same bar, on purpose. A permanent failure means
    /// this process should stop re-attempting the delivery (so the in-memory
    /// marker advances), but it must NOT claim in `api`'s durable record that
    /// the delivery published completely -- that record is the one piece of
    /// after-the-fact evidence anyone has, and a restart genuinely should
    /// re-attempt a delivery whose last cycle did not fully publish.
    fn fully_published(&self) -> bool {
        self.retryable_failures.is_empty() && self.permanent_failures.is_empty()
    }
}

/// This service's own metrics beyond the cycle-duration histogram (SCHED-2
/// of the 2026-09-27 review): a counter of every product publish by outcome,
/// and the delivery timestamp of the last fully published delivery, which
/// the chart's staleness alert reads.
mod telemetry {
    /// `schedule_reference_publishes_total{product, outcome}`: one per
    /// product publish attempt that [`super::CycleOutcome`] recorded (after
    /// in-cycle retries). `product` is the product's kind, never its date or
    /// line, so the label set stays small.
    pub(crate) const PUBLISHES_METRIC: &str = "schedule_reference_publishes_total";
    /// Unix seconds of the delivery (its directory's timestamp name) whose
    /// every product last published, seeded at startup from `api`'s durable
    /// marker. A healthy pipeline moves it forward about once a day.
    pub(crate) const LAST_PUBLISHED_DELIVERY_METRIC: &str =
        "schedule_reference_last_published_delivery_timestamp_seconds";

    /// Resident set size (`VmRSS`, bytes) right after the last publish cycle
    /// ended and released its freed heap ([`super::ReleaseAfterPublish`]).
    /// Should sit near the idle baseline (tens of MiB), not the publish peak.
    pub(crate) const POST_PUBLISH_RSS_METRIC: &str =
        "schedule_reference_post_publish_resident_memory_bytes";

    pub(crate) const PUBLISHED: &str = "published";
    pub(crate) const RETRYABLE: &str = "retryable";
    pub(crate) const PERMANENT: &str = "permanent";
    /// `api` refused the data itself (400/413/422): permanent for this
    /// delivery (DQ6/SCHED-1).
    pub(crate) const REJECTED: &str = "rejected";
    const OUTCOMES: [&str; 4] = [PUBLISHED, RETRYABLE, PERMANENT, REJECTED];

    /// Every `product` label value [`product_kind`] can return.
    const PRODUCT_KINDS: [&str; 11] = [
        "stanox_crs",
        "tiploc_crs",
        "tiploc_locations",
        "fixed_links",
        "schedule_line_population",
        "schedule_network_departures",
        "schedule_destination_departures",
        "schedule_calling_points_full",
        "schedule_services",
        "all_cif_derived",
        "other",
    ];

    /// The label for a product key: its kind, the part before any `/`
    /// (a date, a line) or ` (` (a note on why it failed).
    pub(crate) fn product_kind(key: &str) -> &'static str {
        if key.starts_with("all CIF-derived") {
            return "all_cif_derived";
        }
        let kind = key.split(['/', ' ']).next().unwrap_or(key);
        PRODUCT_KINDS
            .iter()
            .find(|known| **known == kind)
            .copied()
            .unwrap_or("other")
    }

    pub(crate) fn record(product: &str, outcome: &'static str) {
        metrics::counter!(
            ds_runtime::metrics::metric_name(PUBLISHES_METRIC),
            "product" => product_kind(product),
            "outcome" => outcome
        )
        .increment(1);
    }

    /// Registers every `(product, outcome)` series at 0, so an alert's
    /// `increase()` sees the first failure of a kind.
    pub(crate) fn register() {
        for product in PRODUCT_KINDS {
            for outcome in OUTCOMES {
                metrics::counter!(
                    ds_runtime::metrics::metric_name(PUBLISHES_METRIC),
                    "product" => product,
                    "outcome" => outcome
                )
                .increment(0);
            }
        }
    }

    /// A delivery directory name (`YYYYMMDDTHHMMSSZ`, schedule-ingest's
    /// `delivery_dir_name`) as Unix seconds; the ingest-writer's
    /// `..._recorded_published_delivery_timestamp_seconds` reads it the
    /// same way.
    pub(crate) fn delivery_timestamp(dir_name: &str) -> Option<i64> {
        ds_store::schedule::reference_signals::delivery_timestamp(dir_name)
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "metric gauges take f64, and a process's RSS stays far below 2^52 bytes"
    )]
    pub(crate) fn set_post_publish_rss(bytes: u64) {
        metrics::gauge!(ds_runtime::metrics::metric_name(POST_PUBLISH_RSS_METRIC))
            .set(bytes as f64);
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "metric gauges take f64, and these counts and timestamps stay far below 2^52"
    )]
    pub(crate) fn set_last_published_delivery(dir_name: &str) {
        if let Some(at) = delivery_timestamp(dir_name) {
            metrics::gauge!(ds_runtime::metrics::metric_name(
                LAST_PUBLISHED_DELIVERY_METRIC
            ))
            .set(at as f64);
        } else {
            tracing::warn!(
                delivery = dir_name,
                "delivery directory name is not a timestamp; last-published gauge not updated"
            );
        }
    }
}

/// The stable keys a delivery's products are tracked under in
/// [`CycleOutcome::published`]. Per-date products carry their date, and the
/// per-line population its line and date, because each of those is its own
/// independent publish: one date failing says nothing about the others.
mod product {
    pub(crate) const STANOX_CRS: &str = "stanox_crs";
    pub(crate) const TIPLOC_CRS: &str = "tiploc_crs";
    pub(crate) const TIPLOC_LOCATIONS: &str = "tiploc_locations";
    pub(crate) const FIXED_LINKS: &str = "fixed_links";

    pub(crate) fn line_population(line_id: &str, date: chrono::NaiveDate) -> String {
        format!("schedule_line_population/{line_id}/{date}")
    }

    pub(crate) fn network_departures(date: chrono::NaiveDate) -> String {
        format!("schedule_network_departures/{date}")
    }

    pub(crate) fn destination_departures(date: chrono::NaiveDate) -> String {
        format!("schedule_destination_departures/{date}")
    }

    pub(crate) fn calling_points_full(date: chrono::NaiveDate) -> String {
        format!("schedule_calling_points_full/{date}")
    }

    pub(crate) fn services(date: chrono::NaiveDate) -> String {
        format!("schedule_services/{date}")
    }
}

/// What this process knows about its own publishing progress, carried from
/// one `poll_once` to the next.
#[derive(Debug, Default)]
struct PublishState {
    /// The delivery whose publish cycle is finished (seeded at startup from
    /// `api`'s durable marker, see `seed_last_processed_delivery`).
    last_processed_delivery: Option<String>,
    /// Once mode only: the delivery an earlier run settled (a failure the
    /// same delivery can't fix, [`CycleReport::Settled`]), skipped like
    /// `last_processed_delivery` until a newer one lands. The Deployment
    /// keeps that in `last_processed_delivery`, in memory.
    settled: Option<String>,
    /// A delivery that has been partly published: the products listed here
    /// went through, at least one other did not. The next cycle for the same
    /// delivery publishes only what is missing. In memory only, on purpose:
    /// a restart republishes the whole delivery (the diff publish makes an
    /// unchanged date cheap on the `api` side), which avoids a schema change
    /// for what is a within-process optimisation.
    partial: Option<PartialDelivery>,
}

#[derive(Debug)]
struct PartialDelivery {
    delivery: String,
    published: std::collections::HashSet<String>,
    /// See [`CycleOutcome::rejected`].
    rejected: std::collections::HashSet<String>,
}

/// Retries one product's publish in place, up to `retry.attempts` times with
/// jittered exponential backoff, before handing its last error back for the
/// caller to record on [`CycleOutcome`].
///
/// `attempt` is called afresh for every try, so it must rebuild whatever it
/// sends: for the chunked per-date products that means a new row iterator and,
/// inside [`post_date_scoped_row_stream`], a new `publish_id` -- a retry is a
/// brand-new diff publish whose first chunk makes `api` discard whatever the
/// abandoned attempt had staged, never a continuation of it.
///
/// A [`DeferToNextCycle`] error is returned at once, without retrying, and so
/// is [`RunLockLost`] (checked before every attempt, see
/// [`PublishSink::ensure_run_lock_held`]). And
/// attempts never overlap: each is awaited to completion (a timed-out
/// request is dropped, i.e. its connection closed) before the next starts --
/// what can still be in flight is the SERVER's work for a timed-out final
/// chunk, which is exactly the case `DeferToNextCycle` covers.
async fn publish_with_retry(
    sink: &impl PublishSink,
    retry: &config::PublishRetry,
    product: &str,
    mut attempt: impl AsyncFnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut tries: u32 = 0;
    loop {
        // Before every attempt, the first and each retry: a lost lock
        // stops the product here, never publishing beside another run.
        sink.ensure_run_lock_held()
            .await
            .map_err(anyhow::Error::new)?;
        match attempt().await {
            Ok(()) => {
                if tries > 0 {
                    tracing::info!(product, attempts = tries + 1, "published after retrying");
                }
                return Ok(());
            }
            Err(err) if err.downcast_ref::<RunLockLost>().is_some() => return Err(err),
            Err(err) if err.downcast_ref::<DeferToNextCycle>().is_some() => {
                tracing::warn!(
                    error = ?err,
                    product,
                    attempt = tries + 1,
                    "publish's final chunk failed in a way that suggests its delete is still \
                     running; not retrying within this cycle"
                );
                return Err(err);
            }
            Err(err) if sink::classify(&err) == common::ingest::FailureClass::Rejected => {
                // DQ6/SCHED-1: the data itself was refused; the same request
                // is refused the same way however often it is sent.
                return Err(err);
            }
            Err(err) if tries + 1 < retry.attempts => {
                let delay = retry.backoff.delay(tries);
                tracing::warn!(
                    error = ?err,
                    product,
                    attempt = tries + 1,
                    max_attempts = retry.attempts,
                    retry_in = ?delay,
                    "publish failed; retrying within this cycle"
                );
                tokio::time::sleep(delay).await;
                tries += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// What one [`poll_once`] did, for a once-mode run's exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CycleReport {
    /// No complete delivery, or the newest is already published (or
    /// settled): nothing read or written.
    NothingNew,
    /// Every product of `delivery` published, and the marker written.
    Published { delivery: String },
    /// At least one product failed in a way a retry could fix: the
    /// delivery stays unprocessed.
    Incomplete {
        delivery: String,
        failed: Vec<String>,
    },
    /// Everything retryable went through, but at least one product failed
    /// in a way the same delivery can't fix (refused as bad data, or an
    /// input this service refuses to publish).
    Settled {
        delivery: String,
        failed: Vec<String>,
    },
}

/// Scans for the most recent complete delivery, skips if unchanged since
/// `last_processed_delivery` (or once mode's `settled`), else
/// reads+parses+POSTs every product it derives from that delivery, and only
/// then advances `last_processed_delivery` -- see [`CycleOutcome`] for why
/// "only then" is load-bearing and which failures hold it back.
#[expect(
    clippy::too_many_lines,
    reason = "long but linear; splitting it would scatter its shared state across helpers"
)]
async fn poll_once(
    sink: &impl PublishSink,
    config: &Config,
    state: &mut PublishState,
) -> anyhow::Result<CycleReport> {
    let Some(delivery) = delivery_to_publish(config, state)? else {
        return Ok(CycleReport::NothingNew);
    };

    // Declared before everything the cycle builds, so it drops after all of
    // it, on every return path.
    let _release = ReleaseAfterPublish;

    let ti_text = read_prefixed_lines(&delivery.mca_path, "TI")?;
    let a_text = read_prefixed_lines(&delivery.msn_path, "A")?;

    let ti_records = parser::parse_ti_lines(&ti_text);
    let msn_crs = parser::parse_msn_a_lines(&a_text);
    let msn_change_time = parser::parse_msn_change_time_by_tiploc(&a_text);
    let rows = parser::resolve(&ti_records, &msn_crs, &msn_change_time);
    let tiploc_rows = parser::resolve_tiploc_crs(&ti_records, &msn_crs, &msn_change_time);

    tracing::info!(
        delivery = %delivery.dir_name,
        ti_records = ti_records.len(),
        resolved = rows.len(),
        "parsed stanox/crs table from delivery"
    );

    // `common::StanoxCrsRecord::source_sequence` predates this crate's own
    // zip/mtime-delivery rework and is shared with `crates/trust-consumer`
    // -- out of this fix's scope to retype. Best-effort only: the embedded
    // number in the MCA filename (e.g. the `942` in `RJTTF942MCA.txt`) is
    // NOT relied on to decide which delivery is newest (see `discovery.rs`
    // and this repo's 2026-09-03 correction note) -- it's used here purely
    // as informational provenance for this one downstream table, falling
    // back to `0` if the filename doesn't carry a parseable number.
    let source_sequence = embedded_sequence_number(&delivery.mca_path).unwrap_or(0);

    let records: Vec<common::StanoxCrsRecord> = rows
        .into_iter()
        .map(|row| common::StanoxCrsRecord {
            stanox: row.stanox,
            crs: row.crs,
            tiploc: row.tiploc,
            station_name: row.station_name,
            source_sequence,
            change_time_minutes: row.change_time_minutes,
        })
        .collect();

    // Resume a partly published delivery; a newer delivery supersedes it.
    let mut outcome = match state.partial.take() {
        Some(partial) if partial.delivery == delivery.dir_name => {
            tracing::info!(
                delivery = %delivery.dir_name,
                already_published = partial.published.len(),
                "resuming a partly published delivery: only the products that failed last cycle \
                 are published this cycle"
            );
            CycleOutcome::resuming(partial.published, partial.rejected)
        }
        _ => CycleOutcome::default(),
    };

    // No longer `?`. A failed `stanox_crs` POST used to abort the whole
    // cycle, which meant one transient failure on this ONE route also
    // withheld the other six products that had nothing wrong with them. It
    // is now recorded like every other publish: the remaining six still get
    // their chance this cycle, and the unadvanced marker is what guarantees
    // this one is retried on the next.
    if !outcome.is_published(product::STANOX_CRS) && !outcome.lock_lost {
        match publish_with_retry(
            sink,
            &config.publish_retry,
            product::STANOX_CRS,
            async || Ok(sink.stanox_crs(&records).await?),
        )
        .await
        {
            Ok(()) => outcome.succeeded(product::STANOX_CRS),
            Err(err) => outcome.failed(product::STANOX_CRS, &err),
        }
    }

    // `tiploc_crs` (Task 4 of
    // docs/superpowers/plans/2026-09-24-tiploc-crs-crosswalk-plan.md) is a
    // strict superset of `stanox_crs` used for defense-in-depth. Like every
    // other publish in this cycle it is log-and-continue (a failure here
    // must not stop the publishes below it from being attempted), but --
    // unlike before this fix -- "continue" no longer means "and never try
    // again": the failure is recorded on `outcome`, which is what actually
    // makes the next cycle retry it.
    let tiploc_crs_records: Vec<common::TiplocCrsRecord> = tiploc_rows
        .into_iter()
        .map(|row| common::TiplocCrsRecord {
            tiploc: row.tiploc,
            crs: row.crs,
            station_name: row.station_name,
            stanox: row.stanox,
            source_sequence,
            change_time_minutes: row.change_time_minutes,
        })
        .collect();

    if !outcome.is_published(product::TIPLOC_CRS) && !outcome.lock_lost {
        match publish_with_retry(
            sink,
            &config.publish_retry,
            product::TIPLOC_CRS,
            async || Ok(sink.tiploc_crs(&tiploc_crs_records).await?),
        )
        .await
        {
            Ok(()) => outcome.succeeded(product::TIPLOC_CRS),
            Err(err) => outcome.failed(product::TIPLOC_CRS, &err),
        }
    }

    if !outcome.is_published(product::TIPLOC_LOCATIONS) && !outcome.lock_lost {
        publish_tiploc_locations(
            sink,
            config,
            &delivery.mca_path,
            &ti_records,
            &a_text,
            source_sequence,
            &mut outcome,
        )
        .await;
    }

    if outcome.lock_lost {
        // Stopping: the check below returns.
    } else if outcome.is_published(product::FIXED_LINKS) {
        tracing::debug!("fixed links already published for this delivery; skipping");
    } else if let Some(alf_path) = &delivery.alf_path {
        publish_fixed_links(sink, config, alf_path, source_sequence, &mut outcome).await;
    } else {
        tracing::warn!(
            delivery = %delivery.dir_name,
            "this delivery has no ALF file; fixed-links data was not refreshed this cycle \
             (previous cycle's rows, if any, remain in place)"
        );
    }

    // A run that lost its lock builds nothing more (the CIF index is the
    // cycle's biggest allocation) and publishes nothing more.
    if outcome.run_lock_held(sink).await {
        publish_cif_derived_products(
            sink,
            config,
            &delivery.mca_path,
            &records,
            &tiploc_crs_records,
            unchanged::SkipMode::of(config, state.last_processed_delivery.as_deref()),
            &mut outcome,
        )
        .await;
    }
    if outcome.lock_lost {
        // The partial state is dropped (it was taken above): products
        // published under a lock that was lost mid-run are republished.
        return Err(anyhow::Error::new(RunLockLost).context(format!(
            "delivery {} stopped before it finished publishing",
            delivery.dir_name
        )));
    }

    // In Postgres too, for the alert when this is a CronJob run (DS-241).
    for product in std::mem::take(&mut outcome.newly_rejected) {
        record_signal(
            sink,
            sink::Signal::Rejected,
            telemetry::product_kind(&product),
            Some(&delivery.dir_name),
        )
        .await;
    }

    if !outcome.may_advance_marker() {
        // The marker stays exactly where it was, so the NEXT cycle sees this
        // delivery as unprocessed -- and, via `state.partial`, republishes
        // only the products that have not gone through yet.
        tracing::error!(
            delivery = %delivery.dir_name,
            failed_products = ?outcome.retryable_failures,
            permanently_failed_products = ?outcome.permanent_failures,
            published_products = outcome.published.len(),
            "not marking this delivery as processed: at least one product failed to publish \
             after retrying; the next cycle republishes only the products that failed"
        );
        let failed = outcome.retryable_failures.clone();
        state.partial = Some(PartialDelivery {
            delivery: delivery.dir_name.clone(),
            published: outcome.published,
            rejected: outcome.rejected,
        });
        return Ok(CycleReport::Incomplete {
            delivery: delivery.dir_name,
            failed,
        });
    }

    if !outcome.permanent_failures.is_empty() {
        tracing::error!(
            delivery = %delivery.dir_name,
            permanently_failed_products = ?outcome.permanent_failures,
            "marking this delivery as processed despite a product failing in a way that \
             reprocessing the SAME delivery cannot fix -- that product's previous rows, if any, \
             remain in place until the next delivery lands; the durable completion marker is \
             deliberately NOT written, so a restart still re-attempts this delivery"
        );
    }

    state.last_processed_delivery = Some(delivery.dir_name.clone());

    if outcome.fully_published() {
        // The marker is a publish step too: not under a lost lock.
        if !outcome.run_lock_held(sink).await {
            return Err(anyhow::Error::new(RunLockLost).context(format!(
                "delivery {} published, but its completion marker was not written",
                delivery.dir_name
            )));
        }
        telemetry::set_last_published_delivery(&delivery.dir_name);
        record_completed_publish(sink, &delivery.dir_name).await;
        return Ok(CycleReport::Published {
            delivery: delivery.dir_name,
        });
    }

    Ok(CycleReport::Settled {
        delivery: delivery.dir_name,
        failed: outcome.permanent_failures,
    })
}

/// The delivery a cycle would publish now, if any: the newest complete one
/// on the PVC ([`discovery::latest_complete_delivery`]), unless it is the
/// one `state` says is processed (the marker) or settled, or older than
/// the marker (the marker is ahead of the PVC: the newer directory is gone,
/// and publishing the older delivery would replace newer reference data with
/// older). Delivery directory names are UTC timestamps, so they order as
/// strings, as [`discovery::latest_complete_delivery`] already relies on.
/// The one rule [`poll_once`] and a check run ([`run_check`]) share; it lists
/// directories and opens none of the delivery's files.
fn delivery_to_publish(
    config: &Config,
    state: &PublishState,
) -> anyhow::Result<Option<discovery::CompleteDelivery>> {
    let Some(delivery) = discovery::latest_complete_delivery(&config.storage_dir)? else {
        tracing::debug!("no complete MCA+MSN delivery directory found yet");
        return Ok(None);
    };
    if Some(&delivery.dir_name) == state.last_processed_delivery.as_ref() {
        tracing::debug!(
            delivery = %delivery.dir_name,
            "no new delivery since last successful parse; nothing to do"
        );
        return Ok(None);
    }
    if let Some(processed) = state
        .last_processed_delivery
        .as_deref()
        .filter(|processed| delivery.dir_name.as_str() < *processed)
    {
        tracing::warn!(
            delivery = %delivery.dir_name,
            processed,
            "the newest complete delivery on the PVC is older than the last published one; \
             not republishing older data (clear the completion marker to force it)"
        );
        return Ok(None);
    }
    if Some(&delivery.dir_name) == state.settled.as_ref() {
        tracing::info!(
            delivery = %delivery.dir_name,
            "this delivery was settled by an earlier run (a failure it can't fix); waiting for \
             a newer one"
        );
        return Ok(None);
    }
    Ok(Some(delivery))
}

/// Records a run signal, best effort: a failure is logged, never fails the
/// cycle (the signal only feeds an alert).
async fn record_signal(
    sink: &impl PublishSink,
    signal: sink::Signal,
    product: &str,
    delivery: Option<&str>,
) {
    if let Err(err) = sink.record_signal(signal, product, delivery).await {
        tracing::warn!(
            error = ?err,
            kind = signal.kind(),
            product,
            "could not record a run signal; its alert can't see it"
        );
    }
}

/// Hands a publish cycle's freed heap back to the kernel when dropped, and
/// reports the resident size left behind.
///
/// **Why (2026-10-14).** Between nightly publishes the `reference` container
/// sat at ~1.3GiB RSS until its next restart, against ~8MiB before the first
/// publish: the `ScheduleIndex`, the per-date row chunks and the crosswalks
/// were all freed when the cycle ended, but glibc kept the pages (see
/// `ds_runtime::heap`). The cycle runs on the main thread (`main`'s `block_on`),
/// so nearly all of it is the main arena, which glibc only shrinks from the
/// top on its own. `malloc_trim(0)` here, with the mmap threshold pinned at
/// startup, returns it. Measured with `publish_memory_harness` on a
/// production-shaped synthetic delivery (peak ~1.2GiB either way): RSS after
/// the cycle went from 1149MiB to 42MiB with the harness's thread arena, and
/// to 11MiB with `MALLOC_ARENA_MAX=1` (the main arena only, closest to
/// prod's main-thread cycle), against 7-8MiB before the cycle.
///
/// Logs the RSS (`VmRSS`) and the process's peak (`VmHWM`) after the release,
/// and sets [`telemetry::POST_PUBLISH_RSS_METRIC`], so the drop back to
/// baseline is visible in prod.
struct ReleaseAfterPublish;

impl Drop for ReleaseAfterPublish {
    fn drop(&mut self) {
        ds_runtime::heap::release_freed_memory();
        let rss = ds_runtime::heap::resident_set_bytes();
        tracing::info!(
            rss_mib = rss.map(|bytes| bytes / (1024 * 1024)),
            peak_rss_mib =
                ds_runtime::heap::peak_resident_set_bytes().map(|bytes| bytes / (1024 * 1024)),
            "publish cycle finished; returned its freed heap to the kernel"
        );
        if let Some(rss) = rss {
            telemetry::set_post_publish_rss(rss);
        }
    }
}

/// Writes this service's OWN durable "delivery fully published" marker, the
/// one `seed_last_processed_delivery` reads back on the next start.
///
/// Best-effort, and deliberately so: if this POST fails, the in-memory
/// `last_processed_delivery` has already advanced (this process knows what it
/// published), so nothing is republished now; the only consequence is that a
/// restart before the next delivery republishes a delivery that was already
/// complete. Wasteful for one cycle, never data loss. Failing
/// the cycle over it would be strictly worse: it would turn a bookkeeping
/// blip into a retry of a publish that already succeeded.
async fn record_completed_publish(sink: &impl PublishSink, delivery: &str) {
    match sink.record_completed_publish(delivery).await {
        Ok(()) => tracing::info!(
            delivery = %delivery,
            "recorded this delivery's completed publish cycle; a restart will not \
             redundantly republish it"
        ),
        Err(err) => tracing::warn!(
            error = ?err,
            delivery = %delivery,
            "could not record this delivery's completed publish cycle; this process will \
             still not republish it, but a restart before the next delivery will (wasteful, not \
             incorrect)"
        ),
    }
}

/// Builds and POSTs `tiploc_locations` (see [`locations`]): a name, a
/// location type and, for a bus stop or ferry terminal, a parent station
/// for every `TI` record. Needs one streamed pass over the `MCA` file for
/// the per-TIPLOC service-mode tally; a failed read is retryable, like an
/// unreadable ALF file. An empty result (no `TI` records at all) is never
/// sent: the route replaces the whole table, so it would wipe it.
async fn publish_tiploc_locations(
    sink: &impl PublishSink,
    config: &Config,
    mca_path: &std::path::Path,
    ti_records: &[parser::TiRecord],
    msn_text: &str,
    source_sequence: i32,
    outcome: &mut CycleOutcome,
) {
    let tally = match locations::ModeTally::from_mca(mca_path) {
        Ok(tally) => tally,
        Err(err) => {
            tracing::error!(error = ?err, path = ?mca_path, "failed to read the MCA file for the tiploc_locations mode tally");
            outcome.retryable("tiploc_locations (MCA read failed)");
            return;
        }
    };
    let records = locations::build_location_records(
        ti_records,
        &locations::parse_msn_records(msn_text),
        &tally,
        &locations::checked_in_curated_parents(),
        source_sequence,
    );
    if records.is_empty() {
        tracing::error!("no TI records to publish as tiploc_locations; leaving the previous rows");
        outcome.permanent("tiploc_locations (no TI records)");
        return;
    }
    let road_or_water = records
        .iter()
        .filter(|r| r.location_type.is_road_or_water())
        .count();
    let parented = records
        .iter()
        .filter(|r| r.location_type.is_road_or_water() && r.parent_crs.is_some())
        .count();
    tracing::info!(
        count = records.len(),
        road_or_water,
        parented,
        "built tiploc_locations"
    );
    match publish_with_retry(
        sink,
        &config.publish_retry,
        product::TIPLOC_LOCATIONS,
        async || Ok(sink.tiploc_locations(&records).await?),
    )
    .await
    {
        Ok(()) => outcome.succeeded(product::TIPLOC_LOCATIONS),
        Err(err) => outcome.failed(product::TIPLOC_LOCATIONS, &err),
    }
}

/// Reads and parses `alf_path`'s already-local, read-only-mounted ALF
/// member, and POSTs the result as one full-replace batch (see
/// `queries::upsert_fixed_links`'s own doc comment). Best-effort: a read or
/// parse failure here logs and returns, exactly like every other
/// `publish_*` function's own log-and-continue posture (`main.rs`'s
/// existing convention throughout) -- it never propagates as a hard
/// `poll_once` failure, since fixed-links data degrading for one cycle
/// must never take down the STANOX/CRS or schedule-population publishes
/// that already succeeded this same cycle.
///
/// Also guards a THIRD failure shape, distinct from an unreadable file
/// (handled above) or an absent ALF file entirely (guarded by this
/// function's caller in `poll_once`, which simply never calls this function
/// when `delivery.alf_path` is `None`): a file that reads fine but parses to
/// zero links (`alf::parse_alf_lines` returns an empty `Vec` -- a zero-byte,
/// truncated, or format-changed ALF member). Without this guard, an empty
/// batch would flow straight through to `post_batch` and `api`'s
/// `upsert_fixed_links` (a full `DELETE` + zero `INSERT`s) would wipe the
/// table. So a zero-parsed batch is logged at `error` and this cycle's
/// publish is skipped entirely, leaving the previous cycle's rows in place --
/// the same "leave the old rows rather than delete them with nothing to
/// replace them" posture the absent-file case above already gets, just
/// extended to cover this distinct, file-present-but-empty shape too. It is
/// recorded as a [`CycleOutcome::permanent`] failure, not a retryable one:
/// re-reading the same unchanged file on the same unchanged delivery would
/// parse to zero links again, so holding the whole delivery back for it would
/// only re-run a 700MB+ parse every 30 minutes to reach the same answer.
///
/// An ALF *read* failure, by contrast, is recorded as
/// [`CycleOutcome::retryable`] -- a PVC/NFS read can fail transiently and
/// succeed on the next attempt, and this product going stale for a whole day
/// over one such blip is exactly the failure class this file's 2026-09-25
/// rework exists to close.
async fn publish_fixed_links(
    sink: &impl PublishSink,
    config: &Config,
    alf_path: &std::path::Path,
    source_sequence: i32,
    outcome: &mut CycleOutcome,
) {
    let text = match std::fs::read_to_string(alf_path) {
        Ok(text) => text,
        Err(err) => {
            tracing::error!(error = ?err, path = ?alf_path, "failed to read ALF file; skipping fixed-links publish this cycle");
            outcome.retryable("fixed_links (ALF read failed)");
            return;
        }
    };

    let records = alf::parse_alf_lines(&text);

    if records.is_empty() {
        tracing::error!(path = ?alf_path, "ALF file parsed to zero fixed links; \
            skipping publish rather than wiping the table");
        outcome.permanent("fixed_links (ALF parsed to zero links)");
        return;
    }

    tracing::info!(count = records.len(), "parsed ALF fixed links");

    let records: Vec<common::FixedLinkRecord> = records
        .into_iter()
        .map(|link| common::FixedLinkRecord {
            mode: link.mode,
            from_crs: link.from_crs,
            to_crs: link.to_crs,
            minutes: link.minutes,
            valid_from: link.valid_from,
            valid_to: link.valid_to,
            days_mask: link.days_mask,
            source_sequence,
        })
        .collect();

    match publish_with_retry(
        sink,
        &config.publish_retry,
        product::FIXED_LINKS,
        async || Ok(sink.fixed_links(&records).await?),
    )
    .await
    {
        Ok(()) => outcome.succeeded(product::FIXED_LINKS),
        Err(err) => outcome.failed(product::FIXED_LINKS, &err),
    }
}

/// [`seed_last_processed_delivery`], reporting progress on the
/// `schedule_reference_seeded` gauge: 0 from process start until the seed
/// returns, then 1 (PL-15e of the 2026-09-27 pipelines review). The seed
/// wait is `progress.idle`, so the liveness endpoint is healthy throughout
/// it; without this gauge "never managed to seed" (api or the `IdP` down for
/// hours) looked exactly like "idle between deliveries".
async fn seed_and_report(sink: &impl PublishSink, config: &Config) -> Option<String> {
    metrics::gauge!(ds_runtime::metrics::metric_name(SEEDED_METRIC)).set(0.0);
    telemetry::register();
    let seeded = seed_last_processed_delivery(sink, config).await;
    metrics::gauge!(ds_runtime::metrics::metric_name(SEEDED_METRIC)).set(1.0);
    if let Some(delivery) = &seeded {
        telemetry::set_last_published_delivery(delivery);
    }
    seeded
}

/// `schedule_reference_seeded` (see [`seed_and_report`]); the chart's
/// `DistantSignalScheduleReferenceNotSeeded` alert reads it.
const SEEDED_METRIC: &str = "schedule_reference_seeded";

/// Seeds `last_processed_delivery` from THIS SERVICE'S OWN persisted record
/// of the most recent delivery whose publish cycle actually completed (`GET
/// /private/schedule-reference-publishes`), rather than always starting at
/// `None` on a process restart.
///
/// Without any seeding at all, restarting this container (the `reference`
/// sibling in the `schedulefeed` Pod) always re-triggers a full, redundant
/// republish of `schedule_destination_departures` for the whole forward
/// window -- ~1.7-2 million rows torn down and rebuilt in Postgres -- even
/// when the underlying delivery was already fully processed hours earlier,
/// because `last_processed_delivery` lives only in this process's memory.
/// Confirmed directly against production: a delivery reprocessed at a real
/// restart had already been ingested 8.5 hours earlier.
///
/// **This reads a marker `schedule-reference` writes for itself, NOT
/// `schedule-ingest`'s `/schedule-feed-ingests` record, and that change is
/// the fix for a real, latent day-of-data-loss bug.** This function used to
/// read `MAX(delivered_at) FROM schedule_feed_ingests` -- which the SIBLING
/// container writes the instant it has EXTRACTED and verified a delivery zip,
/// before this service has read a single byte of it. The two are different
/// facts, and treating "extracted" as "published" meant that a restart of
/// this container between those two moments (an OOM kill during the
/// in-memory CIF parse of a 700MB+ file, a rolling deploy, any crash) seeded
/// `last_processed_delivery` to a delivery this service had never published.
/// `poll_once` then short-circuited on "no new delivery since last successful
/// parse", and every product for that delivery -- both CRS crosswalks, fixed
/// links, per-line population, network departures, and up to 8 days each of
/// destination departures and full calling points -- silently never
/// published until the next delivery landed, roughly 24 hours later. The
/// restart-dedup optimization was, in that window, a
/// lose-a-whole-day-of-data mechanism. See `poll_once`/[`CycleOutcome`] for
/// the other half of the same fix (what "completed" now has to mean before
/// the marker is written at all).
///
/// Returns `None` -- first-run behavior (`poll_once` processes the next
/// delivery it finds) -- only when `api` ANSWERS that no publish cycle has
/// completed yet (`delivery: None`): a genuine, valid case (a fresh
/// deployment's `schedule_reference_publishes` table starts empty), not an
/// error.
///
/// **A failed GET is retried until it succeeds, never read as "first run"
/// (2026-09-26).** Any failure to get an answer -- DNS, a refused connection,
/// the OAuth token fetch, a 5xx, an undecodable body -- used to fall back to
/// `None` too. After that day's node reboot the `IdP` was unresolvable and then
/// answering 502 for about a minute, so this GET failed, the process took
/// "couldn't ask" for "nothing published yet", and republished in full a
/// delivery it had finished hours earlier. "Couldn't fetch" says nothing
/// about what was published, and every product this service publishes needs
/// the same `api` and the same token anyway, so there is no useful work to
/// do before this answer arrives: wait for it, with capped exponential
/// backoff and jitter ([`Config::startup_backoff`]), logging each failure at
/// `warn`.
async fn seed_last_processed_delivery(sink: &impl PublishSink, config: &Config) -> Option<String> {
    let mut failures: u32 = 0;
    loop {
        match sink.last_completed_publish().await {
            Ok(delivery) => {
                if failures > 0 {
                    tracing::info!(
                        failed_attempts = failures,
                        "fetched this service's own last completed publish cycle after retrying"
                    );
                }
                return delivery;
            }
            Err(err) => {
                let delay = config.startup_backoff.delay(failures);
                failures = failures.saturating_add(1);
                tracing::warn!(
                    error = ?err,
                    failed_attempts = failures,
                    retry_in = ?delay,
                    "could not fetch this service's own last completed publish cycle on \
                     startup; retrying (NOT falling back to first-run behavior, which would \
                     republish a delivery that may already be complete)"
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// `today..=today+forward_days`, inclusive, today first. Pure and
/// unit-testable without a mock HTTP server or a `ScheduleIndex`, same
/// convention as `lines_to_publish` just below it in this file.
fn forward_publish_dates(today: chrono::NaiveDate, forward_days: i64) -> Vec<chrono::NaiveDate> {
    (0..=forward_days)
        .map(|offset| today + chrono::Duration::days(offset))
        .collect()
}

/// This process's own "log this TIPLOC at least once" dedup set for
/// [`log_new_unresolved_booked_tiplocs`] -- see
/// `ds_runtime::log_once::LogOnceSet`'s own doc comment for why a plain,
/// in-memory, process-lifetime set (not a DB table) is the right posture
/// here: `schedule-reference` restarts rarely and a real CIF full-timetable
/// delivery lands roughly once a day, so this publish step runs at most a
/// handful of times between restarts -- nowhere near often enough for even
/// "one extra log line per already-known gap after a restart" to matter.
static UNRESOLVED_TIPLOC_LOG: std::sync::LazyLock<ds_runtime::log_once::LogOnceSet> =
    std::sync::LazyLock::new(ds_runtime::log_once::LogOnceSet::new);

/// The parse-time half of this codebase's "a CIF calling point that looks
/// like it should be a real station never silently vanishes from
/// production logs" observability story -- added for the 2026-09-23
/// production incident (train `Y80908`) where a real, booked station
/// (Northampton, TIPLOC `NMPTN`) had no `stanox_crs` row at all and nothing
/// alerted anyone until a live forensic investigation was needed. See
/// `crates/api/src/data/journey.rs`'s `log_if_unresolved_booked_stop` for
/// the query-time half (the same class of gap, caught again wherever a
/// single train's journey is actually rendered, in case a gap appears in
/// scheduling data that this whole-network publish step somehow didn't
/// catch -- belt and braces, not redundant, since the two run in different
/// processes against slightly different views of the same underlying
/// data).
///
/// Delegates the actual "which TIPLOCs" decision entirely to
/// `schedule_query::unresolved_booked_tiplocs` (this crate has `tracing`;
/// that one deliberately does not -- see that function's own doc comment),
/// deduplicates via `UNRESOLVED_TIPLOC_LOG`, and logs each newly-seen one at
/// `warn`: a real, actionable data-quality signal worth a human eventually
/// reading and fixing the reference data for, but not urgent enough to page
/// anyone at 3am, and this publish step runs on every new CIF delivery for
/// as long as this process stays up -- without the dedup, a station whose
/// gap is already known and simply not yet fixed would re-log every single
/// delivery, forever.
///
/// As of this plan's Task 4, this takes `tiploc_crs_records` (the richer,
/// TIPLOC-primary crosswalk, see
/// docs/superpowers/plans/2026-09-24-tiploc-crs-crosswalk-plan.md) rather
/// than `stanox_crs_records`: either source is a valid choice here (both
/// are supersets of what this function actually needs, a plain
/// TIPLOC->CRS map), but `tiploc_crs_records` is the more consistent
/// choice since `publish_schedule_network_departures`/
/// `publish_schedule_destination_departures` (this same file) already
/// switched to it for their own `tiploc_to_crs` maps -- this function now
/// sees the SAME superset those two do, rather than the narrower,
/// STANOX-truncated one.
fn log_new_unresolved_booked_tiplocs(
    index: &schedule_query::ScheduleIndex,
    today: chrono::NaiveDate,
    tiploc_crs_records: &[common::TiplocCrsRecord],
) {
    let tiploc_to_crs: std::collections::HashMap<String, String> = tiploc_crs_records
        .iter()
        .map(|r| {
            (
                schedule_query::normalize_tiploc(&r.tiploc).to_string(),
                r.crs.clone(),
            )
        })
        .collect();

    for tiploc in schedule_query::unresolved_booked_tiplocs(index, today.into(), &tiploc_to_crs) {
        if !UNRESOLVED_TIPLOC_LOG.should_log(&tiploc) {
            continue;
        }
        tracing::warn!(
            tiploc = %tiploc,
            service_date = %today,
            "CIF schedule calling point has a booked time but no tiploc_crs row at all (not \
             even an X-prefixed Network Rail pseudo-CRS) -- looks like it could be a real, \
             unmapped station rather than a legitimate non-station junction/timing point; \
             logged once per process, see crates/trust-consumer/reference-data/stanox-crs.md and this delivery's own \
             TI/A records for this TIPLOC to investigate"
        );
    }
}

/// Task 3's (whole-network-trip-search plan) shared wrapper: builds the
/// whole-network `ScheduleIndex` ONCE from this delivery's `BS`/`BX`/`LO`/
/// `LI`/`CR`/`LT` records, then runs BOTH CIF-derived publishes off that
/// one index/`today` pair -- the per-line publish this crate already had
/// (Task 7 of the option-b-live-consumer plan, UNCHANGED below beyond its
/// own signature: same per-line loop, same individual-object POST, same
/// line-filtering predicate) and the new per-station whole-network publish
/// this plan adds. See
/// docs/superpowers/specs/2026-09-04-whole-network-trip-search-design.md
/// Decision 1.
///
/// As of this plan's Task 4, this also takes `tiploc_crs_records` (the
/// richer, TIPLOC-primary crosswalk `parser::resolve_tiploc_crs` produces,
/// see
/// docs/superpowers/plans/2026-09-24-tiploc-crs-crosswalk-plan.md) --
/// `stanox_crs_records` stays as a parameter too (unchanged) rather than
/// being removed. Both are now passed through to
/// `publish_schedule_line_population`, which unions them via
/// `crs_to_tiploc_map` (see that function's own doc comment for the
/// `AFK`/`EBD`/`SFA`/`POO`-class gap this closes).
///
/// `skip_mode` says whether the two chunked per-date products may skip a
/// date whose rows have not changed ([`unchanged`]); every other product is
/// published either way.
async fn publish_cif_derived_products(
    sink: &impl PublishSink,
    config: &Config,
    mca_path: &std::path::Path,
    stanox_crs_records: &[common::StanoxCrsRecord],
    tiploc_crs_records: &[common::TiplocCrsRecord],
    skip_mode: unchanged::SkipMode,
    outcome: &mut CycleOutcome,
) {
    // See the `today` comment below for why London-local. Computed before the
    // index build so a resumed delivery whose CIF-derived products are all
    // already published can skip that build (the ~2.3GiB `ScheduleIndex` and
    // a full read of the 700MB+ MCA) entirely.
    let today = london_local_date_now();
    let dates = forward_publish_dates(today, config.forward_publish_days);
    let crs_to_tiploc = crs_to_tiploc_map(stanox_crs_records, tiploc_crs_records);
    let cif_products: Vec<String> = lines_to_publish(&config.lines, &crs_to_tiploc)
        .flat_map(|line| {
            line_population_dates(today)
                .into_iter()
                .map(|date| product::line_population(&line.id, date))
        })
        .chain(std::iter::once(product::network_departures(today)))
        .chain(dates.iter().flat_map(|&date| {
            [
                product::destination_departures(date),
                product::calling_points_full(date),
                product::services(date),
            ]
        }))
        .collect();
    if cif_products.iter().all(|key| outcome.is_published(key)) {
        tracing::info!(
            "every CIF-derived product for this delivery is already published; skipping the \
             ScheduleIndex build"
        );
        return;
    }

    // Streamed straight off disk into the index -- see
    // `build_schedule_index_from_file` for the OOM this replaced.
    let (index, associations) = match build_schedule_index_from_file(mca_path) {
        Ok(built) => built,
        Err(err) => {
            tracing::error!(error = ?err, "failed to read CIF SCHEDULE records from delivery; skipping this cycle's CIF-derived publishes");
            // Retryable, not permanent: a read of the read-only-mounted PVC
            // can fail transiently, and this branch means FIVE of this
            // service's seven products published nothing at all this cycle.
            outcome.retryable("all CIF-derived products (MCA SCHEDULE read failed)");
            return;
        }
    };
    // schedule-reference has no rail-day concept of its own yet --
    // publishing against the plain calendar date is deliberate and
    // sufficient here:
    // `schedules_touching`/`departures_by_crs` both resolve STP overlays
    // per calendar date already, and `full-coverage-consumer`'s OWN
    // rail-day gating is what decides Pending/Available for the line
    // population, not this publish step.
    //
    // LONDON-local, not UTC. This was `chrono::Utc::now().date_naive()`
    // until 2026-09-25, which meant that during the 00:00-01:00 BST window
    // this container and its `schedule-ingest` sibling -- which has always
    // used London-local time for the equivalent decision, see
    // `schedule-ingest::main`'s own `Utc::now().with_timezone(&London)` --
    // disagreed about which rail day a delivery belonged to, and every
    // product published in that hour landed under YESTERDAY's date: stale
    // for the day it was published for, and overwriting a date whose own
    // data was already complete. The CIF times these products carry are
    // Europe/London civil time throughout (see `london_local_time_at`'s
    // own doc comment), so London-local is also the only date that makes
    // those times mean what they say. (`today` itself is computed at the top
    // of this function.)

    log_new_unresolved_booked_tiplocs(&index, today, tiploc_crs_records);

    publish_schedule_line_population(
        sink,
        config,
        &index,
        today,
        stanox_crs_records,
        tiploc_crs_records,
        outcome,
    )
    .await;
    publish_schedule_network_departures(sink, config, &index, today, tiploc_crs_records, outcome)
        .await;
    // Third CIF-derived product off the SAME one-per-cycle ScheduleIndex --
    // the design doc's Approach B is explicit that this must not trigger a
    // second parse or a resident index. Unlike the two products above (line
    // populations: today and tomorrow; network departures: today), this one
    // publishes the whole forward WINDOW of dates
    // (`Config::forward_publish_days`, today through today+28 by default):
    // see docs/superpowers/specs/2026-09-09-trains-search-multi-day-design.md
    // §1/§2. `publish_schedule_destination_departures` itself is
    // unmodified -- it already accepts an arbitrary date; only the number
    // of times it's called per cycle changes. The calling-point and
    // service-mode publishes below share the SAME dates (this file's own
    // "one pass, multiple outputs" precedent): a search result links to
    // `/Train/by-uid`, whose stops come from `schedule_calling_points_full`,
    // so the two products must reach equally far. Each date is its own
    // diff publish: an unchanged far date costs the row build, the POSTs
    // and its staged keys, but rewrites no row.
    // PL-14: an empty date is published as empty (clearing its previous
    // rows) only when some date of the window has schedules at all -- a
    // delivery that yields nothing for the whole window is broken, and must
    // not wipe the window's good rows. Stops at the first public calling point.
    let window_has_schedules = dates.iter().any(|&date| {
        schedule_calling_points_full_row_iter(&index, date)
            .next()
            .is_some()
    });
    let mut unchanged = unchanged::UnchangedDates::load(sink, skip_mode, &index).await;
    for date in dates {
        if !outcome.run_lock_held(sink).await {
            return;
        }
        publish_schedule_destination_departures(
            sink,
            config,
            &index,
            date,
            tiploc_crs_records,
            window_has_schedules,
            unchanged.as_mut(),
            outcome,
        )
        .await;
        // Fourth CIF-derived product off the SAME one-per-cycle
        // ScheduleIndex and the SAME per-date loop as the sibling call
        // directly above -- one pass, multiple outputs, this file's own
        // established precedent.
        publish_schedule_calling_points_full(
            sink,
            config,
            &index,
            date,
            window_has_schedules,
            unchanged.as_mut(),
            outcome,
        )
        .await;
        // Fifth: every schedule's service mode for the date, so `api` can
        // label buses and ferries (TRUST never reports them).
        publish_schedule_services(sink, config, &index, date, window_has_schedules, outcome).await;
        // The associations are a publish step of their own, outside the
        // retry wrapper: not under a lost lock.
        if !outcome.run_lock_held(sink).await {
            return;
        }
        // Sixth, best effort: the date's CIF joins and divides (DS-152),
        // for the late-start prediction's cap. Never a tracked product.
        publish_schedule_associations(sink, &associations, date).await;
    }
    if let Some(unchanged) = unchanged {
        unchanged.finish(sink, today).await;
    }
}

/// Per-line publish logic (per-line loop, per-line individual POST):
/// `index`/`today` are shared, caller-supplied inputs (built once by
/// `publish_cif_derived_products`) rather than rebuilt here on every call.
/// The JSON body shape (`line_id`/`service_date`/`population`) and the
/// individual-object POST ([`PublishSink::line_population`]) are unchanged
/// from before this plan's Task 3.
///
/// As of the 2026-09-09 tiploc-schedule-matching-gap fix, this now also
/// takes `stanox_crs_records` (the same real, CIF-derived data
/// `publish_schedule_network_departures`/`publish_schedule_destination_departures`
/// already invert into a `tiploc_to_crs` map, just below) and resolves each
/// line's TIPLOC filter list -- and `lines_to_publish`'s own inclusion
/// predicate -- from it, via `crs_to_tiploc_map`/`line_tiplocs`, rather
/// than from the TOML `tiploc` field. See `lines_to_publish`'s doc comment
/// for why: the TOML field is documentation/display metadata only and was
/// never a reliable proxy for "does this station appear in real CIF data."
///
/// As of the 2026-09-24 tiploc-crs-crosswalk gap fix, this also takes
/// `tiploc_crs_records` and passes both crosswalks through to
/// `crs_to_tiploc_map`, which now unions them -- see that function's own
/// doc comment for why `stanox_crs_records` alone permanently excluded a
/// real, checked-in set of CRS codes (`AFK`/`ASI`, `EBD`/`EBF`, `SDI`/`SFA`,
/// `POO`/`PFT`) that `tiploc_crs_records` resolves unambiguously.
///
/// **Train membership (2026-10-06).** Each entry now also carries the
/// train's membership of the line -- `scope` (`line`/`shared`/`touch`),
/// its run's first/last station and direction, and `line_due` -- from
/// [`schedule_query::line_membership`]. Membership needs every line's
/// population at once (a train's best-fit line is a comparison across
/// lines, and a line learns its route from its own trains), so each date is
/// now done in two passes: every schedule of the day is resolved ONCE into
/// a compact [`schedule_query::DayTrains`] (TIPLOC ids only), classified,
/// and then each line's members are re-resolved one at a time to build
/// that line's body -- instead of resolving every UID once per line (the
/// old `schedules_touching` loop). See
/// docs/superpowers/specs/2026-10-06-line-membership-design.md.
///
/// **Touch logic.** A line's population is still every schedule touching
/// one of its stations, with two narrow changes: a TIPLOC no train of the
/// day calls at is not a station, even when the crosswalk files it under a
/// station's CRS (`ACTONW` Acton West -> `EAL`, `NWTLEJ` Newton East Jn ->
/// `NTN`: junctions, so trains merely passing them are no longer in
/// Ealing's or Newton's population), and the line's `crs_aliases` count
/// (`PDX` -> `PAD` for the Elizabeth line). The crosswalk itself
/// (`tiploc_crs`/`stanox_crs`, and every other consumer of it) is
/// unchanged.
///
/// `too_many_arguments` is allowed for the same reason every sibling
/// `publish_*` in this file takes its inputs individually: they are all
/// caller-supplied, built once per cycle by `publish_cif_derived_products`,
/// and bundling them into a struct purely to satisfy an argument count would
/// hide which of them each publish actually reads. The eighth argument is
/// `outcome`, the per-cycle failure ledger the 2026-09-25 retry fix threads
/// through every publish -- see [`CycleOutcome`].
async fn publish_schedule_line_population(
    sink: &impl PublishSink,
    config: &Config,
    index: &schedule_query::ScheduleIndex,
    today: chrono::NaiveDate,
    stanox_crs_records: &[common::StanoxCrsRecord],
    tiploc_crs_records: &[common::TiplocCrsRecord],
    outcome: &mut CycleOutcome,
) {
    let crs_to_tiploc = crs_to_tiploc_map(stanox_crs_records, tiploc_crs_records);
    let tiploc_to_crs = tiploc_to_crs_map(stanox_crs_records, tiploc_crs_records);
    let lines: Vec<&common::LineDefinition> =
        lines_to_publish(&config.lines, &crs_to_tiploc).collect();
    let membership_lines: Vec<schedule_query::MembershipLine> =
        lines.iter().map(|line| membership_line(line)).collect();
    for date in line_population_dates(today) {
        let pending = lines
            .iter()
            .any(|line| !outcome.is_published(&product::line_population(&line.id, date)));
        if !pending {
            continue;
        }
        let mut day = schedule_query::DayTrains::new();
        for uid in index.uids() {
            if let Some(resolved) = index.schedule_for_uid(uid, date.into()) {
                day.push(&resolved);
            }
        }
        let classified = schedule_query::classify(&day, &membership_lines, &tiploc_to_crs);
        for (line, members) in lines.iter().zip(&classified) {
            let key = product::line_population(&line.id, date);
            if outcome.is_published(&key) {
                continue;
            }
            let population = line_population_entries(index, date, &day, members);
            log_membership(&line.id, date, &population);
            let body = LinePopulation {
                line_id: line.id.clone(),
                service_date: date,
                population: serde_json::json!(population),
            };
            drop(population);
            match publish_with_retry(sink, &config.publish_retry, &key, async || {
                Ok(sink.line_population(&body).await?)
            })
            .await
            {
                Ok(()) => outcome.succeeded(key),
                Err(err) => outcome.failed(key, &err),
            }
        }
    }
}

/// A catalogue line as [`schedule_query::classify`] takes it.
fn membership_line(line: &common::LineDefinition) -> schedule_query::MembershipLine {
    schedule_query::MembershipLine {
        id: line.id.clone(),
        operators: line.operators.clone(),
        stations: line.stations.iter().map(|s| s.crs.to_uppercase()).collect(),
        crs_aliases: line
            .crs_aliases
            .iter()
            .map(|(from, to)| (from.to_uppercase(), to.to_uppercase()))
            .collect(),
        trunk_for: line.trunk_for.clone(),
    }
}

/// One line's population body: each classified member re-resolved (the
/// classification kept only TIPLOC ids), tagged with its membership and
/// `line_due`. Same order as before: the index's own UID order.
fn line_population_entries(
    index: &schedule_query::ScheduleIndex,
    date: chrono::NaiveDate,
    day: &schedule_query::DayTrains,
    members: &schedule_query::LineMembers,
) -> Vec<schedule_query::LinePopulationEntry> {
    members
        .members
        .iter()
        .filter_map(|(train, membership)| {
            let resolved = index.schedule_for_uid(day.uid(*train), date.into())?;
            let mut entry = schedule_query::LinePopulationEntry::from(resolved);
            entry.line_due = schedule_query::line_due(&entry.calling_points, |tiploc| {
                members.station_tiplocs.contains(tiploc)
            });
            entry.scope = Some(membership.scope);
            entry.run_first_crs.clone_from(&membership.run_first_crs);
            entry.run_last_crs.clone_from(&membership.run_last_crs);
            entry.direction = membership.direction;
            Some(entry)
        })
        .collect()
}

/// One `info!` per line and date with its membership counts -- the
/// numbers the line-membership rollout is judged on.
fn log_membership(
    line_id: &str,
    date: chrono::NaiveDate,
    population: &[schedule_query::LinePopulationEntry],
) {
    let count = |scope: schedule_query::LineScope| {
        population.iter().filter(|e| e.scope == Some(scope)).count()
    };
    tracing::info!(
        line_id,
        %date,
        population = population.len(),
        line = count(schedule_query::LineScope::Line),
        shared = count(schedule_query::LineScope::Shared),
        touch = count(schedule_query::LineScope::Touch),
        "schedule line population membership"
    );
}

/// The dates each line's population is published for: today and tomorrow
/// (DQ11/PL-9 of the 2026-09-27 review). `full-coverage-consumer` loads the
/// rail day's and the next day's population so the 02:00 rollover finds
/// the new day already loaded; only today's used to be published, so the
/// next day's request was always `null` and a late delivery left the new
/// rail day with no population at all. Publishing tomorrow's too means a
/// day's population normally exists a full day before it is needed.
fn line_population_dates(today: chrono::NaiveDate) -> [chrono::NaiveDate; 2] {
    [today, today + chrono::Duration::days(1)]
}

/// Real, CIF-derived CRS -> TIPLOC(s) map, inverted from the UNION of
/// `stanox_crs_records` and `tiploc_crs_records` -- the mirror image of the
/// `tiploc_to_crs` map `publish_schedule_network_departures`/
/// `publish_schedule_destination_departures` already build from the same
/// data, just keyed the other way round. A CRS can resolve to more than one
/// TIPLOC in practice (multiple STANOX rows can share a CRS, e.g. different
/// platforms/areas of one physical location -- see
/// `queries::list_stanox_crs_for_crs`'s own doc in `crates/api`), so this
/// is `Vec<String>`-valued, not a single TIPLOC.
///
/// As of the 2026-09-24 tiploc-crs-crosswalk gap fix, `tiploc_crs_records`
/// is unioned in alongside `stanox_crs_records` rather than this map being
/// built from `stanox_crs_records` alone. `stanox_crs` permanently
/// EXCLUDES 5 STANOX values (`89428`, `52215`, `89530`, `86935`, `87981`
/// -- see crates/trust-consumer/reference-data/stanox-crs.md) that each cover two TIPLOCs with
/// two genuinely different, non-`X`-prefixed real CRS: an ambiguity that is
/// unresolvable at the STANOX level, so `stanox_crs` drops both rows rather
/// than guess (since DS-534 a reviewed table, `stanox_tiebreak.rs`,
/// resolves four of the five to one CRS each; `87981` stays out). That
/// silently meant `crs_to_tiploc_map` had ZERO entries for
/// `AFK`/`ASI` (Ashford (Kent)/Ashford International), `EBD`/`EBF`
/// (Ebbsfleet International domestic/international), `SDI`/`SFA` (Stratford
/// International/its domestic platforms) and `POO`/`PFT` (Poole/Poole Ferry
/// Terminal) -- real stations several checked-in `lines/*.toml` files list
/// (e.g. `lines/southeastern-highspeed.toml`'s `AFK`/`EBD`/`SFA`,
/// `lines/swr-south-west-main.toml`'s `POO`), so any real schedule touching
/// ONLY one of these stations was silently excluded from
/// `schedule_line_population`.
///
/// `tiploc_crs` (`PRIMARY KEY (tiploc)`, see
/// docs/superpowers/plans/2026-09-24-tiploc-crs-crosswalk-plan.md) carries
/// every one of these TIPLOCs as its own independently-resolvable row --
/// unlike `stanox_crs`, there is nothing to disambiguate when the grouping
/// key IS the TIPLOC already, so inverting `tiploc_crs` (this direction)
/// is structurally unambiguous, unlike inverting `stanox_crs` (which is
/// exactly the STANOX-keyed direction that motivated excluding those 5
/// STANOX values in the first place). This function merges TIPLOC->CRS
/// from both sources FIRST (preferring `tiploc_crs_records` on any TIPLOC
/// present in both, the same deterministic convention
/// `queries::crs_for_tiploc`/`queries::list_stanox_crs_for_crs` in
/// `crates/api` already use for the same union), then inverts the merged
/// map once -- so a TIPLOC that resolves via `stanox_crs_records` alone
/// still resolves exactly as before, and one that resolves via
/// `tiploc_crs_records` only (or with a different CRS in each source) now
/// also resolves, deterministically.
fn crs_to_tiploc_map(
    stanox_crs_records: &[common::StanoxCrsRecord],
    tiploc_crs_records: &[common::TiplocCrsRecord],
) -> std::collections::HashMap<String, Vec<String>> {
    let tiploc_to_crs = merged_tiploc_crs(stanox_crs_records, tiploc_crs_records);

    let mut map: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for (tiploc, crs) in tiploc_to_crs {
        map.entry(crs.to_uppercase()).or_default().push(tiploc);
    }
    map
}

/// TIPLOC -> CRS, the union of both crosswalks with `tiploc_crs_records`
/// winning on a conflict (`crates/api/src/data/queries.rs`'s own
/// `tiploc_crs`-preferred convention). The shared first half of
/// [`crs_to_tiploc_map`] and [`tiploc_to_crs_map`].
fn merged_tiploc_crs(
    stanox_crs_records: &[common::StanoxCrsRecord],
    tiploc_crs_records: &[common::TiplocCrsRecord],
) -> std::collections::HashMap<String, String> {
    let mut tiploc_to_crs: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for record in stanox_crs_records {
        tiploc_to_crs.insert(record.tiploc.clone(), record.crs.clone());
    }
    // Inserted second so it overwrites any `stanox_crs_records`-derived
    // entry for the same TIPLOC key.
    for record in tiploc_crs_records {
        tiploc_to_crs.insert(record.tiploc.clone(), record.crs.clone());
    }
    tiploc_to_crs
}

/// Normalized TIPLOC -> upper-case CRS, for train membership
/// ([`schedule_query::classify`]): the same union [`crs_to_tiploc_map`]
/// inverts.
fn tiploc_to_crs_map(
    stanox_crs_records: &[common::StanoxCrsRecord],
    tiploc_crs_records: &[common::TiplocCrsRecord],
) -> std::collections::HashMap<String, String> {
    merged_tiploc_crs(stanox_crs_records, tiploc_crs_records)
        .into_iter()
        .map(|(tiploc, crs)| {
            (
                schedule_query::normalize_tiploc(&tiploc).to_string(),
                crs.to_uppercase(),
            )
        })
        .collect()
}

/// One line's real TIPLOC filter list for `schedule_query::schedules_touching`,
/// resolved per-station from the real, CIF-derived `crs_to_tiploc` map --
/// NOT from the TOML `tiploc` field (see `lines_to_publish`'s doc comment
/// for why that field is no longer used for this). Test-only since
/// 2026-10-06: the publisher now finds a line's population through
/// [`schedule_query::classify`], which also drops never-called junction
/// TIPLOCs and applies `crs_aliases`.
#[cfg(test)]
fn line_tiplocs<'a>(
    line: &common::LineDefinition,
    crs_to_tiploc: &'a std::collections::HashMap<String, Vec<String>>,
) -> Vec<&'a str> {
    line.stations
        .iter()
        .filter_map(|s| crs_to_tiploc.get(&s.crs.to_uppercase()))
        .flatten()
        .map(String::as_str)
        .collect()
}

/// The whole-network trip-search design doc's Decision 1: every
/// non-cancelled schedule's departure-bearing calling points, bucketed by
/// CRS via this cycle's already-resolved `stanox_crs_records`, capped to
/// the earliest `MAX_DEPARTURES_PER_STATION` per station, published as ONE
/// batch-array POST (not one POST per CRS, unlike the per-line publish
/// above -- see the design doc's Decision 1 for why: this product has one
/// reader, `api` itself, storing every row from one delivery's publish in
/// one transaction).
const MAX_DEPARTURES_PER_STATION: usize = 10; // mirrors poller-ldbws's own
// num_rows=10 default,
// crates/poller-ldbws/src/config.rs:45-46

/// As of this plan's Task 4, `tiploc_to_crs` (below) is built from
/// `tiploc_crs_records` (the richer, TIPLOC-primary crosswalk
/// `parser::resolve_tiploc_crs` produces) rather than
/// `stanox_crs_records` -- see
/// docs/superpowers/plans/2026-09-24-tiploc-crs-crosswalk-plan.md. This
/// only changes which real, same-STANOX calling points can now resolve
/// simultaneously (e.g. Vauxhall's `VAUXHLM`/`VAUXHLW`); the batching,
/// capping and POST shape described just above are unchanged.
async fn publish_schedule_network_departures(
    sink: &impl PublishSink,
    config: &Config,
    index: &schedule_query::ScheduleIndex,
    today: chrono::NaiveDate,
    tiploc_crs_records: &[common::TiplocCrsRecord],
    outcome: &mut CycleOutcome,
) {
    let key = product::network_departures(today);
    if outcome.is_published(&key) {
        return;
    }
    let tiploc_to_crs: std::collections::HashMap<String, String> = tiploc_crs_records
        .iter()
        .map(|r| {
            (
                schedule_query::normalize_tiploc(&r.tiploc).to_string(),
                r.crs.clone(),
            )
        })
        .collect();
    let now = london_local_time_now();

    let by_crs = schedule_query::departures_by_crs(index, today.into(), now.into(), &tiploc_to_crs);
    let rows = schedule_network_departures_rows(by_crs, today);

    match publish_with_retry(sink, &config.publish_retry, &key, async || {
        Ok(sink.network_departures(&rows).await?)
    })
    .await
    {
        Ok(()) => outcome.succeeded(key),
        Err(err) => outcome.failed(key, &err),
    }
}

/// Pure sort/cap/JSON-shaping logic, split out of
/// `publish_schedule_network_departures` purely so it's unit-testable
/// without a mock HTTP server -- same "pure logic separated from I/O"
/// convention `lines_to_publish`/`read_prefixed_lines_multi` already
/// establish in this file.
///
/// Sorts by `(day_offset, scheduled)`, NOT bare `scheduled` -- a bucket
/// here holds every departure-bearing calling point at one CRS across
/// EVERY train for the day, so it routinely mixes an ordinary same-day
/// departure (`day_offset: 0`, e.g. `23:50`) with a genuine overnight
/// service's post-midnight calling point at the same station (`day_offset:
/// 1`, e.g. `00:07`) -- the exact live-confirmed c2c UID F49687 Barking
/// case `schedule_query::resolve`'s own `f49687_raw` fixture documents. A
/// bare `NaiveTime` sort put the `00:07` entry BEFORE the `23:50` one,
/// inverting true chronological order, and then `truncate` could drop a
/// genuinely-earlier same-day departure to make room for it -- this is the
/// exact bug class `CallingPoint::day_offset`/`assign_day_offsets` exist to
/// prevent everywhere else in this codebase (see
/// `crates/schedule-query/src/resolve.rs`'s own doc comment), just missed
/// here at publish time.
///
/// Only a fallback since 2026-11-12 (DS-435): `GET
/// /public/stations/{crs}/schedule-departures` computes its board on read
/// from `schedule_destination_departures` (today through today+28, from the
/// first publish after the previous evening's delivery) and serves a stored
/// row from here only for a station the timetable has no calls for. This
/// publish covers `today` alone, once per delivery, so its rows are the
/// first ten departures from publish time.
fn schedule_network_departures_rows(
    mut by_crs: std::collections::HashMap<String, Vec<schedule_query::ScheduleDeparture>>,
    today: chrono::NaiveDate,
) -> Vec<serde_json::Value> {
    by_crs
        .drain()
        .map(|(crs, mut departures)| {
            departures.sort_by_key(|d| (d.day_offset, d.scheduled));
            departures.truncate(MAX_DEPARTURES_PER_STATION);
            serde_json::json!({ "crs": crs, "service_date": today, "departures": departures })
        })
        .collect()
}

/// Pure JSON-shaping logic, split out of
/// `publish_schedule_destination_departures` purely so it is unit-testable
/// without a mock HTTP server -- same convention as
/// `schedule_network_departures_rows` directly above.
///
/// **A flatten, not a grouping.** Its sibling above emits one row per CRS
/// key with a capped, sorted `departures` array inside it; this one emits
/// one row per DEPARTURE, each carrying its own `destination_crs`, and
/// there is no array, no sort and no cap anywhere in it. The three
/// differences all have the same cause:
///
/// * **No cap**, because no cap value is defensible. London Waterloo
///   buckets ~9,634 departure-bearing calling points for a single day and
///   the next several busiest destinations are within the same order of
///   magnitude, so any cap truncates precisely the destinations a
///   whole-network destination search exists to serve. Worse, this publish
///   fires once per CIF DELIVERY (roughly daily), not once per 30-minute
///   cycle, so an earliest-first cap freezes at delivery time and is
///   entirely in the past by the evening. See
///   docs/superpowers/specs/2026-09-07-train-listing-destination-search-sizing-design.md
///   §1 and §3.
/// * **No sort**, because ordering is the read side's job now:
///   `queries::search_schedule_calling_point_departures`'s `ORDER BY
///   scheduled, train_uid` rides
///   `schedule_destination_departures_calling_point_idx`. Sorting ~377,000
///   rows here would be wasted work.
/// * **One row per departure**, because the destination is no longer a
///   bucket key -- it is a column, and a filter predicate, on a flat table.
///
/// `service_date` is emitted on every row, unlike the four-key sketch in
/// the addendum's §3, because the ingest handler's first statement is a
/// `DELETE ... WHERE service_date = $1` and `common::ingest::post_batch`
/// posts a bare array with nowhere else to carry the day. Budget ~100 bytes
/// per entry when sizing the POST (including the ~10-byte `true_origin_crs`
/// field and the ~10-byte `destination_arrival` field added alongside it,
/// see
/// docs/superpowers/specs/2026-09-08-destination-arrival-time-filter-design.md),
/// not ~55 or ~80. The later `operator_atoc` field is a nullable 2-char
/// string, and the later `headcode` field (the `BS` Train Identity, see
/// `schedule_query::records::BasicSchedule::headcode`) a nullable 4-char
/// one, and the later `rsid` field (the `BX` Retail Service ID, see
/// `schedule_query::records::BasicSchedule::rsid`) a nullable 8-char one;
/// none moves that estimate much (~15-20 bytes each with the key).
// Test-only since 2026-09-26: production streams the lazy form below
// (`post_date_scoped_row_stream`); the existing tests pin both through this.
#[cfg(test)]
fn schedule_destination_departures_rows(
    by_destination: std::collections::HashMap<String, Vec<schedule_query::DestinationDeparture>>,
    today: chrono::NaiveDate,
) -> Vec<serde_json::Value> {
    schedule_destination_departures_row_iter(by_destination, today).collect()
}

/// [`schedule_destination_departures_rows`], lazily: each row is built only
/// when the publish pulls it into a chunk (see
/// [`post_date_scoped_row_stream`] for why that matters), and each
/// destination's `Vec<DestinationDeparture>` is freed as soon as its rows
/// have been produced.
fn schedule_destination_departures_row_iter(
    by_destination: std::collections::HashMap<String, Vec<schedule_query::DestinationDeparture>>,
    today: chrono::NaiveDate,
) -> impl Iterator<Item = serde_json::Value> {
    by_destination
        .into_iter()
        .flat_map(move |(destination_crs, departures)| {
            departures
                .into_iter()
                .map(move |d| destination_departure_row(today, &destination_crs, &d))
        })
}

/// One `schedule_destination_departures` row.
fn destination_departure_row(
    today: chrono::NaiveDate,
    destination_crs: &str,
    d: &schedule_query::DestinationDeparture,
) -> serde_json::Value {
    serde_json::json!({
        "service_date": today,
        "destination_crs": destination_crs,
        "scheduled": d.scheduled,
        "day_offset": d.day_offset,
        "train_uid": d.uid,
        "origin_crs": d.origin_crs,
        "true_origin_crs": d.true_origin_crs,
        "calling_point_arrival": d.calling_point_arrival,
        "destination_arrival": d.destination_arrival,
        "destination_arrival_day_offset": d.destination_arrival_day_offset,
        "operator_atoc": d.operator_atoc,
        "headcode": d.headcode,
        "rsid": d.rsid,
        "public_departure": d.public_departure,
        "public_calling_point_arrival": d.public_calling_point_arrival,
        "public_destination_arrival": d.public_destination_arrival,
        "can_board": d.can_board,
        "can_alight": d.can_alight,
    })
}

/// The destination-keyed sibling of `publish_schedule_network_departures`
/// directly above: same one-batch-array POST shape, same `tiploc_to_crs`
/// map built from this cycle's already-resolved `tiploc_crs_records` (as
/// of this plan's Task 4 -- see
/// docs/superpowers/plans/2026-09-24-tiploc-crs-crosswalk-plan.md, and
/// `publish_schedule_network_departures`'s own doc comment for the same
/// switch), same log-and-continue error posture (a failed POST just means
/// this delivery's grouping is discarded and rebuilt when the next one
/// lands). See
/// docs/superpowers/specs/2026-09-07-train-listing-page-design.md,
/// Approach B, as revised by
/// docs/superpowers/specs/2026-09-07-train-listing-destination-search-sizing-design.md,
/// Approach C.
///
/// **Two deliberate differences from the sibling, both easy to "fix" back
/// by mistake:**
///
/// 1. `now` is `chrono::NaiveTime::MIN`, NOT `london_local_time_now()`.
///    That is not an oversight and it is not a placeholder -- it publishes
///    the WHOLE rail day, on purpose. The sibling's publish-time
///    `now`-forward filter is evaluated exactly once per CIF delivery
///    (roughly daily -- `poll_once` returns early unless the delivery
///    directory changed, `main.rs:101-107`), so whatever the clock happened
///    to read when the delivery landed becomes the boundary for the rest of
///    the day. For a next-10-per-station board that is a tolerable
///    staleness; for a destination search it silently empties the busiest
///    destinations by evening. So this product publishes everything and
///    `GET /public/trains/search` applies `scheduled >= now` at REQUEST
///    time, where the clock is actually correct. If you change this back to
///    `london_local_time_now()`, you reintroduce that bug. See the
///    addendum's §1.3.
/// 2. The rows are flat and uncapped (see
///    `schedule_destination_departures_rows`), so this is a much larger
///    body than the sibling's: ~377,000 objects, ~30MB. That is inside
///    `DefaultBodyLimit::max(100 * 1024 * 1024)`
///    (`crates/api/src/routes/mod.rs:86`) with ~3.3x headroom, but it is
///    sent in [`PUBLISH_CHUNK_ROWS`]-row chunks anyway, as one diff publish
///    -- see [`post_date_scoped_rows_in_chunks`] for the chunk contract.
#[expect(
    clippy::too_many_arguments,
    reason = "every sibling takes its inputs individually; see publish_schedule_line_population"
)]
async fn publish_schedule_destination_departures(
    sink: &impl PublishSink,
    config: &Config,
    index: &schedule_query::ScheduleIndex,
    today: chrono::NaiveDate,
    tiploc_crs_records: &[common::TiplocCrsRecord],
    window_has_schedules: bool,
    mut unchanged: Option<&mut unchanged::UnchangedDates<'_>>,
    outcome: &mut CycleOutcome,
) {
    let key = product::destination_departures(today);
    if outcome.is_published(&key) {
        return;
    }
    let tiploc_to_crs: std::collections::HashMap<String, String> = tiploc_crs_records
        .iter()
        .map(|r| {
            (
                schedule_query::normalize_tiploc(&r.tiploc).to_string(),
                r.crs.clone(),
            )
        })
        .collect();
    // Midnight, i.e. no publish-time `now`-forward filter at all -- see this
    // function's own doc comment, point 1. Deliberate; do not "fix".
    let now = common::time::ClockTime::MIN;

    // Rebuilt from the index on every attempt: the rows are produced lazily
    // and consumed by the publish, and each attempt is a fresh diff publish
    // under a new `publish_id` (see `publish_with_retry`).
    let result = publish_with_retry(sink, &config.publish_retry, &key, async || {
        let by_destination =
            schedule_query::departures_by_destination_crs(index, today.into(), now, &tiploc_to_crs);
        if let Some(unchanged) = unchanged.as_deref_mut() {
            let sorted = unchanged::sorted_departures(by_destination);
            return unchanged
                .publish_or_skip(
                    sink,
                    DatedProduct::DestinationDepartures,
                    today,
                    || {
                        sorted.iter().flat_map(|(destination_crs, departures)| {
                            departures
                                .iter()
                                .map(|d| destination_departure_row(today, destination_crs, d))
                        })
                    },
                    empty_publish(today, window_has_schedules),
                )
                .await;
        }
        let rows = schedule_destination_departures_row_iter(by_destination, today);
        post_date_scoped_row_stream(
            sink,
            DatedProduct::DestinationDepartures,
            rows,
            empty_publish(today, window_has_schedules),
        )
        .await
    })
    .await;
    match result {
        Ok(()) => outcome.succeeded(key),
        Err(err) => outcome.failed(key, &err),
    }
}

/// Pure row-building logic split out of `publish_schedule_calling_points_full`,
/// for the same "unit-testable without a mock HTTP server" reason
/// `schedule_network_departures_rows`/`schedule_destination_departures_rows`
/// exist as their own functions.
///
/// **Filters to genuinely public calling points (2026-09-25 fix).** Before
/// this change, every `LO`/`LI`/`LT` calling point of every non-cancelled
/// schedule was published here regardless of its CIF Activity code -- this
/// is the feed `crates/trip-planner`'s connection-graph builders read (via
/// `crates/api`'s `schedule_calling_points_full` table), so a request-stop,
/// set-down-only, pickup-only or genuinely not-advertised-to-the-public stop
/// was offered to the graph exactly like a real, boardable one, with no
/// signal distinguishing them. Reuses [`schedule_query::records::CallingPoint::is_public_pickup`]
/// -- the same Activity-code decode this crate's High/Medium pass already
/// built and proved for the departure-board/search paths
/// (`schedules_touching`, `departures_by_crs`, `departures_by_destination_crs`)
/// -- rather than re-deriving a second copy of the same activity-code table.
///
/// **`Terminate` calling points are always kept, regardless of
/// `is_public_pickup()`.** This is a deliberate asymmetry, not an oversight:
/// `is_public_pickup` answers "can a passenger BOARD here," and a schedule's
/// own terminating stop is where a passenger currently ON the train
/// ALIGHTS, not somewhere anyone boards to continue on this same service --
/// its real CIF Activity code is almost always `TF` ("train finishes"),
/// which is not one of [`schedule_query::records::CallingPoint`]'s pickup
/// codes (`T`/`TB`/`U`/`R`), so `is_public_pickup()` returns `false` for
/// essentially every real `Terminate` calling point that exists. Filtering
/// `Terminate` rows by boardability would therefore delete every schedule's
/// own destination from this feed -- breaking
/// `queries::list_schedule_calling_points_full_for_train`'s own documented
/// contract that "the schedule's own terminating calling point is already
/// one of these rows" (that function backs `journey::build_journey_stops`'s
/// fallback source), which is a strictly worse regression than the gap this
/// fix closes. A `Terminate` row genuinely marked not-advertised-to-the-public
/// (CIF's `N` code) is a real, currently-unhandled edge case this fix does
/// NOT attempt to solve -- this crate has no real-fixture evidence of one
/// occurring (every real `LT` fixture in this codebase's own tests decodes
/// `TF`), and inventing handling for an unverified shape would violate this
/// crate's own "no invented API details" convention; it is left as a known,
/// narrower gap rather than blessed as correct.
///
/// `seq` is re-numbered contiguously from 0 over the FILTERED sequence, not
/// the original one -- its only documented job is to preserve true stopping
/// order for `ORDER BY seq` (see `queries::ScheduleCallingPointsFullRow::seq`'s
/// own doc comment: "NOT a real CIF field, assigned at publish time"), which
/// a contiguous renumbering does exactly as well as a gappy one, with a
/// simpler on-the-wire shape.
// Test-only since 2026-09-26: production streams the lazy form below
// (`post_date_scoped_row_stream`); the existing tests pin both through this.
#[cfg(test)]
fn schedule_calling_points_full_rows(
    index: &schedule_query::ScheduleIndex,
    date: chrono::NaiveDate,
) -> Vec<serde_json::Value> {
    schedule_calling_points_full_row_iter(index, date).collect()
}

/// [`schedule_calling_points_full_rows`], lazily -- one schedule is resolved
/// at a time, as the publish pulls rows into a chunk (see
/// [`post_date_scoped_row_stream`]).
fn schedule_calling_points_full_row_iter(
    index: &schedule_query::ScheduleIndex,
    date: chrono::NaiveDate,
) -> impl Iterator<Item = serde_json::Value> + '_ {
    calling_point_rows_of(index, index.uids(), date)
}

/// [`schedule_calling_points_full_row_iter`] for `uids`, in their order.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "a schedule has at most a few hundred calling points"
)]
fn calling_point_rows_of<'a>(
    index: &'a schedule_query::ScheduleIndex,
    uids: impl Iterator<Item = &'a str> + 'a,
    date: chrono::NaiveDate,
) -> impl Iterator<Item = serde_json::Value> + 'a {
    uids.filter_map(move |uid| index.schedule_for_uid(uid, date.into()))
        .filter(|resolved| !resolved.cancelled)
        .flat_map(move |resolved| {
            // Every call a passenger may use in EITHER direction (a
            // set-down-only stop is kept, flagged `can_board: false`), every
            // passing point (for the detailed working-timetable view), and
            // the terminus. Operational and not-advertised stops stay out.
            let public_calling_points = resolved.calling_points.iter().filter(|cp| {
                cp.can_board()
                    || cp.can_alight()
                    || cp.is_pass()
                    || cp.kind == schedule_query::CallingPointKind::Terminate
            });
            let rows: Vec<serde_json::Value> = public_calling_points
                .enumerate()
                .map(|(seq, cp)| {
                    let kind = match cp.kind {
                        schedule_query::CallingPointKind::Origin => "origin",
                        schedule_query::CallingPointKind::Intermediate => "intermediate",
                        schedule_query::CallingPointKind::Terminate => "terminate",
                    };
                    serde_json::json!({
                        "service_date": date,
                        "uid": resolved.uid,
                        "seq": seq as i32,
                        "tiploc": schedule_query::normalize_tiploc(&cp.tiploc).to_string(),
                        "kind": kind,
                        "booked_arrival": cp.booked_arrival,
                        "booked_departure": cp.booked_departure,
                        "day_offset": cp.day_offset,
                        // CIF booked platform (`None` -> JSON null) -- see
                        // `schedule_query::records::CallingPoint::platform`.
                        "platform": cp.platform,
                        // Public times, exact working times (`:30` for a
                        // half-minute; `working_pass` only on a passing
                        // point) and direction. See
                        // docs/superpowers/specs/2026-10-01-working-vs-public-times-design.md.
                        "public_arrival": cp.public_arrival,
                        "public_departure": cp.public_departure,
                        "working_arrival": cp.working_arrival(),
                        "working_departure": cp.working_departure(),
                        "working_pass": cp.working_pass(),
                        "can_board": cp.can_board(),
                        "can_alight": cp.can_alight(),
                        "request_stop": cp.is_request_stop(),
                    })
                })
                .collect();
            rows
        })
}

/// Publishes this cycle's whole-network resolved calling points for `date`
/// -- the literal, un-bucketed persistence Phase 2 of the dynamic
/// trip-planning plan adds (see that plan's Task 1). Unlike
/// `publish_schedule_destination_departures`'s own bucketed/flattened
/// shape, this emits every calling point of every non-cancelled schedule,
/// in order, with no `now`-forward filter at all (a trip-planning query
/// needs the WHOLE day, including departures already in the past relative
/// to publish time, since the traveller picks their own date/time at query
/// time, not at publish time -- same reasoning as
/// `publish_schedule_destination_departures`'s own `NaiveTime::MIN`, see
/// that function's doc comment, point 1).
///
/// **Chunked as of 2026-09-25**, via [`post_date_scoped_rows_in_chunks`] --
/// the `rows.chunks(50_000)` fallback this doc comment previously described as
/// a follow-up "just this loop change" away is now what actually runs, on every
/// publish, rather than waiting for a measurement to force it. This is the
/// largest product this service publishes (every `LO`/`LI`/`LT` calling point
/// of every non-cancelled schedule, including the passing points and junction
/// TIPLOCs its departure-bearing sibling excludes, so realistically 2-3x that
/// sibling's ~377,000 rows per date) and it publishes eight dates per cycle,
/// which put a single un-chunked POST plausibly at or over `api`'s
/// `DefaultBodyLimit::max(100 * 1024 * 1024)` (`crates/api/src/routes/mod.rs`)
/// and/or this crate's 30s `REQUEST_TIMEOUT`. See [`PUBLISH_CHUNK_ROWS`] for
/// the sizing and [`post_date_scoped_rows_in_chunks`] for the chunk contract
/// (`publish_id`/`first_chunk`/`last_chunk`/`total_rows`)
/// that keeps chunking from turning into per-chunk data loss.
///
/// **Non-public calling points are filtered out before publish (2026-09-25;
/// separate from and in addition to the 2026-09-25 chunking change above).**
/// See [`schedule_calling_points_full_rows`], the pure row-building function
/// this now delegates to, for the full reasoning -- this product feeds the
/// dynamic trip-planning connections graph (`crates/trip-planner`), and
/// before this fix it published every stop CIF marks non-public (a
/// set-down-only, pickup-only, operational or not-advertised stop)
/// alongside every genuinely boardable one, with nothing distinguishing
/// them on the wire. A connections graph built directly off that feed could
/// offer to route a passenger through a stop CIF says they can never
/// actually board or alight at.
async fn publish_schedule_calling_points_full(
    sink: &impl PublishSink,
    config: &Config,
    index: &schedule_query::ScheduleIndex,
    date: chrono::NaiveDate,
    window_has_schedules: bool,
    mut unchanged: Option<&mut unchanged::UnchangedDates<'_>>,
    outcome: &mut CycleOutcome,
) {
    let key = product::calling_points_full(date);
    if outcome.is_published(&key) {
        return;
    }
    // A fresh lazy row iterator (and so a fresh `publish_id`) per attempt --
    // see `publish_with_retry`.
    let result = publish_with_retry(sink, &config.publish_retry, &key, async || {
        if let Some(unchanged) = unchanged.as_deref_mut() {
            let uids = unchanged.uids();
            return unchanged
                .publish_or_skip(
                    sink,
                    DatedProduct::CallingPointsFull,
                    date,
                    || calling_point_rows_of(index, uids.iter().copied(), date),
                    empty_publish(date, window_has_schedules),
                )
                .await;
        }
        let rows = schedule_calling_points_full_row_iter(index, date);
        post_date_scoped_row_stream(
            sink,
            DatedProduct::CallingPointsFull,
            rows,
            empty_publish(date, window_has_schedules),
        )
        .await
    })
    .await;
    match result {
        Ok(()) => outcome.succeeded(key),
        Err(err) => outcome.failed(key, &err),
    }
}

/// One `schedule_services` row per non-cancelled schedule running on
/// `date` -- the STP winner's service mode (see
/// [`schedule_query::service_mode`]) and the CIF facts it was derived from.
/// Sorted by uid so a republish of an unchanged day is byte-identical.
fn schedule_services_rows(
    index: &schedule_query::ScheduleIndex,
    date: chrono::NaiveDate,
) -> Vec<serde_json::Value> {
    let mut resolved: Vec<schedule_query::ResolvedSchedule> = index
        .uids()
        .filter_map(|uid| index.schedule_for_uid(uid, date.into()))
        .filter(|resolved| !resolved.cancelled)
        .collect();
    resolved.sort_unstable_by(|a, b| a.uid.cmp(&b.uid));
    resolved
        .iter()
        .map(|resolved| {
            serde_json::json!({
                "service_date": date,
                "uid": resolved.uid,
                "mode": resolved.service_mode().as_str(),
                "train_status": resolved.train_status.map(String::from),
                "train_category": resolved.train_category.as_deref(),
                "headcode": resolved.headcode,
                "rsid": resolved.rsid,
                "operator_atoc": resolved.operator_atoc,
                "stp": stp_code(resolved.stp_indicator),
            })
        })
        .collect()
}

/// The CIF letter for a published (never cancelled) STP indicator.
fn stp_code(stp: schedule_query::StpIndicator) -> &'static str {
    match stp {
        schedule_query::StpIndicator::Permanent => "P",
        schedule_query::StpIndicator::Overlay => "O",
        schedule_query::StpIndicator::New => "N",
        schedule_query::StpIndicator::Cancellation => "C",
    }
}

/// Publishes [`schedule_services_rows`] for `date` in one request (a day is
/// ~30k narrow rows; `api` replaces the date atomically). An empty day is
/// published as empty only when the window has schedules at all (PL-14,
/// the same guard as the chunked products); otherwise nothing is sent, the
/// previous rows stay, and the product is recorded as failed.
async fn publish_schedule_services(
    sink: &impl PublishSink,
    config: &Config,
    index: &schedule_query::ScheduleIndex,
    date: chrono::NaiveDate,
    window_has_schedules: bool,
    outcome: &mut CycleOutcome,
) {
    let key = product::services(date);
    if outcome.is_published(&key) {
        return;
    }
    let rows = schedule_services_rows(index, date);
    if rows.is_empty() && !window_has_schedules {
        outcome.failed(
            key,
            &anyhow::Error::new(RefusedToClear(
                "no schedule_services rows for this date or any date of the publish window; \
                 not clearing the date's previous rows"
                    .to_string(),
            )),
        );
        return;
    }
    let result = publish_with_retry(sink, &config.publish_retry, &key, async || {
        Ok(sink.services(date, &rows).await?)
    })
    .await;
    match result {
        Ok(()) => outcome.succeeded(key),
        Err(err) => outcome.failed(key, &err),
    }
}

/// The CIF associations in force on `date`
/// ([`schedule_query::AssociationIndex::on_date`]) as `schedule_associations`
/// rows.
fn schedule_associations_rows(
    associations: &schedule_query::AssociationIndex,
    date: chrono::NaiveDate,
) -> Vec<serde_json::Value> {
    associations
        .on_date(date.into())
        .into_iter()
        .map(|association| {
            serde_json::json!({
                "service_date": date,
                "main_uid": association.main_uid,
                "assoc_uid": association.assoc_uid,
                "assoc_service_date": association.assoc_service_date,
                "category": association.category.code(),
                "tiploc": association.tiploc,
            })
        })
        .collect()
}

/// Publishes [`schedule_associations_rows`] for `date`, best effort
/// (DS-152): they only cap the late-start prediction, so a failure is
/// logged and counted (the sink's `associations` operation) and never
/// holds the delivery back; the date's old rows stay until the next
/// publish. A delivery with no `AA` record at all publishes nothing,
/// rather than clearing every date.
async fn publish_schedule_associations(
    sink: &impl PublishSink,
    associations: &schedule_query::AssociationIndex,
    date: chrono::NaiveDate,
) {
    if associations.is_empty() {
        return;
    }
    let rows = schedule_associations_rows(associations, date);
    match sink.associations(date, &rows).await {
        Ok(()) => {
            tracing::info!(%date, rows = rows.len(), "published schedule associations");
        }
        Err(err) => {
            tracing::warn!(%date, error = %err, "could not publish schedule associations; the date keeps its previous ones");
        }
    }
}

/// The CIF `booked_departure`/`booked_arrival` fields
/// (`schedule_query::records::CallingPoint`'s own doc) are Europe/London
/// LOCAL civil time, not UTC -- comparing them against a naive
/// `chrono::Utc::now().time()` would be wrong by an hour for the ~7 months
/// of British Summer Time. Resolves the design doc's Open Question 1:
/// unlike `crates/api/src/data/eta_blend.rs::london_to_utc` (which resolves
/// a NAIVE local datetime to UTC, and therefore has to handle the
/// ambiguous-hour/nonexistent-hour DST edge cases via `LocalResult`), this
/// goes the other way -- FROM a known UTC instant TO its local
/// Europe/London clock time via `DateTime::with_timezone`, which is always
/// exactly one unambiguous answer.
fn london_local_time_at(instant: chrono::DateTime<chrono::Utc>) -> chrono::NaiveTime {
    common::zone::london_time(instant)
}

fn london_local_time_now() -> chrono::NaiveTime {
    london_local_time_at(utc_now())
}

/// The current instant behind [`london_local_time_now`] and
/// [`london_local_date_now`]: the system clock, except in a test that has
/// pinned this thread's clock with [`test_clock::pin`].
fn utc_now() -> chrono::DateTime<chrono::Utc> {
    #[cfg(test)]
    if let Some(pinned) = test_clock::pinned() {
        return pinned;
    }
    chrono::Utc::now()
}

/// The test seam for [`utc_now`]. Thread-local, so a pin is seen by its own
/// test only: `#[tokio::test]`'s default current-thread runtime runs the
/// whole test, publish cycle included, on the test's thread, while other
/// tests running in parallel keep the real clock.
#[cfg(test)]
mod test_clock {
    use std::cell::Cell;

    thread_local! {
        static PINNED: Cell<Option<chrono::DateTime<chrono::Utc>>> = const { Cell::new(None) };
    }

    pub(super) fn pinned() -> Option<chrono::DateTime<chrono::Utc>> {
        PINNED.with(Cell::get)
    }

    /// Unpins (restores the previous pin) when dropped.
    #[must_use = "the clock is unpinned when the guard is dropped"]
    pub(super) struct Pin(Option<chrono::DateTime<chrono::Utc>>);

    impl Drop for Pin {
        fn drop(&mut self) {
            PINNED.with(|cell| cell.set(self.0));
        }
    }

    /// Pins this thread's clock to `at` for the guard's lifetime.
    pub(super) fn pin(at: chrono::DateTime<chrono::Utc>) -> Pin {
        Pin(PINNED.with(|cell| cell.replace(Some(at))))
    }

    /// Pins this thread's clock to `time` London-local on the (real)
    /// London-local date today, so a fixture built around today's date
    /// still resolves while times of day stop depending on when the test
    /// runs. `time` must not fall in a DST-transition hour (01:00-02:00).
    pub(super) fn pin_london_today_at(time: chrono::NaiveTime) -> Pin {
        let today = super::london_local_date_at(chrono::Utc::now());
        let local = today.and_time(time);
        let common::zone::LocalTime::Single(at) = common::zone::london_resolve(local) else {
            panic!("{local} is not a single London-local time");
        };
        pin(at)
    }
}

/// The London-local CALENDAR DATE at `instant` -- the date half of
/// [`london_local_time_at`] directly above, and the date every CIF-derived
/// product is published under (`publish_cif_derived_products`'s `today`).
///
/// `publish_cif_derived_products` used `chrono::Utc::now().date_naive()` until
/// 2026-09-25. For the ~7 months of British Summer Time that is the WRONG
/// DATE for a full hour every night: between 00:00 and 01:00 BST the UTC date
/// is still yesterday's. The sibling `schedule-ingest` container has always
/// decided its own equivalent day question in London-local time
/// (`Utc::now().with_timezone(&London)`), so for that hour the two containers
/// in the same Pod disagreed about which rail day a delivery belonged to, and
/// a cycle that ran inside it published today's timetable under yesterday's
/// `service_date` -- overwriting a complete day with a day of data that does
/// not belong to it, and leaving the real current day unpublished. Not
/// theoretical for the products in question: `schedule-ingest`'s deliveries
/// genuinely land in the evening/overnight window.
///
/// Same `DateTime::with_timezone` direction as [`london_local_time_at`], so
/// the same "always exactly one unambiguous answer" reasoning applies -- no
/// `LocalResult` handling is needed here either.
fn london_local_date_at(instant: chrono::DateTime<chrono::Utc>) -> chrono::NaiveDate {
    common::zone::london_date(instant)
}

fn london_local_date_now() -> chrono::NaiveDate {
    london_local_date_at(utc_now())
}

/// Every catalogued line with at least one station resolvable to a real,
/// CIF-derived TIPLOC via `crs_to_tiploc` (built from this cycle's own
/// `stanox_crs_records` by `crs_to_tiploc_map`) -- a line with zero
/// resolvable TIPLOCs trivially produces an empty `schedules_touching`
/// result, harmless (if pointless) to publish, so this doesn't bother
/// filtering it out for correctness, only to avoid a wasted POST.
///
/// As of the 2026-09-09 tiploc-schedule-matching-gap fix, this predicate no
/// longer looks at the TOML `tiploc` field at all (previously: "a line with
/// at least one `tiploc`-bearing station"). That field is hand-curated,
/// optional, and largely absent -- 39 of 109 `lines/*.toml` files have it
/// set on precisely zero stations (all of `ScotRail`, Southeastern,
/// Merseyrail, London Overground, Heathrow Express, and others) -- so
/// gating a whole line's publish on it silently dropped
/// `schedule_line_population` for those lines entirely, even though the
/// real `stanox_crs` table (this function's new `crs_to_tiploc` input) had
/// everything needed to resolve them. The TOML `tiploc` field is now purely
/// documentation/display metadata; see `lines/SCHEMA.md`.
fn lines_to_publish<'a>(
    lines: &'a [common::LineDefinition],
    crs_to_tiploc: &std::collections::HashMap<String, Vec<String>>,
) -> impl Iterator<Item = &'a common::LineDefinition> {
    lines.iter().filter(move |l| {
        l.stations
            .iter()
            .any(|s| crs_to_tiploc.contains_key(&s.crs.to_uppercase()))
    })
}

/// How many rows go in one POST to a date-scoped, wholesale-replace ingest
/// route (`/schedule-destination-departures`,
/// `/schedule-calling-points-full`).
///
/// 50,000 is the figure both those products' own doc comments have carried as
/// the documented-but-unimplemented fallback since they were written
/// (`for chunk in rows.chunks(50_000)`), now implemented. At the ~100 bytes
/// per destination-departures row that product's sizing design measured, one
/// chunk is roughly 5MB of JSON -- about 5% of `api`'s
/// `DefaultBodyLimit::max(100 * 1024 * 1024)` (`crates/api/src/routes/mod.rs`)
/// and small enough that a single chunk comfortably fitted inside the
/// retired HTTP sink's 30-second request timeout, which was the limit that
/// actually bound first.
///
/// **Why this was closed proactively rather than after a failure.**
/// `schedule_calling_points_full` emits every `LO`/`LI`/`LT` calling point of
/// every non-cancelled schedule -- including passing points and junction
/// TIPLOCs that its sibling `schedule_destination_departures` (departure-
/// bearing calling points only) excludes -- so it is realistically 2-3x that
/// product's ~377,000 rows per date, and it publishes EIGHT dates per cycle.
/// A single un-chunked POST of that was plausibly at or over the 100MB body
/// limit and/or the 30s client timeout, and the failure mode was invisible:
/// one `error!` line, then (before this same commit's `CycleOutcome` fix) no
/// retry until the next delivery.
const PUBLISH_CHUNK_ROWS: usize = 50_000;

/// [`PUBLISH_CHUNK_ROWS`], or what a test set to split small dates.
fn publish_chunk_rows() -> usize {
    #[cfg(test)]
    if let Some(rows) = unchanged::test_chunk_rows::get() {
        return rows;
    }
    PUBLISH_CHUNK_ROWS
}

/// POSTs `rows` to a date-scoped, wholesale-replace ingest route in
/// [`PUBLISH_CHUNK_ROWS`]-sized chunks, as ONE publish that `api` applies as
/// a diff.
///
/// **The contract (diff protocol, 2026-09-26).** Every chunk carries the same
/// freshly generated `publish_id` (see [`new_publish_id`]); the last chunk
/// additionally carries `last_chunk=true&total_rows=<rows.len()>`. `api`
/// upserts each chunk's rows without rewriting the ones that did not change,
/// remembers every chunk's keys under `publish_id`, and -- on the last chunk
/// only, and only if it staged exactly `total_rows` keys -- deletes the
/// date's rows this publish did not carry (`queries::SchedulePublishPart` in
/// `crates/api`). This replaced a delete-the-whole-date-then-reinsert publish
/// that left the target tables' indexes 52-66% bloated in production.
///
/// **`first_chunk`** marks the chunk on which `api` discards staged keys
/// left by an abandoned earlier publish of the date. (It also once told an
/// `api` predating `publish_id` which chunk cleared the date; `api` dropped
/// that legacy path with F-LEGACY on 2026-09-27 and now answers 400 to a
/// chunk without `publish_id`.)
///
/// **An empty date (PL-14)** is one POST with no rows, `total_rows=0` and
/// `service_date`, so `api` deletes the date's previous rows -- see
/// [`EmptyPublish`].
///
/// **Partial-date exposure.** Each chunk is its own transaction on the `api`
/// side. Under the diff protocol a failure part way through a date (chunk 5
/// of 12 times out) leaves the date holding the previous publish's rows plus
/// chunks 1-4's upserts, with nothing deleted -- never an emptied or
/// half-populated date. The failure is recorded on [`CycleOutcome`], the
/// delivery marker does not advance, and the next cycle republishes the
/// whole date under a new `publish_id` (whose first chunk discards the
/// abandoned publish's staged keys).
// Test-only since 2026-09-26: production streams the lazy form below
// (`post_date_scoped_row_stream`); the existing tests pin both through this.
#[cfg(test)]
async fn post_date_scoped_rows_in_chunks(
    sink: &sink::fake::FakePublishSink,
    rows: &[serde_json::Value],
) -> anyhow::Result<()> {
    post_date_scoped_row_stream(
        sink,
        DatedProduct::CallingPointsFull,
        rows.iter().cloned(),
        EmptyPublish::Clear(chrono::NaiveDate::from_ymd_opt(2026, 9, 27).expect("valid date")),
    )
    .await
}

/// [`post_date_scoped_rows_in_chunks`], pulling rows from an iterator one
/// chunk at a time instead of from a fully materialized slice -- the same
/// chunks, URLs and contract, byte for byte.
///
/// **Why (2026-09-26 production OOM).** Each per-date publish used to build
/// EVERY row for the date as a `serde_json::Value` (~2KB apiece once every
/// key is its own heap `String` in its own map) before `POSTing` the first
/// chunk -- several hundred MB per date for
/// `schedule_destination_departures`, on top of the resident
/// `ScheduleIndex`, and the exact point production's `reference` container
/// was `OOMKilled`. Built lazily, at most one [`PUBLISH_CHUNK_ROWS`] chunk of
/// rows exists at a time.
///
/// `total_rows` on the last chunk is the running count, which is exact:
/// a chunk is known to be the last when the iterator has nothing left after
/// filling it. The chunk count in an error message is exact when the
/// iterator's size hint is (always, for the slice wrapper above) and `?`
/// otherwise.
///
/// Each chunk goes to `sink` ([`PublishSink::publish_part`]). A final-chunk
/// failure that
/// [`SinkError::defers_final_chunk`] (`Busy` or `Timeout`: the delete may
/// still be running, or just timed out) is returned as
/// [`DeferToNextCycle`]; any other failure keeps its [`SinkError`] under
/// the chunk's context, for `sink::classify`.
async fn post_date_scoped_row_stream(
    sink: &impl PublishSink,
    product: DatedProduct,
    rows: impl Iterator<Item = serde_json::Value>,
    empty: EmptyPublish,
) -> anyhow::Result<()> {
    publish_row_stream(sink, product, rows, empty, None)
        .await
        .map(drop)
}

/// [`post_date_scoped_row_stream`], with the date's digest for the final
/// chunk to store ([`unchanged`]; `None` stores nothing). Returns how many
/// rows the publish wrote and deleted.
async fn publish_row_stream(
    sink: &impl PublishSink,
    product: DatedProduct,
    rows: impl Iterator<Item = serde_json::Value>,
    empty: EmptyPublish,
    digest: Option<sink::DatedDigest>,
) -> anyhow::Result<u64> {
    let chunk_rows = publish_chunk_rows();
    let noun = product.noun();
    let mut rows = rows.peekable();
    let exact_total = match rows.size_hint() {
        (lower, Some(upper)) if lower == upper => Some(lower),
        _ => None,
    };

    // PL-14: a date with no rows is published as exactly that -- one chunk
    // with no rows that is both the first and the final chunk
    // (`total_rows=0`) and names its `service_date`, so the sink deletes
    // the previous publish's rows for the date instead of keeping them as
    // stale data. Unless the caller says the whole window looks broken
    // (`EmptyPublish::Refuse`), in which case nothing is sent and the
    // previous rows stay.
    if rows.peek().is_none() {
        let service_date = match empty {
            EmptyPublish::Clear(service_date) => service_date,
            EmptyPublish::Refuse => {
                return Err(anyhow::Error::new(RefusedToClear(format!(
                    "no {noun} for this date and none for any date of the publish window; not \
                     clearing the date's previous rows"
                ))));
            }
        };
        let publish_id = new_publish_id();
        let part = ChunkPart {
            publish_id: &publish_id,
            first_chunk: true,
            final_total_rows: Some(0),
            empty_service_date: Some(service_date),
            digest,
        };
        sink.ensure_run_lock_held()
            .await
            .map_err(anyhow::Error::new)?;
        return sink.publish_part(product, &[], part).await.map_err(|err| {
            if err.defers_final_chunk() {
                anyhow::Error::new(DeferToNextCycle(format!(
                    "empty publish of {noun} for {service_date} failed: {err}"
                )))
            } else {
                anyhow::Error::new(err)
                    .context(format!("empty publish of {noun} for {service_date} failed"))
            }
        });
    }

    let publish_id = new_publish_id();
    let mut posted_rows = 0usize;
    let mut index = 0usize;
    let mut changed = 0u64;
    let mut chunk: Vec<serde_json::Value> = Vec::with_capacity(chunk_rows);
    loop {
        chunk.clear();
        chunk.extend(rows.by_ref().take(chunk_rows));
        let last_chunk = rows.peek().is_none();
        let first_chunk = index == 0;
        posted_rows += chunk.len();
        let final_total_rows = last_chunk.then_some(posted_rows);
        let chunk_count = if last_chunk {
            (index + 1).to_string()
        } else {
            exact_total.map_or_else(
                || "?".to_string(),
                |total| total.div_ceil(chunk_rows).to_string(),
            )
        };
        let part = ChunkPart {
            publish_id: &publish_id,
            first_chunk,
            final_total_rows,
            empty_service_date: None,
            digest: digest.filter(|_| last_chunk),
        };
        // Every chunk: the final one deletes what the date no longer has.
        sink.ensure_run_lock_held()
            .await
            .map_err(anyhow::Error::new)?;
        changed += sink
            .publish_part(product, &chunk, part)
            .await
            .map_err(|err: SinkError| {
                let message = format!(
                    "chunk {}/{chunk_count} ({} rows, first_chunk={first_chunk}, \
                     publish_id={publish_id}) failed: {err}",
                    index + 1,
                    chunk.len(),
                );
                if last_chunk && err.defers_final_chunk() {
                    anyhow::Error::new(DeferToNextCycle(message))
                } else {
                    // `context`, not a fresh error: the `SinkError`
                    // underneath must survive for `sink::classify`
                    // (DQ6/SCHED-1).
                    anyhow::Error::new(err).context(message)
                }
            })?;
        if last_chunk {
            return Ok(changed);
        }
        index += 1;
    }
}

/// [`EmptyPublish`] for `date`, given whether any date of the publish window
/// has schedules.
fn empty_publish(date: chrono::NaiveDate, window_has_schedules: bool) -> EmptyPublish {
    if window_has_schedules {
        EmptyPublish::Clear(date)
    } else {
        EmptyPublish::Refuse
    }
}

/// A publish id for [`post_date_scoped_rows_in_chunks`]: unique per publish
/// (wall-clock nanoseconds plus a per-process counter, so two publishes in
/// the same nanosecond -- or after a clock step -- still differ), and made of
/// URL-safe characters only, so it needs no percent-encoding.
fn new_publish_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    format!("sr-{nanos}-{}-{sequence}", std::process::id())
}

/// Best-effort extraction of the digits embedded in a real delivery's own
/// MCA filename (e.g. `942` from `RJTTF942MCA.txt`) -- see this function's
/// one call site for why this is informational only, never used to decide
/// delivery identity/recency.
fn embedded_sequence_number(mca_path: &std::path::Path) -> Option<i32> {
    let name = mca_path.file_name()?.to_str()?;
    let digits = name.strip_prefix("RJTTF")?.strip_suffix("MCA.txt")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod poll_interval_tests {
    use super::*;

    /// Regression for the "L1 -- `MissedTickBehavior::Burst` still default"
    /// finding: this poller's own interval must opt into `Delay`, not
    /// leave `Burst` as the default, so an overrun cycle doesn't fire a
    /// burst of back-to-back catch-up cycles.
    #[tokio::test]
    async fn poll_interval_defaults_to_delay_not_burst_on_a_missed_tick() {
        let interval = poll_interval(60);
        assert_eq!(
            interval.missed_tick_behavior(),
            tokio::time::MissedTickBehavior::Delay
        );
    }
}

#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    reason = "test code: casts of small known test values; scenario tests read top to bottom"
)]
mod poll_once_tests {
    use super::sink::fake::{self, Fail, FakePublishSink};
    use super::*;

    #[test]
    fn read_prefixed_lines_extracts_only_matching_lines_from_a_mixed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.txt");
        std::fs::write(
            &path,
            "HDsomething\nTIEUSTON 00144400NLONDON EUSTON             724102893EUSLONDON EUSTON           \nBSsomeschedule\n",
        )
        .unwrap();

        let ti_text = read_prefixed_lines(&path, "TI").unwrap();
        assert_eq!(ti_text.lines().count(), 1);
        assert!(ti_text.starts_with("TIEUSTON"));

        let records = parser::parse_ti_lines(&ti_text);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tiploc, "EUSTON");
    }

    #[test]
    fn embedded_sequence_number_parses_the_real_filename_shape() {
        assert_eq!(
            embedded_sequence_number(std::path::Path::new("RJTTF942MCA.txt")),
            Some(942)
        );
        assert_eq!(
            embedded_sequence_number(std::path::Path::new("/some/dir/RJTTF1MCA.txt")),
            Some(1)
        );
    }

    #[test]
    fn embedded_sequence_number_is_none_for_a_non_matching_shape() {
        assert_eq!(
            embedded_sequence_number(std::path::Path::new("not-a-real-name.txt")),
            None
        );
        assert_eq!(
            embedded_sequence_number(std::path::Path::new("RJTTFabcMCA.txt")),
            None
        );
    }

    fn fixture_line(id: &str, stations: Vec<common::Station>) -> common::LineDefinition {
        common::LineDefinition {
            id: id.to_string(),
            name: id.to_string(),
            mode: "rail".to_string(),
            category: "national-rail".to_string(),
            operators: vec![],
            stations,
            sample_stations: vec![],
            match_keywords: vec![],
            excluded_keywords: vec![],
            severity_overrides: std::collections::HashMap::new(),
            destination_crs_filter: vec![],
            headcode_prefixes: vec![],
            full_coverage_enabled: false,
            pass_through: Vec::new(),
            crs_aliases: std::collections::BTreeMap::new(),
            trunk_for: Vec::new(),
            opens: None,
        }
    }

    fn fixture_station(crs: &str, tiploc: Option<&str>) -> common::Station {
        common::Station {
            crs: crs.to_string(),
            tiploc: tiploc.map(str::to_string),
            role: "minor".to_string(),
            segment: None,
        }
    }

    /// Builds the real, CIF-derived `crs_to_tiploc` map `lines_to_publish`/
    /// `line_tiplocs` now consult, straight from `(crs, tiploc)` pairs --
    /// deliberately NOT built via `crs_to_tiploc_map` itself in most of
    /// these tests, so the fixture doesn't depend on the function under
    /// test.
    fn fixture_crs_to_tiploc(
        pairs: &[(&str, &str)],
    ) -> std::collections::HashMap<String, Vec<String>> {
        let mut map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for (crs, tiploc) in pairs {
            map.entry(crs.to_uppercase())
                .or_default()
                .push((*tiploc).to_string());
        }
        map
    }

    /// A minimal, real-shaped `TiplocCrsRecord` for `crs_to_tiploc_map`
    /// tests -- `stanox`/`station_name` are filled with placeholder values
    /// since those two fields don't participate in `crs_to_tiploc_map`'s
    /// own logic at all.
    fn fixture_tiploc_crs_record(tiploc: &str, crs: &str) -> common::TiplocCrsRecord {
        common::TiplocCrsRecord {
            tiploc: tiploc.to_string(),
            crs: crs.to_string(),
            station_name: format!("{crs} TEST STATION"),
            stanox: "00000".to_string(),
            source_sequence: 1,
            change_time_minutes: None,
        }
    }

    #[test]
    fn forward_publish_dates_returns_today_through_today_plus_n_inclusive() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 9).unwrap();
        let dates = forward_publish_dates(today, 3);
        assert_eq!(
            dates,
            vec![
                chrono::NaiveDate::from_ymd_opt(2026, 9, 9).unwrap(),
                chrono::NaiveDate::from_ymd_opt(2026, 9, 10).unwrap(),
                chrono::NaiveDate::from_ymd_opt(2026, 9, 11).unwrap(),
                chrono::NaiveDate::from_ymd_opt(2026, 9, 12).unwrap(),
            ],
            "today plus 0..=3 days, in order, today first"
        );
    }

    #[test]
    fn forward_publish_dates_with_zero_forward_days_is_just_today() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 9).unwrap();
        assert_eq!(forward_publish_dates(today, 0), vec![today]);
    }

    #[test]
    fn lines_to_publish_includes_a_line_with_at_least_one_real_cif_tiploc_bearing_station() {
        let lines = vec![fixture_line(
            "zzz-with-tiploc",
            vec![
                fixture_station("ZZA", None),
                fixture_station("ZZB", Some("ZZBTPL")),
            ],
        )];
        let crs_to_tiploc = fixture_crs_to_tiploc(&[("ZZB", "ZZBTPL")]);
        let published: Vec<&str> = lines_to_publish(&lines, &crs_to_tiploc)
            .map(|l| l.id.as_str())
            .collect();
        assert_eq!(published, vec!["zzz-with-tiploc"]);
    }

    #[test]
    fn lines_to_publish_excludes_a_line_with_no_real_cif_tiploc_bearing_station_at_all() {
        let lines = vec![fixture_line(
            "zzz-no-tiploc",
            vec![fixture_station("ZZA", None), fixture_station("ZZB", None)],
        )];
        let crs_to_tiploc = fixture_crs_to_tiploc(&[]);
        let published: Vec<&str> = lines_to_publish(&lines, &crs_to_tiploc)
            .map(|l| l.id.as_str())
            .collect();
        assert_eq!(published, [] as [&str; 0]);
    }

    /// The actual regression test for the tiploc-schedule-matching-gap bug
    /// (2026-09-09): a station whose TOML entry carries no `tiploc` at all
    /// -- exactly the 39-of-109 `lines/*.toml` files case the live-
    /// production investigation found -- must still be published, because
    /// its real TIPLOC comes from the CIF-derived `crs_to_tiploc` map, not
    /// from this TOML field. Before this fix, `lines_to_publish` looked
    /// only at `s.tiploc.is_some()`, so this exact line (no station has a
    /// TOML `tiploc`) would have been silently dropped from
    /// `schedule_line_population` entirely, even with a matching real
    /// `stanox_crs` record for ZZA.
    #[test]
    fn lines_to_publish_includes_a_line_whose_toml_has_no_tiploc_but_has_a_real_cif_tiploc_record()
    {
        let lines = vec![fixture_line(
            "zzz-toml-tiploc-less-but-real",
            vec![fixture_station("ZZA", None)],
        )];
        let crs_to_tiploc = fixture_crs_to_tiploc(&[("ZZA", "ZZATPL")]);
        let published: Vec<&str> = lines_to_publish(&lines, &crs_to_tiploc)
            .map(|l| l.id.as_str())
            .collect();
        assert_eq!(published, vec!["zzz-toml-tiploc-less-but-real"]);
    }

    #[test]
    fn line_tiplocs_resolves_from_the_real_crs_to_tiploc_map_not_the_toml_field() {
        let line = fixture_line(
            "zzz-mixed",
            vec![
                fixture_station("ZZA", None), // no TOML tiploc, but a real CIF record
                fixture_station("ZZB", Some("ZZB-TOML-TPL")), // TOML tiploc is ignored now
            ],
        );
        let crs_to_tiploc =
            fixture_crs_to_tiploc(&[("ZZA", "ZZA-REAL-TPL"), ("ZZB", "ZZB-REAL-TPL")]);
        let mut tiplocs = line_tiplocs(&line, &crs_to_tiploc);
        tiplocs.sort_unstable();
        assert_eq!(tiplocs, vec!["ZZA-REAL-TPL", "ZZB-REAL-TPL"]);
    }

    #[test]
    fn line_tiplocs_can_resolve_multiple_real_tiplocs_for_one_crs() {
        // A CRS can map to more than one real STANOX/TIPLOC (e.g. different
        // platforms/areas of one physical station) -- see
        // `crs_to_tiploc_map`'s own doc comment.
        let line = fixture_line("zzz-multi", vec![fixture_station("ZZA", None)]);
        let crs_to_tiploc = fixture_crs_to_tiploc(&[("ZZA", "ZZA-ONE"), ("ZZA", "ZZA-TWO")]);
        let mut tiplocs = line_tiplocs(&line, &crs_to_tiploc);
        tiplocs.sort_unstable();
        assert_eq!(tiplocs, vec!["ZZA-ONE", "ZZA-TWO"]);
    }

    #[test]
    fn crs_to_tiploc_map_inverts_stanox_crs_records_uppercasing_the_crs_key() {
        let records = vec![
            common::StanoxCrsRecord {
                stanox: "S1".to_string(),
                crs: "znt".to_string(),
                tiploc: "ZNOTIPLOC".to_string(),
                station_name: "TEST STATION".to_string(),
                source_sequence: 1,
                change_time_minutes: None,
            },
            common::StanoxCrsRecord {
                stanox: "S2".to_string(),
                crs: "ZNT".to_string(),
                tiploc: "ZNOTIPLOC2".to_string(),
                station_name: "TEST STATION".to_string(),
                source_sequence: 1,
                change_time_minutes: None,
            },
        ];
        let map = crs_to_tiploc_map(&records, &[]);
        let mut tiplocs = map.get("ZNT").cloned().unwrap_or_default();
        tiplocs.sort_unstable();
        assert_eq!(
            tiplocs,
            vec!["ZNOTIPLOC".to_string(), "ZNOTIPLOC2".to_string()]
        );
    }

    /// The real regression test for the 2026-09-24 tiploc-crs-crosswalk gap
    /// this fix closes: before it, `crs_to_tiploc_map` inverted
    /// `stanox_crs_records` alone, which -- per
    /// crates/trust-consumer/reference-data/stanox-crs.md's own documented exclusion policy --
    /// permanently has ZERO rows for `AFK`/`ASI` (STANOX `89428`),
    /// `EBD`/`EBF` (STANOX `89530`), `SDI`/`SFA` (STANOX `52215`) and
    /// `POO`/`PFT` (STANOX `86935`): each of these STANOX covers two
    /// TIPLOCs with two genuinely different, non-`X`-prefixed real CRS, an
    /// ambiguity `stanox_crs` leaves unresolved by excluding both rows
    /// entirely rather than guessing. Real TIPLOC codes, from
    /// reference-data/crs-tiploc.csv: `ASHFKY`/`ASHFKI`, `EBSFDOM`/
    /// `EBSFLTI`, `STFODOM`/`STFORDI`, `POOLE`/`POLEFT`.
    #[test]
    fn crs_to_tiploc_map_resolves_the_four_real_stanox_excluded_crs_pairs_via_tiploc_crs() {
        // stanox_crs_records deliberately empty -- exactly like the real,
        // permanent exclusion of these STANOX values from stanox_crs.
        let stanox_crs_records: Vec<common::StanoxCrsRecord> = vec![];
        let tiploc_crs_records = vec![
            fixture_tiploc_crs_record("ASHFKY", "AFK"),
            fixture_tiploc_crs_record("ASHFKI", "ASI"),
            fixture_tiploc_crs_record("EBSFDOM", "EBD"),
            fixture_tiploc_crs_record("EBSFLTI", "EBF"),
            fixture_tiploc_crs_record("STFODOM", "SFA"),
            fixture_tiploc_crs_record("STFORDI", "SDI"),
            fixture_tiploc_crs_record("POOLE", "POO"),
            fixture_tiploc_crs_record("POLEFT", "PFT"),
        ];

        let map = crs_to_tiploc_map(&stanox_crs_records, &tiploc_crs_records);

        assert_eq!(map.get("AFK"), Some(&vec!["ASHFKY".to_string()]));
        assert_eq!(map.get("ASI"), Some(&vec!["ASHFKI".to_string()]));
        assert_eq!(map.get("EBD"), Some(&vec!["EBSFDOM".to_string()]));
        assert_eq!(map.get("EBF"), Some(&vec!["EBSFLTI".to_string()]));
        assert_eq!(map.get("SFA"), Some(&vec!["STFODOM".to_string()]));
        assert_eq!(map.get("SDI"), Some(&vec!["STFORDI".to_string()]));
        assert_eq!(map.get("POO"), Some(&vec!["POOLE".to_string()]));
        assert_eq!(map.get("PFT"), Some(&vec!["POLEFT".to_string()]));
    }

    /// Non-regression half of the fix above: a CRS resolvable via
    /// `stanox_crs_records` alone (no `tiploc_crs_records` row at all) must
    /// keep resolving exactly as before this fix.
    #[test]
    fn crs_to_tiploc_map_still_resolves_a_crs_that_only_stanox_crs_carries() {
        let stanox_crs_records = vec![common::StanoxCrsRecord {
            stanox: "72410".to_string(),
            crs: "EUS".to_string(),
            tiploc: "EUSTON".to_string(),
            station_name: "LONDON EUSTON".to_string(),
            source_sequence: 1,
            change_time_minutes: None,
        }];
        let map = crs_to_tiploc_map(&stanox_crs_records, &[]);
        assert_eq!(map.get("EUS"), Some(&vec!["EUSTON".to_string()]));
    }

    /// Deterministic preference convention: when the SAME TIPLOC appears in
    /// both sources with a DIFFERENT CRS, `tiploc_crs_records` wins --
    /// mirroring `crates/api/src/data/queries.rs`'s own `tiploc_crs`-
    /// preferred union for the TIPLOC->CRS direction (`crs_for_tiploc`/
    /// `list_stanox_crs_for_crs`).
    #[test]
    fn crs_to_tiploc_map_prefers_tiploc_crs_over_stanox_crs_on_a_conflicting_same_tiploc() {
        let stanox_crs_records = vec![common::StanoxCrsRecord {
            stanox: "S1".to_string(),
            crs: "OLD".to_string(),
            tiploc: "ZZCONFLICT".to_string(),
            station_name: "TEST STATION".to_string(),
            source_sequence: 1,
            change_time_minutes: None,
        }];
        let tiploc_crs_records = vec![fixture_tiploc_crs_record("ZZCONFLICT", "NEW")];

        let map = crs_to_tiploc_map(&stanox_crs_records, &tiploc_crs_records);

        assert_eq!(map.get("NEW"), Some(&vec!["ZZCONFLICT".to_string()]));
        assert!(
            !map.contains_key("OLD"),
            "the stale stanox_crs CRS for this TIPLOC must not also appear"
        );
    }

    /// Membership's crosswalk is the same union, keyed by normalized TIPLOC
    /// with an upper-case CRS, `tiploc_crs` winning a conflict.
    #[test]
    fn tiploc_to_crs_map_is_the_union_normalized_with_tiploc_crs_winning() {
        let stanox_crs_records = vec![common::StanoxCrsRecord {
            stanox: "S1".to_string(),
            crs: "old".to_string(),
            tiploc: "ZZCONFLICT".to_string(),
            station_name: "TEST STATION".to_string(),
            source_sequence: 1,
            change_time_minutes: None,
        }];
        let tiploc_crs_records = vec![
            fixture_tiploc_crs_record("ZZCONFLICT", "new"),
            fixture_tiploc_crs_record("ZZPAD ", "pdx"),
        ];
        let map = tiploc_to_crs_map(&stanox_crs_records, &tiploc_crs_records);
        assert_eq!(map.get("ZZCONFLICT").map(String::as_str), Some("NEW"));
        assert_eq!(map.get("ZZPAD").map(String::as_str), Some("PDX"));
    }

    /// A catalogue line reaches membership with upper-cased CRS codes and
    /// its `crs_aliases`/`trunk_for` carried over.
    #[test]
    fn membership_line_carries_aliases_and_trunk_for() {
        let mut line = fixture_line(
            "zz-line",
            vec![fixture_station("pad", None), fixture_station("BDS", None)],
        );
        line.operators = vec!["XR".to_string()];
        line.crs_aliases
            .insert("pdx".to_string(), "pad".to_string());
        line.trunk_for = vec!["zz-branch".to_string()];
        let m = membership_line(&line);
        assert_eq!(m.stations, vec!["PAD".to_string(), "BDS".to_string()]);
        assert_eq!(m.crs_aliases.get("PDX").map(String::as_str), Some("PAD"));
        assert_eq!(m.trunk_for, vec!["zz-branch".to_string()]);
        assert_eq!(m.operators, vec!["XR".to_string()]);
    }

    /// The end-to-end regression test this gap fix was reviewed against: a
    /// line whose ONLY real CIF-resolvable station is one of these
    /// previously-unresolvable CRS codes must now be published by
    /// `lines_to_publish`, and `line_tiplocs`'s filter list for it must
    /// include the real TIPLOC -- where before this fix (`crs_to_tiploc_map`
    /// built from `stanox_crs_records` alone) it would have been silently
    /// dropped, exactly like `lines/southeastern-highspeed.toml`'s real
    /// `AFK`/`EBD`/`SFA` stations and `lines/swr-south-west-main.toml`'s
    /// real `POO`.
    #[test]
    fn lines_to_publish_includes_a_line_whose_only_station_is_afk_ebd_sfa_or_poo_class_via_tiploc_crs()
     {
        let stanox_crs_records: Vec<common::StanoxCrsRecord> = vec![]; // permanently excluded, real-world
        let tiploc_crs_records = vec![
            fixture_tiploc_crs_record("ASHFKY", "AFK"),
            fixture_tiploc_crs_record("EBSFDOM", "EBD"),
            fixture_tiploc_crs_record("STFODOM", "SFA"),
            fixture_tiploc_crs_record("POOLE", "POO"),
        ];
        let crs_to_tiploc = crs_to_tiploc_map(&stanox_crs_records, &tiploc_crs_records);

        let lines = vec![
            fixture_line(
                "southeastern-highspeed-like",
                vec![fixture_station("AFK", None)],
            ),
            fixture_line(
                "southeastern-ebbsfleet-like",
                vec![fixture_station("EBD", None)],
            ),
            fixture_line(
                "southeastern-stratford-like",
                vec![fixture_station("SFA", None)],
            ),
            fixture_line(
                "swr-south-west-main-like",
                vec![fixture_station("POO", None)],
            ),
        ];

        let published: Vec<&str> = lines_to_publish(&lines, &crs_to_tiploc)
            .map(|l| l.id.as_str())
            .collect();
        assert_eq!(
            published,
            vec![
                "southeastern-highspeed-like",
                "southeastern-ebbsfleet-like",
                "southeastern-stratford-like",
                "swr-south-west-main-like",
            ]
        );

        // Before this fix, crs_to_tiploc_map built from stanox_crs_records
        // alone would have had zero entries for any of these 4 CRS codes,
        // so this exact lines_to_publish call would have returned nothing.
        let crs_to_tiploc_before_fix = crs_to_tiploc_map(&stanox_crs_records, &[]);
        let published_before_fix: Vec<&str> = lines_to_publish(&lines, &crs_to_tiploc_before_fix)
            .map(|l| l.id.as_str())
            .collect();
        assert!(
            published_before_fix.is_empty(),
            "sanity check: without tiploc_crs_records, none of these AFK/EBD/SFA/POO-only lines \
             resolve, confirming the fixture actually exercises this fix"
        );

        let afk_tiplocs = line_tiplocs(&lines[0], &crs_to_tiploc);
        assert_eq!(afk_tiplocs, vec!["ASHFKY"]);
    }

    #[test]
    fn london_local_time_at_a_summer_instant_is_one_hour_ahead_of_utc() {
        // 2026-07-15 13:00:00 UTC is 14:00:00 BST (July is daylight saving).
        let instant: chrono::DateTime<chrono::Utc> = "2026-07-15T13:00:00Z".parse().unwrap();
        assert_eq!(
            london_local_time_at(instant),
            chrono::NaiveTime::from_hms_opt(14, 0, 0).unwrap()
        );
    }

    #[test]
    fn london_local_time_at_a_winter_instant_matches_utc() {
        // 2026-01-15 13:00:00 UTC is 13:00:00 GMT (January is not daylight saving).
        let instant: chrono::DateTime<chrono::Utc> = "2026-01-15T13:00:00Z".parse().unwrap();
        assert_eq!(
            london_local_time_at(instant),
            chrono::NaiveTime::from_hms_opt(13, 0, 0).unwrap()
        );
    }

    #[test]
    fn schedule_network_departures_rows_sorts_earliest_first_and_caps_at_ten() {
        let mut by_crs = std::collections::HashMap::new();
        let departures: Vec<schedule_query::ScheduleDeparture> = (0..12)
            .rev() // deliberately out of order
            .map(|hour| schedule_query::ScheduleDeparture {
                uid: format!("U{hour:05}"),
                scheduled: common::time::ClockTime::from_hms_opt(hour, 0, 0).unwrap(),
                day_offset: 0,
                destination_crs: None,
                public_departure: None,
            })
            .collect();
        by_crs.insert("EUS".to_string(), departures);

        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 4).unwrap();
        let rows = schedule_network_departures_rows(by_crs, today);

        assert_eq!(rows.len(), 1);
        let row_departures = rows[0]["departures"].as_array().unwrap();
        assert_eq!(row_departures.len(), MAX_DEPARTURES_PER_STATION);
        assert_eq!(
            row_departures[0]["uid"], "U00000",
            "earliest-first after sort"
        );
        assert_eq!(
            row_departures[9]["uid"], "U00009",
            "capped at 10, entries 10 and 11 dropped"
        );
    }

    #[test]
    fn schedule_network_departures_rows_sorts_by_day_offset_before_scheduled_time() {
        // The real live-confirmed regression this fix targets (see
        // `schedule_network_departures_rows`'s own doc comment and
        // `schedule_query::resolve`'s `f49687_raw` fixture): a bucket at one
        // CRS mixes an ordinary same-day departure with a genuine overnight
        // service's post-midnight calling point at the SAME station. A bare
        // `scheduled`-only sort would put F49687's `00:07` (day_offset 1)
        // BEFORE the other train's `23:50` (day_offset 0), even though
        // `00:07` is really the NEXT calendar day and so chronologically
        // LATER.
        let mut by_crs = std::collections::HashMap::new();
        by_crs.insert(
            "BKG".to_string(),
            vec![
                schedule_query::ScheduleDeparture {
                    uid: "F49687".to_string(),
                    scheduled: common::time::ClockTime::from_hms_opt(0, 7, 0).unwrap(),
                    day_offset: 1,
                    destination_crs: Some("SNF".to_string()),
                    public_departure: None,
                },
                schedule_query::ScheduleDeparture {
                    uid: "C11052".to_string(),
                    scheduled: common::time::ClockTime::from_hms_opt(23, 50, 0).unwrap(),
                    day_offset: 0,
                    destination_crs: Some("CRE".to_string()),
                    public_departure: None,
                },
            ],
        );

        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 5).unwrap();
        let rows = schedule_network_departures_rows(by_crs, today);

        assert_eq!(rows.len(), 1);
        let departures = rows[0]["departures"].as_array().unwrap();
        assert_eq!(
            departures[0]["uid"], "C11052",
            "23:50 on day_offset 0 is chronologically FIRST, even though its bare clock time is \
             larger than the other entry's"
        );
        assert_eq!(
            departures[1]["uid"], "F49687",
            "00:07 on day_offset 1 is really the next calendar day, so it must sort LAST here"
        );
    }

    #[test]
    fn schedule_network_departures_rows_truncation_never_drops_an_earlier_same_day_departure_for_an_overnight_one()
     {
        // The truncation half of the same bug, at the REAL
        // `MAX_DEPARTURES_PER_STATION` cap (10): ten ordinary same-day
        // departures plus one genuine overnight (day_offset 1) calling
        // point at the same station, one entry over the cap. Under the old
        // bare-`scheduled` sort, the day_offset-1 entry's small clock value
        // (`00:07`) sorted FIRST, so `truncate(10)` kept it and dropped the
        // truly-latest same-day departure (`08:09`) instead of the entry
        // that is genuinely latest in real chronological order.
        let mut departures: Vec<schedule_query::ScheduleDeparture> = (0..10)
            .map(|hour| schedule_query::ScheduleDeparture {
                uid: format!("SAME-DAY-{hour:02}"),
                scheduled: common::time::ClockTime::from_hms_opt(hour, 0, 0).unwrap(),
                day_offset: 0,
                destination_crs: None,
                public_departure: None,
            })
            .collect();
        departures.push(schedule_query::ScheduleDeparture {
            uid: "OVERNIGHT".to_string(),
            scheduled: common::time::ClockTime::from_hms_opt(0, 7, 0).unwrap(),
            day_offset: 1,
            destination_crs: None,
            public_departure: None,
        });
        let mut by_crs = std::collections::HashMap::new();
        by_crs.insert("BKG".to_string(), departures);

        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 5).unwrap();
        let rows = schedule_network_departures_rows(by_crs, today);
        let kept: Vec<&str> = rows[0]["departures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect();

        assert_eq!(kept.len(), MAX_DEPARTURES_PER_STATION);
        assert_eq!(
            kept,
            vec![
                "SAME-DAY-00",
                "SAME-DAY-01",
                "SAME-DAY-02",
                "SAME-DAY-03",
                "SAME-DAY-04",
                "SAME-DAY-05",
                "SAME-DAY-06",
                "SAME-DAY-07",
                "SAME-DAY-08",
                "SAME-DAY-09",
            ],
            "the ten same-day departures, in true chronological order, must all survive the cap \
             -- the day_offset-1 OVERNIGHT entry (really the day AFTER every one of them) is the \
             one that is genuinely latest and correctly the one truncated away"
        );
    }

    #[test]
    fn schedule_network_departures_rows_produces_one_row_per_crs_key() {
        let mut by_crs = std::collections::HashMap::new();
        by_crs.insert(
            "EUS".to_string(),
            vec![schedule_query::ScheduleDeparture {
                uid: "U1".to_string(),
                scheduled: common::time::ClockTime::from_hms_opt(8, 0, 0).unwrap(),
                day_offset: 0,
                destination_crs: Some("CRE".to_string()),
                public_departure: None,
            }],
        );
        by_crs.insert(
            "WAT".to_string(),
            vec![schedule_query::ScheduleDeparture {
                uid: "U2".to_string(),
                scheduled: common::time::ClockTime::from_hms_opt(9, 0, 0).unwrap(),
                day_offset: 0,
                destination_crs: None,
                public_departure: None,
            }],
        );

        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 4).unwrap();
        let rows = schedule_network_departures_rows(by_crs, today);

        assert_eq!(rows.len(), 2);
        let crs_values: Vec<&str> = rows.iter().map(|r| r["crs"].as_str().unwrap()).collect();
        assert!(crs_values.contains(&"EUS"));
        assert!(crs_values.contains(&"WAT"));
        for row in &rows {
            assert_eq!(row["service_date"], "2026-09-04");
        }
    }

    #[test]
    fn schedule_network_departures_rows_carries_day_offset_onto_each_published_departure() {
        // `ScheduleDeparture` derives `Serialize` -- this proves that
        // derive actually surfaces `day_offset` on the wire rather than
        // dropping it, since `schedule_network_departures_rows` never lists
        // fields by hand (it serializes the whole struct via `json!`'s
        // `Vec<ScheduleDeparture>` field). Backs
        // `GET /public/stations/{crs}/schedule-departures`, the exact route
        // `TrackTrainForm.tsx::pickCifDeparture` reads its picker rows from.
        let mut by_crs = std::collections::HashMap::new();
        by_crs.insert(
            "BKG".to_string(),
            vec![schedule_query::ScheduleDeparture {
                uid: "F49687".to_string(),
                scheduled: common::time::ClockTime::from_hms_opt(0, 7, 0).unwrap(),
                day_offset: 1,
                destination_crs: Some("SNF".to_string()),
                public_departure: None,
            }],
        );

        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 5).unwrap();
        let rows = schedule_network_departures_rows(by_crs, today);

        assert_eq!(rows.len(), 1);
        let departures = rows[0]["departures"].as_array().unwrap();
        assert_eq!(
            departures[0]["day_offset"], 1,
            "Barking 00:07's day_offset must reach the published row, not be dropped"
        );
    }

    #[test]
    fn schedule_destination_departures_rows_produces_one_flat_row_per_departure_carrying_its_destination()
     {
        // The load-bearing shape assertion: this function FLATTENS. Two
        // destinations holding three departures between them produce THREE
        // rows, not two, and each row names its own destination rather than
        // inheriting it from a bucket key it no longer has.
        let mut by_destination = std::collections::HashMap::new();
        by_destination.insert(
            "MAN".to_string(),
            vec![
                schedule_query::DestinationDeparture {
                    uid: "U1".to_string(),
                    origin_crs: "EUS".to_string(),
                    scheduled: common::time::ClockTime::from_hms_opt(8, 22, 0).unwrap(),
                    day_offset: 0,
                    true_origin_crs: None,
                    calling_point_arrival: None,
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    public_departure: None,
                    public_calling_point_arrival: None,
                    public_destination_arrival: None,
                    can_board: true,
                    can_alight: true,
                },
                schedule_query::DestinationDeparture {
                    uid: "U1".to_string(),
                    origin_crs: "CRE".to_string(),
                    scheduled: common::time::ClockTime::from_hms_opt(10, 5, 0).unwrap(),
                    day_offset: 0,
                    true_origin_crs: None,
                    calling_point_arrival: None,
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    public_departure: None,
                    public_calling_point_arrival: None,
                    public_destination_arrival: None,
                    can_board: true,
                    can_alight: true,
                },
            ],
        );
        by_destination.insert(
            "EDB".to_string(),
            vec![schedule_query::DestinationDeparture {
                uid: "U2".to_string(),
                origin_crs: "KGX".to_string(),
                scheduled: common::time::ClockTime::from_hms_opt(9, 0, 0).unwrap(),
                day_offset: 0,
                true_origin_crs: None,
                calling_point_arrival: None,
                destination_arrival: None,
                destination_arrival_day_offset: 0,
                operator_atoc: Some("SR".to_string()),
                headcode: Some("1S00".to_string()),
                rsid: Some("SR408800".to_string()),
                public_departure: None,
                public_calling_point_arrival: None,
                public_destination_arrival: None,
                can_board: true,
                can_alight: true,
            }],
        );

        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 7).unwrap();
        let mut rows = schedule_destination_departures_rows(by_destination, today);
        // HashMap iteration order is unspecified; sort for a stable assert.
        rows.sort_by_key(|r| {
            (
                r["destination_crs"].as_str().unwrap().to_string(),
                r["scheduled"].as_str().unwrap().to_string(),
            )
        });

        assert_eq!(rows.len(), 3, "one row per DEPARTURE, not per destination");

        assert_eq!(
            rows[0],
            serde_json::json!({
                "service_date": "2026-09-07",
                "destination_crs": "EDB",
                "scheduled": "09:00:00",
                "day_offset": 0,
                "train_uid": "U2",
                "origin_crs": "KGX",
                "true_origin_crs": null,
                "calling_point_arrival": null,
                "destination_arrival": null,
                "destination_arrival_day_offset": 0,
                "operator_atoc": "SR",
                "headcode": "1S00",
                "rsid": "SR408800",
                "public_departure": null,
                "public_calling_point_arrival": null,
                "public_destination_arrival": null,
                "can_board": true,
                "can_alight": true,
            }),
            "exactly eighteen keys, named exactly as the table's columns are, \
             with a Some(\"SR\") operator_atoc, a Some(\"1S00\") headcode \
             and a Some(\"SR408800\") rsid round-tripping to JSON strings"
        );
        // A None rsid (blank/absent CIF Retail Service ID) is an explicit
        // JSON null, not an omitted key.
        assert!(rows[1]["rsid"].is_null());
        assert!(rows[1].as_object().unwrap().contains_key("rsid"));
        // A None headcode (blank CIF Train Identity) is an explicit JSON
        // null, not an omitted key.
        assert!(rows[1]["headcode"].is_null());
        assert!(rows[1].as_object().unwrap().contains_key("headcode"));

        // The same UID appears twice under MAN, once per departure-bearing
        // calling point -- that is the whole point of the grouping, and the
        // table's PK (which includes origin_crs) admits both.
        assert_eq!(rows[1]["destination_crs"], "MAN");
        assert_eq!(rows[1]["train_uid"], "U1");
        assert_eq!(rows[1]["origin_crs"], "EUS");
        assert_eq!(rows[1]["scheduled"], "08:22:00");
        assert_eq!(rows[2]["destination_crs"], "MAN");
        assert_eq!(rows[2]["train_uid"], "U1");
        assert_eq!(rows[2]["origin_crs"], "CRE");
        assert_eq!(rows[2]["scheduled"], "10:05:00");

        for row in &rows {
            assert!(
                row.get("departures").is_none(),
                "there is no nested departures array any more -- the shape is flat"
            );
            assert!(
                row.get("uid").is_none(),
                "the JSON key is train_uid (the column name), not DestinationDeparture::uid"
            );
        }
    }

    #[test]
    fn schedule_destination_departures_rows_includes_the_true_origin_crs_field() {
        let mut by_destination: std::collections::HashMap<
            String,
            Vec<schedule_query::DestinationDeparture>,
        > = std::collections::HashMap::new();
        by_destination.insert(
            "MAN".to_string(),
            vec![
                schedule_query::DestinationDeparture {
                    uid: "C11052".to_string(),
                    origin_crs: "EUS".to_string(),
                    scheduled: common::time::ClockTime::from_hms_opt(8, 22, 0).unwrap(),
                    day_offset: 0,
                    true_origin_crs: Some("EUS".to_string()),
                    calling_point_arrival: None,
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    public_departure: None,
                    public_calling_point_arrival: None,
                    public_destination_arrival: None,
                    can_board: true,
                    can_alight: true,
                },
                schedule_query::DestinationDeparture {
                    uid: "C11052".to_string(),
                    origin_crs: "CRE".to_string(),
                    scheduled: common::time::ClockTime::from_hms_opt(10, 5, 0).unwrap(),
                    day_offset: 0,
                    true_origin_crs: None,
                    calling_point_arrival: None,
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    public_departure: None,
                    public_calling_point_arrival: None,
                    public_destination_arrival: None,
                    can_board: true,
                    can_alight: true,
                },
            ],
        );
        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 8).unwrap();

        let rows = schedule_destination_departures_rows(by_destination, today);

        let eus_row = rows
            .iter()
            .find(|r| r["origin_crs"] == "EUS")
            .expect("EUS row present");
        assert_eq!(eus_row["true_origin_crs"], "EUS");

        let cre_row = rows
            .iter()
            .find(|r| r["origin_crs"] == "CRE")
            .expect("CRE row present");
        assert!(
            cre_row["true_origin_crs"].is_null(),
            "a None true_origin_crs must serialize as JSON null, not be omitted"
        );
    }

    #[test]
    fn schedule_destination_departures_rows_includes_the_destination_arrival_field() {
        let mut by_destination: std::collections::HashMap<
            String,
            Vec<schedule_query::DestinationDeparture>,
        > = std::collections::HashMap::new();
        by_destination.insert(
            "MAN".to_string(),
            vec![
                schedule_query::DestinationDeparture {
                    uid: "C11052".to_string(),
                    origin_crs: "EUS".to_string(),
                    scheduled: common::time::ClockTime::from_hms_opt(8, 22, 0).unwrap(),
                    day_offset: 0,
                    true_origin_crs: Some("EUS".to_string()),
                    calling_point_arrival: None,
                    destination_arrival: Some(
                        common::time::ClockTime::from_hms_opt(11, 30, 0).unwrap(),
                    ),
                    destination_arrival_day_offset: 0,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    public_departure: None,
                    public_calling_point_arrival: None,
                    public_destination_arrival: None,
                    can_board: true,
                    can_alight: true,
                },
                schedule_query::DestinationDeparture {
                    uid: "C99999".to_string(),
                    origin_crs: "CRE".to_string(),
                    scheduled: common::time::ClockTime::from_hms_opt(9, 0, 0).unwrap(),
                    day_offset: 0,
                    true_origin_crs: None,
                    calling_point_arrival: None,
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    public_departure: None,
                    public_calling_point_arrival: None,
                    public_destination_arrival: None,
                    can_board: true,
                    can_alight: true,
                },
            ],
        );
        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 8).unwrap();

        let rows = schedule_destination_departures_rows(by_destination, today);

        let c11052_row = rows
            .iter()
            .find(|r| r["train_uid"] == "C11052")
            .expect("C11052 row present");
        assert_eq!(c11052_row["destination_arrival"], "11:30:00");

        let c99999_row = rows
            .iter()
            .find(|r| r["train_uid"] == "C99999")
            .expect("C99999 row present");
        assert!(
            c99999_row["destination_arrival"].is_null(),
            "a None destination_arrival must serialize as JSON null, not be omitted"
        );
    }

    #[test]
    fn schedule_destination_departures_rows_is_uncapped_and_keeps_every_entry_of_a_huge_bucket() {
        // Regression guard against a reintroduced cap. The real busiest
        // destination holds ~9,634 entries for one day
        // (docs/superpowers/specs/2026-09-07-train-listing-destination-search-sizing-design.md
        // §1.1), so 9,634 is used here deliberately rather than a round
        // number: if anyone ever reintroduces a truncate, this fails.
        let mut by_destination = std::collections::HashMap::new();
        let departures: Vec<schedule_query::DestinationDeparture> = (0..9_634u32)
            .map(|i| schedule_query::DestinationDeparture {
                uid: format!("U{i:05}"),
                origin_crs: if i % 2 == 0 { "EUS" } else { "CRE" }.to_string(),
                // Seconds since midnight, wrapped into a real 24h clock.
                scheduled: common::time::ClockTime::from_num_seconds_from_midnight_opt(
                    i % 86_400,
                    0,
                )
                .unwrap(),
                day_offset: 0,
                true_origin_crs: None,
                calling_point_arrival: None,
                destination_arrival: None,
                destination_arrival_day_offset: 0,
                operator_atoc: None,
                headcode: None,
                rsid: None,
                public_departure: None,
                public_calling_point_arrival: None,
                public_destination_arrival: None,
                can_board: true,
                can_alight: true,
            })
            .collect();
        by_destination.insert("WAT".to_string(), departures);

        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 7).unwrap();
        let rows = schedule_destination_departures_rows(by_destination, today);

        assert_eq!(
            rows.len(),
            9_634,
            "every entry must survive -- there is no cap, by design"
        );
    }

    #[test]
    fn schedule_destination_departures_rows_does_not_sort_and_does_not_need_to() {
        // Explicitly records that ordering is NOT this function's job any
        // more. The read route's `ORDER BY scheduled, train_uid` rides
        // `schedule_destination_departures_calling_point_idx`
        // (queries::search_schedule_calling_point_departures), so a
        // publish-side sort would be pure wasted work over ~377,000 rows.
        // This test asserts the function is a faithful, order-preserving
        // flatten of each bucket rather than asserting a sort it must not do.
        let mut by_destination = std::collections::HashMap::new();
        by_destination.insert(
            "MAN".to_string(),
            vec![
                schedule_query::DestinationDeparture {
                    uid: "LATE".to_string(),
                    origin_crs: "EUS".to_string(),
                    scheduled: common::time::ClockTime::from_hms_opt(23, 0, 0).unwrap(),
                    day_offset: 0,
                    true_origin_crs: None,
                    calling_point_arrival: None,
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    public_departure: None,
                    public_calling_point_arrival: None,
                    public_destination_arrival: None,
                    can_board: true,
                    can_alight: true,
                },
                schedule_query::DestinationDeparture {
                    uid: "EARLY".to_string(),
                    origin_crs: "EUS".to_string(),
                    scheduled: common::time::ClockTime::from_hms_opt(1, 0, 0).unwrap(),
                    day_offset: 0,
                    true_origin_crs: None,
                    calling_point_arrival: None,
                    destination_arrival: None,
                    destination_arrival_day_offset: 0,
                    operator_atoc: None,
                    headcode: None,
                    rsid: None,
                    public_departure: None,
                    public_calling_point_arrival: None,
                    public_destination_arrival: None,
                    can_board: true,
                    can_alight: true,
                },
            ],
        );

        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 7).unwrap();
        let rows = schedule_destination_departures_rows(by_destination, today);

        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0]["train_uid"], "LATE",
            "input order within a bucket is preserved verbatim; no sort happens here"
        );
        assert_eq!(rows[1]["train_uid"], "EARLY");
    }

    /// Regression tests for the 2026-09-25 non-public-stop filter on
    /// `schedule_calling_points_full_rows` -- see that function's own doc
    /// comment for the full reasoning (this is the feed the dynamic
    /// trip-planning connections graph reads, and before this fix it
    /// included every CIF calling point regardless of public/non-public
    /// Activity code).
    mod schedule_services_rows_tests {
        use super::*;

        const BS_C00573_PERMANENT: &str =
            "BSNC005732605172612060000001 PXX1S003101121194800 DMU    125      S A T        P";
        const LO_EUSTON: &str = "LOEUSTON  0822 08227  C      TB";
        const LT_EUSTON: &str = "LTEUSTON  0804 08079     TF";

        /// The real C30818 bus `BS` prefix (status `B`, category `BS`,
        /// headcode `0B00`) with its dates/days widened to cover the
        /// C00573 fixture's Sunday, blank-padded to 80 bytes.
        fn bs_bus() -> String {
            let line = format!("{}{:>44}", "BSNC308182605172612111111111 BBS0B00", "P");
            assert_eq!(line.len(), 80);
            line
        }

        #[test]
        fn one_row_per_running_schedule_with_its_mode() {
            let text = format!(
                "{BS_C00573_PERMANENT}\n{LO_EUSTON}\n{LT_EUSTON}\n{}\n{LO_EUSTON}\n{LT_EUSTON}",
                bs_bus()
            );
            let index = schedule_query::ScheduleIndex::from_text(&text);
            let rows = schedule_services_rows(
                &index,
                chrono::NaiveDate::from_ymd_opt(2026, 5, 17).unwrap(),
            );
            assert_eq!(rows.len(), 2, "{rows:?}");
            assert_eq!(rows[0]["uid"], "C00573");
            assert_eq!(rows[0]["mode"], "train");
            assert_eq!(rows[0]["train_status"], "P");
            assert_eq!(rows[0]["train_category"], "XX");
            assert_eq!(rows[0]["headcode"], "1S00");
            assert_eq!(rows[0]["stp"], "P");
            assert_eq!(rows[1]["uid"], "C30818");
            assert_eq!(rows[1]["mode"], "bus");
            assert_eq!(rows[1]["train_status"], "B");
            assert_eq!(rows[1]["train_category"], "BS");
            assert_eq!(rows[1]["headcode"], "0B00");
            assert_eq!(rows[1]["service_date"], "2026-05-17");
        }

        #[test]
        fn a_day_the_schedules_do_not_run_has_no_rows() {
            let text = format!("{BS_C00573_PERMANENT}\n{LO_EUSTON}\n{LT_EUSTON}");
            let index = schedule_query::ScheduleIndex::from_text(&text);
            // 2026-05-18 is a Monday; C00573 runs Sundays only.
            let rows = schedule_services_rows(
                &index,
                chrono::NaiveDate::from_ymd_opt(2026, 5, 18).unwrap(),
            );
            assert_eq!(rows, [] as [serde_json::Value; 0]);
        }
    }

    mod schedule_calling_points_full_rows_tests {
        use super::*;

        // Real `BS`/`LO`/`LT` lines, byte-verbatim, already quoted and
        // verified in `schedule_query::parse`'s own tests.
        const BS_C00573_PERMANENT: &str =
            "BSNC005732605172612060000001 PXX1S003101121194800 DMU    125      S A T        P";
        const LO_EUSTON: &str = "LOEUSTON  0822 08227  C      TB";
        const LT_EUSTON: &str = "LTEUSTON  0804 08079     TF";
        // Real `LI` fixture (`LICARLILE ...`, Activity `T`) with ONLY its
        // Activity field overwritten to `D` (set-down only) -- same
        // byte-verbatim-except-one-field technique
        // `schedule_query::parse::activity_tests::with_activity` already
        // established, applied here directly since that helper is private
        // to its own crate.
        const LI_CARLILE_SET_DOWN_ONLY: &str = "LICARLILE 1202 1213      120212131        D";
        const LI_CARLILE_PUBLIC: &str = "LICARLILE 1202 1213      120212131        T";

        fn service_date() -> chrono::NaiveDate {
            chrono::NaiveDate::from_ymd_opt(2026, 5, 17).unwrap()
        }

        /// A set-down-only (`D`) stop is a real passenger call -- you may get
        /// off there -- so it is published, flagged `can_board: false`.
        /// (Until 2026-10-01 it was dropped, which hid it from the train page
        /// and made it unreachable in the trip planner.)
        #[test]
        fn a_set_down_only_intermediate_stop_is_published_flagged_not_boardable() {
            let text = format!(
                "{BS_C00573_PERMANENT}\n{LO_EUSTON}\n{LI_CARLILE_SET_DOWN_ONLY}\n{LT_EUSTON}"
            );
            let index = schedule_query::ScheduleIndex::from_text(&text);

            let rows = schedule_calling_points_full_rows(&index, service_date());

            let tiplocs: Vec<&str> = rows.iter().map(|r| r["tiploc"].as_str().unwrap()).collect();
            assert_eq!(tiplocs, vec!["EUSTON", "CARLILE", "EUSTON"], "{rows:?}");
            let carlisle = &rows[1];
            assert_eq!(carlisle["can_board"], false);
            assert_eq!(carlisle["can_alight"], true);
            assert_eq!(carlisle["request_stop"], false);
            assert_eq!(rows[0]["can_board"], true);
            assert_eq!(rows[0]["can_alight"], false, "nobody alights at the origin");
            assert_eq!(rows[2]["can_board"], false, "nobody boards at the terminus");
            assert_eq!(rows[2]["can_alight"], true);
        }

        /// Operational (`OP`) and not-advertised (`N`) stops are still left
        /// out: nobody may board or alight there.
        #[test]
        fn an_operational_or_not_advertised_stop_is_still_excluded() {
            for activity in ["OP", "N"] {
                let li = format!("LICARLILE 1202 1213      120212131        {activity}");
                let text = format!("{BS_C00573_PERMANENT}\n{LO_EUSTON}\n{li}\n{LT_EUSTON}");
                let index = schedule_query::ScheduleIndex::from_text(&text);
                let rows = schedule_calling_points_full_rows(&index, service_date());
                let tiplocs: Vec<&str> =
                    rows.iter().map(|r| r["tiploc"].as_str().unwrap()).collect();
                assert_eq!(tiplocs, vec!["EUSTON", "EUSTON"], "{activity}: {rows:?}");
            }
        }

        /// Each published row carries its calling point's CIF booked
        /// platform (`LO`/`LT` `19..22`, `LI` `33..36`) -- JSON `null` when
        /// the CIF field is blank -- which `api`'s ingest writes to
        /// `schedule_calling_points_full.platform`.
        #[test]
        fn each_row_carries_its_cif_booked_platform_or_null() {
            // The public LI with its platform bytes (`33..36`) blanked.
            const LI_CARLILE_NO_PLATFORM: &str = "LICARLILE 1202 1213      12021213         T";
            let text = format!(
                "{BS_C00573_PERMANENT}\n{LO_EUSTON}\n{LI_CARLILE_NO_PLATFORM}\n{LT_EUSTON}"
            );
            let index = schedule_query::ScheduleIndex::from_text(&text);

            let rows = schedule_calling_points_full_rows(&index, service_date());

            let platforms: Vec<&serde_json::Value> = rows.iter().map(|r| &r["platform"]).collect();
            assert_eq!(
                platforms,
                [
                    &serde_json::json!("7"),
                    &serde_json::Value::Null,
                    &serde_json::json!("9")
                ],
                "{rows:?}"
            );
        }

        #[test]
        fn a_public_intermediate_stop_is_retained() {
            let text =
                format!("{BS_C00573_PERMANENT}\n{LO_EUSTON}\n{LI_CARLILE_PUBLIC}\n{LT_EUSTON}");
            let index = schedule_query::ScheduleIndex::from_text(&text);

            let rows = schedule_calling_points_full_rows(&index, service_date());

            let tiplocs: Vec<&str> = rows.iter().map(|r| r["tiploc"].as_str().unwrap()).collect();
            assert!(
                tiplocs.contains(&"CARLILE"),
                "a genuinely public (Activity `T`) intermediate stop must be published: {tiplocs:?}"
            );
            assert_eq!(
                rows.len(),
                3,
                "Origin, the public LI, and Terminate all survive"
            );
        }

        #[test]
        fn the_terminate_stop_is_always_kept_even_though_tf_is_not_a_pickup_code() {
            // `TF` ("train finishes") is real `LT_EUSTON`'s own Activity
            // code and is NOT one of `is_public_pickup`'s pickup codes
            // (`T`/`TB`/`U`/`R`) -- this is the exact case the Terminate
            // carve-out in `schedule_calling_points_full_rows`'s own doc
            // comment exists for. If this regressed, every schedule's own
            // destination would silently vanish from this feed.
            let text = format!("{BS_C00573_PERMANENT}\n{LO_EUSTON}\n{LT_EUSTON}");
            let index = schedule_query::ScheduleIndex::from_text(&text);

            let rows = schedule_calling_points_full_rows(&index, service_date());

            let kinds: Vec<&str> = rows.iter().map(|r| r["kind"].as_str().unwrap()).collect();
            assert_eq!(
                kinds,
                vec!["origin", "terminate"],
                "the Terminate row must survive despite TF not being a pickup code"
            );
        }

        #[test]
        fn seq_is_renumbered_contiguously_over_the_filtered_sequence() {
            const LI_CARLILE_OPERATIONAL: &str = "LICARLILE 1202 1213      120212131        OP";
            let text = format!(
                "{BS_C00573_PERMANENT}\n{LO_EUSTON}\n{LI_CARLILE_OPERATIONAL}\n{LT_EUSTON}"
            );
            let index = schedule_query::ScheduleIndex::from_text(&text);

            let rows = schedule_calling_points_full_rows(&index, service_date());

            let seqs: Vec<i64> = rows.iter().map(|r| r["seq"].as_i64().unwrap()).collect();
            assert_eq!(
                seqs,
                vec![0, 1],
                "seq must stay contiguous over the surviving rows, not carry a gap for the \
                 dropped LI"
            );
        }
    }

    /// Set-down-only (`D`) and pick-up-only (`U`) stops, end to end from CIF
    /// text through `schedule_calling_points_full_rows` (the planner's and
    /// the train page's feed), `build_connections` and the real Connection
    /// Scan planner. These started as characterisation tests of the wrong
    /// behaviour (the `D` stop dropped, alighting allowed at `U`); since the
    /// fix (docs/superpowers/specs/2026-10-01-working-vs-public-times-design.md,
    /// P2) they assert the correct rule: a passenger may ALIGHT but not board
    /// at `D`, and BOARD but not alight at `U`; neither stop vanishes from a
    /// train's calling points.
    ///
    /// Fixtures are real lines from the 2026-09-30 RJTTF975 full extract,
    /// trailing spaces trimmed:
    /// - UID C01372, Avanti 9S65 Euston -> Glasgow Central: Motherwell is
    ///   `D` (public arrival 17:01, public departure `0000`).
    /// - UID C01355, Avanti 9G44 Euston -> Wolverhampton: Watford Junction
    ///   is `U` (public arrival `0000`, public departure 20:31), and Milton
    ///   Keynes is a normal `T` stop whose working arrival 20:50H is 20:51
    ///   in the public timetable.
    mod set_down_and_pick_up_only_characterisation {
        use super::*;

        const C01372: &str = "\
BSNC013722605182612111111100 PXX9S653110122114001 EMU390 125      B A F        P
LOEUSTON  1140 11405  X      TB
LIWATFDJ            1152H000000006  FL FL
LIMKNSCEN           1208H000000006  FL FL             1
LICREWE   1408 1410H     1408141012 FL    T
LICREWECY           1412H00000000
LICARLILE 1559H1602      160016023  DML   T
LIMOTHRWL 1700H1702      170100002        D
LTGLGC    1721 17212     TF";

        const C01355: &str = "\
BSNC013552605182612111111100 PXX9G445430122100001 EMU800 125      B A F        P
LOEUSTON  2016 20163  X      TB
LIWATFDJ  2029H2031      000020316  FL FL U
LIMKNSCEN 2050H2052H     205120526  FL FL T           1
LTWVRMPTN 2211 22113     TF";

        fn date() -> chrono::NaiveDate {
            // A Thursday inside both schedules' validity (Mon-Fri).
            chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap()
        }

        fn index() -> schedule_query::ScheduleIndex {
            schedule_query::ScheduleIndex::from_text(&format!("{C01372}\n{C01355}"))
        }

        fn rows_for(rows: &[serde_json::Value], uid: &str) -> Vec<serde_json::Value> {
            rows.iter().filter(|r| r["uid"] == uid).cloned().collect()
        }

        fn tiplocs(rows: &[serde_json::Value]) -> Vec<String> {
            rows.iter()
                .map(|r| r["tiploc"].as_str().unwrap().to_string())
                .collect()
        }

        fn time(value: &serde_json::Value) -> Option<common::time::ClockTime> {
            value
                .as_str()
                .map(|s| common::time::ClockTime::parse_from_str(s, "%H:%M:%S").unwrap())
        }

        /// The published rows, turned into the planner's connection array the
        /// same way `crates/api`'s `data::trip_planning` does (uid groups in
        /// `seq` order).
        fn connections(rows: &[serde_json::Value]) -> Vec<schedule_query::Connection> {
            let mut by_uid: std::collections::BTreeMap<
                String,
                Vec<schedule_query::CallingPointForConnections>,
            > = std::collections::BTreeMap::new();
            for row in rows {
                by_uid
                    .entry(row["uid"].as_str().unwrap().to_string())
                    .or_default()
                    .push(schedule_query::CallingPointForConnections {
                        tiploc: row["tiploc"].as_str().unwrap().to_string(),
                        booked_arrival: time(&row["booked_arrival"]),
                        booked_departure: time(&row["booked_departure"]),
                        day_offset: row["day_offset"].as_u64().unwrap() as u8,
                        can_board: row["can_board"].as_bool().unwrap(),
                        can_alight: row["can_alight"].as_bool().unwrap(),
                        public_arrival: time(&row["public_arrival"]),
                        public_departure: time(&row["public_departure"]),
                    });
            }
            schedule_query::build_connections(
                by_uid
                    .iter()
                    .map(|(uid, points)| (uid.as_str(), points.as_slice())),
            )
        }

        fn plan(
            connections: &[schedule_query::Connection],
            from: &str,
            to: &str,
        ) -> Option<trip_planner::Journey> {
            let interchange = schedule_query::InterchangeData {
                station_of_crs: std::collections::HashMap::new(),
                modal_change: schedule_query::ModalChangeBuffer::default(),
                change_time_by_tiploc: std::collections::HashMap::new(),
                tiploc_to_crs: std::collections::HashMap::new(),
                crs_to_tiplocs: std::collections::HashMap::new(),
                fixed_links_from_crs: std::collections::HashMap::new(),
            };
            trip_planner::scan_connections(trip_planner::ScanOptions {
                connections,
                interchange: &interchange,
                from_tiplocs: &[from.to_string()],
                to_tiplocs: &[to.to_string()],
                departure_min: 0,
                date: date(),
            })
        }

        #[test]
        fn the_parser_keeps_both_stops_and_their_public_times() {
            let index = index();
            let c01372 = index.schedule_for_uid("C01372", date().into()).unwrap();
            let motherwell = c01372
                .calling_points
                .iter()
                .find(|cp| cp.tiploc.trim() == "MOTHRWL")
                .unwrap();
            assert_eq!(motherwell.activity.trim(), "D");
            assert_eq!(
                motherwell.public_arrival,
                common::time::ClockTime::from_hms_opt(17, 1, 0)
            );
            assert_eq!(motherwell.public_departure, None, "D: no public departure");

            let c01355 = index.schedule_for_uid("C01355", date().into()).unwrap();
            let watford = c01355
                .calling_points
                .iter()
                .find(|cp| cp.tiploc.trim() == "WATFDJ")
                .unwrap();
            assert_eq!(watford.activity.trim(), "U");
            assert_eq!(watford.public_arrival, None, "U: no public arrival");
            assert_eq!(
                watford.public_departure,
                common::time::ClockTime::from_hms_opt(20, 31, 0)
            );
        }

        #[test]
        fn a_set_down_only_stop_is_kept_in_the_calling_points_feed() {
            let rows = schedule_calling_points_full_rows(&index(), date());
            let c01372 = rows_for(&rows, "C01372");
            let names = tiplocs(&c01372);
            // Motherwell is a real passenger call (alight only): present in
            // the trip planner's graph and on the train page, flagged.
            let motherwell = c01372
                .iter()
                .find(|r| r["tiploc"] == "MOTHRWL")
                .unwrap_or_else(|| panic!("Motherwell must be published: {names:?}"));
            assert_eq!(motherwell["can_board"], false);
            assert_eq!(motherwell["can_alight"], true);
            assert_eq!(motherwell["public_arrival"], "17:01:00");
            assert_eq!(motherwell["public_departure"], serde_json::Value::Null);
            assert!(names.contains(&"CARLILE".to_string()), "{names:?}");
        }

        #[test]
        fn the_planner_alights_at_a_set_down_only_stop() {
            let rows = schedule_calling_points_full_rows(&index(), date());
            let connections = connections(&rows);
            // Carlisle -> Motherwell on 9S65 is a valid journey, planned on
            // the public times 16:02 -> 17:01 (P6), not the WTT 17:00H.
            let journey = plan(&connections, "CARLILE", "MOTHRWL")
                .expect("a set-down-only stop is somewhere to alight");
            assert_eq!(journey.departure_min, 16 * 60 + 2);
            assert_eq!(journey.arrival_min, 17 * 60 + 1);
        }

        #[test]
        fn the_planner_never_boards_at_a_set_down_only_stop() {
            let rows = schedule_calling_points_full_rows(&index(), date());
            assert!(plan(&connections(&rows), "MOTHRWL", "GLGC").is_none());
        }

        #[test]
        fn the_planner_never_alights_at_a_pick_up_only_stop() {
            let rows = schedule_calling_points_full_rows(&index(), date());
            let connections = connections(&rows);
            // 9G44 is pick-up only at Watford Junction, so a passenger from
            // Euston may not get off there, and these are the only trains.
            assert!(plan(&connections, "EUSTON", "WATFDJ").is_none());
            // Riding through it to Milton Keynes is fine.
            let through = plan(&connections, "EUSTON", "MKNSCEN").expect("ride through U");
            assert_eq!(through.departure_min, 20 * 60 + 16);
        }

        #[test]
        fn the_planner_boards_at_a_pick_up_only_stop() {
            let rows = schedule_calling_points_full_rows(&index(), date());
            let journey = plan(&connections(&rows), "WATFDJ", "MKNSCEN").unwrap();
            assert_eq!(journey.departure_min, 20 * 60 + 31);
            // The planner searches on the PUBLIC arrival, 20:51 (design doc
            // §10, P6), not the WTT 20:50H truncated to 20:50; the published
            // row carries both, the working one with its half-minute.
            assert_eq!(journey.arrival_min, 20 * 60 + 51);
            let milton_keynes = rows_for(&rows, "C01355")
                .into_iter()
                .find(|r| r["tiploc"] == "MKNSCEN")
                .unwrap();
            assert_eq!(milton_keynes["public_arrival"], "20:51:00");
            assert_eq!(milton_keynes["working_arrival"], "20:50:30");
        }

        /// Passing points stay in the feed, with their exact pass time, for
        /// the detailed working-timetable view; they are never boardable or
        /// alightable.
        #[test]
        fn passing_points_carry_their_pass_time_and_no_direction() {
            let rows = schedule_calling_points_full_rows(&index(), date());
            let watford_pass = rows_for(&rows, "C01372")
                .into_iter()
                .find(|r| r["tiploc"] == "WATFDJ")
                .unwrap();
            assert_eq!(watford_pass["working_pass"], "11:52:30");
            assert_eq!(watford_pass["booked_arrival"], serde_json::Value::Null);
            assert_eq!(watford_pass["can_board"], false);
            assert_eq!(watford_pass["can_alight"], false);
        }

        #[test]
        fn correct_departure_boards_respect_both_directions() {
            let tiploc_to_crs: std::collections::HashMap<String, String> = [
                ("EUSTON", "EUS"),
                ("WATFDJ", "WFJ"),
                ("MKNSCEN", "MKC"),
                ("CREWE", "CRE"),
                ("CARLILE", "CAR"),
                ("MOTHRWL", "MTH"),
                ("GLGC", "GLC"),
                ("WVRMPTN", "WVH"),
            ]
            .into_iter()
            .map(|(t, c)| (t.to_string(), c.to_string()))
            .collect();
            let by_crs = schedule_query::departures_by_crs(
                &index(),
                date().into(),
                common::time::ClockTime::MIN,
                &tiploc_to_crs,
            );
            let uids_at = |crs: &str| -> Vec<String> {
                by_crs
                    .get(crs)
                    .map(|d| d.iter().map(|d| d.uid.clone()).collect())
                    .unwrap_or_default()
            };
            assert!(
                !uids_at("MTH").contains(&"C01372".to_string()),
                "no boardable departure at a set-down-only stop"
            );
            assert!(
                uids_at("WFJ").contains(&"C01355".to_string()),
                "a pick-up-only stop is a boardable departure"
            );
        }
    }

    /// A `Config` for the `poll_once` tests, which pass their own sink (a
    /// [`sink::fake::FakePublishSink`]). `lines` is empty on purpose:
    /// `publish_schedule_line_population` then has nothing to publish,
    /// keeping these tests about the whole-network products.
    pub(super) fn test_config() -> Config {
        Config {
            database_url: ds_runtime::secret::Secret::new("postgres://unused@127.0.0.1:1/none"),
            storage_dir: std::path::PathBuf::from("/tmp/schedule-reference-test-does-not-exist"),
            poll_interval_secs: 1800,
            lines: common::config::LineCatalogue(vec![]),
            metrics_port: 0,
            metrics: ds_runtime::service_args::MetricsArgs {
                metrics_enabled: false,
            },
            health: ds_runtime::service_args::HealthArgs {
                health_bind_url: "127.0.0.1:0".to_string(),
                progress_stall_secs: 1800,
            },
            forward_publish_days: config::DEFAULT_FORWARD_PUBLISH_DAYS,
            skip_unchanged_dates: false,
            force_full_publish: false,
            startup_backoff: FAST_BACKOFF,
            publish_retry: config::PublishRetry {
                attempts: 3,
                backoff: FAST_BACKOFF,
            },
        }
    }

    /// Millisecond-scale backoff so retry tests do not wait out the
    /// production schedule.
    pub(super) const FAST_BACKOFF: ds_runtime::backoff::Backoff =
        ds_runtime::backoff::Backoff::new(Duration::from_millis(1), Duration::from_millis(5));

    #[test]
    fn telemetry_product_kinds_are_bounded() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 27).unwrap();
        for (key, kind) in [
            (product::STANOX_CRS.to_string(), "stanox_crs"),
            (product::TIPLOC_CRS.to_string(), "tiploc_crs"),
            (product::FIXED_LINKS.to_string(), "fixed_links"),
            ("fixed_links (ALF read failed)".to_string(), "fixed_links"),
            (
                product::line_population("c2c", date),
                "schedule_line_population",
            ),
            (
                product::network_departures(date),
                "schedule_network_departures",
            ),
            (
                product::destination_departures(date),
                "schedule_destination_departures",
            ),
            (
                product::calling_points_full(date),
                "schedule_calling_points_full",
            ),
            (
                "all CIF-derived products (MCA SCHEDULE read failed)".to_string(),
                "all_cif_derived",
            ),
            ("something new".to_string(), "other"),
        ] {
            assert_eq!(telemetry::product_kind(&key), kind, "{key}");
        }
    }

    #[test]
    fn telemetry_parses_a_delivery_dir_name() {
        assert_eq!(
            telemetry::delivery_timestamp("20260903T172830Z"),
            Some(1_788_456_510)
        );
        assert_eq!(telemetry::delivery_timestamp("not-a-delivery"), None);
    }

    /// SCHED-2: a publish's outcome is counted per product kind, and a
    /// seeded delivery sets the last-published gauge.
    #[tokio::test]
    async fn outcomes_and_the_seeded_delivery_are_exported() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let sink = FakePublishSink::new().with_last_completed(Some("20260903T172830Z"));
        let config = test_config();
        seed_and_report(&sink, &config).await;

        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 27).unwrap();
        let mut outcome = CycleOutcome::default();
        outcome.succeeded(product::destination_departures(date));
        outcome.retryable(product::calling_points_full(date));
        outcome.permanent("fixed_links (ALF parsed to zero links)");

        let rendered = handle.render();
        for line in [
            "distant_signal_schedule_reference_last_published_delivery_timestamp_seconds 1788456510",
            r#"distant_signal_schedule_reference_publishes_total{product="schedule_destination_departures",outcome="published"} 1"#,
            r#"distant_signal_schedule_reference_publishes_total{product="schedule_calling_points_full",outcome="retryable"} 1"#,
            r#"distant_signal_schedule_reference_publishes_total{product="fixed_links",outcome="permanent"} 1"#,
            r#"distant_signal_schedule_reference_publishes_total{product="stanox_crs",outcome="retryable"} 0"#,
        ] {
            assert!(rendered.contains(line), "missing {line} in:\n{rendered}");
        }
    }

    /// PL-15e: the seeded gauge reads 1 once the seed has returned.
    #[tokio::test]
    async fn seed_and_report_sets_the_seeded_gauge() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let config = test_config();

        assert_eq!(
            seed_and_report(&FakePublishSink::new(), &config).await,
            None
        );
        let rendered = handle.render();
        assert!(
            rendered.contains("distant_signal_schedule_reference_seeded 1"),
            "{rendered}"
        );
    }

    /// The seeding half of the 2026-09-25 restart-dedup fix: after a restart,
    /// this service must seed its dedup state from ITS OWN completion marker,
    /// so it neither redundantly republishes a delivery it already finished
    /// nor skips one it never finished.
    #[tokio::test]
    async fn seed_last_processed_delivery_seeds_from_its_own_completion_marker() {
        let sink = FakePublishSink::new().with_last_completed(Some("20260903T172830Z"));
        let seeded = seed_last_processed_delivery(&sink, &test_config()).await;

        assert_eq!(
            seeded,
            Some("20260903T172830Z".to_string()),
            "must seed the exact dir_name a real discovery::latest_complete_delivery scan finds"
        );
        assert_eq!(sink.count(fake::LAST_PUBLISH), 1);
    }

    /// **The regression test for finding #1 (High).** The dedup marker comes
    /// from `schedule-reference`'s own completion record, never from
    /// `schedule-ingest`'s extraction record (`schedule_feed_ingests`): the
    /// sink has no way to read the latter at all. A delivery `schedule-ingest`
    /// extracted but this service never finished publishing (it was
    /// restarted mid-cycle) has no completion marker, so the seed falls back
    /// to first-run behavior and the delivery is processed. Seeding from the
    /// ingest record made `poll_once` short-circuit on "no new delivery" and
    /// silently skip every product for that delivery until the next one
    /// landed ~24 hours later.
    #[tokio::test]
    async fn seed_last_processed_delivery_does_not_seed_from_schedule_ingests_extraction_record() {
        let sink = FakePublishSink::new();
        assert_eq!(
            seed_last_processed_delivery(&sink, &test_config()).await,
            None,
            "a delivery schedule-ingest extracted but schedule-reference never published must NOT \
             be treated as already processed -- that is the bug that silently loses a whole day of \
             every published product"
        );
        assert_eq!(
            sink.calls()
                .iter()
                .map(|call| call.endpoint)
                .collect::<Vec<_>>(),
            [fake::LAST_PUBLISH],
            "the seed reads this service's own marker and nothing else"
        );
    }

    /// A genuinely fresh deployment (an empty `schedule_reference_publishes`
    /// table) is a real, valid case -- not an error -- and must fall back to
    /// this service's pre-existing first-run behavior.
    #[tokio::test]
    async fn seed_last_processed_delivery_falls_back_to_none_when_no_prior_record_exists() {
        assert_eq!(
            seed_last_processed_delivery(&FakePublishSink::new(), &test_config()).await,
            None,
            "an empty schedule_reference_publishes table must fall back to None/first-run behavior"
        );
    }

    /// **2026-09-26 node-reboot regression.** A read that fails (here: twice,
    /// as the api answered 502 while the node came back) must NOT be read as
    /// "no completed cycle": it is retried, and the answer it eventually gets
    /// -- a completed delivery -- is what seeds the marker. Falling back to
    /// `None` here is what republished a finished delivery in full.
    #[tokio::test]
    async fn seed_last_processed_delivery_retries_a_failed_get_instead_of_falling_back_to_first_run()
     {
        let sink = FakePublishSink::new().with_last_completed(Some("20260926T200045Z"));
        sink.fail(fake::LAST_PUBLISH, 2, Fail::Transient);

        assert_eq!(
            seed_last_processed_delivery(&sink, &test_config()).await,
            Some("20260926T200045Z".to_string()),
            "a transient fetch failure must be retried, not treated as a first run"
        );
        assert_eq!(sink.count(fake::LAST_PUBLISH), 3);
    }

    /// The same for a database that stays unreachable: the seed keeps
    /// retrying; bounded here by a timeout because the retry is, by design,
    /// unbounded.
    #[tokio::test]
    async fn seed_last_processed_delivery_keeps_retrying_while_the_database_is_unreachable() {
        let sink = FakePublishSink::new();
        sink.fail(fake::LAST_PUBLISH, u64::MAX, Fail::Transient);

        let result = tokio::time::timeout(
            Duration::from_millis(300),
            seed_last_processed_delivery(&sink, &test_config()),
        )
        .await;

        assert!(
            result.is_err(),
            "an unreachable database must keep the seed retrying, never resolve to first-run \
             None; got {result:?}"
        );
        assert!(sink.count(fake::LAST_PUBLISH) > 1);
    }
}

/// End-to-end `poll_once` coverage for finding #2 (High): six of this
/// service's seven publishes logged `"will retry next cycle"` and never did,
/// because `last_processed_delivery` advanced after the FIRST one.
///
/// These drive the real `poll_once` against a real delivery directory on disk
/// and a recording sink, because that is the only place the bug was observable:
/// every individual publish function already "worked", and what was broken was
/// the sequencing between them.
#[cfg(test)]
mod poll_once_retry_tests {
    use super::sink::fake::FakePublishSink;
    use super::*;

    /// One real, minimal delivery directory of the exact shape
    /// `schedule-ingest` produces and `discovery::latest_complete_delivery`
    /// accepts: a timestamp-named directory holding an `RJTTF<n>MCA.txt` and
    /// an `RJTTF<n>MSN.txt`.
    ///
    /// The MCA carries a byte-verbatim real `TI` record (so the STANOX/CRS and
    /// TIPLOC/CRS publishes have something real to resolve) plus one
    /// `BS`/`LO`/`LT` schedule block whose date range is generated around
    /// `today` so the CIF-derived products resolve it for the dates this
    /// service actually publishes. The `BS` line is the byte-verbatim real
    /// `C00573` record from `schedule_query::parse`'s own fixtures with only
    /// its UID, date range and days-run field replaced.
    pub(super) fn write_fixture_delivery(root: &std::path::Path, dir_name: &str) {
        const TI_EUSTON: &str =
            "TIEUSTON 00144400NLONDON EUSTON             724102893EUSLONDON EUSTON           ";
        const BS_REAL: &str =
            "BSNC005732605172612060000001 PXX1S003101121194800 DMU    125      S A T        P";
        const LO_EUSTON: &str = "LOEUSTON  0822 08227  C      TB";
        const LT_EUSTON: &str = "LTEUSTON  0904 09079     TF";
        const A_WATRLMN: &str = "A    LONDON WATERLOO               3WATRLMNWAT   WAT15312 6179815";

        let today = london_local_date_now();
        let from = (today - chrono::Duration::days(1))
            .format("%y%m%d")
            .to_string();
        // Wider than the default publish window (`Config::forward_publish_days`)
        // so every date this cycle publishes resolves the schedule, not just
        // the first.
        let to = (today + chrono::Duration::days(30))
            .format("%y%m%d")
            .to_string();
        let bs = format!("BSNT00001{from}{to}1111111{}", &BS_REAL[28..]);

        let dir = root.join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("RJTTF942MCA.txt"),
            format!("{TI_EUSTON}\n{bs}\n{LO_EUSTON}\n{LT_EUSTON}\n"),
        )
        .unwrap();
        std::fs::write(dir.join("RJTTF942MSN.txt"), format!("{A_WATRLMN}\n")).unwrap();
        // Marked complete, as schedule-ingest does last (PL-6).
        std::fs::write(dir.join(common::schedule_delivery::COMPLETE_MARKER), b"").unwrap();
    }

    /// **The regression test for finding #2.** The LAST of the seven publishes
    /// fails; the delivery must NOT be recorded as processed, so the next
    /// cycle retries it -- which is exactly what every one of those publishes'
    /// own log lines has always claimed and, before this fix, never did.
    #[tokio::test]
    async fn a_failing_late_publish_leaves_the_delivery_unprocessed_so_the_next_cycle_retries_it() {
        let sink = FakePublishSink::new();
        sink.fail(
            sink::fake::CALLING_POINTS_FULL,
            u64::MAX,
            sink::fake::Fail::Transient,
        );

        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), "20260925T180000Z");
        let mut config = poll_once_tests::test_config();
        config.storage_dir = storage.path().to_path_buf();

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state)
            .await
            .expect("a failed publish is logged and accumulated, never a hard cycle error");

        assert_eq!(
            state.last_processed_delivery, None,
            "one failed publish must leave the dedup marker untouched, so the NEXT cycle \
             reprocesses and republishes the whole delivery"
        );
        assert_eq!(
            sink.count("schedule-reference-publishes"),
            0,
            "a cycle that did not fully publish must not write the durable completion marker"
        );
        // The products AFTER the failing one in the cycle must still have been
        // attempted this cycle -- a failure is log-and-continue, not abort.
        assert!(
            sink.count("schedule-destination-departures") > 0,
            "the sibling product published in the same per-date loop must still be attempted"
        );
    }

    /// The mirror image: every publish succeeds, so the delivery IS recorded
    /// as processed both in memory and durably, and a second `poll_once` with
    /// no new delivery does nothing.
    #[tokio::test]
    async fn a_fully_successful_cycle_advances_the_marker_and_records_the_durable_completion() {
        let sink = FakePublishSink::new();

        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), "20260925T180000Z");
        let mut config = poll_once_tests::test_config();
        config.storage_dir = storage.path().to_path_buf();

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state).await.expect("cycle");

        assert_eq!(
            state.last_processed_delivery,
            Some("20260925T180000Z".to_string()),
            "a fully successful cycle must advance the dedup marker"
        );
        assert_eq!(
            sink.count("schedule-reference-publishes"),
            1,
            "a fully successful cycle must write exactly one durable completion marker"
        );

        let stanox_posts_after_first_cycle = sink.count("stanox-crs");
        poll_once(&sink, &config, &mut state)
            .await
            .expect("second cycle");
        assert_eq!(
            sink.count("stanox-crs"),
            stanox_posts_after_first_cycle,
            "a second cycle with no new delivery must publish nothing at all"
        );
    }

    /// A cycle that publishes reports the RSS it leaves behind once its
    /// freed heap is released ([`ReleaseAfterPublish`]); a cycle with nothing
    /// new to publish leaves the gauge alone.
    #[tokio::test]
    async fn a_publish_cycle_reports_its_post_publish_rss() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let gauge = "distant_signal_schedule_reference_post_publish_resident_memory_bytes";
        let sink = FakePublishSink::new();
        let storage = tempfile::tempdir().unwrap();
        let mut config = poll_once_tests::test_config();
        config.storage_dir = storage.path().to_path_buf();
        let mut state = PublishState::default();

        poll_once(&sink, &config, &mut state).await.expect("cycle");
        assert!(
            !handle.render().contains(gauge),
            "no delivery yet: nothing published, nothing to report"
        );

        write_fixture_delivery(storage.path(), "20260925T180000Z");
        poll_once(&sink, &config, &mut state).await.expect("cycle");
        let rendered = handle.render();
        let rss: f64 = rendered
            .lines()
            .find_map(|line| line.strip_prefix(gauge))
            .unwrap_or_else(|| panic!("missing {gauge} in:\n{rendered}"))
            .trim()
            .parse()
            .expect("a number");
        assert!(rss > 0.0, "{rendered}");
    }

    /// A publish failure that reprocessing the SAME delivery cannot fix (this
    /// delivery's ALF member parses to zero fixed links) must NOT hold the
    /// delivery back -- otherwise this service would re-parse a 700MB+ file
    /// and rebuild millions of rows every `poll_interval_secs`, forever, to
    /// reach the same conclusion. It must also not write the durable
    /// completion marker, since the cycle genuinely did not fully publish.
    #[tokio::test]
    async fn a_permanently_failing_product_does_not_trap_the_delivery_in_a_retry_loop() {
        let sink = FakePublishSink::new();

        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), "20260925T180000Z");
        // A present-but-unparseable ALF member: reads fine, parses to zero
        // links. `publish_fixed_links` refuses to publish an empty batch
        // (it would wipe the table) and records a PERMANENT failure.
        std::fs::write(
            storage.path().join("20260925T180000Z/RJTTF942ALF.txt"),
            "not an ALF record at all\n",
        )
        .unwrap();
        let mut config = poll_once_tests::test_config();
        config.storage_dir = storage.path().to_path_buf();

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state).await.expect("cycle");

        assert_eq!(
            state.last_processed_delivery,
            Some("20260925T180000Z".to_string()),
            "a failure reprocessing cannot fix must not hold the delivery back"
        );
        assert_eq!(
            sink.count("fixed-links"),
            0,
            "an ALF that parses to zero links must not be published (it would wipe the table)"
        );
        assert_eq!(
            sink.count("schedule-reference-publishes"),
            0,
            "a cycle with any failed product must not claim a complete publish in api's durable \
             record -- a restart should still re-attempt this delivery"
        );
    }
}

/// 2026-09-26 node-reboot follow-up: a product that fails is retried within
/// the cycle, and one that keeps failing is the ONLY thing the next cycle
/// republishes.
#[cfg(test)]
mod per_product_retry_tests {
    use super::poll_once_retry_tests::write_fixture_delivery;
    use super::sink::fake::{Call, Fail, FakePublishSink};
    use super::*;
    use std::collections::HashSet;

    const DELIVERY: &str = "20260926T200045Z";

    fn setup() -> (Config, tempfile::TempDir) {
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let mut config = poll_once_tests::test_config();
        config.storage_dir = storage.path().to_path_buf();
        (config, storage)
    }

    fn publish_ids(calls: &[Call], endpoint: &str) -> Vec<String> {
        calls
            .iter()
            .filter(|call| call.endpoint == endpoint)
            .map(|call| {
                call.query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("publish_id="))
                    .map(str::to_owned)
                    .expect("every non-empty per-date chunk carries a publish_id")
            })
            .collect()
    }

    /// A one-off failure of a small product and of one per-date chunk is
    /// absorbed by the in-cycle retry: the delivery is marked processed and
    /// the durable marker written in the same cycle, and the retried per-date
    /// publish ran under a NEW `publish_id`, not the abandoned one.
    #[tokio::test]
    async fn a_transient_product_failure_is_retried_and_the_delivery_is_marked_processed() {
        let sink = FakePublishSink::new();
        let (config, _storage) = setup();
        sink.fail("stanox-crs", 1, Fail::Transient);
        sink.fail("schedule-calling-points-full", 1, Fail::Transient);

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state).await.expect("cycle");

        assert_eq!(state.last_processed_delivery.as_deref(), Some(DELIVERY));
        assert!(state.partial.is_none());
        assert_eq!(sink.count("stanox-crs"), 2);
        assert_eq!(
            sink.count("schedule-reference-publishes"),
            1,
            "every product published (one after a retry), so the durable marker is written"
        );
        let requests = sink.calls();
        let ids = publish_ids(&requests, "schedule-calling-points-full");
        assert_eq!(
            ids.len(),
            usize::try_from(config.forward_publish_days + 2).unwrap(),
            "one POST per date, plus the one retried"
        );
        let distinct: HashSet<&String> = ids.iter().collect();
        assert_eq!(
            distinct.len(),
            ids.len(),
            "the retried publish must start a fresh publish_id: {ids:?}"
        );
    }

    /// A product that fails every in-cycle attempt leaves the delivery
    /// unmarked -- and the next cycle republishes that product ALONE, then
    /// marks the delivery processed and writes the durable marker.
    #[tokio::test]
    async fn a_persistent_failure_leaves_the_delivery_unmarked_and_only_it_is_redone_next_cycle() {
        let sink = FakePublishSink::new();
        let (config, _storage) = setup();
        sink.fail("tiploc-crs", u64::MAX, Fail::Transient);

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state)
            .await
            .expect("cycle 1");

        assert_eq!(state.last_processed_delivery, None);
        assert_eq!(
            sink.count("tiploc-crs"),
            config.publish_retry.attempts as usize
        );
        assert_eq!(sink.count("schedule-reference-publishes"), 0);
        let partial = state.partial.as_ref().expect("partial progress is kept");
        assert_eq!(partial.delivery, DELIVERY);
        assert!(!partial.published.contains(product::TIPLOC_CRS));
        assert!(partial.published.contains(product::STANOX_CRS));

        // `api`/the IdP recover.
        sink.reset();

        poll_once(&sink, &config, &mut state)
            .await
            .expect("cycle 2");

        assert_eq!(state.last_processed_delivery.as_deref(), Some(DELIVERY));
        assert!(state.partial.is_none());
        assert_eq!(sink.count("tiploc-crs"), 1);
        for already_published in [
            "stanox-crs",
            "schedule-network-departures",
            "schedule-destination-departures",
            "schedule-calling-points-full",
        ] {
            assert_eq!(
                sink.count(already_published),
                0,
                "{already_published} published in cycle 1 and must not be republished"
            );
        }
        assert_eq!(
            sink.count("schedule-reference-publishes"),
            1,
            "once every product has published, across cycles, the durable marker is written"
        );
    }

    /// Per-date tracking: when one per-date product fails for every date,
    /// the next cycle redoes exactly those dates of that product and none of
    /// its sibling's.
    #[tokio::test]
    async fn only_the_failed_per_date_product_is_republished_next_cycle() {
        let sink = FakePublishSink::new();
        let (mut config, _storage) = setup();
        config.publish_retry.attempts = 1;
        sink.fail("schedule-calling-points-full", u64::MAX, Fail::Transient);

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state)
            .await
            .expect("cycle 1");
        assert_eq!(state.last_processed_delivery, None);

        sink.reset();

        poll_once(&sink, &config, &mut state)
            .await
            .expect("cycle 2");

        assert_eq!(state.last_processed_delivery.as_deref(), Some(DELIVERY));
        assert_eq!(
            sink.count("schedule-calling-points-full"),
            usize::try_from(config.forward_publish_days + 1).unwrap()
        );
        assert_eq!(sink.count("schedule-destination-departures"), 0);
        assert_eq!(sink.count("stanox-crs"), 0);
    }

    /// Every distinct service date written to `endpoint`: from a row's
    /// `service_date` fields, or the `service_date` parameter (an empty
    /// publish, and every `schedule_services` write).
    fn published_dates(
        calls: &[Call],
        endpoint: &str,
    ) -> std::collections::BTreeSet<chrono::NaiveDate> {
        let mut dates = std::collections::BTreeSet::new();
        for call in calls.iter().filter(|call| call.endpoint == endpoint) {
            if let Some(date) = call
                .query
                .split('&')
                .find_map(|pair| pair.strip_prefix("service_date="))
            {
                dates.insert(date.parse().expect("service_date is a date"));
            }
            if let serde_json::Value::Array(rows) = &call.body {
                for row in rows {
                    if let Some(date) = row.get("service_date").and_then(|d| d.as_str()) {
                        dates.insert(date.parse().expect("row service_date is a date"));
                    }
                }
            }
        }
        dates
    }

    /// The default window publishes four weeks ahead, not one: every
    /// per-date product reaches today+28 (the fixture schedule runs to
    /// today+30), and nothing past it.
    #[tokio::test]
    async fn the_per_date_products_are_published_through_the_whole_forward_window() {
        let sink = FakePublishSink::new();
        let (config, _storage) = setup();
        assert_eq!(config.forward_publish_days, 28);

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state).await.expect("cycle");
        assert_eq!(state.last_processed_delivery.as_deref(), Some(DELIVERY));

        let today = london_local_date_now();
        let expected: std::collections::BTreeSet<chrono::NaiveDate> = (0..=28)
            .map(|offset| today + chrono::Duration::days(offset))
            .collect();
        let requests = sink.calls();
        for endpoint in [
            "schedule-destination-departures",
            "schedule-calling-points-full",
            "schedule-services",
        ] {
            assert_eq!(published_dates(&requests, endpoint), expected, "{endpoint}");
        }
        // The far end has real rows, not just an empty clearing publish.
        let last = today + chrono::Duration::days(28);
        let far_rows = requests
            .iter()
            .filter(|call| call.endpoint == "schedule-calling-points-full")
            .filter_map(|call| call.body.as_array().cloned())
            .flatten()
            .filter(|row| row["service_date"] == last.to_string())
            .count();
        assert!(
            far_rows > 0,
            "today+28 must carry the fixture's calling points"
        );
    }

    /// The window is a setting: a shorter one publishes only its own dates.
    #[tokio::test]
    async fn a_configured_forward_window_bounds_the_published_dates() {
        let sink = FakePublishSink::new();
        let (mut config, _storage) = setup();
        config.forward_publish_days = 10;

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state).await.expect("cycle");

        let today = london_local_date_now();
        let requests = sink.calls();
        let dates = published_dates(&requests, "schedule-calling-points-full");
        assert_eq!(dates.len(), 11);
        assert_eq!(dates.first(), Some(&today));
        assert_eq!(dates.last(), Some(&(today + chrono::Duration::days(10))));
    }

    /// DQ6/SCHED-1: a refused product is permanent for this delivery. It is
    /// sent once (no in-cycle retries), the delivery is marked processed in
    /// memory so the next cycle does not redo it, the durable completion
    /// marker is NOT written, and the rejection is counted.
    #[tokio::test]
    async fn a_rejected_product_is_not_retried_and_writes_no_completion_marker() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let sink = FakePublishSink::new();
        let (config, _storage) = setup();
        sink.fail("tiploc-crs", u64::MAX, Fail::Rejected);

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state)
            .await
            .expect("cycle 1");

        assert_eq!(
            sink.count("tiploc-crs"),
            1,
            "a rejection is not retried within the cycle"
        );
        assert_eq!(state.last_processed_delivery.as_deref(), Some(DELIVERY));
        assert_eq!(
            sink.count("schedule-reference-publishes"),
            0,
            "a rejected product means the delivery did not fully publish"
        );
        let rendered = handle.render();
        assert!(
            rendered.contains(
                r#"distant_signal_schedule_reference_publishes_total{product="tiploc_crs",outcome="rejected"} 1"#
            ),
            "{rendered}"
        );

        // The next cycle sees the delivery as processed: nothing is resent.
        poll_once(&sink, &config, &mut state)
            .await
            .expect("cycle 2");
        assert_eq!(sink.count("tiploc-crs"), 1);
    }

    /// The per-date chunked products keep the rejection through their error
    /// wrapping.
    #[tokio::test]
    async fn a_rejected_chunk_of_a_per_date_product_is_not_retried() {
        {
            let status = "rejected";
            let sink = FakePublishSink::new();
            let (config, _storage) = setup();
            sink.fail("schedule-calling-points-full", u64::MAX, Fail::Rejected);

            let mut state = PublishState::default();
            poll_once(&sink, &config, &mut state).await.expect("cycle");

            assert_eq!(
                sink.count("schedule-calling-points-full"),
                usize::try_from(config.forward_publish_days + 1).unwrap(),
                "{status}: one attempt per date, no retries"
            );
            assert_eq!(state.last_processed_delivery.as_deref(), Some(DELIVERY));
            assert_eq!(sink.count("schedule-reference-publishes"), 0);
        }
    }

    /// A rejection alongside a transient failure: the delivery stays
    /// unmarked for the transient one, and the next cycle retries only that,
    /// not the rejected product. The durable marker is still never written.
    #[tokio::test]
    async fn a_rejected_product_is_skipped_when_the_delivery_resumes() {
        let sink = FakePublishSink::new();
        let (config, _storage) = setup();
        sink.fail("tiploc-crs", u64::MAX, Fail::Rejected);
        sink.fail("stanox-crs", u64::MAX, Fail::Transient);

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state)
            .await
            .expect("cycle 1");
        assert_eq!(state.last_processed_delivery, None);

        sink.reset();

        poll_once(&sink, &config, &mut state)
            .await
            .expect("cycle 2");
        assert_eq!(state.last_processed_delivery.as_deref(), Some(DELIVERY));
        assert_eq!(sink.count("stanox-crs"), 1);
        assert_eq!(
            sink.count("tiploc-crs"),
            0,
            "the rejected product is not resent for the same delivery"
        );
        assert_eq!(sink.count("schedule-reference-publishes"), 0);
    }

    /// DQ11/PL-9: each line's population is published for today AND
    /// tomorrow, so the rail-day rollover finds the new day already there.
    #[tokio::test]
    async fn line_populations_are_published_for_today_and_tomorrow() {
        let sink = FakePublishSink::new();
        let (mut config, _storage) = setup();
        config.lines = common::config::LineCatalogue(vec![common::LineDefinition {
            id: "test-euston-line".to_string(),
            name: "Test".to_string(),
            mode: "rail".to_string(),
            category: "national-rail".to_string(),
            operators: vec![],
            stations: vec![common::Station {
                crs: "EUS".to_string(),
                tiploc: None,
                role: "major".to_string(),
                segment: None,
            }],
            sample_stations: vec![],
            match_keywords: vec![],
            excluded_keywords: vec![],
            severity_overrides: std::collections::HashMap::new(),
            destination_crs_filter: vec![],
            headcode_prefixes: vec![],
            full_coverage_enabled: true,
            pass_through: Vec::new(),
            crs_aliases: std::collections::BTreeMap::new(),
            trunk_for: Vec::new(),
            opens: None,
        }]);

        let mut state = PublishState::default();
        poll_once(&sink, &config, &mut state).await.expect("cycle");

        let today = london_local_date_now();
        let mut dates: Vec<String> = sink
            .calls_to("schedule-line-population")
            .into_iter()
            .map(|call| {
                let body = call.body;
                assert_eq!(body["line_id"], "test-euston-line");
                assert_eq!(
                    body["population"].as_array().map(Vec::len),
                    Some(1),
                    "the fixture schedule runs both days"
                );
                body["service_date"].as_str().unwrap().to_string()
            })
            .collect();
        dates.sort();
        assert_eq!(
            dates,
            vec![
                today.to_string(),
                (today + chrono::Duration::days(1)).to_string()
            ]
        );
        assert_eq!(state.last_processed_delivery.as_deref(), Some(DELIVERY));
    }

    /// A newer delivery supersedes a partly published one: it is published
    /// in full, not "resumed" with the old delivery's progress.
    #[tokio::test]
    async fn a_newer_delivery_does_not_inherit_a_partial_ones_progress() {
        let sink = FakePublishSink::new();
        let (config, storage) = setup();
        write_fixture_delivery(storage.path(), "20260927T200045Z");

        let mut state = PublishState {
            last_processed_delivery: None,
            settled: None,
            partial: Some(PartialDelivery {
                delivery: DELIVERY.to_string(),
                published: [product::STANOX_CRS.to_string()].into_iter().collect(),
                rejected: HashSet::default(),
            }),
        };
        poll_once(&sink, &config, &mut state).await.expect("cycle");

        assert_eq!(
            state.last_processed_delivery.as_deref(),
            Some("20260927T200045Z")
        );
        assert_eq!(sink.count("stanox-crs"), 1);
    }
}

/// Coverage for finding #3 (High): the largest published product
/// (`schedule_calling_points_full`) was sent as one POST per date, plausibly
/// at or over `api`'s 100MB body limit and this crate's 30s
/// `REQUEST_TIMEOUT`, eight times per cycle -- and the `rows.chunks(50_000)`
/// fallback its own doc comment described was never implemented.
///
/// The tests that matter here are the ones about the CONTRACT, not the split:
/// chunking a wholesale-replace publish is only safe if exactly one chunk per
/// date is allowed to clear the date.
#[cfg(test)]
mod chunked_publish_tests {
    use super::sink::fake::{self, Fail, FakePublishSink};
    use super::*;

    fn rows(count: usize) -> Vec<serde_json::Value> {
        (0..count)
            .map(|i| serde_json::json!({ "service_date": "2026-09-25", "seq": i }))
            .collect()
    }

    /// Every chunk written, as (rows, the chunk protocol's parameters).
    fn capture_posts(sink: &FakePublishSink) -> Vec<(usize, String)> {
        sink.calls_to(fake::CALLING_POINTS_FULL)
            .into_iter()
            .map(|call| {
                let rows = call.body.as_array().expect("rows are a JSON array").len();
                (rows, call.query)
            })
            .collect()
    }

    /// **The core contract test.** Several chunks per date, and exactly ONE of
    /// them -- the first -- carries `first_chunk=true`. If every chunk carried it,
    /// each chunk's `DELETE ... WHERE service_date = ANY(...)` would delete
    /// the chunks before it and the date would end up holding only the last
    /// chunk: a far worse bug than the oversized body this chunking prevents.
    #[tokio::test]
    async fn only_the_first_chunk_of_a_date_is_allowed_to_clear_that_date() {
        let sink = FakePublishSink::new();

        post_date_scoped_rows_in_chunks(&sink, &rows(PUBLISH_CHUNK_ROWS * 2 + 1))
            .await
            .expect("all chunks accepted");

        let posts = capture_posts(&sink);
        assert_eq!(posts.len(), 3, "2*chunk+1 rows must be split into 3 chunks");
        let (publish_id, posts) = one_publish_id(posts);
        assert_eq!(
            posts,
            vec![
                (
                    PUBLISH_CHUNK_ROWS,
                    "first_chunk=true&publish_id=<id>".to_string()
                ),
                (
                    PUBLISH_CHUNK_ROWS,
                    "first_chunk=false&publish_id=<id>".to_string()
                ),
                (
                    1,
                    format!(
                        "first_chunk=false&publish_id=<id>&last_chunk=true&total_rows={}",
                        PUBLISH_CHUNK_ROWS * 2 + 1
                    )
                ),
            ],
            "only the first chunk discards an abandoned publish's staged keys, and only the \
             last chunk (carrying the whole publish's row count) may delete missing rows \
             (publish_id {publish_id})"
        );
    }

    /// Asserts every captured POST carries the SAME non-empty `publish_id`
    /// (every chunk of one publish must share it, or the final chunk's staged
    /// key count can never match), and returns it together with the posts'
    /// query strings with that id replaced by `<id>`.
    fn one_publish_id(posts: Vec<(usize, String)>) -> (String, Vec<(usize, String)>) {
        let ids: Vec<String> = posts
            .iter()
            .map(|(_, query)| {
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("publish_id="))
                    .expect("every diff-protocol chunk carries a publish_id")
                    .to_string()
            })
            .collect();
        let publish_id = ids[0].clone();
        assert_ne!(publish_id, "");
        assert!(
            ids.iter().all(|id| *id == publish_id),
            "every chunk of one publish must carry the same publish_id; got {ids:?}"
        );
        let posts = posts
            .into_iter()
            .map(|(len, query)| (len, query.replace(&publish_id, "<id>")))
            .collect();
        (publish_id, posts)
    }

    /// Two publishes (two dates, or the same date on two cycles) must never
    /// share a `publish_id` -- otherwise one publish's final chunk would count
    /// and diff against the other's staged keys.
    #[test]
    fn every_publish_gets_a_distinct_url_safe_publish_id() {
        let ids: std::collections::HashSet<String> = (0..1000).map(|_| new_publish_id()).collect();
        assert_eq!(ids.len(), 1000);
        for id in &ids {
            assert!(
                id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "publish ids go on the URL unencoded, so must be URL-safe: {id}"
            );
        }
    }

    /// A publish small enough to fit in one chunk is exactly one write that is
    /// both the first chunk (discards abandoned staged keys) and the last
    /// (deletes missing rows).
    #[tokio::test]
    async fn a_publish_that_fits_in_one_chunk_is_still_exactly_one_replacing_post() {
        let sink = FakePublishSink::new();

        post_date_scoped_rows_in_chunks(&sink, &rows(10))
            .await
            .expect("accepted");

        let (_, posts) = one_publish_id(capture_posts(&sink));
        assert_eq!(
            posts,
            vec![(
                10,
                "first_chunk=true&publish_id=<id>&last_chunk=true&total_rows=10".to_string()
            )]
        );
    }

    /// PL-14: an empty publish is exactly one write that is both the first
    /// and the final chunk, with `total_rows=0` and its `service_date`, so
    /// the sink clears the date's previous rows.
    #[tokio::test]
    async fn an_empty_publish_is_one_post_and_never_silently_skipped() {
        let sink = FakePublishSink::new();

        post_date_scoped_rows_in_chunks(&sink, &[])
            .await
            .expect("accepted");

        let (_, posts) = one_publish_id(capture_posts(&sink));
        assert_eq!(
            posts,
            vec![(
                0,
                "first_chunk=true&publish_id=<id>&last_chunk=true&total_rows=0\
                 &service_date=2026-09-27"
                    .to_string()
            )]
        );
    }

    /// PL-14's guard: when the whole window is empty, nothing is sent and
    /// the failure is permanent for the delivery (not a clearing publish).
    #[tokio::test]
    async fn an_empty_publish_is_refused_when_the_whole_window_is_empty() {
        let sink = FakePublishSink::new();

        let err = post_date_scoped_row_stream(
            &sink,
            DatedProduct::CallingPointsFull,
            std::iter::empty::<serde_json::Value>(),
            EmptyPublish::Refuse,
        )
        .await
        .expect_err("refused");
        assert!(err.downcast_ref::<RefusedToClear>().is_some());
        assert_eq!(capture_posts(&sink), []);

        let mut outcome = CycleOutcome::default();
        outcome.failed("schedule_calling_points_full/2026-09-27", &err);
        assert!(outcome.may_advance_marker());
        assert!(!outcome.fully_published());
    }

    /// A failing chunk must surface as an error naming WHICH chunk failed, so
    /// the caller records a retryable failure and the next cycle republishes
    /// the whole date from a `first_chunk=true` chunk.
    #[tokio::test]
    async fn a_failing_chunk_is_an_error_that_names_the_chunk() {
        let sink = FakePublishSink::new();
        sink.fail(fake::CALLING_POINTS_FULL, u64::MAX, Fail::Rejected);

        let err = post_date_scoped_rows_in_chunks(&sink, &rows(5))
            .await
            .expect_err("a rejection must not be swallowed");
        let message = format!("{err}");
        assert!(
            message.contains("chunk 1/1") && message.contains("first_chunk=true"),
            "error must identify the chunk and its first_chunk flag; got: {message}"
        );
    }
}

/// 2026-09-27 incident: the in-cycle retry of a per-date publish whose final
/// chunk timed out client-side started a whole new publish -- and a whole new
/// server-side delete -- while `api` was still running the first one (the
/// HTTP sink, retired in release B; the db sink keeps the rule). Driven
/// through the real [`publish_with_retry`] + [`post_date_scoped_row_stream`]
/// pair the per-date publishers use.
#[cfg(test)]
mod final_chunk_retry_tests {
    use super::sink::fake::{self, Fail, FakePublishSink};
    use super::*;

    const ATTEMPTS: u32 = 3;

    fn retry() -> config::PublishRetry {
        config::PublishRetry {
            attempts: ATTEMPTS,
            backoff: ds_runtime::backoff::Backoff::new(
                Duration::from_millis(1),
                Duration::from_millis(1),
            ),
        }
    }

    fn rows(count: usize) -> Vec<serde_json::Value> {
        (0..count)
            .map(|i| serde_json::json!({ "service_date": "2026-09-27", "seq": i }))
            .collect()
    }

    /// Publishes 3 rows (one chunk, so it is also the final chunk), every
    /// final chunk failing with `fail`, under the production retry wrapper;
    /// returns the result and how many final chunks were sent.
    async fn publish_against(fail: Fail) -> (anyhow::Result<()>, usize) {
        let sink = FakePublishSink::new();
        sink.fail_final_chunks(fake::CALLING_POINTS_FULL, u64::MAX, fail);
        let rows = rows(3);

        let result = publish_with_retry(&sink, &retry(), "test/2026-09-27", async || {
            post_date_scoped_row_stream(
                &sink,
                DatedProduct::CallingPointsFull,
                rows.iter().cloned(),
                EmptyPublish::Clear(chrono::NaiveDate::from_ymd_opt(2026, 9, 27).unwrap()),
            )
            .await
        })
        .await;

        let finals = sink
            .calls_to(fake::CALLING_POINTS_FULL)
            .iter()
            .filter(|call| call.query.contains("last_chunk=true"))
            .count();
        (result, finals)
    }

    /// **The regression.** A final chunk whose delete timed out
    /// (`SinkError::Timeout`; the retired HTTP sink's client-side timeout
    /// too) is not retried in-cycle: exactly one final chunk is sent.
    #[tokio::test]
    async fn a_final_chunk_that_times_out_is_not_retried_within_the_cycle() {
        let (result, finals) = publish_against(Fail::Timeout).await;

        let err = result.expect_err("the timed-out final chunk must fail the publish");
        assert!(
            err.downcast_ref::<DeferToNextCycle>().is_some(),
            "expected DeferToNextCycle, got {err:?}"
        );
        assert_eq!(finals, 1, "no in-cycle retry after a final-chunk timeout");
    }

    /// `Busy` (another final chunk of the product is still deleting) is not
    /// retried in-cycle either.
    #[tokio::test]
    async fn a_final_chunk_refused_as_busy_is_not_retried_within_the_cycle() {
        {
            let status = "busy";
            let (result, finals) = publish_against(Fail::Busy).await;
            let err = result.expect_err("a refused final chunk must fail the publish");
            assert!(
                err.downcast_ref::<DeferToNextCycle>().is_some(),
                "{status}: expected DeferToNextCycle, got {err:?}"
            );
            assert_eq!(finals, 1, "{status}: no in-cycle retry");
        }
    }

    /// Unchanged: any other final-chunk failure (here a transient one, as
    /// during a Postgres restart) is still retried in-cycle.
    #[tokio::test]
    async fn other_final_chunk_failures_are_still_retried_within_the_cycle() {
        let (result, finals) = publish_against(Fail::Transient).await;
        let err = result.expect_err("a persistently failing final chunk fails the publish");
        assert!(err.downcast_ref::<DeferToNextCycle>().is_none());
        assert_eq!(finals, ATTEMPTS as usize);
    }
}

/// Coverage for finding #4 (Medium): `publish_cif_derived_products` computed
/// "today" in UTC while its `schedule-ingest` sibling has always used
/// London-local time for the equivalent decision, so during the 00:00-01:00
/// BST window the two containers disagreed about which rail day a delivery
/// belonged to and published data landed under the wrong date.
#[cfg(test)]
mod london_local_date_tests {
    use super::*;

    #[test]
    fn a_summer_instant_just_after_london_midnight_is_already_the_next_london_date() {
        // 23:30 UTC on 1 July is 00:30 BST on 2 July -- the exact hour the bug
        // lived in. UTC says the 1st; London (and `schedule-ingest`) say the
        // 2nd, and the 2nd is the rail day the data belongs to.
        let instant: chrono::DateTime<chrono::Utc> = "2026-07-01T23:30:00Z".parse().unwrap();
        assert_eq!(
            london_local_date_at(instant),
            chrono::NaiveDate::from_ymd_opt(2026, 7, 2).unwrap()
        );
        assert_ne!(
            london_local_date_at(instant),
            instant.date_naive(),
            "this is the hour the old UTC computation got wrong; if these are equal the fixture \
             no longer exercises the bug"
        );
    }

    #[test]
    fn a_winter_instant_matches_utc_because_london_is_utc_then() {
        let instant: chrono::DateTime<chrono::Utc> = "2026-01-01T23:30:00Z".parse().unwrap();
        assert_eq!(
            london_local_date_at(instant),
            chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
        );
        assert_eq!(london_local_date_at(instant), instant.date_naive());
    }

    #[test]
    fn a_summer_instant_in_the_middle_of_the_day_is_unaffected() {
        let instant: chrono::DateTime<chrono::Utc> = "2026-07-01T12:00:00Z".parse().unwrap();
        assert_eq!(
            london_local_date_at(instant),
            chrono::NaiveDate::from_ymd_opt(2026, 7, 1).unwrap()
        );
    }
}

#[cfg(test)]
mod schedule_index_from_file_tests {
    use super::*;

    const BS_C00573_PERMANENT: &str =
        "BSNC005732605172612060000001 PXX1S003101121194800 DMU    125      S A T        P";
    const BX_SR: &str = "BX         SRYSR408800";
    const LO_EUSTON: &str = "LOEUSTON  0822 08227  C      TB";
    const LI_CARLILE: &str = "LICARLILE 1202 1213      120212131        T";
    const LT_EUSTON: &str = "LTEUSTON  0804 08079     TF";
    const TI_LINE: &str = "TIEUSTON 00598400EUSTON                    98400   EUS EUSTON";

    /// The streamed-from-disk index must be the same index the old
    /// read-whole-text-then-`from_text` path built: CRLF terminators, a
    /// missing final newline and unrelated record types (`TI`) interleaved
    /// all included.
    #[test]
    fn streaming_from_a_file_matches_from_text() {
        let lines = [
            TI_LINE,
            BS_C00573_PERMANENT,
            BX_SR,
            LO_EUSTON,
            LI_CARLILE,
            LT_EUSTON,
        ];
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), lines.join("\r\n")).unwrap();

        let (streamed, associations) = build_schedule_index_from_file(file.path()).unwrap();
        assert!(associations.is_empty());
        let from_text = schedule_query::ScheduleIndex::from_text(&lines.join("\n"));

        let date = chrono::NaiveDate::from_ymd_opt(2026, 5, 17).unwrap();
        let resolved = streamed.schedule_for_uid("C00573", date.into());
        assert!(resolved.is_some());
        assert_eq!(resolved, from_text.schedule_for_uid("C00573", date.into()));
        let streamed_resolved = resolved.unwrap();
        assert_eq!(streamed_resolved.calling_points.len(), 3);
        assert_eq!(streamed_resolved.operator_atoc.as_deref(), Some("SR"));
        assert_eq!(
            schedule_calling_points_full_rows(&streamed, date),
            schedule_calling_points_full_rows(&from_text, date)
        );
    }

    #[test]
    fn a_missing_file_is_an_error_not_an_empty_index() {
        assert!(build_schedule_index_from_file(std::path::Path::new("/nonexistent/mca")).is_err());
    }
}

/// The `db` sink against a real database (ingest architecture plan 2a.2):
/// the publish protocol through [`DbSink`], and a small CIF day through
/// each sink giving identical tables. DB-gated (`--ignored`), and run as
/// the `distant_signal_schedule_reference` role in CI's per-service step,
/// so they need only that role's grants.
///
/// The day is today's (the publish window is computed from the clock), and
/// four of the products replace their whole table, so every table touched
/// is snapshotted first and restored afterwards (`TableSnapshot`): the
/// tests leave a database with real data as they found it.
#[cfg(test)]
mod db_sink_tests {
    use super::poll_once_retry_tests::write_fixture_delivery;
    use super::poll_once_tests::test_config;
    use super::sink::fake::{Call, FakePublishSink};
    use super::*;

    const DELIVERY: &str = "20260101T000000Z";
    const LINE_ID: &str = "zz-p2a-sink-parity";
    /// `ds_store::schedule`'s advisory lock key for a
    /// `schedule_calling_points_full` final chunk.
    const CALLING_POINTS_FULL_LOCK_KEY: i64 = 0x7363_7070_7562_666e;

    async fn pool() -> sqlx::PgPool {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        sqlx::PgPool::connect(&url).await.expect("connect")
    }

    /// A table and the rows of it these tests may change.
    struct Scope {
        table: &'static str,
        filter: String,
    }

    /// Every table a publish of today's window writes, narrowed to what it
    /// can touch (the marker table is checked separately: the role may not
    /// delete from it).
    fn scopes() -> Vec<Scope> {
        let today = london_local_date_now();
        let window = format!(
            "service_date BETWEEN '{}' AND '{}'",
            today - chrono::Duration::days(1),
            today + chrono::Duration::days(config::DEFAULT_FORWARD_PUBLISH_DAYS + 1)
        );
        let whole = |table| Scope {
            table,
            filter: "TRUE".to_string(),
        };
        let dated = |table| Scope {
            table,
            filter: window.clone(),
        };
        let line = |table| Scope {
            table,
            filter: format!("line_id = '{LINE_ID}'"),
        };
        vec![
            whole("stanox_crs"),
            whole("tiploc_crs"),
            whole("tiploc_locations"),
            whole("fixed_links"),
            dated("schedule_network_departures"),
            dated("schedule_destination_departures"),
            dated("schedule_calling_points_full"),
            dated("schedule_services"),
            line("schedule_line_population"),
            line("line_train_summaries"),
        ]
    }

    /// The scoped rows of every table, as `jsonb`, to put back later.
    struct TableSnapshot(Vec<(Scope, serde_json::Value)>);

    impl TableSnapshot {
        async fn take(pool: &sqlx::PgPool) -> Self {
            let mut tables = Vec::new();
            for scope in scopes() {
                let rows: serde_json::Value = sqlx::query_scalar(&format!(
                    "SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM {} t WHERE {}",
                    scope.table, scope.filter
                ))
                .fetch_one(pool)
                .await
                .expect("snapshot");
                tables.push((scope, rows));
            }
            Self(tables)
        }

        /// Puts every scoped row back exactly as it was.
        async fn restore(&self, pool: &sqlx::PgPool) {
            let mut tx = pool.begin().await.unwrap();
            for (scope, rows) in &self.0 {
                sqlx::query(&format!(
                    "DELETE FROM {} WHERE {}",
                    scope.table, scope.filter
                ))
                .execute(&mut *tx)
                .await
                .expect("clear");
                sqlx::query(&format!(
                    "INSERT INTO {0} SELECT * FROM jsonb_populate_recordset(NULL::{0}, $1)",
                    scope.table
                ))
                .bind(rows)
                .execute(&mut *tx)
                .await
                .expect("restore");
            }
            tx.commit().await.unwrap();
        }

        /// The scoped rows without the columns that differ between two
        /// identical publishes (`updated_at`, and `fixed_links.id`), each
        /// table's rows sorted.
        async fn comparable(pool: &sqlx::PgPool) -> Vec<(&'static str, Vec<String>)> {
            let snapshot = Self::take(pool).await;
            snapshot
                .0
                .into_iter()
                .map(|(scope, rows)| {
                    let mut rows: Vec<String> = rows
                        .as_array()
                        .expect("an array")
                        .iter()
                        .map(|row| {
                            let mut row = row.clone();
                            let object = row.as_object_mut().expect("a row");
                            object.remove("updated_at");
                            if scope.table == "fixed_links" {
                                object.remove("id");
                            }
                            row.to_string()
                        })
                        .collect();
                    rows.sort_unstable();
                    (scope.table, rows)
                })
                .collect()
        }
    }

    /// The fixture delivery plus an ALF file, and a config whose one line
    /// calls at Euston, so every product (fixed links and a line population
    /// with its train summaries included) is published.
    fn delivery_and_config(root: &std::path::Path) -> Config {
        write_fixture_delivery(root, DELIVERY);
        std::fs::write(
            root.join(DELIVERY).join("RJTTF942ALF.txt"),
            "M=WALK,O=EUS,D=WAT,T=25,S=0001,E=2359,P=4,R=0000001\n",
        )
        .unwrap();
        let mut config = test_config();
        config.storage_dir = root.to_path_buf();
        config.lines = common::config::LineCatalogue(vec![common::LineDefinition {
            id: LINE_ID.to_string(),
            name: LINE_ID.to_string(),
            mode: "rail".to_string(),
            category: "national-rail".to_string(),
            operators: vec![],
            stations: vec![common::Station {
                crs: "EUS".to_string(),
                tiploc: None,
                role: "major".to_string(),
                segment: None,
            }],
            sample_stations: vec![],
            match_keywords: vec![],
            excluded_keywords: vec![],
            severity_overrides: std::collections::HashMap::new(),
            destination_crs_filter: vec![],
            headcode_prefixes: vec![],
            full_coverage_enabled: false,
            pass_through: Vec::new(),
            crs_aliases: std::collections::BTreeMap::new(),
            trunk_for: Vec::new(),
            opens: None,
        }]);
        config
    }

    /// What the api's retired `/private` routes did with each write, in
    /// order, through the same `ds_store` calls (`crates/api/src/routes/ingest.rs`
    /// before release B): the old HTTP path, end to end, minus axum and the
    /// wire. `calls` come from a [`FakePublishSink`] run of the same cycle.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per route, mirroring the api's handlers"
    )]
    async fn replay_like_the_api(
        pool: &sqlx::PgPool,
        lines: &[common::LineDefinition],
        calls: Vec<Call>,
    ) {
        use ds_store::schedule as store;
        for call in calls {
            if call.endpoint == sink::fake::LAST_PUBLISH {
                continue;
            }
            let query: std::collections::HashMap<&str, &str> = call
                .query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .collect();
            let param = |name: &str| query.get(name).copied();
            let body = &serde_json::to_vec(&call.body).unwrap();
            match call.endpoint {
                "stanox-crs" => {
                    let records: Vec<common::StanoxCrsRecord> =
                        serde_json::from_slice(body).unwrap();
                    ds_store::reference::upsert_stanox_crs(pool, &records)
                        .await
                        .unwrap();
                    let keep: Vec<String> = records.iter().map(|r| r.stanox.clone()).collect();
                    ds_store::reference::prune_stanox_crs_not_in(pool, &keep)
                        .await
                        .unwrap();
                }
                "tiploc-crs" => {
                    let records: Vec<common::TiplocCrsRecord> =
                        serde_json::from_slice(body).unwrap();
                    ds_store::reference::upsert_tiploc_crs(pool, &records)
                        .await
                        .unwrap();
                    let keep: Vec<String> = records.iter().map(|r| r.tiploc.clone()).collect();
                    ds_store::reference::prune_tiploc_crs_not_in(pool, &keep)
                        .await
                        .unwrap();
                }
                "tiploc-locations" => {
                    let records: Vec<common::TiplocLocationRecord> =
                        serde_json::from_slice(body).unwrap();
                    ds_store::reference::replace_tiploc_locations(pool, &records)
                        .await
                        .unwrap();
                }
                "fixed-links" => {
                    let records: Vec<common::FixedLinkRecord> =
                        serde_json::from_slice(body).unwrap();
                    ds_store::reference::upsert_fixed_links(pool, &records)
                        .await
                        .unwrap();
                }
                "schedule-line-population" => {
                    #[derive(serde::Deserialize)]
                    struct Body {
                        line_id: String,
                        service_date: chrono::NaiveDate,
                        population: Box<serde_json::value::RawValue>,
                    }
                    let body: Body = serde_json::from_slice(body).unwrap();
                    let line = lines.iter().find(|l| l.id == body.line_id);
                    store::summaries::upsert_population_with_summaries(
                        pool,
                        line,
                        &body.line_id,
                        body.service_date,
                        body.population.into(),
                    )
                    .await
                    .unwrap();
                }
                "schedule-network-departures" => {
                    let rows: Vec<store::ScheduleNetworkDeparturesRow> =
                        serde_json::from_slice(body).unwrap();
                    store::upsert_schedule_network_departures(pool, &rows)
                        .await
                        .unwrap();
                }
                path @ ("schedule-destination-departures" | "schedule-calling-points-full") => {
                    let last_chunk = param("last_chunk") == Some("true");
                    let total_rows = param("total_rows").map(|n| n.parse().unwrap());
                    let part = store::SchedulePublishPart::new(
                        param("publish_id"),
                        param("first_chunk") != Some("false"),
                        last_chunk,
                        total_rows,
                    )
                    .unwrap();
                    let destination = path.ends_with("destination-departures");
                    let rows: Vec<serde_json::Value> = serde_json::from_slice(body).unwrap();
                    if rows.is_empty() {
                        let date = store::SchedulePublishPart::empty_publish_date(
                            last_chunk,
                            total_rows,
                            param("service_date").map(|d| d.parse().unwrap()),
                        )
                        .unwrap();
                        if destination {
                            store::finish_schedule_destination_departures_publish_without_rows(
                                pool, part, date,
                            )
                            .await
                            .unwrap();
                        } else {
                            store::finish_schedule_calling_points_full_publish_without_rows(
                                pool, part, date,
                            )
                            .await
                            .unwrap();
                        }
                    } else if destination {
                        let rows: Vec<store::ScheduleDestinationDeparturesRow> =
                            serde_json::from_slice(body).unwrap();
                        store::upsert_schedule_destination_departures_publish_part(
                            pool, &rows, part,
                        )
                        .await
                        .unwrap();
                    } else {
                        let rows: Vec<store::ScheduleCallingPointsFullRow> =
                            serde_json::from_slice(body).unwrap();
                        store::upsert_schedule_calling_points_full_publish_part(pool, &rows, part)
                            .await
                            .unwrap();
                    }
                }
                "schedule-services" => {
                    let rows: Vec<store::services::ScheduleServiceRow> =
                        serde_json::from_slice(body).unwrap();
                    let date = param("service_date").unwrap().parse().unwrap();
                    store::services::replace_for_date(pool, date, &rows)
                        .await
                        .unwrap();
                }
                "schedule-reference-publishes" => {
                    let delivery = call.body["delivery"].as_str().unwrap();
                    store::insert_schedule_reference_publish(pool, delivery)
                        .await
                        .unwrap();
                }
                other => panic!("unexpected request to {other}"),
            }
        }
    }

    /// The best-effort marker cleanup: the role may not delete from the
    /// marker table (spec §6.4: SI), so this only succeeds as a broader
    /// role.
    async fn forget_marker(pool: &sqlx::PgPool) {
        let _ = sqlx::query("DELETE FROM schedule_reference_publishes WHERE delivery = $1")
            .bind(DELIVERY)
            .execute(pool)
            .await;
    }

    /// **Plan 2a.2's parity test.** One small CIF day -- both crosswalks,
    /// `tiploc_locations`, fixed links, a line population with its train
    /// summaries, network departures, and the window's dates of destination
    /// departures, full calling points and service modes -- published
    /// through `DbSink`, and again through a recording sink with each write
    /// applied as the retired api routes applied it: the tables must come
    /// out identical.
    /// Also: the `db` sink writes the completion marker and the seed reads
    /// it back.
    #[tokio::test]
    #[ignore = "requires a live database; run with DATABASE_URL set and --ignored"]
    async fn a_small_cif_day_through_each_sink_gives_identical_tables() {
        // The fixture's only departure is at 08:22, and network departures
        // leave out what has already left: pin the clock before it, so the
        // parity check compares a non-empty table at any time of day.
        let _clock = test_clock::pin_london_today_at(
            chrono::NaiveTime::from_hms_opt(6, 0, 0).expect("a valid time"),
        );
        let pool = pool().await;
        let original = TableSnapshot::take(&pool).await;
        let root = tempfile::tempdir().unwrap();
        let config = delivery_and_config(root.path());

        // Through the db sink.
        let db = DbSink::new(pool.clone(), &config.lines);
        let mut state = PublishState::default();
        poll_once(&db, &config, &mut state).await.unwrap();
        assert_eq!(state.last_processed_delivery.as_deref(), Some(DELIVERY));
        assert!(state.partial.is_none(), "every product published");
        assert_eq!(
            seed_last_processed_delivery(&db, &config).await.as_deref(),
            Some(DELIVERY),
            "the db sink wrote the marker the seed reads"
        );
        let through_db = TableSnapshot::comparable(&pool).await;
        original.restore(&pool).await;

        // Through the recording sink, applied as the api's routes applied it.
        let recorded = FakePublishSink::new();
        let mut state = PublishState::default();
        poll_once(&recorded, &config, &mut state).await.unwrap();
        assert!(state.partial.is_none(), "every product published");
        replay_like_the_api(&pool, &config.lines, recorded.calls()).await;
        let through_routes = TableSnapshot::comparable(&pool).await;
        original.restore(&pool).await;
        forget_marker(&pool).await;

        for (table, rows) in &through_db {
            assert!(!rows.is_empty(), "the fixture day publishes {table}");
        }
        assert_eq!(through_db, through_routes);
    }

    fn calling_point_rows(date: chrono::NaiveDate, uid: &str) -> Vec<serde_json::Value> {
        ["origin", "terminate"]
            .iter()
            .enumerate()
            .map(|(seq, kind)| {
                serde_json::json!({
                    "service_date": date,
                    "uid": uid,
                    "seq": seq,
                    "tiploc": if seq == 0 { "ZZP2AA" } else { "ZZP2AB" },
                    "kind": kind,
                    "booked_departure": if seq == 0 { Some("08:00:00") } else { None },
                    "booked_arrival": if seq == 0 { None } else { Some("09:00:00") },
                    "day_offset": 0,
                })
            })
            .collect()
    }

    async fn calling_point_uids(pool: &sqlx::PgPool, date: chrono::NaiveDate) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT DISTINCT uid FROM schedule_calling_points_full WHERE service_date = $1 \
             ORDER BY uid",
        )
        .bind(date)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    fn retry() -> config::PublishRetry {
        config::PublishRetry {
            attempts: 3,
            backoff: ds_runtime::backoff::Backoff::new(
                Duration::from_millis(1),
                Duration::from_millis(1),
            ),
        }
    }

    async fn clear_calling_points(pool: &sqlx::PgPool, date: chrono::NaiveDate) {
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE service_date = $1")
            .bind(date)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn publish_calling_points(
        db: &DbSink<'_>,
        date: chrono::NaiveDate,
        uid: &str,
    ) -> anyhow::Result<()> {
        post_date_scoped_row_stream(
            db,
            DatedProduct::CallingPointsFull,
            calling_point_rows(date, uid).into_iter(),
            EmptyPublish::Clear(date),
        )
        .await
    }

    /// The chunk protocol's outcomes through the db sink, as the fake-sink
    /// tests pin them: a publish replaces the date, an
    /// empty publish clears it (PL-14), and a final chunk refused because
    /// another is still deleting (the api's 409) is `DeferToNextCycle` after
    /// exactly one attempt, leaving the date as it was.
    #[tokio::test]
    #[ignore = "requires a live database; run with DATABASE_URL set and --ignored"]
    async fn the_chunk_protocol_through_the_db_sink() {
        let pool = pool().await;
        let date = chrono::NaiveDate::from_ymd_opt(2031, 7, 7).unwrap();
        let db = DbSink::new(pool.clone(), &[]);
        clear_calling_points(&pool, date).await;

        publish_calling_points(&db, date, "ZP2A001").await.unwrap();
        publish_calling_points(&db, date, "ZP2A002").await.unwrap();
        assert_eq!(calling_point_uids(&pool, date).await, ["ZP2A002"]);

        // Busy: hold the product's final-chunk lock from another session.
        let mut holder = pool.acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(CALLING_POINTS_FULL_LOCK_KEY)
            .execute(&mut *holder)
            .await
            .unwrap();
        let mut attempts = 0;
        let result = publish_with_retry(&db, &retry(), "test", async || {
            attempts += 1;
            publish_calling_points(&db, date, "ZP2A003").await
        })
        .await;
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(CALLING_POINTS_FULL_LOCK_KEY)
            .execute(&mut *holder)
            .await
            .unwrap();
        drop(holder);
        let err = result.expect_err("refused while another final chunk deletes");
        assert!(
            err.downcast_ref::<DeferToNextCycle>().is_some(),
            "expected DeferToNextCycle, got {err:?}"
        );
        assert_eq!(attempts, 1, "no in-cycle retry");
        assert_eq!(
            calling_point_uids(&pool, date).await,
            ["ZP2A002"],
            "the refused chunk rolled back"
        );

        // PL-14: an empty date clears it.
        post_date_scoped_row_stream(
            &db,
            DatedProduct::CallingPointsFull,
            std::iter::empty(),
            EmptyPublish::Clear(date),
        )
        .await
        .unwrap();
        assert_eq!(calling_point_uids(&pool, date).await, [] as [String; 0]);
        clear_calling_points(&pool, date).await;
    }

    /// What the api answers 400/422 to is `Rejected` through the db sink
    /// too, before anything is written: permanent for the delivery.
    #[tokio::test]
    #[ignore = "requires a live database; run with DATABASE_URL set and --ignored"]
    async fn refused_publishes_are_rejected_through_the_db_sink() {
        let pool = pool().await;
        let db = DbSink::new(pool, &[]);
        let date = chrono::NaiveDate::from_ymd_opt(2031, 7, 8).unwrap();
        let services_row = serde_json::json!({
            "service_date": date + chrono::Duration::days(1),
            "uid": "ZP2A001",
            "mode": "bus",
            "stp": "P",
        });
        let part = ChunkPart {
            publish_id: "",
            first_chunk: true,
            final_total_rows: Some(2),
            empty_service_date: None,
            digest: None,
        };
        let refused = [
            db.tiploc_locations(&[]).await.unwrap_err(),
            db.services(date, &[services_row]).await.unwrap_err(),
            db.network_departures(&[serde_json::json!({ "crs": "EUS" })])
                .await
                .unwrap_err(),
            db.publish_part(
                DatedProduct::CallingPointsFull,
                &calling_point_rows(date, "ZP2A001"),
                part,
            )
            .await
            .unwrap_err(),
        ];
        for err in refused {
            assert!(matches!(err, SinkError::Rejected(_)), "{err:?}");
            let mut outcome = CycleOutcome::default();
            outcome.failed("test", &anyhow::Error::new(err));
            assert!(outcome.may_advance_marker() && !outcome.fully_published());
        }
    }

    /// `CronJob` phase 4: one run at a time. While a run holds the run lock a
    /// second sink can't take it, and a once-mode run started then exits 0
    /// without reading anything; once it is released the next run takes it.
    #[tokio::test]
    #[ignore = "requires a live database; run with DATABASE_URL set and --ignored"]
    async fn the_run_lock_admits_one_run_at_a_time() {
        let pool = pool().await;
        let root = tempfile::tempdir().unwrap();
        let config = delivery_and_config(root.path());
        let first = DbSink::new(pool.clone(), &config.lines);
        let second = DbSink::new(pool.clone(), &config.lines);
        assert!(first.try_lock_run().await.unwrap());
        assert!(
            first.try_lock_run().await.unwrap(),
            "the holder asking again still holds it"
        );
        assert!(!second.try_lock_run().await.unwrap(), "held by the first");
        let before = TableSnapshot::comparable(&pool).await;
        run_once(&second, &config)
            .await
            .expect("a run that finds the lock held exits 0");
        assert_eq!(
            TableSnapshot::comparable(&pool).await,
            before,
            "and publishes nothing"
        );
        first.unlock_run().await;
        assert!(second.try_lock_run().await.unwrap(), "free once released");
        second
            .ensure_run_lock_held()
            .await
            .expect("the holder still holds it");

        // Its connection goes (a database restart, a network drop): the run
        // is told, and stays told.
        sqlx::query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE application_name = $1 AND pid <> pg_backend_pid()",
        )
        .bind("distant-signal-schedule-reference-lock")
        .execute(&pool)
        .await
        .unwrap();
        let mut lost = false;
        for _ in 0..50 {
            if second.ensure_run_lock_held().await.is_err() {
                lost = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(lost, "the check noticed the lock's connection went");
        assert!(
            second.ensure_run_lock_held().await.is_err(),
            "and a lost lock stays lost"
        );
        second.unlock_run().await;
    }

    /// Decision 3 of `CronJob` phase 4: a run that fails mid-publish leaves no
    /// resume state, and the next run republishes the whole delivery. That
    /// is only safe if every product's publish is idempotent: publishing the
    /// same delivery twice in full leaves exactly the tables one publish
    /// leaves.
    #[tokio::test]
    #[ignore = "requires a live database; run with DATABASE_URL set and --ignored"]
    async fn a_full_republish_leaves_the_tables_as_one_publish_does() {
        let _clock = test_clock::pin_london_today_at(
            chrono::NaiveTime::from_hms_opt(6, 0, 0).expect("a valid time"),
        );
        let pool = pool().await;
        let original = TableSnapshot::take(&pool).await;
        let root = tempfile::tempdir().unwrap();
        let config = delivery_and_config(root.path());
        let db = DbSink::new(pool.clone(), &config.lines);

        let mut state = PublishState::default();
        let first = poll_once(&db, &config, &mut state).await.unwrap();
        assert!(matches!(first, CycleReport::Published { .. }), "{first:?}");
        let once = TableSnapshot::comparable(&pool).await;

        // A fresh run: nothing carried over, so every product goes again.
        let mut state = PublishState::default();
        let again = poll_once(&db, &config, &mut state).await.unwrap();
        assert!(matches!(again, CycleReport::Published { .. }), "{again:?}");
        let twice = TableSnapshot::comparable(&pool).await;
        original.restore(&pool).await;
        forget_marker(&pool).await;

        for (table, rows) in &once {
            assert!(!rows.is_empty(), "the fixture day publishes {table}");
        }
        assert_eq!(once, twice);
    }
}

/// **Manual memory harness, not a regular test.** Runs one whole publish
/// cycle over a delivery on disk and prints this process's resident memory
/// before, at the peak of, and after it -- the number the operator sees as
/// the `reference` container's RSS between nightly publishes.
///
/// Build a production-shaped synthetic delivery (no production data) with
/// `schedule-query`'s `index_memory` example (`gen`, ~700MB, 427k schedules,
/// ~7.9M calling points) plus `TI`/`A` records for its TIPLOC pool, put it
/// in `<storage>/<timestamp>/` with a `.delivery-complete` marker, then:
///
/// ```text
/// SCHEDULE_REFERENCE_MEMORY_STORAGE=<storage> cargo test --release \
///   -p schedule-reference publish_memory_harness -- --ignored --nocapture --test-threads=1
/// ```
///
/// The sink serialises every body as the db sink's encode would and drops
/// it, so the publish's transient allocations are real; nothing is
/// written. The cycle runs under a multi-thread runtime's `block_on`, as
/// `main` runs it.
#[cfg(test)]
mod publish_memory_harness {
    use std::future::{Future, ready};

    use super::poll_once_tests::test_config;
    use super::sink::{ChunkPart, DatedProduct, LinePopulation, PublishSink, SinkError};
    use super::*;

    /// Serialises and drops every body.
    struct EncodingSink;

    fn encode<T: serde::Serialize + ?Sized>(body: &T) -> Result<(), SinkError> {
        let bytes = serde_json::to_vec(body).map_err(|err| SinkError::Rejected(err.into()))?;
        std::hint::black_box(bytes);
        Ok(())
    }

    impl PublishSink for EncodingSink {
        fn stanox_crs(
            &self,
            records: &[common::StanoxCrsRecord],
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(encode(records))
        }

        fn tiploc_crs(
            &self,
            records: &[common::TiplocCrsRecord],
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(encode(records))
        }

        fn tiploc_locations(
            &self,
            records: &[common::TiplocLocationRecord],
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(encode(records))
        }

        fn fixed_links(
            &self,
            records: &[common::FixedLinkRecord],
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(encode(records))
        }

        fn line_population(
            &self,
            body: &LinePopulation,
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(encode(body))
        }

        fn network_departures(
            &self,
            rows: &[serde_json::Value],
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(encode(rows))
        }

        fn publish_part(
            &self,
            _product: DatedProduct,
            rows: &[serde_json::Value],
            _part: ChunkPart<'_>,
        ) -> impl Future<Output = Result<u64, SinkError>> {
            ready(encode(rows).map(|()| 0))
        }

        fn stored_digests(
            &self,
            _product: DatedProduct,
        ) -> impl Future<Output = Result<sink::StoredDigests, SinkError>> {
            ready(Ok(sink::StoredDigests::new()))
        }

        fn table_content(
            &self,
            _product: DatedProduct,
            _service_date: chrono::NaiveDate,
        ) -> impl Future<Output = Result<unchanged::TableContent, SinkError>> {
            ready(Ok(unchanged::TableContent::default()))
        }

        fn prune_digests(
            &self,
            _product: DatedProduct,
            _before: chrono::NaiveDate,
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(Ok(()))
        }

        fn services(
            &self,
            _service_date: chrono::NaiveDate,
            rows: &[serde_json::Value],
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(encode(rows))
        }

        fn associations(
            &self,
            _service_date: chrono::NaiveDate,
            rows: &[serde_json::Value],
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(encode(rows))
        }

        fn record_completed_publish(
            &self,
            _delivery: &str,
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(Ok(()))
        }

        fn last_completed_publish(
            &self,
        ) -> impl Future<Output = Result<Option<String>, SinkError>> {
            ready(Ok(None))
        }

        fn try_lock_run(&self) -> impl Future<Output = Result<bool, SinkError>> {
            ready(Ok(true))
        }

        fn unlock_run(&self) -> impl Future<Output = ()> {
            ready(())
        }

        fn ensure_run_lock_held(&self) -> impl Future<Output = Result<(), RunLockLost>> {
            ready(Ok(()))
        }

        fn record_signal(
            &self,
            _signal: sink::Signal,
            _product: &str,
            _delivery: Option<&str>,
        ) -> impl Future<Output = Result<(), SinkError>> {
            ready(Ok(()))
        }

        fn settled_delivery(&self) -> impl Future<Output = Result<Option<String>, SinkError>> {
            ready(Ok(None))
        }
    }

    fn mib(bytes: Option<u64>) -> u64 {
        bytes.unwrap_or(0) / (1024 * 1024)
    }

    /// `RssAnon`/`RssFile` from `/proc/self/status`: the heap, against the
    /// binary's own pages that the cycle faulted in.
    fn rss_split() -> String {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        status
            .lines()
            .filter(|line| line.starts_with("RssAnon:") || line.starts_with("RssFile:"))
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join(", ")
    }

    #[test]
    #[ignore = "manual memory harness: needs SCHEDULE_REFERENCE_MEMORY_STORAGE, see the module doc"]
    fn publish_memory_harness() {
        // CI runs every `--ignored` test; without a delivery to measure
        // this harness has nothing to do, so it passes as a no-op.
        let Ok(storage) = std::env::var("SCHEDULE_REFERENCE_MEMORY_STORAGE") else {
            eprintln!("SCHEDULE_REFERENCE_MEMORY_STORAGE is not set; skipping the memory harness");
            return;
        };
        let mut config = test_config();
        config.storage_dir = storage.into();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        eprintln!(
            "thread {:?}; before: rss {} MiB ({})",
            std::thread::current().name(),
            mib(ds_runtime::heap::resident_set_bytes()),
            rss_split()
        );
        let started = std::time::Instant::now();
        let mut state = PublishState::default();
        runtime
            .block_on(poll_once(&EncodingSink, &config, &mut state))
            .expect("the cycle runs");
        assert!(
            state.last_processed_delivery.is_some() && state.partial.is_none(),
            "every product published"
        );
        eprintln!(
            "after {:?}: peak {} MiB, rss {} MiB ({})",
            started.elapsed(),
            mib(ds_runtime::heap::peak_resident_set_bytes()),
            mib(ds_runtime::heap::resident_set_bytes()),
            rss_split()
        );
    }
}

/// DS-152: the CIF associations publish, against the recording sink.
#[cfg(test)]
mod schedule_associations_tests {
    use super::*;
    use crate::sink::fake::{ASSOCIATIONS, Fail, FakePublishSink};

    /// A synthetic `AA` line (join at `YORK`, every day of 2026-07).
    fn aa_line(main: &str, assoc: &str, stp: char) -> String {
        let mut line = format!("AAN{main}{assoc}2607012607311111111JJSYORK     TP");
        while line.len() < 79 {
            line.push(' ');
        }
        line.push(stp);
        line
    }

    fn index(lines: &[String]) -> schedule_query::AssociationIndex {
        let mut builder = schedule_query::AssociationIndexBuilder::default();
        for line in lines {
            builder.push_line(line);
        }
        builder.finish()
    }

    fn day() -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(2026, 7, 10).expect("date")
    }

    #[tokio::test]
    async fn a_dates_associations_are_published_as_rows() {
        let sink = FakePublishSink::new();
        publish_schedule_associations(&sink, &index(&[aa_line("M00001", "A00001", 'P')]), day())
            .await;
        let calls = sink.calls_to(ASSOCIATIONS);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].query, "service_date=2026-07-10");
        assert_eq!(
            calls[0].body,
            serde_json::json!([{
                "service_date": "2026-07-10",
                "main_uid": "M00001",
                "assoc_uid": "A00001",
                "assoc_service_date": "2026-07-10",
                "category": "JJ",
                "tiploc": "YORK",
            }])
        );
    }

    #[tokio::test]
    async fn a_delivery_without_associations_publishes_nothing() {
        let sink = FakePublishSink::new();
        publish_schedule_associations(&sink, &index(&[]), day()).await;
        assert_eq!(sink.count(ASSOCIATIONS), 0);
    }

    #[tokio::test]
    async fn a_failed_publish_is_only_logged() {
        let sink = FakePublishSink::new();
        sink.fail(ASSOCIATIONS, 1, Fail::Transient);
        publish_schedule_associations(&sink, &index(&[aa_line("M00001", "A00001", 'P')]), day())
            .await;
        assert_eq!(sink.count(ASSOCIATIONS), 1);
    }

    #[test]
    fn the_streaming_read_collects_association_lines() {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        std::fs::write(file.path(), aa_line("M00001", "A00001", 'P')).expect("write");
        let (_, associations) = build_schedule_index_from_file(file.path()).expect("read");
        assert_eq!(associations.on_date(day().into()).len(), 1);
    }
}

/// `CronJob` phase 4: one `RUN_ONCE` run and its exit status
/// (docs/scheduled-jobs.md, "schedule-reference").
#[cfg(test)]
mod once_mode_tests {
    use super::poll_once_retry_tests::write_fixture_delivery;
    use super::sink::fake::{self, Fail, FakePublishSink};
    use super::*;

    const DELIVERY: &str = "20261031T210342Z";

    fn config(root: &std::path::Path) -> Config {
        let mut config = poll_once_tests::test_config();
        config.storage_dir = root.to_path_buf();
        config
    }

    /// Every product a full publish of the fixture writes.
    const PRODUCTS: [&str; 7] = [
        fake::STANOX_CRS,
        fake::TIPLOC_CRS,
        fake::TIPLOC_LOCATIONS,
        fake::NETWORK_DEPARTURES,
        fake::DESTINATION_DEPARTURES,
        fake::CALLING_POINTS_FULL,
        fake::SERVICES,
    ];

    fn status(result: &anyhow::Result<()>) -> u8 {
        result
            .as_ref()
            .map_or_else(ds_runtime::logging::exit_status_of, |()| 0)
    }

    #[tokio::test]
    async fn no_delivery_exits_0_having_read_only_its_marker() {
        let sink = FakePublishSink::new();
        let storage = tempfile::tempdir().unwrap();
        let result = run_once(&sink, &config(storage.path())).await;
        assert_eq!(status(&result), 0, "{result:?}");
        for product in PRODUCTS {
            assert_eq!(sink.count(product), 0, "{product}");
        }
        assert_eq!(
            sink.signals(),
            [("seeded".to_owned(), String::new())],
            "the run recorded that it read its marker"
        );
        assert!(!sink.holds_run_lock(), "released on the way out");
    }

    #[tokio::test]
    async fn a_held_run_lock_exits_0_without_reading_anything() {
        let sink = FakePublishSink::new();
        sink.hold_run_lock_elsewhere(true);
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let result = run_once(&sink, &config(storage.path())).await;
        assert_eq!(status(&result), 0, "{result:?}");
        let endpoints: Vec<&str> = sink.calls().iter().map(|call| call.endpoint).collect();
        assert_eq!(endpoints, [fake::RUN_LOCK], "only the lock attempt");
    }

    /// A new delivery is published and its marker written (exit 0); the
    /// next run finds it published and does nothing (exit 0).
    #[tokio::test]
    async fn a_publish_exits_0_and_the_next_run_is_a_no_op() {
        let sink = FakePublishSink::new();
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let config = config(storage.path());

        let result = run_once(&sink, &config).await;
        assert_eq!(status(&result), 0, "{result:?}");
        for product in PRODUCTS {
            assert!(sink.count(product) > 0, "{product} published");
        }
        assert_eq!(sink.count(fake::PUBLISHES), 1, "the marker written");
        assert!(!sink.holds_run_lock());

        let writes = sink.calls().len();
        let result = run_once(&sink, &config).await;
        assert_eq!(status(&result), 0, "{result:?}");
        let after: Vec<&str> = sink.calls()[writes..]
            .iter()
            .map(|call| call.endpoint)
            .collect();
        assert_eq!(
            after,
            [
                fake::RUN_LOCK,
                fake::LAST_PUBLISH,
                fake::SIGNALS,
                fake::SETTLED
            ],
            "a no-op run only reads its marker"
        );
    }

    /// Refused data exits 3 (the Job fails without retrying), records the
    /// rejection and settles the delivery, so the next run skips it (exit 0)
    /// rather than republish it every half hour.
    #[tokio::test]
    async fn a_rejection_exits_3_and_settles_the_delivery() {
        let sink = FakePublishSink::new();
        sink.fail(fake::STANOX_CRS, u64::MAX, Fail::Rejected);
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let config = config(storage.path());

        let result = run_once(&sink, &config).await;
        assert_eq!(status(&result), 3, "{result:?}");
        assert_eq!(sink.count(fake::STANOX_CRS), 1, "not retried");
        assert!(
            sink.count(fake::CALLING_POINTS_FULL) > 0,
            "the other products still published"
        );
        assert_eq!(sink.count(fake::PUBLISHES), 0, "no completion marker");
        let signals = sink.signals();
        assert!(
            signals.contains(&("rejected".to_owned(), "stanox_crs".to_owned())),
            "{signals:?}"
        );
        assert!(
            signals.contains(&("settled".to_owned(), String::new())),
            "{signals:?}"
        );

        let result = run_once(&sink, &config).await;
        assert_eq!(status(&result), 0, "{result:?}");
        assert_eq!(
            sink.count(fake::STANOX_CRS),
            1,
            "the settled delivery is skipped"
        );

        // A newer delivery is published again.
        write_fixture_delivery(storage.path(), "20261101T210000Z");
        sink.reset();
        let result = run_once(&sink, &config).await;
        assert_eq!(status(&result), 0, "{result:?}");
        assert_eq!(sink.count(fake::PUBLISHES), 1);
    }

    /// A product that keeps failing transiently exits 1 (the Job retries),
    /// and the next run republishes the whole delivery: every product, not
    /// only the one that failed.
    #[tokio::test]
    async fn a_mid_run_failure_exits_1_and_the_next_run_republishes_in_full() {
        let sink = FakePublishSink::new();
        sink.fail(fake::CALLING_POINTS_FULL, u64::MAX, Fail::Transient);
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let config = config(storage.path());

        let result = run_once(&sink, &config).await;
        assert_eq!(status(&result), 1, "{result:?}");
        assert_eq!(sink.count(fake::PUBLISHES), 0, "no completion marker");
        assert!(sink.count(fake::STANOX_CRS) > 0, "earlier products went");
        assert!(!sink.holds_run_lock(), "released on failure too");

        sink.reset();
        let result = run_once(&sink, &config).await;
        assert_eq!(status(&result), 0, "{result:?}");
        for product in PRODUCTS {
            assert!(sink.count(product) > 0, "{product} republished");
        }
        assert_eq!(sink.count(fake::PUBLISHES), 1);
    }

    /// A marker that can't be read fails the run (exit 1) after a bounded
    /// number of tries, instead of waiting forever as the Deployment does.
    #[tokio::test]
    async fn an_unreadable_marker_exits_1() {
        let sink = FakePublishSink::new();
        sink.fail(fake::LAST_PUBLISH, u64::MAX, Fail::Transient);
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let result = run_once(&sink, &config(storage.path())).await;
        assert_eq!(status(&result), 1, "{result:?}");
        assert_eq!(
            sink.count(fake::LAST_PUBLISH),
            usize::try_from(ONCE_SEED_ATTEMPTS).unwrap()
        );
        assert_eq!(sink.count(fake::STANOX_CRS), 0);
    }

    /// Whether `err` is a stop for a lost run lock (and so exits 1, the Job's
    /// retry).
    fn is_lock_lost(err: &anyhow::Error) -> bool {
        err.chain()
            .any(|cause| cause.downcast_ref::<RunLockLost>().is_some())
    }

    /// A run whose lock connection has already gone publishes nothing: it
    /// reads its marker, finds the lock gone before the first product, writes
    /// no product and no completion marker, and exits 1 (the next run starts
    /// over). The lock is released on the way out all the same.
    #[tokio::test]
    async fn a_lost_run_lock_stops_the_run_before_any_publish() {
        let sink = FakePublishSink::new();
        sink.lose_run_lock_after(0);
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);

        let result = run_once(&sink, &config(storage.path())).await;
        assert_eq!(status(&result), 1, "{result:?}");
        assert!(is_lock_lost(result.as_ref().unwrap_err()), "{result:?}");
        for product in PRODUCTS {
            assert_eq!(sink.count(product), 0, "{product}");
        }
        assert_eq!(sink.count(fake::PUBLISHES), 0, "no completion marker");
        assert!(!sink.holds_run_lock(), "released on the way out");
        assert_eq!(
            sink.run_lock_checks(),
            1,
            "a lost lock is not asked about again by the products that follow"
        );
    }

    /// Lost after the crosswalk products: the CIF-derived products (the
    /// index build and every date's publish) never start, the lost lock is
    /// not recorded against any product (no rejection signal), and no marker
    /// is written.
    #[tokio::test]
    async fn a_lock_lost_after_the_crosswalks_skips_the_cif_products() {
        let sink = FakePublishSink::new();
        // stanox_crs, tiploc_crs and tiploc_locations each check once.
        sink.lose_run_lock_after(3);
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);

        let result = run_once(&sink, &config(storage.path())).await;
        assert_eq!(status(&result), 1, "{result:?}");
        assert!(is_lock_lost(result.as_ref().unwrap_err()), "{result:?}");
        for product in [fake::STANOX_CRS, fake::TIPLOC_CRS, fake::TIPLOC_LOCATIONS] {
            assert_eq!(sink.count(product), 1, "{product} went before the loss");
        }
        for product in [
            fake::NETWORK_DEPARTURES,
            fake::DESTINATION_DEPARTURES,
            fake::CALLING_POINTS_FULL,
            fake::SERVICES,
            fake::PUBLISHES,
        ] {
            assert_eq!(sink.count(product), 0, "{product} must not publish");
        }
        let signals = sink.signals();
        assert!(
            signals.iter().all(|(kind, _)| kind != "rejected"),
            "{signals:?}"
        );
        assert!(!sink.holds_run_lock());
    }

    /// Lost halfway through the dates: what published before stays, nothing
    /// publishes after, and the delivery's completion marker is not written.
    #[tokio::test]
    async fn a_lock_lost_mid_publish_stops_at_the_next_step() {
        let full = FakePublishSink::new();
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let config = config(storage.path());
        run_once(&full, &config).await.expect("a full run");
        let checks = full.run_lock_checks();
        assert!(checks > 6, "the dates are checked one by one: {checks}");

        let sink = FakePublishSink::new();
        sink.lose_run_lock_after(checks / 2);
        let result = run_once(&sink, &config).await;
        assert_eq!(status(&result), 1, "{result:?}");
        assert!(is_lock_lost(result.as_ref().unwrap_err()), "{result:?}");
        assert!(
            sink.count(fake::CALLING_POINTS_FULL) > 0,
            "the dates before the loss published"
        );
        assert!(
            sink.count(fake::CALLING_POINTS_FULL) < full.count(fake::CALLING_POINTS_FULL),
            "the dates after it did not"
        );
        assert_eq!(sink.count(fake::PUBLISHES), 0, "no completion marker");
        assert!(!sink.holds_run_lock());
    }

    /// The check runs before every attempt: a product whose first try
    /// failed transiently is not retried once the lock is gone.
    #[tokio::test]
    async fn a_lost_run_lock_is_not_retried() {
        let sink = FakePublishSink::new();
        let storage = tempfile::tempdir().unwrap();
        let retry = config(storage.path()).publish_retry;
        sink.lose_run_lock_after(1);
        let mut attempts = 0;
        let result = publish_with_retry(&sink, &retry, "test", async || {
            attempts += 1;
            Err(anyhow::Error::new(SinkError::Transient(anyhow::anyhow!(
                "scripted"
            ))))
        })
        .await;
        let err = result.expect_err("the second attempt is refused");
        assert!(is_lock_lost(&err), "{err:?}");
        assert_eq!(attempts, 1, "no attempt under a lost lock");
        assert_eq!(sink.run_lock_checks(), 2);
    }

    /// The final chunk of a date deletes what the date no longer has, so it
    /// is checked on its own: a lock lost before it leaves the date's old
    /// rows alone (the earlier chunks only staged).
    #[tokio::test]
    async fn a_lock_lost_before_the_final_chunk_never_sends_it() {
        let sink = FakePublishSink::new();
        let rows: Vec<serde_json::Value> = (0..=(2 * PUBLISH_CHUNK_ROWS))
            .map(|seq| serde_json::json!({ "seq": seq }))
            .collect();
        sink.lose_run_lock_after(2);
        let err = post_date_scoped_row_stream(
            &sink,
            DatedProduct::CallingPointsFull,
            rows.into_iter(),
            EmptyPublish::Refuse,
        )
        .await
        .expect_err("the third chunk is refused");
        assert!(is_lock_lost(&err), "{err:?}");
        let calls = sink.calls_to(fake::CALLING_POINTS_FULL);
        assert_eq!(calls.len(), 2, "two chunks went, not the third");
        assert!(
            calls
                .iter()
                .all(|call| !call.query.contains("last_chunk=true")),
            "the final chunk, the delete, was never sent"
        );
    }

    /// What a Deployment cycle reports (it ignores it; a run's exit reads it).
    #[tokio::test]
    async fn a_cycle_reports_what_it_did() {
        let sink = FakePublishSink::new();
        let storage = tempfile::tempdir().unwrap();
        let config = config(storage.path());
        let mut state = PublishState::default();
        assert_eq!(
            poll_once(&sink, &config, &mut state).await.unwrap(),
            CycleReport::NothingNew
        );
        write_fixture_delivery(storage.path(), DELIVERY);
        assert_eq!(
            poll_once(&sink, &config, &mut state).await.unwrap(),
            CycleReport::Published {
                delivery: DELIVERY.to_owned()
            }
        );
    }
}

/// The check run (`RUN_ONCE_MODE=check`): the same decision as a publish
/// run, reported by exit status, with nothing read but directory listings,
/// the marker and the `settled` signal, and nothing written but `seeded`.
#[cfg(test)]
mod check_mode_tests {
    use super::poll_once_retry_tests::write_fixture_delivery;
    use super::sink::fake::{self, Fail, FakePublishSink};
    use super::*;

    const DELIVERY: &str = "20261031T210342Z";
    const NEWER: &str = "20261101T210000Z";

    fn config(root: &std::path::Path) -> Config {
        let mut config = poll_once_tests::test_config();
        config.storage_dir = root.to_path_buf();
        config
    }

    /// The process's exit status for a check run's result, as `main`
    /// gives it.
    fn status(result: &anyhow::Result<RunOutcome>) -> u8 {
        match result {
            Ok(RunOutcome::Done) => 0,
            Ok(RunOutcome::DeliveryWaiting { .. }) => DELIVERY_WAITING_EXIT,
            Err(err) => ds_runtime::logging::exit_status_of(err),
        }
    }

    /// The endpoints called, in order.
    fn endpoints(sink: &FakePublishSink) -> Vec<&'static str> {
        sink.calls().iter().map(|call| call.endpoint).collect()
    }

    /// Everything a check run may call: the lock, the marker, the `seeded`
    /// signal and the settled read. No product, no completion marker.
    const CHECK_CALLS: [&str; 4] = [
        fake::RUN_LOCK,
        fake::LAST_PUBLISH,
        fake::SIGNALS,
        fake::SETTLED,
    ];

    #[test]
    fn the_mode_is_publish_by_default_and_unknown_values_are_refused() {
        assert_eq!(OnceMode::from_lookup(false, None).unwrap(), None);
        assert_eq!(OnceMode::from_lookup(false, Some("")).unwrap(), None);
        assert_eq!(
            OnceMode::from_lookup(true, None).unwrap(),
            Some(OnceMode::Publish)
        );
        assert_eq!(
            OnceMode::from_lookup(true, Some("publish")).unwrap(),
            Some(OnceMode::Publish)
        );
        assert_eq!(
            OnceMode::from_lookup(true, Some(" check ")).unwrap(),
            Some(OnceMode::Check)
        );
        for unknown in ["Check", "dry-run", "true"] {
            let err = OnceMode::from_lookup(true, Some(unknown)).unwrap_err();
            assert!(err.to_string().contains(RUN_ONCE_MODE_ENV), "{err}");
        }
        assert!(
            OnceMode::from_lookup(false, Some("check")).is_err(),
            "a mode the loop would ignore is refused"
        );
    }

    #[test]
    fn the_waiting_status_is_none_the_failure_policy_reads() {
        assert_eq!(DELIVERY_WAITING_EXIT, 10);
        assert_ne!(
            DELIVERY_WAITING_EXIT,
            ds_runtime::logging::ExitStatus::REJECTED.0
        );
        for reserved in [0, 1, 2, 3, 126, 127, 137, 143] {
            assert_ne!(DELIVERY_WAITING_EXIT, reserved);
        }
    }

    #[tokio::test]
    async fn nothing_on_the_pvc_exits_0_and_records_seeded() {
        let sink = FakePublishSink::new();
        let storage = tempfile::tempdir().unwrap();
        let result = run_check(&sink, &config(storage.path())).await;
        assert_eq!(status(&result), 0, "{result:?}");
        assert_eq!(endpoints(&sink), CHECK_CALLS);
        assert_eq!(
            sink.signals(),
            [("seeded".to_owned(), String::new())],
            "seeded, as a publish run records it"
        );
        assert!(!sink.holds_run_lock(), "released on the way out");
    }

    /// A new delivery: exit 10 having published nothing; the publish run it
    /// starts publishes that delivery, and the next check exits 0.
    #[tokio::test]
    async fn a_waiting_delivery_exits_10_and_agrees_with_the_publish_run() {
        let sink = FakePublishSink::new();
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let config = config(storage.path());

        let result = run_check(&sink, &config).await;
        assert_eq!(status(&result), DELIVERY_WAITING_EXIT, "{result:?}");
        assert_eq!(
            result.unwrap(),
            RunOutcome::DeliveryWaiting {
                delivery: DELIVERY.to_owned()
            }
        );
        assert_eq!(endpoints(&sink), CHECK_CALLS, "nothing published");
        assert!(!sink.holds_run_lock(), "free for the publish run");

        sink.reset();
        run_once(&sink, &config).await.unwrap();
        assert_eq!(
            sink.count(fake::PUBLISHES),
            1,
            "the publish run publishes it"
        );

        sink.reset();
        let result = run_check(&sink, &config).await;
        assert_eq!(status(&result), 0, "{result:?}");
        assert_eq!(endpoints(&sink), CHECK_CALLS);
    }

    /// A delivery schedule-ingest has not finished extracting (no completion
    /// marker yet) is not waiting; the older complete one the marker names
    /// is still the newest.
    #[tokio::test]
    async fn a_delivery_still_being_extracted_is_not_waiting() {
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        write_fixture_delivery(storage.path(), NEWER);
        std::fs::remove_file(
            storage
                .path()
                .join(NEWER)
                .join(common::schedule_delivery::COMPLETE_MARKER),
        )
        .unwrap();
        let sink = FakePublishSink::new().with_last_completed(Some(DELIVERY));
        let result = run_check(&sink, &config(storage.path())).await;
        assert_eq!(status(&result), 0, "{result:?}");
        assert_eq!(endpoints(&sink), CHECK_CALLS);
    }

    /// A delivery an earlier run settled is skipped until a newer one lands.
    #[tokio::test]
    async fn a_settled_delivery_is_not_waiting() {
        let sink = FakePublishSink::new();
        sink.record_signal(sink::Signal::Settled, "", Some(DELIVERY))
            .await
            .unwrap();
        sink.reset();
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let config = config(storage.path());

        let result = run_check(&sink, &config).await;
        assert_eq!(status(&result), 0, "{result:?}");
        assert_eq!(endpoints(&sink), CHECK_CALLS);

        write_fixture_delivery(storage.path(), NEWER);
        let result = run_check(&sink, &config).await;
        assert_eq!(
            result.unwrap(),
            RunOutcome::DeliveryWaiting {
                delivery: NEWER.to_owned()
            }
        );
    }

    /// The marker names a delivery newer than any on the PVC (the newer
    /// directory was removed). Publishing the older one would replace newer
    /// reference data with older, so neither a check nor a publish run
    /// treats it as new: the check exits 0 and the publish run does nothing.
    /// A newer delivery landing afterwards is still picked up.
    #[tokio::test]
    async fn a_marker_ahead_of_the_pvc_is_not_a_waiting_delivery() {
        let sink = FakePublishSink::new().with_last_completed(Some(NEWER));
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let config = config(storage.path());

        let result = run_check(&sink, &config).await;
        assert_eq!(status(&result), 0, "{result:?}");
        assert_eq!(result.unwrap(), RunOutcome::Done);
        assert_eq!(endpoints(&sink), CHECK_CALLS);

        sink.reset();
        let mut state = once_state(&sink, &config).await.unwrap();
        assert_eq!(
            poll_once(&sink, &config, &mut state).await.unwrap(),
            CycleReport::NothingNew,
            "a publish run does not republish the older delivery either"
        );

        let newest = "20261102T210000Z";
        write_fixture_delivery(storage.path(), newest);
        assert_eq!(
            run_check(&sink, &config).await.unwrap(),
            RunOutcome::DeliveryWaiting {
                delivery: newest.to_owned()
            }
        );
    }

    /// Another run holds the lock: exit 0 without reading anything else (a
    /// publish under way finishes the job; another check answers itself).
    #[tokio::test]
    async fn a_held_run_lock_exits_0_without_reading_anything() {
        let sink = FakePublishSink::new();
        sink.hold_run_lock_elsewhere(true);
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let result = run_check(&sink, &config(storage.path())).await;
        assert_eq!(status(&result), 0, "{result:?}");
        assert_eq!(endpoints(&sink), [fake::RUN_LOCK], "only the lock attempt");
        assert!(!sink.holds_run_lock());
    }

    /// The check never opens the delivery's files: an MCA a publish would
    /// fail to read (not UTF-8) is still reported as waiting.
    #[tokio::test]
    async fn the_check_never_reads_the_cif() {
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        std::fs::write(
            storage.path().join(DELIVERY).join("RJTTF942MCA.txt"),
            [0xff, 0xfe, b'\n'],
        )
        .unwrap();
        let config = config(storage.path());

        let sink = FakePublishSink::new();
        let result = run_check(&sink, &config).await;
        assert_eq!(status(&result), DELIVERY_WAITING_EXIT, "{result:?}");
        assert_eq!(endpoints(&sink), CHECK_CALLS);

        let mut state = PublishState::default();
        assert!(
            poll_once(&sink, &config, &mut state).await.is_err(),
            "a publish does read it"
        );
    }

    /// An unreadable marker fails the check (exit 1, the Job retries), as
    /// it fails a publish run, rather than guess.
    #[tokio::test]
    async fn an_unreadable_marker_exits_1() {
        let sink = FakePublishSink::new();
        sink.fail(fake::LAST_PUBLISH, u64::MAX, Fail::Transient);
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let result = run_check(&sink, &config(storage.path())).await;
        assert_eq!(status(&result), 1, "{result:?}");
        assert!(!sink.holds_run_lock(), "released on failure too");
    }

    /// An unreadable settled signal fails the check too: without it the
    /// check could report a settled delivery as waiting.
    #[tokio::test]
    async fn an_unreadable_settled_signal_exits_1() {
        let sink = FakePublishSink::new();
        sink.fail(fake::SETTLED, u64::MAX, Fail::Transient);
        let storage = tempfile::tempdir().unwrap();
        write_fixture_delivery(storage.path(), DELIVERY);
        let result = run_check(&sink, &config(storage.path())).await;
        assert_eq!(status(&result), 1, "{result:?}");
    }
}

/// Pins `london_local_time_at` and `london_local_date_at` around both clock
/// changes of 2025 and 2026 and at the UTC/London date boundary.
#[cfg(test)]
mod london_pinning_tests {
    use super::*;

    /// `(instant, London date, London time)`.
    #[rustfmt::skip]
    const LOCAL: &[(&str, &str, &str)] = &[
        ("2025-03-29T22:00:00Z", "2025-03-29", "22:00:00"),
        ("2025-03-29T23:00:00Z", "2025-03-29", "23:00:00"),
        ("2025-03-29T23:30:00Z", "2025-03-29", "23:30:00"),
        ("2025-03-30T00:00:00Z", "2025-03-30", "00:00:00"),
        ("2025-03-30T00:30:00Z", "2025-03-30", "00:30:00"),
        ("2025-03-30T00:59:00Z", "2025-03-30", "00:59:00"),
        ("2025-03-30T01:00:00Z", "2025-03-30", "02:00:00"),
        ("2025-03-30T01:01:00Z", "2025-03-30", "02:01:00"),
        ("2025-03-30T01:30:00Z", "2025-03-30", "02:30:00"),
        ("2025-03-30T01:59:00Z", "2025-03-30", "02:59:00"),
        ("2025-03-30T02:00:00Z", "2025-03-30", "03:00:00"),
        ("2025-03-30T02:30:00Z", "2025-03-30", "03:30:00"),
        ("2025-03-30T03:00:00Z", "2025-03-30", "04:00:00"),
        ("2025-03-30T12:00:00Z", "2025-03-30", "13:00:00"),
        ("2025-03-30T22:59:00Z", "2025-03-30", "23:59:00"),
        ("2025-03-30T23:00:00Z", "2025-03-31", "00:00:00"),
        ("2025-03-30T23:30:00Z", "2025-03-31", "00:30:00"),
        ("2025-03-31T00:30:00Z", "2025-03-31", "01:30:00"),
        ("2025-10-25T22:00:00Z", "2025-10-25", "23:00:00"),
        ("2025-10-25T23:00:00Z", "2025-10-26", "00:00:00"),
        ("2025-10-25T23:30:00Z", "2025-10-26", "00:30:00"),
        ("2025-10-26T00:00:00Z", "2025-10-26", "01:00:00"),
        ("2025-10-26T00:30:00Z", "2025-10-26", "01:30:00"),
        ("2025-10-26T00:59:00Z", "2025-10-26", "01:59:00"),
        ("2025-10-26T01:00:00Z", "2025-10-26", "01:00:00"),
        ("2025-10-26T01:01:00Z", "2025-10-26", "01:01:00"),
        ("2025-10-26T01:30:00Z", "2025-10-26", "01:30:00"),
        ("2025-10-26T01:59:00Z", "2025-10-26", "01:59:00"),
        ("2025-10-26T02:00:00Z", "2025-10-26", "02:00:00"),
        ("2025-10-26T02:30:00Z", "2025-10-26", "02:30:00"),
        ("2025-10-26T03:00:00Z", "2025-10-26", "03:00:00"),
        ("2025-10-26T12:00:00Z", "2025-10-26", "12:00:00"),
        ("2025-10-26T22:59:00Z", "2025-10-26", "22:59:00"),
        ("2025-10-26T23:00:00Z", "2025-10-26", "23:00:00"),
        ("2025-10-26T23:30:00Z", "2025-10-26", "23:30:00"),
        ("2025-10-27T00:30:00Z", "2025-10-27", "00:30:00"),
        ("2025-12-31T22:00:00Z", "2025-12-31", "22:00:00"),
        ("2025-12-31T22:59:00Z", "2025-12-31", "22:59:00"),
        ("2025-12-31T23:00:00Z", "2025-12-31", "23:00:00"),
        ("2025-12-31T23:30:00Z", "2025-12-31", "23:30:00"),
        ("2025-12-31T23:59:00Z", "2025-12-31", "23:59:00"),
        ("2026-01-01T00:00:00Z", "2026-01-01", "00:00:00"),
        ("2026-01-01T00:30:00Z", "2026-01-01", "00:30:00"),
        ("2026-01-01T00:59:00Z", "2026-01-01", "00:59:00"),
        ("2026-01-01T01:00:00Z", "2026-01-01", "01:00:00"),
        ("2026-01-01T01:30:00Z", "2026-01-01", "01:30:00"),
        ("2026-01-01T01:59:00Z", "2026-01-01", "01:59:00"),
        ("2026-01-01T02:00:00Z", "2026-01-01", "02:00:00"),
        ("2026-01-01T02:30:00Z", "2026-01-01", "02:30:00"),
        ("2026-01-15T22:00:00Z", "2026-01-15", "22:00:00"),
        ("2026-01-15T22:59:00Z", "2026-01-15", "22:59:00"),
        ("2026-01-15T23:00:00Z", "2026-01-15", "23:00:00"),
        ("2026-01-15T23:30:00Z", "2026-01-15", "23:30:00"),
        ("2026-01-15T23:59:00Z", "2026-01-15", "23:59:00"),
        ("2026-01-16T00:00:00Z", "2026-01-16", "00:00:00"),
        ("2026-01-16T00:30:00Z", "2026-01-16", "00:30:00"),
        ("2026-01-16T00:59:00Z", "2026-01-16", "00:59:00"),
        ("2026-01-16T01:00:00Z", "2026-01-16", "01:00:00"),
        ("2026-01-16T01:30:00Z", "2026-01-16", "01:30:00"),
        ("2026-01-16T01:59:00Z", "2026-01-16", "01:59:00"),
        ("2026-01-16T02:00:00Z", "2026-01-16", "02:00:00"),
        ("2026-01-16T02:30:00Z", "2026-01-16", "02:30:00"),
        ("2026-03-28T22:00:00Z", "2026-03-28", "22:00:00"),
        ("2026-03-28T23:00:00Z", "2026-03-28", "23:00:00"),
        ("2026-03-28T23:30:00Z", "2026-03-28", "23:30:00"),
        ("2026-03-29T00:00:00Z", "2026-03-29", "00:00:00"),
        ("2026-03-29T00:30:00Z", "2026-03-29", "00:30:00"),
        ("2026-03-29T00:59:00Z", "2026-03-29", "00:59:00"),
        ("2026-03-29T01:00:00Z", "2026-03-29", "02:00:00"),
        ("2026-03-29T01:01:00Z", "2026-03-29", "02:01:00"),
        ("2026-03-29T01:30:00Z", "2026-03-29", "02:30:00"),
        ("2026-03-29T01:59:00Z", "2026-03-29", "02:59:00"),
        ("2026-03-29T02:00:00Z", "2026-03-29", "03:00:00"),
        ("2026-03-29T02:30:00Z", "2026-03-29", "03:30:00"),
        ("2026-03-29T03:00:00Z", "2026-03-29", "04:00:00"),
        ("2026-03-29T12:00:00Z", "2026-03-29", "13:00:00"),
        ("2026-03-29T22:59:00Z", "2026-03-29", "23:59:00"),
        ("2026-03-29T23:00:00Z", "2026-03-30", "00:00:00"),
        ("2026-03-29T23:30:00Z", "2026-03-30", "00:30:00"),
        ("2026-03-30T00:30:00Z", "2026-03-30", "01:30:00"),
        ("2026-06-30T22:00:00Z", "2026-06-30", "23:00:00"),
        ("2026-06-30T22:59:00Z", "2026-06-30", "23:59:00"),
        ("2026-06-30T23:00:00Z", "2026-07-01", "00:00:00"),
        ("2026-06-30T23:30:00Z", "2026-07-01", "00:30:00"),
        ("2026-06-30T23:59:00Z", "2026-07-01", "00:59:00"),
        ("2026-07-01T00:00:00Z", "2026-07-01", "01:00:00"),
        ("2026-07-01T00:30:00Z", "2026-07-01", "01:30:00"),
        ("2026-07-01T00:59:00Z", "2026-07-01", "01:59:00"),
        ("2026-07-01T01:00:00Z", "2026-07-01", "02:00:00"),
        ("2026-07-01T01:30:00Z", "2026-07-01", "02:30:00"),
        ("2026-07-01T01:59:00Z", "2026-07-01", "02:59:00"),
        ("2026-07-01T02:00:00Z", "2026-07-01", "03:00:00"),
        ("2026-07-01T02:30:00Z", "2026-07-01", "03:30:00"),
        ("2026-07-15T22:00:00Z", "2026-07-15", "23:00:00"),
        ("2026-07-15T22:59:00Z", "2026-07-15", "23:59:00"),
        ("2026-07-15T23:00:00Z", "2026-07-16", "00:00:00"),
        ("2026-07-15T23:30:00Z", "2026-07-16", "00:30:00"),
        ("2026-07-15T23:59:00Z", "2026-07-16", "00:59:00"),
        ("2026-07-16T00:00:00Z", "2026-07-16", "01:00:00"),
        ("2026-07-16T00:30:00Z", "2026-07-16", "01:30:00"),
        ("2026-07-16T00:59:00Z", "2026-07-16", "01:59:00"),
        ("2026-07-16T01:00:00Z", "2026-07-16", "02:00:00"),
        ("2026-07-16T01:30:00Z", "2026-07-16", "02:30:00"),
        ("2026-07-16T01:59:00Z", "2026-07-16", "02:59:00"),
        ("2026-07-16T02:00:00Z", "2026-07-16", "03:00:00"),
        ("2026-07-16T02:30:00Z", "2026-07-16", "03:30:00"),
        ("2026-10-24T22:00:00Z", "2026-10-24", "23:00:00"),
        ("2026-10-24T23:00:00Z", "2026-10-25", "00:00:00"),
        ("2026-10-24T23:30:00Z", "2026-10-25", "00:30:00"),
        ("2026-10-25T00:00:00Z", "2026-10-25", "01:00:00"),
        ("2026-10-25T00:30:00Z", "2026-10-25", "01:30:00"),
        ("2026-10-25T00:59:00Z", "2026-10-25", "01:59:00"),
        ("2026-10-25T01:00:00Z", "2026-10-25", "01:00:00"),
        ("2026-10-25T01:01:00Z", "2026-10-25", "01:01:00"),
        ("2026-10-25T01:30:00Z", "2026-10-25", "01:30:00"),
        ("2026-10-25T01:59:00Z", "2026-10-25", "01:59:00"),
        ("2026-10-25T02:00:00Z", "2026-10-25", "02:00:00"),
        ("2026-10-25T02:30:00Z", "2026-10-25", "02:30:00"),
        ("2026-10-25T03:00:00Z", "2026-10-25", "03:00:00"),
        ("2026-10-25T12:00:00Z", "2026-10-25", "12:00:00"),
        ("2026-10-25T22:59:00Z", "2026-10-25", "22:59:00"),
        ("2026-10-25T23:00:00Z", "2026-10-25", "23:00:00"),
        ("2026-10-25T23:30:00Z", "2026-10-25", "23:30:00"),
        ("2026-10-26T00:30:00Z", "2026-10-26", "00:30:00"),
    ];

    #[test]
    fn the_london_date_and_time_match_the_table() {
        for &(at, date, time) in LOCAL {
            let at: chrono::DateTime<chrono::Utc> = at.parse().unwrap();
            assert_eq!(london_local_date_at(at), date.parse().unwrap(), "{at}");
            assert_eq!(london_local_time_at(at), time.parse().unwrap(), "{at}");
        }
    }
}
