//! Searches that skip the trains they have no use for (DS-1238).
//!
//! A RAPTOR search reads every train of the hours it covers once per round,
//! and most of them run where no wanted journey goes. Inside [`trimmed`] a
//! search first drops each connection that is not both
//!
//! - reachable: some chain of trains, changes and links from the origin,
//!   setting off no sooner than asked, is in time for it; and
//! - useful: some such chain from it is at the destination in time.
//!
//! "In time" is the best arrival so far (arrive-by: the best departure), which
//! only a better one adds to, or what the caller says is the [`worst`] it
//! wants. Later rounds drop more as that gets nearer.
//!
//! **The answer is the same.** Both tests ask for less than the search does: a
//! link is as quick as its quickest row and runs at any hour, any number of
//! them can follow each other, and avoided stations, operators, waypoints, vias
//! and the time to change from a bus count for nothing. So what is dropped is
//! on no journey the search could answer with. What is kept stays in the
//! timetable's order, which is what decides ties, and a kept train keeps every
//! connection between where it can be boarded and where it can be of use.
//!
//! **It is asked for per call**, not per search: the scope is this thread's, and
//! a search runs on the thread that calls it. So the searches' own options are
//! as they were, and trimmed searches can run beside full ones on other
//! threads. What is read of the links and stations is kept for the scope, as a
//! page of departures searches the same ones dozens of times.

use std::cell::{OnceCell, RefCell};
use std::rc::Rc;

use schedule_query::{
    ChangeTime, Connection, InterchangeData, StopCode, TripCode, minimum_change_time,
    normalize_tiploc, sibling_tiplocs,
};

use crate::dense::{FxMap, StopLink};
use crate::overlay::{ConnectionOverlay, connections_from};
use crate::restrictions::{self, Restrictions};

/// Later than any time of a search, with room to add to it.
const NO_END: u32 = u32::MAX / 2;

/// What a scope keeps: facts of one [`InterchangeData`].
#[derive(Default)]
struct Known {
    links: OnceCell<Links>,
    /// By [`StopCode`].
    stops: RefCell<Vec<Option<Rc<Stop>>>>,
}

/// Links by the stop at one end: the other, and the fewest minutes.
type Ends = FxMap<usize, Vec<(usize, u32)>>;

struct Links {
    into: Ends,
    out: Ends,
}

struct Stop {
    /// `None` where no change is allowed.
    change: Option<u32>,
    /// The others a change can be made to on foot within the station.
    siblings: Vec<usize>,
}

#[derive(Clone)]
struct Scope {
    /// Where the scope's interchange data is. [`trimmed`] borrows it for as
    /// long as the scope lasts, so nothing else can be there.
    interchange: usize,
    known: Rc<Known>,
    worst: Option<u32>,
}

