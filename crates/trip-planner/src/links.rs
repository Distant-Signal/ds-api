//! When fixed links start and stop running, and what that and a walk with no
//! train mean for [`crate::departures`]: which later search could find a
//! train that beats the walk ([`BeatsWalk`]).

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use chrono::NaiveDate;
use ds_time::Day;
use schedule_query::{
    Connection, FixedLink, InterchangeData, LinkWindow, links_in_lookup_order, normalize_tiploc,
};

use crate::dense::{DenseMap, FxMap, StopLink};
use crate::departures::WALK_STEP_MINUTES;
use crate::options::Direction;
use crate::overlay::ConnectionOverlay;
use crate::restrictions::{self, Restrictions};

const DAY_MINUTES: u32 = 1440;

/// The first minutes (arrive-by: the last) `link` can be started at.
pub(crate) fn turns(link: &FixedLink, date: Day, direction: Direction) -> Vec<u32> {
    let runs = |at: u32| LinkWindow::new(date, at).applies(link);
    let clock = |hhmm: &str| -> Option<u32> {
        let (hours, minutes) = (hhmm.get(..2)?, hhmm.get(2..)?);
        Some(hours.parse::<u32>().ok()? * 60 + minutes.parse::<u32>().ok()?)
    };
    // The days it runs on can change at midnight.
    let (turn, midnight) = match direction {
        Direction::DepartAfter => (clock(&link.valid_from), 0),
        Direction::ArriveBy => (clock(&link.valid_to), DAY_MINUTES - 1),
    };
    (0..2)
        .flat_map(|day| {
            turn.into_iter()
                .chain([midnight])
                .map(move |at| day * DAY_MINUTES + at)
        })
        .filter(|&at| {
            runs(at)
                && match direction {
                    Direction::DepartAfter => at.checked_sub(1).is_none_or(|before| !runs(before)),
                    Direction::ArriveBy => !runs(at + 1),
                }
        })
        .collect()
}

/// The first minute from `at` on that `link` can be started at, on `date` or
/// the day after.
pub(crate) fn next_start(link: &FixedLink, date: Day, at: u32) -> Option<u32> {
    if LinkWindow::new(date, at).applies(link) {
        return Some(at);
    }
    turns(link, date, Direction::DepartAfter)
        .into_iter()
        .filter(|&start| start > at)
        .min()
}

/// What [`BeatsWalk::new`] reads: one [`crate::departures`] series' search.
#[derive(Debug, Clone, Copy)]
pub struct BeatsWalkOptions<'a> {
    pub connections: &'a [Connection],
    pub overlay: Option<&'a ConnectionOverlay>,
    pub interchange: &'a InterchangeData,
    pub restrictions: Option<&'a Restrictions>,
    pub from_tiplocs: &'a [String],
    pub to_tiplocs: &'a [String],
    pub date: NaiveDate,
    pub direction: Direction,
}

/// Which times a journey with a train could beat the walks and links alone
/// at, for a series to search on from.
///
/// It is generous: it counts neither changes nor waits, so many a time it
/// names finds no train. It never leaves one out that does.
#[derive(Debug)]
pub struct BeatsWalk {
    direction: Direction,
    walks: Walks,
    /// Leaving after `t`: the least any train that can still be caught at `t`
    /// could arrive by, or `u32::MAX`. Arriving by `t`: the latest one that is
    /// there by `t` could be left for, plus one, or 0.
    by_minute: Vec<u32>,
}

/// Trains read between two looks at whether to stop.
const STOP_EVERY: usize = 4096;

