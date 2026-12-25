//! Revision writes against a live database (`DATABASE_URL`), on a
//! synthetic date with their own trains, stations and user.

use super::*;
use crate::data::journeys;
use crate::test_support::{FixtureCleanup, assert_synthetic_date};
use sqlx::postgres::PgPoolOptions;

const USER: &str = "revision-test-user";

fn date() -> NaiveDate {
    let date = NaiveDate::from_ymd_opt(2099, 5, 4).expect("valid date");
    assert_synthetic_date(date);
    date
}

async fn connect() -> PgPool {
    let database_url =
        std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
    PgPoolOptions::new()
        .connect(&database_url)
        .await
        .expect("connect to postgres")
}

async fn cleanup(pool: &PgPool) -> FixtureCleanup {
    FixtureCleanup::new(
        pool,
        [
            format!("DELETE FROM journeys WHERE user_id = '{USER}'"),
            format!("DELETE FROM train_subscriptions WHERE user_id = '{USER}'"),
            format!("DELETE FROM users WHERE id = '{USER}'"),
            "DELETE FROM trains WHERE service_date = '2099-05-04' \
             AND train_uid IN ('RV0001', 'RV0002')"
                .to_string(),
            "DELETE FROM schedule_calling_points_full WHERE service_date = '2099-05-04' \
             AND uid IN ('RV0001', 'RV0002')"
                .to_string(),
            "DELETE FROM tiploc_crs WHERE tiploc IN ('RVTSTA', 'RVTSTB')".to_string(),
        ],
    )
    .await
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

/// Two trains from ZRA (RVTSTA) to ZRB (RVTSTB): RV0001 10:00-11:00 and
/// RV0002 10:30-11:30, public times.
async fn seed(pool: &PgPool) -> (i64, i64) {
    exec(pool, &format!("INSERT INTO users (id) VALUES ('{USER}')")).await;
    exec(
        pool,
        "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) VALUES \
         ('RVTSTA', 'ZRA', 'Revision A', 'RVA', 1), ('RVTSTB', 'ZRB', 'Revision B', 'RVB', 1)",
    )
    .await;
    for (uid, dep, arr) in [("RV0001", "10:00", "11:00"), ("RV0002", "10:30", "11:30")] {
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_calling_points_full \
                     (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, \
                      booked_arrival, public_arrival, day_offset) VALUES \
                 ('2099-05-04', '{uid}', 1, 'RVTSTA', 'origin', '{dep}', '{dep}', NULL, NULL, 0), \
                 ('2099-05-04', '{uid}', 2, 'RVTSTB', 'terminate', NULL, NULL, '{arr}', '{arr}', 0)"
            ),
        )
        .await;
    }
    let one = ds_store::trains::find_or_create_train(pool, "RV0001", date())
        .await
        .expect("train 1");
    let two = ds_store::trains::find_or_create_train(pool, "RV0002", date())
        .await
        .expect("train 2");
    (one, two)
}

async fn create(pool: &PgPool, trains_id: i64) -> (i64, i64) {
    let mut tx = pool.begin().await.expect("begin");
    let (journey_id, legs) = journeys::create_journey_from_itinerary(
        &mut tx,
        USER,
        None,
        "web",
        &[journeys::ItineraryLeg::Train {
            trains_id,
            service_date: date(),
            origin_crs: Some("ZRA".to_string()),
            destination_crs: Some("ZRB".to_string()),
            booked: BookedCall::default(),
        }],
    )
    .await
    .expect("create journey");
    tx.commit().await.expect("commit");
    (journey_id, legs[0].0)
}

