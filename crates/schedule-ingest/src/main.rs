//! `schedule-ingest`: watches a locally mounted directory for a pushed CIF
//! SCHEDULE feed delivery from Network Rail/RDG (a single `.zip` archive,
//! overwritten in place on every new delivery), extracts it once stable,
//! and records each new delivery in Postgres (`sink.rs`; until release B,
//! ingest phase 5, through the `api` crate's `/private` ingestion endpoint).
//!
//! See `docs/superpowers/specs/2026-09-01-schedule-feed-push-design.md` for
//! the original design and
//! `docs/superpowers/specs/2026-09-03-schedule-feed-zip-delivery-correction.md`
//! for the correction that reshaped this crate around the real delivery's
//! actual outer shape: one zip, no manifest, no sequence number -- see
//! `delivery.rs` for the replacement detection/dedup/extraction logic. This
//! service never dials out itself -- a sibling `SFTPGo` container receives the
//! push and writes into `watch_dir`; this crate only reads what lands there
//! (see `config.rs`).
//!
//! ## The last-ingested-mtime gap (same shape as the old sequence gap)
//!
//! The database only holds the last known-delivered timestamp, not a value
//! this process could seed `last_ingested_mtime` from cheaply without
//! re-deriving state. Since `schedule-ingest` keeps no persistent state of
//! its own (state lives in Postgres, per the design), a process restart loses
//! `last_ingested_mtime` and `known_stable`/`known_stray_files` -- the next
//! cycle will find the same zip (still present in `watch_dir`, since this
//! crate reads it in place and never deletes/moves it -- see `delivery.rs`)
//! and must not treat it as new. Since PL-13 it never extracts it again:
//! the delivery directory already carries the completion marker (see
//! `delivery::ensure_extracted`). And since 2026-10-01 a delivery api
//! accepted also carries `delivery::INGESTED_RECORD` (the zip's name, size,
//! exact mtime and SHA-256), so the restarted process recognises the zip on
//! its first cycle (`delivery::recognise_completed`): no stability wait, no
//! "stalled upload" ERROR past the final check time, no second POST. A
//! delivery extracted but not known to be posted (the POST had not yet
//! succeeded, or the directory predates the record) skips the wait and is
//! posted once; the insert is `ON CONFLICT (delivered_at) DO NOTHING`, so
//! that is at worst a harmless redundant write.
//!
//! ## A second source: the GCS bucket
//!
//! With `BUCKET_SOURCE_ENABLED` (off by default), `bucket.rs` polls a Google
//! Cloud Storage bucket in its own task and lands each verified object in
//! `storage_dir/sources/bucket/incoming`. That folder is a second *lane*:
//! every poll interval runs the same scan and CORPUS cycles over each lane
//! in `SOURCE_PRECEDENCE` order, and `sources.rs` deduplicates content that
//! arrives through both and settles disagreements. With SFTP alone nothing
//! of this runs and every path behaves as before. See
//! docs/schedule-feed-bucket.md.

mod audit;
mod bucket;
mod bucket_audit;
#[cfg(test)]
mod bucket_e2e_tests;
mod cif_check;
mod config;
mod corpus;
mod corpus_formats;
mod corpus_xml;
mod delivery;
mod gcs;
mod pattern;
mod pubsub;
mod scan;
mod shutdown;
mod sink;
mod sources;
#[cfg(test)]
mod sources_pipeline_tests;

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, NaiveTime, Utc};
use clap::Parser;
use config::Config;
use delivery::DeliveryRelation;
use pattern::{FilePattern, Routing};
use scan::{StabilityTracker, scan_incoming};
use serde::Serialize;
use shutdown::Shutdown;
use sink::{IngestSink, SinkError};
use sources::Lane;

/// Builds the scan-cycle `tokio::time::Interval`, ticking every
/// `poll_interval_secs` -- with `MissedTickBehavior::Delay` rather than the
/// default `Burst`.
///
/// `Burst` fires every missed tick back-to-back with zero gap once a cycle
/// overruns its interval (a slow extraction, a slow database write) --
/// exactly when the dependency it's calling is already struggling, it
/// would pile up a burst of immediate follow-up scans instead of settling
/// back into its normal cadence. `Delay` instead waits a fresh
/// `poll_interval_secs` from whenever the overrun tick actually completes,
/// so a slow cycle degrades to a slower cadence, never a thundering-herd
/// burst. Same fix, same rationale, as `common::poller_loop`'s own
/// `poll_interval_with_delay_on_overrun`/`aggregator`'s own
/// `cycle_interval`/`enricher`'s own `ticking_interval`. This does not
/// change the "first tick fires immediately" property relied on above --
/// that's governed by the interval's start instant, not its missed-tick
/// behavior, which only applies once the loop is already running. Split
/// into its own function so the configuration is directly assertable in a
/// unit test via `Interval::missed_tick_behavior()`, since the missed-tick
/// BEHAVIOR itself (skipping ticks under a real overrun) isn't practically
/// observable without a slow, flaky, real-time test.
fn scan_interval(poll_interval_secs: u64) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(Duration::from_secs(poll_interval_secs));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// What `--print-config-defaults` prints (`ds_runtime::service_args`).
fn config_defaults() -> ds_runtime::service_args::ConfigDefaults {
    ds_runtime::service_args::ConfigDefaults::for_config::<Config>("schedule-ingest")
        .postgres_pool(sink::DEFAULT_MAX_CONNECTIONS)
        .db_role(ds_store::schema::DbRole::ScheduleIngest.key())
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    ds_runtime::service_args::exit_if_print_config_defaults(config_defaults);
    ds_runtime::logging::exit_code(run().await)
}

#[expect(
    clippy::expect_used,
    reason = "parse_check_times guarantees a non-empty list"
)]
async fn run() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    ds_runtime::logging::init("schedule-ingest");

    let config = Config::parse();
    config.sources.validate()?;
    if config.metrics.metrics_enabled {
        ds_runtime::metrics::install(config.metrics_port)?;
    }
    let progress = health_http::spawn_liveness(&config.health);

    let check_times = parse_check_times(&config.check_times)?;
    // The *last* entry in the configured (not sorted) list is treated as
    // the day's final fallback check — per the plan, derived generically
    // from whatever the operator configured rather than hardcoding
    // RSPS5046's documented `16:00` fallback. The default `check_times`
    // value is deliberately not chronologically sorted (it walks
    // `22:00..01:30` overnight, then `16:00` the following afternoon as a
    // catch-all), so "last in the list" and "chronologically latest" are
    // NOT the same thing — this must stay a positional lookup.
    let final_check_time = *check_times
        .last()
        .expect("parse_check_times guarantees a non-empty list");
    // The *first* configured entry marks when today's overnight production
    // window generically reopens (`22:00` by default) -- used alongside
    // `final_check_time` to bound "final check of day" to the gap between
    // the fallback deadline and the next window's start, rather than
    // leaving it open-ended for the rest of the day. See
    // `is_final_check_of_day`'s own doc comment for why an open-ended
    // comparison is wrong here.
    let window_start_time = *check_times
        .first()
        .expect("parse_check_times guarantees a non-empty list");

    let routing = Routing {
        cif: FilePattern::parse(&config.cif_file_pattern)
            .map_err(|err| anyhow::anyhow!("CIF_FILE_PATTERN: {err}"))?,
        cif_exclude: FilePattern::parse(&config.cif_exclude_pattern)
            .map_err(|err| anyhow::anyhow!("CIF_EXCLUDE_PATTERN: {err}"))?,
        corpus: corpus_routing(&config.corpus)?,
    };

    // Plan 2d.1: feed markers and CORPUS loads go to Postgres directly, as
    // the schedule_ingest role (the api's routes went in release B).
    let sink = sink::DbSink::connect(&config.database_url, &progress).await?;
    // Registered at 0 so the alert's increase() sees the first rejection.
    metrics::counter!(ds_runtime::metrics::metric_name(ZIP_REJECTED_METRIC)).increment(0);
    metrics::counter!(ds_runtime::metrics::metric_name(OLD_EXTRACT_METRIC)).increment(0);
    metrics::counter!(ds_runtime::metrics::metric_name(INGEST_REJECTED_METRIC)).increment(0);

    // PL-6: directories extracted before the completion marker existed are
    // adopted (or left for re-extraction), and scratch directories from an
    // interrupted extraction removed, before anything else touches the
    // volume.
    match delivery::adopt_legacy_deliveries(&config.storage_dir, &config.watch_dir, &routing) {
        Ok(adopted) if !adopted.is_empty() => {
            tracing::info!(adopted = ?adopted, "marked pre-existing complete delivery directories as complete");
        }
        Ok(_) => {}
        Err(err) => {
            tracing::error!(error = ?err, "failed to adopt pre-existing delivery directories; they stay invisible to schedule-reference until re-extracted");
        }
    }

    cif_check::report_generated(&config.storage_dir);

    // The delivery sources (`sources.rs`). With the bucket on, its own task
    // downloads into a landing folder that is the bucket lane's watch
    // directory; the lanes then run through the same cycles, in
    // SOURCE_PRECEDENCE order, so a delivery both sources carry in one
    // cycle is accepted from the preferred one.
    let sources_args = &config.sources;
    let multi = sources_args.bucket_source_enabled.then(|| {
        sources::MultiSource::register_metrics();
        sources::MultiSource::new(
            &config.storage_dir,
            sources_args.source_precedence,
            sources_args.disagreement_window_minutes,
        )
    });
    let mut lanes: Vec<LaneState> = Vec::new();
    if sources_args.sftp_source_enabled {
        lanes.push(LaneState::new(
            sources::SourceId::Sftp,
            config.watch_dir.clone(),
            config.stability_cycles,
        ));
    }
    if sources_args.bucket_source_enabled {
        let incoming = spawn_bucket_source(&config, &routing)?;
        // Objects land complete (renamed into place), so no stability wait.
        lanes.push(LaneState::new(sources::SourceId::Bucket, incoming, 1));
        lanes.sort_by_key(|lane| sources_args.source_precedence.rank(lane.source));
    }

    // `tokio::time::interval`'s first `tick()` fires immediately regardless
    // of missed-tick behavior, so every run -- including the very first --
    // scans right away with no special-cased bypass needed; subsequent
    // ticks are `poll_interval_secs` apart. See `scan_interval`'s own doc
    // comment for why it also sets `MissedTickBehavior::Delay`.
    let mut interval = scan_interval(config.poll_interval_secs);
    // From here SIGTERM stops the loop between files (`shutdown.rs`);
    // before it, SIGTERM's default action still stops a waiting pod at once.
    let shutdown = Shutdown::on_sigterm();

    loop {
        tokio::select! {
            biased;
            () = shutdown.requested() => break,
            _ = progress.idle(interval.tick()) => {}
        }

        // `check_times`/`final_check_time` no longer drive *when* a scan
        // happens (that's `poll_interval_secs` now) -- their one remaining
        // job is this severity gate: has today's last configured check
        // time (the day's final realistic chance per RSPS5046) already
        // passed? Compared directly against the current wall-clock time
        // rather than derived from "did the scheduler just wake for that
        // exact slot", since scanning is no longer tied to waking at
        // specific slots.
        let is_final_check_of_day = is_final_check_of_day(
            london_time_of_day(Utc::now()),
            final_check_time,
            window_start_time,
        );
        let cycle_start = Instant::now();

        run_lanes_once(
            &sink,
            &config,
            &routing,
            multi.as_ref(),
            &mut lanes,
            is_final_check_of_day,
            &shutdown,
        )
        .await;
        progress.beat();

        metrics::histogram!(ds_runtime::metrics::metric_name(
            "schedule_feed_scan_duration_seconds"
        ))
        .record(cycle_start.elapsed().as_secs_f64());
    }
    tracing::info!("schedule-ingest stopped between files on SIGTERM");
    Ok(())
}

