//! The records against a live database (`DATABASE_URL`), on
//! `journey_revisions::db_tests`' journeys: RV0001 (10:00 to 11:00) changed for
//! RV0002 (10:30 to 11:30) once it has live data.

use super::*;
use crate::data::journey_revisions::db_tests::{
    BOARD, DARWIN_SCHEDULE, USER, change_train, cleanup, connect, create, date, exec, feed, london,
    seed,
};
use crate::data::journey_revisions::{self, RevisionMeta, list_revisions};

/// Long before any change these tests make.
fn long_on() -> DateTime<Utc> {
    "2020-01-01T00:00:00Z".parse().expect("instant")
}

/// The switch for one test, off again after it.
struct Switched;

impl Switched {
    fn on() -> Self {
        set_for_tests(Some(long_on()));
        Self
    }
}

impl Drop for Switched {
    fn drop(&mut self) {
        set_for_tests(None);
    }
}

/// What RV0001 did: left 5 minutes late, arrived 20 late, from platform 4. The
/// board says 99.
const RAN: [&str; 4] = [
    "INSERT INTO train_movement_events (trains_id, dedup_key, msg_type, event_type, loc_crs, \
         planned_timestamp, actual_timestamp, gbtt_timestamp, raw_body) VALUES \
     ({train}, 'rv-dep', '0003', 'DEPARTURE', 'ZRA', '2099-05-04T09:00:00Z', \
      '2099-05-04T09:05:00Z', '2099-05-04T09:00:00Z', '{}'), \
     ({train}, 'rv-arr', '0003', 'ARRIVAL', 'ZRB', '2099-05-04T10:00:00Z', \
      '2099-05-04T10:20:00Z', '2099-05-04T10:00:00Z', '{}')",
    "INSERT INTO train_current_state (trains_id, status) VALUES ({train}, 'completed') \
     ON CONFLICT (trains_id) WHERE trains_id IS NOT NULL DO UPDATE SET status = 'completed'",
    "UPDATE darwin_calls SET platform = '4', departure_et = '10:04', ts_ts = now() \
     WHERE rid = '209905048RV0001'",
    "UPDATE trains SET platform = '99', planned_platform = '99', skipped_stations = '{ZRB}' \
     WHERE train_uid = 'RV0001' AND service_date = '2099-05-04'",
];

type Row = (i64, String, String, Option<NaiveDate>, Vec<String>);

/// The journey's rows: train, state, provenance, date, what is missing.
async fn rows(pool: &PgPool, journey_id: i64) -> Vec<Row> {
    sqlx::query_as(
        "SELECT trains_id, state, provenance, service_date, missing FROM journey_train_records \
         WHERE journey_id = $1 ORDER BY train_uid, service_date",
    )
    .bind(journey_id)
    .fetch_all(pool)
    .await
    .expect("records")
}

async fn states(pool: &PgPool, journey_id: i64) -> Vec<(i64, String)> {
    let rows = rows(pool, journey_id).await;
    rows.into_iter().map(|row| (row.0, row.1)).collect()
}

/// What `GET /Journeys/{id}/revisions` serves of each plan's first leg.
async fn served(pool: &PgPool, journey_id: i64, now: DateTime<Utc>) -> Vec<Option<LegTrainRecord>> {
    let mut revisions = list_revisions(pool, journey_id).await.expect("list");
    attach(pool, journey_id, &mut revisions, now)
        .await
        .expect("attach");
    revisions
        .into_iter()
        .map(|mut revision| revision.legs.remove(0).record)
        .collect()
}

