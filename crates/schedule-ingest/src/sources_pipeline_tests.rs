//! The bucket source handing off into the existing pipeline, and the two
//! sources together (dedup, disagreement, precedence), end to end through
//! `run_lanes_once` with the real-shaped fixtures and a fake sink.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use ds_runtime::secret::Secret;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::bucket::{BucketDirs, BucketSettings, BucketSource};
use crate::config::Config;
use crate::gcs::{Credentials, GcsClient};
use crate::pattern::{FilePattern, Routing};
use crate::shutdown::Shutdown;
use crate::sink::tests::{Answer, FakeSink};
use crate::sources::{MultiSource, Precedence, SourceId};
use crate::tests::{real_zip, test_config};
use crate::{LaneState, audit, cif_check, corpus, delivery, run_lanes_once};

const BUCKET: &str = "example-ds-ingest";

/// The real-shaped CIF delivery with one extra entry: different content
/// that still passes every check.
fn other_zip() -> Vec<u8> {
    let generated = Utc::now().format("%d/%m/%Y").to_string();
    let files = cif_check::tests::delivery_files(Some(&generated));
    let mut entries: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, text)| (*name, text.as_bytes()))
        .collect();
    entries.push(("README.txt", b"a different delivery"));
    delivery::build_test_zip(&entries)
}

pub(crate) fn sha(bytes: &[u8]) -> String {
    audit::DeliveredFile::from_bytes("", bytes).sha256
}

pub(crate) fn put(dir: &Path, name: &str, bytes: &[u8], mtime: SystemTime) {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

pub(crate) fn ago(minutes: u64) -> SystemTime {
    // Whole seconds, as a delivery directory name keeps.
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    SystemTime::UNIX_EPOCH + Duration::from_secs(now - minutes * 60)
}

pub(crate) fn delivery_dirs(storage: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(storage)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| delivery::is_delivery_dir_name(name))
        .collect();
    names.sort();
    names
}

pub(crate) struct Setup {
    pub(crate) watch: tempfile::TempDir,
    pub(crate) storage: tempfile::TempDir,
    pub(crate) config: Config,
}

impl Setup {
    pub(crate) fn new() -> Self {
        let watch = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let config = test_config(watch.path(), storage.path());
        Self {
            watch,
            storage,
            config,
        }
    }

    pub(crate) fn incoming(&self) -> PathBuf {
        BucketDirs::new(self.storage.path()).incoming
    }

    pub(crate) fn multi(&self, precedence: Precedence) -> MultiSource {
        MultiSource::new(self.storage.path(), precedence, 120)
    }

    /// Both lanes, in `precedence` order (SFTP with the config's stability
    /// gate, the bucket with none), as `run` builds them.
    pub(crate) fn lanes(&self, precedence: Precedence) -> Vec<LaneState> {
        let mut lanes = vec![
            LaneState::new(
                SourceId::Sftp,
                self.watch.path().to_path_buf(),
                self.config.stability_cycles,
            ),
            LaneState::new(SourceId::Bucket, self.incoming(), 1),
        ];
        lanes.sort_by_key(|lane| precedence.rank(lane.source));
        lanes
    }

    pub(crate) async fn cycles(
        &self,
        sink: &FakeSink,
        routing: &Routing,
        multi: &MultiSource,
        lanes: &mut [LaneState],
        n: usize,
    ) -> Vec<serde_json::Value> {
        // Never requested: the trigger is dropped at once.
        let (_, shutdown) = Shutdown::manual();
        self.cycles_with(sink, routing, multi, lanes, n, &shutdown)
            .await
    }

    pub(crate) async fn cycles_with(
        &self,
        sink: &FakeSink,
        routing: &Routing,
        multi: &MultiSource,
        lanes: &mut [LaneState],
        n: usize,
        shutdown: &Shutdown,
    ) -> Vec<serde_json::Value> {
        let (guard, logs) = audit::tests::capture_default();
        for _ in 0..n {
            run_lanes_once(
                sink,
                &self.config,
                routing,
                Some(multi),
                lanes,
                false,
                shutdown,
            )
            .await;
        }
        drop(guard);
        logs.audit_lines()
    }
}

