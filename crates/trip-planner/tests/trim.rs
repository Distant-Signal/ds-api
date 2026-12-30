//! `trip_planner::trim`: on random small networks with every rule a search
//! knows, a trimmed search answers exactly what a full one does.

#![expect(
    clippy::unwrap_used,
    reason = "test code: a panic is the right failure in a test"
)]

use std::collections::HashMap;

use chrono::NaiveDate;
use schedule_query::{Connection, FixedLink, InterchangeData, ModalChangeBuffer, OperatorId};
use trip_planner::{
    ArriveByOptions, ConnectionOverlay, RaptorOptions, Restrictions, StagedOptions, Vias,
    latest_departures_by_trips, latest_departures_by_trips_from, raptor_arrive_by_from_latest,
    raptor_arrive_by_waiting, raptor_search_restricted, raptor_search_waiting, raptor_staged,
    raptor_staged_waiting, staged_raptor_arrive_by_from_latest, staged_raptor_arrive_by_waiting,
    trim,
};

/// By station: `B1` and `B2` are one's, `C` and `H` two of a group.
const STOPS: [(&str, &str); 9] = [
    ("A", "AAA"),
    ("B1", "BBB"),
    ("B2", "BBB"),
    ("C", "CCC"),
    ("D", "DDD"),
    ("E", "EEE"),
    ("F", "FFF"),
    ("G", "GGG"),
    ("H", "HHH"),
];

const ROUNDS: u32 = 5;

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        u32::try_from((self.0 >> 33) % u64::from(n)).unwrap()
    }

    fn one_in(&mut self, n: u32) -> bool {
        self.next(n) == 0
    }

    fn stop(&mut self) -> usize {
        self.next(9) as usize
    }
}

/// Changes of no time and stops with none, a bus buffer, and links that chain,
/// have hours and take no time.
fn interchange(rng: &mut Rng) -> InterchangeData {
    let times = [0, 0, 1, 3, 5, 8, 99];
    let mut data = InterchangeData {
        modal_change: ModalChangeBuffer {
            road_or_water_uids: ["T1", "T2", "T3"].map(String::from).into(),
            minutes: 4 * rng.next(2),
        },
        ..InterchangeData::default()
    };
    for (stop, crs) in STOPS {
        let change = times[rng.next(7) as usize];
        data.change_time_by_tiploc.insert(stop.to_string(), change);
        data.tiploc_to_crs.insert(stop.to_string(), crs.to_string());
        let stops = data.crs_to_tiplocs.entry(crs.to_string()).or_default();
        stops.push(stop.to_string());
    }
    if rng.one_in(2) {
        for crs in ["CCC", "HHH"] {
            data.station_of_crs
                .insert(crs.to_string(), "CCC".to_string());
        }
    }
    for _ in 0..rng.next(7) {
        let mut clock = |from: u32| {
            let at = from + rng.next(200);
            format!("{:02}{:02}", at / 60, at % 60)
        };
        let (valid_from, valid_to) = (clock(200), clock(400));
        let (from, to) = (STOPS[rng.stop()].1, STOPS[rng.stop()].1);
        if from == to {
            continue;
        }
        let links = data.fixed_links_from_crs.entry(from.to_string());
        links.or_default().push(FixedLink {
            only_without: OperatorId::UNKNOWN,
            operator: OperatorId::UNKNOWN,
            mode: "WALK".to_string(),
            to_crs: to.to_string(),
            minutes: i32::try_from(rng.next(20)).unwrap(),
            valid_from,
            valid_to,
            days_mask: "1111111".to_string(),
        });
    }
    data
}

/// Trains of one to four hops on coarse times, so that many tie, some of no
/// minutes, and some that only pick up or set down.
fn trains(rng: &mut Rng, first: u32, count: u32) -> Vec<Connection> {
    let mut out = Vec::new();
    for train in first..first + count {
        let mut at = rng.stop();
        let mut time = 300 + 5 * rng.next(40);
        for _ in 0..=rng.next(4) {
            let to = (at + 1 + rng.next(8) as usize) % 9;
            let run = 5 * rng.next(8);
            out.push(Connection {
                operator: OperatorId::UNKNOWN,
                uid: format!("T{train}").into(),
                from_tiploc: STOPS[at].0.into(),
                to_tiploc: STOPS[to].0.into(),
                departure_min: time,
                arrival_min: time + run,
                working_departure_min: time,
                working_arrival_min: time + run,
                can_board: !rng.one_in(12),
                can_alight: !rng.one_in(12),
            });
            time += run + rng.next(3);
            at = to;
        }
    }
    out.sort_by(|a, b| {
        (a.departure_min, &a.uid, &a.from_tiploc).cmp(&(b.departure_min, &b.uid, &b.from_tiploc))
    });
    out
}

/// One stop, or both of a station.
fn end(rng: &mut Rng) -> Vec<String> {
    let (stop, crs) = STOPS[rng.stop()];
    if rng.one_in(2) {
        return vec![stop.to_string()];
    }
    let of_it = STOPS.iter().filter(|(_, other)| *other == crs);
    of_it.map(|(stop, _)| (*stop).to_string()).collect()
}

/// Runs `search` in full and trimmed, and expects the same. How many it found.
fn same<T: std::fmt::Debug>(
    interchange: &InterchangeData,
    what: &str,
    search: impl Fn() -> Vec<T>,
) -> usize {
    let full = search();
    let trimmed = trim::trimmed(interchange, &search);
    assert_eq!(format!("{trimmed:#?}"), format!("{full:#?}"), "{what}");
    full.len()
}

