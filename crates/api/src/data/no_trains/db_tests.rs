//! Database tests for which lines have no trains on a day, one throwaway
//! database per test: what counts as no trains, what is never read as that,
//! the hours after midnight, the next day with trains, and the routes.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use super::*;
use crate::data::line_train_summaries::upsert_population_with_summaries;

/// The busy line's calls, in the planner's calling points.
const BUSY_CALLS: [(&str, &str); 2] = [("NTXT", "09:00"), ("NTYT", "09:30")];
/// Calls at two stations of the line under test.
const BOTH: [(&str, &str); 2] = [("NTAT", "09:00"), ("NTBT", "09:10")];
/// A line with trains every day, so that the days are not all empty.
const BUSY: &str = "nt-busy";
/// The line under test: NTA - NTB - NTC.
const LINE: &str = "nt-weekly";
/// Another line, with a timetable only where a test publishes one.
const OTHER: &str = "nt-other";

/// Wednesday.
fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 1, 7).expect("date")
}

fn after(days: u64) -> NaiveDate {
    day() + chrono::Days::new(days)
}

fn yesterday() -> NaiveDate {
    day() - chrono::Days::new(1)
}

/// `day()` at `HH:MM` (London is on GMT).
fn at(time: &str) -> DateTime<Utc> {
    format!("2026-01-07T{time}:00Z").parse().expect("instant")
}

fn line(id: &str, stations: &[&str]) -> common::LineDefinition {
    let stations: Vec<String> = stations
        .iter()
        .map(|crs| format!("[[stations]]\ncrs = \"{crs}\"\nrole = \"major\"\n"))
        .collect();
    toml::from_str(&format!(
        "id = \"{id}\"\nname = \"{id}\"\nmode = \"national-rail\"\ncategory = \"regional\"\n\
         operators = [\"NT\"]\n{}",
        stations.concat()
    ))
    .expect("line definition")
}

fn lines() -> Vec<common::LineDefinition> {
    vec![
        line(BUSY, &["NTX", "NTY"]),
        line(LINE, &["NTA", "NTB", "NTC"]),
        line(OTHER, &["NTA", "NTC"]),
    ]
}

/// A train calling at each `(tiploc, time, day offset)`; no time is a pass.
fn train(uid: &str, scope: &str, status: &str, calls: &[(&str, Option<&str>, u8)]) -> Value {
    let points: Vec<Value> = calls
        .iter()
        .map(|(tiploc, time, day)| {
            let time = time.map(|t| format!("{t}:00"));
            json!({
                "tiploc": tiploc, "kind": "Intermediate",
                "booked_arrival": time, "booked_departure": time,
                "public_arrival": time, "public_departure": time,
                "is_half_minute_arrival": false, "is_half_minute_departure": false,
                "day_offset": day,
            })
        })
        .collect();
    json!({
        "uid": uid, "calling_points": points, "operator_atoc": "NT",
        "train_status": status, "scope": scope, "direction": "down",
    })
}

fn own(uid: &str) -> Value {
    train(
        uid,
        "line",
        "P",
        &[("NTAT", Some("09:00"), 0), ("NTCT", Some("09:30"), 0)],
    )
}

async fn publish(pool: &PgPool, id: &str, date: NaiveDate, population: Value) {
    let lines = lines();
    upsert_population_with_summaries(
        pool,
        lines.iter().find(|line| line.id == id),
        id,
        date,
        population.to_string().into_boxed_str(),
    )
    .await
    .expect("publish");
}

/// The crosswalk, and the busy line's trains from yesterday to tomorrow,
/// which the planner's calling points have as well.
async fn seed(pool: &PgPool) {
    for crs in ["NTA", "NTB", "NTC", "NTX", "NTY"] {
        sqlx::query(
            "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
             VALUES ($1, $2, $1, '00000', 0)",
        )
        .bind(format!("{crs}T"))
        .bind(crs)
        .execute(pool)
        .await
        .expect("seed crosswalk");
    }
    for date in [yesterday(), day(), after(1)] {
        let calls = [("NTXT", Some("09:00"), 0), ("NTYT", Some("09:30"), 0)];
        publish(
            pool,
            BUSY,
            date,
            json!([train("BUSY", "line", "P", &calls)]),
        )
        .await;
        calling_points(pool, date, "BUSY", &BUSY_CALLS).await;
    }
}