impl BeatsWalk {
    /// `None` once `stop` says so: it is asked now and then.
    #[must_use]
    pub fn new(options: &BeatsWalkOptions<'_>, stop: impl Fn() -> bool) -> Option<Self> {
        let walks = Walks::new(options);
        if stop() {
            return None;
        }
        let mut graph = Graph::new(options);
        // The end whose times are searched is only ever on foot from the
        // first (arrive-by: last) train; the other by anything.
        let (near, far) = match options.direction {
            Direction::DepartAfter => (options.from_tiplocs, options.to_tiplocs),
            Direction::ArriveBy => (options.to_tiplocs, options.from_tiplocs),
        };
        let on_foot = graph.quickest(near, options.direction);
        graph.add_trains(options, &stop)?;
        let any_way = graph.quickest(far, other(options.direction));
        let mut by_minute = Vec::new();
        for (read, connection) in trains(options).enumerate() {
            if read % STOP_EVERY == 0 && stop() {
                return None;
            }
            let (from, to) = (
                graph.stop_of(connection.from_tiploc),
                graph.stop_of(connection.to_tiploc),
            );
            let (minute, value) = match options.direction {
                Direction::DepartAfter if connection.can_board => {
                    let (Some(walk), Some(rest)) = (on_foot.minutes(from), any_way.minutes(to))
                    else {
                        continue;
                    };
                    let Some(leave) = connection.departure_min.checked_sub(walk) else {
                        continue;
                    };
                    (leave, connection.arrival_min + rest)
                }
                Direction::ArriveBy if connection.can_alight => {
                    let (Some(walk), Some(rest)) = (on_foot.minutes(to), any_way.minutes(from))
                    else {
                        continue;
                    };
                    let Some(leave) = connection.departure_min.checked_sub(rest) else {
                        continue;
                    };
                    (connection.arrival_min + walk, leave + 1)
                }
                _ => continue,
            };
            let minute = minute as usize;
            let none = match options.direction {
                Direction::DepartAfter => u32::MAX,
                Direction::ArriveBy => 0,
            };
            if by_minute.len() <= minute {
                by_minute.resize(minute + 1, none);
            }
            by_minute[minute] = match options.direction {
                Direction::DepartAfter => value.min(by_minute[minute]),
                Direction::ArriveBy => value.max(by_minute[minute]),
            };
        }
        match options.direction {
            Direction::DepartAfter => {
                for minute in (1..by_minute.len()).rev() {
                    by_minute[minute - 1] = by_minute[minute - 1].min(by_minute[minute]);
                }
            }
            Direction::ArriveBy => {
                for minute in 1..by_minute.len() {
                    by_minute[minute] = by_minute[minute].max(by_minute[minute - 1]);
                }
            }
        }
        Some(Self {
            direction: options.direction,
            walks,
            by_minute,
        })
    }

    /// Where to search next past a walk found at `at`: the first minute further
    /// on that a train could beat the walk at. `None` when none is left.
    ///
    /// The next [`WALK_STEP_MINUTES`] are only for a train that could save as
    /// much as that, which takes a walk that suddenly takes longer, or stops.
    ///
    /// With `slack`, a train need only beat a walk that many minutes longer.
    ///
    /// Once `stop` says so, it is the first minute not looked at.
    #[must_use]
    pub fn next(&self, at: u32, slack: u32, stop: impl Fn() -> bool) -> Option<u32> {
        let last = u32::try_from(self.by_minute.len()).ok()?.checked_sub(1)?;
        let beats = |&at: &u32| {
            let train = self.by_minute[at.min(last) as usize];
            match self.direction {
                Direction::DepartAfter => {
                    train != u32::MAX && self.walks.end(at).is_none_or(|walk| train < walk + slack)
                }
                Direction::ArriveBy => {
                    train > 0
                        && self
                            .walks
                            .end(at)
                            .is_none_or(|walk| train - 1 + slack > walk)
                }
            }
        };
        let walk = self.walks.end(at);
        let worth_it = |to: &u32| {
            slack > 0
                || to.abs_diff(at) >= WALK_STEP_MINUTES
                || walk.is_none_or(|walk| {
                    let then = self.walks.end(*to);
                    then.is_none_or(|then| then.abs_diff(walk) >= WALK_STEP_MINUTES)
                })
        };
        let found = |to: &u32| stop() || worth_it(to) && beats(to);
        match self.direction {
            Direction::DepartAfter => (at + 1..=last).find(|to| found(to)),
            Direction::ArriveBy => (0..at).rev().find(|to| found(to)),
        }
    }
}

/// Every train of the day, and those the live overlay moved.
fn trains<'a>(options: &BeatsWalkOptions<'a>) -> impl Iterator<Item = &'a Connection> {
    let live = options
        .overlay
        .map_or(&[][..], ConnectionOverlay::replacements);
    options.connections.iter().chain(live)
}

/// A stop reached at a time, nearest first (arrive-by: latest first).
type Queue = BinaryHeap<(Reverse<u32>, usize)>;

/// The walks and links that can follow one another from the origin, with
/// their hours: what a journey with no train is made of.
#[derive(Debug)]
struct Walks {
    direction: Direction,
    /// By the stop they leave (arrive-by: reach): the other end, the minutes,
    /// and the first and last start of each time they run.
    links: Vec<Vec<(usize, u32, Hours)>>,
    starts: Vec<usize>,
    ends: Vec<bool>,
}

type Hours = std::rc::Rc<[(u32, u32)]>;

