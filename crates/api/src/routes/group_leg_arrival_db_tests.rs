//! A group's journey rows (`GET /groups/{id}/journeys`, `GET
//! /groups/shared-journeys`) judge the summarised train leg exactly as
//! `GET /Journeys/{id}` judges it (`data::leg_arrival`): the delay at the
//! LEG's own destination, `arrivedAtDestination` and `arrivedAt`, on the
//! evidence of arrival, not the delay at the subscription's pin
//! destination. Each test compares the owner's page with what a fellow
//! member reads, against a live database.

use std::collections::HashMap;

use serde_json::{Value, json};
use sqlx::PgPool;

use super::leg_arrival_db_tests::{
    DATE, Leg, SCENARIOS, Scenario, USER, cleanup, connect, event, event_ago, new_journey,
    read_detail, record_outcome, router, seed_leg, seed_leg_row, seed_loop_train, seed_train_leg,
    session, set_status, today,
};
use crate::data::groups;
use crate::data::leg_outcomes::snapshot_legs;

const MEMBER: &str = "TEST-LEG-ARRIVAL-M";
const GROUP: &str = "TEST-LEG-ARRIVAL-G";
const GROUP_TWO: &str = "TEST-LEG-ARRIVAL-G2";

async fn clean(pool: &PgPool) {
    sqlx::query("DELETE FROM groups WHERE id = ANY($1)")
        .bind(vec![GROUP, GROUP_TWO])
        .execute(pool)
        .await
        .expect("delete groups");
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(MEMBER)
        .execute(pool)
        .await
        .expect("delete member");
    cleanup(pool).await;
}

/// The owner, a fellow member and two groups holding both.
async fn setup(pool: &PgPool) -> String {
    clean(pool).await;
    let cookie = session(pool).await;
    sqlx::query("INSERT INTO users (id, name) VALUES ($1, 'Member')")
        .bind(MEMBER)
        .execute(pool)
        .await
        .expect("seed member");
    for group in [GROUP, GROUP_TWO] {
        sqlx::query("INSERT INTO groups (id, name, created_by) VALUES ($1, 'Family', $2)")
            .bind(group)
            .bind(USER)
            .execute(pool)
            .await
            .expect("seed group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) \
             VALUES ($1, $2, 'owner'), ($1, $3, 'member')",
        )
        .bind(group)
        .bind(USER)
        .bind(MEMBER)
        .execute(pool)
        .await
        .expect("seed members");
    }
    cookie
}

async fn share(pool: &PgPool, journey: i64, group: &str) {
    sqlx::query("INSERT INTO group_journeys (group_id, journey_id, added_by) VALUES ($1, $2, $3)")
        .bind(group)
        .bind(journey)
        .bind(USER)
        .execute(pool)
        .await
        .expect("share journey");
}

/// What the page serves for a leg's delay and arrival.
fn page_fields(detail: &Value, leg: usize) -> Value {
    let leg = &detail["legs"][leg];
    let state = &leg["trackedTrainState"];
    json!({
        "delayMinutes": state["delayMinutes"],
        "delayBasis": state["delayBasis"],
        "delayProvisional": state["delayProvisional"],
        "arrivedAtDestination": leg["arrivedAtDestination"],
        "arrivedAt": leg["arrivedAt"],
        "status": state["status"],
    })
}

fn row_fields(row: &Value) -> Value {
    json!({
        "delayMinutes": row["delayMinutes"],
        "delayBasis": row["delayBasis"],
        "delayProvisional": row["delayProvisional"],
        "arrivedAtDestination": row["arrivedAtDestination"],
        "arrivedAt": row["arrivedAt"],
        "status": row["status"],
    })
}

/// The group list's rows by journey id, as a member reads them.
async fn group_rows(pool: &PgPool) -> HashMap<i64, Value> {
    let rows = groups::list_group_journeys(pool, GROUP)
        .await
        .expect("group journeys");
    rows.iter()
        .map(|row| {
            let value = serde_json::to_value(row).unwrap();
            (row.journey_id, value)
        })
        .collect()
}

