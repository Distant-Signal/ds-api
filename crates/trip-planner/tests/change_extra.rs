//! The traveller's own extra minutes to change trains (DS-798,
//! `Restrictions::with_change_extra_minutes`): every search adds them to
//! the minimum change time of a change, and only of a change. Staying
//! aboard, and the first boarding at the origin, stay free.
//!
//! The network: a train from `ORIG` reaches `MID` (5 minute change) at
//! 08:50, and four trains leave `MID` for `DEST` 5, 10, 15 and 35 minutes
//! later. `MID` is also a 4 minute walk from `MIDB` (3 minute change),
//! whose trains to `WEST` leave 7, 17 and 30 minutes after the arrival.
//! A through train `THRU` runs `NORTH`, `MID`, `FAR` with one minute at
//! `MID`, and nothing else reaches `FAR`.

#![expect(
    clippy::unwrap_used,
    reason = "test code: a panic is the right failure in a test"
)]

use std::collections::HashMap;

use chrono::NaiveDate;
use schedule_query::{Connection, FixedLink, InterchangeData, ModalChangeBuffer};
use trip_planner::{
    ArriveByOptions, JourneyLeg, RaptorOptions, Restrictions, ScanOptions, StagedOptions,
    raptor_search_restricted, raptor_staged, scan_connections_arrive_by,
    scan_connections_restricted, scan_staged,
};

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

fn walk(to_crs: &str, minutes: i32) -> FixedLink {
    FixedLink {
        only_without: schedule_query::OperatorId::UNKNOWN,
        operator: schedule_query::OperatorId::UNKNOWN,
        mode: "WALK".to_string(),
        to_crs: to_crs.to_string(),
        minutes,
        valid_from: "0000".to_string(),
        valid_to: "2359".to_string(),
        days_mask: "1111111".to_string(),
    }
}

fn network() -> Vec<Connection> {
    let mut connections = vec![
        conn("IN", "ORIG", "MID", 480, 530),
        conn("A", "MID", "DEST", 535, 600),
        conn("B", "MID", "DEST", 540, 605),
        conn("C", "MID", "DEST", 545, 610),
        conn("D", "MID", "DEST", 565, 630),
        conn("W1", "MIDB", "WEST", 537, 570),
        conn("W2", "MIDB", "WEST", 547, 580),
        conn("W3", "MIDB", "WEST", 560, 590),
        conn("THRU", "NORTH", "MID", 470, 529),
        conn("THRU", "MID", "FAR", 530, 600),
    ];
    connections.sort_by_key(|c| c.departure_min);
    connections
}

fn interchange() -> InterchangeData {
    let tiplocs = [
        ("ORIG", "ORG"),
        ("NORTH", "NTH"),
        ("MID", "MDA"),
        ("MIDB", "MDB"),
        ("DEST", "DST"),
        ("WEST", "WST"),
        ("FAR", "FAR"),
    ];
    InterchangeData {
        station_of_crs: HashMap::new(),
        modal_change: ModalChangeBuffer::default(),
        change_time_by_tiploc: HashMap::from([("MID".to_string(), 5), ("MIDB".to_string(), 3)]),
        tiploc_to_crs: tiplocs
            .iter()
            .map(|(t, c)| ((*t).to_string(), (*c).to_string()))
            .collect(),
        crs_to_tiplocs: tiplocs
            .iter()
            .map(|(t, c)| ((*c).to_string(), vec![(*t).to_string()]))
            .collect(),
        fixed_links_from_crs: HashMap::from([
            ("MDA".to_string(), vec![walk("MDB", 4)]),
            ("MDB".to_string(), vec![walk("MDA", 4)]),
        ]),
    }
}

fn date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 30).unwrap()
}

fn tiplocs(tiploc: &str) -> Vec<String> {
    vec![tiploc.to_string()]
}

fn extra(minutes: u32) -> Restrictions {
    Restrictions::default().with_change_extra_minutes(minutes)
}

/// Train UIDs, and `WALK n` for a walk.
fn describe(legs: &[JourneyLeg]) -> Vec<String> {
    legs.iter()
        .map(|leg| match leg {
            JourneyLeg::Train(train) => train.uid.clone(),
            JourneyLeg::Transfer(transfer) => format!("{} {}", transfer.mode, transfer.minutes),
        })
        .collect()
}

/// A plan's train UIDs (and walks) and arrival, `None` for no plan.
type Plan = Option<(Vec<String>, u32)>;

/// The Connection Scan and RAPTOR (earliest arrival) answers from `from`
/// to `to`, leaving from 07:40, as (UIDs, arrival); `None` when none.
fn plans(connections: &[Connection], from: &str, to: &str, minutes: u32) -> (Plan, Plan) {
    let ic = interchange();
    let from = tiplocs(from);
    let to = tiplocs(to);
    let restrictions = extra(minutes);
    let csa = scan_connections_restricted(
        ScanOptions {
            connections,
            interchange: &ic,
            from_tiplocs: &from,
            to_tiplocs: &to,
            departure_min: 460,
            date: date(),
        },
        None,
        Some(&restrictions),
    )
    .map(|j| (describe(&j.legs), j.arrival_min));
    let raptor = raptor_search_restricted(
        RaptorOptions {
            connections,
            interchange: &ic,
            from_tiplocs: &from,
            to_tiplocs: &to,
            departure_min: 460,
            date: date(),
            max_rounds: 4,
        },
        None,
        Some(&restrictions),
    )
    .into_iter()
    .min_by_key(|j| (j.arrival_min, j.changes))
    .map(|j| (describe(&j.legs), j.arrival_min));
    (csa, raptor)
}