/// The catalogue with a station more on the line under test.
fn moved() -> Vec<common::LineDefinition> {
    vec![
        line(BUSY, &["NTX", "NTY"]),
        line(LINE, &["NTA", "NTB", "NTC", "NTX"]),
        line(OTHER, &["NTA", "NTC"]),
    ]
}

fn app(pool: &PgPool, lines: Vec<common::LineDefinition>) -> App {
    let mut app = crate::test_support::inert_app(pool.clone());
    Arc::get_mut(&mut app)
        .expect("a fresh app is unshared")
        .config
        .lines = crate::data::config::LineCatalogue(lines);
    app
}

/// What `app` says of the line now, once its background search is done.
async fn searched(app: &App) -> Option<NoTrains> {
    today(app, [LINE]).await;
    let date = crate::routes::london_now().date_naive();
    if !app.no_trains.today(app, date).await.lines.is_empty() {
        for _ in 0..400 {
            let running = app
                .no_trains
                .search
                .lock()
                .expect("search")
                .as_ref()
                .is_none_or(|search| matches!(search.state, SearchState::Running));
            if !running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    today(app, [LINE]).await.get(LINE).copied()
}

/// What is said of the line at `time`, from a fresh app.
async fn said(pool: &PgPool, time: &str) -> Option<NoTrains> {
    let _now = crate::routes::pin_london_now_for_tests(at(time));
    searched(&app(pool, lines())).await
}

/// One calling point per `(tiploc, HH:MM)` of a train on `date`.
async fn calling_points(pool: &PgPool, date: NaiveDate, uid: &str, calls: &[(&str, &str)]) {
    for (seq, (tiploc, time)) in calls.iter().enumerate() {
        sqlx::query(
            "INSERT INTO schedule_calling_points_full (service_date, uid, seq, tiploc, kind, \
                 day_offset, public_arrival, public_departure) \
             VALUES ($1, $2, $3, $4, 'intermediate', 0, $5::time, $5::time)",
        )
        .bind(date)
        .bind(uid)
        .bind(i16::try_from(seq).expect("seq"))
        .bind(tiploc)
        .bind(chrono::NaiveTime::parse_from_str(time, "%H:%M").expect("time"))
        .execute(pool)
        .await
        .expect("seed calling points");
    }
}

#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn an_empty_published_day_has_no_trains_and_the_next_can_be_tomorrow(pool: PgPool) {
    seed(&pool).await;
    publish(&pool, LINE, yesterday(), json!([])).await;
    publish(&pool, LINE, day(), json!([])).await;
    let mut expected = NoTrains {
        date: day(),
        next_date: None,
        buses: false,
    };
    assert_eq!(said(&pool, "12:00").await, Some(expected));

    publish(&pool, LINE, after(1), json!([own("C1")])).await;
    expected.next_date = Some(after(1));
    assert_eq!(said(&pool, "12:00").await, Some(expected));

    publish(&pool, LINE, day(), json!([own("C1")])).await;
    assert_eq!(said(&pool, "12:00").await, None);
}

#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn a_timetable_that_is_missing_or_unreadable_says_nothing(pool: PgPool) {
    seed(&pool).await;
    publish(&pool, LINE, yesterday(), json!([])).await;
    assert_eq!(said(&pool, "12:00").await, None, "no timetable for the day");

    // A uid listed twice can't be stored as summaries.
    let passing = train("C1", "touch", "P", &[("NTAT", Some("09:00"), 0)]);
    publish(&pool, LINE, day(), json!([passing, passing])).await;
    assert_eq!(said(&pool, "12:00").await, None, "no summaries");

    let mut unscoped = passing.clone();
    unscoped.as_object_mut().expect("object").remove("scope");
    publish(&pool, LINE, day(), json!([unscoped])).await;
    assert_eq!(said(&pool, "12:00").await, None, "no membership");

    publish(&pool, LINE, day(), json!([passing])).await;
    assert!(said(&pool, "12:00").await.is_some());
    let _now = crate::routes::pin_london_now_for_tests(at("12:00"));
    assert_eq!(
        searched(&app(&pool, moved())).await,
        None,
        "worked out for other stations"
    );
}