/// The shared-journeys list's rows for the member, by journey id and
/// group.
async fn shared_rows(pool: &PgPool) -> Vec<(i64, String, Value)> {
    groups::list_shared_journeys_for_user(pool, MEMBER)
        .await
        .expect("shared journeys")
        .iter()
        .map(|row| {
            (
                row.journey_id,
                row.group_id.clone(),
                serde_json::to_value(row).unwrap(),
            )
        })
        .collect()
}

/// The fields both are compared on; a pruned train's page has no `status`
/// (the group row takes the leg's recorded outcome for it,
/// `data::leg_snapshot`), so that one is compared only when the page has it.
fn comparable(fields: &Value, status_too: bool) -> Value {
    let mut fields = fields.clone();
    if !status_too {
        fields.as_object_mut().unwrap().remove("status");
    }
    fields
}

/// Asserts the owner's page, the group list and the shared list agree on
/// the first train leg of `journey` (the row summarises it), and returns
/// what they agree on.
async fn parity(pool: &PgPool, router: &axum::Router, cookie: &str, journey: i64) -> Value {
    parity_at(pool, router, cookie, journey, 0).await
}

/// [`parity`] where the journey's first train leg is the page's leg `leg`.
async fn parity_at(
    pool: &PgPool,
    router: &axum::Router,
    cookie: &str,
    journey: i64,
    leg: usize,
) -> Value {
    let page = page_fields(&read_detail(router, cookie, journey).await, leg);
    let status_too = !page["status"].is_null();
    let group = group_rows(pool).await;
    let row = group.get(&journey).expect("the journey is in the group");
    assert_eq!(
        comparable(&row_fields(row), status_too),
        comparable(&page, status_too),
        "group list vs page: {row}"
    );
    for (id, _, shared) in shared_rows(pool).await {
        if id == journey {
            assert_eq!(
                comparable(&row_fields(&shared), status_too),
                comparable(&page, status_too),
                "shared list vs page: {shared}"
            );
        }
    }
    page
}

