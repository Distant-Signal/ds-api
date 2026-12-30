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
//! **A page covers a stretch of the day** ([`DeparturesOptions::until`]) and
//! the first train after it: with no other it goes on until it finds that,
//! and else lists it only if the last search did. It then ends a minute on,
//! which the searches have passed, so the next one starts where it stopped.
//!
//! **Links have hours.** The search has to wait for a walk or a Tube ride that
//! isn't running yet ([`crate::raptor_search_waiting`],
//! [`crate::raptor_arrive_by_waiting`]), as for a train. One that takes it at
//! once or not at all hides the way that is in time for it behind any that
//! gets there too soon, and can have no answer with journeys still to come.
//! Waiting, being somewhere sooner is never worse, and an empty answer is the
//! end.
//!
//! **A walk** (a journey with no train) can start at any time it runs. The
//! one nearest the time asked for is served, once, besides the `count`
//! journeys with a train: every page finds it again, and must still get
//! further than the last. It hides every train it beats at the time searched,
//! and one of those may beat it later, so while the searches find one they go
//! on [`WALK_STEP_MINUTES`] at a time ([`walk_step`]), or to the next time the
//! caller knows a train could beat it at ([`crate::BeatsWalk`]).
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
/// [`DeparturesOptions::max_searches`]. Each is short, as it ends once the
/// walk would have arrived.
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
    /// Minutes from setting off to `arrival`: how long a walk takes.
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

    /// When it leaves: a walk, as the search it is from has it.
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
pub struct DeparturesOptions {
    pub direction: Direction,
    /// The first search's time: leave after, or arrive by.
    pub bound: u32,
    /// Journeys with a train wanted. A walk comes on top, and a few more are
    /// served when several share the last one's minute, as the next page starts
    /// a minute on.
    pub count: usize,
    /// Searches at most, the first included. Those that find a walk have a
    /// limit of their own ([`MAX_WALK_SEARCHES`]).
    pub max_searches: usize,
    /// No search but the first starts after this.
    pub deadline: Option<Instant>,
    /// The last minute the page covers. If it has fewer than `count` by then, it
    /// lists the first after too when the searches have found it, and goes on to
    /// find it with none at all.
    pub until: Option<u32>,
    /// How long what `beats_walk` says holds, if not all day. The page covers
    /// no more: `until` is no later (arrive-by: earlier).
    pub walk_holds: Option<WalkHolds>,
}

/// A walk whose length is only known near the time asked for: a Tube ride
/// with a wait that depends on the hour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkHolds {
    pub until: u32,
    /// How many minutes longer it may take after that.
    pub slack: u32,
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
            Direction::DepartAfter if fewest.start.is_none() => {
                fewest.arrival.max(next + fewest.takes)
            }
            Direction::DepartAfter => known
                .filter(|c| c.leaves() >= next)
                .map(|c| c.arrival)
                .min()
                .unwrap_or(fewest.arrival.max(next) + NEXT_WITHIN_MINUTES),
            Direction::ArriveBy if fewest.start.is_none() => {
                fewest.leaves().min(next.saturating_sub(fewest.takes))
            }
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

/// How far one search of [`departures`] has to look.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Within {
    /// It may leave out journeys with a train that leaves at or after this
    /// (arrive-by: before it).
    pub limit: Option<u32>,
    /// None that arrives after this (arrive-by: leaves before it) is wanted: a
    /// journey known already, or sure to be found, is as good with no more
    /// changes. For [`crate::trim::worst`].
    pub worst: Option<u32>,
}