impl Walks {
    fn new(options: &BeatsWalkOptions<'_>) -> Self {
        let mut ids: FxMap<&str, usize> = FxMap::default();
        let mut stops: Vec<&str> = Vec::new();
        for tiploc in options.from_tiplocs {
            let tiploc = normalize_tiploc(tiploc);
            if !ids.contains_key(tiploc) {
                ids.insert(tiploc, stops.len());
                stops.push(tiploc);
            }
        }
        let origins = stops.len();
        let date = Day::from(options.date);
        let mut found: Vec<(usize, usize, u32, Hours)> = Vec::new();
        let mut by_crs: FxMap<&str, Vec<(StopLink<'_>, Hours)>> = FxMap::default();
        let mut from = 0;
        while let Some(tiploc) = stops.get(from).copied() {
            if let Some(crs) = options.interchange.tiploc_to_crs.get(tiploc) {
                let links = by_crs.entry(crs).or_insert_with(|| {
                    StopLink::of(options.interchange, crs)
                        .into_iter()
                        .filter(|to| restrictions::allows_link(options.restrictions, to.link))
                        .map(|to| {
                            let hours = hours(to.link, date);
                            (to, hours)
                        })
                        .collect()
                });
                for (StopLink { link, to }, hours) in links {
                    for tiploc in *to {
                        let tiploc = normalize_tiploc(tiploc);
                        if !restrictions::allows_interchange(options.restrictions, tiploc) {
                            continue;
                        }
                        let to = *ids.entry(tiploc).or_insert_with(|| {
                            stops.push(tiploc);
                            stops.len() - 1
                        });
                        found.push((from, to, minutes(link), hours.clone()));
                    }
                }
            }
            from += 1;
        }
        let destinations: Vec<usize> = options
            .to_tiplocs
            .iter()
            .filter_map(|tiploc| ids.get(normalize_tiploc(tiploc)).copied())
            .collect();
        let mut links = vec![Vec::new(); stops.len()];
        for (from, to, minutes, hours) in found {
            match options.direction {
                Direction::DepartAfter => links[from].push((to, minutes, hours)),
                Direction::ArriveBy => links[to].push((from, minutes, hours)),
            }
        }
        let origins: Vec<usize> = (0..origins).collect();
        let (starts, other) = match options.direction {
            Direction::DepartAfter => (origins, destinations),
            Direction::ArriveBy => (destinations, origins),
        };
        let mut ends = vec![false; stops.len()];
        for stop in other {
            ends[stop] = true;
        }
        Self {
            direction: options.direction,
            links,
            starts,
            ends,
        }
    }

    /// When walks that set off at `at` arrive (arrive-by: when those that
    /// arrive by `at` set off), waiting for each link to run.
    fn end(&self, at: u32) -> Option<u32> {
        // Going back, times are counted down from the largest.
        let key = |time: u32| match self.direction {
            Direction::DepartAfter => Reverse(time),
            Direction::ArriveBy => Reverse(u32::MAX - time),
        };
        let mut best: Vec<Option<Reverse<u32>>> = vec![None; self.links.len()];
        let mut queue: Queue = self.starts.iter().map(|&stop| (key(at), stop)).collect();
        for &stop in &self.starts {
            best[stop] = Some(key(at));
        }
        while let Some((reached, stop)) = queue.pop() {
            if best[stop] != Some(reached) {
                continue;
            }
            let time = match self.direction {
                Direction::DepartAfter => reached.0,
                Direction::ArriveBy => u32::MAX - reached.0,
            };
            if self.ends[stop] {
                return Some(time);
            }
            for (other, minutes, hours) in &self.links[stop] {
                let then = match self.direction {
                    Direction::DepartAfter => hours
                        .iter()
                        .find(|(_, last)| *last >= time)
                        .map(|(first, _)| time.max(*first) + minutes),
                    Direction::ArriveBy => time.checked_sub(*minutes).and_then(|start| {
                        hours
                            .iter()
                            .rev()
                            .find(|(first, _)| *first <= start)
                            .map(|(_, last)| start.min(*last))
                    }),
                };
                if let Some(then) = then.map(key)
                    && best[*other].is_none_or(|best| then > best)
                {
                    best[*other] = Some(then);
                    queue.push((then, *other));
                }
            }
        }
        None
    }
}

const fn other(direction: Direction) -> Direction {
    match direction {
        Direction::DepartAfter => Direction::ArriveBy,
        Direction::ArriveBy => Direction::DepartAfter,
    }
}

fn minutes(link: &FixedLink) -> u32 {
    u32::try_from(link.minutes).unwrap_or(0)
}

/// The first and last start of each time `link` runs, on `date` and the day
/// after.
fn hours(link: &FixedLink, date: Day) -> Hours {
    let sorted = |direction| {
        let mut turns = turns(link, date, direction);
        turns.sort_unstable();
        turns.dedup();
        turns
    };
    let mut lasts = sorted(Direction::ArriveBy).into_iter();
    sorted(Direction::DepartAfter)
        .into_iter()
        .map(|first| (first, lasts.next().unwrap_or(u32::MAX)))
        .collect()
}

/// The least minutes between stops, whatever the time: by link, and once
/// [`Self::add_trains`] ran, by train.
struct Graph<'a> {
    /// A TIPLOC, or a CRS for the change between its TIPLOCs.
    ids: FxMap<(bool, &'a str), usize>,
    by_code: DenseMap,
    /// `(from, to)` to minutes.
    edges: FxMap<(usize, usize), u32>,
}

impl<'a> Graph<'a> {
    fn new(options: &BeatsWalkOptions<'a>) -> Self {
        let mut graph = Self {
            ids: FxMap::default(),
            by_code: DenseMap::default(),
            edges: FxMap::default(),
        };
        let interchange = options.interchange;
        for (crs, tiplocs) in &interchange.crs_to_tiplocs {
            let station = graph.id(true, crs);
            for tiploc in tiplocs {
                let stop = graph.id(false, normalize_tiploc(tiploc));
                graph.edge(stop, station, 0);
                graph.edge(station, stop, 0);
            }
            for link in links_in_lookup_order(interchange, crs) {
                if restrictions::allows_link(options.restrictions, link) {
                    let to = graph.id(true, &link.to_crs);
                    graph.edge(station, to, minutes(link));
                }
            }
        }
        // A member of a station group is reached by the group's own code.
        for (member, group) in &interchange.station_of_crs {
            let (member, group) = (graph.id(true, member), graph.id(true, group));
            graph.edge(member, group, 0);
            graph.edge(group, member, 0);
        }
        graph
    }

