//! `trip_planner::departures` against a search from every minute of the day
//! on random small networks: nothing worth serving is missed, and paging
//! neither skips a journey nor repeats one.

#![expect(
    clippy::unwrap_used,
    reason = "test code: a panic is the right failure in a test"
)]

mod series;

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};

use chrono::NaiveDate;
use schedule_query::{Connection, FixedLink, InterchangeData};
use series::Plan;
use trip_planner::departures::{WALK_STEP_MINUTES, merge};
use trip_planner::options::Direction;
use trip_planner::{
    ArriveByOptions, Candidate, Departures, DeparturesOptions, RaptorJourney, RaptorOptions,
    StagedOptions, WalkHolds, Within, latest_departures_by_trips_from, raptor_search_restricted,
    raptor_staged, raptor_staged_waiting, staged_raptor_arrive_by_waiting, trim,
};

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
/// start or end on foot. With `hours` each walk has some, and a slower one runs
/// outside some of them. With `joined` it is a walk from A to G as well.
fn interchange(rng: &mut Rng, hours: bool, joined: bool) -> InterchangeData {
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
        ("C", "E", 24),
    ] {
        if (from, to) == ("C", "E") && !joined {
            continue;
        }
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
fn trains(rng: &mut Rng, name: &str) -> Vec<Connection> {
    let mut out = Vec::new();
    for train in 0..40 {
        let mut at = rng.next(7) as usize;
        let mut time = 300 + 5 * rng.next(48);
        for _ in 0..=rng.next(3) {
            let to = (at + 1 + rng.next(6) as usize) % 7;
            let run = 5 * (1 + rng.next(8));
            out.push(Connection {
                operator: schedule_query::OperatorId::UNKNOWN,
                uid: format!("{name}{train}").into(),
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
/// alike. Of `two_dates` one with fewer changes is alike too: a later one of the
/// other date that beats `c` can give way to it.
fn stands_in(
    shown: &Candidate<RaptorJourney>,
    c: &Candidate<RaptorJourney>,
    two_dates: bool,
) -> bool {
    let as_good =
        leaves(shown) >= leaves(c) && shown.arrival <= c.arrival && shown.changes <= c.changes;
    let alike = (shown.changes == c.changes || two_dates && shown.changes < c.changes)
        && shown.arrival <= c.arrival
        && leaves(shown).saturating_add(trip_planner::departures::ALIKE_MINUTES) >= leaves(c);
    let same = shown.rides == c.rides && shown.arrival == c.arrival;
    same || as_good || alike
}

/// Whether `c` saves less on the walk than the searches may step over.
fn hardly_beats_the_walk(
    plan: &Plan<'_>,
    direction: Direction,
    c: &Candidate<RaptorJourney>,
) -> bool {
    let Some(start) = c.start else {
        return false;
    };
    let at = match direction {
        Direction::DepartAfter => start,
        Direction::ArriveBy => c.arrival,
    };
    let on_foot = Plan {
        connections: &[],
        overlay: None,
        ..*plan
    };
    on_foot
        .search(direction, at, Within::default())
        .first()
        .is_some_and(|walk| match direction {
            Direction::DepartAfter => walk.arrival < c.arrival + WALK_STEP_MINUTES,
            Direction::ArriveBy => start < walk.journey.departure_min + WALK_STEP_MINUTES,
        })
}

/// `plan`'s departures, which trimmed searches (`trip_planner::trim`) find just
/// the same.
fn departures_of(plan: &Plan<'_>, options: &DeparturesOptions) -> Departures<RaptorJourney> {
    let page = plan.departures(options);
    let trimmed = trim::trimmed(plan.interchange, || plan.departures(options));
    assert_eq!(format!("{trimmed:#?}"), format!("{page:#?}"), "trimmed");
    page
}

/// `plans`' departures as one page: of one timetable, or two dates'.
fn page_of(plans: &[Plan<'_>], options: &DeparturesOptions) -> Departures<RaptorJourney> {
    let one_more = options.walk_holds.is_none();
    plans
        .iter()
        .map(|plan| departures_of(plan, options))
        .reduce(|one, other| {
            merge(
                options.direction,
                options.count,
                options.until,
                one_more,
                one,
                other,
            )
        })
        .unwrap()
}

/// Every journey with a train, a page of `options` at a time, each covering
/// `minutes` of the day.
fn pages(
    plans: &[Plan<'_>],
    mut options: DeparturesOptions,
    minutes: Option<u32>,
) -> Vec<Candidate<RaptorJourney>> {
    let mut paged = Vec::new();
    loop {
        options.until = minutes.map(|minutes| match options.direction {
            Direction::DepartAfter => options.bound + minutes,
            Direction::ArriveBy => options.bound.saturating_sub(minutes),
        });
        let page = page_of(plans, &options);
        assert!(!page.cut_short);
        if let Some(until) = options.until {
            let trains = page.journeys.iter().filter_map(|c| {
                c.start.map(|start| match options.direction {
                    Direction::DepartAfter => (start.saturating_sub(until), start),
                    Direction::ArriveBy => (until.saturating_sub(c.arrival), c.arrival),
                })
            });
            let trains: Vec<(u32, u32)> = trains.collect();
            let minutes: BTreeSet<_> = trains.iter().copied().collect();
            // Past its end only for the first minute with a train.
            let after = minutes.iter().filter(|(past, _)| *past > 0).count();
            assert!(after < 2, "{minutes:?}");
            if after > 0 && minutes.len() > 1 {
                assert!(trains.len() <= options.count, "too many: {trains:?}");
            }
            // One date's trains can all be hidden by a later one of the other's.
            let empty = minutes.is_empty() && page.next.is_some();
            assert!(!empty || plans.len() > 1, "an empty page");
        }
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

const FIRST: u32 = 290;
const LAST: u32 = 720;

/// Checks `plans`' departures, whole and paged, and counts those paged.
fn nothing_is_missed(plans: &[Plan<'_>], network: usize) -> usize {
    let mut served = 0;
    for direction in [Direction::DepartAfter, Direction::ArriveBy] {
        let options = |bound, count| DeparturesOptions {
            direction,
            bound,
            count,
            max_searches: 1000,
            deadline: None,
            until: None,
            walk_holds: None,
        };
        let start = match direction {
            Direction::DepartAfter => FIRST,
            Direction::ArriveBy => LAST,
        };
        let day = page_of(plans, &options(start, 1000));
        assert_eq!(day.next, None);
        let searched = |at| {
            plans.iter().flat_map(move |plan| {
                let found = plan.search(direction, at, Within::default());
                found.into_iter().map(move |found| (plan, found))
            })
        };
        for at in FIRST..=LAST {
            for (plan, found) in searched(at) {
                if found.start.is_none() {
                    // Listed once, as near the time asked for as it can be.
                    assert!(day.journeys.iter().any(|c| c.start.is_none()));
                    continue;
                }
                let shown = day
                    .journeys
                    .iter()
                    .any(|shown| stands_in(shown, &found, plans.len() > 1))
                    || hardly_beats_the_walk(plan, direction, &found);
                assert!(
                    shown,
                    "network {network}, {direction:?} {at}: {found:?} is not in {:?}",
                    day.journeys
                );
            }
        }

        // Every direct train, overtaken or not.
        let direct: Vec<_> = plans
            .iter()
            .flat_map(|plan| plan.direct(direction, start))
            .collect();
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

        // Two at a time, by the four hours, and by the hour.
        for (count, minutes) in [(2, None), (1000, Some(240)), (2, Some(240)), (3, Some(60))] {
            let paged = pages(plans, options(start, count), minutes);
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
                    paged.iter().any(|c| stands_in(c, shown, plans.len() > 1))
                        || plans
                            .iter()
                            .any(|plan| hardly_beats_the_walk(plan, direction, shown)),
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
    served
}

#[test]
fn a_series_misses_nothing_a_search_from_every_minute_finds() {
    let (from, to) = (vec!["A".to_string()], vec!["G".to_string()]);
    let mut rng = Rng(0x00de_0aa7);
    let mut served = 0;
    for network in 0..120 {
        let interchange = interchange(&mut rng, network % 2 == 1, network % 4 > 1);
        let connections = trains(&mut rng, "T");
        let plan = Plan {
            connections: &connections,
            interchange: &interchange,
            from: &from,
            to: &to,
            date: NaiveDate::from_ymd_opt(2026, 9, 23).unwrap(),
            overlay: None,
            max_changes: 5,
        };
        served += nothing_is_missed(&[plan], network);
    }
    assert!(
        served > 200,
        "only {served} journeys: the networks are too thin"
    );
}

/// No journey takes trains of both dates, and either's can hide the other's.
#[test]
fn two_dates_miss_nothing_either_finds() {
    let (from, to) = (vec!["A".to_string()], vec!["G".to_string()]);
    let mut rng = Rng(0x00de_0aa7);
    for network in 0..120 {
        let interchange = interchange(&mut rng, network % 2 == 1, network % 4 > 1);
        let dates = [trains(&mut rng, "T"), trains(&mut rng, "N")];
        let plans = [0, 1].map(|date: usize| Plan {
            connections: &dates[date],
            interchange: &interchange,
            from: &from,
            to: &to,
            date: NaiveDate::from_ymd_opt(2026, 9, 23).unwrap(),
            overlay: None,
            max_changes: 5,
        });
        assert!(nothing_is_missed(&plans, network) > 0);
    }
}

/// One stop to the next, on one train.
fn train(uid: &str, from: &str, to: &str, departs: u32, arrives: u32) -> Connection {
    Connection {
        operator: schedule_query::OperatorId::UNKNOWN,
        uid: uid.into(),
        from_tiploc: from.into(),
        to_tiploc: to.into(),
        departure_min: departs,
        arrival_min: arrives,
        working_departure_min: departs,
        working_arrival_min: arrives,
        can_board: true,
        can_alight: true,
    }
}

/// Arriving by, `DIRECT` left at F to walk is in G at 08:34, and hides it at
/// 08:41. A page of two has no room for that, and on the next one `CHANGE`
/// hides it: the page has to list `DIRECT` itself.
#[test]
fn a_direct_train_hidden_by_itself_on_foot_is_on_a_page() {
    let interchange = interchange(&mut Rng(1), false, false);
    let mut connections = vec![
        train("SLOW", "A", "E", 445, 475),
        train("SLOW", "E", "G", 477, 512),
        train("CHANGE", "A", "E", 480, 485),
        train("DIRECT", "A", "F", 485, 495),
        train("DIRECT", "F", "G", 496, 521),
        train("B1", "B", "D", 500, 515),
        train("B1", "D", "F", 515, 525),
        train("LAST", "A", "E", 520, 530),
        train("C1", "C", "G", 525, 535),
    ];
    connections.sort_by_key(|c| c.departure_min);
    let (from, to) = (vec!["A".to_string()], vec!["G".to_string()]);
    let plan = Plan {
        connections: &connections,
        interchange: &interchange,
        from: &from,
        to: &to,
        date: NaiveDate::from_ymd_opt(2026, 9, 23).unwrap(),
        overlay: None,
        max_changes: 5,
    };
    assert!(nothing_is_missed(&[plan], 0) > 0);
}

/// Trains from A reach D at 05:20, 06:20 and 10:20. The Tube on to G, ten
/// minutes, starts at 06:00 and stops at 10:30.
fn tube_from_six() -> (InterchangeData, Vec<Connection>) {
    let mut data = interchange(&mut Rng(1), false, false);
    data.fixed_links_from_crs = HashMap::from([(
        "DDD".to_string(),
        vec![link("G", 10, "0600".to_string(), "1030".to_string())],
    )]);
    let trains = vec![
        train("EARLY", "A", "D", 310, 320),
        train("NEXT", "A", "D", 360, 380),
        train("LATE", "A", "D", 600, 620),
    ];
    (data, trains)
}

#[test]
fn arriving_before_the_tube_opens_hides_nothing() {
    let (interchange, connections) = tube_from_six();
    let (from, to) = (vec!["A".to_string()], vec!["G".to_string()]);
    let date = NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
    let plan = Plan {
        connections: &connections,
        interchange: &interchange,
        from: &from,
        to: &to,
        date,
        overlay: None,
        max_changes: 5,
    };
    // Any other kind of plan takes the ride at once or not at all.
    let at_once = raptor_search_restricted(
        RaptorOptions {
            connections: &connections,
            interchange: &interchange,
            from_tiplocs: &from,
            to_tiplocs: &to,
            departure_min: 300,
            date,
            max_rounds: 3,
        },
        None,
        None,
    );
    assert_eq!(at_once, []);
    for (direction, bound) in [(Direction::DepartAfter, 300), (Direction::ArriveBy, 900)] {
        for count in [1, 5] {
            let mut found = pages(
                &[plan],
                DeparturesOptions {
                    direction,
                    bound,
                    count,
                    max_searches: 20,
                    deadline: None,
                    until: None,
                    walk_holds: None,
                },
                None,
            );
            found.sort_by_key(|c| c.start);
            assert_eq!(
                found
                    .iter()
                    .map(|c| (c.start.unwrap(), c.arrival))
                    .collect::<Vec<_>>(),
                [(310, 370), (360, 390), (600, 630)],
                "{direction:?}, {count} a page"
            );
        }
    }
}

#[test]
fn a_plan_with_a_stop_waits_for_the_tube_too() {
    let (interchange, connections) = tube_from_six();
    let (from, to) = (vec!["A".to_string()], vec!["G".to_string()]);
    let waypoints = vec![vec!["D".to_string()]];
    let date = NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
    let options = StagedOptions {
        connections: &connections,
        interchange: &interchange,
        from_tiplocs: &from,
        waypoints: &waypoints,
        to_tiplocs: &to,
        vias: None,
        date,
    };
    assert_eq!(raptor_staged(&options, 300, 3, None, None), []);
    let found = raptor_staged_waiting(&options, 300, 3, None, None);
    let times: Vec<_> = found
        .iter()
        .map(|j| (j.departure_min, j.arrival_min))
        .collect();
    assert_eq!(times, [(310, 370)], "{found:?}");
    let options = ArriveByOptions {
        connections: &connections,
        interchange: &interchange,
        from_tiplocs: &from,
        waypoints: &waypoints,
        to_tiplocs: &to,
        vias: None,
        arrive_by_min: 380,
        date,
    };
    let latest = latest_departures_by_trips_from(&options, 0, None, None, 3);
    let found = staged_raptor_arrive_by_waiting(&options, None, None, &latest);
    let times: Vec<_> = found
        .iter()
        .map(|j| (j.departure_min, j.arrival_min))
        .collect();
    assert_eq!(times, [(310, 370)], "{found:?}");
}

/// A ride from A to G, a stop B two minutes' walk from A, and a train from B
/// to G in the morning and the evening.
fn a_ride_the_whole_way(minutes: i32) -> InterchangeData {
    let mut data = interchange(&mut Rng(1), false, false);
    let all_day = |to, minutes| link(to, minutes, "0000".to_string(), "2359".to_string());
    data.fixed_links_from_crs = HashMap::from([(
        "AAA".to_string(),
        vec![all_day("G", minutes), all_day("B", 2)],
    )]);
    data
}

/// The ride takes 20 minutes on the waits of the page's own two hours, and 35
/// far from them. Only then is the other train any use, so the page must not
/// say that nothing is left, nor go on from after the hours between.
#[test]
fn a_page_ends_where_what_it_knows_of_the_walk_does() {
    let (from, to) = (vec!["A".to_string()], vec!["G".to_string()]);
    let after = (Direction::DepartAfter, 480, 600);
    let by = (Direction::ArriveBy, 1000, 880);
    let cases = [
        // The other train is no better than the ride, or is by far enough on.
        (after, (500, 510), (1325, 1350), 601),
        (after, (500, 510), (1325, 1335), 601),
        (by, (960, 970), (300, 325), 879),
        (by, (960, 970), (300, 310), 879),
        // Or it couldn't be with the longest wait: the page still doesn't say
        // that nothing is left.
        (after, (500, 510), (1325, 1399), 601),
        (by, (960, 970), (300, 374), 879),
    ];
    for ((direction, bound, until), near, far, resume) in cases {
        let mut connections = vec![
            train("NEAR", "B", "G", near.0, near.1),
            train("FAR", "B", "G", far.0, far.1),
        ];
        connections.sort_by_key(|c| c.departure_min);
        let page = |minutes, bound, until| {
            let plan = Plan {
                connections: &connections,
                interchange: &a_ride_the_whole_way(minutes),
                from: &from,
                to: &to,
                date: NaiveDate::from_ymd_opt(2026, 9, 23).unwrap(),
                overlay: None,
                max_changes: 5,
            };
            let page = departures_of(
                &plan,
                &DeparturesOptions {
                    direction,
                    bound,
                    count: 5,
                    max_searches: 20,
                    deadline: None,
                    until,
                    walk_holds: until.map(|until| WalkHolds { until, slack: 15 }),
                },
            );
            // Not for the time or the searches.
            assert!(!page.at_limit);
            let rides: Vec<String> = page.journeys.iter().flat_map(|c| c.rides.clone()).collect();
            (rides, page.next, page.cut_short)
        };
        let near = vec!["NEAR".to_string()];
        assert_eq!(
            page(20, bound, Some(until)),
            (near, Some(resume), true),
            "{direction:?} {far:?}"
        );
        // Going on from there, on the waits of the time it is.
        let (rides, ..) = page(35, resume, None);
        let beats = far.1 - far.0 + 2 < 35;
        assert_eq!(rides.contains(&"FAR".to_string()), beats, "{far:?}");
    }
}

/// Nothing is left out by stopping: the search goes on from the first minute
/// not looked at.
#[test]
fn what_beats_a_walk_stops_when_told() {
    let interchange = a_ride_the_whole_way(20);
    let (from, to) = (vec!["A".to_string()], vec!["G".to_string()]);
    let connections = [train("LATE", "B", "G", 900, 910)];
    let plan = Plan {
        connections: &connections,
        interchange: &interchange,
        from: &from,
        to: &to,
        date: NaiveDate::from_ymd_opt(2026, 9, 23).unwrap(),
        overlay: None,
        max_changes: 5,
    };
    for (direction, at, far, near) in [
        (Direction::DepartAfter, 480, 891, 490),
        (Direction::ArriveBy, 1000, 917, 990),
    ] {
        // Each look, the first included, may be the one that says so.
        let asked = Cell::new(0);
        let on = |left: u32| {
            asked.set(0);
            move |asked: &Cell<u32>| {
                asked.set(asked.get() + 1);
                asked.get() >= left
            }
        };
        let never = on(u32::MAX);
        let known = plan.beats_walk(direction, || never(&asked)).unwrap();
        let looks = asked.get();
        assert!(looks >= 3, "{direction:?}: {looks}");
        for look in 1..=looks {
            let stop = on(look);
            assert!(
                plan.beats_walk(direction, || stop(&asked)).is_none(),
                "{direction:?}: look {look}"
            );
        }
        assert_eq!(known.next(at, 0, || false), Some(far), "{direction:?}");
        let stop = on(10);
        assert_eq!(
            known.next(at, 0, || stop(&asked)),
            Some(near),
            "{direction:?}"
        );
    }
}

/// With no train in the two hours the ride's 20 minutes hold for, the page
/// says there may be more only from when a train could beat 35 minutes.
#[test]
fn a_ride_alone_is_the_last_page_unless_a_slower_one_could_be_beaten() {
    let (from, to) = (vec!["A".to_string()], vec!["G".to_string()]);
    let interchange = a_ride_the_whole_way(20);
    let after = (Direction::DepartAfter, 480, 600);
    let by = (Direction::ArriveBy, 1000, 880);
    for ((direction, bound, until), far, next) in [
        // From A it takes 27 minutes, or 37.
        (after, (1325, 1350), Some(1316)),
        (after, (1325, 1360), None),
        // In the first minutes after the two hours.
        (after, (605, 637), Some(603)),
        (by, (845, 876), Some(877)),
        // On the page itself, where the 20 minutes hold.
        (after, (500, 525), None),
        (by, (300, 325), Some(332)),
        (by, (300, 335), None),
        (by, (895, 920), None),
    ] {
        let connections = [train("FAR", "B", "G", far.0, far.1)];
        let plan = Plan {
            connections: &connections,
            interchange: &interchange,
            from: &from,
            to: &to,
            date: NaiveDate::from_ymd_opt(2026, 9, 23).unwrap(),
            overlay: None,
            max_changes: 5,
        };
        let page = departures_of(
            &plan,
            &DeparturesOptions {
                direction,
                bound,
                count: 5,
                max_searches: 20,
                deadline: None,
                until: Some(until),
                walk_holds: Some(WalkHolds { until, slack: 15 }),
            },
        );
        assert_eq!(page.journeys.len(), 1, "{direction:?} {far:?}");
        assert_eq!(page.journeys[0].start, None);
        assert!(!page.at_limit);
        assert_eq!(
            (page.next, page.cut_short),
            (next, next.is_some()),
            "{direction:?} {far:?}"
        );
    }
}
