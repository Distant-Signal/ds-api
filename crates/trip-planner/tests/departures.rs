//! `trip_planner::departures` against a search from every minute of the day
//! on random small networks: nothing worth serving is missed, and paging
//! neither skips a journey nor repeats one.

#![expect(
    clippy::unwrap_used,
    reason = "test code: a panic is the right failure in a test"
)]

mod series;

use std::collections::{BTreeSet, HashMap};

use chrono::NaiveDate;
use schedule_query::{Connection, FixedLink, InterchangeData};
use series::Plan;
use trip_planner::options::Direction;
use trip_planner::{Candidate, DeparturesOptions, JourneyLeg, RaptorJourney};

const STOPS: [&str; 7] = ["A", "B", "C", "D", "E", "F", "G"];

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        u32::try_from((self.0 >> 33) % u64::from(n)).unwrap()
    }
}

/// Runs from `first` to `last`, both `HHMM`.
fn link(to: &str, minutes: i32, first: String, last: String) -> FixedLink {
    FixedLink {
        only_without: schedule_query::OperatorId::UNKNOWN,
        operator: schedule_query::OperatorId::UNKNOWN,
        mode: "WALK".to_string(),
        to_crs: format!("{to}{to}{to}"),
        minutes,
        valid_from: first,
        valid_to: last,
        days_mask: "1111111".to_string(),
    }
}

/// Change times, and walks A to B to C and E to F to G, so a journey may
/// start or end on foot. In every other network each walk has hours, and a
/// slower one runs outside some of them.
fn interchange(rng: &mut Rng, hours: bool) -> InterchangeData {
    let mut data = InterchangeData {
        station_of_crs: HashMap::new(),
        modal_change: schedule_query::ModalChangeBuffer::default(),
        change_time_by_tiploc: [("B", 3), ("C", 4), ("D", 0), ("E", 8)]
            .iter()
            .map(|(stop, minutes)| ((*stop).to_string(), *minutes))
            .collect(),
        tiploc_to_crs: HashMap::new(),
        crs_to_tiplocs: HashMap::new(),
        fixed_links_from_crs: HashMap::new(),
    };
    for stop in STOPS {
        let crs = format!("{stop}{stop}{stop}");
        data.tiploc_to_crs.insert(stop.to_string(), crs.clone());
        data.crs_to_tiplocs.insert(crs, vec![stop.to_string()]);
    }
    for (from, to, minutes) in [
        ("A", "B", 6),
        ("B", "A", 6),
        ("B", "C", 7),
        ("E", "F", 5),
        ("F", "G", 9),
        ("G", "F", 9),
    ] {
        let mut clock = |from: u32| {
            let at = from + rng.next(150);
            format!("{:02}{:02}", at / 60, at % 60)
        };
        let (first, last) = if hours {
            (clock(290), clock(470))
        } else {
            ("0000".to_string(), "2359".to_string())
        };
        let links = data
            .fixed_links_from_crs
            .entry(format!("{from}{from}{from}"))
            .or_default();
        links.push(link(to, minutes, first, last.clone()));
        if hours && rng.next(2) == 0 {
            links.push(link(to, minutes + 8, last, "2359".to_string()));
        }
    }
    data
}