/// `schedule-reference` writes every line's day, empty, from a delivery
/// without schedules.
#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn a_day_without_any_services_says_nothing(pool: PgPool) {
    seed(&pool).await;
    publish(&pool, LINE, yesterday(), json!([])).await;
    publish(&pool, LINE, day(), json!([])).await;
    publish(&pool, BUSY, day(), json!([])).await;
    assert_eq!(said(&pool, "12:00").await, None);
}

#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn only_trains_between_two_of_its_stations_count(pool: PgPool) {
    seed(&pool).await;
    publish(&pool, LINE, yesterday(), json!([])).await;
    let both = [("NTAT", Some("09:00"), 0), ("NTBT", Some("09:10"), 0)];
    let one = [("NTAT", Some("09:00"), 0), ("NTBT", None, 0)];
    for (population, expected, why) in [
        (
            json!([train("C1", "shared", "P", &one)]),
            Some(false),
            "passes",
        ),
        (
            json!([train("C1", "touch", "P", &one)]),
            Some(false),
            "a hub call",
        ),
        (
            json!([train("C1", "shared", "P", &both)]),
            None,
            "another line's train",
        ),
        // As on a diversion, or with most stops left out.
        (
            json!([train("C1", "touch", "P", &both)]),
            None,
            "a train whose way along the line wasn't recognised",
        ),
        (
            json!([train("C1", "shared", "5", &both)]),
            Some(true),
            "a replacement bus",
        ),
        (
            json!([train("C1", "touch", "B", &both)]),
            Some(true),
            "a bus by road",
        ),
        (
            json!([
                train("C1", "shared", "5", &both),
                train("C2", "shared", "1", &both)
            ]),
            None,
            "a bus and a train",
        ),
        (json!([train("C1", "touch", "S", &both)]), None, "a ferry"),
    ] {
        publish(&pool, LINE, day(), population).await;
        assert_eq!(
            said(&pool, "12:00").await.map(|none| none.buses),
            expected,
            "{why}"
        );
    }
}

#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn after_midnight_it_waits_for_yesterdays_trains(pool: PgPool) {
    seed(&pool).await;
    publish(&pool, LINE, day(), json!([])).await;
    sqlx::query("DELETE FROM schedule_calling_points_full WHERE service_date = $1")
        .bind(yesterday())
        .execute(&pool)
        .await
        .expect("unpublish");
    // Yesterday's timetable isn't there.
    assert_eq!(said(&pool, "11:59").await, None);
    assert!(said(&pool, "12:00").await.is_some());
    calling_points(&pool, yesterday(), "BUSY", &BUSY_CALLS).await;

    // The last train is due off the line at 23:40, and may be 3 hours late.
    // It counts whatever its scope, and for whatever stations it was.
    let late = [("NTAT", Some("23:20"), 0), ("NTCT", Some("23:40"), 0)];
    for scope in ["line", "touch"] {
        publish(
            &pool,
            LINE,
            yesterday(),
            json!([train("C1", scope, "P", &late)]),
        )
        .await;
        assert_eq!(said(&pool, "02:39").await, None, "{scope}");
        assert!(said(&pool, "02:40").await.is_some(), "{scope}");
    }
    sqlx::query("UPDATE line_train_summaries SET derivation = 'old' WHERE service_date = $1")
        .bind(yesterday())
        .execute(&pool)
        .await
        .expect("age");
    assert_eq!(said(&pool, "02:39").await, None);
    assert!(said(&pool, "02:40").await.is_some());

    // An empty yesterday doesn't tell for which stations it was. The
    // planner's calling points do.
    publish(&pool, LINE, yesterday(), json!([])).await;
    assert!(said(&pool, "00:01").await.is_some());
    calling_points(&pool, yesterday(), "C1", &BOTH).await;
    assert_eq!(said(&pool, "11:59").await, None);
    assert!(said(&pool, "12:00").await.is_some());
}

/// A sleeper that left last night is one of today's trains to a passenger.
#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn a_train_of_last_night_that_calls_after_midnight_is_one_of_today(pool: PgPool) {
    seed(&pool).await;
    publish(&pool, LINE, day(), json!([])).await;
    let sleeper = [("NTAT", Some("23:50"), 0), ("NTCT", Some("00:40"), 1)];
    publish(
        &pool,
        LINE,
        yesterday(),
        json!([train("C1", "line", "P", &sleeper)]),
    )
    .await;
    assert_eq!(said(&pool, "12:00").await, None);
    let _now = crate::routes::pin_london_now_for_tests(at("12:00"));
    assert_eq!(on_date(&app(&pool, lines()), LINE, day()).await, None);
}