    /// `None` once `stop` says so.
    fn add_trains(
        &mut self,
        options: &BeatsWalkOptions<'a>,
        stop: impl Fn() -> bool,
    ) -> Option<()> {
        for (read, connection) in trains(options).enumerate() {
            if read % STOP_EVERY == 0 && stop() {
                return None;
            }
            let from = self.stop_of(connection.from_tiploc);
            let to = self.stop_of(connection.to_tiploc);
            let takes = connection
                .arrival_min
                .saturating_sub(connection.departure_min);
            self.edge(from, to, takes);
        }
        Some(())
    }

    fn id(&mut self, station: bool, name: &'a str) -> usize {
        let next = self.ids.len();
        *self.ids.entry((station, name)).or_insert(next)
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "far fewer than u32::MAX stops"
    )]
    fn stop_of(&mut self, code: schedule_query::StopCode) -> usize {
        if let Some(id) = self.by_code.get(code.index()) {
            return id as usize;
        }
        let id = self.id(false, code.normalized().as_str());
        self.by_code.set(code.index(), id as u32);
        id
    }

    fn edge(&mut self, from: usize, to: usize, minutes: u32) {
        let least = self.edges.entry((from, to)).or_insert(minutes);
        *least = minutes.min(*least);
    }

    /// The least minutes from `tiplocs` to each stop, or from each stop to
    /// `tiplocs` ([`Direction::ArriveBy`]).
    fn quickest(&mut self, tiplocs: &'a [String], direction: Direction) -> Away {
        let ends: Vec<usize> = tiplocs
            .iter()
            .map(|tiploc| self.id(false, normalize_tiploc(tiploc)))
            .collect();
        let mut next = vec![Vec::new(); self.ids.len()];
        for (&(from, to), &minutes) in &self.edges {
            match direction {
                Direction::DepartAfter => next[from].push((to, minutes)),
                Direction::ArriveBy => next[to].push((from, minutes)),
            }
        }
        let mut best = vec![None; self.ids.len()];
        let mut queue: Queue = ends.into_iter().map(|stop| (Reverse(0), stop)).collect();
        while let Some((Reverse(away), stop)) = queue.pop() {
            if best[stop].is_some() {
                continue;
            }
            best[stop] = Some(away);
            for &(other, minutes) in &next[stop] {
                if best[other].is_none() {
                    queue.push((Reverse(away + minutes), other));
                }
            }
        }
        Away(best)
    }
}

/// The least minutes to each stop, by its id in the [`Graph`].
struct Away(Vec<Option<u32>>);

