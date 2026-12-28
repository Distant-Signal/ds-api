//! The next few sensible departures (`/Trips/plan?results=departures`,
//! DS-1068): a caller's Pareto search (arrival against changes, or its
//! arrive-by mirror) repeated past each departure it finds, until enough
//! journeys are known.
//!
//! A search from minute `t` answers "leaving at `t` or later, the earliest
//! arrival for each number of changes". Repeating it from a minute after the
//! first of those leaves (arrive-by: a minute before the last of them
//! arrives) visits every minute at which that answer can change, so the
//! union holds a journey for every trade-off of departure, arrival and
//! changes. Then, of the union and the caller's direct trains:
//!
//! 1. The same trains arriving at the same time are one journey: the one
//!    with fewest walks and links, then the latest start.
//! 2. A journey is dropped when another leaves as late, arrives as early and
//!    has as few changes. A direct train never is: a stopping train that a
//!    faster one overtakes may be the one a ticket is for.
//! 3. A journey is dropped when it leaves at most [`ALIKE_MINUTES`] after
//!    another, arrives no earlier and has as many changes. A direct train
//!    never is.
//!
//! **What is served has no gaps.** A search also finds journeys that leave
//! long after its own first one, with others still to be found in between.
//! So a journey is served only once the searches have passed its departure,
//! and [`Departures::next`] is the first minute they have not passed: asking
//! again from there carries straight on. That also settles ties. Of two
//! journeys arriving together a search may return the one that leaves
//! first; the search past it finds the other, which then replaces it.
//!
//! **Links have hours.** A walk or a Tube ride from the origin can start only
//! while it runs, so a later search can find one an earlier search could not.
//! The searches therefore also stop at each of
//! [`DeparturesOptions::link_times`], and an empty answer is the end only
//! when none is left. A link further on that opens while a journey is under
//! way is not waited for, by this or any search: a journey can be missed
//! where an earlier way to that link's start gets there before it opens.
//!
//! **A walk** (a journey with no train) can start at any time it runs. The
//! one nearest the time asked for is served, once, besides the `count`
//! journeys with a train: every page finds it again, and must still get
//! further than the last. While the searches find
//! one they go on at most [`WALK_STEP_MINUTES`] at a time: it hides every
//! train it beats at that time, and one of those may beat it later.
//!
//! **Each search is told how far to look.** Its answer has a journey with the
//! fewest changes any later one can have, so once the next search finds one
//! with as few, nothing that arrives later (arrive-by: leaves earlier) is
//! worth finding. [`departures`] passes that limit on, and searches again
//! without one if it was guessed too near.
//!
//! The searches stop when `count` journeys with a train are known, when nothing is left,
//! or at the caller's limits ([`DeparturesOptions`]), which leave
//! [`Departures::cut_short`] set and `next` where they stopped.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::Instant;

use crate::options::Direction;

/// How soon after another a journey with as many changes that arrives no
/// earlier is too alike to serve.
pub const ALIKE_MINUTES: u32 = 5;

/// The furthest to search on from a time a walk is found at. A train stepped
/// over would save less than this on it.
pub const WALK_STEP_MINUTES: u32 = 5;

/// The most searches that find a walk, besides
/// [`DeparturesOptions::max_searches`]: a day's worth. Each is short, as it
/// ends once the walk would have arrived.
const MAX_WALK_SEARCHES: usize = 300;

/// How much later (arrive-by: earlier) than the last journey with the fewest
/// changes the next is guessed to be, for the limit a search is given.
const NEXT_WITHIN_MINUTES: u32 = 180;

/// One journey as [`departures`] compares it.
#[derive(Debug, Clone)]
pub struct Candidate<J> {
    pub journey: J,
    /// The latest the traveller can set off and still make its first train.
    /// `None` with no train: a walk can start at any time.
    pub start: Option<u32>,
    pub arrival: u32,
    /// Minutes from the start searched to `arrival`: how long a walk takes.
    pub takes: u32,
    pub changes: u32,
    /// Its trains, in order: what makes two journeys the same.
    pub rides: Vec<String>,
    /// Walks and links between them.
    pub transfers: usize,
}

impl<J> Candidate<J> {
    /// One train from end to end, with no walk.
    fn direct(&self) -> bool {
        self.rides.len() == 1 && self.transfers == 0
    }

    /// When it leaves: a walk, when the search it is from set off.
    fn leaves(&self) -> u32 {
        self.start.unwrap_or(self.arrival - self.takes)
    }

    /// The minute the searches step past, `None` for a walk.
    fn position(&self, direction: Direction) -> Option<u32> {
        match direction {
            Direction::DepartAfter => self.start,
            Direction::ArriveBy => self.start.map(|_| self.arrival),
        }
    }

    fn covers(&self, other: &Self) -> bool {
        self.leaves() >= other.leaves()
            && self.arrival <= other.arrival
            && self.changes <= other.changes
    }
}