thread_local! {
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

/// Runs `run` with `scope` as this thread's, and puts the one before back,
/// after a panic too.
fn within<T>(scope: Option<Scope>, run: impl FnOnce() -> T) -> T {
    struct Back(Option<Scope>);
    impl Drop for Back {
        fn drop(&mut self) {
            SCOPE.set(self.0.take());
        }
    }
    let _back = Back(SCOPE.replace(scope));
    run()
}

/// Every RAPTOR search on `interchange` that `run` makes on this thread skips
/// the trains it has no use for. See the module doc.
pub fn trimmed<T>(interchange: &InterchangeData, run: impl FnOnce() -> T) -> T {
    let scope = Scope {
        interchange: std::ptr::from_ref(interchange).addr(),
        known: Rc::default(),
        worst: None,
    };
    within(Some(scope), run)
}

/// In `run`, no journey arriving after `worst` is wanted (from the search for
/// the latest departures: leaving before it), so a [`trimmed`] search need not
/// find it. `None` for any.
pub fn worst<T>(worst: Option<u32>, run: impl FnOnce() -> T) -> T {
    match SCOPE.with_borrow(Clone::clone) {
        None => run(),
        Some(scope) => within(Some(Scope { worst, ..scope }), run),
    }
}

fn stop_index(tiploc: &str) -> usize {
    StopCode::new(normalize_tiploc(tiploc)).index()
}

impl Links {
    fn read(interchange: &InterchangeData) -> Self {
        let mut stops_of: FxMap<&str, Vec<usize>> = FxMap::default();
        for (tiploc, crs) in &interchange.tiploc_to_crs {
            stops_of.entry(crs).or_default().push(stop_index(tiploc));
        }
        let mut far: FxMap<&str, Vec<usize>> = FxMap::default();
        let (mut into, mut out) = (Ends::default(), Ends::default());
        for (crs, from) in &stops_of {
            let mut ends: Vec<(usize, u32)> = Vec::new();
            for StopLink { link, to } in StopLink::of(interchange, crs) {
                let minutes = link.minutes.max(0).unsigned_abs();
                let to = far
                    .entry(link.to_crs.as_str())
                    .or_insert_with(|| to.iter().map(|tiploc| stop_index(tiploc)).collect());
                ends.extend(to.iter().map(|&to| (to, minutes)));
            }
            // The fewest minutes come first.
            ends.sort_unstable();
            ends.dedup_by_key(|(to, _)| *to);
            for &from in from {
                for &(to, minutes) in &ends {
                    into.entry(to).or_default().push((from, minutes));
                }
                out.insert(from, ends.clone());
            }
        }
        Self { into, out }
    }
}

/// Which way times spread over links.
#[derive(Clone, Copy)]
enum Way {
    /// From the destination: how late a stop can still be left.
    Back,
    /// From the origin: how soon a stop can be reached.
    Ahead,
}

/// Finds the connections of use, for one search.
struct Trimmer<'a> {
    interchange: &'a InterchangeData,
    known: Rc<Known>,
    /// The traveller's extra minutes at every change.
    extra: u32,
    /// Whether the search has waypoints or vias: it can then change trains at a
    /// stop that allows no change, and needs no time to.
    staged: bool,
    /// By stop, 0 for never. Back: the latest time to be there, plus one.
    /// Ahead: [`NO_END`] less the earliest. More is better either way.
    at: Vec<u32>,
    /// By train, whether a part of it already taken is of use.
    aboard: Vec<bool>,
    queue: Vec<(usize, u32)>,
}

impl<'a> Trimmer<'a> {
    /// `None` outside a scope for `interchange`.
    fn new(
        interchange: &'a InterchangeData,
        restrictions: Option<&Restrictions>,
        staged: bool,
    ) -> Option<Self> {
        let known = SCOPE.with_borrow(|scope| {
            scope
                .as_ref()
                .filter(|scope| scope.interchange == std::ptr::from_ref(interchange).addr())
                .map(|scope| Rc::clone(&scope.known))
        })?;
        Some(Self {
            interchange,
            known,
            extra: restrictions::change_extra(restrictions),
            staged,
            at: Vec::new(),
            aboard: Vec::new(),
            queue: Vec::new(),
        })
    }

    fn stop(&self, code: StopCode) -> Rc<Stop> {
        let mut stops = self.known.stops.borrow_mut();
        let index = code.index();
        if index >= stops.len() {
            stops.resize_with(StopCode::count().max(index + 1), || None);
        }
        let stop = stops[index].get_or_insert_with(|| {
            Rc::new(Stop {
                change: match minimum_change_time(self.interchange, code.as_str()) {
                    ChangeTime::Finite(minutes) => Some(minutes),
                    ChangeTime::NoInterchange => None,
                },
                siblings: sibling_tiplocs(self.interchange, code.as_str())
                    .into_iter()
                    .map(stop_index)
                    .collect(),
            })
        });
        Rc::clone(stop)
    }

    /// The least time a change at `stop` takes, `None` where none is possible.
    fn change(&self, stop: &Stop) -> Option<u32> {
        match stop.change {
            Some(minutes) => Some(minutes + self.extra),
            None => self.staged.then_some(0),
        }
    }

    /// The most a search counts a journey as leaving before its first train: the
    /// time to change, where that leaves from a stop beside `from`'s own.
    fn origin_slack(&self, from: &[String]) -> u32 {
        let own: Vec<usize> = from.iter().map(|tiploc| stop_index(tiploc)).collect();
        from.iter()
            .flat_map(|tiploc| sibling_tiplocs(self.interchange, tiploc))
            .filter(|beside| !own.contains(&stop_index(beside)))
            .filter_map(|beside| {
                let stop = self.stop(StopCode::new(normalize_tiploc(beside)));
                self.change(&stop)
            })
            .map(|change| change + self.interchange.modal_change.minutes)
            .max()
            .unwrap_or(0)
    }

