//! The skip rules against the recording sink, and against Postgres (the
//! `#[ignore]`d tests): after any run of timetables, crashes, rollbacks and
//! out-of-band changes, a skipping publish leaves the tables a full publish
//! leaves.

use std::fmt::Write as _;

use super::*;
use crate::poll_once_tests::test_config;
use crate::sink::fake::{
    CALLING_POINTS_FULL, DESTINATION_DEPARTURES, DIGESTS, Fail, FakePublishSink, PUBLISHES,
    SERVICES, TABLE_CONTENT,
};
use crate::{CycleReport, PublishState, poll_once, test_clock};

const EARLIER_DELIVERY: &str = "20250101T000000Z";
const DELIVERY: &str = "20260101T000000Z";
const LINE_ID: &str = "zz-unchanged-dates";

// ---------------------------------------------------------------------
// A small random timetable, as CIF text
// ---------------------------------------------------------------------

/// `SplitMix64`: a run is reproducible from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).expect("small")
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

const PLACES: [&str; 8] = [
    "ZZUDAA", "ZZUDBB", "ZZUDCC", "ZZUDDD", "ZZUDEE", "ZZUDFF", "ZZUDGG", "ZZUDHH",
];

#[derive(Debug, Clone)]
struct Stop {
    place: usize,
    /// Minutes after the origin's midnight; past 1440 is the next day.
    at: usize,
    half: bool,
    pass: bool,
    platform: Option<usize>,
    /// The CIF activity of an intermediate call.
    activity: &'static str,
}

#[derive(Debug, Clone)]
struct Schedule {
    uid: usize,
    stp: char,
    from: NaiveDate,
    to: NaiveDate,
    days: [bool; 7],
    headcode: usize,
    stops: Vec<Stop>,
}

#[derive(Debug, Clone)]
struct Association {
    main: usize,
    other: usize,
    from: NaiveDate,
    to: NaiveDate,
}

#[derive(Debug, Clone)]
struct Timetable {
    schedules: Vec<Schedule>,
    associations: Vec<Association>,
    /// Which CRS each place is under: reference data that changes too.
    crs: [usize; PLACES.len()],
    next_uid: usize,
}

fn put(line: &mut [u8], at: usize, value: &str) {
    line[at..at + value.len()].copy_from_slice(value.as_bytes());
}

fn record(fields: &[(usize, &str)]) -> String {
    let mut line = vec![b' '; 80];
    for (at, value) in fields {
        put(&mut line, *at, value);
    }
    String::from_utf8(line).expect("ASCII")
}

fn yymmdd(date: NaiveDate) -> String {
    date.format("%y%m%d").to_string()
}

fn hhmm(minutes: usize) -> String {
    format!("{:02}{:02}", minutes / 60 % 24, minutes % 60)
}

fn day_bits(days: [bool; 7]) -> String {
    days.iter().map(|on| if *on { '1' } else { '0' }).collect()
}

impl Timetable {
    fn random(rng: &mut Rng, today: NaiveDate) -> Self {
        let mut this = Self {
            schedules: Vec::new(),
            associations: Vec::new(),
            crs: std::array::from_fn(|i| i),
            next_uid: 1,
        };
        for _ in 0..12 {
            this.add_train(rng, today);
        }
        // Never removed: a delivery with no association at all leaves the
        // old ones in place.
        this.associations.push(Association {
            main: 1,
            other: 2,
            from: today,
            to: today + chrono::Duration::days(60),
        });
        this
    }

    fn span(rng: &mut Rng, today: NaiveDate) -> (NaiveDate, NaiveDate) {
        let day = |n: usize| chrono::Duration::days(i64::try_from(n).expect("small"));
        let from = today - day(2) + day(rng.below(10));
        (from, from + day(rng.below(14)))
    }

    fn stops(rng: &mut Rng) -> Vec<Stop> {
        // Up to 23:59, so plenty of trains run past midnight.
        let mut at = 300 + rng.below(1140);
        let first = rng.below(PLACES.len());
        (0..3 + rng.below(4))
            .map(|i| {
                at += rng.below(70);
                Stop {
                    place: (first + i) % PLACES.len(),
                    at,
                    half: rng.one_in(4),
                    pass: rng.one_in(4),
                    platform: (!rng.one_in(3)).then(|| 1 + rng.below(4)),
                    activity: ["T ", "D ", "U ", "R ", "N "][rng.below(5)],
                }
            })
            .collect()
    }

    fn add_train(&mut self, rng: &mut Rng, today: NaiveDate) {
        let (from, to) = Self::span(rng, today);
        let uid = self.next_uid;
        self.next_uid += 1;
        self.schedules.push(Schedule {
            uid,
            stp: if rng.one_in(5) { 'N' } else { 'P' },
            from,
            to,
            days: std::array::from_fn(|_| !rng.one_in(3)),
            headcode: rng.below(100),
            stops: Self::stops(rng),
        });
    }

    /// An STP overlay (`O`) or cancellation (`C`) of an existing train.
    fn add_variation(&mut self, rng: &mut Rng, today: NaiveDate, stp: char) {
        let base = self.schedules[rng.below(self.schedules.len())].clone();
        let (from, to) = Self::span(rng, today);
        self.schedules.push(Schedule {
            stp,
            from,
            to: to.min(from + chrono::Duration::days(3)),
            days: [true; 7],
            stops: Self::stops(rng),
            ..base
        });
    }