/// How far [`departures`] goes.
#[derive(Debug, Clone, Copy)]
pub struct DeparturesOptions<'a> {
    pub direction: Direction,
    /// The first search's time: leave after, or arrive by.
    pub bound: u32,
    /// Journeys with a train wanted. A walk comes on top, and a few more are served when several share the last
    /// one's minute, as the next page starts a minute on.
    pub count: usize,
    /// Searches at most, the first included. Those that find a walk have a
    /// limit of their own ([`MAX_WALK_SEARCHES`]).
    pub max_searches: usize,
    /// No search but the first starts after this.
    pub deadline: Option<Instant>,
    /// When a link that can start (arrive-by: end) a journey begins (stops)
    /// running, as the time to search at ([`crate::link_times`]), ascending.
    pub link_times: &'a [u32],
    /// No search goes past this once a journey is known.
    pub until: Option<u32>,
}

/// Whether `a` is further on than `b`.
fn past(direction: Direction, a: u32, b: u32) -> bool {
    match direction {
        Direction::DepartAfter => a > b,
        Direction::ArriveBy => a < b,
    }
}

/// Where a search may stop looking, and what makes its answer whole all the
/// same: a journey with at most `changes` on the near side of `at`.
#[derive(Debug, Clone, Copy)]
struct Limit {
    at: u32,
    changes: u32,
}

impl Limit {
    /// For the search at `next`, after the one that found `found`.
    fn new<J>(
        direction: Direction,
        next: u32,
        found: &[Candidate<J>],
        pool: &[Candidate<J>],
    ) -> Option<Self> {
        let fewest = found.iter().min_by_key(|c| c.changes)?;
        let changes = fewest.changes;
        let known = pool
            .iter()
            .filter(|c| c.changes <= changes && c.start.is_some());
        let at = match direction {
            Direction::DepartAfter if fewest.start.is_none() => next + fewest.takes,
            Direction::DepartAfter => known
                .filter(|c| c.leaves() >= next)
                .map(|c| c.arrival)
                .min()
                .unwrap_or(fewest.arrival.max(next) + NEXT_WITHIN_MINUTES),
            Direction::ArriveBy if fewest.start.is_none() => next.saturating_sub(fewest.takes),
            Direction::ArriveBy => known
                .filter(|c| c.arrival <= next)
                .map(Candidate::leaves)
                .max()
                .unwrap_or(
                    fewest
                        .leaves()
                        .min(next)
                        .saturating_sub(NEXT_WITHIN_MINUTES),
                ),
        };
        Some(Self { at, changes })
    }

    fn holds<J>(self, direction: Direction, found: &[Candidate<J>]) -> bool {
        found.iter().any(|c| {
            let end = match direction {
                Direction::DepartAfter => c.arrival,
                Direction::ArriveBy => c.leaves(),
            };
            c.changes <= self.changes && !past(direction, end, self.at)
        })
    }
}

/// [`departures`]' answer.
#[derive(Debug, Clone)]
pub struct Departures<J> {
    /// By departure, then arrival. A walk with no train comes first
    /// (arrive-by: last).
    pub journeys: Vec<Candidate<J>>,
    /// The time to ask for the page after this one with, in the same
    /// direction. `None` when nothing is left.
    pub next: Option<u32>,
    /// The searches stopped at a limit before `count` journeys were known.
    pub cut_short: bool,
    pub searches: usize,
}

/// See the module doc. `direct` is every direct train from the bound on
/// (arrive-by: up to it). `search(t, limit)` is the Pareto search at `t`; an
/// empty answer means nothing leaves (arrives) from there on by any link
/// running at `t`. With a `limit` it may leave out journeys with a train that
/// leaves at or after it (arrive-by: before it).
///
/// # Errors
///
/// Whatever `search` returns, at once.
pub fn departures<J: Clone, E>(
    options: &DeparturesOptions<'_>,
    direct: Vec<Candidate<J>>,
    mut search: impl FnMut(u32, Option<u32>) -> Result<Vec<Candidate<J>>, E>,
) -> Result<Departures<J>, E> {
    let direction = options.direction;
    let mut pool = direct;
    let mut bound = options.bound;
    let mut limit: Option<Limit> = None;
    let (mut searches, mut walks) = (0, 0);
    // The first minute not passed yet, `None` past the last journey.
    let (journeys, next, cut_short) = loop {
        let mut found = search(bound, limit.map(|limit| limit.at))?;
        searches += 1;
        if limit.is_some_and(|limit| !limit.holds(direction, &found)) {
            found = search(bound, None)?;
            searches += 1;
        }
        let on = step(direction, bound, &found);
        let link = next_link_time(direction, bound, options.link_times);
        let next = match (on, link) {
            (Some(on), Some(link)) if past(direction, link, on) => Some(on),
            (on, link) => link.or(on),
        };
        // A link that starts running can bring a journey with fewer changes.
        limit = match next {
            Some(next) if link != Some(next) => Limit::new(direction, next, &found, &pool),
            _ => None,
        };
        walks += usize::from(found.iter().any(|c| c.start.is_none()));
        pool.extend(found);
        let Some(next) = next else {
            break (served(&pool, direction, None), None, false);
        };
        let known = served(&pool, direction, Some(bound));
        if with_a_train(&known) >= options.count {
            break (known, Some(bound), false);
        }
        let known = served(&pool, direction, Some(next));
        let over = options
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
            || searches - walks >= options.max_searches.max(1)
            || walks >= MAX_WALK_SEARCHES
            || (with_a_train(&known) > 0
                && options
                    .until
                    .is_some_and(|until| past(direction, next, until)));
        if over {
            let cut_short = with_a_train(&known) < options.count;
            break (known, Some(next), cut_short);
        }
        bound = next;
    };
    let (journeys, next) = first_page(journeys, direction, options.count, next);
    Ok(Departures {
        journeys: in_order(journeys, direction),
        next,
        cut_short,
        searches,
    })
}