    fn reset(&mut self) {
        self.at.clear();
        self.at.resize(StopCode::count(), 0);
        self.aboard.clear();
        self.aboard.resize(TripCode::count(), false);
    }

    fn at(&self, stop: usize) -> u32 {
        self.at.get(stop).copied().unwrap_or(0)
    }

    fn is_aboard(&self, train: TripCode) -> bool {
        self.aboard.get(train.index()).copied().unwrap_or(false)
    }

    fn board(&mut self, train: TripCode) {
        let index = train.index();
        if index >= self.aboard.len() {
            self.aboard.resize(index + 1, false);
        }
        self.aboard[index] = true;
    }

    /// Being at `stop` at `value` is of use, and so is being wherever a link
    /// leads to it from (`Way::Ahead`: from it to).
    fn spread(&mut self, stop: usize, value: u32, way: Way) {
        if self.at(stop) >= value {
            return;
        }
        let known = Rc::clone(&self.known);
        let links = known.links.get_or_init(|| Links::read(self.interchange));
        let ends = match way {
            Way::Back => &links.into,
            Way::Ahead => &links.out,
        };
        self.queue.push((stop, value));
        while let Some((stop, value)) = self.queue.pop() {
            if self.at(stop) >= value {
                continue;
            }
            if stop >= self.at.len() {
                self.at.resize(stop + 1, 0);
            }
            self.at[stop] = value;
            for &(other, minutes) in ends.get(&stop).into_iter().flatten() {
                if value > minutes && self.at(other) < value - minutes {
                    self.queue.push((other, value - minutes));
                }
            }
        }
    }

    /// [`Self::spread`] from `index` and the stops beside it.
    fn spread_station(&mut self, index: usize, stop: &Stop, value: u32, way: Way) {
        self.spread(index, value, way);
        for &beside in &stop.siblings {
            self.spread(beside, value, way);
        }
    }

    /// Those of `list` from which `to` can still be reached by `by`.
    fn useful(&mut self, list: &[&'a Connection], to: &[String], by: u32) -> Vec<&'a Connection> {
        if out_of_order(list) {
            return list.to_vec();
        }
        self.reset();
        for tiploc in to {
            let code = StopCode::new(normalize_tiploc(tiploc));
            let stop = self.stop(code);
            self.spread_station(code.index(), &stop, by + 1, Way::Back);
        }
        let mut keep = vec![false; list.len()];
        let mut end = list.len();
        while end > 0 {
            let minute = list[end - 1].departure_min;
            let start = list[..end].partition_point(|c| c.departure_min < minute);
            // A change that takes no time can be to any train of the minute,
            // whichever is listed first.
            loop {
                let mut again = false;
                for index in (start..end).rev() {
                    let connection = list[index];
                    if keep[index] {
                        continue;
                    }
                    let to = connection.to_tiploc.normalized().index();
                    let gets_there = connection.can_alight && self.at(to) > connection.arrival_min;
                    if !gets_there && !self.is_aboard(connection.uid) {
                        continue;
                    }
                    keep[index] = true;
                    self.board(connection.uid);
                    if !connection.can_board {
                        continue;
                    }
                    let from = connection.from_tiploc.normalized();
                    let stop = self.stop(from);
                    let Some(change) = self.change(&stop) else {
                        continue;
                    };
                    if let Some(ready) = minute.checked_sub(change) {
                        again |= change == 0;
                        self.spread_station(from.index(), &stop, ready + 1, Way::Back);
                    }
                }
                if !again {
                    break;
                }
            }
            end = start;
        }
        kept(list, &keep)
    }

    /// Those of `list` that can be reached from `from`, left at `since` or later.
    fn reachable(
        &mut self,
        list: &[&'a Connection],
        from: &[String],
        since: u32,
    ) -> Vec<&'a Connection> {
        if out_of_order(list) {
            return list.to_vec();
        }
        self.reset();
        let origin: Vec<usize> = from.iter().map(|tiploc| stop_index(tiploc)).collect();
        for &stop in &origin {
            self.spread(stop, NO_END - since, Way::Ahead);
        }
        let mut keep = vec![false; list.len()];
        let mut start = 0;
        while start < list.len() {
            let minute = list[start].departure_min;
            let end = start + list[start..].partition_point(|c| c.departure_min <= minute);
            // As in `useful`, for a train that arrives as it leaves.
            loop {
                let mut again = false;
                for index in start..end {
                    let connection = list[index];
                    if keep[index]
                        || !self.is_aboard(connection.uid)
                            && !self.can_be_boarded(connection, &origin, since)
                    {
                        continue;
                    }
                    keep[index] = true;
                    self.board(connection.uid);
                    if !connection.can_alight {
                        continue;
                    }
                    let to = connection.to_tiploc.normalized();
                    let stop = self.stop(to);
                    again |= connection.arrival_min == minute;
                    let value = NO_END - connection.arrival_min;
                    self.spread_station(to.index(), &stop, value, Way::Ahead);
                }
                if !again {
                    break;
                }
            }
            start = end;
        }
        kept(list, &keep)
    }

    fn can_be_boarded(&self, connection: &Connection, origin: &[usize], since: u32) -> bool {
        if !connection.can_board {
            return false;
        }
        let from = connection.from_tiploc.normalized();
        let minute = connection.departure_min;
        // No time to change is needed at the origin.
        if minute >= since && origin.contains(&from.index()) {
            return true;
        }
        let stop = self.stop(from);
        let soonest = stop
            .siblings
            .iter()
            .map(|&beside| self.at(beside))
            .fold(self.at(from.index()), u32::max);
        soonest > 0
            && self
                .change(&stop)
                .is_some_and(|change| NO_END - soonest + change <= minute)
    }
}

/// Whether a connection arrives before it leaves (bad data): the one pass the
/// trimmer makes in order of departure would then miss trains.
fn out_of_order(list: &[&Connection]) -> bool {
    list.iter().any(|c| c.arrival_min < c.departure_min)
}

fn kept<'a>(list: &[&'a Connection], keep: &[bool]) -> Vec<&'a Connection> {
    list.iter()
        .zip(keep)
        .filter_map(|(connection, keep)| keep.then_some(*connection))
        .collect()
}