impl Away {
    /// `None` for a stop out of reach, or first met since.
    fn minutes(&self, stop: usize) -> Option<u32> {
        self.0.get(stop).copied().flatten()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use schedule_query::OperatorId;

    /// `(from, to, minutes, first start, last start)`; every CRS is its own
    /// TIPLOC.
    fn interchange(links: &[(&str, &str, i32, &str, &str)]) -> InterchangeData {
        let mut data = InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        };
        for (from, to, minutes, first, last) in links {
            for crs in [from, to] {
                data.tiploc_to_crs
                    .insert((*crs).to_string(), (*crs).to_string());
                data.crs_to_tiplocs
                    .insert((*crs).to_string(), vec![(*crs).to_string()]);
            }
            data.fixed_links_from_crs
                .entry((*from).to_string())
                .or_default()
                .push(FixedLink {
                    only_without: OperatorId::UNKNOWN,
                    operator: OperatorId::UNKNOWN,
                    mode: "TUBE".to_string(),
                    to_crs: (*to).to_string(),
                    minutes: *minutes,
                    valid_from: (*first).to_string(),
                    valid_to: (*last).to_string(),
                    days_mask: "1111111".to_string(),
                });
        }
        data
    }

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 9, 23).unwrap()
    }

    fn train(from: &str, to: &str, departs: u32, arrives: u32) -> Connection {
        Connection {
            operator: OperatorId::UNKNOWN,
            uid: "T".into(),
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

    /// Where to search next past a walk from AAA to ZZZ found at a time.
    fn beats(
        links: &[(&str, &str, i32, &str, &str)],
        trains: &[Connection],
        direction: Direction,
    ) -> impl Fn(u32) -> Option<u32> {
        let interchange = interchange(links);
        let (from, to) = (["AAA".to_string()], ["ZZZ".to_string()]);
        let options = BeatsWalkOptions {
            connections: trains,
            overlay: None,
            interchange: &interchange,
            restrictions: None,
            from_tiplocs: &from,
            to_tiplocs: &to,
            date: date(),
            direction,
        };
        let known = BeatsWalk::new(&options, || false).unwrap();
        move |at| known.next(at, 0, || false)
    }

    #[test]
    fn a_link_next_starts_now_or_when_it_opens() {
        let data = interchange(&[("AAA", "BBB", 10, "0600", "2200")]);
        let link = &data.fixed_links_from_crs["AAA"][0];
        for (at, start) in [
            (0, Some(360)),
            (360, Some(360)),
            (1320, Some(1320)),
            (1321, Some(1800)),
            (2761, None),
        ] {
            assert_eq!(next_start(link, date().into(), at), start, "{at}");
        }
        assert_eq!(*hours(link, date().into()), [(360, 1320), (1800, 2760)]);
    }

    #[test]
    fn only_a_train_that_could_beat_the_walk_is_searched_for() {
        const ALWAYS: (&str, &str) = ("0000", "2359");
        let links = [
            ("AAA", "ZZZ", 40, ALWAYS.0, ALWAYS.1),
            ("AAA", "BBB", 5, ALWAYS.0, ALWAYS.1),
        ];
        let day = [
            // Slower than the walk, away from it, and 15 minutes from door
            // to door.
            train("AAA", "ZZZ", 500, 560),
            train("AAA", "FAR", 520, 525),
            train("BBB", "ZZZ", 605, 615),
        ];
        let after = beats(&links, &day, Direction::DepartAfter);
        // Leaving at 575 the walk is there with the train, at 615.
        assert_eq!(after(300), Some(576));
        assert_eq!(after(595), Some(600));
        assert_eq!(after(596), None);
        let by = beats(&links, &day, Direction::ArriveBy);
        // To be there by 640 the walk leaves with the train's traveller.
        assert_eq!(by(900), Some(639));
        assert_eq!(by(620), Some(615));
        assert_eq!(by(619), None);
    }

    #[test]
    fn a_walk_that_has_to_wait_is_beaten_sooner() {
        // Not before 06:00, and not after 22:00.
        let links = [("AAA", "ZZZ", 40, "0600", "2200")];
        let day = [
            train("AAA", "ZZZ", 310, 380),
            train("AAA", "ZZZ", 1330, 1400),
        ];
        let after = beats(&links, &day, Direction::DepartAfter);
        assert_eq!(after(0), Some(5));
        assert_eq!(after(311), Some(1321));
        // Two minutes on, the walk is there eight hours later.
        assert_eq!(after(1319), Some(1321));
        assert_eq!(after(1331), None);
        let by = beats(&links, &day, Direction::ArriveBy);
        assert_eq!(by(1500), Some(1495));
        assert_eq!(by(1399), Some(399));
        assert_eq!(by(401), Some(399));
        assert_eq!(by(380), None);
    }
}