#[test]
fn a_trimmed_search_answers_what_a_full_one_does() {
    let mut rng = Rng(0x0005_eed5);
    let mut found = 0;
    for network in 0..1500 {
        let interchange = interchange(&mut rng);
        let connections = trains(&mut rng, 0, 45);
        let (from, to) = (end(&mut rng), end(&mut rng));
        // Live: some trains gone or late, and one more.
        let mut live = trains(&mut rng, 5, 3);
        live.extend(trains(&mut rng, 100, 1));
        let overlay = ConnectionOverlay::new((5..10).map(|train| format!("T{train}")), live);
        let overlay = rng.one_in(2).then_some(&overlay);
        let mut avoid = || {
            let some = rng.one_in(2);
            some.then(|| STOPS[rng.stop()].0.to_string())
        };
        let rules = Restrictions::new(avoid(), avoid(), HashMap::new())
            .with_change_extra_minutes(3 * rng.next(3));
        let rules = rng.one_in(2).then_some(&rules);
        let date = NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
        let at = 280 + rng.next(150);
        let same_as = |what: &str| format!("network {network}: {what}, {from:?} to {to:?}, {at}");

        let leave = || RaptorOptions {
            connections: &connections,
            interchange: &interchange,
            from_tiplocs: &from,
            to_tiplocs: &to,
            departure_min: at,
            date,
            max_rounds: ROUNDS,
        };
        found += same(&interchange, &same_as("leave after"), || {
            raptor_search_restricted(leave(), overlay, rules)
        });
        found += same(&interchange, &same_as("leave after, waiting"), || {
            raptor_search_waiting(leave(), overlay, rules)
        });

        let waypoints: Vec<Vec<String>> = (0..rng.next(3)).map(|_| end(&mut rng)).collect();
        let vias = Vias::new(&[end(&mut rng)], HashMap::new());
        let vias = rng.one_in(2).then_some(&vias);
        let staged = StagedOptions {
            connections: &connections,
            interchange: &interchange,
            from_tiplocs: &from,
            waypoints: &waypoints,
            to_tiplocs: &to,
            vias,
            date,
        };
        found += same(&interchange, &same_as("staged"), || {
            raptor_staged(&staged, at, ROUNDS, overlay, rules)
        });
        found += same(&interchange, &same_as("staged, waiting"), || {
            raptor_staged_waiting(&staged, at, ROUNDS, overlay, rules)
        });

        let by = at + 150;
        for waypoints in [&[][..], &waypoints] {
            let options = ArriveByOptions {
                connections: &connections,
                interchange: &interchange,
                from_tiplocs: &from,
                waypoints,
                to_tiplocs: &to,
                vias: vias.filter(|_| !waypoints.is_empty()),
                arrive_by_min: by,
                date,
            };
            let name = format!("arrive by, {} waypoints", waypoints.len());
            let what = same_as(&name);
            let latest = || latest_departures_by_trips(&options, overlay, rules, ROUNDS);
            let waiting =
                || latest_departures_by_trips_from(&options, at - 60, overlay, rules, ROUNDS);
            same(&interchange, &what, latest);
            same(&interchange, &what, waiting);
            if waypoints.is_empty() {
                found += same(&interchange, &what, || {
                    raptor_arrive_by_from_latest(&options, overlay, rules, &latest())
                });
                found += same(&interchange, &what, || {
                    raptor_arrive_by_waiting(&options, overlay, rules, &waiting())
                });
            } else {
                found += same(&interchange, &what, || {
                    staged_raptor_arrive_by_from_latest(&options, overlay, rules, &latest())
                });
                found += same(&interchange, &what, || {
                    staged_raptor_arrive_by_waiting(&options, overlay, rules, &waiting())
                });
            }
        }
    }
    assert!(
        found > 5000,
        "only {found} journeys: the networks are too thin"
    );
}

/// Nothing as good as the `worst` is left out.
#[test]
fn a_worst_time_leaves_out_nothing_as_good() {
    let mut rng = Rng(0x0077_0e57);
    let mut left_out = 0;
    for network in 0..600 {
        let interchange = interchange(&mut rng);
        let connections = trains(&mut rng, 0, 45);
        let (from, to) = (end(&mut rng), end(&mut rng));
        let date = NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
        let search = || {
            raptor_search_waiting(
                RaptorOptions {
                    connections: &connections,
                    interchange: &interchange,
                    from_tiplocs: &from,
                    to_tiplocs: &to,
                    departure_min: 300,
                    date,
                    max_rounds: ROUNDS,
                },
                None,
                None,
            )
        };
        let worst = 330 + rng.next(120);
        let mut full = search();
        let all = full.len();
        full.retain(|journey| journey.arrival_min <= worst);
        left_out += all - full.len();
        let mut trimmed = trim::trimmed(&interchange, || trim::worst(Some(worst), search));
        // A walk past it may still be there.
        trimmed.retain(|journey| journey.arrival_min <= worst);
        assert_eq!(
            format!("{trimmed:#?}"),
            format!("{full:#?}"),
            "network {network}: {from:?} to {to:?} by {worst}"
        );
    }
    assert!(left_out > 100, "only {left_out} journeys were left out");
}