    fn change(&mut self, rng: &mut Rng, today: NaiveDate) {
        if self.schedules.len() < 4 {
            self.add_train(rng, today);
        }
        let at = rng.below(self.schedules.len());
        match rng.below(12) {
            0 => self.add_train(rng, today),
            1 => {
                self.schedules.swap_remove(at);
            }
            2 => {
                for stop in &mut self.schedules[at].stops {
                    stop.at += 1;
                }
            }
            3 => self.add_variation(rng, today, 'C'),
            4 => self.add_variation(rng, today, 'O'),
            5 => self.schedules.retain(|s| s.stp != 'O' || rng.one_in(2)),
            6 => {
                let day = rng.below(7);
                self.schedules[at].days[day] ^= true;
            }
            7 => {
                let stops = &mut self.schedules[at].stops;
                let stop = rng.below(stops.len());
                stops[stop].platform = Some(5 + rng.below(4));
            }
            8 => self.schedules[at].headcode = rng.below(100),
            9 => {
                let place = rng.below(PLACES.len());
                self.crs[place] = rng.below(PLACES.len());
            }
            10 => {
                let (from, to) = Self::span(rng, today);
                self.associations.push(Association {
                    main: self.schedules[at].uid,
                    other: self.schedules[0].uid,
                    from,
                    to,
                });
            }
            _ => {
                if self.associations.len() > 1 {
                    let at = 1 + rng.below(self.associations.len() - 1);
                    self.associations.swap_remove(at);
                }
            }
        }
        // The same timetable in another file order is the same timetable.
        if rng.one_in(3) {
            let len = self.schedules.len();
            self.schedules.rotate_left(rng.below(len.max(1)));
        }
    }

    /// Whether any train runs from `today` to `forward` days later.
    fn runs_between(&self, today: NaiveDate, forward: i64) -> bool {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, self.mca().as_bytes()).unwrap();
        let (index, _) = crate::build_schedule_index_from_file(file.path()).unwrap();
        crate::forward_publish_dates(today, forward)
            .into_iter()
            .any(|date| {
                crate::schedule_calling_points_full_row_iter(&index, date)
                    .next()
                    .is_some()
            })
    }

    fn mca(&self) -> String {
        let mut text = String::new();
        for (i, place) in PLACES.iter().enumerate() {
            let crs = format!(
                "Z{}U",
                char::from(b'A' + u8::try_from(self.crs[i]).unwrap())
            );
            let stanox = format!("{}", 98_000 + i);
            let line = record(&[
                (0, "TI"),
                (2, place),
                (9, "00"),
                (11, "999900"),
                (17, "N"),
                (18, place),
                (44, &stanox),
                (49, "0000"),
                (53, &crs),
                (56, place),
            ]);
            writeln!(text, "{line}").unwrap();
        }
        for a in &self.associations {
            let line = record(&[
                (0, "AAN"),
                (3, &format!("Z{:05}", a.main)),
                (9, &format!("Z{:05}", a.other)),
                (15, &yymmdd(a.from)),
                (21, &yymmdd(a.to)),
                (27, "1111111"),
                (34, "JJS"),
                (37, PLACES[0]),
                (46, "P"),
                (79, "P"),
            ]);
            writeln!(text, "{line}").unwrap();
        }
        for s in &self.schedules {
            let uid = format!("Z{:05}", s.uid);
            let mut fields = vec![
                (0, "BSN".to_string()),
                (3, uid),
                (9, yymmdd(s.from)),
                (15, yymmdd(s.to)),
                (21, day_bits(s.days)),
                (79, s.stp.to_string()),
            ];
            if s.stp != 'C' {
                fields.push((29, "PXX".to_string()));
                fields.push((32, format!("1S{:02}", s.headcode)));
            }
            let fields: Vec<(usize, &str)> =
                fields.iter().map(|(at, v)| (*at, v.as_str())).collect();
            writeln!(text, "{}", record(&fields)).unwrap();
            if s.stp == 'C' {
                continue;
            }
            writeln!(text, "BX         SRYSR40{:04}", s.uid % 10_000).unwrap();
            let last = s.stops.len() - 1;
            for (i, stop) in s.stops.iter().enumerate() {
                let public = hhmm(stop.at);
                let working = format!("{public}{}", if stop.half { "H" } else { " " });
                let platform = stop.platform.map_or(String::new(), |p| p.to_string());
                let place = PLACES[stop.place];
                let line = if i == 0 {
                    record(&[
                        (0, "LO"),
                        (2, place),
                        (10, &working),
                        (15, &public),
                        (19, &platform),
                        (29, "TB"),
                    ])
                } else if i == last {
                    record(&[
                        (0, "LT"),
                        (2, place),
                        (10, &working),
                        (15, &public),
                        (19, &platform),
                        (25, "TF"),
                    ])
                } else if stop.pass {
                    record(&[(0, "LI"), (2, place), (20, &working), (25, "00000000")])
                } else {
                    record(&[
                        (0, "LI"),
                        (2, place),
                        (10, &working),
                        (15, &working),
                        (25, &public),
                        (29, &public),
                        (33, &platform),
                        (42, stop.activity),
                    ])
                };
                writeln!(text, "{line}").unwrap();
            }
        }
        text
    }

    fn write(&self, root: &std::path::Path) {
        const A_WATRLMN: &str = "A    LONDON WATERLOO               3WATRLMNWAT   WAT15312 6179815";
        let dir = root.join(DELIVERY);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("RJTTF942MCA.txt"), self.mca()).unwrap();
        std::fs::write(dir.join("RJTTF942MSN.txt"), format!("{A_WATRLMN}\n")).unwrap();
        std::fs::write(
            dir.join("RJTTF942ALF.txt"),
            "M=WALK,O=EUS,D=WAT,T=25,S=0001,E=2359,P=4,R=0000001\n",
        )
        .unwrap();
        std::fs::write(dir.join(common::schedule_delivery::COMPLETE_MARKER), b"").unwrap();
    }
}

