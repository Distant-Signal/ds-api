//! The planner and this judgement agree (DS-798): a journey
//! `/Trips/plan` finds with the traveller's extra change minutes, saved
//! as it was planned, has every change `ok` for its owner with the same
//! extra, even where the planner took the tightest change it allows.
//! Where the change is at one station, one minute more extra than the
//! plan was searched with would not be. After a walk the planner still
//! charges the walk and then the whole minimum change time, stricter than
//! the saved journey's "the larger of the two" (journey-breaks.md).
//!
//! Kept apart from `journey_feasibility` (pure judgement) and the planner
//! crate: it needs both.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use schedule_query::{Connection, FixedLink, InterchangeData};
use trip_planner::{JourneyLeg, RaptorOptions, Restrictions, ScanOptions};

use crate::data::journey_feasibility::{
    ConnectionRules, ConnectionState, LegTiming, TrainLegTiming, evaluate_connections,
};
use crate::data::trip_plan_live;

const TIGHT: ConnectionRules = ConnectionRules {
    tight: true,
    extra_change_minutes: 0,
};

fn date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 10, 22).unwrap()
}

/// Every time here is a whole minute, so the saved journey's minute
/// rounding cannot matter.
fn at(minute: u32) -> DateTime<Utc> {
    trip_plan_live::service_instant(date(), minute).unwrap()
}

fn conn(uid: &str, from: &str, to: &str, dep: u32, arr: u32) -> Connection {
    Connection {
        operator: schedule_query::OperatorId::UNKNOWN,
        uid: uid.to_string().into(),
        from_tiploc: from.to_string().into(),
        to_tiploc: to.to_string().into(),
        departure_min: dep,
        arrival_min: arr,
        working_departure_min: dep,
        working_arrival_min: arr,
        can_board: true,
        can_alight: true,
    }
}

/// A train `IN` from `ORIG` into `MID` (6 minute change) at 08:50, a
/// train every minute from `MID` to `DEST` and from `MIDB` (a 4
/// minute walk away, 3 minute change) to `WEST`, and a through
/// train `THRU` from `MID` (one minute there) on to `FAR`.
fn network() -> (Vec<Connection>, InterchangeData) {
    let mut connections = vec![
        conn("IN", "ORIG", "MID", 480, 530),
        conn("THRU", "ORIG", "MID", 470, 530),
        conn("THRU", "MID", "FAR", 531, 600),
    ];
    for dep in 531..=600 {
        connections.push(conn(&format!("D{dep}"), "MID", "DEST", dep, dep + 40));
        connections.push(conn(&format!("W{dep}"), "MIDB", "WEST", dep, dep + 30));
    }
    connections.sort_by_key(|c| c.departure_min);
    let stations = [
        ("ORIG", "ORG"),
        ("MID", "MDA"),
        ("MIDB", "MDB"),
        ("DEST", "DST"),
        ("WEST", "WST"),
        ("FAR", "FAR"),
    ];
    let walk = |to: &str| FixedLink {
        only_without: schedule_query::OperatorId::UNKNOWN,
        operator: schedule_query::OperatorId::UNKNOWN,
        mode: "WALK".to_string(),
        to_crs: to.to_string(),
        minutes: 4,
        valid_from: "0000".to_string(),
        valid_to: "2359".to_string(),
        days_mask: "1111111".to_string(),
    };
    let interchange = InterchangeData {
        station_of_crs: HashMap::new(),
        modal_change: schedule_query::ModalChangeBuffer::default(),
        change_time_by_tiploc: HashMap::from([("MID".to_string(), 6), ("MIDB".to_string(), 3)]),
        tiploc_to_crs: stations
            .iter()
            .map(|(t, c)| ((*t).to_string(), (*c).to_string()))
            .collect(),
        crs_to_tiplocs: stations
            .iter()
            .map(|(t, c)| ((*c).to_string(), vec![(*t).to_string()]))
            .collect(),
        fixed_links_from_crs: HashMap::from([
            ("MDA".to_string(), vec![walk("MDB")]),
            ("MDB".to_string(), vec![walk("MDA")]),
        ]),
    };
    (connections, interchange)
}

