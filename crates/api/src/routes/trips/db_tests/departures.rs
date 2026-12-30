//! `GET /Trips/plan?results=departures` (DS-1068): the next few sensible
//! departures in one plan, where to page on from, and nothing at all
//! changed for any other request.
//!
//! ZYA (TDPA) to ZYC (TDPC), direct or changing at ZYB (TDPB). TDPD2 calls at
//! ZYM (TDPM) on the way, overtakes TDPD1, and beats TDPX1 with TDPY1. TDPN1
//! runs after midnight; the TDPM trains are the next date's.

use super::*;

const DATE: &str = "2099-06-26";
const NEXT: &str = "2099-06-27";

/// `(date, uid, [(tiploc, arrival, departure)])`, a day on from 24:00.
type Run = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str, &'static str)],
);

const RUNS: [Run; 14] = [
    (
        DATE,
        "TDPD1",
        &[("TDPA", "", "09:00"), ("TDPC", "11:30", "")],
    ),
    (
        DATE,
        "TDPD2",
        &[
            ("TDPA", "", "09:30"),
            ("TDPM", "10:00", "10:01"),
            ("TDPC", "10:30", ""),
        ],
    ),
    (
        DATE,
        "TDPD3",
        &[("TDPA", "", "10:30"), ("TDPC", "11:40", "")],
    ),
    (
        DATE,
        "TDPD4",
        &[("TDPA", "", "11:30"), ("TDPC", "12:30", "")],
    ),
    (
        DATE,
        "TDPD5",
        &[("TDPA", "", "12:00"), ("TDPC", "13:00", "")],
    ),
    (
        DATE,
        "TDPN1",
        &[("TDPA", "", "24:20"), ("TDPC", "24:50", "")],
    ),
    (
        DATE,
        "TDPX1",
        &[("TDPA", "", "09:10"), ("TDPB", "09:30", "")],
    ),
    (
        DATE,
        "TDPY1",
        &[("TDPB", "", "09:45"), ("TDPC", "10:40", "")],
    ),
    (
        DATE,
        "TDPX2",
        &[("TDPA", "", "10:00"), ("TDPB", "10:20", "")],
    ),
    (
        DATE,
        "TDPY2",
        &[("TDPB", "", "10:35"), ("TDPC", "11:00", "")],
    ),
    (
        DATE,
        "TDPX3",
        &[("TDPA", "", "11:00"), ("TDPB", "11:20", "")],
    ),
    (
        DATE,
        "TDPY3",
        &[("TDPB", "", "11:35"), ("TDPC", "12:00", "")],
    ),
    (
        NEXT,
        "TDPM1",
        &[("TDPA", "", "00:10"), ("TDPC", "00:40", "")],
    ),
    (
        NEXT,
        "TDPM2",
        &[("TDPA", "", "00:30"), ("TDPC", "01:00", "")],
    ),
];

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

async fn cleanup(pool: &PgPool) {
    for sql in [
        format!(
            "DELETE FROM schedule_calling_points_full WHERE service_date IN ('{DATE}', '{NEXT}')"
        ),
        "DELETE FROM stanox_crs WHERE stanox LIKE 'TESTDEPS-%'".to_string(),
    ] {
        sqlx::query(&sql).execute(pool).await.ok();
    }
}

/// `HH:MM` as an SQL time, with its days past midnight.
fn sql_time(clock: &str) -> (String, u32) {
    let Some((hours, minutes)) = clock.split_once(':') else {
        return ("NULL".to_string(), 0);
    };
    let hours: u32 = hours.parse().expect("hours");
    (format!("'{:02}:{minutes}'", hours % 24), hours / 24)
}