/// Once a stop is requested (SIGTERM, `shutdown.rs`) no cycle starts: the
/// deliveries waiting in both lanes are left as they were, and the next
/// process takes them as if nothing had happened.
#[tokio::test]
async fn a_requested_stop_starts_no_cycle_and_leaves_the_deliveries_for_the_next_start() {
    let setup = Setup::new();
    let bytes = real_zip();
    put(setup.watch.path(), "timetable_full.zip", &bytes, ago(3));
    put(&setup.incoming(), "timetable_full.zip", &bytes, ago(1));
    let precedence = Precedence::default();
    let multi = setup.multi(precedence);
    let sink = FakeSink::new(Answer::Accept);
    let mut lanes = setup.lanes(precedence);
    let (trigger, shutdown) = Shutdown::manual();
    trigger.trigger();
    let audit = setup
        .cycles_with(
            &sink,
            &Routing::defaults(),
            &multi,
            &mut lanes,
            4,
            &shutdown,
        )
        .await;
    assert!(audit.is_empty(), "{audit:?}");
    assert_eq!(
        sink.feed_records(),
        Vec::<serde_json::Value>::new(),
        "no feed record"
    );
    assert_eq!(
        delivery_dirs(setup.storage.path()),
        Vec::<String>::new(),
        "nothing extracted"
    );
    assert!(setup.watch.path().join("timetable_full.zip").exists());
    assert!(setup.incoming().join("timetable_full.zip").exists());

    // The next start: fresh lanes, the same disk.
    let mut lanes = setup.lanes(precedence);
    let audit = setup
        .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 4)
        .await;
    let outcomes: Vec<&str> = audit
        .iter()
        .map(|l| l["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["accepted", "duplicate"], "{audit:?}");
    assert_eq!(sink.feed_records().len(), 1);
}

/// The real hand-off: a fake GCS bucket holds the fixture delivery; one
/// poll downloads and lands it; the bucket lane extracts, checks and
/// records it, with the object's creation time as `delivered_at`.
#[tokio::test]
async fn a_bucket_object_goes_through_the_existing_cif_pipeline() {
    let setup = Setup::new();
    let bytes = real_zip();
    let created: DateTime<Utc> = DateTime::<Utc>::from(ago(10));
    let mut object = crate::gcs::tests::object_json("timetable_full.zip", &bytes, 42);
    object["timeCreated"] = created.to_rfc3339().into();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/storage/v1/b/{BUCKET}/o")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "items": [object] })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/storage/v1/b/{BUCKET}/o/timetable_full.zip")))
        .and(query_param("generation", "42"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
        .expect(1)
        .mount(&server)
        .await;
    let client = GcsClient::new(
        Some(&server.uri()),
        BUCKET,
        Credentials::Static(Secret::new("t")),
    )
    .unwrap();
    let settings = BucketSettings {
        expected: FilePattern::parse("timetable_full.zip,CORPUSExtract.json.gz").unwrap(),
        routing: Routing::defaults(),
        poll_interval: Duration::from_secs(300),
        delete_min_age: Duration::from_secs(3600),
        archive_keep: 5,
        max_object_bytes: 1 << 20,
        max_downloads_per_poll: 2,
        max_bytes_per_hour: 1 << 21,
        max_bytes_per_day: 1 << 22,
        max_backoff: Duration::from_secs(3600),
        ignored: None,
    };
    let mut source = BucketSource::new(client, settings, BucketDirs::new(setup.storage.path()));
    source.poll_once().await;
    source.poll_once().await;

    let multi = setup.multi(Precedence::default());
    let mut lanes = vec![LaneState::new(SourceId::Bucket, setup.incoming(), 1)];
    let sink = FakeSink::new(Answer::Accept);
    let audit = setup
        .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 3)
        .await;

    assert_eq!(audit.len(), 1, "{audit:?}");
    assert_eq!(audit[0]["outcome"], "accepted");
    assert_eq!(audit[0]["source"], "bucket");
    assert_eq!(audit[0]["sha256"], sha(&bytes).as_str());
    assert_eq!(
        delivery_dirs(setup.storage.path()),
        [delivery::delivery_dir_name(SystemTime::from(created))]
    );
    let records = sink.feed_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["source_sha256"], sha(&bytes).as_str());
    assert_eq!(records[0]["delivery_source"], "bucket");
}