fn both(connections: &[Connection], to: &str, minutes: u32) -> Plan {
    let from = if to == "FAR" { "NORTH" } else { "ORIG" };
    let (csa, raptor) = plans(connections, from, to, minutes);
    assert_eq!(csa, raptor, "CSA and RAPTOR agree with {minutes} extra");
    csa
}

fn uids(names: &[&str]) -> Vec<String> {
    names.iter().map(ToString::to_string).collect()
}

#[test]
fn the_extra_is_added_to_the_change_time_in_both_algorithms() {
    let connections = network();
    // 5 needed: A (5). 5 extra: 10, B. 10 extra: 15, C. 30 extra: 35, D.
    for (minutes, train, arrival) in [(0, "A", 600), (5, "B", 605), (10, "C", 610), (30, "D", 630)]
    {
        assert_eq!(
            both(&connections, "DEST", minutes),
            Some((uids(&["IN", train]), arrival)),
            "{minutes} extra"
        );
    }
}

#[test]
fn no_extra_is_the_search_without_restrictions() {
    let connections = network();
    let ic = interchange();
    let (from, to) = (tiplocs("ORIG"), tiplocs("DEST"));
    let options = || ScanOptions {
        connections: &connections,
        interchange: &ic,
        from_tiplocs: &from,
        to_tiplocs: &to,
        departure_min: 460,
        date: date(),
    };
    assert_eq!(
        scan_connections_restricted(options(), None, None),
        scan_connections_restricted(options(), None, Some(&extra(0))),
    );
}

#[test]
fn a_change_that_needs_more_than_the_gap_is_not_offered() {
    // Only A (5 minutes): fine without the extra, nothing with 1 extra.
    let connections: Vec<Connection> = network()
        .into_iter()
        .filter(|c| !["B", "C", "D"].contains(&c.uid.as_str()))
        .collect();
    assert_eq!(
        both(&connections, "DEST", 0),
        Some((uids(&["IN", "A"]), 600))
    );
    assert_eq!(both(&connections, "DEST", 1), None);
}

#[test]
fn staying_aboard_needs_no_extra() {
    let connections = network();
    for minutes in [0, 5, 10, 30] {
        assert_eq!(
            both(&connections, "FAR", minutes),
            Some((uids(&["THRU"]), 600)),
            "{minutes} extra"
        );
    }
}

#[test]
fn after_a_walk_the_extra_is_added_once() {
    let connections = network();
    // 08:50 + 4 walk + 3 change = 08:57 (W1); + 10 = 09:07 (W2); + 20 is
    // 09:17, after W2 and before W3 (09:20).
    for (minutes, train, arrival) in [(0, "W1", 570), (10, "W2", 580), (11, "W3", 590)] {
        assert_eq!(
            both(&connections, "WEST", minutes),
            Some((uids(&["IN", "WALK 4", train]), arrival)),
            "{minutes} extra"
        );
    }
}

#[test]
fn the_arrive_by_search_charges_the_extra_too() {
    let connections = network();
    let ic = interchange();
    let (from, to) = (tiplocs("ORIG"), tiplocs("DEST"));
    let by = |minutes: u32, deadline: u32| {
        scan_connections_arrive_by(
            ArriveByOptions {
                connections: &connections,
                interchange: &ic,
                from_tiplocs: &from,
                waypoints: &[],
                to_tiplocs: &to,
                vias: None,
                arrive_by_min: deadline,
                date: date(),
            },
            None,
            Some(&extra(minutes)),
        )
        .map(|j| (describe(&j.legs), j.arrival_min))
    };
    // The one train from ORIG, then the earliest arrival that makes it.
    assert_eq!(by(0, 610), Some((uids(&["IN", "A"]), 600)));
    assert_eq!(by(5, 610), Some((uids(&["IN", "B"]), 605)));
    assert_eq!(by(10, 610), Some((uids(&["IN", "C"]), 610)));
    // 11 extra: C (15) is too tight and D arrives too late.
    assert_eq!(by(11, 610), None);
    assert_eq!(by(30, 630), Some((uids(&["IN", "D"]), 630)));
}

#[test]
fn a_waypoint_change_carries_the_extra() {
    let connections = network();
    let ic = interchange();
    let from = tiplocs("ORIG");
    let waypoints = vec![tiplocs("MID")];
    let to = tiplocs("DEST");
    let options = StagedOptions {
        connections: &connections,
        interchange: &ic,
        from_tiplocs: &from,
        waypoints: &waypoints,
        to_tiplocs: &to,
        vias: None,
        date: date(),
    };
    for (minutes, train) in [(0, "A"), (5, "B"), (10, "C"), (30, "D")] {
        let restrictions = extra(minutes);
        let csa = scan_staged(&options, 460, None, Some(&restrictions)).unwrap();
        let onward = describe(&csa.parts[1].legs);
        assert_eq!(onward, uids(&[train]), "{minutes} extra");
        let raptor = raptor_staged(&options, 460, 4, None, Some(&restrictions));
        let best = raptor.iter().min_by_key(|j| j.arrival_min).unwrap();
        assert_eq!(best.arrival_min, csa.arrival_min, "{minutes} extra");
    }
}

#[test]
fn a_copy_of_the_restrictions_keeps_the_extra() {
    let restrictions = extra(10);
    assert_eq!(restrictions.change_extra_minutes(), 10);
    assert!(restrictions.is_empty(), "the extra is not a rule");
    let banned = restrictions.with_extra(["MID".to_string()], Vec::<String>::new());
    assert_eq!(banned.change_extra_minutes(), 10);
    assert_eq!(
        restrictions.without_operator_rule().change_extra_minutes(),
        10
    );
}