fn next_day(hour: u32) -> DateTime<Utc> {
    london(hour, 0) + chrono::Duration::days(1)
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_replaced_train_is_followed_to_its_end_and_then_left_alone() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let _switched = Switched::on();
    let (one, two) = seed(&pool).await;
    let journey = create(&pool, one).await;
    assert!(rows(&pool, journey.0).await.is_empty(), "nothing changed");
    assert_eq!(served(&pool, journey.0, london(9, 0)).await, [None]);

    feed(&pool, &[DARWIN_SCHEDULE, BOARD]).await;
    change_train(&pool, journey, two).await;
    // At once: ds-core's view of the stops to poll has an earlier version's
    // train only while it is followed.
    let following = [
        (one, "following".to_string()),
        (two, "following".to_string()),
    ];
    assert_eq!(states(&pool, journey.0).await, following);
    // Nothing tracks it, so nobody is notified of it.
    let tracked: Vec<i64> =
        sqlx::query_scalar("SELECT trains_id FROM train_subscriptions WHERE user_id = $1")
            .bind(USER)
            .fetch_all(&pool)
            .await
            .expect("subscriptions");
    assert_eq!(tracked, [two]);

    feed(&pool, &RAN).await;
    // The page has it before the next pass does.
    let live = served(&pool, journey.0, london(11, 30)).await;
    let live = live[1].as_ref().expect("RV0001's record");
    assert_eq!((live.state.as_str(), live.missing.len()), ("following", 0));
    assert_eq!(live.arrival_delay_minutes, Some(20));

    write_records(&pool, long_on(), london(18, 0))
        .await
        .expect("pass");
    assert_eq!(
        states(&pool, journey.0).await,
        following,
        "a late report may come"
    );
    write_records(&pool, long_on(), next_day(4))
        .await
        .expect("pass");
    assert_eq!(
        states(&pool, journey.0).await,
        [(one, "final".to_string()), (two, "following".to_string())],
        "RV0002 never reported"
    );
    write_records(&pool, long_on(), next_day(4) + chrono::Duration::days(1))
        .await
        .expect("pass");
    let closed = rows(&pool, journey.0).await;
    assert!(
        closed
            .iter()
            .all(|row| row.1 == "final" && row.2 == "recorded")
    );
    assert_eq!(
        closed[1].4,
        ["actual_times", "forecasts", "platforms"],
        "RV0002's"
    );

    let now = next_day(12);
    let plans = served(&pool, journey.0, now).await;
    let record = plans[1].as_ref().expect("RV0001's record");
    assert_eq!(
        (record.boarding_index, record.alighting_index),
        (Some(0), Some(1))
    );
    assert_eq!(record.arrival_delay_minutes, Some(20));
    assert_eq!(record.train_date, Some(date()));
    assert_eq!(record.stops[0].platform.as_deref(), Some("4"));
    assert_eq!(record.stops[0].name.as_deref(), Some("Revision A"));
    assert!(!record.stops[1].skipped, "only a board said so");
    let json: String = sqlx::query_scalar(
        "SELECT record::text FROM journey_train_records WHERE journey_id = $1 AND trains_id = $2",
    )
    .bind(journey.0)
    .bind(one)
    .fetch_one(&pool)
    .await
    .expect("record");
    assert!(!json.contains("99\""), "a station board's platform: {json}");

    // The live rows can go now, and nothing reads them again.
    exec(
        &ds_store::test_support::schedule_fixture_pool(&pool).await,
        &format!("DELETE FROM trains WHERE id = {one}"),
    )
    .await;
    write_records(&pool, long_on(), next_day(4) + chrono::Duration::days(9))
        .await
        .expect("pass");
    assert_eq!(served(&pool, journey.0, now).await, plans);

    exec(
        &pool,
        &format!("DELETE FROM journeys WHERE id = {}", journey.0),
    )
    .await;
    assert!(rows(&pool, journey.0).await.is_empty(), "gone with it");
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn off_nothing_is_written_and_what_is_there_is_served() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    set_for_tests(None);
    let (one, two) = seed(&pool).await;
    let journey = create(&pool, one).await;
    feed(&pool, &[BOARD]).await;
    change_train(&pool, journey, two).await;
    run(&pool, next_day(4)).await;
    assert_eq!(rows(&pool, journey.0).await, Vec::new());
    assert_eq!(served(&pool, journey.0, next_day(4)).await, [None, None]);

    write_records(&pool, long_on(), next_day(4))
        .await
        .expect("pass");
    let plans = served(&pool, journey.0, next_day(4)).await;
    assert!(plans.iter().all(Option::is_some));
}