/// The line's own days are only kept for three days, so in a long closure
/// none of them has trains.
#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn a_closure_that_outlasts_the_kept_days_is_still_said(pool: PgPool) {
    seed(&pool).await;
    for date in [yesterday(), day(), after(1)] {
        publish(&pool, LINE, date, json!([])).await;
    }
    assert!(said(&pool, "00:01").await.is_some());
    let _now = crate::routes::pin_london_now_for_tests(at("12:00"));
    let app = app(&pool, lines());
    assert!(on_date(&app, LINE, yesterday()).await.is_some());
    assert!(on_date(&app, LINE, after(1)).await.is_some());
}

/// Neither an empty day nor summaries rewritten by `ds-migrate
/// backfill-line-train-summaries` tell for which stations the line's trains
/// were stored.
#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn a_day_stored_for_other_stations_says_nothing(pool: PgPool) {
    seed(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(at("12:00"));
    // The new station has the line's only trains.
    for date in [yesterday(), day(), after(1)] {
        calling_points(&pool, date, "C1", &[("NTAT", "09:00"), ("NTXT", "09:30")]).await;
    }
    let passing = train("C2", "touch", "P", &[("NTAT", Some("09:00"), 0)]);
    for population in [json!([]), json!([passing])] {
        for date in [yesterday(), day(), after(1)] {
            publish(&pool, LINE, date, population.clone()).await;
        }
        let definition = moved().into_iter().find(|line| line.id == LINE);
        for date in [yesterday(), day(), after(1)] {
            ds_store::schedule::summaries::rebuild_summaries(
                &pool,
                definition.as_ref(),
                LINE,
                date,
                true,
            )
            .await
            .expect("backfill");
        }
        let app = app(&pool, moved());
        assert_eq!(searched(&app).await, None);
        assert!(
            app.no_trains
                .today(&app, day())
                .await
                .lines
                .contains_key(LINE),
            "its own timetable looks empty"
        );
        assert_eq!(on_date(&app, LINE, day()).await, None);
        assert_eq!(on_date(&app, LINE, after(1)).await, None);
    }
}

/// Nothing is said before the search has checked the day.
#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn a_day_the_planner_does_not_have_says_nothing(pool: PgPool) {
    seed(&pool).await;
    publish(&pool, LINE, day(), json!([])).await;
    let _now = crate::routes::pin_london_now_for_tests(at("12:00"));
    sqlx::query("DELETE FROM schedule_calling_points_full WHERE service_date = $1")
        .bind(day())
        .execute(&pool)
        .await
        .expect("unpublish");
    let app = app(&pool, lines());
    assert_eq!(searched(&app).await, None);

    // The next delivery has it.
    calling_points(&pool, day(), "BUSY", &BUSY_CALLS).await;
    assert_eq!(searched(&app).await, None, "searched once per delivery");
    let deliver = async |delivery: &str| {
        ds_store::schedule::insert_schedule_reference_publish(&pool, delivery)
            .await
            .expect("deliver");
        let date = day();
        let today = app.no_trains.today(&app, date).await;
        app.no_trains
            .search(&pool, &app.config.lines, date, &today)
            .await;
    };
    deliver("one").await;
    assert!(searched(&app).await.is_some());

    // What was checked holds while a later search runs, and if it fails.
    sqlx::query("ALTER TABLE tiploc_crs RENAME TO away")
        .execute(&pool)
        .await
        .expect("break the search");
    deliver("two").await;
    assert!(searched(&app).await.is_some());
}

/// As from an old timetable, past the last date of its trains.
#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn most_lines_without_trains_says_nothing(pool: PgPool) {
    seed(&pool).await;
    publish(&pool, LINE, day(), json!([])).await;
    assert!(said(&pool, "12:00").await.is_some());
    publish(&pool, OTHER, day(), json!([])).await;
    assert_eq!(said(&pool, "12:00").await, None);
}

