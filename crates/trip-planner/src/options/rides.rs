//! What [`compare`](super::compare) goes by, worked out from a journey's
//! trains: also for the api's merge of two dates' options, whose journeys are
//! in another form.

use schedule_query::{ChangeTime, InterchangeData, minimum_change_time};

use super::{Direction, OptionJourney, allowance_minutes, rank};
use crate::csa::JourneyLeg;

/// A change with less than this to spare, in minutes, is a tight one, and
/// "more time to change" has this much more.
pub const TIGHT_CHANGE: u32 = 5;
/// How far from the best option a departure that fills the list is at most, in
/// minutes: a train every two or three hours is still a choice, the next
/// morning's is not.
pub const MAX_FILL_GAP: u32 = 240;

/// One leg, for [`rides`].
#[derive(Debug, Clone, Copy)]
pub enum Step<'a> {
    Ride(Ride<'a>),
    /// Minutes on foot or by Tube.
    Walk(u32),
}

/// A train from where it is boarded to where it is left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ride<'a> {
    pub uid: &'a str,
    pub from_tiploc: &'a str,
    pub departure_min: u32,
    pub arrival_min: u32,
    /// Minutes walked to it, from the train before or the start.
    pub walked: u32,
}

impl Ride<'_> {
    const fn minutes(&self) -> u32 {
        self.arrival_min.saturating_sub(self.departure_min)
    }
}

/// A journey's trains in order. One that carries on through a waypoint is a
/// leg each side of it, and one ride.
pub fn rides<'a>(steps: impl IntoIterator<Item = Step<'a>>) -> Vec<Ride<'a>> {
    let mut rides: Vec<Ride<'a>> = Vec::new();
    let mut walked = 0;
    for step in steps {
        match step {
            Step::Walk(minutes) => walked += minutes,
            Step::Ride(ride) => match rides.last_mut() {
                Some(aboard) if walked == 0 && aboard.uid == ride.uid => {
                    aboard.arrival_min = ride.arrival_min;
                }
                _ => rides.push(Ride {
                    walked: std::mem::take(&mut walked),
                    ..ride
                }),
            },
        }
    }
    rides
}

pub(super) fn rides_of<J: OptionJourney>(journey: &J) -> Vec<Ride<'_>> {
    rides(journey.all_legs().into_iter().map(|leg| match leg {
        JourneyLeg::Transfer(transfer) => Step::Walk(transfer.minutes.unsigned_abs()),
        JourneyLeg::Train(train) => Step::Ride(Ride {
            uid: &train.uid,
            from_tiploc: &train.from_tiploc,
            departure_min: train.departure_min,
            arrival_min: train.arrival_min,
            walked: 0,
        }),
    }))
}

/// The longest ride, the first of equals.
#[must_use]
pub fn main_ride<'a>(rides: &[Ride<'a>]) -> Option<Ride<'a>> {
    rides
        .iter()
        .rev()
        .max_by_key(|ride| ride.minutes())
        .copied()
}

pub(super) fn change_minutes(interchange: &InterchangeData, tiploc: &str) -> u32 {
    match minimum_change_time(interchange, tiploc) {
        ChangeTime::Finite(minutes) => minutes,
        ChangeTime::NoInterchange => 0,
    }
}

/// Whether some change has less than [`TIGHT_CHANGE`] minutes to spare.
/// `extra` is the traveller's own extra change minutes.
#[must_use]
pub fn has_tight_change(rides: &[Ride<'_>], interchange: &InterchangeData, extra: u32) -> bool {
    rides.windows(2).any(|pair| {
        let needs = pair[1].walked + change_minutes(interchange, pair[1].from_tiploc) + extra;
        pair[1].departure_min < pair[0].arrival_min + needs + TIGHT_CHANGE
    })
}

/// When a journey runs, for [`fills`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Times {
    /// When it sets off, as listed: what ranks it, as its label is by.
    pub start: u32,
    /// Its first train's: a walk to it can start any time before.
    pub departure: u32,
    pub arrival: u32,
    pub changes: u32,
}

impl Times {
    /// `None` with no train.
    #[must_use]
    pub fn new(rides: &[Ride<'_>], (start, arrival): (u32, u32)) -> Option<Self> {
        Some(Self {
            start,
            departure: rides.first()?.departure_min,
            arrival,
            changes: u32::try_from(rides.len() - 1).unwrap_or(u32::MAX),
        })
    }

    const fn minutes(&self) -> u32 {
        self.arrival.saturating_sub(self.departure)
    }

    fn rank(&self, direction: Direction) -> (u32, u32, u32) {
        rank(direction, self.start, self.arrival, self.changes)
    }

    /// Whether it ranks above `best`.
    #[must_use]
    pub fn beats(&self, best: &Self, direction: Direction) -> bool {
        self.rank(direction) < best.rank(direction)
    }

    /// Whether it is over [`MAX_FILL_GAP`] after `best` (arrive-by: before).
    #[must_use]
    pub const fn far_from(&self, best: &Self, direction: Direction) -> bool {
        match direction {
            Direction::DepartAfter => self.departure > best.departure + MAX_FILL_GAP,
            Direction::ArriveBy => self.arrival + MAX_FILL_GAP < best.arrival,
        }
    }

    /// Whether it can fill a list with `best`: it leaves and arrives after it
    /// (arrive-by: before), or ranks above it, and it is neither
    /// [far from it](Self::far_from) nor longer by more than
    /// [`allowance_minutes`].
    #[must_use]
    pub fn fills(&self, best: &Self, direction: Direction) -> bool {
        let next = match direction {
            Direction::DepartAfter => {
                self.departure > best.departure && self.arrival > best.arrival
            }
            Direction::ArriveBy => self.departure < best.departure && self.arrival < best.arrival,
        };
        (next || self.beats(best, direction))
            && !self.far_from(best, direction)
            && self.minutes() <= best.minutes() + allowance_minutes(best.minutes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A walk of 25 minutes to a later train sets off before the best does,
    /// so it neither ranks above it nor is it an earlier train.
    #[test]
    fn a_walk_to_the_first_train_counts_in_what_beats_the_best() {
        let times = |start, departure, arrival| Times {
            start,
            departure,
            arrival,
            changes: 0,
        };
        let best = times(1127, 1127, 1149);
        assert!(!times(1112, 1137, 1144).fills(&best, Direction::ArriveBy));
        assert!(times(1130, 1137, 1144).fills(&best, Direction::ArriveBy));
        assert!(times(1090, 1115, 1144).fills(&best, Direction::ArriveBy));
    }
}