/// A journey changed before it was switched on gets its records, marked, and a
/// later change to it doesn't unmark them.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_rebuilt_record_never_becomes_a_recorded_one() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    set_for_tests(None);
    let (one, two) = seed(&pool).await;
    let journey = create(&pool, one).await;
    feed(&pool, &[DARWIN_SCHEDULE, BOARD]).await;
    feed(&pool, &RAN).await;
    change_train(&pool, journey, two).await;
    // Switched on two days after the trains ran.
    let since = next_day(4) + chrono::Duration::days(1);
    let provenances = async || -> Vec<String> {
        let rows = rows(&pool, journey.0).await;
        rows.into_iter().map(|row| row.2).collect()
    };
    write_records(&pool, since, london(18, 0))
        .await
        .expect("pass");
    assert_eq!(provenances().await, ["rebuilt", "rebuilt"]);
    write_records(&pool, long_on(), london(19, 0))
        .await
        .expect("pass");
    write_records(&pool, long_on(), since).await.expect("pass");
    let _switched = Switched::on();
    change_train(&pool, journey, one).await;
    write_records(&pool, long_on(), since).await.expect("pass");
    assert_eq!(provenances().await, ["rebuilt", "rebuilt"]);
    assert!(
        states(&pool, journey.0)
            .await
            .iter()
            .all(|row| row.1 == "final"),
        "a closed one isn't opened again"
    );
}

/// A night train's leg can be dated the day after its train, when the same
/// number runs again.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_leg_dated_the_day_after_its_train_has_that_trains_record() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let (one, two) = seed(&pool).await;
    let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
    exec(
        &owner,
        "INSERT INTO darwin_services (rid, uid, ssd, schedule_ts, message_ts) \
         VALUES ('209905058RV0001', 'RV0001', '2099-05-05', now(), now())",
    )
    .await;
    let next_run: i64 = sqlx::query_scalar(
        "INSERT INTO trains (train_uid, service_date) VALUES ('RV0001', '2099-05-05') RETURNING id",
    )
    .fetch_one(&owner)
    .await
    .expect("the next night's run");
    let journey = create(&pool, one).await;
    feed(&pool, &[DARWIN_SCHEDULE, BOARD]).await;
    feed(&pool, &RAN).await;
    change_train(&pool, journey, two).await;
    exec(
        &pool,
        &format!(
            "UPDATE journey_revision_legs SET service_date = '2099-05-05' WHERE trains_id = {one}"
        ),
    )
    .await;
    let later = next_day(4) + chrono::Duration::days(3);
    write_records(&pool, long_on(), later).await.expect("pass");
    let of = async |train: i64| {
        let rows = rows(&pool, journey.0).await;
        rows.into_iter().find(|row| row.0 == train)
    };
    let row = of(one).await.expect("a record");
    assert_eq!((row.1.as_str(), row.3), ("final", Some(date())));
    assert!(of(next_run).await.is_none());
    let plans = served(&pool, journey.0, later).await;
    assert_eq!(plans[1].as_ref().unwrap().arrival_delay_minutes, Some(20));

    // The same with the train's row gone: nothing is known, and nothing is
    // taken from the next run.
    exec(
        &pool,
        &format!(
            "DELETE FROM journey_train_records WHERE journey_id = {}",
            journey.0
        ),
    )
    .await;
    exec(&owner, &format!("DELETE FROM trains WHERE id = {one}")).await;
    write_records(&pool, long_on(), later).await.expect("pass");
    let row = of(one).await.expect("a record");
    assert_eq!(
        (row.1.as_str(), row.2.as_str(), row.3),
        ("not_kept", "rebuilt", None)
    );
    let plans = served(&pool, journey.0, later).await;
    let record = plans[1].as_ref().unwrap();
    assert_eq!(record.state, "not_kept");
    assert!(record.stops.is_empty() && record.arrival_delay_minutes.is_none());
    exec(
        &owner,
        "DELETE FROM darwin_services WHERE rid = '209905058RV0001'",
    )
    .await;
    exec(&owner, &format!("DELETE FROM trains WHERE id = {next_run}")).await;
}