/// Tomorrow isn't always known when today is.
#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn tomorrow_is_searched_when_its_own_timetable_does_not_tell(pool: PgPool) {
    seed(&pool).await;
    sqlx::query("DELETE FROM schedule_line_population WHERE service_date = $1")
        .bind(after(1))
        .execute(&pool)
        .await
        .expect("unpublish");
    calling_points(&pool, after(1), "C1", &BOTH).await;
    calling_points(&pool, after(2), "C1", &BOTH).await;
    publish(&pool, LINE, day(), json!([])).await;
    let next = async || said(&pool, "12:00").await.expect("no trains").next_date;
    assert_eq!(next().await, Some(after(1)), "not published");

    publish(&pool, LINE, after(1), json!([own("C1")])).await;
    sqlx::query("UPDATE line_train_summaries SET derivation = 'old' WHERE service_date = $1")
        .bind(after(1))
        .execute(&pool)
        .await
        .expect("age");
    assert_eq!(next().await, Some(after(1)), "from an older catalogue");

    publish(&pool, LINE, after(1), json!([])).await;
    assert_eq!(next().await, Some(after(1)), "empty for other stations");
    sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'C1' AND service_date = $1")
        .bind(after(1))
        .execute(&pool)
        .await
        .expect("cancel");
    assert_eq!(next().await, Some(after(2)), "none tomorrow");
}

/// The timetable page works without it.
#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn a_day_is_read_once_a_minute_and_a_failure_is_left_out(pool: PgPool) {
    let _now = crate::routes::pin_london_now_for_tests(at("12:00"));
    seed(&pool).await;
    publish(&pool, LINE, day(), json!([])).await;
    publish(&pool, LINE, after(1), json!([])).await;
    let app = app(&pool, lines());
    assert_eq!(on_date(&app, "custom", after(1)).await, None);
    let none = on_date(&app, LINE, after(1)).await;
    assert_eq!(none.map(|none| none.date), Some(after(1)));

    publish(&pool, LINE, after(1), json!([own("C1")])).await;
    assert_eq!(on_date(&app, LINE, after(1)).await, none);

    pool.close().await;
    assert_eq!(on_date(&app, LINE, yesterday()).await, None);
    assert_eq!(on_date(&app, LINE, day()).await, None);
    assert!(today(&app, [LINE]).await.is_empty());
}

/// Only lines of the catalogue have a timetable.
#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn nothing_is_read_for_tfls_lines(pool: PgPool) {
    let _now = crate::routes::pin_london_now_for_tests(at("12:00"));
    let app = app(&pool, lines());
    assert!(today(&app, ["victoria"]).await.is_empty());
    assert!(app.no_trains.today.lock().await.is_none());
}

#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn the_next_day_is_searched_for_in_the_planners_timetable(pool: PgPool) {
    seed(&pool).await;
    let weekly = vec![line(LINE, &["NTA", "NTB", "NTC"])];
    let search = || search_next(&pool, weekly.clone(), day());
    for ahead in [1, 2, 3, 4] {
        if ahead > 1 {
            calling_points(&pool, after(ahead), "BUSY", &BUSY_CALLS).await;
        }
        // One call only, every day.
        calling_points(&pool, after(ahead), "HUB", &[("NTAT", "09:00")]).await;
    }
    assert!(search().await.expect("search").is_empty(), "no trains");

    // A bus on the second day, a train on the third.
    calling_points(&pool, after(2), "BUS", &BOTH).await;
    sqlx::query(
        "INSERT INTO schedule_services (service_date, uid, mode, train_status, stp) \
         VALUES ($1, 'BUS', 'replacement_bus', '5', 'N')",
    )
    .bind(after(2))
    .execute(&pool)
    .await
    .expect("seed service");
    calling_points(&pool, after(3), "C1", &BOTH).await;
    assert_eq!(
        search().await.expect("search"),
        HashMap::from([(LINE.to_string(), after(3))])
    );
    sqlx::query("UPDATE schedule_services SET mode = 'ferry'")
        .execute(&pool)
        .await
        .expect("make it a ferry");
    assert_eq!(search().await.expect("search")[LINE], after(2));
}

/// A day that isn't published could have been the next one.
#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn the_search_stops_at_a_day_that_is_not_published(pool: PgPool) {
    seed(&pool).await;
    calling_points(&pool, after(3), "C1", &BOTH).await;
    let lines = vec![line(LINE, &["NTA", "NTB"])];
    let found = search_next(&pool, lines, day()).await;
    assert!(found.expect("search").is_empty());
}