impl Within {
    /// For the search at `at`. `fewest` is the fewest changes any journey from
    /// there on has, if known, and `direct` when each direct train leaves and
    /// arrives.
    fn new(
        direction: Direction,
        at: u32,
        limit: Option<Limit>,
        fewest: Option<u32>,
        direct: &[(u32, u32)],
    ) -> Self {
        let edge = limit.map(|limit| limit.at);
        // The search finds one with that few changes by the limit, or is run
        // again without it.
        let sure = limit
            .filter(|limit| fewest == Some(limit.changes))
            .map(|limit| limit.at);
        let worst = sure.or_else(|| match direction {
            Direction::DepartAfter => direct
                .iter()
                .filter(|(leaves, _)| *leaves >= at && edge.is_none_or(|edge| *leaves < edge))
                .map(|(_, arrives)| *arrives)
                .min(),
            Direction::ArriveBy => direct
                .iter()
                .filter(|(leaves, arrives)| {
                    *arrives <= at && edge.is_none_or(|edge| *leaves >= edge)
                })
                .map(|(leaves, _)| *leaves)
                .max(),
        });
        Self { limit: edge, worst }
    }
}

/// [`departures`]' answer.
#[derive(Debug, Clone)]
pub struct Departures<J> {
    /// By departure, then arrival. A walk with no train comes first
    /// (arrive-by: last).
    pub journeys: Vec<Candidate<J>>,
    /// Those not listed that could be if another timetable's journeys hid the
    /// ones they give way to: for [`merge`].
    pub hidden: Vec<Candidate<J>>,
    /// The time to ask for the page after this one with, in the same
    /// direction. `None` when nothing is left.
    pub next: Option<u32>,
    /// The searches stopped at a limit before `count` journeys were known.
    pub cut_short: bool,
    /// They stopped at the deadline or the most allowed, not where what is known
    /// of a walk ends ([`DeparturesOptions::walk_holds`]).
    pub at_limit: bool,
    pub searches: usize,
}

/// See the module doc. `direct` is every direct train from the bound on
/// (arrive-by: up to it). `search(t, within)` is the Pareto search at `t`; an
/// empty answer means nothing leaves (arrives) from there on. It may leave out
/// what `within` says. `beats_walk(t, slack)` is where to search next past
/// a walk found at `t`, `None` when no train can beat it from there on, were
/// it `slack` minutes longer ([`crate::BeatsWalk::next`], or [`walk_step`] when
/// that isn't known).
///
/// # Errors
///
/// Whatever `search` returns, at once.
pub fn departures<J: Clone, E>(
    options: &DeparturesOptions,
    direct: Vec<Candidate<J>>,
    mut search: impl FnMut(u32, Within) -> Result<Vec<Candidate<J>>, E>,
    mut beats_walk: impl FnMut(u32, u32) -> Option<u32>,
) -> Result<Departures<J>, E> {
    let direction = options.direction;
    let straight: Vec<(u32, u32)> = direct
        .iter()
        .filter_map(|c| Some((c.start?, c.arrival)))
        .collect();
    // Of any journey from the last search without a limit on: none later has
    // fewer, as that search would have found it.
    let mut fewest: Option<u32> = None;
    let mut pool = direct;
    let mut bound = options.bound;
    let mut limit: Option<Limit> = None;
    // Not where what is known of a walk no longer holds.
    let one_more = options.walk_holds.is_none().then_some(options.count);
    let (mut searches, mut walks) = (0, 0);
    let mut at_limit = false;
    // The first minute not passed yet, `None` past the last journey.
    let (journeys, next, cut_short) = loop {
        let within = |limit| Within::new(direction, bound, limit, fewest, &straight);
        let mut found = search(bound, within(limit))?;
        searches += 1;
        let again = limit.is_some_and(|limit| !limit.holds(direction, &found));
        if again {
            found = search(bound, within(None))?;
            searches += 1;
        }
        if again || limit.is_none() {
            fewest = found.iter().map(|c| c.changes).min();
        }
        let mut next = step(direction, bound, &found, |at| beats_walk(at, 0));
        let walked = found.iter().any(|c| c.start.is_none());
        walks += usize::from(walked);
        let pool_was = pool.len();
        pool.extend(found);
        // Whether a train could only beat the walk were it slower: for the next
        // page to find out.
        let mut perhaps = false;
        if walked
            && next.is_none()
            && let Some(holds) = options.walk_holds
        {
            let (last, edge) = match direction {
                Direction::DepartAfter => {
                    let last = holds.until.max(bound);
                    (last, Some(last + 1))
                }
                Direction::ArriveBy => {
                    let last = holds.until.min(bound);
                    (last, last.checked_sub(1))
                }
            };
            // A page with a train never says that nothing is left.
            next = edge
                .filter(|&edge| with_a_train(&served(&pool, direction, Some(edge))) > 0)
                .or_else(|| beats_walk(last, holds.slack));
            perhaps = next.is_some();
        }
        let end = options
            .until
            .and_then(|until| page_end(direction, until, one_more, next, &pool));
        limit = next.and_then(|next| Limit::new(direction, next, &pool[pool_was..], &pool));
        let Some(next) = next.or(end.map(|end| end.at)) else {
            break (served(&pool, direction, None), None, false);
        };
        let known = served(&pool, direction, Some(bound));
        if with_a_train(&known) >= options.count {
            break (known, Some(bound), false);
        }
        if let Some(end) = end {
            let known = served(&pool, direction, Some(end.at));
            let cut_short = options.walk_holds.is_some() && with_a_train(&known) < options.count;
            break (known, end.next, cut_short);
        }
        let known = served(&pool, direction, Some(next));
        let over = perhaps
            || options
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            || searches - walks >= options.max_searches.max(1)
            || walks >= MAX_WALK_SEARCHES;
        if over {
            let cut_short = with_a_train(&known) < options.count;
            at_limit = cut_short && !perhaps;
            break (known, Some(next), cut_short);
        }
        bound = next;
    };
    let (journeys, next) = full_page(&pool, journeys, direction, options.count, next);
    let journeys = in_order(journeys, direction);
    Ok(Departures {
        hidden: hidden(&pool, &journeys, direction, next),
        journeys,
        next,
        cut_short,
        at_limit,
        searches,
    })
}

