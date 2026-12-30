//! Revision writes against a live database (`DATABASE_URL`), on a
//! synthetic date with their own trains, stations and user.

use super::*;
use crate::data::journeys;
use crate::test_support::{FixtureCleanup, assert_synthetic_date};
use sqlx::postgres::PgPoolOptions;

pub(crate) const USER: &str = "revision-test-user";

pub(crate) fn date() -> NaiveDate {
    let date = NaiveDate::from_ymd_opt(2099, 5, 4).expect("valid date");
    assert_synthetic_date(date);
    date
}

pub(crate) async fn connect() -> PgPool {
    let database_url =
        std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
    PgPoolOptions::new()
        .connect(&database_url)
        .await
        .expect("connect to postgres")
}

pub(crate) async fn cleanup(pool: &PgPool) -> FixtureCleanup {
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
            "DELETE FROM darwin_calls WHERE rid = '209905048RV0001'".to_string(),
            "DELETE FROM darwin_services WHERE rid = '209905048RV0001'".to_string(),
            "DELETE FROM tracked_stop_boards WHERE train_uid = 'RV0001'".to_string(),
            "DELETE FROM tracked_stop_arrival_boards WHERE train_uid = 'RV0001'".to_string(),
        ],
    )
    .await
}

pub(crate) async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