/// The same delivery through both sources, in either precedence order:
/// one extraction, one record, one `accepted` and one `duplicate` line;
/// nothing more on later cycles or after a restart.
#[tokio::test]
async fn the_same_delivery_through_both_sources_is_ingested_once() {
    for precedence in [Precedence::default(), "sftp,bucket".parse().unwrap()] {
        let setup = Setup::new();
        let bytes = real_zip();
        put(setup.watch.path(), "timetable_full.zip", &bytes, ago(3));
        put(&setup.incoming(), "timetable_full.zip", &bytes, ago(1));
        let multi = setup.multi(precedence);
        let sink = FakeSink::new(Answer::Accept);
        let mut lanes = setup.lanes(precedence);
        let audit = setup
            .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 4)
            .await;

        assert_eq!(sink.feed_records().len(), 1, "{precedence:?}");
        assert_eq!(delivery_dirs(setup.storage.path()).len(), 1);
        let outcomes: Vec<&str> = audit
            .iter()
            .map(|l| l["outcome"].as_str().unwrap())
            .collect();
        assert_eq!(outcomes, ["accepted", "duplicate"], "{precedence:?}");
        assert_eq!(audit[1]["duplicate_of"], sha(&bytes).as_str());
        assert_eq!(audit[1]["first_source"], audit[0]["source"]);
        assert_ne!(audit[0]["source"], audit[1]["source"]);
        // The record names the lane of the accepted copy: SFTP's when it
        // ranks first, the bucket's otherwise.
        assert_eq!(
            sink.feed_records()[0]["delivery_source"],
            audit[0]["source"]
        );

        // A restart: fresh lanes, the same disk.
        let mut lanes = setup.lanes(precedence);
        let audit = setup
            .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 3)
            .await;
        assert!(audit.is_empty(), "{audit:?}");
        assert_eq!(sink.feed_records().len(), 1);
    }
}

/// SFTP's copy was accepted first; the bucket's different copy arrives
/// within the window, created earlier. The bucket wins (D5): it is
/// ingested and SFTP's newer directory is retired, so schedule-reference
/// publishes the bucket's.
#[tokio::test]
async fn the_bucket_wins_a_disagreement_even_when_it_arrives_second() {
    let setup = Setup::new();
    let precedence = Precedence::default();
    let multi = setup.multi(precedence);
    let sink = FakeSink::new(Answer::Accept);
    let mut lanes = setup.lanes(precedence);
    let (sftp_at, bucket_at) = (ago(5), ago(20));
    put(
        setup.watch.path(),
        "timetable_full.zip",
        &real_zip(),
        sftp_at,
    );
    let first = setup
        .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 3)
        .await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["source"], "sftp");
    assert_eq!(
        delivery_dirs(setup.storage.path()),
        [delivery::delivery_dir_name(sftp_at)]
    );

    put(
        &setup.incoming(),
        "timetable_full.zip",
        &other_zip(),
        bucket_at,
    );
    let second = setup
        .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 3)
        .await;
    assert_eq!(second.len(), 1, "{second:?}");
    assert_eq!(second[0]["outcome"], "accepted");
    assert_eq!(second[0]["source"], "bucket");
    assert_eq!(
        delivery_dirs(setup.storage.path()),
        [delivery::delivery_dir_name(bucket_at)],
        "the losing SFTP directory is retired"
    );
    assert_eq!(sink.feed_records().len(), 2);
}