/// Every scenario of the page's own test, each as a one-leg journey shared
/// into the group: the leg ends at ZLB while its subscription's pin is the
/// later ZLD (or, for the last, the pin is the stop).
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_members_leg_ending_before_the_pin_is_judged_at_the_leg_destination() {
    let pool = connect().await;
    let cookie = setup(&pool).await;
    let router = router(pool.clone());
    let extra = [
        // The train finished with nothing recorded and no report at the
        // stop: not arrived by the rule, the forecast stands.
        Scenario {
            uid: "LEGARR50",
            status: "completed",
            running_delay: 3,
            leg_destination: Some("ZLB"),
            pin_destination: "ZLD",
            arrival_variation: None,
            recorded: None,
        },
        // Finished, recorded with a delay and no report held: arrived.
        Scenario {
            uid: "LEGARR51",
            status: "completed",
            running_delay: 3,
            leg_destination: Some("ZLB"),
            pin_destination: "ZLD",
            arrival_variation: None,
            recorded: Some((Some(6), false)),
        },
        // Finished, recorded with no delay: the train is over, arrived.
        Scenario {
            uid: "LEGARR52",
            status: "completed",
            running_delay: 3,
            leg_destination: Some("ZLB"),
            pin_destination: "ZLD",
            arrival_variation: None,
            recorded: Some((None, false)),
        },
    ];
    let scenarios: Vec<&Scenario> = SCENARIOS.iter().chain(extra.iter()).collect();
    let mut journeys = Vec::new();
    for (index, scenario) in scenarios.iter().enumerate() {
        let journey = new_journey(&pool).await;
        seed_leg(&pool, journey, i32::try_from(index).unwrap() + 1, scenario).await;
        share(&pool, journey, GROUP).await;
        journeys.push(journey);
    }
    share(&pool, journeys[0], GROUP_TWO).await;

    let seen: Vec<Value> = {
        let mut seen = Vec::new();
        for journey in &journeys {
            seen.push(parity(&pool, &router, &cookie, *journey).await);
        }
        seen
    };

    // En route beyond the leg's destination: the arrival's variation, not
    // the forecast to the pin (50), final.
    assert_eq!(seen[0]["delayMinutes"], -3, "{}", seen[0]);
    assert_eq!(seen[0]["delayProvisional"], false);
    assert_eq!(seen[0]["arrivedAtDestination"], true);
    assert_eq!(seen[0]["status"], "en_route");
    assert_eq!(seen[0]["arrivedAt"], format!("{DATE}T09:57:00Z"));
    // Not there yet: the forecast at the leg's stop.
    assert_eq!(seen[1]["delayMinutes"], 12);
    assert_eq!(seen[1]["delayProvisional"], true);
    assert_eq!(seen[1]["arrivedAtDestination"], false);
    // Recorded, whatever the live state says.
    assert_eq!(seen[2]["delayMinutes"], -3);
    assert_eq!(seen[2]["arrivedAtDestination"], true);
    // Cancelled after the passenger got off: arrived; the train's status
    // stays `cancelled`.
    assert_eq!(seen[3]["delayMinutes"], 2);
    assert_eq!(seen[3]["arrivedAtDestination"], true);
    assert_eq!(seen[3]["status"], "cancelled");
    // No destination of its own: the pin's stop.
    assert_eq!(seen[4]["delayMinutes"], 4);
    assert_eq!(seen[4]["arrivedAtDestination"], true);
    // A recorded cancellation with no delay: never arrived.
    assert_eq!(seen[5]["arrivedAtDestination"], false);
    // Completed, nothing recorded, no report: not arrived, a forecast.
    assert_eq!(seen[6]["arrivedAtDestination"], false, "{}", seen[6]);
    assert_eq!(seen[6]["delayProvisional"], true);
    // Completed and recorded: arrived on the record.
    assert_eq!(seen[7]["arrivedAtDestination"], true, "{}", seen[7]);
    assert_eq!(seen[7]["delayMinutes"], 6);
    assert_eq!(seen[7]["delayProvisional"], false);
    assert_eq!(seen[8]["arrivedAtDestination"], true, "{}", seen[8]);
    assert_eq!(seen[8]["delayMinutes"], Value::Null);

    // The row still names the subscription's pin, and shows nothing a
    // member could not see before.
    let group = group_rows(&pool).await;
    let first = &group[&journeys[0]];
    assert_eq!(first["pinDestinationCrs"], "ZLD");
    let object = first.as_object().unwrap();
    for key in ["delayRepay", "ticket", "token", "notificationsEnabled"] {
        assert!(!object.contains_key(key), "{key} must not be served");
    }

    // A journey shared into two groups: one shared row per group, both
    // judged the same.
    let shared = shared_rows(&pool).await;
    let both: Vec<&Value> = shared
        .iter()
        .filter(|(id, ..)| *id == journeys[0])
        .map(|(.., row)| row)
        .collect();
    assert_eq!(both.len(), 2);
    assert_eq!(row_fields(both[0]), row_fields(both[1]));
    assert_eq!(shared.len(), scenarios.len() + 1);

    clean(&pool).await;
}

/// The leg ends before the pin, and the pin's own stop has a (much later)
/// report: the row used to show that one.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn the_delay_at_the_pin_is_not_the_delay_of_a_leg_that_ends_earlier() {
    let pool = connect().await;
    let cookie = setup(&pool).await;
    let router = router(pool.clone());
    let journey = new_journey(&pool).await;
    seed_leg(&pool, journey, 1, &SCENARIOS[0]).await;
    share(&pool, journey, GROUP).await;
    let trains_id: i64 = sqlx::query_scalar("SELECT id FROM trains WHERE train_uid = 'LEGARR01'")
        .fetch_one(&pool)
        .await
        .unwrap();
    // The train reaches the pin ZLD 20 late, after the passenger got off.
    event(
        &pool,
        trains_id,
        ("pin-arr", "ARRIVAL", "ZLD"),
        ("10:30", "10:50"),
    )
    .await;
    let agreed = parity(&pool, &router, &cookie, journey).await;
    assert_eq!(agreed["delayMinutes"], -3, "{agreed}");
    assert_eq!(agreed["arrivedAtDestination"], true);
    clean(&pool).await;
}