fn london(hour: u32, minute: u32) -> DateTime<Utc> {
    let local = date().and_hms_opt(hour, minute, 0).expect("time");
    match common::zone::london_resolve(local) {
        common::zone::LocalTime::Single(at) => at,
        other => panic!("{local} is not a single London time: {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn creating_a_journey_writes_the_booked_plan_and_a_change_before_travel_refreshes_it() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, two) = seed(&pool).await;
    let (journey_id, leg_id) = create(&pool, one).await;

    let revisions = list_revisions(&pool, journey_id).await.expect("list");
    assert_eq!(revisions.len(), 1);
    let booked = &revisions[0];
    assert_eq!(
        (
            booked.revision_no,
            booked.reason.as_str(),
            booked.is_compensation_baseline
        ),
        (1, "booked", true)
    );
    assert_eq!(booked.legs.len(), 1);
    let leg = &booked.legs[0];
    assert_eq!(leg.train_uid.as_deref(), Some("RV0001"));
    assert_eq!(leg.source_leg_id, Some(leg_id));
    assert_eq!(
        (leg.booked_departure, leg.booked_arrival),
        (Some(london(10, 0)), Some(london(11, 0)))
    );

    // Change train before travel: still one revision, now the new train.
    journeys::create_subscription_and_bind_leg(&pool, journey_id, leg_id, USER, two)
        .await
        .expect("change train")
        .expect("bound");
    let revisions = list_revisions(&pool, journey_id).await.expect("list");
    assert_eq!(revisions.len(), 1);
    let leg = &revisions[0].legs[0];
    assert_eq!(leg.train_uid.as_deref(), Some("RV0002"));
    assert_eq!(leg.booked_departure, Some(london(10, 30)));
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_refresh_keeps_the_booked_times_of_an_unchanged_leg() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, _) = seed(&pool).await;
    let (journey_id, _) = create(&pool, one).await;
    // The timetable moves after booking; a planning edit refreshes.
    exec(
        &pool,
        "UPDATE schedule_calling_points_full SET public_departure = '10:05' \
         WHERE service_date = '2099-05-04' AND uid = 'RV0001' AND seq = 1",
    )
    .await;
    let mut conn = pool.acquire().await.expect("acquire");
    record_plan_change(&mut conn, journey_id, london(8, 0))
        .await
        .expect("record");
    drop(conn);
    let revisions = list_revisions(&pool, journey_id).await.expect("list");
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0].legs[0].booked_departure, Some(london(10, 0)));
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_change_after_the_journey_starts_appends_a_revision_and_keeps_the_booked_one() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, two) = seed(&pool).await;
    let (journey_id, leg_id) = create(&pool, one).await;

    // At 10:10 the first train has left: the change is a replacement.
    let mut tx = pool.begin().await.expect("begin");
    assert!(
        !still_planning(&mut tx, journey_id, london(10, 10))
            .await
            .expect("planning")
    );
    let tracking_id =
        crate::data::train_tracking::create_subscription_for_train(&mut *tx, two, USER)
            .await
            .expect("subscribe");
    sqlx::query("UPDATE journey_legs SET train_subscription_id = $1 WHERE id = $2")
        .bind(tracking_id)
        .bind(leg_id)
        .execute(&mut *tx)
        .await
        .expect("rebind");
    record_plan_change(&mut tx, journey_id, london(10, 10))
        .await
        .expect("record");
    // Recording an unchanged plan again writes nothing.
    record_plan_change(&mut tx, journey_id, london(10, 11))
        .await
        .expect("record again");
    tx.commit().await.expect("commit");

    let revisions = list_revisions(&pool, journey_id).await.expect("list");
    assert_eq!(revisions.len(), 2, "{revisions:?}");
    let (latest, booked) = (&revisions[0], &revisions[1]);
    assert_eq!(
        (
            latest.revision_no,
            latest.reason.as_str(),
            latest.cause.as_deref()
        ),
        (2, "replace", Some("user_choice"))
    );
    assert_eq!(latest.legs[0].train_uid.as_deref(), Some("RV0002"));
    // The booked plan is kept; its leg lives on in revision 2 (same leg
    // id), so it stays planned. A chosen change moves the baseline.
    assert_eq!(booked.legs[0].train_uid.as_deref(), Some("RV0001"));
    assert_eq!(booked.legs[0].fate, "planned");
    assert!(latest.is_compensation_baseline);
    assert!(!booked.is_compensation_baseline);

    let summary = summary(&pool, journey_id).await.expect("summary");
    assert_eq!(summary.revision_count, 2);
}

/// RV0001 calls at ZRA twice, leaving at `first` and `second`, and gets to ZRB
/// at 11:30. Called again, it retimes the train.
async fn comes_back(pool: &PgPool, first: &str, second: &str) {
    exec(
        pool,
        "DELETE FROM schedule_calling_points_full \
         WHERE service_date = '2099-05-04' AND uid = 'RV0001'",
    )
    .await;
    exec(
        pool,
        &format!(
            "INSERT INTO schedule_calling_points_full \
                 (service_date, uid, seq, tiploc, kind, booked_arrival, booked_departure, \
                  day_offset) VALUES \
             ('2099-05-04', 'RV0001', 1, 'RVTSTA', 'origin', NULL, '{first}', 0), \
             ('2099-05-04', 'RV0001', 2, 'RVTSTA', 'intermediate', '{second}', '{second}', 0), \
             ('2099-05-04', 'RV0001', 3, 'RVTSTB', 'terminate', '11:30', NULL, 0)"
        ),
    )
    .await;
}