/// The bucket's copy was accepted first; SFTP's different copy within the
/// window is superseded: never extracted or recorded.
#[tokio::test]
async fn a_lower_ranked_different_copy_is_superseded() {
    let setup = Setup::new();
    let precedence = Precedence::default();
    let multi = setup.multi(precedence);
    let sink = FakeSink::new(Answer::Accept);
    let mut lanes = setup.lanes(precedence);
    let bucket = real_zip();
    let bucket_at = ago(30);
    put(&setup.incoming(), "timetable_full.zip", &bucket, bucket_at);
    put(
        setup.watch.path(),
        "timetable_full.zip",
        &other_zip(),
        ago(25),
    );
    let audit = setup
        .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 4)
        .await;
    let outcomes: Vec<(&str, &str)> = audit
        .iter()
        .map(|l| {
            (
                l["source"].as_str().unwrap(),
                l["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(outcomes, [("bucket", "accepted"), ("sftp", "superseded")]);
    assert_eq!(audit[1]["first_source"], "bucket");
    assert_eq!(audit[1]["duplicate_of"], sha(&bucket).as_str());
    assert_eq!(sink.feed_records().len(), 1);
    assert_eq!(
        delivery_dirs(setup.storage.path()),
        [delivery::delivery_dir_name(bucket_at)]
    );
}

/// Outside the window, a later different delivery is simply newer.
#[tokio::test]
async fn outside_the_window_a_different_copy_is_just_a_new_delivery() {
    let setup = Setup::new();
    let precedence = Precedence::default();
    let multi = setup.multi(precedence);
    let sink = FakeSink::new(Answer::Accept);
    let mut lanes = setup.lanes(precedence);
    put(
        &setup.incoming(),
        "timetable_full.zip",
        &real_zip(),
        ago(600),
    );
    put(
        setup.watch.path(),
        "timetable_full.zip",
        &other_zip(),
        ago(5),
    );
    let audit = setup
        .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 4)
        .await;
    let outcomes: Vec<&str> = audit
        .iter()
        .map(|l| l["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["accepted", "accepted"]);
    assert_eq!(delivery_dirs(setup.storage.path()).len(), 2);
}

/// CORPUS through both sources: loaded once; the other copy is a
/// duplicate, archived unloaded.
#[tokio::test]
async fn the_same_corpus_extract_through_both_sources_is_loaded_once() {
    let mut setup = Setup::new();
    setup.config.corpus.corpus_ingest_enabled = true;
    let extract = corpus::tests::gzip(
        include_str!("../tests/fixtures/corpus_extract_excerpt.json").as_bytes(),
    );
    put(
        setup.watch.path(),
        "CORPUSExtract.json.gz",
        &extract,
        ago(4),
    );
    put(&setup.incoming(), "CORPUSExtract.json.gz", &extract, ago(2));
    let precedence = Precedence::default();
    let multi = setup.multi(precedence);
    let sink = FakeSink::new(Answer::Accept);
    let mut lanes = setup.lanes(precedence);
    let audit = setup
        .cycles(&sink, &Routing::with_corpus(), &multi, &mut lanes, 4)
        .await;
    assert_eq!(sink.corpus_loads().len(), 1);
    assert_eq!(sink.corpus_loads()[0]["delivery_source"], "bucket");
    let outcomes: Vec<(&str, &str)> = audit
        .iter()
        .map(|l| {
            (
                l["source"].as_str().unwrap(),
                l["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(outcomes, [("bucket", "accepted"), ("sftp", "duplicate")]);
    assert!(!setup.watch.path().join("CORPUSExtract.json.gz").exists());
    let superseded = setup.storage.path().join("corpus/superseded");
    assert_eq!(std::fs::read_dir(superseded).unwrap().count(), 1);
}

/// Every bucket and multi-source metric exists at 0 once registered, so
/// the alerts' `increase()` sees the first event.
#[test]
fn every_source_metric_is_registered_at_zero() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        crate::bucket::register_metrics();
        MultiSource::register_metrics();
    });
    let rendered = handle.render();
    let mut expected: Vec<String> = vec![
        "distant_signal_schedule_feed_source_access_revoked{source=\"bucket\"} 0".into(),
        "distant_signal_schedule_feed_source_download_capped{source=\"bucket\"} 0".into(),
        "distant_signal_schedule_feed_source_last_new_object_seconds{source=\"bucket\"} 0".into(),
        "distant_signal_schedule_feed_source_downloaded_bytes_total{source=\"bucket\"} 0".into(),
        "distant_signal_schedule_feed_source_ignored_objects_total{source=\"bucket\"} 0".into(),
    ];
    for kind in crate::bucket::OBJECT_KINDS {
        for name in ["last_new_object_seconds", "last_object_bytes"] {
            expected.push(format!(
                "distant_signal_schedule_feed_source_{name}{{source=\"bucket\",kind=\"{kind}\"}} 0"
            ));
        }
        expected.push(format!(
            "distant_signal_schedule_feed_source_deliveries_total{{source=\"bucket\",kind=\"{kind}\"}} 0"
        ));
    }
    for kind in crate::bucket::PRIORITY_KINDS {
        for name in ["unhandled_objects", "oldest_unhandled_age_seconds"] {
            expected.push(format!(
                "distant_signal_schedule_feed_source_{name}{{source=\"bucket\",kind=\"{kind}\"}} 0"
            ));
        }
    }
    for kind in crate::bucket::ERROR_KINDS {
        expected.push(format!(
            "distant_signal_schedule_feed_source_errors_total{{source=\"bucket\",kind=\"{kind}\"}} 0"
        ));
    }
    for reason in crate::bucket::UNEXPECTED_REASONS {
        expected.push(format!(
            "distant_signal_schedule_feed_source_unexpected_objects_total{{source=\"bucket\",reason=\"{reason}\"}} 0"
        ));
    }
    for kind in crate::sources::DISAGREEMENT_KINDS {
        expected.push(format!(
            "distant_signal_schedule_feed_source_disagreement_total{{kind=\"{kind}\"}} 0"
        ));
    }
    for line in expected {
        assert!(rendered.contains(&line), "missing {line:?} in\n{rendered}");
    }
}

fn outcomes(audit: &[serde_json::Value]) -> Vec<&str> {
    audit
        .iter()
        .map(|line| line["outcome"].as_str().unwrap())
        .collect()
}

/// A delivery refused by a threshold is checked again by the next process,
/// with several sources as with one: refused again under the same settings,
/// accepted once they allow it, and then settled.
#[tokio::test]
async fn a_delivery_refused_by_a_threshold_is_checked_again_after_a_restart() {
    let mut setup = Setup::new();
    put(&setup.incoming(), "timetable_full.zip", &real_zip(), ago(1));
    let precedence = Precedence::default();
    let multi = setup.multi(precedence);
    let sink = FakeSink::new(Answer::Accept);
    for (min_schedules, expected) in [
        (10, &["quarantined"][..]),
        (10, &["quarantined"]),
        (1, &["accepted"]),
        (1, &[]),
    ] {
        setup.config.cif_checks.cif_min_schedules = min_schedules;
        // Fresh lanes: a restart. Later cycles of one process do nothing.
        let mut lanes = setup.lanes(precedence);
        let audit = setup
            .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 4)
            .await;
        assert_eq!(outcomes(&audit), expected, "{min_schedules}: {audit:?}");
    }
    assert_eq!(sink.feed_records().len(), 1);
}

/// A delivery that is not a full CIF extract never can be, so a restart
/// leaves it alone.
#[tokio::test]
async fn a_delivery_that_is_not_cif_stays_refused_after_a_restart() {
    let mut setup = Setup::new();
    let generated = Utc::now().format("%d/%m/%Y").to_string();
    let mut files = cif_check::tests::delivery_files(Some(&generated));
    files.remove(0);
    let entries: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, text)| (*name, text.as_bytes()))
        .collect();
    let bytes = delivery::build_test_zip(&entries);
    put(&setup.incoming(), "timetable_full.zip", &bytes, ago(1));
    let precedence = Precedence::default();
    let multi = setup.multi(precedence);
    let sink = FakeSink::new(Answer::Accept);
    for expected in [&["quarantined"][..], &[]] {
        let mut lanes = setup.lanes(precedence);
        let audit = setup
            .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 4)
            .await;
        assert_eq!(outcomes(&audit), expected, "{audit:?}");
        // The settings make no difference to it.
        setup.config.cif_checks.cif_min_schedules = 0;
        setup.config.cif_checks.cif_max_generated_age_days = 0;
    }
    assert_eq!(sink.feed_records().len(), 0);
}

/// Checking a refused winner again never lets the other source's copy in:
/// it stays superseded, refused winner or not.
#[tokio::test]
async fn a_winner_refused_for_now_never_promotes_the_loser() {
    let mut setup = Setup::new();
    put(&setup.incoming(), "timetable_full.zip", &real_zip(), ago(3));
    put(
        setup.watch.path(),
        "timetable_full.zip",
        &other_zip(),
        ago(1),
    );
    let precedence = Precedence::default();
    let multi = setup.multi(precedence);
    let sink = FakeSink::new(Answer::Accept);
    for (min_schedules, expected) in [
        (10, &["quarantined", "superseded"][..]),
        (10, &["quarantined"]),
        (1, &["accepted"]),
    ] {
        setup.config.cif_checks.cif_min_schedules = min_schedules;
        let mut lanes = setup.lanes(precedence);
        let audit = setup
            .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 5)
            .await;
        assert_eq!(outcomes(&audit), expected, "{min_schedules}: {audit:?}");
    }
    let records = sink.feed_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["delivery_source"], "bucket");
}