/// A train that loops back to its origin and two legs on its one
/// subscription: the row summarises the first (the loop leg), judged on its
/// own ends however far the other leg has got.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_loop_leg_row_arrives_only_at_the_final_arrival() {
    let pool = connect().await;
    let cookie = setup(&pool).await;
    let router = router(pool.clone());
    let journey = new_journey(&pool).await;
    let trains_id = seed_loop_train(&pool, journey).await;
    share(&pool, journey, GROUP).await;

    // Departed ZLA: a report at the loop leg's destination code, not an
    // arrival.
    event(
        &pool,
        trains_id,
        ("loop-dep", "DEPARTURE", "ZLA"),
        ("09:00", "09:00"),
    )
    .await;
    let looped = parity(&pool, &router, &cookie, journey).await;
    assert_eq!(looped["arrivedAtDestination"], false, "{looped}");
    assert_eq!(looped["delayProvisional"], true);
    assert_eq!(looped["delayMinutes"], 5);

    // The second leg (ZLA to ZLB) has arrived on the page; the row is of
    // the first leg and has not.
    event(
        &pool,
        trains_id,
        ("mid-arr", "ARRIVAL", "ZLB"),
        ("09:30", "09:31"),
    )
    .await;
    let looped = parity(&pool, &router, &cookie, journey).await;
    assert_eq!(looped["arrivedAtDestination"], false, "{looped}");
    let detail = read_detail(&router, &cookie, journey).await;
    assert_eq!(detail["legs"][1]["arrivedAtDestination"], true);

    // Back at ZLA, 2 late.
    event(
        &pool,
        trains_id,
        ("loop-arr", "ARRIVAL", "ZLA"),
        ("10:00", "10:02"),
    )
    .await;
    let looped = parity(&pool, &router, &cookie, journey).await;
    assert_eq!(looped["arrivedAtDestination"], true, "{looped}");
    assert_eq!(looped["delayMinutes"], 2);
    assert_eq!(looped["delayProvisional"], false);
    assert_eq!(looped["arrivedAt"], format!("{DATE}T10:02:00Z"));

    clean(&pool).await;
}

/// A circle leg ZLB to ZLA ending at the train's origin: its origin
/// departure is not an arrival, nor is a premature record of it on the day.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_circle_leg_row_ignores_the_trains_own_departure_and_a_premature_record() {
    let pool = connect().await;
    let cookie = setup(&pool).await;
    let router = router(pool.clone());
    let journey = new_journey(&pool).await;
    let (trains_id, leg_id) = seed_train_leg(
        &pool,
        journey,
        1,
        &Leg {
            uid: "LEGARR60",
            train_ends: ("ZLA", "ZLA"),
            status: "en_route",
            running_delay: 7,
            ends: ("ZLB", "ZLA"),
            date: today(),
        },
    )
    .await;
    share(&pool, journey, GROUP).await;
    event_ago(
        &pool,
        trains_id,
        ("circle-dep", "DEPARTURE", "ZLA"),
        (67, 60),
    )
    .await;
    let probe = parity(&pool, &router, &cookie, journey).await;
    assert_eq!(probe["arrivedAtDestination"], false, "{probe}");
    assert_eq!(probe["delayMinutes"], 7);
    assert_eq!(probe["delayProvisional"], true);

    record_outcome(&pool, leg_id, Some(7), false).await;
    let recorded = parity(&pool, &router, &cookie, journey).await;
    assert_eq!(recorded["arrivedAtDestination"], false, "{recorded}");
    assert_eq!(recorded["delayProvisional"], true);

    set_status(&pool, trains_id, "en_route").await;
    event_ago(&pool, trains_id, ("circle-arr", "ARRIVAL", "ZLA"), (12, 10)).await;
    let arrived = parity(&pool, &router, &cookie, journey).await;
    assert_eq!(arrived["arrivedAtDestination"], true, "{arrived}");
    assert_eq!(arrived["delayMinutes"], 2);
    assert_eq!(arrived["delayProvisional"], false);

    clean(&pool).await;
}