fn date(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).unwrap()
}

fn noon(today: NaiveDate) -> test_clock::Pin {
    test_clock::pin(today.and_hms_opt(12, 0, 0).unwrap().and_utc())
}

fn config(root: &std::path::Path, skip: bool) -> Config {
    let mut config = test_config();
    config.storage_dir = root.to_path_buf();
    config.forward_publish_days = 5;
    config.skip_unchanged_dates = skip;
    config
}

/// What a run knows when an earlier delivery completed.
fn after_an_earlier_delivery() -> PublishState {
    PublishState {
        last_processed_delivery: Some(EARLIER_DELIVERY.to_string()),
        ..PublishState::default()
    }
}

/// One publish by a fresh process.
async fn run(sink: &impl PublishSink, config: &Config) -> CycleReport {
    poll_once(sink, config, &mut after_an_earlier_delivery())
        .await
        .unwrap()
}

// ---------------------------------------------------------------------
// Against the recording sink
// ---------------------------------------------------------------------

const TODAY: (i32, u32, u32) = (2031, 3, 12);

/// A fixture every date of which has trains, its clock, and its folder.
fn fixture() -> (Timetable, test_clock::Pin, tempfile::TempDir) {
    let today = date(TODAY.0, TODAY.1, TODAY.2);
    let mut timetable = Timetable::random(&mut Rng(1), today);
    let all_week = &mut timetable.schedules[0];
    all_week.stp = 'P';
    all_week.from = today - chrono::Duration::days(1);
    all_week.to = today + chrono::Duration::days(9);
    all_week.days = [true; 7];
    let root = tempfile::tempdir().unwrap();
    timetable.write(root.path());
    (timetable, noon(today), root)
}

fn dated_publishes(sink: &FakePublishSink) -> usize {
    sink.count(DESTINATION_DEPARTURES) + sink.count(CALLING_POINTS_FULL)
}

#[tokio::test]
async fn off_never_reads_or_stores_a_digest() {
    let (_, _clock, root) = fixture();
    let sink = FakePublishSink::new();
    for _ in 0..2 {
        sink.reset();
        run(&sink, &config(root.path(), false)).await;
        assert_eq!(dated_publishes(&sink), 12, "6 dates of both products");
        assert_eq!(sink.count(DIGESTS) + sink.count(TABLE_CONTENT), 0);
        assert_eq!(
            sink.digest_dates(DatedProduct::CallingPointsFull),
            [] as [NaiveDate; 0]
        );
    }
}

#[tokio::test]
async fn an_unchanged_timetable_skips_every_date_and_still_records_its_publish() {
    let (_, _clock, root) = fixture();
    let sink = FakePublishSink::new();
    let config = config(root.path(), true);
    run(&sink, &config).await;
    assert_eq!(dated_publishes(&sink), 12, "nothing stored yet");
    sink.reset();

    let report = run(&sink, &config).await;
    assert!(
        matches!(report, CycleReport::Published { .. }),
        "{report:?}"
    );
    assert_eq!(dated_publishes(&sink), 0);
    assert_eq!(sink.count(SERVICES), 6, "the other products still go");
    assert_eq!(
        sink.count(PUBLISHES),
        1,
        "the completion marker the readers and alerts watch"
    );
}

#[tokio::test]
async fn only_the_dates_a_change_touches_are_published() {
    let (mut timetable, _clock, root) = fixture();
    let sink = FakePublishSink::new();
    let config = config(root.path(), true);
    run(&sink, &config).await;
    sink.reset();

    // Cancelled for one day of the window.
    let day = date(TODAY.0, TODAY.1, TODAY.2 + 2);
    let mut cancelled = timetable.schedules[0].clone();
    (cancelled.stp, cancelled.from, cancelled.to) = ('C', day, day);
    timetable.schedules.push(cancelled);
    timetable.write(root.path());
    run(&sink, &config).await;
    for endpoint in [DESTINATION_DEPARTURES, CALLING_POINTS_FULL] {
        let calls = sink.calls_to(endpoint);
        assert_eq!(calls.len(), 1, "{endpoint}");
        assert!(
            calls[0].query.contains(&format!("service_date={day}"))
                || calls[0].body[0]["service_date"] == day.to_string()
        );
    }
}

/// Reference data is part of the departures (which name CRS codes), not of
/// the calling points (which name TIPLOCs).
#[tokio::test]
async fn a_station_code_change_republishes_the_rows_that_use_it() {
    let (mut timetable, _clock, root) = fixture();
    let sink = FakePublishSink::new();
    let config = config(root.path(), true);
    run(&sink, &config).await;
    sink.reset();
    let origin = timetable.schedules[0].stops[0].place;
    timetable.crs[origin] = (origin + 5) % PLACES.len();
    timetable.write(root.path());
    run(&sink, &config).await;
    assert_eq!(sink.count(DESTINATION_DEPARTURES), 6);
    assert_eq!(sink.count(CALLING_POINTS_FULL), 0);
}