/// The `(counter, gauge)` an alert reads: old extracts accepted, and the
/// accepted extract's `Generated` date.
fn extract_metrics(handle: &metrics_exporter_prometheus::PrometheusHandle) -> [Option<String>; 2] {
    let rendered = handle.render();
    [
        "schedule_feed_old_extract_accepted_total",
        "schedule_feed_accepted_extract_generated_seconds",
    ]
    .map(|name| {
        rendered
            .lines()
            .find_map(|line| line.strip_prefix(&format!("distant_signal_{name} ")))
            .map(str::to_string)
    })
}

/// Midnight UTC, `days` days ago: the banner's date and the gauge's value.
fn generated(days: i64) -> (String, Option<String>) {
    let date = (Utc::now() - chrono::Duration::days(days)).date_naive();
    let midnight = date.and_time(chrono::NaiveTime::MIN).and_utc();
    (
        date.format("%d/%m/%Y").to_string(),
        Some(midnight.timestamp().to_string()),
    )
}

/// The supplier pauses and sends its last extract again: still published
/// once that is over the age limit, so each day has a delivery, and counted.
#[tokio::test]
async fn the_last_extract_sent_again_is_accepted_however_old_it_is() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let setup = Setup::new();
    let (date, midnight) = generated(10);
    let bytes = cif_check::tests::delivery_zip(&date);
    let precedence = Precedence::default();
    let multi = setup.multi(precedence);
    let sink = FakeSink::new(Answer::Accept);
    let mut lanes = setup.lanes(precedence);
    // Delivered the day it was made, then again today.
    for (minutes, records, counted) in [(10 * 24 * 60, 1, None), (1, 2, Some("1".to_string()))] {
        put(
            &setup.incoming(),
            "timetable_full.zip",
            &bytes,
            ago(minutes),
        );
        let audit = setup
            .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 3)
            .await;
        assert_eq!(outcomes(&audit), ["accepted"], "{audit:?}");
        assert_eq!(sink.feed_records().len(), records);
        assert_eq!(extract_metrics(&handle), [counted, midnight.clone()]);
    }
    // schedule-reference publishes a delivery directory once, so the same
    // content has to be a new one to be published for the new day.
    let dirs = delivery_dirs(setup.storage.path());
    assert_eq!(dirs.len(), 2, "{dirs:?}");
    assert!(
        dirs[1]
            >= (Utc::now() - chrono::Duration::hours(1))
                .format("%Y%m%dT%H%M%SZ")
                .to_string(),
        "{dirs:?}"
    );

    // A restart loses the count, not the date.
    let restarted = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    metrics::with_local_recorder(&restarted, || {
        cif_check::report_generated(setup.storage.path());
    });
    assert_eq!(extract_metrics(&restarted.handle()), [None, midnight]);
}

