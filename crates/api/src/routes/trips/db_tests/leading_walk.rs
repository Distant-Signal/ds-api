//! `/Trips/plan` from a station whose way there starts with a transfer, not
//! a train: the journey leaves as late as still makes its first train, so
//! the next search, a minute on, finds the next one.
//!
//! The Tube ZUX to ZUY, 10 minutes, and 5 minutes to change at ZUY; trains
//! ZUY to ZUW at 08:00 and 09:00, half an hour long. The other way, ZUY to
//! ZUX, one train at 07:20 takes 5 minutes, so it beats the Tube.

use super::*;

const DATE: &str = "2099-07-02";

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

async fn cleanup(pool: &PgPool) {
    for sql in [
        format!("DELETE FROM schedule_calling_points_full WHERE service_date = '{DATE}'"),
        "DELETE FROM stanox_crs WHERE stanox LIKE 'TESTLWALK-%'".to_string(),
        "DELETE FROM fixed_links WHERE from_crs = 'ZUX'".to_string(),
    ] {
        sqlx::query(&sql).execute(pool).await.ok();
    }
}

async fn seed(pool: &PgPool) {
    crate::test_support::assert_synthetic_date(DATE.parse().expect("date"));
    cleanup(pool).await;
    exec(
        pool,
        "INSERT INTO stanox_crs (stanox, crs, tiploc, station_name, source_sequence, \
             change_time_minutes) VALUES \
         ('TESTLWALK-A', 'ZUX', 'TLWKA', 'Test walk A', 1, 5), \
         ('TESTLWALK-B', 'ZUY', 'TLWKB', 'Test walk B', 1, 5), \
         ('TESTLWALK-C', 'ZUW', 'TLWKC', 'Test walk C', 1, 5) \
         ON CONFLICT (stanox) DO NOTHING",
    )
    .await;
    exec(
        pool,
        "INSERT INTO fixed_links (mode, from_crs, to_crs, minutes, valid_from, valid_to, \
             days_mask, source_sequence) \
         VALUES ('TUBE', 'ZUX', 'ZUY', 10, '0000', '2359', '1111111', 1)",
    )
    .await;
    for (uid, dep, arr, to) in [
        ("TLWK08", "08:00", "08:30", "TLWKC"),
        ("TLWK09", "09:00", "09:30", "TLWKC"),
        ("TLWK07", "07:20", "07:25", "TLWKA"),
    ] {
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_calling_points_full \
                     (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, \
                      booked_arrival, public_arrival, day_offset, can_board, can_alight) VALUES \
                 ('{DATE}', '{uid}', 1, 'TLWKB', 'origin', '{dep}', '{dep}', NULL, NULL, 0, TRUE, TRUE), \
                 ('{DATE}', '{uid}', 2, '{to}', 'terminate', NULL, NULL, '{arr}', '{arr}', 0, TRUE, TRUE)"
            ),
        )
        .await;
    }
}