/// A followed train whose row goes before it is closed keeps what was written.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_followed_train_whose_rows_go_keeps_what_was_written() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let _switched = Switched::on();
    let (one, two) = seed(&pool).await;
    let journey = create(&pool, one).await;
    feed(&pool, &[DARWIN_SCHEDULE, BOARD]).await;
    feed(&pool, &RAN).await;
    change_train(&pool, journey, two).await;
    // Only RV0001 is filled in before both rows go.
    exec(
        &pool,
        &format!("DELETE FROM journey_train_records WHERE trains_id = {two}"),
    )
    .await;
    write_records(&pool, long_on(), london(18, 0))
        .await
        .expect("pass");
    exec(
        &pool,
        &format!("DELETE FROM journey_train_records WHERE trains_id = {two}"),
    )
    .await;
    let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
    exec(
        &owner,
        &format!("DELETE FROM trains WHERE id IN ({one}, {two})"),
    )
    .await;
    write_records(&pool, long_on(), london(19, 0))
        .await
        .expect("pass");
    assert_eq!(
        states(&pool, journey.0).await,
        [(one, "final".to_string()), (two, "not_kept".to_string())]
    );
    let plans = served(&pool, journey.0, london(20, 0)).await;
    assert_eq!(plans[1].as_ref().unwrap().arrival_delay_minutes, Some(20));
}

/// A journey changed only in advance keeps no version, so nothing of the train
/// it was moved off.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_change_in_advance_records_nothing() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let _switched = Switched::on();
    let (one, two) = seed(&pool).await;
    let journey = create(&pool, one).await;
    change_train(&pool, journey, two).await;
    write_records(&pool, long_on(), next_day(4))
        .await
        .expect("pass");
    assert_eq!(rows(&pool, journey.0).await, Vec::new());
}

/// The trains of the first leg of each plan, oldest first.
async fn trains_of(pool: &PgPool, journey_id: i64) -> Vec<Option<i64>> {
    let mut revisions = list_revisions(pool, journey_id).await.expect("list");
    revisions.reverse();
    let first = revisions.into_iter().map(|mut r| r.legs.remove(0));
    first.map(|leg| leg.trains_id).collect()
}

async fn new_version(pool: &PgPool, journey_id: i64) {
    let mut tx = pool.begin().await.expect("begin");
    let meta = RevisionMeta::user_choice();
    let now = london(9, 0);
    journey_revisions::append_revision(&mut tx, journey_id, &meta, None, now)
        .await
        .expect("append");
    tx.commit().await.expect("commit");
}