/// The scope's [`worst`].
fn asked_worst() -> Option<u32> {
    SCOPE.with_borrow(|scope| scope.as_ref().and_then(|scope| scope.worst))
}

/// The connections of a leave-after search, round by round.
pub(crate) struct LeaveAfter<'a> {
    trimmer: Trimmer<'a>,
    worst: u32,
    /// The latest arrival `list` was trimmed for, `None` before the first round.
    by: Option<u32>,
    list: Vec<&'a Connection>,
}

impl<'a> LeaveAfter<'a> {
    /// `None` outside a scope for `interchange`: the search reads every train.
    pub(crate) fn new(
        interchange: &'a InterchangeData,
        restrictions: Option<&Restrictions>,
        staged: bool,
    ) -> Option<Self> {
        Some(Self {
            trimmer: Trimmer::new(interchange, restrictions, staged)?,
            worst: asked_worst().unwrap_or(NO_END).min(NO_END),
            by: None,
            list: Vec::new(),
        })
    }

    /// The connections of `base` (with `overlay`) a round needs that sweeps from
    /// `start` and wants arrivals before `cutoff` only. A round's `start` is no
    /// sooner than the last's, and its `cutoff` no later.
    pub(crate) fn round(
        &mut self,
        (base, overlay): (&'a [Connection], Option<&'a ConnectionOverlay>),
        (from, to): (&[String], &[String]),
        start: u32,
        cutoff: u32,
    ) -> &[&'a Connection] {
        let by = cutoff.saturating_sub(1).min(self.worst);
        if self.by != Some(by) {
            if self.by.is_none() {
                self.list = connections_from(base, overlay, start)
                    .take_while(|connection| connection.departure_min <= by)
                    .collect();
                self.list = self.trimmer.useful(&self.list, to, by);
                self.list = self.trimmer.reachable(&self.list, from, start);
            } else {
                let first = self.list.partition_point(|c| c.departure_min < start);
                let end = self.list.partition_point(|c| c.departure_min <= by);
                self.list = self
                    .trimmer
                    .useful(&self.list[first..end.max(first)], to, by);
            }
            self.by = Some(by);
        }
        &self.list[self.list.partition_point(|c| c.departure_min < start)..]
    }
}