/// Each journey's departure and train, in the order served.
fn journeys(body: &Value) -> Vec<(String, String)> {
    let trains = body["segments"][0]["itineraries"]
        .as_array()
        .expect("itineraries")
        .iter()
        .map(|itinerary| {
            assert_eq!(itinerary["legs"][0]["kind"], "transfer", "{itinerary:?}");
            itinerary["legs"][1]["trainUid"]
                .as_str()
                .expect("a train leg")
                .to_string()
        });
    body["journeys"]
        .as_array()
        .expect("journeys")
        .iter()
        .map(|journey| journey["departure"]["time"].as_str().expect("time")[..5].to_string())
        .zip(trains)
        .collect()
}

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn a_journey_starting_with_a_transfer_leaves_in_time_for_its_train() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    let plan = |query: &str| {
        get(
            router.clone(),
            format!("/Trips/plan?origin=ZUX&destination=ZUW&date={DATE}&{query}"),
        )
    };
    let first = ("07:45".to_string(), "TLWK08".to_string());
    let second = ("08:45".to_string(), "TLWK09".to_string());

    for results in ["fastest", "options"] {
        // 07:45, not 07:00: 10 minutes on the Tube and 5 to change make
        // the 08:00.
        let (status, body) = plan(&format!("departAfter=07:00&results={results}")).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(
            journeys(&body),
            std::slice::from_ref(&first),
            "{results}: {body:?}"
        );
        let itinerary = &body["segments"][0]["itineraries"][0];
        assert_eq!(itinerary["totalDurationMinutes"], 45, "{itinerary:?}");
        // At exactly that minute it is still made, a minute on it is not.
        let (_, exact) = plan(&format!("departAfter=07:45&results={results}")).await;
        assert_eq!(
            journeys(&exact),
            std::slice::from_ref(&first),
            "{results}: {exact:?}"
        );
        let (_, later) = plan(&format!("departAfter=07:46&results={results}")).await;
        assert_eq!(
            journeys(&later),
            std::slice::from_ref(&second),
            "{results}: {later:?}"
        );
    }

    // A series steps from one train to the next, and lists each once.
    for count in ["count=2", "count=5", "count=5&direct=all"] {
        let (status, series) = plan(&format!("departAfter=07:00&results=fastest&{count}")).await;
        assert_eq!(status, StatusCode::OK, "{series:?}");
        assert_eq!(
            journeys(&series),
            [first.clone(), second.clone()],
            "{count}: {series:?}"
        );
    }

    // So do the searches of a regular journey's plan.
    let found = crate::routes::regular_plan::departures(
        &test_app(pool.clone()),
        ReplanQuery::depart_after(
            "ZUX".to_string(),
            "ZUW".to_string(),
            DATE.parse().expect("date"),
            7 * 60,
            "fastest",
            8,
            None,
        ),
        ReplanSlot::Regular,
    )
    .await
    .expect("planned")
    .expect("a timetable")
    .itineraries;
    let left: Vec<u32> = found.iter().map(|i| i.departure_min).collect();
    assert_eq!(left, [7 * 60 + 45, 8 * 60 + 45], "{found:?}");

    // The Tube alone can be taken at any time: listed once.
    let (status, tube) = get(
        router.clone(),
        format!(
            "/Trips/plan?origin=ZUX&destination=ZUY&date={DATE}&departAfter=07:00\
             &results=fastest&count=5"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{tube:?}");
    assert_eq!(
        tube["journeys"].as_array().map(Vec::len),
        Some(1),
        "{tube:?}"
    );

    cleanup(&pool).await;
}

/// A walk to a waypoint, with the first train after it: that is what the
/// journey sets off for, so the next search finds the next train.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn a_walk_to_a_waypoint_leaves_in_time_for_the_train_after_it() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    for results in ["fastest", "options"] {
        for (after, left, train) in [("07:00", "07:45", "TLWK08"), ("07:46", "08:45", "TLWK09")] {
            let (status, body) = get(
                router.clone(),
                format!(
                    "/Trips/plan?origin=ZUX&destination=ZUW&waypoints=ZUY&date={DATE}\
                     &departAfter={after}&results={results}"
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body:?}");
            assert_eq!(
                body["segments"][1]["itineraries"][0]["legs"][0]["trainUid"], train,
                "{results}: {body:?}"
            );
            assert_eq!(
                body["journeys"][0]["departure"]["time"],
                format!("{left}:00"),
                "{results}: {body:?}"
            );
        }
    }
    cleanup(&pool).await;
}

/// The Tube takes 10 minutes at any time, so it is the fastest until a train
/// beats it: a series steps past it to that train, and lists it once.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn a_series_steps_past_a_walk_to_the_train_that_beats_it() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    for (query, wanted) in [
        ("departAfter=07:00", vec!["07:00", "07:20"]),
        ("arriveBy=07:45", vec!["07:20", "07:35"]),
        // Nothing beats it within the hour.
        ("departAfter=08:00", vec!["08:00"]),
    ] {
        for direct in ["", "&direct=all"] {
            let (status, body) = get(
                router.clone(),
                format!(
                    "/Trips/plan?origin=ZUY&destination=ZUX&date={DATE}&{query}\
                     &results=fastest&count=5{direct}"
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body:?}");
            let left: Vec<&str> = body["journeys"]
                .as_array()
                .expect("journeys")
                .iter()
                .map(|journey| &journey["departure"]["time"].as_str().expect("time")[..5])
                .collect();
            assert_eq!(left, wanted, "{query}{direct}: {body:?}");
        }
    }

    // So does a regular journey's plan.
    let found = crate::routes::regular_plan::departures(
        &test_app(pool.clone()),
        ReplanQuery::depart_after(
            "ZUY".to_string(),
            "ZUX".to_string(),
            DATE.parse().expect("date"),
            7 * 60,
            "fastest",
            8,
            None,
        ),
        ReplanSlot::Regular,
    )
    .await
    .expect("planned")
    .expect("a timetable")
    .itineraries;
    let left: Vec<u32> = found.iter().map(|i| i.departure_min).collect();
    assert_eq!(left, [7 * 60, 7 * 60 + 20], "{found:?}");

    cleanup(&pool).await;
}