/// One delivery source's process-lifetime pipeline state (what was a set
/// of locals when SFTP was the only source).
struct LaneState {
    source: sources::SourceId,
    watch_dir: PathBuf,
    stability_cycles: u32,
    tracker: StabilityTracker,
    known_stable: HashSet<String>,
    known_stray_files: HashSet<String>,
    last_ingested_mtime: Option<SystemTime>,
    pending_post: Option<ScheduleFeedIngestRequest>,
    rejected_mtime: Option<SystemTime>,
    corpus_state: corpus::CorpusState,
}

impl LaneState {
    fn new(source: sources::SourceId, watch_dir: PathBuf, stability_cycles: u32) -> Self {
        Self {
            source,
            watch_dir,
            stability_cycles,
            tracker: StabilityTracker::new(),
            known_stable: HashSet::new(),
            known_stray_files: HashSet::new(),
            last_ingested_mtime: None,
            pending_post: None,
            rejected_mtime: None,
            corpus_state: corpus::CorpusState::new(),
        }
    }
}

/// One poll interval over every lane, in order: the CIF scan cycle, then
/// (with CORPUS on) the CORPUS cycle. A lane's failure is logged and never
/// stops the next lane. Once `shutdown` is requested no further cycle
/// starts: the one running finishes its file, and this returns.
async fn run_lanes_once(
    sink: &impl IngestSink,
    config: &Config,
    routing: &Routing,
    multi: Option<&sources::MultiSource>,
    lanes: &mut [LaneState],
    is_final_check_of_day: bool,
    shutdown: &Shutdown,
) {
    let only_lane = lanes.len() == 1;
    for state in lanes {
        if shutdown.is_requested() {
            return;
        }
        let lane = Lane {
            ctx: sources::LaneCtx {
                source: state.source,
                multi,
            },
            watch_dir: &state.watch_dir,
            stability_cycles: state.stability_cycles,
        };
        // "Nothing delivered by the final check" is an error only for SFTP,
        // or the bucket when it is the only source: while the bucket is
        // being adopted alongside SFTP it may stay empty.
        let final_check =
            is_final_check_of_day && (only_lane || state.source == sources::SourceId::Sftp);
        if let Err(err) = run_scan_cycle(
            sink,
            config,
            routing,
            &lane,
            &mut state.tracker,
            &mut state.known_stable,
            &mut state.known_stray_files,
            &mut state.last_ingested_mtime,
            &mut state.pending_post,
            &mut state.rejected_mtime,
            final_check,
        )
        .await
        {
            tracing::error!(error = ?err, source = state.source.as_str(), "scan cycle failed unexpectedly; will retry next poll interval");
        }
        if shutdown.is_requested() {
            return;
        }
        if config.corpus.corpus_ingest_enabled
            && let Err(err) = corpus::run_corpus_cycle(
                sink,
                &lane,
                &config.storage_dir,
                &config.corpus,
                routing,
                &mut state.corpus_state,
            )
            .await
        {
            tracing::error!(error = ?err, source = state.source.as_str(), "CORPUS cycle failed unexpectedly; will retry next poll interval");
        }
    }
}

/// Starts the bucket source's own task (`bucket.rs`) and returns its
/// landing folder, the bucket lane's watch directory.
fn spawn_bucket_source(config: &Config, routing: &Routing) -> anyhow::Result<PathBuf> {
    let args = &config.sources.bucket;
    let credentials = || -> anyhow::Result<gcs::Credentials> {
        Ok(match args.credential()? {
            config::BucketCredential::Key(path) => gcs::Credentials::key(path),
            config::BucketCredential::ExternalAccount(path) => {
                gcs::Credentials::external_account(path)
            }
        })
    };
    let client = gcs::GcsClient::new(
        args.bucket_base_url.as_deref(),
        args.bucket_name.as_deref().unwrap_or_default(),
        credentials()?,
    )?;
    if args.bucket_audit_logs_ship {
        // The same reader credential, with its own token cache and task.
        let audit = gcs::GcsClient::new(
            args.bucket_base_url.as_deref(),
            args.bucket_audit_logs_bucket.as_deref().unwrap_or_default(),
            credentials()?,
        )?;
        let settings = bucket_audit::AuditSettings {
            poll_interval: Duration::from_secs(args.bucket_audit_logs_poll_interval_secs),
            max_backoff: Duration::from_secs(
                args.bucket_max_backoff_secs
                    .max(args.bucket_audit_logs_poll_interval_secs),
            ),
        };
        tokio::spawn(
            bucket_audit::AuditShipper::new(
                audit,
                settings,
                &config.storage_dir,
                std::sync::Arc::new(SystemTime::now),
            )
            .run(),
        );
    }
    let settings = bucket::BucketSettings {
        expected: FilePattern::parse(args.bucket_expected_keys.as_deref().unwrap_or_default())
            .map_err(|err| anyhow::anyhow!("BUCKET_EXPECTED_KEYS: {err}"))?,
        routing: routing.clone(),
        poll_interval: Duration::from_secs(args.bucket_poll_interval_secs),
        delete_min_age: Duration::from_secs(args.bucket_delete_min_age_secs),
        archive_keep: args.bucket_archive_keep,
        max_object_bytes: args.bucket_max_object_bytes,
        max_downloads_per_poll: args.bucket_max_downloads_per_poll,
        max_bytes_per_hour: args.bucket_max_download_bytes_per_hour,
        max_bytes_per_day: args.bucket_max_download_bytes_per_day,
        max_backoff: Duration::from_secs(args.bucket_max_backoff_secs),
        ignored: args.ignored_keys()?,
    };
    let dirs = bucket::BucketDirs::new(&config.storage_dir);
    let incoming = dirs.incoming.clone();
    let mut source = bucket::BucketSource::new(client, settings, dirs);
    if let Some(subscription) = args.pubsub_subscription() {
        // OBJECT_FINALIZE notifications wake a poll early; polling stays,
        // every reconcile interval while the subscription is healthy.
        let wake = bucket::Wake::new(pubsub::MIN_WAKE_GAP);
        let client = pubsub::PubSubClient::new(
            args.bucket_pubsub_base_url.as_deref(),
            subscription,
            credentials()?,
        )?;
        tokio::spawn(
            pubsub::Subscriber::new(
                client,
                args.bucket_name.as_deref().unwrap_or_default(),
                std::sync::Arc::clone(&wake),
                Duration::from_secs(args.bucket_max_backoff_secs),
            )
            .run(),
        );
        source = source.with_wake(
            wake,
            Duration::from_secs(args.bucket_pubsub_reconcile_interval_secs),
        );
    }
    tokio::spawn(source.run());
    Ok(incoming)
}

/// The CORPUS formats to route (`None` while CORPUS ingest is off), with
/// the CORPUS metrics registered and the configuration logged when on.
fn corpus_routing(args: &config::CorpusArgs) -> anyhow::Result<Option<pattern::CorpusRouting>> {
    if !args.corpus_ingest_enabled {
        return Ok(None);
    }
    let json = if args.corpus_json_enabled {
        Some(
            FilePattern::parse(&args.corpus_file_pattern)
                .map_err(|err| anyhow::anyhow!("CORPUS_FILE_PATTERN: {err}"))?,
        )
    } else {
        None
    };
    corpus::register_metrics();
    tracing::info!(
        json = args.corpus_json_enabled,
        json_pattern = %args.corpus_file_pattern,
        xml = args.corpus_xml_enabled,
        precedence = ?args.corpus_format_precedence,
        "CORPUS ingest enabled"
    );
    if !args.corpus_json_enabled && !args.corpus_xml_enabled {
        tracing::warn!(
            "CORPUS ingest is enabled with both formats off (CORPUS_JSON_ENABLED and CORPUS_XML_ENABLED); nothing will be loaded"
        );
    }
    Ok(Some(pattern::CorpusRouting {
        json,
        xml: args.corpus_xml_enabled,
    }))
}