/// Two versions saved before their time window was matched to a train.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_train_matched_later_goes_on_the_versions_that_had_its_window() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    set_for_tests(None);
    let (one, two) = seed(&pool).await;
    let (journey_id, leg_id) = create(&pool, one).await;
    let window = async |sql: &str| {
        let sql = format!("UPDATE journey_legs SET {sql} WHERE id = {leg_id}");
        exec(&pool, &sql).await;
        let mut tx = pool.begin().await.expect("begin");
        journey_revisions::record_plan_change(&mut tx, journey_id, london(9, 0))
            .await
            .expect("record");
        tx.commit().await.expect("commit");
    };
    window(
        "train_subscription_id = NULL, match_mode = 'unmatched', \
         depart_after = '08:00', depart_before = '08:30'",
    )
    .await;
    new_version(&pool, journey_id).await;
    assert_eq!(trains_of(&pool, journey_id).await, [None, None]);
    // Unchanged, it adds none; another window is another plan.
    window("leg_order = leg_order").await;
    assert_eq!(trains_of(&pool, journey_id).await.len(), 2);
    window("depart_after = '09:30', depart_before = '11:00'").await;
    new_version(&pool, journey_id).await;
    assert_eq!(trains_of(&pool, journey_id).await, [None; 4]);
    let windows: Vec<_> = list_revisions(&pool, journey_id)
        .await
        .expect("list")
        .iter()
        .map(|r| r.legs[0].depart_after.expect("window").to_string())
        .collect();
    assert_eq!(windows, ["09:30:00", "09:30:00", "08:00:00", "08:00:00"]);

    // The notifier finds it RV0001.
    let bind = async |mode: &str| {
        exec(
            &pool,
            &format!(
                "UPDATE journey_legs SET match_mode = '{mode}', train_subscription_id = \
                     (SELECT id FROM train_subscriptions \
                      WHERE user_id = '{USER}' AND trains_id = {one}) WHERE id = {leg_id}"
            ),
        )
        .await;
    };
    crate::data::train_tracking::create_subscription_for_train(&pool, one, USER)
        .await
        .expect("subscribe");
    // One its owner picked is only the latest plan's.
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query(
        "UPDATE journey_legs SET match_mode = 'manual', train_subscription_id = \
             (SELECT id FROM train_subscriptions WHERE user_id = $1 AND trains_id = $2) \
         WHERE id = $3",
    )
    .bind(USER)
    .bind(one)
    .bind(leg_id)
    .execute(&mut *tx)
    .await
    .expect("pick");
    journey_revisions::ensure_booked(&mut tx, journey_id)
        .await
        .expect("fill");
    let picked: Vec<Option<i64>> = sqlx::query_scalar(
        "SELECT l.trains_id FROM journey_revision_legs l \
         JOIN journey_revisions r ON r.id = l.revision_id \
         WHERE r.journey_id = $1 ORDER BY r.revision_no",
    )
    .bind(journey_id)
    .fetch_all(&mut *tx)
    .await
    .expect("trains");
    assert_eq!(picked, [None, None, None, Some(one)]);
    tx.rollback().await.expect("rollback");

    bind("auto").await;
    journey_revisions::fill_matched_versions(&pool)
        .await
        .expect("fill");
    let matched = [None, None, Some(one), Some(one)];
    assert_eq!(trains_of(&pool, journey_id).await, matched);
    let revisions = list_revisions(&pool, journey_id).await.expect("list");
    assert_eq!(revisions[1].legs[0].booked_departure, Some(london(10, 0)));
    assert_eq!(revisions[1].legs[0].train_uid.as_deref(), Some("RV0001"));

    // It stays when the leg is moved to another train.
    change_train(&pool, (journey_id, leg_id), two).await;
    journey_revisions::fill_matched_versions(&pool)
        .await
        .expect("fill");
    assert_eq!(
        trains_of(&pool, journey_id).await,
        [None, None, Some(one), Some(one), Some(two)]
    );
}

/// The change itself fills them, when it comes before the hourly pass.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_change_right_after_the_match_keeps_the_matched_train_on_every_version() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    set_for_tests(None);
    let (one, two) = seed(&pool).await;
    let (journey_id, leg_id) = create(&pool, one).await;
    new_version(&pool, journey_id).await;
    exec(
        &pool,
        &format!(
            "UPDATE journey_revision_legs SET train_uid = NULL, trains_id = NULL, \
                    booked_departure = NULL, booked_arrival = NULL \
             WHERE source_leg_id = {leg_id}"
        ),
    )
    .await;
    exec(
        &pool,
        &format!("UPDATE journey_legs SET match_mode = 'auto' WHERE id = {leg_id}"),
    )
    .await;
    change_train(&pool, (journey_id, leg_id), two).await;
    assert_eq!(
        trains_of(&pool, journey_id).await,
        [Some(one), Some(one), Some(two)]
    );
}