/// The planned legs as a saved journey's, on time.
fn as_saved(legs: &[JourneyLeg], interchange: &InterchangeData) -> Vec<LegTiming> {
    let crs = |tiploc: &str| interchange.tiploc_to_crs[tiploc].clone();
    legs.iter()
        .map(|leg| match leg {
            JourneyLeg::Train(train) => LegTiming::Train(TrainLegTiming {
                uid: train.uid.clone(),
                date: date(),
                board_crs: crs(&train.from_tiploc),
                board_tiploc: train.from_tiploc.clone(),
                alight_crs: crs(&train.to_tiploc),
                sched_dep: at(train.departure_min),
                live_dep: at(train.departure_min),
                sched_arr: at(train.arrival_min),
                live_arr: at(train.arrival_min),
                served: true,
                departed: false,
            }),
            JourneyLeg::Transfer(transfer) => LegTiming::Untracked {
                departure: Some(at(transfer.departure_min)),
                arrival: Some(at(transfer.arrival_min)),
                rides: Vec::new(),
                walk: transfer.mode == "WALK",
            },
        })
        .collect()
}

/// Both algorithms' journeys from `ORIG` to `to` with `extra`.
fn planned(to: &str, extra: u32) -> Vec<Vec<JourneyLeg>> {
    let (connections, interchange) = network();
    let restrictions = Restrictions::default().with_change_extra_minutes(extra);
    let (from, to) = (vec!["ORIG".to_string()], vec![to.to_string()]);
    let csa = trip_planner::scan_connections_restricted(
        ScanOptions {
            connections: &connections,
            interchange: &interchange,
            from_tiplocs: &from,
            to_tiplocs: &to,
            departure_min: 460,
            date: date(),
        },
        None,
        Some(&restrictions),
    )
    .expect("a journey");
    let raptor = trip_planner::raptor_search_restricted(
        RaptorOptions {
            connections: &connections,
            interchange: &interchange,
            from_tiplocs: &from,
            to_tiplocs: &to,
            departure_min: 460,
            date: date(),
            max_rounds: 4,
        },
        None,
        Some(&restrictions),
    );
    raptor.first().expect("RAPTOR finds a journey too");
    std::iter::once(csa.legs)
        .chain(raptor.into_iter().map(|journey| journey.legs))
        .collect()
}

fn judged(legs: &[LegTiming], interchange: &InterchangeData, extra: u32) -> Vec<ConnectionState> {
    evaluate_connections(legs, interchange, TIGHT.with_extra(extra))
        .into_iter()
        .flatten()
        .map(|connection| connection.state)
        .collect()
}

#[test]
fn every_change_the_planner_makes_is_ok_for_the_owner() {
    let (_, interchange) = network();
    for extra in [0, 5, 10, 30] {
        for to in ["DEST", "WEST", "FAR"] {
            for legs in planned(to, extra) {
                let saved = as_saved(&legs, &interchange);
                let states = judged(&saved, &interchange, extra);
                assert!(
                    states.iter().all(|state| *state == ConnectionState::Ok),
                    "{to} with {extra} extra: {legs:?} judged {states:?}"
                );
                // At one station the plan took the tightest change
                // it allows: one more minute would not be ok.
                if to == "DEST" {
                    let stricter = judged(&saved, &interchange, extra + 1);
                    assert!(
                        stricter.iter().any(|state| *state != ConnectionState::Ok),
                        "{to} with {extra} extra is not the tightest: {stricter:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn the_planner_waits_exactly_the_change_time_and_the_extra() {
    for extra in [0, 5, 10, 30] {
        // 08:50 + 6 + extra.
        let legs = &planned("DEST", extra)[0];
        let JourneyLeg::Train(onward) = &legs[1] else {
            panic!("a train");
        };
        assert_eq!(onward.departure_min, 536 + extra);
        // 08:50 + 4 walk + 3 + extra.
        let legs = &planned("WEST", extra)[0];
        let JourneyLeg::Train(onward) = &legs[2] else {
            panic!("a train after the walk");
        };
        assert_eq!(onward.departure_min, 537 + extra);
        // Staying aboard is free.
        assert_eq!(planned("FAR", extra)[0].len(), 1);
    }
}