/// One poll interval's worth of work: scan `watch_dir`, feed the snapshot
/// into the (process-lifetime) `StabilityTracker`, and if the newest `.zip`
/// candidate is stable and represents a new delivery (per its mtime --
/// see `delivery::classify_delivery`), extract it into `storage_dir` and
/// record it with `api`.
///
/// Returns `Err` only for genuinely unexpected failures (e.g. `watch_dir`
/// itself unreadable); every "not ready yet" / "already ingested" outcome
/// is handled internally via logging and an early `Ok(())`, so a single bad
/// cycle never crashes the process.
#[expect(
    clippy::cast_precision_loss,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "each argument is an independent input from the single caller; a struct would only wrap them; metric gauges take f64, and these counts and timestamps stay far below 2^52; long but linear; splitting it would scatter its shared state across helpers"
)]
async fn run_scan_cycle(
    sink: &impl IngestSink,
    config: &Config,
    routing: &Routing,
    lane: &Lane<'_>,
    tracker: &mut StabilityTracker,
    known_stable: &mut HashSet<String>,
    known_stray_files: &mut HashSet<String>,
    last_ingested_mtime: &mut Option<SystemTime>,
    pending_post: &mut Option<ScheduleFeedIngestRequest>,
    rejected_mtime: &mut Option<SystemTime>,
    is_final_check_of_day: bool,
) -> anyhow::Result<()> {
    // Retry a previously-extracted-but-not-yet-successfully-posted delivery
    // first. Its files already live under `storage_dir/<timestamp>/` (see
    // this function's tail below) -- this only retries the HTTP call, using
    // the exact sizes observed at extraction time, not a re-stat. If this
    // process restarts before a pending POST ever succeeds, that in-memory
    // pending record is lost too (same class of limitation as the mtime gap
    // documented in this module's doc comment) -- a real but narrow gap,
    // not silently pretended away.
    if let Some(pending) = pending_post.take() {
        match sink.record_feed_ingest(&pending).await {
            Ok(()) => {
                tracing::info!(
                    delivered_at = %pending.delivered_at,
                    "retried and succeeded posting a previously-failed ingest record"
                );
                lane.ctx.audit(
                    &pending.delivered_file(),
                    pending.delivered_at,
                    audit::Outcome::Accepted,
                    None,
                );
                lane.ctx.record(
                    sources::Kind::Cif,
                    &pending.delivered_file(),
                    pending.delivered_at,
                    sources::Settled::Accepted,
                );
                record_ingested(&config.storage_dir, &pending);
                *last_ingested_mtime = Some(SystemTime::from(pending.delivered_at));
                metrics::gauge!(ds_runtime::metrics::metric_name(
                    "schedule_feed_last_ingest_delivered_at_seconds"
                ))
                .set(pending.delivered_at.timestamp() as f64);
            }
            Err(err) => {
                queue_or_quarantine_failed_post(err, pending, pending_post, rejected_mtime, lane);
            }
        }
    }

    let snapshot = scan_incoming(lane.watch_dir)?;

    let just_stabilized = tracker.observe(&snapshot, lane.stability_cycles);
    known_stable.extend(just_stabilized);
    // Anything that vanished from the directory since the last snapshot, or
    // whose `(mtime, len)` changed (a new upload over the same name: the
    // zip is overwritten in place), is no longer "known stable" until the
    // tracker has seen its new state for `stability_cycles` polls again.
    known_stable.retain(|name| tracker.is_stable(name, lane.stability_cycles));

    let mut candidates = delivery::find_zip_candidates(&snapshot, routing);
    if candidates.len() > 1 {
        tracing::warn!(
            candidates = ?candidates.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(),
            "multiple .zip files present at once in watch_dir; using the most recently modified"
        );
    }
    let winner = candidates.pop();

    // Anything in `watch_dir` that isn't this cycle's winning zip candidate
    // is unrecognized -- a stray file that would otherwise sit there
    // completely silently (the exact gap that made the original
    // zip-vs-manifest mismatch this crate was built to fix so hard to
    // diagnose in production). Logged at `warn`, but only when the set of
    // stray names actually changes since the last cycle -- otherwise a
    // single leftover file would re-log every `poll_interval_secs` forever,
    // drowning out the signal.
    //
    // A CORPUS candidate is not stray while CORPUS ingest is on: it is
    // `corpus.rs`'s to handle (`routing.is_corpus` is false while it is off).
    let stray: HashSet<String> = snapshot
        .0
        .keys()
        .filter(|name| Some(name.as_str()) != winner.as_ref().map(|(name, _)| name.as_str()))
        .filter(|name| !routing.is_corpus(name))
        .cloned()
        .collect();
    if &stray != known_stray_files {
        if !stray.is_empty() {
            let mut names: Vec<&String> = stray.iter().collect();
            names.sort();
            tracing::warn!(files = ?names, "watch_dir contains file(s) not recognized as the current delivery candidate");
        }
        *known_stray_files = stray;
    }

    let Some((zip_filename, zip_mtime)) = winner else {
        if is_final_check_of_day {
            tracing::error!(
                "no .zip delivery observed in watch_dir by the day's final configured check time; likely a real delivery problem"
            );
        } else {
            tracing::debug!("no .zip file present in watch_dir yet");
        }
        return Ok(());
    };

    // After a restart nothing in memory says this zip was already handled;
    // `storage_dir` does (see `delivery::recognise_completed`). Recognising
    // it here, before the stability gate, means a restart neither waits
    // `stability_cycles` on a zip that finished uploading long ago (logging
    // it as a stalled upload past the final check time) nor posts it again.
    let zip_path = lane.watch_dir.join(&zip_filename);
    let mut extracted_before_restart = false;
    if *last_ingested_mtime != Some(zip_mtime)
        && *rejected_mtime != Some(zip_mtime)
        && pending_post.is_none()
    {
        let zip_bytes = snapshot.0.get(&zip_filename).map_or(0, |&(_, len)| len);
        match delivery::recognise_completed(&config.storage_dir, &zip_path, zip_mtime, zip_bytes) {
            Ok(Some(delivery::Recognised::Ingested(record))) => {
                tracing::info!(
                    zip = %zip_filename,
                    dir = %delivery::delivery_dir_name(zip_mtime),
                    sha256 = %record.zip_sha256,
                    "zip delivery was already extracted and posted before this process started; not waiting or posting again"
                );
                *last_ingested_mtime = Some(zip_mtime);
                metrics::gauge!(ds_runtime::metrics::metric_name(
                    "schedule_feed_last_ingest_delivered_at_seconds"
                ))
                .set(DateTime::<Utc>::from(zip_mtime).timestamp() as f64);
                return Ok(());
            }
            Ok(Some(delivery::Recognised::Extracted)) => {
                tracing::info!(
                    zip = %zip_filename,
                    dir = %delivery::delivery_dir_name(zip_mtime),
                    "zip delivery was already extracted before this process started but is not known to be posted; posting it without a stability wait"
                );
                extracted_before_restart = true;
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(error = ?err, zip = %zip_filename, "could not check whether the zip delivery was already completed; waiting for it to be stable");
            }
        }
    }

    if !extracted_before_restart && !known_stable.contains(&zip_filename) {
        if is_final_check_of_day {
            tracing::error!(
                zip = %zip_filename,
                "zip file present but still not stable by the day's final configured check time; may indicate a stalled or partial upload"
            );
        } else {
            tracing::info!(zip = %zip_filename, "zip file present but not yet stable");
        }
        return Ok(());
    }

    match delivery::classify_delivery(*last_ingested_mtime, zip_mtime) {
        DeliveryRelation::AlreadyIngested => {
            // Steady state for most of the day once today's delivery has
            // been ingested -- never escalated by `is_final_check_of_day`,
            // since "already done today" is the healthy outcome, not a
            // problem.
            tracing::info!(zip = %zip_filename, "zip delivery already ingested; heartbeat only");
            return Ok(());
        }
        DeliveryRelation::New => {}
    }

    // PL-5: this exact delivery was rejected as over the extraction caps
    // (or internally inconsistent). Its bytes cannot change without its
    // mtime changing, so it stays quarantined until a new upload replaces
    // it, instead of being re-read every cycle.
    if *rejected_mtime == Some(zip_mtime) {
        tracing::debug!(zip = %zip_filename, "zip delivery is quarantined; waiting for a new upload");
        return Ok(());
    }

    let delivered_at: DateTime<Utc> = DateTime::<Utc>::from(zip_mtime);
    // PL-13: this delivery's POST already failed and is queued for retry at
    // the top of every cycle -- a second, identical request is pointless.
    if pending_post
        .as_ref()
        .is_some_and(|pending| pending.delivered_at == delivered_at)
    {
        tracing::info!(zip = %zip_filename, "zip delivery already extracted; its api POST is pending retry");
        return Ok(());
    }

    let dir_name = delivery::delivery_dir_name(zip_mtime);

    // Provenance: the zip's SHA-256 as read now, through the one handle it
    // is extracted from below, so a newer version renamed over the name
    // meanwhile (the bucket lane's hand-off) is never extracted under this
    // one's hash and ledger entry. The handle must be the snapshot's
    // version (same mtime and size); a size different from the stable
    // snapshot's after hashing means a new upload has started; wait for it.
    let opened = std::fs::File::open(&zip_path).and_then(|file| {
        let metadata = file.metadata()?;
        Ok((file, metadata.modified()?, metadata.len()))
    });
    let zip_file = match opened {
        Ok((file, mtime, len))
            if mtime == zip_mtime
                && snapshot.0.get(&zip_filename).map(|&(_, l)| l) == Some(len) =>
        {
            file
        }
        Ok(_) => {
            tracing::info!(zip = %zip_filename, "zip delivery changed since the directory was scanned (a new upload?); retrying next cycle");
            return Ok(());
        }
        Err(err) => {
            tracing::error!(error = %err, zip = %zip_filename, "failed to read the zip delivery to hash it; retrying next cycle");
            return Ok(());
        }
    };
    let delivered = match audit::DeliveredFile::hash_reader(&zip_filename, &zip_file) {
        Ok(delivered) => delivered,
        Err(err) => {
            tracing::error!(error = %err, zip = %zip_filename, "failed to read the zip delivery to hash it; retrying next cycle");
            return Ok(());
        }
    };
    if snapshot.0.get(&zip_filename).map(|&(_, len)| len) != Some(delivered.bytes) {
        tracing::info!(zip = %zip_filename, "zip delivery changed while being hashed (a new upload?); retrying next cycle");
        return Ok(());
    }

    // Several sources (`sources.rs`): content the other source already
    // delivered is a duplicate, and different content within the window
    // is settled by SOURCE_PRECEDENCE. With SFTP alone this is skipped.
    let mut retire: Option<sources::Entry> = None;
    if let Some(multi) = lane.ctx.multi {
        match multi.judge(
            &lane
                .ctx
                .arrival(sources::Kind::Cif, &delivered, delivered_at),
        ) {
            sources::Verdict::Handled(entry) => {
                tracing::info!(zip = %zip_filename, outcome = ?entry.outcome, "zip delivery was already decided (delivery source ledger); nothing to do");
                *last_ingested_mtime = Some(zip_mtime);
                return Ok(());
            }
            verdict
            @ (sources::Verdict::Duplicate { .. } | sources::Verdict::Superseded { .. }) => {
                tracing::info!(zip = %zip_filename, source = lane.ctx.source.as_str(), verdict = ?verdict, "zip delivery not ingested: the other delivery source settled it");
                lane.ctx
                    .settle_unloaded(sources::Kind::Cif, &delivered, delivered_at, &verdict);
                *last_ingested_mtime = Some(zip_mtime);
                return Ok(());
            }
            sources::Verdict::Proceed { disagrees_with } => {
                // The lower-ranked copy, if it was accepted and would
                // otherwise stay the newest delivery directory.
                retire = disagrees_with.filter(|loser| {
                    loser.outcome == sources::Settled::Accepted
                        && loser.arrival.delivered_at.timestamp() >= delivered_at.timestamp()
                });
            }
        }
    }
    // A loser in this very second's directory must go before extraction,
    // or the winner would find the loser's directory already complete.
    if let Some(loser) =
        retire.take_if(|loser| loser.arrival.delivered_at.timestamp() == delivered_at.timestamp())
    {
        delivery::retire_delivery(&config.storage_dir, &loser.arrival);
    }

    // PL-6/PL-13: atomic (temp dir, fsync, marker, rename), and a no-op for
    // a delivery that is already complete on disk.
    let limits = delivery::ExtractLimits {
        max_total_bytes: config.max_extracted_bytes,
        max_entries: config.max_zip_entries,
    };
    // The CIF content checks (`cif_check.rs`): run on the extracted files
    // before the delivery is marked complete, against the last accepted
    // delivery; a failure quarantines it like an over-cap zip.
    let checks = config.cif_checks.checks();
    let mut old_extract = false;
    let check = |extracted: &std::path::Path| -> anyhow::Result<()> {
        let stats = cif_check::inspect(extracted)?;
        let previous = cif_check::previous_stats(&config.storage_dir, &dir_name);
        let age = cif_check::check(&stats, previous.as_ref(), delivered_at, &checks)?;
        if let cif_check::Age::Old(days) = age {
            tracing::warn!(
                zip = %zip_filename,
                generated = %stats.generated,
                days,
                "accepting an old CIF extract: it is no older than the last accepted one, but the supplier has sent nothing newer"
            );
            old_extract = true;
        }
        tracing::info!(
            zip = %zip_filename,
            generated = %stats.generated,
            sequence = ?stats.sequence,
            schedules = stats.schedules,
            tiplocs = stats.tiplocs,
            previous_schedules = ?previous.as_ref().map(|p| p.schedules),
            "CIF delivery passed its checks"
        );
        cif_check::write_stats(extracted, &stats)
    };
    let extracted = match delivery::ensure_extracted_from(
        &zip_file,
        &zip_path,
        &config.storage_dir,
        &dir_name,
        limits,
        check,
    ) {
        Ok((extracted, how)) => {
            tracing::info!(zip = %zip_filename, dir = %dir_name, outcome = ?how, sha256 = %delivered.sha256, "delivery directory complete");
            if old_extract {
                metrics::counter!(ds_runtime::metrics::metric_name(OLD_EXTRACT_METRIC))
                    .increment(1);
            }
            // The winner of a disagreement is now visible: retire the
            // loser's newer directory, so schedule-reference publishes the
            // winner.
            if let Some(loser) = &retire {
                delivery::retire_delivery(&config.storage_dir, &loser.arrival);
            }
            cif_check::report_generated(&config.storage_dir);
            extracted
        }
        Err(err) if delivery::is_rejected(&err) => {
            let for_now = delivery::is_rejected_for_now(&err);
            tracing::error!(error = %err, zip = %zip_filename, checked_again_after_restart = for_now, "quarantining a zip delivery; waiting for a new upload");
            lane.ctx.audit(
                &delivered,
                delivered_at,
                audit::Outcome::Quarantined,
                Some(&err.to_string()),
            );
            lane.ctx.record(
                sources::Kind::Cif,
                &delivered,
                delivered_at,
                if for_now {
                    sources::Settled::QuarantinedForNow
                } else {
                    sources::Settled::Quarantined
                },
            );
            metrics::counter!(ds_runtime::metrics::metric_name(ZIP_REJECTED_METRIC)).increment(1);
            *rejected_mtime = Some(zip_mtime);
            return Ok(());
        }
        Err(err) => {
            tracing::error!(error = ?err, zip = %zip_filename, "failed to extract a stable zip delivery; retrying next cycle");
            return Ok(());
        }
    };

    let files = extracted
        .into_iter()
        .map(|file| ScheduleFeedFile {
            name: file.name,
            bytes: file.bytes,
            sha256: file.sha256,
        })
        .collect();

    let request = ScheduleFeedIngestRequest {
        delivered_at,
        ingested_at: Utc::now(),
        files,
        source_file: delivered.name.clone(),
        source_bytes: delivered.bytes,
        source_sha256: delivered.sha256.clone(),
        delivery_source: lane.ctx.source.as_str(),
    };

    match sink.record_feed_ingest(&request).await {
        Ok(()) => {
            tracing::info!(
                delivered_at = %delivered_at,
                dir = %dir_name,
                "schedule feed delivery extracted to storage and posted to api"
            );
            lane.ctx
                .audit(&delivered, delivered_at, audit::Outcome::Accepted, None);
            lane.ctx.record(
                sources::Kind::Cif,
                &delivered,
                delivered_at,
                sources::Settled::Accepted,
            );
            record_ingested(&config.storage_dir, &request);
            *last_ingested_mtime = Some(zip_mtime);
            metrics::gauge!(ds_runtime::metrics::metric_name(
                "schedule_feed_last_ingest_delivered_at_seconds"
            ))
            .set(delivered_at.timestamp() as f64);
        }
        Err(err) => {
            // The files stay in `storage_dir/<timestamp>/` -- this is a
            // locally-verified-complete delivery; a failed POST is a
            // record-keeping problem to retry, not a reason to remove the
            // extracted files. See `pending_post` handling at the top of
            // this function.
            queue_or_quarantine_failed_post(err, request, pending_post, rejected_mtime, lane);
        }
    }

    if let Err(err) = prune_old_deliveries(&config.storage_dir, config.retention_keep_deliveries) {
        tracing::error!(error = ?err, "retention pruning failed");
    }

    Ok(())
}