/// A pruned train: a recorded outcome is arrived (and served), one with
/// nothing recorded is not.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_pruned_trains_row_serves_its_recorded_outcome() {
    let pool = connect().await;
    let cookie = setup(&pool).await;
    let router = router(pool.clone());
    let old = Leg {
        uid: "",
        train_ends: ("ZLA", "ZLD"),
        status: "",
        running_delay: 0,
        ends: ("ZLA", "ZLB"),
        date: DATE.parse().unwrap(),
    };
    let recorded_journey = new_journey(&pool).await;
    let recorded = seed_leg_row(&pool, recorded_journey, 1, &old, None).await;
    record_outcome(&pool, recorded, Some(-3), false).await;
    let bare_journey = new_journey(&pool).await;
    seed_leg_row(&pool, bare_journey, 1, &old, None).await;
    for journey in [recorded_journey, bare_journey] {
        share(&pool, journey, GROUP).await;
    }

    let done = parity(&pool, &router, &cookie, recorded_journey).await;
    assert_eq!(done["arrivedAtDestination"], true, "{done}");
    assert_eq!(done["delayMinutes"], -3);
    assert_eq!(done["delayProvisional"], false);
    assert_eq!(done["arrivedAt"], Value::Null);
    let bare = parity(&pool, &router, &cookie, bare_journey).await;
    assert_eq!(bare["arrivedAtDestination"], false, "{bare}");

    clean(&pool).await;
}

/// A pruned leg recorded as cancelled WITH a delay (cancelled after the
/// passenger got off): a cancellation is trusted only with evidence the
/// train reached the stop, which a pruned train cannot give, so with no kept
/// copy no delay is served, as on the page; with the copy the page serves
/// the recorded delay and so do the rows.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_pruned_cancelled_leg_with_a_delay_agrees_with_the_page_with_and_without_a_copy() {
    let pool = connect().await;
    let cookie = setup(&pool).await;
    let router = router(pool.clone());
    let old = Leg {
        uid: "",
        train_ends: ("ZLA", "ZLD"),
        status: "",
        running_delay: 0,
        ends: ("ZLA", "ZLB"),
        date: DATE.parse().unwrap(),
    };
    // No copy.
    let bare = new_journey(&pool).await;
    let leg = seed_leg_row(&pool, bare, 1, &old, None).await;
    record_outcome(&pool, leg, Some(15), true).await;
    share(&pool, bare, GROUP).await;
    let none = parity(&pool, &router, &cookie, bare).await;
    assert_eq!(none["delayMinutes"], Value::Null, "{none}");
    assert_eq!(none["arrivedAtDestination"], false);

    // With the leg's own copy, kept before the train was pruned.
    let kept = new_journey(&pool).await;
    let (trains_id, leg) = seed_train_leg(
        &pool,
        kept,
        2,
        &Leg {
            uid: "LEGARR70",
            status: "cancelled",
            running_delay: 0,
            ..old
        },
    )
    .await;
    record_outcome(&pool, leg, Some(15), true).await;
    snapshot_legs(&pool).await.expect("snapshot");
    sqlx::query("DELETE FROM trains WHERE id = $1")
        .bind(trains_id)
        .execute(&pool)
        .await
        .unwrap();
    share(&pool, kept, GROUP).await;
    let copy = parity(&pool, &router, &cookie, kept).await;
    assert_eq!(copy["delayMinutes"], 15, "{copy}");
    assert_eq!(copy["delayProvisional"], false);

    clean(&pool).await;
}