/// Two trains from ZRA (RVTSTA) to ZRB (RVTSTB): RV0001 10:00-11:00 and
/// RV0002 10:30-11:30, public times.
pub(crate) async fn seed(pool: &PgPool) -> (i64, i64) {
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

pub(crate) async fn create(pool: &PgPool, trains_id: i64) -> (i64, i64) {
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

pub(crate) fn london(hour: u32, minute: u32) -> DateTime<Utc> {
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
        let added = journeys::add_untracked_leg_to_journey(&pool, journey_id, USER, &bus("B"))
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
                journeys::add_untracked_leg_to_journey(&pool, journey_id, USER, &bus("C"))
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

/// RV0001's Darwin service with its schedule, sent ahead of the day.
pub(crate) const DARWIN_SCHEDULE: &str = "\
WITH s AS (INSERT INTO darwin_services (rid, uid, ssd, schedule_ts, message_ts) \
           VALUES ('209905048RV0001', 'RV0001', '2099-05-04', now(), now())) \
INSERT INTO darwin_calls (rid, tiploc, wtd, ssd, ptd, schedule_ts) \
VALUES ('209905048RV0001', 'RVTSTA', '10:00', '2099-05-04', '10:00', now())";

/// A station board read for RV0001's first stop.
pub(crate) const BOARD: &str = "\
INSERT INTO tracked_stop_boards (train_uid, service_date, crs, polled_at, departures) \
VALUES ('RV0001', '2099-05-04', 'ZRA', now(), '[]')";

/// `sql` with `{train}` as RV0001's id. The writers' tables: through the owner,
/// as the api's own role only reads them.
pub(crate) async fn feed(pool: &PgPool, sql: &[&str]) {
    let owner = ds_store::test_support::schedule_fixture_pool(pool).await;
    for sql in sql {
        exec(
            &owner,
            &sql.replace(
                "{train}",
                "(SELECT id FROM trains WHERE train_uid = 'RV0001' \
                                          AND service_date = '2099-05-04')",
            ),
        )
        .await;
    }
}

pub(crate) async fn change_train(pool: &PgPool, (journey_id, leg_id): (i64, i64), trains_id: i64) {
    journeys::create_subscription_and_bind_leg(pool, journey_id, leg_id, USER, trains_id)
        .await
        .expect("change train")
        .expect("bound");
}

type Plan = (i32, Vec<Option<String>>);

/// The trains of each of the journey's plans, newest first.
async fn plans(pool: &PgPool, journey_id: i64) -> Vec<Plan> {
    list_revisions(pool, journey_id)
        .await
        .expect("list")
        .into_iter()
        .map(|revision| {
            let trains = revision.legs.into_iter().map(|leg| leg.train_uid);
            (revision.revision_no, trains.collect())
        })
        .collect()
}

/// A plan's number and its legs' trains, `""` for a leg with none.
fn plan(no: i32, trains: &[&str]) -> Plan {
    let uid = |uid: &&str| (!uid.is_empty()).then(|| (*uid).to_string());
    (no, trains.iter().map(uid).collect())
}

fn tube(departure: DateTime<Utc>) -> journeys::UntrackedLeg {
    journeys::UntrackedLeg {
        transit_mode: "tube".to_string(),
        origin_place: Some("Revision B".to_string()),
        destination_place: Some("Revision C".to_string()),
        line_name: None,
        planned_departure: departure,
        planned_arrival: departure + chrono::Duration::minutes(20),
        origin_stop_id: None,
        destination_stop_id: None,
        timetable: None,
    }
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_change_keeps_the_booked_plan_once_a_train_of_it_has_live_data() {
    let status = "UPDATE darwin_calls SET platform = '4', ts_ts = now() \
                  WHERE rid = '209905048RV0001'";
    let call_cancelled = "UPDATE darwin_calls SET is_cancelled = TRUE \
                          WHERE rid = '209905048RV0001'";
    let deleted = "UPDATE darwin_services SET is_deleted = TRUE WHERE rid = '209905048RV0001'";
    let retimed = "UPDATE schedule_calling_points_full \
                   SET booked_departure = '10:05', public_departure = '10:05' \
                   WHERE service_date = '2099-05-04' AND uid = 'RV0001' AND seq = 1";
    let withdrawn = "DELETE FROM schedule_calling_points_full \
                     WHERE service_date = '2099-05-04' AND uid = 'RV0001'";
    let cases: [(&str, &[&str], bool); 12] = [
        ("nothing", &[], false),
        ("Darwin's schedule alone", &[DARWIN_SCHEDULE], false),
        ("retimed in the timetable", &[retimed], false),
        ("withdrawn from the timetable", &[withdrawn], false),
        (
            "a TRUST report",
            &[
                "INSERT INTO train_movement_events (trains_id, dedup_key, msg_type, raw_body) \
               VALUES ({train}, 'rv-test', '0001', '{}')",
            ],
            true,
        ),
        (
            "a TRUST cancellation",
            &["INSERT INTO train_current_state (trains_id, status) \
               VALUES ({train}, 'cancelled') \
               ON CONFLICT (trains_id) WHERE trains_id IS NOT NULL \
               DO UPDATE SET status = 'cancelled'"],
            true,
        ),
        (
            "a TRUST cancellation reason",
            &[
                "INSERT INTO train_reasons (trains_id, msg_type, reason_code) \
               VALUES ({train}, '0002', 'TG')",
            ],
            true,
        ),
        ("a Darwin platform", &[DARWIN_SCHEDULE, status], true),
        ("a call cancelled", &[DARWIN_SCHEDULE, call_cancelled], true),
        ("deleted by Darwin", &[DARWIN_SCHEDULE, deleted], true),
        ("a departure board", &[BOARD], true),
        (
            "an arrival board",
            &["INSERT INTO tracked_stop_arrival_boards \
                   (train_uid, service_date, crs, polled_at, arrivals) \
               VALUES ('RV0001', '2099-05-04', 'ZRB', now(), '[]')"],
            true,
        ),
    ];
    let pool = connect().await;
    for (what, live, kept) in cases {
        let _cleanup = cleanup(&pool).await;
        let (one, two) = seed(&pool).await;
        let journey = create(&pool, one).await;
        feed(&pool, live).await;
        change_train(&pool, journey, two).await;
        let expected = if kept {
            vec![plan(2, &["RV0002"]), plan(1, &["RV0001"])]
        } else {
            vec![plan(1, &["RV0002"])]
        };
        assert_eq!(plans(&pool, journey.0).await, expected, "{what}");

        // The journey is still being planned, and measured against its plan
        // now, whichever way it was stored.
        let mut conn = pool.acquire().await.expect("acquire");
        assert!(
            still_planning(&mut conn, journey.0, london(10, 10))
                .await
                .expect("planning"),
            "{what}: RV0001 left at 10:00 without them"
        );
        assert!(
            !still_planning(&mut conn, journey.0, london(10, 30))
                .await
                .expect("planning"),
            "{what}: RV0002 leaves at 10:30"
        );
        let revisions = list_revisions(&pool, journey.0).await.expect("list");
        assert!(revisions[0].is_compensation_baseline, "{what}");
        if kept {
            assert!(!revisions[1].is_compensation_baseline, "{what}");
            assert_eq!(
                revisions[1].legs[0].booked_departure,
                Some(london(10, 0)),
                "{what}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn once_a_plan_is_kept_every_later_one_is_and_an_unchanged_one_adds_none() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, two) = seed(&pool).await;
    let journey = create(&pool, one).await;
    feed(&pool, &[BOARD]).await;
    // RV0002 has no live data.
    for trains_id in [two, two, one] {
        change_train(&pool, journey, trains_id).await;
    }
    assert_eq!(
        plans(&pool, journey.0).await,
        [
            plan(3, &["RV0001"]),
            plan(2, &["RV0002"]),
            plan(1, &["RV0001"])
        ]
    );
}

/// RV0001 leaves at 00:20 on the day after its service date.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_night_trains_plan_is_kept_on_either_side_of_midnight() {
    let pool = connect().await;
    let past_midnight = london(0, 10) + chrono::Duration::days(1);
    for (now, live, leg_a_day_on, kept) in [
        (london(23, 50), false, false, false),
        (london(23, 50), true, false, true),
        // Its service date is over: the journey counts as started.
        (past_midnight, false, false, true),
        (past_midnight, true, false, true),
        // Tracked with the leg dated by the clock, not by its train.
        (past_midnight, false, true, false),
        (past_midnight, true, true, true),
    ] {
        let _cleanup = cleanup(&pool).await;
        let (one, two) = seed(&pool).await;
        feed(
            &pool,
            &["UPDATE schedule_calling_points_full \
               SET day_offset = 1, booked_departure = '00:20', public_departure = '00:20' \
               WHERE service_date = '2099-05-04' AND uid IN ('RV0001', 'RV0002') AND seq = 1"],
        )
        .await;
        let (journey_id, leg_id) = create(&pool, one).await;
        if leg_a_day_on {
            for (table, leg) in [
                ("journey_legs", "id"),
                ("journey_revision_legs", "source_leg_id"),
            ] {
                exec(
                    &pool,
                    &format!(
                        "UPDATE {table} SET service_date = '2099-05-05' WHERE {leg} = {leg_id}"
                    ),
                )
                .await;
            }
        }
        if live {
            feed(&pool, &[BOARD]).await;
        }
        let mut tx = pool.begin().await.expect("begin");
        ensure_booked(&mut tx, journey_id).await.expect("booked");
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
        record_plan_change(&mut tx, journey_id, now)
            .await
            .expect("record");
        tx.commit().await.expect("commit");
        assert_eq!(
            plans(&pool, journey_id).await.len(),
            if kept { 2 } else { 1 },
            "at {now}, live data: {live}, leg dated the day after: {leg_a_day_on}"
        );
    }
}

/// A leg that only searches a time window, and a Tube ride, have no live data
/// of their own. They are kept with a train that has.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_window_or_tube_leg_keeps_no_plan_by_itself() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, two) = seed(&pool).await;
    let window = |after: u32, before: u32| common::TimeWindow {
        after: NaiveTime::from_hms_opt(after, 0, 0),
        before: NaiveTime::from_hms_opt(before, 0, 0),
    };
    let journey = journeys::create_journey_with_window_leg(
        &pool,
        USER,
        None,
        "ZRA",
        "ZRB",
        date(),
        window(9, 12),
        window(24, 24),
    )
    .await
    .expect("window leg");
    // A train the window finds has live data, but it isn't on the leg yet.
    feed(&pool, &[BOARD]).await;
    let ride = tube(london(11, 40));
    let added = journeys::add_untracked_leg_to_journey(&pool, journey.0, USER, &ride)
        .await
        .expect("Tube leg");
    let journeys::AddLegOutcome::Added(tube_id) = added else {
        panic!("the Tube leg wasn't added");
    };
    let move_ride = async |minute: u32| {
        let ride = tube(london(11, minute));
        journeys::update_untracked_leg(&pool, journey.0, tube_id, USER, &ride)
            .await
            .expect("move the Tube ride")
    };
    move_ride(45).await;
    assert_eq!(plans(&pool, journey.0).await, [plan(1, &["", ""])]);
    change_train(&pool, journey, one).await;
    assert_eq!(plans(&pool, journey.0).await, [plan(1, &["RV0001", ""])]);

    // Now a train of the plan has: changing either leg keeps it.
    move_ride(50).await;
    change_train(&pool, journey, two).await;
    assert_eq!(
        plans(&pool, journey.0).await,
        [
            plan(3, &["RV0002", ""]),
            plan(2, &["RV0001", ""]),
            plan(1, &["RV0001", ""])
        ]
    );
    let revisions = list_revisions(&pool, journey.0).await.expect("list");
    assert_eq!(revisions[2].legs[1].planned_departure, Some(london(11, 45)));
    assert_eq!(revisions[1].legs[1].planned_departure, Some(london(11, 50)));
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn two_changes_at_once_each_keep_the_plan_before_them() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, two) = seed(&pool).await;
    let journey = create(&pool, one).await;
    feed(&pool, &[BOARD]).await;
    let ride = tube(london(11, 40));
    let ((), added) = tokio::join!(
        change_train(&pool, journey, two),
        journeys::add_untracked_leg_to_journey(&pool, journey.0, USER, &ride),
    );
    assert!(matches!(
        added.expect("add a leg"),
        journeys::AddLegOutcome::Added(_)
    ));
    let plans = plans(&pool, journey.0).await;
    assert_eq!(plans.len(), 3, "{plans:?}");
    assert_eq!(plans[0], plan(3, &["RV0002", ""]));
    assert_eq!(plans[2], plan(1, &["RV0001"]));
}

/// The notifier puts a train on a leg without writing a plan.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_train_matched_since_the_plan_was_written_is_kept_with_it() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, two) = seed(&pool).await;
    let journey = create(&pool, one).await;
    exec(
        &pool,
        &format!(
            "UPDATE journey_revision_legs SET train_uid = NULL, trains_id = NULL, \
                    booked_departure = NULL, booked_arrival = NULL WHERE source_leg_id = {}",
            journey.1
        ),
    )
    .await;
    feed(&pool, &[BOARD]).await;
    change_train(&pool, journey, two).await;
    assert_eq!(
        plans(&pool, journey.0).await,
        [plan(2, &["RV0002"]), plan(1, &["RV0001"])]
    );
    let revisions = list_revisions(&pool, journey.0).await.expect("list");
    assert_eq!(revisions[1].legs[0].booked_departure, Some(london(10, 0)));
}

/// The same with a later plan: the return's train, matched after a change,
/// is in the plan it was matched in. What that plan has recorded stays.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_train_matched_after_a_change_is_kept_with_the_plan_it_was_matched_in() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, two) = seed(&pool).await;
    let (journey_id, _) = create(&pool, one).await;
    feed(&pool, &[BOARD]).await;
    let ride = tube(london(11, 40));
    let added = journeys::add_untracked_leg_to_journey(&pool, journey_id, USER, &ride)
        .await
        .expect("Tube leg");
    let journeys::AddLegOutcome::Added(tube_id) = added else {
        panic!("the Tube leg wasn't added");
    };
    // The return as plan 2 had it, with no train; the notifier finds it one.
    let window_leg: i64 = sqlx::query_scalar(
        "INSERT INTO journey_legs (journey_id, leg_order, origin_crs, destination_crs, \
             service_date, match_mode) \
         VALUES ($1, 3, 'ZRA', 'ZRB', '2099-05-04', 'unmatched') RETURNING id",
    )
    .bind(journey_id)
    .fetch_one(&pool)
    .await
    .expect("window leg");
    exec(
        &pool,
        &format!(
            "INSERT INTO journey_revision_legs (revision_id, position, source_leg_id, kind, \
                 service_date, origin_crs, destination_crs) \
             SELECT id, 3, {window_leg}, 'train', '2099-05-04', 'ZRA', 'ZRB' \
             FROM journey_revisions WHERE journey_id = {journey_id} AND revision_no = 2"
        ),
    )
    .await;
    // What plan 2 has for its first train, which the timetable no longer says.
    exec(
        &pool,
        &format!(
            "UPDATE journey_revision_legs SET booked_departure = booked_departure - interval '1 minute' \
             WHERE position = 1 AND revision_id = (SELECT id FROM journey_revisions \
                                                   WHERE journey_id = {journey_id} AND revision_no = 2)"
        ),
    )
    .await;
    let tracking_id = crate::data::train_tracking::create_subscription_for_train(&pool, two, USER)
        .await
        .expect("subscribe");
    exec(
        &pool,
        &format!(
            "UPDATE journey_legs SET train_subscription_id = {tracking_id}, match_mode = 'auto' \
             WHERE id = {window_leg}"
        ),
    )
    .await;

    journeys::update_untracked_leg(&pool, journey_id, tube_id, USER, &tube(london(11, 50)))
        .await
        .expect("move the Tube ride");
    assert_eq!(
        plans(&pool, journey_id).await,
        [
            plan(3, &["RV0001", "", "RV0002"]),
            plan(2, &["RV0001", "", "RV0002"]),
            plan(1, &["RV0001"])
        ]
    );
    let revisions = list_revisions(&pool, journey_id).await.expect("list");
    let booked: Vec<_> = revisions[1]
        .legs
        .iter()
        .map(|leg| leg.booked_departure)
        .collect();
    assert_eq!(
        booked,
        [Some(london(9, 59)), None, Some(london(10, 30))],
        "only the train that was missing is filled in"
    );
}

/// A change by hand, as the routes make it: the journey on `trains_id`, with
/// `meta`. The number of the plan Delay Repay is measured against after it.
async fn change_as(
    pool: &PgPool,
    (journey_id, leg_id): (i64, i64),
    trains_id: i64,
    meta: &RevisionMeta,
) -> i32 {
    let mut tx = pool.begin().await.expect("begin");
    let tracking_id =
        crate::data::train_tracking::create_subscription_for_train(&mut *tx, trains_id, USER)
            .await
            .expect("subscribe");
    sqlx::query("UPDATE journey_legs SET train_subscription_id = $1 WHERE id = $2")
        .bind(tracking_id)
        .bind(leg_id)
        .execute(&mut *tx)
        .await
        .expect("rebind");
    append_revision(&mut tx, journey_id, meta, None, london(9, 0))
        .await
        .expect("append");
    tx.commit().await.expect("commit");
    let baselines: Vec<i32> = sqlx::query_scalar(
        "SELECT revision_no FROM journey_revisions \
         WHERE journey_id = $1 AND is_compensation_baseline",
    )
    .bind(journey_id)
    .fetch_all(pool)
    .await
    .expect("baseline");
    assert_eq!(baselines.len(), 1, "{baselines:?}");
    baselines[0]
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn going_back_to_a_plan_takes_the_compensation_baseline_back_too() {
    let pool = connect().await;
    let choice = RevisionMeta::user_choice;
    let railway = || RevisionMeta {
        cause: Some("cancelled".to_string()),
        fault: "operator".to_string(),
        ..RevisionMeta::user_choice()
    };
    let back_to = |no: i32| RevisionMeta {
        reason: Reason::Revert,
        reverts_to: Some(no),
        ..RevisionMeta::user_choice()
    };
    // Each change with the baseline after it.
    let cases = [
        (
            "their change undone, then the railway's",
            vec![
                (choice(), 2),
                (back_to(1), 3),
                (railway(), 3),
                (back_to(3), 3),
            ],
        ),
        (
            "the railway's change undone",
            vec![(railway(), 1), (back_to(1), 1)],
        ),
        (
            "back to the railway's replacement",
            vec![(railway(), 1), (choice(), 3), (back_to(2), 1)],
        ),
        (
            "back twice, to the railway's replacement both times",
            vec![
                (railway(), 1),
                (choice(), 3),
                (back_to(2), 1),
                (choice(), 5),
                (back_to(4), 1),
            ],
        ),
        (
            "back to one of two changes of theirs, and then to the first plan",
            vec![
                (choice(), 2),
                (choice(), 3),
                (back_to(2), 4),
                (back_to(1), 5),
            ],
        ),
    ];
    for (what, changes) in cases {
        let _cleanup = cleanup(&pool).await;
        let (one, two) = seed(&pool).await;
        let journey = create(&pool, one).await;
        for (step, (meta, expected)) in changes.into_iter().enumerate() {
            let trains_id = if step % 2 == 0 { two } else { one };
            assert_eq!(
                change_as(&pool, journey, trains_id, &meta).await,
                expected,
                "{what}, change {}",
                step + 1
            );
        }
    }
}

/// A plan dropped before its train left doesn't start the journey, but on a day
/// that broke the plan that broke still does.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_dropped_plans_departure_counts_only_on_a_day_that_broke() {
    let pool = connect().await;
    let sql = format!(
        "SELECT {}, {}",
        leg_left_sql("$1", "$2"),
        has_history_sql("$1")
    );
    let missed = RevisionMeta {
        cause: Some("user_missed".to_string()),
        fault: "user".to_string(),
        ..RevisionMeta::user_choice()
    };
    for (what, meta, a_break, left) in [
        ("their choice", RevisionMeta::user_choice(), false, false),
        ("our change", RevisionMeta::sweep(), false, false),
        ("a break", RevisionMeta::user_choice(), true, true),
        ("a missed train", missed, false, true),
    ] {
        let _cleanup = cleanup(&pool).await;
        let (one, two) = seed(&pool).await;
        let journey = create(&pool, one).await;
        let read = async |hour, minute| -> (bool, bool) {
            sqlx::query_as(&sql)
                .bind(journey.0)
                .bind(london(hour, minute))
                .fetch_one(&pool)
                .await
                .expect("read")
        };
        assert_eq!(read(9, 0).await, (false, false), "{what}");
        change_as(&pool, journey, two, &meta).await;
        if a_break {
            exec(
                &pool,
                &format!(
                    "INSERT INTO journey_breaks (journey_id, user_id, cause, fault, severity, \
                         break_position, fingerprint, status) \
                     VALUES ({}, '{USER}', 'cancelled', 'operator', 3, 1, 'f', 'accepted')",
                    journey.0
                ),
            )
            .await;
        }
        assert_eq!(read(10, 10).await, (left, true), "{what}: RV0001 has left");
        assert_eq!(read(10, 40).await, (true, true), "{what}: so has RV0002");
        // Moved to the day after: the plan that broke is another day's.
        exec(
            &pool,
            &format!(
                "UPDATE journey_legs SET service_date = '2099-05-05' WHERE journey_id = {}",
                journey.0
            ),
        )
        .await;
        assert_eq!(read(10, 10).await, (false, true), "{what}: moved");
    }
}

/// A cancelled train and a move: the next train after midnight is a late one,
/// whatever its leg is dated, and the next morning's is another day. So is one
/// the day before.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_move_past_midnight_keeps_the_baseline_and_one_to_another_day_moves_it() {
    let pool = connect().await;
    let meta = RevisionMeta {
        cause: Some("cancelled".to_string()),
        fault: "operator".to_string(),
        moved: true,
        ..RevisionMeta::user_choice()
    };
    for (what, from, to, leg_a_day_on, baseline) in [
        ("the 00:10", ("23:50", 0), ("00:10", 1), false, 1),
        (
            "the 00:10, dated by the clock",
            ("23:50", 0),
            ("00:10", 1),
            true,
            1,
        ),
        ("the next morning", ("10:00", 0), ("09:00", 1), true, 2),
        ("the same day", ("00:10", 1), ("09:00", 1), true, 1),
        ("the day before", ("10:00", 1), ("09:00", 0), true, 2),
        (
            "the 23:50 before a 00:10",
            ("00:10", 1),
            ("23:50", 0),
            true,
            1,
        ),
    ] {
        let _cleanup = cleanup(&pool).await;
        let (one, two) = seed(&pool).await;
        for (uid, (time, offset)) in [("RV0001", from), ("RV0002", to)] {
            let sql = format!(
                "UPDATE schedule_calling_points_full \
                 SET day_offset = {offset}, booked_departure = '{time}', public_departure = '{time}' \
                 WHERE service_date = '2099-05-04' AND uid = '{uid}' AND seq = 1"
            );
            let arrival = format!(
                "UPDATE schedule_calling_points_full SET day_offset = 1 \
                 WHERE service_date = '2099-05-04' AND uid = '{uid}' AND seq = 2"
            );
            feed(&pool, &[&sql, &arrival]).await;
        }
        let journey = create(&pool, one).await;
        if leg_a_day_on {
            exec(
                &pool,
                &format!(
                    "UPDATE journey_legs SET service_date = '2099-05-05' WHERE id = {}",
                    journey.1
                ),
            )
            .await;
        }
        assert_eq!(
            change_as(&pool, journey, two, &meta).await,
            baseline,
            "{what}"
        );
        let revisions = list_revisions(&pool, journey.0).await.expect("list");
        assert!(
            revisions
                .iter()
                .all(|plan| plan.legs[0].booked_departure.is_some()),
            "{what}"
        );
        assert_eq!(
            revisions[0].fault.as_deref(),
            Some(if baseline == 2 { "none" } else { "operator" }),
            "{what}"
        );
    }
}