/// Notes in the delivery's directory that api accepted it
/// (`delivery::INGESTED_RECORD`), so a restarted process recognises the zip
/// at once. Best effort: without it a restart only costs one redundant,
/// deduplicated POST.
fn record_ingested(storage_dir: &std::path::Path, request: &ScheduleFeedIngestRequest) {
    let zip_mtime = SystemTime::from(request.delivered_at);
    let dir_name = delivery::delivery_dir_name(zip_mtime);
    let record = delivery::IngestedRecord {
        zip_name: request.source_file.clone(),
        zip_bytes: request.source_bytes,
        zip_mtime,
        zip_sha256: request.source_sha256.clone(),
    };
    if let Err(err) = delivery::write_ingested_record(storage_dir, &dir_name, &record) {
        tracing::warn!(error = ?err, dir = %dir_name, "failed to record the accepted delivery; a restart will post it once more");
    }
}

/// Counts deliveries accepted although their extract is old
/// ([`cif_check::Age::Old`]): one a delivery while the supplier pauses.
const OLD_EXTRACT_METRIC: &str = "schedule_feed_old_extract_accepted_total";

/// Counts zip deliveries quarantined by the PL-5 extraction caps; the
/// chart's `DistantSignalScheduleFeedZipRejected` alert reads it.
const ZIP_REJECTED_METRIC: &str = "schedule_feed_zip_rejected_total";

/// Counts delivery records refused as data errors; the chart's
/// `DistantSignalScheduleFeedIngestRejected` alert reads it.
const INGEST_REJECTED_METRIC: &str = "schedule_feed_ingest_rejected_total";

/// What to do with a delivery record whose write failed (N-2, the R-083
/// classification schedule-reference already uses): a transient failure
/// (Postgres down, a timeout) is queued and retried every cycle; a data
/// rejection (the record's checks, a class 22/23 SQLSTATE: [`SinkError`])
/// would be refused the same way every time, so the delivery is
/// quarantined like a rejected zip until a new upload replaces it, and
/// counted for the alert.
fn queue_or_quarantine_failed_post(
    err: SinkError,
    request: ScheduleFeedIngestRequest,
    pending_post: &mut Option<ScheduleFeedIngestRequest>,
    rejected_mtime: &mut Option<SystemTime>,
    lane: &Lane<'_>,
) {
    match err {
        SinkError::Rejected(err) => {
            tracing::error!(
                error = ?err,
                delivered_at = %request.delivered_at,
                "this delivery's ingest record was refused; NOT retrying it, \
                 waiting for a new upload"
            );
            lane.ctx.audit(
                &request.delivered_file(),
                request.delivered_at,
                audit::Outcome::RejectedByApi,
                Some(&format!("{err:#}")),
            );
            lane.ctx.record(
                sources::Kind::Cif,
                &request.delivered_file(),
                request.delivered_at,
                sources::Settled::Quarantined,
            );
            metrics::counter!(ds_runtime::metrics::metric_name(INGEST_REJECTED_METRIC))
                .increment(1);
            *rejected_mtime = Some(SystemTime::from(request.delivered_at));
            *pending_post = None;
        }
        SinkError::Transient(err) => {
            tracing::error!(
                error = ?err,
                delivered_at = %request.delivered_at,
                "files extracted to storage but recording the delivery failed; will retry next cycle"
            );
            *pending_post = Some(request);
        }
    }
}

/// One delivery's record, field for field the JSON the retired api route
/// took (`ds_store::schedule::ScheduleFeedIngestRequest`, which
/// `sink::DbSink` converts it to).
///
/// `delivered_at` is the delivery's *own* mtime (converted to UTC) -- the
/// real identity of "which delivery is this", the table's primary key.
/// `ingested_at` is when this process actually processed it, kept only as
/// separate observability data (see the migration/query
/// changes for why `delivered_at`, not `ingested_at`, now backs freshness).
///
/// `source_*` are the delivered zip's own name, size and SHA-256 (see
/// `audit.rs`), stored with the record (migration
/// `20261001150000_schedule_feed_delivery_sha256.sql`), and
/// `delivery_source` the lane it came through (`sftp` or `bucket`,
/// `20261021090500_schedule_delivery_source.sql`).
#[derive(Debug, Clone, Serialize)]
struct ScheduleFeedIngestRequest {
    delivered_at: DateTime<Utc>,
    ingested_at: DateTime<Utc>,
    files: Vec<ScheduleFeedFile>,
    source_file: String,
    source_bytes: u64,
    source_sha256: String,
    delivery_source: &'static str,
}

impl ScheduleFeedIngestRequest {
    /// The delivered zip, for its audit line.
    fn delivered_file(&self) -> audit::DeliveredFile {
        audit::DeliveredFile {
            name: self.source_file.clone(),
            bytes: self.source_bytes,
            sha256: self.source_sha256.clone(),
        }
    }
}