async fn seed(pool: &PgPool) {
    for date in [DATE, NEXT] {
        crate::test_support::assert_synthetic_date(date.parse().expect("date"));
    }
    cleanup(pool).await;
    exec(
        pool,
        "INSERT INTO stanox_crs (stanox, crs, tiploc, station_name, source_sequence) VALUES \
         ('TESTDEPS-A', 'ZYA', 'TDPA', 'Test departures A', 1), \
         ('TESTDEPS-B', 'ZYB', 'TDPB', 'Test departures B', 1), \
         ('TESTDEPS-C', 'ZYC', 'TDPC', 'Test departures C', 1), \
         ('TESTDEPS-M', 'ZYM', 'TDPM', 'Test departures M', 1) \
         ON CONFLICT (stanox) DO NOTHING",
    )
    .await;
    seed_runs(pool, &RUNS).await;
}

async fn seed_runs(pool: &PgPool, runs: &[Run]) {
    for (date, uid, calls) in runs {
        for (index, (tiploc, arrives, departs)) in calls.iter().enumerate() {
            let kind = if index == 0 {
                "origin"
            } else if index + 1 == calls.len() {
                "terminate"
            } else {
                "intermediate"
            };
            let (arrival, arrival_day) = sql_time(arrives);
            let (departure, departure_day) = sql_time(departs);
            let day = arrival_day.max(departure_day);
            exec(
                pool,
                &format!(
                    "INSERT INTO schedule_calling_points_full \
                         (service_date, uid, seq, tiploc, kind, booked_departure, \
                          public_departure, booked_arrival, public_arrival, day_offset, \
                          can_board, can_alight) VALUES \
                     ('{date}', '{uid}', {index}, '{tiploc}', '{kind}', {departure}, {departure}, \
                      {arrival}, {arrival}, {day}, TRUE, TRUE)"
                ),
            )
            .await;
        }
    }
}

async fn plan(router: &axum::Router, query: &str) -> (StatusCode, Value) {
    get(
        router.clone(),
        format!("/Trips/plan?origin=ZYA&destination=ZYC&date={DATE}&{query}"),
    )
    .await
}