async fn get(app: &App, uri: &str) -> (StatusCode, Value) {
    let router = crate::app::Router::new()
        .nest("/public", crate::routes::public_router())
        .merge(crate::routes::line_status::router())
        .with_state(app.clone());
    let response = router
        .oneshot(
            Request::builder()
                .uri(uri)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, serde_json::from_slice(&bytes).expect("json"))
}

async fn seed_status(pool: &PgPool, id: &str, severity: i32, observed: usize) {
    let statuses = json!([{
        "severity": severity, "reason": "Fixture",
        "validity": {"from_date": "2026-01-07T00:00:00Z", "to_date": null, "is_now": true},
        "sample_availability":
            {"state": "below-threshold", "observed": observed, "required": 3},
    }]);
    sqlx::query(
        "INSERT INTO line_status (line_id, name, mode_name, operators, statuses, computed_at) \
         VALUES ($1, $1, 'national-rail', '{NT}', $2, now()) \
         ON CONFLICT (line_id) DO UPDATE SET statuses = EXCLUDED.statuses",
    )
    .bind(id)
    .bind(statuses)
    .execute(pool)
    .await
    .expect("seed line_status");
}

#[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
#[ignore = "needs DATABASE_URL (a role that can create databases)"]
async fn the_routes_say_it_beside_the_status(pool: PgPool) {
    let _now = crate::routes::pin_london_now_for_tests(at("12:00"));
    seed(&pool).await;
    publish(&pool, LINE, yesterday(), json!([])).await;
    publish(&pool, LINE, day(), json!([])).await;
    publish(&pool, LINE, after(1), json!([own("C1")])).await;
    seed_status(&pool, BUSY, 10, 5).await;
    seed_status(&pool, LINE, 10, 0).await;
    let app = app(&pool, lines());
    assert!(searched(&app).await.is_some());
    let expected = json!({"date": "2026-01-07", "nextDate": "2026-01-08", "buses": false});
    let of = |body: &Value, id: &str| {
        body.as_array()
            .expect("reports")
            .iter()
            .find(|report| report["id"] == id)
            .expect("report")
            .clone()
    };

    let (status, body) = get(&app, "/Line/Mode/national-rail/Status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(of(&body, LINE)["noTrains"], expected);
    assert_eq!(of(&body, LINE)["lineStatuses"][0]["statusSeverity"], 10);
    assert_eq!(of(&body, BUSY).get("noTrains"), None);

    // A disruption stays, with it beside.
    seed_status(&pool, LINE, 9, 0).await;
    let (_, body) = get(&app, &format!("/Line/{LINE}/Status")).await;
    assert_eq!(of(&body, LINE)["noTrains"], expected);
    assert_eq!(of(&body, LINE)["lineStatuses"][0]["statusSeverity"], 9);
    let (_, body) = get(&app, "/StopPoint/NTA/Disruption").await;
    assert_eq!(of(&body, LINE)["noTrains"], expected);

    // With nothing reported it is only there when every line is asked for.
    seed_status(&pool, LINE, 10, 0).await;
    let (_, body) = get(&app, "/StopPoint/NTA/Disruption").await;
    assert_eq!(body, json!([]));
    let (_, body) = get(&app, "/StopPoint/NTA/Disruption?allLines=true").await;
    assert_eq!(of(&body, LINE)["noTrains"], expected);
    assert_eq!(of(&body, LINE)["lineStatuses"][0]["statusSeverity"], 10);

    // A train the timetable doesn't have was seen.
    seed_status(&pool, LINE, 10, 1).await;
    let (_, body) = get(&app, &format!("/Line/{LINE}/Status")).await;
    assert_eq!(of(&body, LINE).get("noTrains"), None);

    let (status, body) = get(&app, &format!("/public/lines/{LINE}/timetable")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["noTrains"], expected);
    let (_, body) = get(
        &app,
        &format!("/public/lines/{LINE}/timetable?date=2026-01-06"),
    )
    .await;
    assert_eq!(
        body["noTrains"],
        json!({"date": "2026-01-06", "buses": false})
    );
    // Filters that match nothing are not a day without trains.
    let (_, body) = get(&app, &format!("/public/lines/{BUSY}/timetable?at=23:00")).await;
    assert_eq!(body["trains"], json!([]));
    assert_eq!(body.get("noTrains"), None);
}