/// Keeps RV0001's calls as they are now on the train, as when it was first
/// tracked.
async fn store_calls(pool: &PgPool, first: &str, second: &str) {
    let call = |tiploc: &str, kind: &str, arrival: Option<&str>, departure: Option<&str>| {
        serde_json::json!({
            "tiploc": tiploc, "kind": kind, "dayOffset": 0,
            "bookedArrival": arrival, "bookedDeparture": departure,
        })
    };
    let (first, second) = (format!("{first}:00"), format!("{second}:00"));
    sqlx::query(
        "UPDATE trains SET calling_points = $1 \
         WHERE service_date = '2099-05-04' AND train_uid = 'RV0001'",
    )
    .bind(serde_json::json!([
        call("RVTSTA", "Origin", None, Some(&first)),
        call("RVTSTA", "Intermediate", Some(&second), Some(&second)),
        call("RVTSTB", "Terminate", Some("11:30:00"), None),
    ]))
    .execute(pool)
    .await
    .expect("store the calls");
}

/// Picks the leg's train again at `departure`, as the route does, at `now`.
/// The departures booked since, newest plan first.
async fn pick(
    pool: &PgPool,
    (journey_id, leg_id): (i64, i64),
    departure: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Vec<Option<DateTime<Utc>>> {
    let mut tx = pool.begin().await.expect("begin");
    let before = BookedCall {
        departure: sqlx::query_scalar("SELECT booked_departure FROM journey_legs WHERE id = $1")
            .bind(leg_id)
            .fetch_one(&mut *tx)
            .await
            .expect("the leg"),
        arrival: None,
    };
    sqlx::query("UPDATE journey_legs SET booked_departure = $1 WHERE id = $2")
        .bind(departure)
        .bind(leg_id)
        .execute(&mut *tx)
        .await
        .expect("pick");
    let repick = (before.departure != Some(departure)).then_some(Repick { leg_id, before });
    record_train_pick(&mut tx, journey_id, repick, now)
        .await
        .expect("record");
    tx.commit().await.expect("commit");
    booked_departures(pool, journey_id).await
}

async fn booked_departures(pool: &PgPool, journey_id: i64) -> Vec<Option<DateTime<Utc>>> {
    list_revisions(pool, journey_id)
        .await
        .expect("list")
        .iter()
        .map(|revision| revision.legs[0].booked_departure)
        .collect()
}

/// A save that changes nothing about the plan.
async fn save(pool: &PgPool, journey_id: i64, now: DateTime<Utc>) -> Vec<Option<DateTime<Utc>>> {
    let mut conn = pool.acquire().await.expect("acquire");
    record_plan_change(&mut conn, journey_id, now)
        .await
        .expect("record");
    booked_departures(pool, journey_id).await
}

/// A new plan, whatever changed.
async fn replan(pool: &PgPool, journey_id: i64, now: DateTime<Utc>) -> Vec<Option<DateTime<Utc>>> {
    let mut conn = pool.acquire().await.expect("acquire");
    append_revision(
        &mut conn,
        journey_id,
        &RevisionMeta::user_choice(),
        None,
        now,
    )
    .await
    .expect("append");
    booked_departures(pool, journey_id).await
}

/// The same train picked again for its other call: before travel the booked
/// plan takes it, even with the old call's times kept from before; after, it
/// is a new plan, once.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn picking_the_trains_other_call_changes_the_plan() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, _) = seed(&pool).await;
    comes_back(&pool, "10:00", "10:40").await;
    let leg = create(&pool, one).await;
    let (first, second) = (Some(london(10, 0)), Some(london(10, 40)));
    assert_eq!(
        pick(&pool, leg, london(10, 40), london(8, 0)).await,
        [second]
    );
    assert_eq!(pick(&pool, leg, london(10, 0), london(8, 1)).await, [first]);
    // 10:10: the train has left its first call.
    assert_eq!(
        pick(&pool, leg, london(10, 40), london(10, 10)).await,
        [second, first]
    );
    assert_eq!(
        pick(&pool, leg, london(10, 40), london(10, 11)).await,
        [second, first],
        "nothing changed"
    );
    // A time that is none of the train's calls (another train's, left by an
    // older service) is not booked, and is not a new pick on every later save.
    exec(
        &pool,
        &format!(
            "UPDATE journey_legs SET booked_departure = '2099-05-04T18:00:00Z' WHERE id = {}",
            leg.1
        ),
    )
    .await;
    let plans = [first, second, first];
    assert_eq!(replan(&pool, leg.0, london(10, 12)).await, plans);
    assert_eq!(save(&pool, leg.0, london(10, 13)).await, plans);
}