/// The connections of a search for the latest departures, round by round.
pub(crate) struct LatestDepartures<'a> {
    trimmer: Trimmer<'a>,
    /// Leaving before it is of no use.
    worst: u32,
    /// The earliest departure the list was trimmed for, `None` before the first
    /// round.
    since: Option<u32>,
}

impl<'a> LatestDepartures<'a> {
    /// As [`LeaveAfter::new`].
    pub(crate) fn new(
        interchange: &'a InterchangeData,
        restrictions: Option<&Restrictions>,
        staged: bool,
        from: &[String],
    ) -> Option<Self> {
        let trimmer = Trimmer::new(interchange, restrictions, staged)?;
        let worst =
            asked_worst().map_or(0, |worst| worst.saturating_sub(trimmer.origin_slack(from)));
        Some(Self {
            trimmer,
            worst,
            since: None,
        })
    }

    /// Trims `list` (already up to `deadline`) for a round that wants departures
    /// after `best` only.
    pub(crate) fn round(
        &mut self,
        list: &mut Vec<&'a Connection>,
        (from, to): (&[String], &[String]),
        best: Option<u32>,
        deadline: u32,
    ) {
        let since = best.map_or(0, |best| best + 1).max(self.worst);
        if self.since == Some(since) {
            return;
        }
        let first = list.partition_point(|c| c.departure_min < since);
        *list = self.trimmer.reachable(&list[first..], from, since);
        if self.since.is_none() {
            *list = self.trimmer.useful(list, to, deadline);
        }
        self.since = Some(since);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(uid: &str, from: &str, to: &str, departs: u32, arrives: u32) -> Connection {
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

    /// The trains a leave-after search from A to C at 09:00 reads, in a scope.
    fn read(interchange: &InterchangeData, day: &[Connection], cutoff: u32) -> Vec<String> {
        let ends = (&["TRIMA".to_string()][..], &["TRIMC".to_string()][..]);
        let mut trim = LeaveAfter::new(interchange, None, false).expect("a scope");
        trim.round((day, None), ends, 540, cutoff)
            .iter()
            .map(|connection| connection.uid.as_str().to_string())
            .collect()
    }

    fn day() -> Vec<Connection> {
        vec![
            conn("TRIMUNREACHED", "TRIMX", "TRIMB", 541, 545),
            conn("TRIMONE", "TRIMA", "TRIMB", 550, 560),
            conn("TRIMASTRAY", "TRIMA", "TRIMX", 551, 561),
            conn("TRIMTIGHT", "TRIMB", "TRIMC", 564, 570),
            conn("TRIMTWO", "TRIMB", "TRIMC", 565, 580),
            conn("TRIMLATE", "TRIMB", "TRIMC", 575, 600),
        ]
    }

    #[test]
    fn only_trains_on_the_way_and_in_time_are_read() {
        // Five minutes to change, as with none known.
        let interchange = InterchangeData::default();
        trimmed(&interchange, || {
            let on_the_way = ["TRIMONE", "TRIMTWO", "TRIMLATE"];
            assert_eq!(read(&interchange, &day(), u32::MAX), on_the_way);
            assert_eq!(read(&interchange, &day(), 600), on_the_way[..2]);
            worst(Some(580), || {
                assert_eq!(read(&interchange, &day(), u32::MAX), on_the_way[..2]);
            });
            // The scope's own again.
            assert_eq!(read(&interchange, &day(), u32::MAX), on_the_way);
        });
    }

    #[test]
    fn a_train_that_arrives_before_it_leaves_stops_the_trimming() {
        let mut day = day();
        day[2].arrival_min = 540;
        let interchange = InterchangeData::default();
        let read = trimmed(&interchange, || read(&interchange, &day, u32::MAX));
        assert_eq!(read.len(), day.len());
    }

    #[test]
    fn a_scope_is_for_its_own_interchange_data_and_ends_after_a_panic() {
        let (one, other) = (InterchangeData::default(), InterchangeData::default());
        let trims = |data| LeaveAfter::new(data, None, false).is_some();
        assert!(!trims(&one));
        trimmed(&one, || assert!(trims(&one) && !trims(&other)));
        let panicked = std::panic::catch_unwind(|| {
            trimmed(&InterchangeData::default(), || {
                worst(Some(1), || panic!("a search failed"));
            });
        });
        assert!(panicked.is_err());
        assert!(SCOPE.with_borrow(Option::is_none));
    }
}