/// One extracted file; `sha256` is absent for a delivery re-posted from a
/// completion marker written before the hashes existed.
#[derive(Debug, Clone, Serialize)]
struct ScheduleFeedFile {
    name: String,
    bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}

/// Parses `check_times` (comma-separated `HH:MM`) into an ordered (as
/// configured, NOT sorted) list of [`NaiveTime`]s. Errors on an empty list
/// or a malformed entry.
fn parse_check_times(raw: &str) -> anyhow::Result<Vec<NaiveTime>> {
    let times: Vec<NaiveTime> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            NaiveTime::parse_from_str(s, "%H:%M")
                .map_err(|error| anyhow::anyhow!("invalid check time {s:?}: {error}"))
        })
        .collect::<Result<_, _>>()?;

    if times.is_empty() {
        anyhow::bail!("check_times must list at least one HH:MM time");
    }

    Ok(times)
}

/// The Europe/London wall-clock time of day at `at`.
fn london_time_of_day(at: DateTime<Utc>) -> NaiveTime {
    common::zone::london_time(at)
}

/// Whether `now` (a Europe/London wall-clock time-of-day) falls in the gap
/// between today's final configured `check_times` fallback
/// (`final_check_time`, `16:00` by default) and the next overnight
/// production window reopening (`window_start_time`, the *first* configured
/// entry, `22:00` by default) -- i.e. whether RSPS5046's production window
/// has fully closed for today with no new window yet open.
///
/// This is the one remaining behavioral role `check_times` plays now that
/// scanning itself runs on a fixed `poll_interval_secs` cadence rather than
/// sleeping until specific slots (see `main`'s loop): gating whether "we're
/// past today's realistic delivery window and still haven't seen a new
/// stable zip" logs at `error` (loud -- the window has closed, this is
/// likely a real problem) or `info`/`debug` (quiet -- still within an
/// expected window, try again next poll) severity. Deliberately **not**
/// applied to the "already ingested today" steady state (see
/// `run_scan_cycle`'s `DeliveryRelation::AlreadyIngested` arm) -- that's the
/// healthy outcome for most of the day after a successful ingest, not a
/// problem `is_final_check_of_day` should ever escalate.
///
/// **Deliberately bounded, not `now >= final_check_time` unbounded to
/// midnight** -- an earlier version of this function compared only against
/// `final_check_time`, which stayed `true` from `16:00` all the way through
/// `23:59:59`, including the `22:00`-`23:59` stretch when a brand new
/// delivery is normally still uploading/stabilizing. That version would have
/// logged `error` every poll cycle during completely normal, expected
/// in-progress delivery -- a real regression from the old design's single
/// once-a-day check right at the `16:00` slot, not just a style change.
/// Bounding the window to `[final_check_time, window_start_time)` restores
/// that "only loud once the fallback has passed AND no new window has
/// opened" intent. Handles the case where the gap wraps past midnight (not
/// true for the current default, where `16:00 < 22:00` same-day, but kept
/// correct for any operator-configured `check_times` shape).
fn is_final_check_of_day(
    now: NaiveTime,
    final_check_time: NaiveTime,
    window_start_time: NaiveTime,
) -> bool {
    if final_check_time <= window_start_time {
        now >= final_check_time && now < window_start_time
    } else {
        now >= final_check_time || now < window_start_time
    }
}

