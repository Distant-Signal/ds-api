//! The bus and ferry change buffer (`schedule_query::ModalChangeBuffer`):
//! every search -- CSA, RAPTOR, the staged search and arrive-by -- charges
//! it on the bus or ferry side of a change, and never at the origin or
//! destination. Modelled on St Andrews bus station -> Leuchars -> Edinburgh
//! (TIPLOCs SANWBUS, LEUCHRS, EDINBUR), with the 5-minute default.

#![expect(
    clippy::unwrap_used,
    reason = "test code: a panic is the right failure in a test"
)]

use std::collections::HashSet;

use chrono::NaiveDate;
use schedule_query::{Connection, InterchangeData, ModalChangeBuffer};
use trip_planner::{
    ArriveByOptions, JourneyLeg, RaptorOptions, ScanOptions, StagedOptions, raptor_search,
    scan_connections, scan_connections_arrive_by, scan_staged,
};

fn date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 10, 7).unwrap()
}

fn hm(h: u32, m: u32) -> u32 {
    h * 60 + m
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

/// The bus reaches Leuchars at 07:11; the 07:17 train is 6 minutes later
/// (enough for Leuchars's 5-minute default change time alone, not with a
/// 5-minute bus buffer on top), the 07:30 is the next.
fn network() -> Vec<Connection> {
    let mut connections = vec![
        conn("BUS1", "SANWBUS", "LEUCHRS", hm(7, 0), hm(7, 11)),
        conn("TRAIN17", "LEUCHRS", "EDINBUR", hm(7, 17), hm(8, 10)),
        conn("TRAIN30", "LEUCHRS", "EDINBUR", hm(7, 30), hm(8, 25)),
    ];
    connections.sort_by_key(|c| c.departure_min);
    connections
}

fn interchange(buffer_minutes: u32) -> InterchangeData {
    InterchangeData {
        station_of_crs: std::collections::HashMap::new(),
        modal_change: ModalChangeBuffer {
            road_or_water_uids: HashSet::from(["BUS1".to_string(), "BUS2".to_string()]),
            minutes: buffer_minutes,
        },
        ..InterchangeData::default()
    }
}

fn uids(legs: &[JourneyLeg]) -> Vec<&str> {
    legs.iter()
        .filter_map(|leg| match leg {
            JourneyLeg::Train(train) => Some(train.uid.as_str()),
            JourneyLeg::Transfer(_) => None,
        })
        .collect()
}

fn tiplocs(names: &[&str]) -> Vec<String> {
    names.iter().map(|t| (*t).to_string()).collect()
}

#[test]
fn csa_charges_the_buffer_when_changing_off_a_bus() {
    let connections = network();
    let from = tiplocs(&["SANWBUS"]);
    let to = tiplocs(&["EDINBUR"]);
    let plan = |buffer| {
        let ic = interchange(buffer);
        scan_connections(ScanOptions {
            connections: &connections,
            interchange: &ic,
            from_tiplocs: &from,
            to_tiplocs: &to,
            departure_min: hm(6, 0),
            date: date(),
        })
        .unwrap()
    };
    let without = plan(0);
    assert_eq!(uids(&without.legs), ["BUS1", "TRAIN17"]);
    assert_eq!(without.arrival_min, hm(8, 10));
    let with = plan(5);
    assert_eq!(uids(&with.legs), ["BUS1", "TRAIN30"]);
    assert_eq!(with.arrival_min, hm(8, 25));
}

#[test]
fn raptor_and_the_staged_search_agree() {
    let connections = network();
    let from = tiplocs(&["SANWBUS"]);
    let to = tiplocs(&["EDINBUR"]);
    let ic = interchange(5);
    let raptor = raptor_search(RaptorOptions {
        connections: &connections,
        interchange: &ic,
        from_tiplocs: &from,
        to_tiplocs: &to,
        departure_min: hm(6, 0),
        date: date(),
        max_rounds: 4,
    });
    assert_eq!(raptor.len(), 1);
    assert_eq!(raptor[0].arrival_min, hm(8, 25));
    assert_eq!(uids(&raptor[0].legs), ["BUS1", "TRAIN30"]);

    let staged = scan_staged(
        &StagedOptions {
            connections: &connections,
            interchange: &ic,
            from_tiplocs: &from,
            waypoints: &[],
            vias: None,
            to_tiplocs: &to,
            date: date(),
        },
        hm(6, 0),
        None,
        None,
    )
    .unwrap();
    assert_eq!(staged.arrival_min, hm(8, 25));
}

#[test]
fn arrive_by_mirrors_the_buffer() {
    let connections = network();
    let from = tiplocs(&["SANWBUS"]);
    let to = tiplocs(&["EDINBUR"]);
    let arrive_by = |buffer, deadline| {
        let ic = interchange(buffer);
        scan_connections_arrive_by(
            ArriveByOptions {
                connections: &connections,
                interchange: &ic,
                from_tiplocs: &from,
                waypoints: &[],
                vias: None,
                to_tiplocs: &to,
                arrive_by_min: deadline,
                date: date(),
            },
            None,
            None,
        )
    };
    // Without the buffer the 07:00 bus makes the 08:10 arrival.
    assert_eq!(arrive_by(0, hm(8, 15)).unwrap().arrival_min, hm(8, 10));
    // With it, nothing arrives by 08:15 ...
    assert!(arrive_by(5, hm(8, 15)).is_none());
    // ... and by 08:30 the bus connects into the 07:30 train.
    let journey = arrive_by(5, hm(8, 30)).unwrap();
    assert_eq!(uids(&journey.legs), ["BUS1", "TRAIN30"]);
}

/// Boarding a bus at a change owes the buffer too; arriving by bus at the
/// destination, or boarding one at the origin, does not.
#[test]
fn changing_onto_a_bus_owes_it_but_the_ends_of_the_journey_do_not() {
    let mut connections = vec![
        conn("TRAIN", "EDINBUR", "LEUCHRS", hm(6, 0), hm(6, 50)),
        conn("BUS2", "LEUCHRS", "SANWBUS", hm(6, 56), hm(7, 7)),
        conn("BUS3", "LEUCHRS", "SANWBUS", hm(7, 5), hm(7, 16)),
    ];
    connections.sort_by_key(|c| c.departure_min);
    let mut ic = interchange(5);
    ic.modal_change
        .road_or_water_uids
        .insert("BUS3".to_string());
    let journey = scan_connections(ScanOptions {
        connections: &connections,
        interchange: &ic,
        from_tiplocs: &tiplocs(&["EDINBUR"]),
        to_tiplocs: &tiplocs(&["SANWBUS"]),
        departure_min: hm(5, 0),
        date: date(),
    })
    .unwrap();
    // 06:50 + 5 (change) + 5 (onto a bus) = 07:00: the 06:56 is missed.
    assert_eq!(uids(&journey.legs), ["TRAIN", "BUS3"]);
    // The bus's own arrival is the journey's: no buffer at the destination.
    assert_eq!(journey.arrival_min, hm(7, 16));

    // A bus straight from the origin: no buffer either.
    let direct = scan_connections(ScanOptions {
        connections: &connections,
        interchange: &ic,
        from_tiplocs: &tiplocs(&["LEUCHRS"]),
        to_tiplocs: &tiplocs(&["SANWBUS"]),
        departure_min: hm(6, 56),
        date: date(),
    })
    .unwrap();
    assert_eq!(uids(&direct.legs), ["BUS2"]);
    assert_eq!(direct.arrival_min, hm(7, 7));
}

/// Pass-through vias and the buffer together: via progress is independent
/// of the buffer, which a change off a bus owes whether or not the change
/// station is (or the train then runs through) a via.
#[test]
fn the_buffer_applies_alongside_vias() {
    use std::collections::HashMap;
    use trip_planner::{PassSpan, ViaHow, Vias, raptor_staged};

    let connections = network();
    let from = tiplocs(&["SANWBUS"]);
    let to = tiplocs(&["EDINBUR"]);
    // Both trains run through Kirkcaldy without calling.
    let spans: HashMap<String, Vec<PassSpan>> = [("TRAIN17", hm(7, 17)), ("TRAIN30", hm(7, 30))]
        .into_iter()
        .map(|(uid, departure_min)| {
            (
                uid.to_string(),
                vec![PassSpan {
                    from_tiploc: "LEUCHRS".to_string(),
                    to_tiploc: "EDINBUR".to_string(),
                    departure_min,
                    passed: vec!["KRKCLDY".to_string()],
                }],
            )
        })
        .collect();
    for (via, how) in [("LEUCHRS", ViaHow::Call), ("KRKCLDY", ViaHow::Pass)] {
        let vias = Vias::new(&[tiplocs(&[via])], spans.clone());
        for (buffer, train, arrival) in [(0, "TRAIN17", hm(8, 10)), (5, "TRAIN30", hm(8, 25))] {
            let ic = interchange(buffer);
            let options = StagedOptions {
                connections: &connections,
                interchange: &ic,
                from_tiplocs: &from,
                waypoints: &[],
                to_tiplocs: &to,
                vias: Some(&vias),
                date: date(),
            };
            let staged = scan_staged(&options, hm(6, 0), None, None).unwrap();
            assert_eq!(staged.arrival_min, arrival, "{via}, buffer {buffer}");
            assert_eq!(uids(&staged.parts[0].legs), ["BUS1", train], "{via}");
            assert_eq!(staged.via_legs.len(), 1);
            let raptor = raptor_staged(&options, hm(6, 0), 4, None, None);
            assert_eq!(
                raptor.iter().map(|j| j.arrival_min).min(),
                Some(arrival),
                "{via}, buffer {buffer}"
            );
            if via == "KRKCLDY" {
                assert_eq!(staged.via_legs[0].how, how);
                assert_eq!(staged.via_legs[0].leg, 1);
            }

            // Arrive-by mirrors it: by 08:15 only without the buffer.
            let arrive_by = |deadline| {
                scan_connections_arrive_by(
                    ArriveByOptions {
                        connections: &connections,
                        interchange: &ic,
                        from_tiplocs: &from,
                        waypoints: &[],
                        to_tiplocs: &to,
                        arrive_by_min: deadline,
                        vias: Some(&vias),
                        date: date(),
                    },
                    None,
                    None,
                )
            };
            assert_eq!(
                arrive_by(hm(8, 15)).is_some(),
                buffer == 0,
                "{via}, buffer {buffer}"
            );
            assert_eq!(
                arrive_by(hm(8, 30)).unwrap().departure_min,
                hm(7, 0),
                "{via}, buffer {buffer}"
            );
        }
    }
}

/// Arriving at the destination before every via is passed is a change, not
/// the arrival: a bus into it owes the buffer going backward as going
/// forward. A bus reaches F at 08:00 (too late, with the buffer, for the
/// 08:06 loop through the via V back to F); only the 08:12 loop makes it.
#[test]
fn the_destination_before_the_last_via_is_a_change_going_backward_too() {
    use trip_planner::Vias;

    let mut connections = vec![
        conn("BUS1", "A", "F", hm(7, 0), hm(8, 0)),
        conn("LOOP06", "F", "V", hm(8, 6), hm(8, 20)),
        conn("LOOP06", "V", "F", hm(8, 21), hm(8, 40)),
        conn("LOOP12", "F", "V", hm(8, 12), hm(8, 26)),
        conn("LOOP12", "V", "F", hm(8, 27), hm(8, 50)),
    ];
    connections.sort_by_key(|c| c.departure_min);
    let ic = interchange(5);
    let vias = Vias::new(&[tiplocs(&["V"])], std::collections::HashMap::new());
    let (from, to) = (tiplocs(&["A"]), tiplocs(&["F"]));
    let forward = scan_staged(
        &StagedOptions {
            connections: &connections,
            interchange: &ic,
            from_tiplocs: &from,
            waypoints: &[],
            vias: Some(&vias),
            to_tiplocs: &to,
            date: date(),
        },
        hm(6, 0),
        None,
        None,
    )
    .unwrap();
    assert_eq!(forward.arrival_min, hm(8, 50));
    let arrive_by = |deadline| {
        scan_connections_arrive_by(
            ArriveByOptions {
                connections: &connections,
                interchange: &ic,
                from_tiplocs: &from,
                waypoints: &[],
                vias: Some(&vias),
                to_tiplocs: &to,
                arrive_by_min: deadline,
                date: date(),
            },
            None,
            None,
        )
    };
    assert!(arrive_by(hm(8, 45)).is_none());
    assert_eq!(arrive_by(hm(8, 50)).unwrap().departure_min, hm(7, 0));
}