/// An extract older than the last accepted one is refused, recent or not,
/// and changes neither the timetable in use nor the metrics about it.
#[tokio::test]
async fn an_extract_older_than_the_last_accepted_one_is_refused() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let setup = Setup::new();
    let (newest, midnight) = generated(1);
    let precedence = Precedence::default();
    let multi = setup.multi(precedence);
    let sink = FakeSink::new(Answer::Accept);
    let mut lanes = setup.lanes(precedence);
    for (date, minutes, expected) in [
        (newest, 9, "accepted"),
        (generated(2).0, 6, "quarantined"),
        (generated(10).0, 3, "quarantined"),
    ] {
        put(
            &setup.incoming(),
            "timetable_full.zip",
            &cif_check::tests::delivery_zip(&date),
            ago(minutes),
        );
        let audit = setup
            .cycles(&sink, &Routing::defaults(), &multi, &mut lanes, 3)
            .await;
        assert_eq!(outcomes(&audit), [expected], "{audit:?}");
        if expected == "quarantined" {
            let reason = audit[0]["reason"].as_str().unwrap();
            assert!(reason.contains("older than the last accepted"), "{reason}");
        }
        assert_eq!(extract_metrics(&handle), [None, midnight.clone()]);
    }
    assert_eq!(sink.feed_records().len(), 1);
    assert_eq!(delivery_dirs(setup.storage.path()).len(), 1);
}