/// Where the Tube can be taken all day, paging on `resumeFrom` still ends,
/// both ways, once no train is left that could beat it.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn paging_past_an_all_day_walk_ends_with_the_trains() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    for (param, start) in [("departAfter", "05:00"), ("arriveBy", "11:00")] {
        // A walk alone fills a page of one: it still looks an hour on.
        for series in [
            "count=5",
            "count=5&direct=all",
            "count=1",
            "count=1&direct=all",
        ] {
            let mut from = format!("{param}={start}");
            let mut trains = std::collections::BTreeSet::new();
            let mut ended = false;
            for _ in 0..12 {
                let (status, body) = get(
                    router.clone(),
                    format!(
                        "/Trips/plan?origin=ZUY&destination=ZUX&date={DATE}&{from}\
                         &results=fastest&{series}"
                    ),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{from} {series}: {body:?}");
                for itinerary in body["segments"][0]["itineraries"]
                    .as_array()
                    .expect("itineraries")
                {
                    if let Some(uid) = itinerary["legs"][0]["trainUid"].as_str() {
                        trains.insert(uid.to_string());
                    }
                }
                let Some(next) = body.get("resumeFrom") else {
                    ended = true;
                    break;
                };
                from = format!(
                    "{param}={}&dayOffset={}",
                    &next["time"].as_str().expect("a time")[..5],
                    next["dayOffset"]
                );
            }
            assert!(ended, "{param} {series}: still paging at {from}");
            assert!(
                trains.iter().eq(["TLWK07"]),
                "{param} {series}: found {trains:?}"
            );
        }
    }
    cleanup(&pool).await;
}