#[tokio::test]
async fn a_forced_or_first_publish_skips_nothing() {
    let (_, _clock, root) = fixture();
    let sink = FakePublishSink::new();
    let mut config = config(root.path(), true);
    run(&sink, &config).await;
    sink.reset();
    config.force_full_publish = true;
    run(&sink, &config).await;
    assert_eq!(dated_publishes(&sink), 12, "forced by the setting");
    sink.reset();
    config.force_full_publish = false;
    poll_once(&sink, &config, &mut PublishState::default())
        .await
        .unwrap();
    assert_eq!(dated_publishes(&sink), 12, "the marker was cleared");
}

#[tokio::test]
async fn a_table_changed_behind_its_digest_is_published_again() {
    let (_, _clock, root) = fixture();
    let sink = FakePublishSink::new();
    let config = config(root.path(), true);
    run(&sink, &config).await;
    sink.reset();
    sink.change_table(
        DatedProduct::CallingPointsFull,
        date(TODAY.0, TODAY.1, TODAY.2 + 1),
    );
    run(&sink, &config).await;
    assert_eq!(sink.count(CALLING_POINTS_FULL), 1);
    assert_eq!(sink.count(DESTINATION_DEPARTURES), 0);
}

/// The log is all a `CronJob` run leaves: one line for each product.
#[tokio::test]
async fn each_product_logs_what_became_of_its_dates() {
    // With one dispatcher alive, a callsite first reached by a parallel test
    // without a subscriber is cached as disabled for every thread. Two more
    // keep that shortcut off.
    let _others = [
        tracing::Dispatch::new(tracing_subscriber::registry()),
        tracing::Dispatch::new(tracing_subscriber::registry()),
    ];
    let (_, _clock, root) = fixture();
    let sink = FakePublishSink::new();
    let config = config(root.path(), true);
    run(&sink, &config).await;
    sink.change_table(
        DatedProduct::CallingPointsFull,
        date(TODAY.0, TODAY.1, TODAY.2 + 1),
    );
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    run(&sink, &config).await;
    drop(guard);
    let log = std::fs::read_to_string(log.path()).unwrap();
    let line = |product: DatedProduct| {
        let name = format!("product=\"{}\" skipped=", product.table());
        let lines: Vec<_> = log.lines().filter(|line| line.contains(&name)).collect();
        assert_eq!(lines.len(), 1, "{log}");
        lines[0].to_owned()
    };
    let departures = line(DatedProduct::DestinationDepartures);
    assert!(
        departures.contains("skipped=6 changed=0 unchanged=0 mismatched=0"),
        "{departures}"
    );
    let calls = line(DatedProduct::CallingPointsFull);
    assert!(
        calls.contains("skipped=5 changed=1 unchanged=0 mismatched=1"),
        "{calls}"
    );
}

#[tokio::test]
async fn a_failed_read_publishes_in_full() {
    let (_, _clock, root) = fixture();
    let sink = FakePublishSink::new();
    let config = config(root.path(), true);
    run(&sink, &config).await;
    for endpoint in [DIGESTS, TABLE_CONTENT] {
        sink.reset();
        sink.fail(endpoint, u64::MAX, Fail::Transient);
        let report = run(&sink, &config).await;
        assert!(
            matches!(report, CycleReport::Published { .. }),
            "{report:?}"
        );
        assert_eq!(dated_publishes(&sink), 12, "{endpoint}");
    }
}

#[tokio::test]
async fn a_failed_final_chunk_stores_no_digest_and_past_dates_lose_theirs() {
    let (_, clock, root) = fixture();
    let sink = FakePublishSink::new();
    let config = config(root.path(), true);
    sink.fail_final_chunks(CALLING_POINTS_FULL, u64::MAX, Fail::Transient);
    run(&sink, &config).await;
    assert_eq!(
        sink.digest_dates(DatedProduct::CallingPointsFull),
        [] as [NaiveDate; 0]
    );
    sink.reset();
    run(&sink, &config).await;
    assert_eq!(sink.digest_dates(DatedProduct::CallingPointsFull).len(), 6);

    drop(clock);
    let tomorrow = date(TODAY.0, TODAY.1, TODAY.2 + 1);
    let _clock = noon(tomorrow);
    sink.reset();
    run(&sink, &config).await;
    let dates = sink.digest_dates(DatedProduct::CallingPointsFull);
    assert_eq!((dates.len(), dates[0]), (6, tomorrow));
    assert_eq!(
        sink.count(CALLING_POINTS_FULL),
        1,
        "the date that entered the window"
    );
}

/// The rows of an empty window are refused as before, even with a digest
/// of an empty date stored.
#[tokio::test]
async fn an_empty_window_is_refused_not_skipped() {
    let (mut timetable, _clock, root) = fixture();
    let sink = FakePublishSink::new();
    let config = config(root.path(), true);
    // Only the first date has a train: the others are published empty.
    let today = date(TODAY.0, TODAY.1, TODAY.2);
    timetable.schedules.truncate(1);
    (timetable.schedules[0].from, timetable.schedules[0].to) = (today, today);
    timetable.write(root.path());
    run(&sink, &config).await;
    sink.reset();
    timetable.schedules.clear();
    timetable.write(root.path());
    let report = run(&sink, &config).await;
    assert!(matches!(report, CycleReport::Settled { .. }), "{report:?}");
    assert_eq!(dated_publishes(&sink), 0, "nothing cleared");
}