/// Remaining difference, documented: a pruned leg dated TODAY with a plain
/// recorded outcome is served that outcome on a group row (the leg-snapshot
/// contract, `group_and_shared_journey_lists_show_a_pruned_legs_outcome`),
/// where the journey page, which trusts a record only with evidence, a
/// finished train or settled data, serves none. Dated before today
/// (settled) they agree (`a_pruned_trains_row_serves_its_recorded_outcome`).
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_pruned_leg_dated_today_shows_its_record_on_the_row_but_not_the_page() {
    let pool = connect().await;
    let cookie = setup(&pool).await;
    let router = router(pool.clone());
    let day = Leg {
        uid: "",
        train_ends: ("ZLA", "ZLD"),
        status: "",
        running_delay: 0,
        ends: ("ZLA", "ZLB"),
        date: today(),
    };
    let journey = new_journey(&pool).await;
    let leg = seed_leg_row(&pool, journey, 1, &day, None).await;
    record_outcome(&pool, leg, Some(5), false).await;
    share(&pool, journey, GROUP).await;
    let page = page_fields(&read_detail(&router, &cookie, journey).await, 0);
    assert_eq!(page["delayMinutes"], Value::Null, "{page}");
    let rows = group_rows(&pool).await;
    assert_eq!(rows[&journey]["delayMinutes"], 5);
    assert_eq!(rows[&journey]["status"], "completed");
    clean(&pool).await;
}

/// A walk, first in `journey`, that ended yesterday.
async fn seed_walk_yesterday(pool: &PgPool, journey: i64) {
    sqlx::query(
        "INSERT INTO journey_legs (journey_id, leg_order, service_date, match_mode, kind, \
             transit_mode, planned_departure, planned_arrival) \
         VALUES ($1, 1, $2, 'manual', 'untracked', 'walk', now() - INTERVAL '25 hours', \
                 now() - INTERVAL '24 hours')",
    )
    .bind(journey)
    .bind(today() - chrono::Days::new(1))
    .execute(pool)
    .await
    .expect("seed walk");
}

/// The journey's row in the group list and in the member's shared list,
/// which agree on both dates.
async fn row_dates(pool: &PgPool, journey: i64) -> (Value, Value) {
    let group = group_rows(pool).await;
    let row = &group[&journey];
    let dates = (row["serviceDate"].clone(), row["legServiceDate"].clone());
    let shared = shared_rows(pool).await;
    let (.., shared) = shared
        .iter()
        .find(|(id, ..)| *id == journey)
        .expect("the journey is in the shared list");
    assert_eq!(shared["serviceDate"], dates.0, "{shared}");
    assert_eq!(shared["legServiceDate"], dates.1, "{shared}");
    dates
}

/// A journey that starts with a walk the day before its train: the row's
/// `serviceDate` is still the first leg's, but the lookups (tracking phase,
/// the delay, the judgement) use the summarised train leg's own date, so the
/// row reads as the page's leg does.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_row_looks_its_train_up_on_the_trains_own_service_date() {
    let pool = connect().await;
    let cookie = setup(&pool).await;
    let router = router(pool.clone());
    let journey = new_journey(&pool).await;
    let yesterday = today() - chrono::Days::new(1);
    seed_walk_yesterday(&pool, journey).await;
    let (trains_id, _) = seed_train_leg(
        &pool,
        journey,
        2,
        &Leg {
            uid: "LEGARR71",
            train_ends: ("ZLA", "ZLD"),
            status: "en_route",
            running_delay: 4,
            ends: ("ZLA", "ZLB"),
            date: today(),
        },
    )
    .await;
    event_ago(&pool, trains_id, ("walk-arr", "ARRIVAL", "ZLB"), (12, 10)).await;
    share(&pool, journey, GROUP).await;
    let agreed = parity_at(&pool, &router, &cookie, journey, 1).await;
    assert_eq!(agreed["arrivedAtDestination"], true, "{agreed}");
    let page = read_detail(&router, &cookie, journey).await;
    let rows = group_rows(&pool).await;
    let row = &rows[&journey];
    assert_eq!(
        row["trackingPhase"], page["legs"][1]["trackedTrainState"]["trackingPhase"],
        "{row}"
    );
    // `serviceDate` is still the first leg's; `legServiceDate` is the
    // train's.
    assert_eq!(
        row_dates(&pool, journey).await,
        (json!(yesterday.to_string()), json!(today().to_string()))
    );
    assert_eq!(
        row["legServiceDate"],
        page["legs"][1]["trackedTrainState"]["serviceDate"]
    );
    clean(&pool).await;
}

