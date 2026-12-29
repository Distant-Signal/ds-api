//! `GET /Trips/plan`'s `stationNames` (DS-1224).

use serde_json::json;

use super::*;

const DATE: &str = "2099-06-20";

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

async fn cleanup(pool: &PgPool) {
    for sql in [
        format!("DELETE FROM schedule_calling_points_full WHERE service_date = '{DATE}'"),
        "DELETE FROM stanox_crs WHERE stanox LIKE 'TESTDS1224-%'".to_string(),
        "DELETE FROM tiploc_crs WHERE tiploc LIKE 'TNM%'".to_string(),
        "DELETE FROM stations WHERE crs IN ('ZNA', 'ZNM')".to_string(),
    ] {
        exec(pool, &sql).await;
    }
}

/// Test names A (ZNA) 08:00 to the high level platforms of Test names M
/// (ZNH) 08:50, then 09:20 to ZNB, which nothing names, at 10:00.
async fn seed(pool: &PgPool) {
    crate::test_support::assert_synthetic_date(DATE.parse().expect("date"));
    cleanup(pool).await;
    exec(
        pool,
        "INSERT INTO stanox_crs (stanox, crs, tiploc, station_name, source_sequence) VALUES \
         ('TESTDS1224-A', 'ZNA', 'TNMA', 'TEST NAMES A', 1), \
         ('TESTDS1224-H', 'ZNH', 'TNMH', 'TEST NAMES M HL', 1), \
         ('TESTDS1224-B', 'ZNB', 'TNMB', 'TEST NAMES B', 1)",
    )
    .await;
    exec(
        pool,
        "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
         VALUES ('TNMH', 'ZNH', 'TEST NAMES M HL', '99902', 1)",
    )
    .await;
    exec(
        pool,
        "INSERT INTO stations (crs, name) VALUES ('ZNA', 'Test Names A '), ('ZNM', 'Test Names M')",
    )
    .await;
    for (uid, from, to, dep, arr) in [
        ("TNMIN", "TNMA", "TNMH", "08:00", "08:50"),
        ("TNMOUT", "TNMH", "TNMB", "09:20", "10:00"),
    ] {
        exec(
            pool,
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
}

/// A platform code has its station's name, and a code with no name is left
/// out. A plan that finds nothing names its codes too.
#[tokio::test]
#[ignore = "requires a live database; run with `cargo test -p api \
            routes::trips -- --ignored --test-threads=1`"]
async fn a_plan_names_its_stations() {
    let pool = connect().await;
    seed(&pool).await;
    let plan = async |query: &str| {
        let (status, body) = get(
            test_router(test_app(pool.clone())),
            format!(
                "/Trips/plan?origin=ZNA&destination=ZNB&date={DATE}&departAfter=07:30&live=false{query}"
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };

    let body = plan("").await;
    let legs = &body["segments"][0]["itineraries"][0]["legs"];
    assert_eq!(legs[0]["destinationCrs"], "ZNH", "{body}");
    let names = json!({ "ZNA": "Test Names A", "ZNH": "Test Names M" });
    assert_eq!(body["stationNames"], names);

    let body = plan("&avoid=ZNH").await;
    assert_eq!(body["segments"][0]["itineraries"], json!([]), "{body}");
    assert_eq!(
        body["segments"][0]["noResultReason"]["values"],
        json!(["ZNH"])
    );
    assert_eq!(body["stationNames"], names);

    cleanup(&pool).await;
}