/// Forty trains of one to three hops over four hours, on coarse times so
/// that departures and arrivals often tie.
fn trains(rng: &mut Rng) -> Vec<Connection> {
    let mut out = Vec::new();
    for train in 0..40 {
        let mut at = rng.next(7) as usize;
        let mut time = 300 + 5 * rng.next(48);
        for _ in 0..=rng.next(3) {
            let to = (at + 1 + rng.next(6) as usize) % 7;
            let run = 5 * (1 + rng.next(8));
            out.push(Connection {
                operator: schedule_query::OperatorId::UNKNOWN,
                uid: format!("T{train}").into(),
                from_tiploc: STOPS[at].to_string().into(),
                to_tiploc: STOPS[to].to_string().into(),
                departure_min: time,
                arrival_min: time + run,
                working_departure_min: time,
                working_arrival_min: time + run,
                can_board: true,
                can_alight: true,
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

fn leaves(c: &Candidate<RaptorJourney>) -> u32 {
    c.start.unwrap_or(u32::MAX)
}

/// Whether serving `shown` makes serving `c` needless: it is the same trains
/// (without a walk to a later stop of the first, say), as good, or too
/// alike.
fn stands_in(shown: &Candidate<RaptorJourney>, c: &Candidate<RaptorJourney>) -> bool {
    let as_good =
        leaves(shown) >= leaves(c) && shown.arrival <= c.arrival && shown.changes <= c.changes;
    let alike = shown.changes == c.changes
        && shown.arrival <= c.arrival
        && leaves(shown).saturating_add(trip_planner::departures::ALIKE_MINUTES) >= leaves(c);
    let same = shown.rides == c.rides && shown.arrival == c.arrival;
    same || as_good || alike
}

/// Whether `journey` goes on from a train by a link that opened in the three
/// hours before. The searches do not wait for one, so whether they find such a
/// journey can depend on the very minute they start from: an earlier way to
/// the link that gets there before it opens hides it.
fn through_an_opening(plan: &Plan<'_>, journey: &RaptorJourney) -> bool {
    let mut rides = journey
        .legs
        .iter()
        .skip_while(|leg| matches!(leg, JourneyLeg::Transfer(_)));
    rides.any(|leg| match leg {
        JourneyLeg::Train(_) => false,
        JourneyLeg::Transfer(walk) => {
            let taken = walk.departure_min;
            (taken.saturating_sub(180)..taken).any(|at| !plan.runs(walk, at))
        }
    })
}

/// Every journey with a train, a page of `options` at a time.
fn pages(plan: &Plan<'_>, mut options: DeparturesOptions<'_>) -> Vec<Candidate<RaptorJourney>> {
    let mut paged = Vec::new();
    loop {
        let page = plan.departures(&options);
        assert!(!page.cut_short);
        paged.extend(page.journeys.into_iter().filter(|c| c.start.is_some()));
        let Some(next) = page.next else {
            return paged;
        };
        match options.direction {
            Direction::DepartAfter => assert!(next > options.bound),
            Direction::ArriveBy => assert!(next < options.bound),
        }
        options.bound = next;
    }
}

#[test]
fn a_series_misses_nothing_a_search_from_every_minute_finds() {
    const FIRST: u32 = 290;
    const LAST: u32 = 720;
    let (from, to) = (vec!["A".to_string()], vec!["G".to_string()]);
    let mut rng = Rng(0x00de_0aa7);
    let mut served = 0;
    let mut excused = BTreeSet::new();
    for network in 0..120 {
        let interchange = interchange(&mut rng, network % 2 == 1);
        let connections = trains(&mut rng);
        let plan = Plan {
            connections: &connections,
            interchange: &interchange,
            from: &from,
            to: &to,
            date: NaiveDate::from_ymd_opt(2026, 9, 23).unwrap(),
            overlay: None,
            max_changes: 5,
        };
        for direction in [Direction::DepartAfter, Direction::ArriveBy] {
            let link_times = plan.link_times(direction);
            let options = |bound, count| DeparturesOptions {
                direction,
                bound,
                count,
                max_searches: 1000,
                deadline: None,
                link_times: &link_times,
                until: None,
            };
            let start = match direction {
                Direction::DepartAfter => FIRST,
                Direction::ArriveBy => LAST,
            };
            let day = plan.departures(&options(start, 1000));
            assert_eq!(day.next, None);
            for at in FIRST..=LAST {
                for found in plan.search(direction, at, None) {
                    let shown = day.journeys.iter().any(|shown| stands_in(shown, &found));
                    if !shown && through_an_opening(&plan, &found.journey) {
                        excused.insert((network, found.rides));
                        continue;
                    }
                    assert!(
                        shown,
                        "network {network}, {direction:?} {at}: {found:?} is not in {:?}",
                        day.journeys
                    );
                }
            }

            // Every direct train, overtaken or not.
            let direct = plan.direct(direction, start);
            let has = |list: &[Candidate<RaptorJourney>], train: &Candidate<RaptorJourney>| {
                list.iter().any(|c| c.rides == train.rides)
            };
            for train in &direct {
                assert!(
                    has(&day.journeys, train),
                    "network {network}, {direction:?}: {train:?} is not in {:?}",
                    day.journeys
                );
            }

            // Two at a time.
            let paged = pages(&plan, options(start, 2));
            // The same trains twice only between different stops: a walk to a
            // later stop of the first, or from an earlier one of the last.
            let rides: BTreeSet<_> = paged
                .iter()
                .map(|c| (c.rides.clone(), c.start, c.arrival))
                .collect();
            assert_eq!(
                rides.len(),
                paged.len(),
                "network {network}, {direction:?}: a repeat in {:?}",
                paged
                    .iter()
                    .map(|c| (&c.rides, c.start, c.arrival, c.transfers))
                    .collect::<Vec<_>>()
            );
            for shown in day.journeys.iter().filter(|c| c.start.is_some()) {
                assert!(
                    paged.iter().any(|c| stands_in(c, shown)),
                    "network {network}, {direction:?}: {shown:?} is on no page"
                );
            }
            for train in &direct {
                assert!(
                    has(&paged, train),
                    "network {network}, {direction:?}: {train:?} is on no page"
                );
            }
            served += paged.len();
        }
    }
    assert!(
        excused.len() <= 2,
        "missed for a link that opens on the way: {excused:?}"
    );
    assert!(
        served > 200,
        "only {served} journeys: the networks are too thin"
    );
}