/// A leg with nothing picked is booked at the train's first call. Picking the
/// second after travel has started is a new plan.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_first_pick_after_travel_starts_books_its_call() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, _) = seed(&pool).await;
    comes_back(&pool, "10:00", "10:40").await;
    let leg = create(&pool, one).await;
    let (first, second) = (Some(london(10, 0)), Some(london(10, 40)));
    assert_eq!(save(&pool, leg.0, london(8, 0)).await, [first]);
    let plans = [second, first];
    assert_eq!(
        pick(&pool, leg, london(10, 40), london(10, 10)).await,
        plans
    );
    assert_eq!(save(&pool, leg.0, london(10, 11)).await, plans);
}

/// Picked at 10:20, the first of two calls, since retimed to 10:05. The other
/// is now at 10:25, nearer to the time picked. A plan written since books
/// 10:05, the call every page reads the leg at.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_plan_written_after_a_retiming_books_the_call_picked_not_the_nearest() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, _) = seed(&pool).await;
    comes_back(&pool, "10:20", "10:40").await;
    store_calls(&pool, "10:20", "10:40").await;
    let leg = create(&pool, one).await;
    let (before, after) = (Some(london(10, 20)), Some(london(10, 5)));
    assert_eq!(
        pick(&pool, leg, london(10, 20), london(8, 0)).await,
        [before]
    );
    comes_back(&pool, "10:05", "10:25").await;
    // Another change to the journey leaves this leg's booked times as they
    // were, as for any leg. Once travel has started it is not a new plan.
    assert_eq!(save(&pool, leg.0, london(8, 1)).await, [before]);
    assert_eq!(save(&pool, leg.0, london(10, 21)).await, [before]);
    let plans = [after, before];
    assert_eq!(replan(&pool, leg.0, london(10, 22)).await, plans);
    assert_eq!(save(&pool, leg.0, london(10, 23)).await, plans);
    // Picking the same call again, at its time now, is no change either.
    assert_eq!(pick(&pool, leg, london(10, 5), london(10, 24)).await, plans);
}

/// A plan written after one retiming, and then the train retimed again: the
/// time that plan booked is now the other call's. A save that changes nothing
/// adds no plan, and the compensation baseline stays where it was.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_second_retiming_adds_no_plan() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, _) = seed(&pool).await;
    comes_back(&pool, "10:20", "10:40").await;
    store_calls(&pool, "10:20", "10:40").await;
    let leg = create(&pool, one).await;
    let (booked, later) = (Some(london(10, 20)), Some(london(10, 40)));
    assert_eq!(
        pick(&pool, leg, london(10, 20), london(8, 0)).await,
        [booked]
    );
    comes_back(&pool, "10:40", "11:00").await;
    let plans = [later, booked];
    assert_eq!(replan(&pool, leg.0, london(10, 21)).await, plans);
    comes_back(&pool, "10:20", "10:40").await;
    for minute in [22, 23] {
        assert_eq!(save(&pool, leg.0, london(10, minute)).await, plans);
    }
    let baselines: Vec<bool> = list_revisions(&pool, leg.0)
        .await
        .expect("list")
        .iter()
        .map(|revision| revision.is_compensation_baseline)
        .collect();
    assert_eq!(baselines, [true, false]);
}

/// Picked again after a retiming, before travel: the booked plan takes the
/// time picked, though the call is the same.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_call_picked_again_before_travel_is_booked_at_its_time_now() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, _) = seed(&pool).await;
    comes_back(&pool, "10:00", "10:40").await;
    store_calls(&pool, "10:00", "10:40").await;
    let leg = create(&pool, one).await;
    let (before, after) = (Some(london(10, 40)), Some(london(10, 50)));
    assert_eq!(
        pick(&pool, leg, london(10, 40), london(8, 0)).await,
        [before]
    );
    comes_back(&pool, "10:10", "10:50").await;
    assert_eq!(
        pick(&pool, leg, london(10, 50), london(8, 1)).await,
        [after]
    );
}