/// Two answers for the same time on different timetables (`acrossMidnight`:
/// two service dates, on one clock) as one, by the same rules, which take in
/// what each had hidden. `until` is
/// [`DeparturesOptions::until`], and `one_more` whether the first after it is
/// listed too: not with [`DeparturesOptions::walk_holds`].
pub fn merge<J: Clone>(
    direction: Direction,
    count: usize,
    until: Option<u32>,
    one_more: bool,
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
    let pool: Vec<Candidate<J>> = [one.journeys, other.journeys, one.hidden, other.hidden]
        .into_iter()
        .flatten()
        .collect();
    // One timetable's page ends later than the other's day.
    let one_more = one_more.then_some(count);
    let end = until.and_then(|until| page_end(direction, until, one_more, next, &pool));
    let known = served(&pool, direction, end.map_or(next, |end| Some(end.at)));
    let next = end.map_or(next, |end| end.next);
    let cut_short =
        end.is_none() && (one.cut_short || other.cut_short) && with_a_train(&known) < count;
    let (journeys, next) = full_page(&pool, known, direction, count, next);
    Departures {
        journeys: in_order(journeys, direction),
        hidden: Vec::new(),
        next,
        cut_short,
        at_limit: one.at_limit || other.at_limit,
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

/// Where a page ends.
#[derive(Debug, Clone, Copy)]
struct End {
    /// It lists what the searches have passed here.
    at: u32,
    /// Where the next one starts, `None` with nothing after it.
    next: Option<u32>,
}

/// Where the page ends, once the searches are at `next` (`None`: at the end of
/// the day): a minute past `until`, or past the first journey with a train if
/// that is later. `None` while there is more of the page to search, or nothing
/// after it.
///
/// With `one_more`, the most journeys it may list, it takes in the first after
/// `until` as well, if the searches have already passed it.
fn page_end<J: Clone>(
    direction: Direction,
    until: u32,
    one_more: Option<usize>,
    next: Option<u32>,
    pool: &[Candidate<J>],
) -> Option<End> {
    let after = |at: u32| match direction {
        Direction::DepartAfter => Some(at + 1),
        // Nothing arrives before the day starts.
        Direction::ArriveBy => at.checked_sub(1),
    };
    let listed = |end| with_a_train(&served(pool, direction, Some(end)));
    let mut trains: Vec<u32> = pool.iter().filter_map(|c| c.position(direction)).collect();
    trains.sort_unstable();
    if direction == Direction::ArriveBy {
        trains.reverse();
    }
    // Nearest first. Which journeys a page lists depends on where it ends.
    let at = trains
        .iter()
        .filter_map(|&at| {
            after(match direction {
                Direction::DepartAfter => at.max(until),
                Direction::ArriveBy => at.min(until),
            })
        })
        .find(|&end| listed(end) > 0)?;
    let more = |end| match next {
        Some(next) => past(direction, next, end),
        None => served(pool, direction, None)
            .iter()
            .any(|c| !passed(c, direction, Some(end))),
    };
    if !more(at) {
        return None;
    }
    // The first listed after `at`, with all that share its minute.
    let further = || {
        trains
            .iter()
            .filter(|&&train| !past(direction, at, train))
            .filter_map(|&train| after(train))
            .take_while(|&end| next.is_none_or(|next| !past(direction, end, next)))
            .find(|&end| {
                served(pool, direction, Some(end))
                    .iter()
                    .any(|c| !passed(c, direction, Some(at)))
            })
    };
    if let Some(most) = one_more
        && Some(at) == after(until)
        && let Some(end) = further()
        && listed(end) <= most
    {
        return Some(End {
            at: end,
            next: (next.is_some() || more(end)).then_some(end),
        });
    }
    Some(End { at, next: Some(at) })
}

/// The next search's time after `found` at `bound`: always further on.
fn step<J>(
    direction: Direction,
    bound: u32,
    found: &[Candidate<J>],
    beats_walk: impl FnOnce(u32) -> Option<u32>,
) -> Option<u32> {
    let positions = found.iter().filter_map(|c| c.position(direction));
    let on = match direction {
        Direction::DepartAfter => positions.min().map(|first| first.max(bound) + 1),
        Direction::ArriveBy => positions
            .max()
            .and_then(|last| last.min(bound).checked_sub(1)),
    };
    // One that has to wait to start is as good until it does.
    let walk = found
        .iter()
        .find(|c| c.start.is_none())
        .map(|walk| match direction {
            Direction::DepartAfter => walk.leaves().max(bound),
            Direction::ArriveBy => walk.arrival.min(bound),
        });
    let Some(walk) = walk.filter(|walk| on.is_none_or(|on| past(direction, on, *walk))) else {
        return on;
    };
    match (on, beats_walk(walk)) {
        (Some(on), Some(by_walk)) if past(direction, by_walk, on) => Some(on),
        (on, by_walk) => by_walk.or(on),
    }
}

/// Where to search next past a walk found at `at`, with nothing known of when
/// a train could beat it.
#[must_use]
pub fn walk_step(direction: Direction, at: u32) -> Option<u32> {
    match direction {
        Direction::DepartAfter => Some(at + WALK_STEP_MINUTES),
        Direction::ArriveBy => at.checked_sub(WALK_STEP_MINUTES),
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

/// [`first_page`] of `known`, what is served of `pool` at `next`. One it has no
/// room for may have hidden one it has, which the next page won't look for.
fn full_page<J: Clone>(
    pool: &[Candidate<J>],
    mut known: Vec<Candidate<J>>,
    direction: Direction,
    count: usize,
    mut next: Option<u32>,
) -> (Vec<Candidate<J>>, Option<u32>) {
    loop {
        let (page, end) = first_page(known, direction, count, next);
        if end == next {
            return (page, next);
        }
        known = served(pool, direction, end);
        next = end;
    }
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

/// Of what the searches have passed at `next`, the journeys that aren't
/// `listed` and could be, were one of those gone: [`Departures::hidden`]. Not
/// one that another beats outright, as whatever hides that beats both.
fn hidden<J: Clone>(
    pool: &[Candidate<J>],
    listed: &[Candidate<J>],
    direction: Direction,
    next: Option<u32>,
) -> Vec<Candidate<J>> {
    let (walks, trains): (Vec<_>, Vec<_>) = pool.iter().partition(|c| c.start.is_none());
    let journeys = ways(trains);
    let beaten = |index: usize, c: &Candidate<J>| {
        walks.iter().any(|walk| walk.covers(c))
            || journeys.iter().enumerate().any(|(other, by)| {
                // The first way leaves soonest: its others beat `c` too.
                other != index && by[0].covers(c) && !c.covers(by[0])
            })
    };
    let is_listed = |c: &Candidate<J>| {
        listed.iter().any(|shown| {
            (shown.start, shown.arrival, shown.transfers) == (c.start, c.arrival, c.transfers)
                && shown.rides == c.rides
        })
    };
    journeys
        .iter()
        .enumerate()
        .flat_map(|(index, ways)| ways.iter().map(move |c| (index, *c)))
        .filter(|&(index, c)| {
            passed(c, direction, next) && !is_listed(c) && (c.direct() || !beaten(index, c))
        })
        .map(|(_, c)| c.clone())
        .collect()
}

/// Each journey's ways to take the same trains, best first: each has more walks
/// than the last, and leaves later.
fn ways<J>(trains: Vec<&Candidate<J>>) -> Vec<Vec<&Candidate<J>>> {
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
    journeys
}

/// Rules 1 to 3 of the module doc over `pool`, and one walk. A journey gives
/// way to one that is too alike only if the searches have passed that: the
/// next page may drop it for another.
fn reduce<J>(pool: &[Candidate<J>], direction: Direction, next: Option<u32>) -> Vec<&Candidate<J>> {
    let (walks, trains): (Vec<_>, Vec<_>) = pool.iter().partition(|c| c.start.is_none());
    let mut journeys = ways(trains);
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

    fn options(direction: Direction, bound: u32, count: usize) -> DeparturesOptions {
        DeparturesOptions {
            direction,
            bound,
            count,
            max_searches: 50,
            deadline: None,
            until: None,
            walk_holds: None,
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
    ) -> impl FnMut(u32, Within) -> Result<Vec<Candidate<String>>, String> {
        let day = day.to_vec();
        move |t, Within { limit, .. }| {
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

    /// [`super::departures`] with nothing known of when a walk is beaten.
    fn departures(
        options: &DeparturesOptions,
        direct: Vec<Candidate<String>>,
        search: impl FnMut(u32, Within) -> Result<Vec<Candidate<String>>, String>,
    ) -> Result<Departures<String>, String> {
        let direction = options.direction;
        super::departures(options, direct, search, |at, _| walk_step(direction, at))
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
    ) -> impl FnMut(u32, Within) -> Result<Vec<Candidate<String>>, String> {
        let mut trains = over(day, direction);
        move |t, within| {
            let mut found = trains(t, within)?;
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
    fn past_a_walk_only_the_times_that_can_beat_it_are_searched() {
        // QUICK is all there is, half a day on. Asked for every five minutes,
        // the searches would stop at a limit first.
        for (direction, bound, next) in [
            (Direction::DepartAfter, 540, 1260),
            (Direction::ArriveBy, 1700, 1280),
        ] {
            let day = [train("QUICK", 1260, 1270)];
            let mut asked = Vec::new();
            let page = super::departures(
                &options(direction, bound, 5),
                Vec::new(),
                over_walk(&day, direction, 30, |_| true),
                |at, _| {
                    asked.push(at);
                    (asked.len() == 1).then_some(next)
                },
            )
            .unwrap();
            assert!(names(&page).contains(&"QUICK"), "{direction:?}");
            assert_eq!((page.next, page.cut_short), (None, false));
            assert!(page.searches <= 4, "{} searches", page.searches);
            assert_eq!(asked[0], bound);
        }
    }

    #[test]
    fn a_ride_that_has_to_wait_is_searched_past_once_it_starts() {
        // Asked at 05:00, the ride starts at 06:00.
        let ride = |at: u32| walk(at.max(360), 30);
        let mut searched = Vec::new();
        let page = super::departures(
            &options(Direction::DepartAfter, 300, 5),
            Vec::new(),
            |at, _| {
                searched.push(at);
                Ok::<_, String>(vec![ride(at)])
            },
            |at, _| (at < 365).then_some(at + 5),
        )
        .unwrap();
        assert_eq!(searched, [300, 365]);
        assert_eq!(page.journeys.len(), 1);
        assert_eq!(page.journeys[0].arrival, 390);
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
    fn a_page_ends_at_the_time_it_may_not_pass() {
        let day: Vec<_> = (0..9)
            .map(|n| train(&format!("T{n}"), 500 + 30 * n, 600 + 30 * n))
            .collect();
        let until = |until| DeparturesOptions {
            until: Some(until),
            ..options(Direction::DepartAfter, 480, 5)
        };
        let page = departures(&until(540), Vec::new(), over(&day, Direction::DepartAfter)).unwrap();
        // T2 is the first after, and was found by the search that passed 09:00.
        // It is as long as it was to be, so not cut short.
        assert_eq!(names(&page), ["T0", "T1", "T2"]);
        assert_eq!((page.next, page.cut_short), (Some(561), false));
        assert_eq!(page.searches, 3);
        // Never an empty page for it.
        let page = departures(&until(485), Vec::new(), over(&day, Direction::DepartAfter)).unwrap();
        assert_eq!(names(&page), ["T0"]);
        assert_eq!((page.next, page.cut_short), (Some(501), false));
        // Nothing left is nothing left, after the first train past it too, and
        // enough is enough.
        let page = departures(
            &until(485),
            Vec::new(),
            over(&day[8..], Direction::DepartAfter),
        );
        let page = page.unwrap();
        assert_eq!((names(&page), page.next), (vec!["T8"], None));
        let page = departures(
            &until(750),
            Vec::new(),
            over(&day[5..], Direction::DepartAfter),
        );
        assert_eq!(page.unwrap().next, None);
        let two = DeparturesOptions {
            count: 1,
            ..until(540)
        };
        let page = departures(&two, Vec::new(), over(&day, Direction::DepartAfter)).unwrap();
        assert_eq!((names(&page), page.next), (vec!["T0"], Some(501)));
    }

    #[test]
    fn the_first_after_a_page_is_listed_whole_or_not_at_all() {
        // Two leave together, and arrive together going back.
        let day = [
            train("A", 500, 600),
            train("B", 700, 800),
            train("C D", 700, 790),
            train("E", 900, 1000),
        ];
        let back = [
            train("A", 1000, 1100),
            train("B", 800, 900),
            train("C D", 810, 900),
            train("E", 600, 700),
        ];
        for (direction, day, bound, until, at, strict, last) in [
            (Direction::DepartAfter, &day, 480, 600, 701, 601, 901),
            (Direction::ArriveBy, &back, 1200, 1000, 899, 999, 699),
        ] {
            let page = |count, bound, until, walk_holds| {
                let direct = day.iter().filter(|c| {
                    let at = c.position(direction).unwrap();
                    c.direct() && !past(direction, bound, at)
                });
                let page = departures(
                    &DeparturesOptions {
                        until: Some(until),
                        walk_holds,
                        ..options(direction, bound, count)
                    },
                    direct.cloned().collect(),
                    over(day, direction),
                )
                .unwrap();
                let mut names: Vec<_> = names(&page).into_iter().map(String::from).collect();
                names.sort();
                (names.join(", "), page.next)
            };
            let two = ("A, B, C D".to_string(), Some(at));
            assert_eq!(page(3, bound, until, None), two, "{direction:?}");
            assert_eq!(page(5, bound, until, None), two, "{direction:?}");
            // With room for one of them, neither.
            let one = ("A".to_string(), Some(strict));
            assert_eq!(page(2, bound, until, None), one, "{direction:?}");
            // Nor where a wait isn't known.
            let holds = Some(WalkHolds { until, slack: 15 });
            assert_eq!(page(5, bound, until, holds), one, "{direction:?}");
            // The first is all a page goes on to.
            assert_eq!(
                page(5, strict, strict, None),
                ("B, C D".to_string(), Some(at)),
                "{direction:?}"
            );
            assert_eq!(page(5, at, last, None), ("E".to_string(), None));
        }
    }

    #[test]
    fn the_first_after_a_page_is_one_that_is_listed() {
        let day = [
            train("A", 500, 600),
            train("X Y", 580, 700),
            // Overtaken, so not the first after.
            train("P Q", 640, 950),
            train("R", 660, 900),
        ];
        let found = |journeys: &[Candidate<String>], next| Departures {
            journeys: journeys.to_vec(),
            hidden: Vec::new(),
            at_limit: false,
            next,
            cut_short: false,
            searches: 1,
        };
        for (count, one_more, listed, next) in [
            (3, true, &["A", "X Y", "R"][..], 661),
            // Full without it.
            (2, true, &["A", "X Y"], 601),
            (3, false, &["A", "X Y"], 601),
        ] {
            let page = merge(
                Direction::DepartAfter,
                count,
                Some(600),
                one_more,
                found(&day[..2], None),
                found(&day[2..], Some(661)),
            );
            assert_eq!((names(&page), page.next), (listed.to_vec(), Some(next)));
        }
        // The last of the day.
        let page = merge(
            Direction::DepartAfter,
            3,
            Some(600),
            true,
            found(&day[..2], None),
            found(&day[2..], None),
        );
        assert_eq!((names(&page), page.next), (vec!["A", "X Y", "R"], None));
        // Not before the searches have passed it.
        let page = merge(
            Direction::DepartAfter,
            3,
            Some(600),
            true,
            found(&day[..2], Some(650)),
            found(&day[3..], None),
        );
        assert_eq!((names(&page), page.next), (vec!["A", "X Y"], Some(601)));
    }

    /// `dates` as one page of `count`, and where the next starts.
    fn merged(
        direction: Direction,
        bound: u32,
        count: usize,
        dates: [&[Candidate<String>]; 2],
    ) -> (Vec<String>, Option<u32>) {
        let [one, other] = dates.map(|day| {
            let direct = day.iter().filter(|c| c.direct()).cloned().collect();
            departures(
                &options(direction, bound, count),
                direct,
                over(day, direction),
            )
            .unwrap()
        });
        let page = merge(direction, count, None, true, one, other);
        (
            names(&page).into_iter().map(String::from).collect(),
            page.next,
        )
    }

    #[test]
    fn one_date_gives_back_what_the_other_hides_the_reason_for() {
        let way = |name: &str, transfers, journey: Candidate<String>| Candidate {
            journey: name.to_string(),
            transfers,
            ..journey
        };
        // A direct train gives way to itself, left a stop early to walk.
        let early = [
            train("D", 1765, 1815),
            way("D early", 1, train("D", 1765, 1808)),
        ];
        // Of two ways to catch a train the one with less walking is listed.
        let ways = [
            way("soon", 1, train("P Q", 1962, 2050)),
            way("late", 2, train("P Q", 1990, 2050)),
        ];
        let by = [train("X", 1761, 1794), train("Y", 1978, 2040)];
        let listed = |dates| merged(Direction::DepartAfter, 1700, 5, dates).0;
        assert_eq!(listed([&early, &[]]), ["D early"]);
        assert_eq!(listed([&early, &by[..1]]), ["X", "D"]);
        assert_eq!(listed([&by[..1], &early]), ["X", "D"]);
        assert_eq!(listed([&ways, &[]]), ["soon"]);
        assert_eq!(listed([&ways, &by[1..]]), ["Y", "late"]);
    }

    #[test]
    fn only_what_could_come_back_is_handed_over() {
        let day = [
            train("A", 500, 700),
            train("C C2", 500, 650),
            train("LATER", 900, 1000),
            // Beats C, though it is for the next page.
            train("H H2", 560, 640),
        ];
        let kept = |pool: &[Candidate<String>]| -> Vec<String> {
            hidden(pool, &day[..1], Direction::DepartAfter, Some(501))
                .into_iter()
                .map(|c| c.journey)
                .collect()
        };
        assert_eq!(kept(&day[..3]), ["C C2"]);
        assert_eq!(kept(&day), Vec::<String>::new());
        // Only the later of two ways, which is not the one listed, beats C.
        let soon = train("P Q", 490, 640);
        let late = Candidate {
            journey: "late".to_string(),
            transfers: 1,
            ..train("P Q", 500, 640)
        };
        let ways = [soon, late, train("C C2", 498, 650)];
        assert_eq!(kept(&ways), ["P Q", "late", "C C2"]);
    }

    #[test]
    fn what_a_full_page_leaves_out_hides_nothing_on_it() {
        let early = Candidate {
            journey: "D early".to_string(),
            transfers: 1,
            ..train("D", 320, 355)
        };
        let date = |journeys, hidden| Departures {
            journeys,
            hidden,
            at_limit: false,
            next: None,
            cut_short: false,
            searches: 1,
        };
        // `D early` hides D, and is itself for a later page.
        let page = merge(
            Direction::ArriveBy,
            1,
            None,
            true,
            date(vec![early], vec![train("D", 320, 360)]),
            date(vec![train("Z", 300, 358)], Vec::new()),
        );
        assert_eq!((names(&page), page.next), (vec!["D"], Some(359)));
    }

    #[test]
    fn a_page_goes_on_past_a_walk_to_the_first_train_only() {
        // SLOW never beats the walk, but is direct; A and B do.
        let day = [train("A", 800, 810), train("B", 900, 910)];
        let slow = [train("SLOW", 1000, 1100), train("SLOWER", 1200, 1300)];
        for (direct, first, next) in [(&day, "A", 801), (&slow, "SLOW", 1001)] {
            let page = departures(
                &DeparturesOptions {
                    until: Some(600),
                    max_searches: 200,
                    ..options(Direction::DepartAfter, 540, 5)
                },
                direct.to_vec(),
                over_walk(direct, Direction::DepartAfter, 30, |at| at < 1400),
            )
            .unwrap();
            assert_eq!(names(&page), ["walk", first]);
            assert_eq!((page.next, page.cut_short), (Some(next), false));
        }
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
        assert!(page.cut_short && page.at_limit);
        assert_eq!(page.next, Some(531));
        // With what is known of a walk too, which would end the page later.
        let holds = DeparturesOptions {
            until: Some(600),
            walk_holds: Some(WalkHolds {
                until: 600,
                slack: 15,
            }),
            ..limited
        };
        for (searches, at_limit) in [(2, true), (50, false)] {
            let page = departures(
                &DeparturesOptions {
                    max_searches: searches,
                    ..holds
                },
                Vec::new(),
                over(&day, Direction::DepartAfter),
            )
            .unwrap();
            assert_eq!((page.cut_short, page.at_limit), (true, at_limit));
        }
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
            hidden: Vec::new(),
            at_limit: false,
            next,
            cut_short: false,
            searches: 1,
        };
        let night = [train("N1", 1460, 1500), train("N2", 1520, 1560)];
        let morning = [train("M1", 1450, 1490), train("M2", 1475, 1530)];
        let merged = merge(
            Direction::DepartAfter,
            5,
            None,
            true,
            page(&night, None),
            page(&morning, Some(1500)),
        );
        // N2 leaves after the morning's searches stopped.
        assert_eq!(names(&merged), ["M1", "N1", "M2"]);
        assert_eq!(merged.next, Some(1500));
        let merged = merge(
            Direction::DepartAfter,
            2,
            None,
            true,
            page(&night, None),
            page(&morning, None),
        );
        assert_eq!(names(&merged), ["M1", "N1"]);
        assert_eq!(merged.next, Some(1461));
        // Both are a page long, but not the same page.
        for (count, one_more, listed, next) in [
            (5, true, &["M1", "N1", "M2"][..], 1476),
            (5, false, &["M1", "N1"], 1471),
            (2, true, &["M1", "N1"], 1471),
        ] {
            let merged = merge(
                Direction::DepartAfter,
                count,
                Some(1470),
                one_more,
                page(&night, None),
                page(&morning, None),
            );
            assert_eq!(names(&merged), listed);
            assert_eq!((merged.next, merged.cut_short), (Some(next), false));
        }
    }

    #[test]
    fn a_search_error_is_returned() {
        let failed = departures(
            &options(Direction::DepartAfter, 0, 5),
            Vec::new(),
            |_, _| Err("no".to_string()),
        );
        assert_eq!(failed.unwrap_err(), "no");
    }
}