/// The first of `times` (ascending) past `bound`.
fn next_link_time(direction: Direction, bound: u32, times: &[u32]) -> Option<u32> {
    match direction {
        Direction::DepartAfter => times.get(times.partition_point(|at| *at <= bound)),
        Direction::ArriveBy => times[..times.partition_point(|at| *at < bound)].last(),
    }
    .copied()
}

/// Two answers for the same time on different timetables (`acrossMidnight`:
/// two service dates, on one clock) as one, by the same rules.
pub fn merge<J: Clone>(
    direction: Direction,
    count: usize,
    one: Departures<J>,
    other: Departures<J>,
) -> Departures<J> {
    // Past the nearer of the two, one of them has not been searched.
    let next = match (one.next, other.next) {
        (Some(a), Some(b)) => Some(match direction {
            Direction::DepartAfter => a.min(b),
            Direction::ArriveBy => a.max(b),
        }),
        (a, b) => a.or(b),
    };
    let pool: Vec<Candidate<J>> = one.journeys.into_iter().chain(other.journeys).collect();
    let known = served(&pool, direction, next);
    let cut_short = (one.cut_short || other.cut_short) && with_a_train(&known) < count;
    let (journeys, next) = first_page(known, direction, count, next);
    Departures {
        journeys: in_order(journeys, direction),
        next,
        cut_short,
        searches: one.searches + other.searches,
    }
}

/// Where a journey goes in [`Departures::journeys`]: by departure, a walk
/// with no train (no `start`) first (arrive-by: last).
#[must_use]
pub const fn list_position(direction: Direction, start: Option<u32>) -> u32 {
    match (start, direction) {
        (Some(start), _) => start,
        (None, Direction::DepartAfter) => 0,
        (None, Direction::ArriveBy) => u32::MAX,
    }
}

/// `journeys` as [`Departures::journeys`] lists them.
fn in_order<J>(mut journeys: Vec<Candidate<J>>, direction: Direction) -> Vec<Candidate<J>> {
    journeys.sort_by_key(|c| (list_position(direction, c.start), c.arrival, c.changes));
    journeys
}

/// The next search's time after `found` at `bound`: always further on.
fn step<J>(direction: Direction, bound: u32, found: &[Candidate<J>]) -> Option<u32> {
    let positions = found.iter().filter_map(|c| c.position(direction));
    let walk = found.iter().any(|c| c.start.is_none());
    match direction {
        Direction::DepartAfter => {
            let on = positions.min().map(|first| first.max(bound) + 1);
            let by_walk = walk.then_some(bound + WALK_STEP_MINUTES);
            on.into_iter().chain(by_walk).min()
        }
        Direction::ArriveBy => {
            let on = positions.max().map(|last| last.min(bound).checked_sub(1));
            let by_walk = walk.then(|| bound.checked_sub(WALK_STEP_MINUTES));
            on.into_iter().chain(by_walk).max().flatten()
        }
    }
}

/// Whether the searches have passed `c`: it is before `next` (arrive-by:
/// after it), or nothing is left.
fn passed<J>(c: &Candidate<J>, direction: Direction, next: Option<u32>) -> bool {
    match (c.position(direction), next) {
        (Some(at), Some(next)) => past(direction, next, at),
        _ => true,
    }
}

/// What to serve of `pool` once the searches are at `next`.
fn served<J: Clone>(
    pool: &[Candidate<J>],
    direction: Direction,
    next: Option<u32>,
) -> Vec<Candidate<J>> {
    reduce(pool, direction, next)
        .into_iter()
        .filter(|c| passed(c, direction, next))
        .cloned()
        .collect()
}

/// How many of `journeys` count: a walk doesn't.
fn with_a_train<J>(journeys: &[Candidate<J>]) -> usize {
    journeys.iter().filter(|c| c.start.is_some()).count()
}