#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_leave_just_in_time_and_list_a_ride_with_no_train_once() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    let _on = set_departures_for_tests(true);
    let ask = async |ends: &str, query: &str| {
        let (status, body) = get(
            router.clone(),
            format!("/Trips/plan?{ends}&date={DATE}&results=departures&{query}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        body
    };
    let departures = |body: &Value| -> Vec<String> {
        body["journeys"]
            .as_array()
            .expect("journeys")
            .iter()
            .map(|journey| journey["departure"]["time"].as_str().expect("time")[..5].to_string())
            .collect()
    };

    // The Tube and the change, then the 08:00 and the 09:00.
    let body = ask("origin=ZUX&destination=ZUW", "departAfter=07:00").await;
    assert_eq!(departures(&body), ["07:45", "08:45"], "{body:?}");
    assert!(body.get("resumeFrom").is_none(), "{body:?}");
    let first = ask("origin=ZUX&destination=ZUW", "departAfter=07:00&count=1").await;
    assert_eq!(departures(&first), ["07:45"]);
    assert_eq!(first["resumeFrom"]["time"], "07:46:00");

    // The Tube on its own does not hide the train that later beats it, nor
    // take its place. No other could, so that is the last page.
    let body = ask("origin=ZUY&destination=ZUX", "departAfter=07:00&count=1").await;
    assert_eq!(departures(&body), ["07:00", "07:20"], "{body:?}");
    assert!(body.get("resumeFrom").is_none(), "{body:?}");
    assert!(body.get("searchCutShort").is_none(), "{body:?}");

    // Arriving by a time: the Tube as late as it can be, after the trains.
    let body = ask("origin=ZUY&destination=ZUX", "arriveBy=07:40").await;
    assert_eq!(departures(&body), ["07:20", "07:30"], "{body:?}");
    assert_eq!(
        body["segments"][0]["itineraries"][0]["legs"][0]["trainUid"],
        "TLWK07"
    );
    // Even when the Tube has to leave before the train that beats it.
    let body = ask("origin=ZUY&destination=ZUX", "arriveBy=07:26").await;
    assert_eq!(departures(&body), ["07:20", "07:14"], "{body:?}");

    cleanup(&pool).await;
}

/// From ZUX the Tube is the only way, and here it stops from 00:30 to 05:30.
/// A search in between finds nothing, but the day isn't over: paging goes on
/// from when it starts again, and ends after the last train.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn paging_goes_on_when_the_only_ride_starts_again() {
    let pool = connect().await;
    seed(&pool).await;
    exec(&pool, "DELETE FROM fixed_links WHERE from_crs = 'ZUX'").await;
    exec(
        &pool,
        "INSERT INTO fixed_links (mode, from_crs, to_crs, minutes, valid_from, valid_to, \
             days_mask, source_sequence) \
         VALUES ('TUBE', 'ZUX', 'ZUY', 10, '0000', '0030', '1111111', 1), \
                ('TUBE', 'ZUX', 'ZUY', 10, '0530', '2359', '1111111', 1)",
    )
    .await;
    let router = test_router(test_app(pool.clone()));
    let mut pages = Vec::new();
    for from in ["00:31", "05:30", "08:55"] {
        let (status, body) = get(
            router.clone(),
            format!(
                "/Trips/plan?origin=ZUX&destination=ZUW&date={DATE}&departAfter={from}\
                 &results=fastest&count=5&direct=all"
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{from}: {body:?}");
        let trains: Vec<String> = journeys(&body).into_iter().map(|(_, uid)| uid).collect();
        pages.push((trains, body["resumeFrom"]["time"].clone()));
    }
    cleanup(&pool).await;
    let both = ["TLWK08", "TLWK09"].map(String::from).to_vec();
    assert_eq!(
        pages,
        [
            (vec![], Value::from("05:30:00")),
            (both, Value::Null),
            (vec![], Value::Null),
        ]
    );
}

/// Nobody can set off at 05:00, but the Tube opens before the trains leave.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_wait_for_the_only_ride_to_start() {
    let pool = connect().await;
    seed(&pool).await;
    exec(
        &pool,
        "UPDATE fixed_links SET valid_from = '0730' WHERE from_crs = 'ZUX'",
    )
    .await;
    let router = test_router(test_app(pool.clone()));
    let _on = set_departures_for_tests(true);
    let (status, body) = get(
        router,
        format!(
            "/Trips/plan?origin=ZUX&destination=ZUW&date={DATE}&results=departures\
             &departAfter=05:00"
        ),
    )
    .await;
    cleanup(&pool).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let expected = [("07:45", "TLWK08"), ("08:45", "TLWK09")];
    assert_eq!(
        journeys(&body),
        expected.map(|(time, uid)| (time.to_string(), uid.to_string())),
        "{body:?}"
    );
}

/// The ride the first train gets to too early is waited for, and does not hide
/// the train that gets there once it runs.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_wait_for_a_ride_on_the_way_to_start() {
    let pool = connect().await;
    seed(&pool).await;
    // ZUY to ZUW by the 08:00 or the 09:00, then the Tube to ZUX from 09:15.
    exec(
        &pool,
        "UPDATE fixed_links SET to_crs = 'ZUW', valid_from = '0915' WHERE from_crs = 'ZUX'",
    )
    .await;
    let router = test_router(test_app(pool.clone()));
    let _on = set_departures_for_tests(true);
    let mut pages = Vec::new();
    for query in [
        "departAfter=07:30&results=departures",
        "departAfter=07:30&results=departures&count=1",
        "arriveBy=09:45&results=departures",
        "arriveBy=09:39&results=departures",
        // Every other plan takes the ride at once or not at all.
        "departAfter=07:30&results=options",
    ] {
        let (status, body) = get(
            router.clone(),
            format!("/Trips/plan?origin=ZUY&destination=ZUX&date={DATE}&{query}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{query}: {body:?}");
        let clock = |end: &Value| end["time"].as_str().expect("a time")[..5].to_string();
        let times: Vec<String> = body["journeys"]
            .as_array()
            .expect("journeys")
            .iter()
            .map(|journey| {
                format!(
                    "{}-{}",
                    clock(&journey["departure"]),
                    clock(&journey["arrival"])
                )
            })
            .collect();
        pages.push(times.join(" "));
    }
    cleanup(&pool).await;
    assert_eq!(
        pages,
        [
            "08:00-09:25 09:00-09:40",
            "08:00-09:25",
            "07:20-07:25 08:00-09:25 09:00-09:40",
            "07:20-07:25 08:00-09:25",
            "",
        ]
    );
}

/// A page covers four hours and the first train after them.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_cover_four_hours_a_page() {
    let pool = connect().await;
    seed(&pool).await;
    let router = test_router(test_app(pool.clone()));
    let _on = set_departures_for_tests(true);
    let mut pages = Vec::new();
    for time in [
        "departAfter=04:30",
        "departAfter=08:31",
        "departAfter=03:00",
        "arriveBy=13:00",
        "arriveBy=08:59",
        "arriveBy=20:00",
    ] {
        let (status, body) = get(
            router.clone(),
            format!("/Trips/plan?origin=ZUX&destination=ZUW&date={DATE}&results=departures&{time}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{time}: {body:?}");
        assert!(body.get("searchCutShort").is_none(), "{time}: {body:?}");
        let trains: Vec<String> = journeys(&body).into_iter().map(|(_, uid)| uid).collect();
        pages.push((trains.join(" "), body["resumeFrom"]["time"].clone()));
    }
    cleanup(&pool).await;
    let expected = [
        ("TLWK08 TLWK09", Value::from("08:46:00")),
        ("TLWK09", Value::Null),
        ("TLWK08", Value::from("07:46:00")),
        ("TLWK08 TLWK09", Value::from("08:29:00")),
        ("TLWK08", Value::Null),
        ("TLWK09", Value::from("09:29:00")),
    ];
    assert_eq!(pages, expected.map(|(uid, next)| (uid.to_string(), next)));
}

/// The Tube last runs at 22:00. A page that runs out of time before it knows
/// when a train beats it goes on from the next minute, not past the 22:02.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn departures_out_of_time_beside_a_ride_skip_nothing() {
    let pool = connect().await;
    seed(&pool).await;
    exec(
        &pool,
        "UPDATE fixed_links SET minutes = 40, valid_to = '2200' WHERE from_crs = 'ZUX'",
    )
    .await;
    for (uid, from, dep, to, arr) in [
        ("TLWK22", "TLWKA", "22:02", "TLWKC", "22:10"),
        ("TLWK23", "TLWKC", "22:20", "TLWKB", "22:45"),
    ] {
        exec(
            &pool,
            &format!(
                "INSERT INTO schedule_calling_points_full \
                     (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, \
                      booked_arrival, public_arrival, day_offset, can_board, can_alight) VALUES \
                 ('{DATE}', '{uid}', 1, '{from}', 'origin', '{dep}', '{dep}', NULL, NULL, 0, TRUE, TRUE), \
                 ('{DATE}', '{uid}', 2, '{to}', 'terminate', NULL, NULL, '{arr}', '{arr}', 0, TRUE, TRUE)"
            ),
        )
        .await;
    }
    let router = test_router(test_app(pool.clone()));
    let _spent = set_departures_budget_for_tests(std::time::Duration::ZERO);
    let (mut from, mut resumed, mut trains) = ("21:58".to_string(), Vec::new(), Vec::new());
    for _ in 0..8 {
        let (status, body) = get(
            router.clone(),
            format!(
                "/Trips/plan?origin=ZUX&destination=ZUY&date={DATE}&results=departures\
                 &departAfter={from}"
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        for itinerary in body["segments"][0]["itineraries"].as_array().unwrap() {
            for leg in itinerary["legs"].as_array().unwrap() {
                trains.extend(leg["trainUid"].as_str().map(String::from));
            }
        }
        let Some(next) = body["resumeFrom"]["time"].as_str() else {
            break;
        };
        from = next[..5].to_string();
        resumed.push(from.clone());
    }
    cleanup(&pool).await;
    assert_eq!(resumed.first().map(String::as_str), Some("21:59"));
    assert_eq!(trains, ["TLWK22", "TLWK23"], "{resumed:?}");
}