/// The index iterates in a different order every time it is built; the
/// digest must not.
#[test]
fn a_digest_does_not_depend_on_the_index_order() {
    let (mut timetable, _clock, _root) = fixture();
    let today = date(TODAY.0, TODAY.1, TODAY.2);
    let crs: HashMap<String, String> = PLACES
        .iter()
        .enumerate()
        .map(|(i, place)| ((*place).to_string(), format!("Z{}", i / 2)))
        .collect();
    let digests: Vec<_> = (0..8)
        .map(|_| {
            timetable.schedules.rotate_left(1);
            let index = schedule_query::ScheduleIndex::from_text(&timetable.mca());
            let departures = sorted_departures(schedule_query::departures_by_destination_crs(
                &index,
                today.into(),
                common::time::ClockTime::MIN,
                &crs,
            ));
            let rows = departures.iter().flat_map(|(crs, departures)| {
                departures
                    .iter()
                    .map(move |d| crate::destination_departure_row(today, crs, d))
            });
            let mut uids: Vec<&str> = index.uids().collect();
            uids.sort_unstable();
            let calls = crate::calling_point_rows_of(&index, uids.into_iter(), today);
            let departures =
                DateContent::of(DatedProduct::DestinationDepartures, today, rows).unwrap();
            let calls = DateContent::of(DatedProduct::CallingPointsFull, today, calls).unwrap();
            assert!(
                departures.rows > 0 && calls.rows > 0,
                "{departures:?} {calls:?}"
            );
            (departures.digest, calls.digest)
        })
        .collect();
    assert!(digests.windows(2).all(|pair| pair[0] == pair[1]));
}

#[test]
fn a_value_postgres_would_write_differently_is_never_skipped() {
    let row = |tiploc: &str, at: &str| {
        serde_json::json!({
            "service_date": "2031-03-12", "uid": "Z00001", "seq": 0, "tiploc": tiploc,
            "kind": "origin", "booked_departure": at, "day_offset": 0,
        })
    };
    let table = |row| {
        DateContent::of(
            DatedProduct::CallingPointsFull,
            date(2031, 3, 12),
            std::iter::once(row),
        )
        .unwrap()
        .table
    };
    assert!(table(row("ZZUDAA", "08:00:30")).is_some());
    assert!(table(row("ZZ\u{1f}AA", "08:00:30")).is_none());
    assert!(table(row("ZZUDAA", "08:00:30.5")).is_none());
}

// ---------------------------------------------------------------------
// Against Postgres
// ---------------------------------------------------------------------

mod db_tests {
    use super::*;
    use crate::sink::DbSink;
    use crate::sink::db::fault::{self, Fault};

    /// Every table a delivery's dates are published to.
    const DATED_TABLES: [&str; 8] = [
        "schedule_destination_departures",
        "schedule_calling_points_full",
        "schedule_services",
        "schedule_turnarounds",
        "schedule_associations",
        "schedule_network_departures",
        "schedule_line_population",
        "line_train_summaries",
    ];
    /// And those that hold no dates.
    const WHOLE_TABLES: [&str; 4] = [
        "stanox_crs",
        "tiploc_crs",
        "tiploc_locations",
        "fixed_links",
    ];

    async fn pool() -> sqlx::PgPool {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        sqlx::PgPool::connect(&url).await.expect("connect")
    }