/// The nearest `count` of `journeys` and any walk, with any that share the
/// last one's minute, and where the next page starts.
fn first_page<J>(
    mut journeys: Vec<Candidate<J>>,
    direction: Direction,
    count: usize,
    next: Option<u32>,
) -> (Vec<Candidate<J>>, Option<u32>) {
    let mut trains: Vec<u32> = journeys
        .iter()
        .filter_map(|c| c.position(direction))
        .collect();
    trains.sort_unstable();
    if direction == Direction::ArriveBy {
        trains.reverse();
    }
    let Some(last) = count
        .checked_sub(1)
        .and_then(|index| trains.get(index).copied())
    else {
        return (journeys, next);
    };
    let whole = journeys.len();
    journeys.retain(|c| {
        c.position(direction).is_none_or(|at| match direction {
            Direction::DepartAfter => at <= last,
            Direction::ArriveBy => at >= last,
        })
    });
    if journeys.len() == whole {
        return (journeys, next);
    }
    let next = match direction {
        Direction::DepartAfter => Some(last + 1),
        Direction::ArriveBy => last.checked_sub(1),
    };
    (journeys, next)
}

/// Rules 1 to 3 of the module doc over `pool`, and one walk. A journey gives
/// way to one that is too alike only if the searches have passed that: the
/// next page may drop it for another.
fn reduce<J>(pool: &[Candidate<J>], direction: Direction, next: Option<u32>) -> Vec<&Candidate<J>> {
    let (walks, trains): (Vec<_>, Vec<_>) = pool.iter().partition(|c| c.start.is_none());
    // Each journey's ways to take the same trains, best first.
    let mut place: HashMap<(&[String], u32), usize> = HashMap::new();
    let mut journeys: Vec<Vec<&Candidate<J>>> = Vec::new();
    for candidate in trains {
        let index = *place
            .entry((candidate.rides.as_slice(), candidate.arrival))
            .or_insert(journeys.len());
        match journeys.get_mut(index) {
            None => journeys.push(vec![candidate]),
            Some(ways) => ways.push(candidate),
        }
    }
    for ways in &mut journeys {
        ways.sort_by_key(|c| (c.transfers, Reverse(c.leaves())));
        // One with more walks is only worth it to leave later.
        let mut latest = None;
        ways.retain(|c| {
            let later = latest.is_none_or(|latest| c.leaves() > latest);
            if later {
                latest = Some(c.leaves());
            }
            later
        });
    }
    // Where another journey hides the best way, the next best may not be.
    let mut out = loop {
        let chosen: Vec<&Candidate<J>> = journeys
            .iter()
            .filter_map(|ways| ways.first().copied())
            .collect();
        let mut kept = undominated(&chosen, &walks, direction, next);
        // A direct train gives way only to itself, left a stop early to walk, and
        // only when that is served.
        let shown = kept.clone();
        kept.retain(|c| {
            !c.direct()
                || !shown.iter().any(|by| {
                    !by.direct()
                        && by.rides == c.rides
                        && by.covers(c)
                        && passed(by, direction, next)
                })
        });
        let mut again = false;
        for ways in &mut journeys {
            if ways.len() > 1 && !kept.iter().any(|c| std::ptr::eq(*c, ways[0])) {
                ways.remove(0);
                again = true;
            }
        }
        if !again {
            break kept;
        }
    };
    out.extend(match direction {
        Direction::DepartAfter => walks.into_iter().min_by_key(|walk| walk.arrival),
        Direction::ArriveBy => walks.into_iter().max_by_key(|walk| walk.arrival),
    });
    out
}