/// The late matching can move a leg to the same train on the day before.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_leg_moved_to_another_run_of_its_train_takes_its_versions_along() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    let _switched = Switched::on();
    let (one, _) = seed(&pool).await;
    let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
    let wrong_run: i64 = sqlx::query_scalar(
        "INSERT INTO trains (train_uid, service_date) VALUES ('RV0001', '2099-05-05') RETURNING id",
    )
    .fetch_one(&owner)
    .await
    .expect("the next night's run");
    let (journey_id, leg_id) = create(&pool, one).await;
    let repoint = async |to: i64| {
        exec(
            &pool,
            &format!("UPDATE train_subscriptions SET trains_id = {to} WHERE user_id = '{USER}'"),
        )
        .await;
    };
    exec(
        &pool,
        &format!("UPDATE journey_revision_legs SET trains_id = {wrong_run} WHERE source_leg_id = {leg_id}"),
    )
    .await;
    repoint(wrong_run).await;
    new_version(&pool, journey_id).await;
    assert_eq!(trains_of(&pool, journey_id).await, [Some(wrong_run); 2]);
    assert_eq!(
        states(&pool, journey_id).await,
        [(wrong_run, "following".to_string())]
    );

    repoint(one).await;
    run(&pool, london(12, 0)).await;
    assert_eq!(trains_of(&pool, journey_id).await, [Some(one); 2]);
    let booked = list_revisions(&pool, journey_id).await.expect("list");
    assert!(
        booked
            .iter()
            .all(|r| r.legs[0].booked_departure == Some(london(10, 0)))
    );
    assert_eq!(
        states(&pool, journey_id).await,
        [(one, "following".to_string())]
    );

    // Its owner choosing another day changes the leg's date: a new plan.
    exec(
        &pool,
        &format!("UPDATE journey_legs SET service_date = '2099-05-05' WHERE id = {leg_id}"),
    )
    .await;
    repoint(wrong_run).await;
    run(&pool, london(12, 0)).await;
    assert_eq!(trains_of(&pool, journey_id).await, [Some(one); 2]);
    exec(
        &pool,
        &format!("DELETE FROM journeys WHERE id = {journey_id}"),
    )
    .await;
    exec(
        &owner,
        &format!("DELETE FROM trains WHERE id = {wrong_run}"),
    )
    .await;
}

/// Each way a journey goes takes its versions and records with it.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn every_way_a_journey_goes_takes_its_records_with_it() {
    let pool = connect().await;
    for how in ["delete", "last leg", "clean-up"] {
        let _cleanup = cleanup(&pool).await;
        let _switched = Switched::on();
        let (one, two) = seed(&pool).await;
        let journey = create(&pool, one).await;
        feed(&pool, &[BOARD]).await;
        change_train(&pool, journey, two).await;
        assert_eq!(rows(&pool, journey.0).await.len(), 2, "{how}");
        match how {
            "delete" => {
                crate::data::journeys::delete_journey(&pool, journey.0, USER)
                    .await
                    .expect(how);
            }
            "last leg" => {
                crate::data::journeys::delete_leg(&pool, journey.0, journey.1, USER)
                    .await
                    .expect(how);
            }
            _ => {
                let policy = crate::data::retention::RetentionPolicy {
                    past_travel_days: 548,
                    regular_journey_days: 0,
                    stale_push_subscription_days: 0,
                    inactive_account_days: 0,
                    personal_token_idle_days: 0,
                };
                let later = london(12, 0) + chrono::Duration::days(560);
                crate::data::retention::prune_personal_data(&pool, policy, later)
                    .await
                    .expect(how);
            }
        }
        assert!(rows(&pool, journey.0).await.is_empty(), "{how}");
    }
}