/// Keeps only the `keep` most-recent (by directory-name string, which sorts
/// lexicographically == chronologically -- see `delivery::delivery_dir_name`)
/// immediate subdirectories of `storage_dir` whose name matches
/// [`delivery::is_delivery_dir_name`]; removes the rest via
/// `std::fs::remove_dir_all`. Non-matching subdirectory names (and any
/// plain files directly in `storage_dir`) are left untouched -- they aren't
/// this function's concern, and it never guesses about them.
///
/// Renamed from the old `prune_old_sequences` -- there is no sequence
/// number any more, just delivery timestamps.
fn prune_old_deliveries(storage_dir: &std::path::Path, keep: u32) -> anyhow::Result<()> {
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();

    // Same "not-yet-existing is empty, not an error" reasoning as
    // `scan::scan_incoming` -- storage_dir defaults to the raw volume mount
    // point, which normally exists once mounted, but nothing guarantees
    // that in every deployment shape, and there is genuinely nothing to
    // prune if it doesn't.
    let read_dir = match std::fs::read_dir(storage_dir) {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    for entry in read_dir {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if delivery::is_delivery_dir_name(&name) {
            dirs.push((name, entry.path()));
        }
    }

    dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let keep = keep as usize;
    if dirs.len() > keep {
        let remove_count = dirs.len() - keep;
        for (name, path) in &dirs[..remove_count] {
            tracing::info!(dir = name, path = ?path, "pruning old schedule feed delivery directory");
            std::fs::remove_dir_all(path)?;
        }
    }

    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::format_collect,
    reason = "test code: test string building is not hot"
)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::sink::tests::{Answer, FakeSink};

    /// The final-check gate reads London's clock, not UTC's, across both
    /// clock changes of 2025 and 2026. Expectations are from the IANA rules
    /// (python zoneinfo).
    #[test]
    fn the_final_check_reads_the_london_time_of_day() {
        #[rustfmt::skip]
        let cases = [
            ("2025-03-29T22:59:59Z", "22:59:59"),
            ("2025-03-30T00:59:59Z", "00:59:59"),
            ("2025-03-30T01:00:00Z", "02:00:00"),
            ("2025-03-30T12:00:00Z", "13:00:00"),
            ("2025-06-30T22:59:59Z", "23:59:59"),
            ("2025-06-30T23:00:00Z", "00:00:00"),
            ("2025-10-25T23:30:00Z", "00:30:00"),
            ("2025-10-26T00:59:59Z", "01:59:59"),
            ("2025-10-26T01:00:00Z", "01:00:00"),
            ("2025-10-26T01:30:00Z", "01:30:00"),
            ("2026-01-15T00:00:00Z", "00:00:00"),
            ("2026-03-29T00:59:59Z", "00:59:59"),
            ("2026-03-29T01:00:00Z", "02:00:00"),
            ("2026-10-25T00:30:00Z", "01:30:00"),
            ("2026-10-25T01:00:00Z", "01:00:00"),
        ];
        for (instant, london) in cases {
            let at: DateTime<Utc> = instant.parse().unwrap();
            assert_eq!(
                london_time_of_day(at),
                london.parse::<NaiveTime>().unwrap(),
                "London time at {instant}"
            );
        }
    }

    /// Regression for the "L1 -- `MissedTickBehavior::Burst` still default"
    /// finding: this scan loop's own interval must opt into `Delay`, not
    /// leave `Burst` as the default, so an overrun cycle doesn't fire a
    /// burst of back-to-back catch-up scans.
    #[tokio::test]
    async fn scan_interval_defaults_to_delay_not_burst_on_a_missed_tick() {
        let interval = scan_interval(60);
        assert_eq!(
            interval.missed_tick_behavior(),
            tokio::time::MissedTickBehavior::Delay
        );
    }

    #[test]
    fn parse_check_times_parses_and_preserves_configured_order() {
        let times = parse_check_times("22:00, 23:30 ,16:00").unwrap();
        assert_eq!(
            times,
            vec![
                NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
                NaiveTime::from_hms_opt(23, 30, 0).unwrap(),
                NaiveTime::from_hms_opt(16, 0, 0).unwrap(),
            ]
        );
    }

    #[test]
    fn parse_check_times_rejects_empty_and_malformed_entries() {
        assert!(parse_check_times("").is_err());
        assert!(parse_check_times("not-a-time").is_err());
    }

    #[test]
    fn is_final_check_of_day_false_before_the_final_time() {
        let final_check_time = NaiveTime::from_hms_opt(16, 0, 0).unwrap();
        let window_start_time = NaiveTime::from_hms_opt(22, 0, 0).unwrap();
        assert!(!is_final_check_of_day(
            NaiveTime::from_hms_opt(15, 59, 59).unwrap(),
            final_check_time,
            window_start_time
        ));
        assert!(!is_final_check_of_day(
            NaiveTime::from_hms_opt(0, 30, 0).unwrap(),
            final_check_time,
            window_start_time
        ));
    }

    #[test]
    fn is_final_check_of_day_true_only_in_the_gap_after_the_final_time_and_before_the_next_window()
    {
        let final_check_time = NaiveTime::from_hms_opt(16, 0, 0).unwrap();
        let window_start_time = NaiveTime::from_hms_opt(22, 0, 0).unwrap();
        assert!(is_final_check_of_day(
            final_check_time,
            final_check_time,
            window_start_time
        ));
        assert!(is_final_check_of_day(
            NaiveTime::from_hms_opt(21, 59, 59).unwrap(),
            final_check_time,
            window_start_time
        ));
    }

    #[test]
    fn is_final_check_of_day_false_once_the_next_window_has_reopened() {
        let final_check_time = NaiveTime::from_hms_opt(16, 0, 0).unwrap();
        let window_start_time = NaiveTime::from_hms_opt(22, 0, 0).unwrap();
        assert!(!is_final_check_of_day(
            window_start_time,
            final_check_time,
            window_start_time
        ));
        assert!(!is_final_check_of_day(
            NaiveTime::from_hms_opt(23, 59, 59).unwrap(),
            final_check_time,
            window_start_time
        ));
    }

    #[test]
    fn is_final_check_of_day_handles_a_gap_that_wraps_past_midnight() {
        let final_check_time = NaiveTime::from_hms_opt(23, 0, 0).unwrap();
        let window_start_time = NaiveTime::from_hms_opt(6, 0, 0).unwrap();
        assert!(is_final_check_of_day(
            NaiveTime::from_hms_opt(23, 30, 0).unwrap(),
            final_check_time,
            window_start_time
        ));
        assert!(is_final_check_of_day(
            NaiveTime::from_hms_opt(1, 0, 0).unwrap(),
            final_check_time,
            window_start_time
        ));
        assert!(!is_final_check_of_day(
            NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
            final_check_time,
            window_start_time
        ));
    }

    #[test]
    fn prune_keeps_only_the_n_most_recent_delivery_dirs() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "20260901T090000Z",
            "20260902T090000Z",
            "20260903T090000Z",
            "not-a-delivery-dir",
            "942",
        ] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        std::fs::write(dir.path().join("stray.txt"), b"x").unwrap();

        prune_old_deliveries(dir.path(), 2).unwrap();

        let mut remaining: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        remaining.sort();

        assert_eq!(
            remaining,
            vec![
                "20260902T090000Z".to_string(),
                "20260903T090000Z".to_string(),
                "942".to_string(),
                "not-a-delivery-dir".to_string(),
                "stray.txt".to_string(),
            ]
        );
    }

    #[test]
    fn prune_on_nonexistent_storage_dir_is_a_noop_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist-yet");
        prune_old_deliveries(&missing, 2).unwrap();
    }

    #[test]
    fn prune_is_a_noop_when_at_or_under_the_keep_count() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["20260901T090000Z", "20260902T090000Z"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }

        prune_old_deliveries(dir.path(), 2).unwrap();

        let mut remaining: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        remaining.sort();

        assert_eq!(
            remaining,
            vec![
                "20260901T090000Z".to_string(),
                "20260902T090000Z".to_string()
            ]
        );
    }

    /// End-to-end-ish integration test through `run_scan_cycle` itself,
    /// using a real zip fixture built via `delivery::build_test_zip` --
    /// covers zip detection, stability, mtime-dedup, and extraction all
    /// wired together the way `main`'s loop actually calls them (the sink
    /// answers every write as if Postgres were down, so the delivery is
    /// left in `pending_post`, which is exactly what this test asserts).
    #[tokio::test]
    async fn a_stable_new_zip_is_extracted_into_a_timestamp_named_directory() {
        let watch_dir = tempfile::tempdir().unwrap();
        let storage_dir = tempfile::tempdir().unwrap();

        let bytes = real_zip();
        std::fs::write(watch_dir.path().join("timetable_full.zip"), &bytes).unwrap();

        let config = test_config(watch_dir.path(), storage_dir.path());
        let sink = unreachable_sink();

        let mut tracker = StabilityTracker::new();
        let mut known_stable = HashSet::new();
        let mut known_stray_files = HashSet::new();
        let mut last_ingested_mtime = None;
        let mut pending_post = None;
        let mut rejected_mtime = None;

        // stability_cycles = 2 by default in test_config -- two identical
        // cycles reach stability.
        for _ in 0..2 {
            run_scan_cycle(
                &sink,
                &config,
                &Routing::defaults(),
                &Lane::sftp_only(&config),
                &mut tracker,
                &mut known_stable,
                &mut known_stray_files,
                &mut last_ingested_mtime,
                &mut pending_post,
                &mut rejected_mtime,
                false,
            )
            .await
            .unwrap();
        }

        // The write fails (Postgres "down"), so the delivery
        // is tracked as pending rather than advancing last_ingested_mtime
        // -- but the files must already be extracted to storage_dir at
        // this point (extraction happens before the write).
        assert!(pending_post.is_some());

        let entries: Vec<String> = std::fs::read_dir(storage_dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries.len(), 1);
        assert!(delivery::is_delivery_dir_name(&entries[0]));

        let delivery_dir = storage_dir.path().join(&entries[0]);
        assert_eq!(
            std::fs::read_to_string(delivery_dir.join("RJTTF975MCA.txt")).unwrap(),
            cif_check::tests::MCA
        );
        assert_eq!(
            std::fs::read_to_string(delivery_dir.join("RJTTF975MSN.txt")).unwrap(),
            cif_check::tests::delivery_files(Some(&today()))[1].1
        );
    }

    /// The CIF guard end to end: CORPUS-named files that land after the CIF
    /// zip (a zip of the extract, the JSON extract, the SMART `.csv.gz`)
    /// are never extracted as the timetable; the CIF zip still is.
    #[tokio::test]
    async fn newer_corpus_named_files_never_displace_the_cif_zip() {
        let watch_dir = tempfile::tempdir().unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let cif = real_zip();
        std::fs::write(watch_dir.path().join("timetable_full.zip"), &cif).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let corpus_zip = delivery::build_test_zip(&[("CORPUSExtract.json", b"{}")]);
        std::fs::write(watch_dir.path().join("CORPUSExtract.zip"), &corpus_zip).unwrap();
        std::fs::write(watch_dir.path().join("CORPUSExtract.json.gz"), b"gz").unwrap();
        std::fs::write(watch_dir.path().join("CORPUSExtract.csv.gz"), b"gz").unwrap();

        let config = test_config(watch_dir.path(), storage_dir.path());
        let sink = unreachable_sink();
        let mut tracker = StabilityTracker::new();
        let mut known_stable = HashSet::new();
        let mut known_stray_files = HashSet::new();
        let mut last_ingested_mtime = None;
        let mut pending_post = None;
        let mut rejected_mtime = None;
        for _ in 0..2 {
            run_scan_cycle(
                &sink,
                &config,
                &Routing::defaults(),
                &Lane::sftp_only(&config),
                &mut tracker,
                &mut known_stable,
                &mut known_stray_files,
                &mut last_ingested_mtime,
                &mut pending_post,
                &mut rejected_mtime,
                false,
            )
            .await
            .unwrap();
        }

        let dirs: Vec<_> = std::fs::read_dir(storage_dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(dirs.len(), 1);
        assert_eq!(
            std::fs::read_to_string(dirs[0].join("RJTTF975MCA.txt")).unwrap(),
            cif_check::tests::MCA
        );
        assert!(!dirs[0].join("CORPUSExtract.json").exists());
        let mut stray: Vec<&str> = known_stray_files.iter().map(String::as_str).collect();
        stray.sort_unstable();
        assert_eq!(
            stray,
            [
                "CORPUSExtract.csv.gz",
                "CORPUSExtract.json.gz",
                "CORPUSExtract.zip"
            ]
        );
    }

    /// PL-5: a zip over the extraction caps is quarantined: nothing is
    /// written to `storage_dir`, no POST is queued, and later cycles do not
    /// try it again until a new upload (a new mtime) replaces it.
    #[tokio::test]
    async fn an_oversized_zip_is_quarantined_not_retried_every_cycle() {
        let watch_dir = tempfile::tempdir().unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let bytes = real_zip();
        let zip_path = watch_dir.path().join("timetable_full.zip");
        std::fs::write(&zip_path, &bytes).unwrap();

        let mut config = test_config(watch_dir.path(), storage_dir.path());
        config.max_extracted_bytes = 12;
        let sink = unreachable_sink();
        let mut tracker = StabilityTracker::new();
        let mut known_stable = HashSet::new();
        let mut known_stray_files = HashSet::new();
        let mut last_ingested_mtime = None;
        let mut pending_post = None;
        let mut rejected_mtime = None;

        for _ in 0..4 {
            run_scan_cycle(
                &sink,
                &config,
                &Routing::defaults(),
                &Lane::sftp_only(&config),
                &mut tracker,
                &mut known_stable,
                &mut known_stray_files,
                &mut last_ingested_mtime,
                &mut pending_post,
                &mut rejected_mtime,
                false,
            )
            .await
            .unwrap();
        }
        let zip_mtime = std::fs::metadata(&zip_path).unwrap().modified().unwrap();
        assert_eq!(rejected_mtime, Some(zip_mtime));
        assert!(pending_post.is_none());
        let names: Vec<String> = std::fs::read_dir(storage_dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [format!(
                ".rejected-{}",
                delivery::delivery_dir_name(zip_mtime)
            )],
            "nothing extracted, and no scratch directory left behind; only the rejection record"
        );
    }

    /// PL-13: while the write keeps failing, later cycles neither
    /// extract the zip again nor send a second copy of the request -- the
    /// queued retry is the only POST.
    #[tokio::test]
    async fn a_failing_post_does_not_re_extract_the_delivery_every_cycle() {
        let watch_dir = tempfile::tempdir().unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let bytes = real_zip();
        std::fs::write(watch_dir.path().join("timetable_full.zip"), &bytes).unwrap();

        let config = test_config(watch_dir.path(), storage_dir.path());
        let sink = unreachable_sink();
        let mut tracker = StabilityTracker::new();
        let mut known_stable = HashSet::new();
        let mut known_stray_files = HashSet::new();
        let mut last_ingested_mtime = None;
        let mut pending_post = None;
        let mut rejected_mtime = None;

        let mut marker_stamp = None;
        for cycle in 0..6 {
            run_scan_cycle(
                &sink,
                &config,
                &Routing::defaults(),
                &Lane::sftp_only(&config),
                &mut tracker,
                &mut known_stable,
                &mut known_stray_files,
                &mut last_ingested_mtime,
                &mut pending_post,
                &mut rejected_mtime,
                false,
            )
            .await
            .unwrap();
            let dirs: Vec<_> = std::fs::read_dir(storage_dir.path())
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            if cycle == 1 {
                // First extraction (stability_cycles = 2): mark the file so a
                // re-extraction would be visible.
                assert_eq!(dirs.len(), 1);
                std::fs::write(dirs[0].join("RJTTF975MCA.txt"), b"sentinel").unwrap();
                marker_stamp = Some(
                    std::fs::metadata(dirs[0].join(common::schedule_delivery::COMPLETE_MARKER))
                        .unwrap()
                        .modified()
                        .unwrap(),
                );
            }
        }

        assert!(pending_post.is_some(), "the POST is still queued for retry");
        assert_eq!(last_ingested_mtime, None);
        let dirs: Vec<_> = std::fs::read_dir(storage_dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(dirs.len(), 1, "no scratch directories left behind");
        assert_eq!(
            std::fs::read_to_string(dirs[0].join("RJTTF975MCA.txt")).unwrap(),
            "sentinel",
            "the delivery was not extracted again"
        );
        assert_eq!(
            std::fs::metadata(dirs[0].join(common::schedule_delivery::COMPLETE_MARKER))
                .unwrap()
                .modified()
                .unwrap(),
            marker_stamp.unwrap()
        );
    }

    pub(crate) fn test_config(
        watch_dir: &std::path::Path,
        storage_dir: &std::path::Path,
    ) -> Config {
        Config {
            watch_dir: watch_dir.to_path_buf(),
            storage_dir: storage_dir.to_path_buf(),
            cif_file_pattern: config::DEFAULT_CIF_FILE_PATTERN.to_string(),
            cif_exclude_pattern: config::DEFAULT_CIF_EXCLUDE_PATTERN.to_string(),
            corpus: config::CorpusArgs {
                corpus_ingest_enabled: false,
                corpus_file_pattern: config::DEFAULT_CORPUS_FILE_PATTERN.to_string(),
                corpus_max_decompressed_bytes: 256 * 1024 * 1024,
                corpus_min_rows: 1,
                corpus_retention_keep: 3,
                corpus_json_enabled: true,
                corpus_xml_enabled: true,
                corpus_xml_min_rows: 1,
                corpus_format_precedence: config::FormatPrecedence::Json,
                corpus_preferred_grace_days: 35,
                corpus_compare_formats: true,
            },
            check_times: "22:00,16:00".to_string(),
            poll_interval_secs: 120,
            retention_keep_deliveries: 2,
            max_extracted_bytes: 4 * 1024 * 1024 * 1024,
            max_zip_entries: 64,
            // The real-shaped fixture has 2 schedules: everything but the
            // minimum is at its default.
            cif_checks: config::CifCheckArgs {
                cif_max_generated_age_days: 3,
                cif_min_schedules: 1,
                cif_max_record_drop_percent: 20,
            },
            stability_cycles: 2,
            // Unused: the tests pass their own sink.
            database_url: ds_runtime::secret::Secret::new("postgres://unused@127.0.0.1:1/none"),
            metrics_port: 0,
            metrics: ds_runtime::service_args::MetricsArgs {
                metrics_enabled: false,
            },
            health: ds_runtime::service_args::HealthArgs {
                health_bind_url: "127.0.0.1:0".to_string(),
                progress_stall_secs: 1800,
            },
            sources: config::SourceArgs::sftp_only(),
        }
    }

    /// N-2: a data rejection quarantines the delivery (not queued), and
    /// later cycles neither write it again nor re-extract it. A transient
    /// failure stays queued for retry.
    #[tokio::test]
    async fn a_rejected_ingest_record_is_not_retried_every_cycle() {
        for (answer, rejected) in [(Answer::Reject, true), (Answer::Transient, false)] {
            let watch_dir = tempfile::tempdir().unwrap();
            let storage_dir = tempfile::tempdir().unwrap();
            let bytes = real_zip();
            std::fs::write(watch_dir.path().join("timetable_full.zip"), &bytes).unwrap();

            let config = test_config(watch_dir.path(), storage_dir.path());
            let sink = FakeSink::new(answer);
            let mut tracker = StabilityTracker::new();
            let mut known_stable = HashSet::new();
            let mut known_stray_files = HashSet::new();
            let mut last_ingested_mtime = None;
            let mut pending_post = None;
            let mut rejected_mtime = None;

            for _ in 0..5 {
                run_scan_cycle(
                    &sink,
                    &config,
                    &Routing::defaults(),
                    &Lane::sftp_only(&config),
                    &mut tracker,
                    &mut known_stable,
                    &mut known_stray_files,
                    &mut last_ingested_mtime,
                    &mut pending_post,
                    &mut rejected_mtime,
                    false,
                )
                .await
                .unwrap();
            }

            let writes = sink.feed_records().len();
            assert_eq!(last_ingested_mtime, None, "{answer:?}");
            if rejected {
                assert_eq!(writes, 1, "a rejection is sent once, never retried");
                assert!(pending_post.is_none());
                assert!(rejected_mtime.is_some(), "the delivery is quarantined");
            } else {
                // Stable on cycle 2, then one queued retry per cycle.
                assert_eq!(writes, 4, "a transient failure is retried every cycle");
                assert!(pending_post.is_some());
                assert!(rejected_mtime.is_none());
            }
        }
    }

    /// Provenance end to end: the record written carries the zip's name,
    /// size and SHA-256 and each extracted file's SHA-256, and the delivery
    /// gets exactly one `accepted` audit line with the same hash. A data
    /// rejection instead gives one `rejected_by_api` line (the outcome's
    /// name predates the direct write).
    #[tokio::test]
    async fn an_accepted_delivery_records_and_logs_its_sha256() {
        for (answer, outcome) in [
            (Answer::Accept, "accepted"),
            (Answer::Reject, "rejected_by_api"),
        ] {
            let watch_dir = tempfile::tempdir().unwrap();
            let storage_dir = tempfile::tempdir().unwrap();
            let bytes = real_zip();
            std::fs::write(watch_dir.path().join("timetable_full.zip"), &bytes).unwrap();
            let zip_sha = audit::DeliveredFile::from_bytes("", &bytes).sha256;

            let config = test_config(watch_dir.path(), storage_dir.path());
            let sink = FakeSink::new(answer);
            let mut tracker = StabilityTracker::new();
            let mut known_stable = HashSet::new();
            let mut known_stray_files = HashSet::new();
            let mut last_ingested_mtime = None;
            let mut pending_post = None;
            let mut rejected_mtime = None;

            let (guard, logs) = audit::tests::capture_default();
            for _ in 0..4 {
                run_scan_cycle(
                    &sink,
                    &config,
                    &Routing::defaults(),
                    &Lane::sftp_only(&config),
                    &mut tracker,
                    &mut known_stable,
                    &mut known_stray_files,
                    &mut last_ingested_mtime,
                    &mut pending_post,
                    &mut rejected_mtime,
                    false,
                )
                .await
                .unwrap();
            }
            drop(guard);

            let audit = logs.audit_lines();
            assert_eq!(audit.len(), 1, "one decision per delivery: {audit:?}");
            assert_eq!(audit[0]["outcome"], outcome);
            assert_eq!(audit[0]["file"], "timetable_full.zip");
            assert_eq!(audit[0]["bytes"], bytes.len() as u64);
            assert_eq!(audit[0]["sha256"], zip_sha.as_str());
            assert_eq!(audit[0].get("reason").is_some(), outcome != "accepted");

            let records = sink.feed_records();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0]["source_file"], "timetable_full.zip");
            assert_eq!(records[0]["source_bytes"], bytes.len() as u64);
            assert_eq!(records[0]["source_sha256"], zip_sha.as_str());
            assert_eq!(
                records[0]["files"][0]["sha256"],
                audit::DeliveredFile::from_bytes("", cif_check::tests::MCA.as_bytes())
                    .sha256
                    .as_str()
            );
        }
    }

    /// A sink accepting every write, shared by the `Process`es of one test
    /// (one database across a restart).
    fn accepting_sink() -> Arc<FakeSink> {
        Arc::new(FakeSink::new(Answer::Accept))
    }

    fn ingest_posts(sink: &FakeSink) -> usize {
        sink.feed_records().len()
    }

    /// One process's in-memory scan state, pointed at `server`. A new
    /// `Process` over the same directories is a pod restart.
    struct Process {
        config: Config,
        sink: Arc<FakeSink>,
        tracker: StabilityTracker,
        known_stable: HashSet<String>,
        known_stray_files: HashSet<String>,
        last_ingested_mtime: Option<SystemTime>,
        pending_post: Option<ScheduleFeedIngestRequest>,
        rejected_mtime: Option<SystemTime>,
    }

    impl Process {
        fn start(
            watch_dir: &std::path::Path,
            storage_dir: &std::path::Path,
            sink: &Arc<FakeSink>,
        ) -> Self {
            let config = test_config(watch_dir, storage_dir);
            let sink = Arc::clone(sink);
            Self {
                config,
                sink,
                tracker: StabilityTracker::new(),
                known_stable: HashSet::new(),
                known_stray_files: HashSet::new(),
                last_ingested_mtime: None,
                pending_post: None,
                rejected_mtime: None,
            }
        }

        /// One cycle past the day's final check time (where a zip that is
        /// not yet stable is logged at ERROR); returns every log line.
        async fn final_check_cycle(&mut self) -> Vec<serde_json::Value> {
            let (guard, logs) = audit::tests::capture_default();
            run_scan_cycle(
                &*self.sink,
                &self.config,
                &Routing::defaults(),
                &Lane::sftp_only(&self.config),
                &mut self.tracker,
                &mut self.known_stable,
                &mut self.known_stray_files,
                &mut self.last_ingested_mtime,
                &mut self.pending_post,
                &mut self.rejected_mtime,
                true,
            )
            .await
            .unwrap();
            drop(guard);
            logs.lines()
        }
    }

    fn errors(lines: &[serde_json::Value]) -> Vec<&serde_json::Value> {
        lines
            .iter()
            .filter(|line| line["level"] == "ERROR")
            .collect()
    }

    /// The 2026-10-01 incident: after a pod restart (past the final check
    /// time), the zip already extracted and accepted the day before is
    /// recognised on the first cycle -- no stability wait, no "stalled
    /// upload" ERROR, and no second POST -- and only once.
    #[tokio::test]
    async fn an_already_ingested_zip_is_recognised_at_once_after_a_restart() {
        let server = accepting_sink();
        let watch_dir = tempfile::tempdir().unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let zip_path = watch_dir.path().join("timetable_full.zip");
        std::fs::write(&zip_path, real_zip()).unwrap();
        let zip_mtime = std::fs::metadata(&zip_path).unwrap().modified().unwrap();

        let mut before = Process::start(watch_dir.path(), storage_dir.path(), &server);
        for _ in 0..2 {
            before.final_check_cycle().await;
        }
        assert_eq!(before.last_ingested_mtime, Some(zip_mtime));
        assert_eq!(ingest_posts(&server), 1);
        let dir = storage_dir
            .path()
            .join(delivery::delivery_dir_name(zip_mtime));
        assert!(dir.join(delivery::INGESTED_RECORD).is_file());

        let mut after = Process::start(watch_dir.path(), storage_dir.path(), &server);
        for _ in 0..3 {
            let lines = after.final_check_cycle().await;
            assert_eq!(errors(&lines), Vec::<&serde_json::Value>::new());
            assert!(
                lines
                    .iter()
                    .all(|line| line["message"] != "zip file present but not yet stable"),
                "{lines:?}"
            );
            assert_eq!(after.last_ingested_mtime, Some(zip_mtime));
        }
        assert_eq!(ingest_posts(&server), 1, "not posted again");
    }

    /// A delivery extracted before a restart whose POST had not yet
    /// succeeded (or whose directory predates the ingested record, as in
    /// production on 2026-10-01): the zip needs no stability wait, but is
    /// posted -- once -- and then recorded.
    #[tokio::test]
    async fn an_extracted_but_unposted_zip_is_posted_without_a_wait_after_a_restart() {
        let server = accepting_sink();
        let watch_dir = tempfile::tempdir().unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let zip_path = watch_dir.path().join("timetable_full.zip");
        std::fs::write(&zip_path, real_zip()).unwrap();
        let zip_mtime = std::fs::metadata(&zip_path).unwrap().modified().unwrap();

        let mut before = Process::start(watch_dir.path(), storage_dir.path(), &server);
        for _ in 0..2 {
            before.final_check_cycle().await;
        }
        let dir = storage_dir
            .path()
            .join(delivery::delivery_dir_name(zip_mtime));
        std::fs::remove_file(dir.join(delivery::INGESTED_RECORD)).unwrap();

        let mut after = Process::start(watch_dir.path(), storage_dir.path(), &server);
        let lines = after.final_check_cycle().await;
        assert_eq!(errors(&lines), Vec::<&serde_json::Value>::new());
        assert_eq!(after.last_ingested_mtime, Some(zip_mtime));
        assert_eq!(ingest_posts(&server), 2);
        assert!(dir.join(delivery::INGESTED_RECORD).is_file());
        after.final_check_cycle().await;
        assert_eq!(ingest_posts(&server), 2);
    }

    /// The stalled-upload detection still holds after a restart for a
    /// genuinely new zip (a different mtime from the completed delivery,
    /// and different bytes): it waits `stability_cycles`, logging the
    /// ERROR past the final check time, before it is extracted and posted.
    #[tokio::test]
    async fn a_new_zip_after_a_restart_still_waits_to_be_stable() {
        let server = accepting_sink();
        let watch_dir = tempfile::tempdir().unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let zip_path = watch_dir.path().join("timetable_full.zip");
        std::fs::write(&zip_path, real_zip()).unwrap();
        let old = SystemTime::now() - Duration::from_secs(86_400);
        std::fs::File::options()
            .write(true)
            .open(&zip_path)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let mut before = Process::start(watch_dir.path(), storage_dir.path(), &server);
        for _ in 0..2 {
            before.final_check_cycle().await;
        }
        assert_eq!(ingest_posts(&server), 1);

        // Today's upload replaces it in place, then the pod restarts.
        std::fs::write(&zip_path, real_zip()).unwrap();
        let new_mtime = std::fs::metadata(&zip_path).unwrap().modified().unwrap();
        assert_ne!(
            delivery::delivery_dir_name(new_mtime),
            delivery::delivery_dir_name(old)
        );

        let mut after = Process::start(watch_dir.path(), storage_dir.path(), &server);
        let lines = after.final_check_cycle().await;
        let errors = errors(&lines);
        assert_eq!(errors.len(), 1, "{lines:?}");
        assert!(
            errors[0]["message"]
                .as_str()
                .unwrap()
                .contains("still not stable"),
            "{errors:?}"
        );
        assert_eq!(after.last_ingested_mtime, None);
        assert_eq!(ingest_posts(&server), 1);

        after.final_check_cycle().await;
        assert_eq!(after.last_ingested_mtime, Some(new_mtime));
        assert_eq!(ingest_posts(&server), 2);
    }

    /// B1: the same process sees a second delivery uploaded over the first
    /// zip's name. While the new upload is still growing it must not be
    /// hashed or extracted (the name was "known stable" from the first
    /// delivery); once its `(mtime, len)` has been stable for
    /// `stability_cycles` polls it is ingested.
    #[tokio::test]
    async fn a_zip_rewritten_in_place_waits_to_be_stable_again() {
        let server = accepting_sink();
        let watch_dir = tempfile::tempdir().unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let zip_path = watch_dir.path().join("timetable_full.zip");
        let set_mtime = |at: SystemTime| {
            std::fs::File::options()
                .write(true)
                .open(&zip_path)
                .unwrap()
                .set_modified(at)
                .unwrap();
        };
        let yesterday = SystemTime::now() - Duration::from_secs(86_400);
        std::fs::write(&zip_path, real_zip()).unwrap();
        set_mtime(yesterday);

        let mut process = Process::start(watch_dir.path(), storage_dir.path(), &server);
        for _ in 0..2 {
            process.final_check_cycle().await;
        }
        assert_eq!(process.last_ingested_mtime, Some(yesterday));
        assert_eq!(ingest_posts(&server), 1);

        // Today's upload starts over the same name: a growing, partial zip.
        let full = real_zip();
        let today_at = SystemTime::now() - Duration::from_secs(60);
        for (step, len) in [full.len() / 3, 2 * full.len() / 3].into_iter().enumerate() {
            std::fs::write(&zip_path, &full[..len]).unwrap();
            set_mtime(today_at + Duration::from_secs(step as u64));
            let lines = process.final_check_cycle().await;
            let errors = errors(&lines);
            assert_eq!(errors.len(), 1, "{lines:?}");
            assert!(
                errors[0]["message"]
                    .as_str()
                    .unwrap()
                    .contains("still not stable"),
                "a partial upload must wait, not be read: {errors:?}"
            );
            assert_eq!(process.last_ingested_mtime, Some(yesterday));
            assert_eq!(process.rejected_mtime, None);
        }

        // The upload finishes; after `stability_cycles` polls it is taken.
        std::fs::write(&zip_path, &full).unwrap();
        let finished = today_at + Duration::from_secs(10);
        set_mtime(finished);
        process.final_check_cycle().await;
        assert_eq!(process.last_ingested_mtime, Some(yesterday));
        assert_eq!(ingest_posts(&server), 1);
        process.final_check_cycle().await;
        assert_eq!(process.last_ingested_mtime, Some(finished));
        assert_eq!(ingest_posts(&server), 2);
    }

    /// Today's date as the RJTTF banner writes it, so a fixture delivery
    /// written now passes the Generated-date check.
    fn today() -> String {
        Utc::now().format("%d/%m/%Y").to_string()
    }

    /// The real-shaped CIF delivery (`tests/fixtures/cif_delivery_excerpt`),
    /// generated today.
    pub(crate) fn real_zip() -> Vec<u8> {
        cif_check::tests::delivery_zip(&today())
    }

    /// Runs `cycles` scan cycles against `watch_dir`/`storage_dir` with the
    /// database down; returns the quarantined mtime and the audit lines.
    async fn run_cycles(
        watch_dir: &std::path::Path,
        storage_dir: &std::path::Path,
        cycles: usize,
    ) -> (Option<SystemTime>, Vec<serde_json::Value>) {
        let config = test_config(watch_dir, storage_dir);
        let sink = unreachable_sink();
        let mut tracker = StabilityTracker::new();
        let mut known_stable = HashSet::new();
        let mut known_stray_files = HashSet::new();
        let mut last_ingested_mtime = None;
        let mut pending_post = None;
        let mut rejected_mtime = None;
        let (guard, logs) = audit::tests::capture_default();
        for _ in 0..cycles {
            run_scan_cycle(
                &sink,
                &config,
                &Routing::defaults(),
                &Lane::sftp_only(&config),
                &mut tracker,
                &mut known_stable,
                &mut known_stray_files,
                &mut last_ingested_mtime,
                &mut pending_post,
                &mut rejected_mtime,
                false,
            )
            .await
            .unwrap();
        }
        drop(guard);
        assert!(
            rejected_mtime.is_none() || pending_post.is_none(),
            "a quarantined delivery is never also queued"
        );
        (rejected_mtime, logs.audit_lines())
    }

    /// A zip that is not a complete full CIF extract (here: the MCA cut
    /// short, no ZZ trailer) is quarantined before it is marked complete:
    /// nothing reaches `storage_dir`, one `quarantined` audit line gives the
    /// reason, and later cycles do not retry it.
    #[tokio::test]
    async fn a_cif_that_fails_its_checks_is_quarantined_with_an_audit_line() {
        let watch_dir = tempfile::tempdir().unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let truncated: String = cif_check::tests::MCA
            .lines()
            .take(9)
            .map(|line| format!("{line}\r\n"))
            .collect();
        let mut files = cif_check::tests::delivery_files(Some(&today()));
        files[0].1 = truncated;
        let entries: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(name, text)| (*name, text.as_bytes()))
            .collect();
        let bytes = delivery::build_test_zip(&entries);
        let zip_path = watch_dir.path().join("timetable_full.zip");
        std::fs::write(&zip_path, &bytes).unwrap();

        let (rejected_mtime, audit) = run_cycles(watch_dir.path(), storage_dir.path(), 5).await;

        let zip_mtime = std::fs::metadata(&zip_path).unwrap().modified().unwrap();
        assert_eq!(rejected_mtime, Some(zip_mtime));
        // No delivery directory; only the rejection record.
        let record = format!(".rejected-{}", delivery::delivery_dir_name(zip_mtime));
        let names = || -> Vec<String> {
            std::fs::read_dir(storage_dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(names(), std::slice::from_ref(&record));
        assert_eq!(audit.len(), 1, "{audit:?}");
        assert_eq!(audit[0]["outcome"], "quarantined");
        assert_eq!(
            audit[0]["sha256"],
            audit::DeliveredFile::from_bytes("", &bytes).sha256.as_str()
        );
        let reason = audit[0]["reason"].as_str().unwrap();
        assert!(reason.contains("ZZ"), "{reason}");

        // After a restart it stays quarantined without being extracted.
        let (rejected_mtime, audit) = run_cycles(watch_dir.path(), storage_dir.path(), 5).await;
        assert_eq!(rejected_mtime, Some(zip_mtime));
        assert_eq!(names(), [record]);
        assert_eq!(audit.len(), 1, "{audit:?}");
        let reason = audit[0]["reason"].as_str().unwrap();
        assert!(
            reason.contains("ZZ") && reason.contains("rejected before"),
            "{reason}"
        );
    }

    /// Compared with the last accepted delivery: a delivery whose schedule
    /// count collapsed is quarantined, and the previous one stays the
    /// newest complete delivery for schedule-reference.
    #[tokio::test]
    async fn a_delivery_much_smaller_than_the_last_accepted_one_is_quarantined() {
        let watch_dir = tempfile::tempdir().unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let previous = storage_dir.path().join("20200101T000000Z");
        std::fs::create_dir(&previous).unwrap();
        std::fs::write(
            previous.join(common::schedule_delivery::COMPLETE_MARKER),
            "",
        )
        .unwrap();
        cif_check::write_stats(
            &previous,
            &cif_check::CifStats {
                generated: chrono::NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
                sequence: Some(974),
                schedules: 505_342,
                tiplocs: 12_096,
            },
        )
        .unwrap();
        std::fs::write(watch_dir.path().join("timetable_full.zip"), real_zip()).unwrap();

        let (rejected_mtime, audit) = run_cycles(watch_dir.path(), storage_dir.path(), 3).await;

        assert!(rejected_mtime.is_some());
        assert_eq!(audit.len(), 1, "{audit:?}");
        assert_eq!(audit[0]["outcome"], "quarantined");
        let reason = audit[0]["reason"].as_str().unwrap();
        assert!(reason.contains("fell from 505342 to 2"), "{reason}");
        let mut dirs: Vec<String> = std::fs::read_dir(storage_dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        dirs.sort();
        assert_eq!(dirs, ["20200101T000000Z"]);
    }

    /// A sink whose every write fails as if Postgres were down.
    fn unreachable_sink() -> FakeSink {
        FakeSink::new(Answer::Transient)
    }
}