/// Each journey's trains over every segment, in the order served:
/// `TDPX2+TDPY2`.
fn trains(body: &Value) -> Vec<String> {
    let segments = body["segments"].as_array().expect("segments");
    let count = body["journeys"].as_array().expect("journeys").len();
    (0..count)
        .map(|j| {
            segments
                .iter()
                .flat_map(|segment| segment["itineraries"][j]["legs"].as_array().expect("legs"))
                .map(|leg| leg["trainUid"].as_str().expect("a train leg"))
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect()
}

/// `resumeFrom` as the query to ask for the next page with.
fn resume(body: &Value, param: &str) -> String {
    let clock = &body["resumeFrom"];
    format!(
        "{param}={}&dayOffset={}",
        &clock["time"].as_str().expect("a time")[..5],
        clock["dayOffset"]
    )
}

const PLAIN: &str = "results=departures&alternatives=false";

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_page_both_ways_without_a_gap_or_a_repeat() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    let _on = set_departures_for_tests(true);

    // TDPD1 is overtaken but direct; TDPX1 with TDPY1 is overtaken and needs
    // a change.
    let (status, first) = plan(&router, &format!("departAfter=08:55&{PLAIN}")).await;
    assert_eq!(status, StatusCode::OK, "{first:?}");
    let shown = ["TDPD1", "TDPD2", "TDPX2+TDPY2", "TDPD3", "TDPX3+TDPY3"];
    assert_eq!(trains(&first), shown);
    assert_eq!(first["results"], "departures");
    assert_eq!(first["count"], 5);
    assert_eq!(first["maxChanges"], 8);
    assert!(first.get("searchCutShort").is_none(), "{first:?}");
    assert_eq!(first["resumeFrom"]["time"], "11:01:00");
    assert_eq!(first["journeys"][0]["labels"], serde_json::json!([]));

    let later = resume(&first, "departAfter");
    let (_, second) = plan(&router, &format!("{later}&{PLAIN}")).await;
    // Only two leave in the four hours, and one after them.
    assert_eq!(trains(&second), ["TDPD4", "TDPD5", "TDPN1"]);
    assert_eq!(
        second["resumeFrom"],
        serde_json::json!({ "time": "00:21:00", "dayOffset": 1 })
    );
    assert!(second.get("searchCutShort").is_none(), "{second:?}");
    // It was the last, which only another search can tell.
    let later = resume(&second, "departAfter");
    let (_, third) = plan(&router, &format!("{later}&{PLAIN}")).await;
    assert_eq!(trains(&third), Vec::<String>::new());
    assert!(third.get("resumeFrom").is_none(), "{third:?}");

    // Back again: the same five, in departure order, and nothing before.
    let (_, back) = plan(&router, &format!("arriveBy=12:29&{PLAIN}")).await;
    assert_eq!(trains(&back), shown, "{back:?}");
    assert!(back.get("resumeFrom").is_none(), "{back:?}");

    // The same whole day a page of two at a time.
    let (mut seen, mut query) = (Vec::new(), "departAfter=08:55".to_string());
    for _ in 0..6 {
        let (_, page) = plan(&router, &format!("{query}&count=2&{PLAIN}")).await;
        seen.extend(trains(&page));
        if page.get("resumeFrom").is_none() {
            break;
        }
        query = resume(&page, "departAfter");
    }
    let day: Vec<String> = [&first, &second].into_iter().flat_map(trains).collect();
    assert_eq!(seen, day);

    // And backwards, by `arriveBy`: each page goes before the last.
    let (mut seen, mut query) = (Vec::new(), "arriveBy=12:29".to_string());
    for _ in 0..6 {
        let (_, page) = plan(&router, &format!("{query}&count=2&{PLAIN}")).await;
        seen.splice(0..0, trains(&page));
        if page.get("resumeFrom").is_none() {
            break;
        }
        query = resume(&page, "arriveBy");
    }
    seen.sort();
    let mut all = shown.map(String::from).to_vec();
    all.sort();
    assert_eq!(seen, all);

    cleanup(&pool).await;
}

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_plan_waypoints_other_routes_and_two_dates() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    let _on = set_departures_for_tests(true);

    // Another route from the first search, after the departures and labelled.
    let (status, body) = plan(&router, "departAfter=08:55&results=departures&count=2").await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(trains(&body), ["TDPD1", "TDPD2", "TDPX1+TDPY1"]);
    assert_eq!(
        body["journeys"][2]["labels"],
        serde_json::json!([{ "kind": "alternative", "viaCrs": "ZYB" }])
    );
    assert_eq!(body["resumeFrom"]["time"], "09:31:00");

    // A waypoint: the segments stay aligned.
    let (_, body) = plan(&router, &format!("departAfter=08:55&waypoints=ZYB&{PLAIN}")).await;
    assert_eq!(
        trains(&body),
        ["TDPX1+TDPY1", "TDPX2+TDPY2", "TDPX3+TDPY3"],
        "{body:?}"
    );
    assert_eq!(body["segments"][0]["departAfter"]["time"], "08:55:00");
    assert_eq!(body["segments"].as_array().expect("segments").len(), 2);

    // Both dates' trains in the small hours, by one clock.
    let (_, body) = plan(
        &router,
        &format!("departAfter=00:05&dayOffset=1&acrossMidnight=true&count=2&{PLAIN}"),
    )
    .await;
    assert_eq!(trains(&body), ["TDPM1", "TDPN1"], "{body:?}");
    assert_eq!(
        body["resumeFrom"],
        serde_json::json!({ "time": "00:21:00", "dayOffset": 1 })
    );

    // Nothing left: an empty plan that says why, not an error.
    let (status, body) = plan(&router, &format!("departAfter=02:00&dayOffset=1&{PLAIN}")).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(trains(&body), Vec::<String>::new());
    assert!(body["segments"][0]["noResultReason"].is_object());
    for field in ["resumeFrom", "searchCutShort"] {
        assert!(body.get(field).is_none(), "{body:?}");
    }

    cleanup(&pool).await;
}