/// `legServiceDate` is the date of the leg the row summarises: an overnight
/// train keeps the day it started on, a later train leg does not count, and
/// a journey with no train leg has its first leg's.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_row_carries_the_service_date_of_the_leg_it_summarises() {
    let pool = connect().await;
    let _cookie = setup(&pool).await;
    let yesterday = today() - chrono::Days::new(1);
    let tomorrow = today() + chrono::Days::new(1);
    let train = |uid: &'static str, date: chrono::NaiveDate| Leg {
        uid,
        train_ends: ("ZLA", "ZLD"),
        status: "en_route",
        running_delay: 0,
        ends: ("ZLA", "ZLB"),
        date,
    };

    // Started yesterday, still running.
    let overnight = new_journey(&pool).await;
    seed_train_leg(&pool, overnight, 1, &train("LEGARR72", yesterday)).await;
    // A walk yesterday, a train today, another tomorrow.
    let several = new_journey(&pool).await;
    seed_walk_yesterday(&pool, several).await;
    seed_train_leg(&pool, several, 2, &train("LEGARR73", today())).await;
    seed_train_leg(&pool, several, 3, &train("LEGARR74", tomorrow)).await;
    let walk_only = new_journey(&pool).await;
    seed_walk_yesterday(&pool, walk_only).await;
    // A walk yesterday, then a leg today with no train picked.
    let open = new_journey(&pool).await;
    seed_walk_yesterday(&pool, open).await;
    sqlx::query(
        "INSERT INTO journey_legs (journey_id, leg_order, service_date, origin_crs, \
             destination_crs, match_mode) \
         VALUES ($1, 2, $2, 'ZLA', 'ZLB', 'unmatched')",
    )
    .bind(open)
    .bind(today())
    .execute(&pool)
    .await
    .expect("seed open leg");

    for (journey, leg_date) in [
        (overnight, yesterday),
        (several, today()),
        (walk_only, yesterday),
        (open, today()),
    ] {
        share(&pool, journey, GROUP).await;
        assert_eq!(
            row_dates(&pool, journey).await,
            (json!(yesterday.to_string()), json!(leg_date.to_string()))
        );
    }
    clean(&pool).await;
}

/// A train's own date wins when the leg holds another: a client can bind a
/// train of a different date to a leg without changing the leg's search.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_row_carries_its_trains_date_when_the_legs_own_differs() {
    let pool = connect().await;
    let _cookie = setup(&pool).await;
    let yesterday = today() - chrono::Days::new(1);
    let journey = new_journey(&pool).await;
    seed_train_leg(
        &pool,
        journey,
        1,
        &Leg {
            uid: "LEGARR75",
            train_ends: ("ZLA", "ZLD"),
            status: "en_route",
            running_delay: 0,
            ends: ("ZLA", "ZLB"),
            date: today(),
        },
    )
    .await;
    sqlx::query("UPDATE journey_legs SET service_date = $2 WHERE journey_id = $1")
        .bind(journey)
        .bind(yesterday)
        .execute(&pool)
        .await
        .expect("move the leg's own date");
    share(&pool, journey, GROUP).await;
    assert_eq!(
        row_dates(&pool, journey).await,
        (json!(yesterday.to_string()), json!(today().to_string()))
    );
    clean(&pool).await;
}