/// Saved with no call picked and retimed since: picking the call the plan
/// already has, at its time now, is no new plan, and the compensation baseline
/// stays on the booked one. The train's other call is a new plan.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_first_pick_of_the_call_booked_adds_no_plan_after_a_retiming() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, _) = seed(&pool).await;
    comes_back(&pool, "10:00", "10:40").await;
    store_calls(&pool, "10:00", "10:40").await;
    let leg = create(&pool, one).await;
    let booked = Some(london(10, 0));
    assert_eq!(save(&pool, leg.0, london(8, 0)).await, [booked]);
    comes_back(&pool, "10:05", "10:45").await;
    assert_eq!(
        pick(&pool, leg, london(10, 5), london(10, 10)).await,
        [booked]
    );
    let revisions = list_revisions(&pool, leg.0).await.expect("list");
    assert!(revisions[0].is_compensation_baseline);
    assert_eq!(
        pick(&pool, leg, london(10, 45), london(10, 11)).await,
        [Some(london(10, 45)), booked]
    );
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_backfill_writes_revision_one_once() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, _) = seed(&pool).await;
    let (journey_id, _) = create(&pool, one).await;
    exec(
        &pool,
        &format!("DELETE FROM journey_revisions WHERE journey_id = {journey_id}"),
    )
    .await;
    let backfill = ds_store::migrate::migration_sql(20_261_023_090_500);
    for _ in 0..2 {
        let mut tx = pool.begin().await.expect("begin");
        sqlx::raw_sql(backfill)
            .execute(&mut *tx)
            .await
            .expect("backfill");
        tx.commit().await.expect("commit");
    }
    let revisions = list_revisions(&pool, journey_id).await.expect("list");
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0].reason, "booked");
    assert_eq!(revisions[0].actor, "system");
    assert_eq!(revisions[0].legs[0].booked_arrival, Some(london(11, 0)));
}

/// Every edit of a journey that has started and has no revision (an older
/// release made it) keeps the plan it had as revision 1.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn an_edit_of_a_started_journey_with_no_revision_keeps_the_plan_it_had() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, two) = seed(&pool).await;
    // Left long ago, so the journey has started.
    let bus = |to: &str| journeys::UntrackedLeg {
        transit_mode: "bus".to_string(),
        origin_place: Some("Stop A".to_string()),
        destination_place: Some(to.to_string()),
        line_name: None,
        planned_departure: "2026-01-05T09:00:00Z".parse().expect("time"),
        planned_arrival: "2026-01-05T09:30:00Z".parse().expect("time"),
        origin_stop_id: None,
        destination_stop_id: None,
        timetable: None,
    };
    for edit in ["change train", "add a leg", "edit a leg", "remove a leg"] {
        let (journey_id, train_leg) = create(&pool, one).await;
        let added =
            journeys::add_untracked_leg_to_journey_at(&pool, journey_id, USER, &bus("B"), None)
                .await
                .expect("add the bus");
        let journeys::AddLegOutcome::Added(bus_leg) = added else {
            panic!("not added");
        };
        exec(
            &pool,
            &format!("DELETE FROM journey_revisions WHERE journey_id = {journey_id}"),
        )
        .await;

        match edit {
            "change train" => {
                journeys::create_subscription_and_bind_leg(&pool, journey_id, train_leg, USER, two)
                    .await
                    .expect(edit)
                    .expect("bound");
            }
            "add a leg" => {
                journeys::add_untracked_leg_to_journey_at(&pool, journey_id, USER, &bus("C"), None)
                    .await
                    .expect(edit);
            }
            "edit a leg" => {
                journeys::update_untracked_leg(&pool, journey_id, bus_leg, USER, &bus("C"))
                    .await
                    .expect(edit);
            }
            _ => {
                let journey_gone = journeys::delete_leg(&pool, journey_id, bus_leg, USER)
                    .await
                    .expect(edit);
                assert_eq!(journey_gone, Some(false));
            }
        }

        let revisions = list_revisions(&pool, journey_id).await.expect("list");
        assert_eq!(revisions.len(), 2, "{edit}: {revisions:?}");
        let booked = &revisions[1];
        assert_eq!((booked.revision_no, booked.reason.as_str()), (1, "booked"));
        let plan: Vec<_> = booked
            .legs
            .iter()
            .map(|leg| (leg.train_uid.as_deref(), leg.destination_place.as_deref()))
            .collect();
        assert_eq!(plan, [(Some("RV0001"), None), (None, Some("B"))], "{edit}");
    }
}