/// `TDPE1+TDPE2` leaves three minutes before `TDPL1+TDPL2` and hides it, until
/// the next date's `TDPM3` hides that.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_of_two_dates_list_what_each_alone_would_hide() {
    let pool = connect().await;
    seed(&pool).await;
    for date in [DATE, NEXT] {
        seed_runs(
            &pool,
            &[
                (
                    date,
                    "TDPE1",
                    &[("TDPA", "", "25:00"), ("TDPB", "25:15", "")],
                ),
                (
                    date,
                    "TDPE2",
                    &[("TDPB", "", "25:24"), ("TDPC", "26:00", "")],
                ),
                (
                    date,
                    "TDPL1",
                    &[("TDPA", "", "25:03"), ("TDPB", "25:22", "")],
                ),
                (
                    date,
                    "TDPL2",
                    &[("TDPB", "", "25:30"), ("TDPC", "26:02", "")],
                ),
            ],
        )
        .await;
    }
    seed_runs(
        &pool,
        &[(
            NEXT,
            "TDPM3",
            &[("TDPA", "", "01:02"), ("TDPC", "01:59", "")],
        )],
    )
    .await;
    let router = test_router(test_app(pool.clone()));
    let _on = set_departures_for_tests(true);
    let morning = format!("departAfter=00:55&dayOffset=1&{PLAIN}");

    let (_, alone) = plan(&router, &morning).await;
    let (_, both) = plan(&router, &format!("{morning}&acrossMidnight=true")).await;
    // With no timetable for the date after, there is nothing to merge.
    let (status, last) = get(
        router,
        format!("/Trips/plan?origin=ZYA&destination=ZYC&date={NEXT}&{morning}&acrossMidnight=true"),
    )
    .await;
    cleanup(&pool).await;

    assert_eq!(trains(&alone), ["TDPE1+TDPE2"], "{alone:?}");
    // The last is the next date's own, a day on. A page after it would start
    // later than can be asked for.
    assert_eq!(
        trains(&both),
        ["TDPM3", "TDPL1+TDPL2", "TDPE1+TDPE2"],
        "{both:?}"
    );
    assert!(both.get("resumeFrom").is_none(), "{both:?}");
    assert_eq!(status, StatusCode::OK, "{last:?}");
    assert_eq!(trains(&last), ["TDPE1+TDPE2"], "{last:?}");
}

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn every_other_request_is_the_same_with_departures_on_or_off() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    for query in [
        "departAfter=08:55",
        "arriveBy=12:29",
        "departAfter=08:55&results=options",
        "arriveBy=12:29&results=options",
        "departAfter=08:55&results=options&waypoints=ZYB",
        "departAfter=00:05&dayOffset=1&acrossMidnight=true&results=options",
        "departAfter=08:55&count=3",
        "departAfter=08:55&count=3&direct=all",
        "departAfter=08:55&results=options&count=3",
    ] {
        let off = {
            let _off = set_departures_for_tests(false);
            plan(&router, query).await
        };
        let on = {
            let _on = set_departures_for_tests(true);
            plan(&router, query).await
        };
        assert_eq!(off, on, "{query}");
        assert!(on.1.get("searchCutShort").is_none(), "{query}");
    }

    // Off, the mode is refused as any unknown one always was.
    let _off = set_departures_for_tests(false);
    let (status, body) = plan(&router, "departAfter=08:55&results=departures").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, "results must be 'fastest' or 'options'");

    let _on = set_departures_for_tests(true);
    let (_, body) = plan(&router, "departAfter=08:55&results=soonest").await;
    assert_eq!(body, "results must be 'fastest', 'options' or 'departures'");
    for (query, message) in [
        ("count=9", "count must be a whole number from 1 to 8"),
        ("direct=all", "direct can't be used with results=departures"),
        ("preferOperator=SW", "preferOperator needs results=options"),
    ] {
        let (status, body) = plan(&router, &format!("results=departures&{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body:?}");
        assert!(
            body.as_str().is_some_and(|text| text.contains(message)),
            "{query}: {body:?}"
        );
    }

    cleanup(&pool).await;
}