/// Those of `journeys` that rules 2 and 3 keep.
fn undominated<'a, J>(
    journeys: &[&'a Candidate<J>],
    walks: &[&Candidate<J>],
    direction: Direction,
    next: Option<u32>,
) -> Vec<&'a Candidate<J>> {
    let mut kept: Vec<&Candidate<J>> = journeys
        .iter()
        .enumerate()
        .filter(|&(index, c)| {
            c.direct()
                || !walks.iter().any(|walk| walk.covers(c))
                    && !journeys.iter().enumerate().any(|(other, by)| {
                        // Of two exactly as good, the first found.
                        other != index && by.covers(c) && (other < index || !c.covers(by))
                    })
        })
        .map(|(_, c)| *c)
        .collect();
    kept.sort_by_key(|c| (c.leaves(), c.arrival));
    let mut out: Vec<&Candidate<J>> = Vec::with_capacity(kept.len() + 1);
    for candidate in kept {
        let alike = !candidate.direct()
            && out.iter().any(|c| {
                c.changes == candidate.changes
                    && c.leaves() + ALIKE_MINUTES >= candidate.leaves()
                    && c.arrival <= candidate.arrival
                    && passed(c, direction, next)
            });
        if !alike {
            out.push(candidate);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(rides, start, arrival)`; a space in `rides` is a change.
    fn train(rides: &str, start: u32, arrival: u32) -> Candidate<String> {
        let rides: Vec<String> = rides.split(' ').map(str::to_string).collect();
        Candidate {
            journey: rides.join(" "),
            start: Some(start),
            arrival,
            takes: arrival - start,
            changes: u32::try_from(rides.len()).unwrap() - 1,
            rides,
            transfers: 0,
        }
    }

    /// Setting off at `from`.
    fn walk(from: u32, takes: u32) -> Candidate<String> {
        Candidate {
            journey: "walk".to_string(),
            start: None,
            arrival: from + takes,
            takes,
            changes: 0,
            rides: Vec::new(),
            transfers: 1,
        }
    }

    #[test]
    fn a_later_way_to_take_the_same_trains_stands_when_the_plainest_is_hidden() {
        // B, joined where A is, is too like A. Walking to its next stop
        // leaves half an hour more, which A does not beat.
        let pool = [
            train("A", 600, 620),
            Candidate {
                transfers: 1,
                ..train("B", 603, 700)
            },
            Candidate {
                transfers: 2,
                ..train("B", 633, 700)
            },
        ];
        let starts: Vec<_> = reduce(&pool, Direction::DepartAfter, None)
            .iter()
            .map(|c| c.start)
            .collect();
        assert_eq!(starts, [Some(600), Some(633)]);
    }

    #[test]
    fn a_direct_train_that_gives_way_leaves_its_other_ways() {
        // A left early to walk arrives sooner than A to the end. Walking to
        // its next stop leaves later than either.
        let pool = [
            train("A", 600, 670),
            Candidate {
                transfers: 1,
                ..train("A", 600, 650)
            },
            Candidate {
                transfers: 1,
                ..train("A", 640, 670)
            },
        ];
        let served: Vec<_> = reduce(&pool, Direction::DepartAfter, None)
            .iter()
            .map(|c| (c.start, c.arrival))
            .collect();
        assert_eq!(served, [(Some(600), 650), (Some(640), 670)]);
    }

    #[test]
    fn a_page_leaves_out_no_direct_train_for_one_that_gives_way() {
        // B, left early to walk, is further on than C.
        let early = Candidate {
            transfers: 1,
            ..train("B", 560, 640)
        };
        let day = [
            train("A", 570, 700),
            train("B", 560, 690),
            train("C", 550, 660),
        ];
        let mut searched = day.to_vec();
        searched.push(early);
        let page = departures(
            &options(Direction::ArriveBy, 710, 2),
            day.to_vec(),
            over(&searched, Direction::ArriveBy),
        )
        .unwrap();
        let mut served: Vec<_> = page.journeys.iter().map(|c| c.arrival).collect();
        served.sort_unstable();
        assert!(
            served.contains(&660) || page.next.is_some_and(|next| next >= 660),
            "{served:?}, next {:?}",
            page.next
        );
    }

    #[test]
    fn a_journey_gives_way_only_to_one_too_alike_on_a_page_already_reached() {
        // Arrive by: C is too like B, and B, on the next page, too like A.
        let pool = [
            Candidate {
                transfers: 1,
                ..train("C", 606, 660)
            },
            Candidate {
                transfers: 1,
                ..train("B", 603, 650)
            },
        ];
        let page: Vec<_> = served(&pool, Direction::ArriveBy, Some(655))
            .iter()
            .map(|c| c.start)
            .collect();
        assert_eq!(page, [Some(606)]);
    }

    #[test]
    fn a_direct_train_gives_way_only_to_a_journey_that_is_served() {
        // A left a stop early to walk is as quick, but B, with no change
        // either, beats that.
        let early = Candidate {
            transfers: 1,
            ..train("A", 600, 650)
        };
        let direct = train("A", 600, 655);
        let rides = |pool: &[Candidate<String>]| -> Vec<(String, u32)> {
            reduce(pool, Direction::DepartAfter, None)
                .iter()
                .map(|c| (c.journey.clone(), c.arrival))
                .collect()
        };
        assert_eq!(
            rides(&[direct.clone(), early.clone()]),
            [("A".to_string(), 650)]
        );
        assert_eq!(
            rides(&[direct, early, train("B", 610, 640)]),
            [("A".to_string(), 655), ("B".to_string(), 640)]
        );
    }

    fn options(direction: Direction, bound: u32, count: usize) -> DeparturesOptions<'static> {
        DeparturesOptions {
            direction,
            bound,
            count,
            max_searches: 50,
            deadline: None,
            link_times: &[],
            until: None,
        }
    }

    /// The Pareto search over `day`: per number of changes, the earliest
    /// arrival leaving at `t` or later (arrive-by: the latest start arriving
    /// by `t`), kept when it beats fewer changes. Ties go to the first
    /// listed, as a real search's may go to the earlier departure. A `limit`
    /// is kept to as strictly as it may be.
    fn over(
        day: &[Candidate<String>],
        direction: Direction,
    ) -> impl FnMut(u32, Option<u32>) -> Result<Vec<Candidate<String>>, String> {
        let day = day.to_vec();
        move |t, limit| {
            let mut out: Vec<Candidate<String>> = Vec::new();
            for changes in 0..6 {
                let runs = day.iter().filter(|c| {
                    c.changes <= changes
                        && limit.is_none_or(|limit| match direction {
                            Direction::DepartAfter => c.leaves() < limit,
                            Direction::ArriveBy => c.leaves() >= limit,
                        })
                });
                let best = match direction {
                    Direction::DepartAfter => runs
                        .filter(|c| c.start.is_none_or(|start| start >= t))
                        .min_by_key(|c| c.arrival),
                    Direction::ArriveBy => runs
                        .filter(|c| c.arrival <= t)
                        .min_by_key(|c| Reverse(c.leaves())),
                };
                if let Some(best) = best
                    && out.last().is_none_or(|last| match direction {
                        Direction::DepartAfter => best.arrival < last.arrival,
                        Direction::ArriveBy => best.leaves() > last.leaves(),
                    })
                {
                    out.push(best.clone());
                }
            }
            Ok(out)
        }
    }

    fn names(page: &Departures<String>) -> Vec<&str> {
        page.journeys.iter().map(|c| c.journey.as_str()).collect()
    }

    #[test]
    fn a_slower_direct_train_is_listed_and_a_slower_change_is_not() {
        let day = [
            train("SLOW", 546, 687),
            train("FAST", 557, 659),
            train("A B", 550, 660),
            train("C D", 561, 640),
        ];
        let direct = vec![day[0].clone(), day[1].clone()];
        let page = departures(
            &options(Direction::DepartAfter, 540, 5),
            direct,
            over(&day, Direction::DepartAfter),
        )
        .unwrap();
        assert_eq!(names(&page), ["SLOW", "FAST", "C D"]);
        assert_eq!(page.next, None);
        assert!(!page.cut_short);
    }

    #[test]
    fn a_journey_found_early_waits_until_the_searches_pass_it() {
        // The first search finds the direct LATE train (fewest changes) with
        // the faster A B. C D and E F leave in between.
        let day = [
            train("LATE", 627, 998),
            train("A B", 567, 927),
            train("C D", 587, 947),
            train("E F", 607, 967),
        ];
        let page = departures(
            &options(Direction::DepartAfter, 540, 2),
            Vec::new(),
            over(&day, Direction::DepartAfter),
        )
        .unwrap();
        assert_eq!(names(&page), ["A B", "C D"]);
        let rest = departures(
            &options(Direction::DepartAfter, page.next.unwrap(), 2),
            Vec::new(),
            over(&day, Direction::DepartAfter),
        )
        .unwrap();
        assert_eq!(names(&rest), ["E F", "LATE"]);
        assert_eq!(rest.next, None);
    }

    #[test]
    fn of_two_arriving_together_the_later_start_is_served() {
        let day = [train("A X", 500, 700), train("B X", 530, 700)];
        for count in [1, 5] {
            let page = departures(
                &options(Direction::DepartAfter, 480, count),
                Vec::new(),
                over(&day, Direction::DepartAfter),
            )
            .unwrap();
            assert_eq!(names(&page), ["B X"], "count {count}");
        }
    }

    #[test]
    fn the_same_trains_are_one_journey_without_a_needless_walk() {
        let direct = train("X", 545, 600);
        let mut walked = train("X", 546, 600);
        walked.transfers = 1;
        let day = [direct.clone(), walked];
        let page = departures(
            &options(Direction::DepartAfter, 540, 5),
            vec![direct],
            over(&day, Direction::DepartAfter),
        )
        .unwrap();
        assert_eq!(page.journeys.len(), 1);
        assert_eq!(page.journeys[0].start, Some(545));
    }

    #[test]
    fn a_direct_train_is_listed_once_however_it_is_left() {
        let direct = train("X", 545, 600);
        let mut left_early = train("X", 545, 596);
        left_early.transfers = 1;
        let day = [left_early];
        let page = departures(
            &options(Direction::DepartAfter, 540, 5),
            vec![direct],
            over(&day, Direction::DepartAfter),
        )
        .unwrap();
        assert_eq!(page.journeys.len(), 1);
        assert_eq!(page.journeys[0].arrival, 596);
    }

    #[test]
    fn a_change_a_few_minutes_on_that_arrives_later_is_too_alike() {
        let day = [
            train("A X", 500, 600),
            train("B Y", 504, 602),
            train("C Z", 507, 604),
        ];
        let page = departures(
            &options(Direction::DepartAfter, 480, 5),
            Vec::new(),
            over(&day, Direction::DepartAfter),
        )
        .unwrap();
        assert_eq!(names(&page), ["A X", "C Z"]);
        let direct = [train("P", 500, 600), train("Q", 502, 603)];
        let page = departures(
            &options(Direction::DepartAfter, 480, 5),
            direct.to_vec(),
            over(&direct, Direction::DepartAfter),
        )
        .unwrap();
        assert_eq!(names(&page), ["P", "Q"]);
    }

    /// [`over`] with a walk of `takes` minutes, setting off (to arrive) at
    /// the time searched while `runs` holds, and only what beats it.
    fn over_walk(
        day: &[Candidate<String>],
        direction: Direction,
        takes: u32,
        runs: impl Fn(u32) -> bool,
    ) -> impl FnMut(u32, Option<u32>) -> Result<Vec<Candidate<String>>, String> {
        let mut trains = over(day, direction);
        move |t, limit| {
            let mut found = trains(t, limit)?;
            let from = match direction {
                Direction::DepartAfter => Some(t),
                Direction::ArriveBy => t.checked_sub(takes),
            };
            if let Some(walk) = from
                .filter(|from| runs(*from))
                .map(|from| walk(from, takes))
            {
                found.retain(|c| match direction {
                    Direction::DepartAfter => c.arrival < walk.arrival,
                    Direction::ArriveBy => c.leaves() > walk.leaves(),
                });
                found.insert(0, walk);
            }
            Ok(found)
        }
    }

    #[test]
    fn a_walk_is_listed_once_and_hides_no_quicker_train() {
        // 30 minutes on foot. SLOW saves nothing on setting off at 09:20;
        // QUICK, hours later, does.
        let trains = [train("SLOW X", 560, 595), train("QUICK", 820, 830)];
        let page = departures(
            &options(Direction::DepartAfter, 540, 5),
            Vec::new(),
            over_walk(&trains, Direction::DepartAfter, 30, |at| at < 900),
        )
        .unwrap();
        assert_eq!(names(&page), ["walk", "QUICK"]);
        assert_eq!((page.next, page.journeys[0].arrival), (None, 570));
        assert!(!page.cut_short);
    }

    #[test]
    fn a_walk_takes_no_train_s_place() {
        // One at a time, each page starts with the walk and still gets on.
        let trains = [train("A", 560, 570), train("B", 600, 610)];
        for direction in [Direction::DepartAfter, Direction::ArriveBy] {
            let (mut bound, mut seen) = (Some(545), Vec::new());
            if direction == Direction::ArriveBy {
                bound = Some(620);
            }
            while let Some(at) = bound {
                let page = departures(
                    &options(direction, at, 1),
                    Vec::new(),
                    over_walk(&trains, direction, 30, |at| (400..700).contains(&at)),
                )
                .unwrap();
                assert_ne!(page.next, Some(at));
                seen.extend(
                    names(&page)
                        .into_iter()
                        .filter(|name| *name != "walk")
                        .map(String::from),
                );
                bound = page.next;
            }
            seen.sort();
            assert_eq!(seen, ["A", "B"]);
        }
    }

    #[test]
    fn arrive_by_lists_the_walk_that_arrives_nearest_the_time() {
        let page = departures(
            &options(Direction::ArriveBy, 720, 5),
            Vec::new(),
            over_walk(&[train("T", 640, 650)], Direction::ArriveBy, 30, |_| true),
        )
        .unwrap();
        assert_eq!(names(&page), ["T", "walk"]);
        assert_eq!(page.journeys[1].arrival, 720);
        assert_eq!(page.next, None);
    }

    #[test]
    fn a_walk_hides_no_train_that_leaves_later_with_fewer_changes() {
        // From 09:00 the walk (09:30) hides DIRECT, and X Y is the only
        // train found. DIRECT beats the walk from 09:15.
        let day = [train("X Y", 560, 565), train("DIRECT", 555, 580)];
        let page = departures(
            &options(Direction::DepartAfter, 540, 5),
            Vec::new(),
            over_walk(&day, Direction::DepartAfter, 30, |at| at < 600),
        )
        .unwrap();
        assert_eq!(names(&page), ["walk", "DIRECT", "X Y"]);
    }

    #[test]
    fn a_link_that_opens_later_is_searched_for() {
        // TUBE needs a link that runs from 06:00.
        let (slow, tube) = (train("SLOW", 401, 600), train("TUBE X", 360, 500));
        for day in [vec![slow, tube.clone()], vec![tube]] {
            let mut search = over(&day, Direction::DepartAfter);
            let opens = DeparturesOptions {
                link_times: &[360],
                ..options(Direction::DepartAfter, 300, 5)
            };
            let page = departures(&opens, Vec::new(), |t, limit| {
                let mut found = search(t, limit)?;
                if t < 360 {
                    found = over(&day[..day.len() - 1], Direction::DepartAfter)(t, limit)?;
                }
                Ok::<_, String>(found)
            })
            .unwrap();
            assert!(names(&page).contains(&"TUBE X"), "{:?}", names(&page));
        }
    }

    #[test]
    fn a_page_ends_at_the_time_it_may_not_pass() {
        let day: Vec<_> = (0..9)
            .map(|n| train(&format!("T{n}"), 500 + 30 * n, 600 + 30 * n))
            .collect();
        let until = |until| DeparturesOptions {
            until: Some(until),
            ..options(Direction::DepartAfter, 480, 5)
        };
        let page = departures(&until(540), Vec::new(), over(&day, Direction::DepartAfter)).unwrap();
        assert_eq!(names(&page), ["T0", "T1", "T2"]);
        assert_eq!((page.next, page.cut_short), (Some(561), true));
        // Never an empty page for it.
        let page = departures(&until(485), Vec::new(), over(&day, Direction::DepartAfter)).unwrap();
        assert_eq!(names(&page), ["T0"]);
    }

    #[test]
    fn a_limit_guessed_too_near_loses_nothing() {
        // Four hours between trains, with one that changes in between.
        for direction in [Direction::DepartAfter, Direction::ArriveBy] {
            let day = [
                train("A", 500, 560),
                train("B", 740, 800),
                train("C D", 760, 790),
                train("E", 1040, 1100),
            ];
            let bound = match direction {
                Direction::DepartAfter => 480,
                Direction::ArriveBy => 1200,
            };
            let page = departures(
                &options(direction, bound, 9),
                Vec::new(),
                over(&day, direction),
            )
            .unwrap();
            assert_eq!(names(&page), ["A", "B", "C D", "E"], "{direction:?}");
        }
    }

    #[test]
    fn arrive_by_keeps_an_overtaken_direct_train() {
        // SLOW leaves first and arrives last.
        let mut direct = vec![train("SLOW", 400, 700)];
        direct.extend((0..9).map(|n| train(&format!("T{n}"), 500 + 10 * n, 560 + 10 * n)));
        let page = departures(
            &options(Direction::ArriveBy, 700, 5),
            direct.clone(),
            over(&direct, Direction::ArriveBy),
        )
        .unwrap();
        assert_eq!(names(&page), ["SLOW", "T5", "T6", "T7", "T8"]);
    }

    #[test]
    fn journeys_sharing_the_last_minute_stay_together() {
        let day = [
            train("A", 500, 600),
            train("B", 520, 640),
            train("C D", 520, 620),
            train("E", 540, 660),
        ];
        let page = departures(
            &options(Direction::DepartAfter, 480, 2),
            Vec::new(),
            over(&day, Direction::DepartAfter),
        )
        .unwrap();
        assert_eq!(names(&page), ["A", "C D", "B"]);
        assert_eq!(page.next, Some(521));
    }

    #[test]
    fn a_limit_serves_what_is_known_and_says_so() {
        let day: Vec<_> = (0..9)
            .map(|n| train(&format!("T{n}"), 500 + 30 * n, 600 + 30 * n))
            .collect();
        let limited = DeparturesOptions {
            max_searches: 2,
            ..options(Direction::DepartAfter, 480, 5)
        };
        let page = departures(&limited, Vec::new(), over(&day, Direction::DepartAfter)).unwrap();
        assert_eq!(names(&page), ["T0", "T1"]);
        assert!(page.cut_short);
        assert_eq!(page.next, Some(531));
        // Even a deadline already past gives the first search's answer.
        let late = DeparturesOptions {
            deadline: Some(Instant::now()),
            ..options(Direction::DepartAfter, 480, 5)
        };
        let page = departures(&late, Vec::new(), over(&day, Direction::DepartAfter)).unwrap();
        assert_eq!((names(&page), page.searches), (vec!["T0"], 1));
        assert!(page.cut_short);
    }

    #[test]
    fn arrive_by_lists_the_latest_in_departure_order_and_pages_earlier() {
        let day: Vec<_> = (0..7)
            .map(|n| train(&format!("T{n}"), 420 + 30 * n, 450 + 30 * n))
            .collect();
        let page = departures(
            &options(Direction::ArriveBy, 635, 3),
            Vec::new(),
            over(&day, Direction::ArriveBy),
        )
        .unwrap();
        assert_eq!(names(&page), ["T4", "T5", "T6"]);
        assert_eq!(page.next, Some(569));
        let page = departures(
            &options(Direction::ArriveBy, 569, 5),
            Vec::new(),
            over(&day, Direction::ArriveBy),
        )
        .unwrap();
        assert_eq!(names(&page), ["T0", "T1", "T2", "T3"]);
        assert_eq!(page.next, None);
    }

    #[test]
    fn a_merge_serves_only_what_both_have_searched() {
        let page = |journeys: &[Candidate<String>], next| Departures {
            journeys: journeys.to_vec(),
            next,
            cut_short: false,
            searches: 1,
        };
        let night = [train("N1", 1460, 1500), train("N2", 1520, 1560)];
        let morning = [train("M1", 1450, 1490), train("M2", 1475, 1530)];
        let merged = merge(
            Direction::DepartAfter,
            5,
            page(&night, None),
            page(&morning, Some(1500)),
        );
        // N2 leaves after the morning's searches stopped.
        assert_eq!(names(&merged), ["M1", "N1", "M2"]);
        assert_eq!(merged.next, Some(1500));
        let merged = merge(
            Direction::DepartAfter,
            2,
            page(&night, None),
            page(&morning, None),
        );
        assert_eq!(names(&merged), ["M1", "N1"]);
        assert_eq!(merged.next, Some(1461));
    }

    #[test]
    fn a_search_error_is_returned() {
        let failed = departures::<String, _>(
            &options(Direction::DepartAfter, 0, 5),
            Vec::new(),
            |_, _| Err("no"),
        );
        assert_eq!(failed.unwrap_err(), "no");
    }
}