    /// The published rows of `from..=to` in every table, as text.
    async fn tables(pool: &sqlx::PgPool, from: NaiveDate, to: NaiveDate) -> Vec<String> {
        let mut all = Vec::new();
        for table in DATED_TABLES.iter().chain(&WHOLE_TABLES) {
            let filter = if WHOLE_TABLES.contains(table) {
                "$1::date IS NOT NULL AND $2::date IS NOT NULL"
            } else {
                "service_date BETWEEN $1 AND $2"
            };
            // These two hold a JSON array in the index's own order, which
            // differs between any two publishes, skipping or not.
            let list = match *table {
                "schedule_line_population" => Some("population"),
                "schedule_network_departures" => Some("departures"),
                _ => None,
            };
            let sorted = list.map_or(String::new(), |column| {
                format!(
                    "|| jsonb_build_object('{column}', (SELECT jsonb_agg(e ORDER BY e::text) \
                     FROM jsonb_array_elements(t.{column}) e))"
                )
            });
            let rows: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT '{table} ' || (to_jsonb(t) - 'updated_at' - 'id' {sorted})::text \
                 FROM {table} t \
                 WHERE {filter} ORDER BY 1"
            ))
            .bind(from)
            .bind(to)
            .fetch_all(pool)
            .await
            .expect("read a table");
            all.extend(rows);
        }
        all
    }

    async fn clear(pool: &sqlx::PgPool, from: NaiveDate, to: NaiveDate) {
        for table in DATED_TABLES.iter().chain(&["schedule_publish_digests"]) {
            sqlx::query(&format!(
                "DELETE FROM {table} WHERE service_date BETWEEN $1 AND $2"
            ))
            .bind(from)
            .bind(to)
            .execute(pool)
            .await
            .expect("clear");
        }
    }

    /// The reference tables as they were, put back at the end.
    struct Reference(Vec<serde_json::Value>);

    impl Reference {
        async fn take(pool: &sqlx::PgPool) -> Self {
            let mut tables = Vec::new();
            for table in WHOLE_TABLES {
                tables.push(
                    sqlx::query_scalar(&format!(
                        "SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM {table} t"
                    ))
                    .fetch_one(pool)
                    .await
                    .expect("snapshot"),
                );
            }
            Self(tables)
        }

        async fn restore(&self, pool: &sqlx::PgPool) {
            let mut tx = pool.begin().await.unwrap();
            for (table, rows) in WHOLE_TABLES.iter().zip(&self.0) {
                sqlx::query(&format!("DELETE FROM {table}"))
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                sqlx::query(&format!(
                    "INSERT INTO {table} SELECT * FROM jsonb_populate_recordset(NULL::{table}, $1)"
                ))
                .bind(rows)
                .execute(&mut *tx)
                .await
                .unwrap();
            }
            tx.commit().await.unwrap();
        }
    }

    /// The rows only one side has.
    fn differences(full: &[String], skipping: &[String]) -> Vec<String> {
        let only = |a: &[String], b: &[String], side: &str| -> Vec<String> {
            a.iter()
                .filter(|row| !b.contains(row))
                .map(|row| format!("{side}: {row}"))
                .collect()
        };
        let mut rows = only(full, skipping, "only in full");
        rows.extend(only(skipping, full, "only when skipping"));
        rows
    }

    /// The completion marker these runs wrote, best effort: the service's
    /// own role may not delete it.
    async fn forget_marker(pool: &sqlx::PgPool) {
        let _ = sqlx::query("DELETE FROM schedule_reference_publishes WHERE delivery = $1")
            .bind(DELIVERY)
            .execute(pool)
            .await;
    }

    /// Forgets the rows of the products that never delete any: a
    /// station's board or a line's population stays when a later delivery
    /// has none for it, so what an earlier publish left would otherwise be
    /// compared.
    async fn clear_kept_products(pool: &sqlx::PgPool, from: NaiveDate, to: NaiveDate) {
        for table in [
            "schedule_network_departures",
            "schedule_line_population",
            "line_train_summaries",
        ] {
            sqlx::query(&format!(
                "DELETE FROM {table} WHERE service_date BETWEEN $1 AND $2"
            ))
            .bind(from)
            .bind(to)
            .execute(pool)
            .await
            .expect("clear");
        }
    }

    async fn digest_count(pool: &sqlx::PgPool, from: NaiveDate, to: NaiveDate) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM schedule_publish_digests WHERE service_date BETWEEN $1 AND $2",
        )
        .bind(from)
        .bind(to)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn with_line(mut config: Config) -> Config {
        config.lines = common::config::LineCatalogue(vec![common::LineDefinition {
            id: LINE_ID.to_string(),
            name: LINE_ID.to_string(),
            mode: "rail".to_string(),
            category: "national-rail".to_string(),
            operators: vec![],
            stations: ["ZAU", "ZBU", "ZCU"]
                .map(|crs| common::Station {
                    crs: crs.to_string(),
                    tiploc: None,
                    role: "major".to_string(),
                    segment: None,
                })
                .to_vec(),
            sample_stations: vec![],
            match_keywords: vec![],
            excluded_keywords: vec![],
            severity_overrides: HashMap::new(),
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

    /// One timetable of a run, and the day it is published on.
    struct Step {
        today: NaiveDate,
        forward: i64,
        timetable: Timetable,
    }

    fn steps(seed: u64, start: NaiveDate, count: usize) -> Vec<Step> {
        let mut rng = Rng(seed);
        let mut today = start;
        let mut timetable = Timetable::random(&mut rng, today);
        (0..count)
            .map(|_| {
                if rng.one_in(4) {
                    today += chrono::Duration::days(1);
                }
                for _ in 0..rng.below(4) {
                    timetable.change(&mut rng, today);
                }
                let forward = 3 + i64::try_from(rng.below(4)).unwrap();
                // A delivery with no train in the whole window is refused.
                while !timetable.runs_between(today, forward) {
                    timetable.add_train(&mut rng, today);
                }
                Step {
                    today,
                    forward,
                    timetable: timetable.clone(),
                }
            })
            .collect()
    }

    /// What goes wrong before a step's publish completes.
    async fn mishap(
        pool: &sqlx::PgPool,
        rng: &mut Rng,
        config: &Config,
        other: &Step,
        root: &std::path::Path,
    ) {
        let sink = DbSink::new(pool.clone(), &config.lines);
        match rng.below(6) {
            // Killed at any chunk, before or after Postgres commits it.
            0 | 1 => {
                let fault = if rng.one_in(2) {
                    Fault::Before
                } else {
                    Fault::After
                };
                fault::at_part(rng.below(14), fault);
                run(&sink, config).await;
                fault::clear();
            }
            // Rolled back: a release without the switch publishes something
            // else, and perhaps dies part way too.
            2 => {
                other.timetable.write(root);
                let mut off = with_line(super::config(root, false));
                off.forward_publish_days = config.forward_publish_days;
                off.publish_retry = config.publish_retry;
                if rng.one_in(2) {
                    fault::at_part(rng.below(14), Fault::After);
                }
                run(&sink, &off).await;
                fault::clear();
            }
            // Something else writes to a table.
            3 => {
                let table = [
                    "schedule_destination_departures",
                    "schedule_calling_points_full",
                ][rng.below(2)];
                let change = [
                    format!("UPDATE {table} SET day_offset = day_offset + 1"),
                    format!("DELETE FROM {table}"),
                ];
                sqlx::query(&format!(
                    "{} WHERE ctid IN (SELECT ctid FROM {table} WHERE service_date BETWEEN $1 \
                     AND $2 ORDER BY random() LIMIT 1)",
                    change[rng.below(2)]
                ))
                .bind(other.today)
                .bind(other.today + chrono::Duration::days(2))
                .execute(pool)
                .await
                .unwrap();
            }
            _ => {}
        }
    }

    /// The proof: one run of timetables published with the switch on, dates
    /// skipped, processes killed, releases rolled back and rows edited on
    /// the way; and the same run published in full with it off. After every
    /// completed publish the tables must be the same.
    ///
    /// `SCHEDULE_UNCHANGED_STEPS` sets how many timetables each run has.
    #[tokio::test]
    #[ignore = "requires a live database; run with DATABASE_URL set and --ignored"]
    async fn skipping_leaves_the_tables_a_full_publish_leaves() {
        test_chunk_rows::set(17);
        let pool = pool().await;
        let reference = Reference::take(&pool).await;
        let count = std::env::var("SCHEDULE_UNCHANGED_STEPS")
            .ok()
            .and_then(|steps| steps.parse().ok())
            .unwrap_or(10);
        let mut skipped = 0;
        let mut failures = Vec::new();
        // Across the spring and autumn clock changes, and the new year.
        for (seed, start) in [
            (1, date(2031, 3, 27)),
            (2, date(2031, 10, 23)),
            (3, date(2031, 12, 29)),
        ] {
            let steps = steps(seed, start, count);
            let last = steps.last().unwrap().today + chrono::Duration::days(10);
            let first = start - chrono::Duration::days(1);
            let mut results: Vec<Vec<Vec<String>>> = Vec::new();
            for skip in [false, true] {
                clear(&pool, first, last).await;
                reference.restore(&pool).await;
                let mut rng = Rng(seed ^ 0xff);
                let mut after = Vec::new();
                for (i, step) in steps.iter().enumerate() {
                    let _clock = noon(step.today);
                    let root = tempfile::tempdir().unwrap();
                    let mut config = with_line(config(root.path(), skip));
                    config.forward_publish_days = step.forward;
                    config.publish_retry.attempts = 1;
                    step.timetable.write(root.path());
                    if skip {
                        let other = &steps[rng.below(i + 1)];
                        mishap(&pool, &mut rng, &config, other, root.path()).await;
                        skipped_dates::take();
                        step.timetable.write(root.path());
                    }
                    clear_kept_products(&pool, first, last).await;
                    let sink = DbSink::new(pool.clone(), &config.lines);
                    let report = run(&sink, &config).await;
                    assert!(
                        matches!(report, CycleReport::Published { .. }),
                        "{report:?}"
                    );
                    skipped += skipped_dates::take();
                    let to = step.today + chrono::Duration::days(step.forward);
                    after.push(tables(&pool, step.today, to).await);
                }
                results.push(after);
            }
            assert!(results[0].iter().all(|tables| tables.len() > 50));
            for (i, (full, skipping)) in results[0].iter().zip(&results[1]).enumerate() {
                let rows = differences(full, skipping);
                if !rows.is_empty() {
                    failures.push(format!("seed {seed}, step {i}: {rows:#?}"));
                }
            }
            clear(&pool, first, last).await;
        }
        reference.restore(&pool).await;
        forget_marker(&pool).await;
        assert!(failures.is_empty(), "{failures:#?}");
        assert!(skipped > 3 * count, "only {skipped} dates skipped");
        eprintln!("{} timetables, {skipped} dates skipped", 3 * count);
    }

    /// With the switch off the digest table is never written, and turning it
    /// on again after a spell off skips nothing it shouldn't: the digest
    /// from before still matches, the table does not.
    #[tokio::test]
    #[ignore = "requires a live database; run with DATABASE_URL set and --ignored"]
    async fn a_digest_from_before_a_rollback_is_not_trusted() {
        let pool = pool().await;
        let reference = Reference::take(&pool).await;
        let today = date(2032, 5, 3);
        let to = today + chrono::Duration::days(9);
        let _clock = noon(today);
        clear(&pool, today, to).await;
        let root = tempfile::tempdir().unwrap();
        let on = config(root.path(), true);
        let off = config(root.path(), false);
        let sink = DbSink::new(pool.clone(), &[]);
        let first = Timetable::random(&mut Rng(11), today);
        let second = Timetable::random(&mut Rng(12), today);

        first.write(root.path());
        run(&sink, &off).await;
        assert_eq!(digest_count(&pool, today, to).await, 0, "off stores none");
        let expected = tables(&pool, today, to).await;
        run(&sink, &on).await;
        assert_eq!(digest_count(&pool, today, to).await, 12);
        second.write(root.path());
        run(&sink, &off).await;
        assert_ne!(tables(&pool, today, to).await, expected);
        first.write(root.path());
        clear_kept_products(&pool, today, to).await;
        run(&sink, &on).await;
        let found = tables(&pool, today, to).await;
        clear(&pool, today, to).await;
        reference.restore(&pool).await;
        forget_marker(&pool).await;
        let rows = differences(&expected, &found);
        assert!(rows.is_empty(), "{rows:#?}");
    }

    /// Two publishers at once (a lost run lock): whatever they leave, the
    /// next publish puts right.
    #[tokio::test]
    #[ignore = "requires a live database; run with DATABASE_URL set and --ignored"]
    async fn a_publish_after_two_at_once_leaves_the_right_tables() {
        test_chunk_rows::set(5);
        let pool = pool().await;
        let reference = Reference::take(&pool).await;
        let today = date(2032, 6, 7);
        let to = today + chrono::Duration::days(9);
        let _clock = noon(today);
        let roots = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let configs = [config(roots[0].path(), true), config(roots[1].path(), true)];
        let sinks = [
            DbSink::new(pool.clone(), &[]),
            DbSink::new(pool.clone(), &[]),
        ];
        for round in 0..6 {
            clear(&pool, today, to).await;
            let base = Timetable::random(&mut Rng(100 + round), today);
            let mut changed = base.clone();
            let mut rng = Rng(round);
            for _ in 0..4 {
                changed.change(&mut rng, today);
            }
            base.write(roots[0].path());
            changed.write(roots[1].path());
            run(&sinks[0], &configs[0]).await;
            let expected = tables(&pool, today, today + chrono::Duration::days(5)).await;
            // Either may fail (a refused final chunk, a deadlock).
            let _ = tokio::join!(run(&sinks[0], &configs[0]), run(&sinks[1], &configs[1]));
            clear_kept_products(&pool, today, to).await;
            let report = run(&sinks[0], &configs[0]).await;
            assert!(
                matches!(report, CycleReport::Published { .. }),
                "{report:?}"
            );
            let found = tables(&pool, today, today + chrono::Duration::days(5)).await;
            let rows = differences(&expected, &found);
            assert!(rows.is_empty(), "round {round}: {rows:#?}");
        }
        clear(&pool, today, to).await;
        reference.restore(&pool).await;
        forget_marker(&pool).await;
    }

    /// The check covers every column the tables have.
    #[tokio::test]
    #[ignore = "requires a live database; run with DATABASE_URL set and --ignored"]
    async fn the_table_check_covers_every_column() {
        let pool = pool().await;
        for product in PRODUCTS {
            let mut found: Vec<String> = sqlx::query_scalar(
                "SELECT attname::text FROM pg_attribute WHERE attrelid = $1::regclass \
                 AND attnum > 0 AND NOT attisdropped AND attname <> 'service_date'",
            )
            .bind(product.table())
            .fetch_all(&pool)
            .await
            .unwrap();
            let mut checked = table_columns(product).to_vec();
            found.sort_unstable();
            checked.sort_unstable();
            assert_eq!(found, checked, "{}", product.table());
        }
    }

    /// **Manual measurement, not a regular test.** Publishes the deliveries
    /// `SCHEDULE_UNCHANGED_MEASURE` names (storage directories separated by
    /// `:`, each with one delivery, made as `publish_memory_harness` says),
    /// one after another as fresh processes would, with the switch as
    /// `SCHEDULE_UNCHANGED_MEASURE_SKIP` says, and prints what each cost.
    /// Needs a Postgres of its own: the counts are the whole server's.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "manual measurement: needs SCHEDULE_UNCHANGED_MEASURE, see the doc"]
    async fn measure_what_skipping_saves() {
        // CI runs every `--ignored` test; with nothing to measure this
        // passes as a no-op.
        let Ok(storages) = std::env::var("SCHEDULE_UNCHANGED_MEASURE") else {
            eprintln!("SCHEDULE_UNCHANGED_MEASURE is not set; nothing to measure");
            return;
        };
        let skip = std::env::var("SCHEDULE_UNCHANGED_MEASURE_SKIP").as_deref() == Ok("true");
        let pool = pool().await;
        let _clock = noon(date(2026, 10, 1));
        for storage in storages.split(':') {
            let mut config = config(std::path::Path::new(storage), skip);
            config.forward_publish_days = 7;
            sqlx::query("CHECKPOINT").execute(&pool).await.unwrap();
            // Zeroes this process's peak (`VmHWM`), so each has its own.
            std::fs::write("/proc/self/clear_refs", "5").unwrap();
            let before = counts(&pool).await;
            let started = std::time::Instant::now();
            run(&DbSink::new(pool.clone(), &[]), &config).await;
            let took = started.elapsed();
            let after = counts(&pool).await;
            eprintln!(
                "{storage}: {took:.1?}, peak {} MiB, {} of 16 dates skipped",
                ds_runtime::heap::peak_resident_set_bytes().unwrap_or(0) >> 20,
                skipped_dates::take(),
            );
            for ((name, before), (_, after)) in before.iter().zip(&after) {
                eprintln!("    {name}: {}", after - before);
            }
        }
    }

    /// The server's WAL bytes, and the rows inserted, updated or deleted in
    /// each table a publish touches.
    async fn counts(pool: &sqlx::PgPool) -> Vec<(String, i64)> {
        // Sessions report their counts at most once a second.
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        sqlx::query_as(
            "SELECT 'wal bytes', (pg_current_wal_insert_lsn() - '0/0'::pg_lsn)::bigint \
             UNION ALL (SELECT relname::text, n_tup_ins + n_tup_upd + n_tup_del \
             FROM pg_stat_user_tables WHERE relname LIKE 'schedule\\_%' ORDER BY 1)",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }
}