/// `TLVDPS`: ZYX to ZYZ, half-hourly from 10:00. TLVDP1 runs 15 late (10:15)
/// and TLVDP2 is cancelled.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_run_on_live_times_in_one_live_pass() {
    let pool = connect().await;
    let uids = ["TLVDP1", "TLVDP2", "TLVDP3", "TLVDP4"];
    cleanup_live(&pool, &uids, "TLVDPS").await;
    seed_stations(&pool, "TLVDPS", &[("ZYX", "TLVDX"), ("ZYZ", "TLVDZ")]).await;
    for (uid, departs, arrives) in [
        ("TLVDP1", "10:00:00", "10:40:00"),
        ("TLVDP2", "10:30:00", "11:10:00"),
        ("TLVDP3", "11:00:00", "11:40:00"),
        ("TLVDP4", "11:30:00", "12:10:00"),
    ] {
        seed_schedule(
            &pool,
            uid,
            &[
                (0, "TLVDX", "origin", None, Some(departs)),
                (1, "TLVDZ", "terminate", Some(arrives), None),
            ],
        )
        .await;
    }
    seed_trust_state(&pool, "TLVDP1", "en_route", Some(15), live_now()).await;
    seed_trust_state(&pool, "TLVDP2", "cancelled", None, live_now()).await;
    let _now = crate::routes::pin_london_now_for_tests(live_now());
    let _on = set_departures_for_tests(true);

    let ask = async |query: &str| {
        let (status, body) = get(
            test_router(test_app(pool.clone())),
            format!(
                "/Trips/plan?origin=ZYX&destination=ZYZ&date={}&{query}&{PLAIN}",
                live_date()
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        body
    };
    // Booked before the time asked, but still to leave.
    let first = ask("departAfter=10:05&count=2").await;
    assert_eq!(trains(&first), ["TLVDP1", "TLVDP3"], "{first:?}");
    assert_eq!(first["journeys"][0]["departure"]["time"], "10:15:00");
    assert_eq!(first["live"]["applied"], true);
    assert_eq!(first["live"]["replans"], 0);
    let later = resume(&first, "departAfter");
    assert_eq!(later, "departAfter=11:01&dayOffset=0");
    assert_eq!(trains(&ask(&later).await), ["TLVDP4"]);

    cleanup_live(&pool, &uids, "TLVDPS").await;
}

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_that_arrive_by_a_time_after_the_last_train() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    let _on = set_departures_for_tests(true);

    // Every train has left by 00:20: they still arrive before 02:00.
    let (_, body) = plan(&router, &format!("arriveBy=02:00&dayOffset=1&{PLAIN}")).await;
    // No other arrives in the four hours, and TDPD5 is the last before them.
    assert_eq!(trains(&body), ["TDPD5", "TDPN1"], "{body:?}");
    assert_eq!(body["resumeFrom"]["time"], "12:59:00");
    let earlier = resume(&body, "arriveBy");
    let (_, body) = plan(&router, &format!("{earlier}&count=1&{PLAIN}")).await;
    assert_eq!(trains(&body), ["TDPD4"], "{body:?}");

    // Both dates' trains, by when they arrive.
    let (_, body) = plan(
        &router,
        &format!("arriveBy=00:55&dayOffset=1&acrossMidnight=true&count=2&{PLAIN}"),
    )
    .await;
    assert_eq!(trains(&body), ["TDPM1", "TDPN1"], "{body:?}");
    assert_eq!(
        body["resumeFrom"],
        serde_json::json!({ "time": "20:54:00", "dayOffset": 0 })
    );

    // Two segments, joined in time.
    let (_, body) = plan(&router, &format!("arriveBy=11:30&waypoints=ZYB&{PLAIN}")).await;
    assert_eq!(trains(&body), ["TDPX1+TDPY1", "TDPX2+TDPY2"], "{body:?}");

    cleanup(&pool).await;
}

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_keep_to_via_and_avoid_lists() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    let _on = set_departures_for_tests(true);
    let direct = ["TDPD1", "TDPD2", "TDPD3", "TDPD4", "TDPD5"];
    for time in ["departAfter=08:55", "arriveBy=13:00"] {
        for (list, expected) in [
            ("via=ZYM", &["TDPD2"][..]),
            ("avoidChange=ZYB", &direct[..]),
            (
                "avoid=ZYM",
                &[
                    "TDPD1",
                    "TDPX1+TDPY1",
                    "TDPX2+TDPY2",
                    "TDPD3",
                    "TDPX3+TDPY3",
                ][..],
            ),
        ] {
            let (status, body) = plan(&router, &format!("{time}&{list}&{PLAIN}")).await;
            assert_eq!(status, StatusCode::OK, "{body:?}");
            if time.starts_with("arriveBy") && list == "avoid=ZYM" {
                assert!(!trains(&body).contains(&"TDPD2".to_string()), "{body:?}");
            } else {
                assert_eq!(trains(&body), expected, "{time} {list}: {body:?}");
            }
        }
    }
    cleanup(&pool).await;
}

/// Out of time after one search a page, the pages still add up to the day.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_out_of_time_say_so_and_lose_nothing() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    let whole = {
        let _on = set_departures_for_tests(true);
        let (_, body) = plan(&router, &format!("departAfter=08:55&count=8&{PLAIN}")).await;
        assert!(body.get("searchCutShort").is_none(), "{body:?}");
        let later = resume(&body, "departAfter");
        let (_, rest) = plan(&router, &format!("{later}&count=8&{PLAIN}")).await;
        [trains(&body), trains(&rest)].concat()
    };
    assert_eq!(whole.len(), 8);

    let _spent = set_departures_budget_for_tests(std::time::Duration::ZERO);
    let (mut seen, mut query, mut cut) = (Vec::new(), "departAfter=08:55".to_string(), 0);
    for _ in 0..12 {
        let (status, page) = plan(&router, &format!("{query}&count=8&{PLAIN}")).await;
        assert_eq!(status, StatusCode::OK, "{page:?}");
        seen.extend(trains(&page));
        if page.get("resumeFrom").is_none() {
            break;
        }
        assert_eq!(page["searchCutShort"], true, "{page:?}");
        cut += 1;
        query = resume(&page, "departAfter");
    }
    assert_eq!(seen, whole);
    assert!(cut > 1);

    cleanup(&pool).await;
}

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_have_slots_of_their_own() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    let _on = set_departures_for_tests(true);
    let slots = u32::try_from(trip_plan_slots::departures_total()).expect("a few");
    let held = trip_plan_slots::own_pool(trip_plan_slots::Mode::Departures)
        .expect("a limit")
        .try_acquire_many(slots)
        .expect("all free");
    let (status, body) = plan(&router, &format!("departAfter=08:55&{PLAIN}")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        "too many trip plans are being computed right now; please retry in a moment"
    );
    let (status, _) = plan(&router, "departAfter=08:55&results=options").await;
    assert_eq!(status, StatusCode::OK);
    drop(held);
    let (status, _) = plan(&router, &format!("departAfter=08:55&{PLAIN}")).await;
    assert_eq!(status, StatusCode::OK);
    // Its slots are free again.
    assert_eq!(
        trip_plan_slots::own_pool(trip_plan_slots::Mode::Departures)
            .expect("a limit")
            .available_permits(),
        trip_plan_slots::departures_total()
    );

    cleanup(&pool).await;
}
