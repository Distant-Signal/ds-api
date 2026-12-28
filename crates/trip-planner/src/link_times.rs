//! When the fixed links at one end of a journey start or stop running: the
//! times [`crate::departures`] has to search at besides its own.
//!
//! A search from minute `t` takes a link from the origin at `t` or not at
//! all: it doesn't wait for one to open. So a link that opens at 06:00 brings
//! journeys no search before 06:00 finds. The same goes for a link further
//! on, reached by others, at its opening less the minutes to get to it. Going
//! back from the time to arrive by, it is the last start of a link into the
//! destination that brings journeys.
//!
//! A link half-way, reached by train, needs none of this: the train fixes the
//! time it is reached at, whatever time is searched.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap};

use chrono::NaiveDate;
use schedule_query::{FixedLink, InterchangeData, LinkWindow, links_in_lookup_order};

use crate::options::Direction;

const DAY_MINUTES: u32 = 1440;

/// The furthest from the end of the journey, in minutes, a link is looked
/// for.
const FURTHEST_MINUTES: u32 = 120;

/// The times to search at, ascending, for the links that start a journey from
/// `tiplocs` (arrive-by: that end one there) on `date` and the day after.
#[must_use]
pub fn link_times(
    interchange: &InterchangeData,
    tiplocs: &[String],
    date: NaiveDate,
    direction: Direction,
) -> Vec<u32> {
    let mut links: HashMap<&str, Vec<(&str, u32, &FixedLink)>> = HashMap::new();
    let minutes = |link: &FixedLink| u32::try_from(link.minutes).unwrap_or(0);
    let ends: BTreeSet<&str> = tiplocs
        .iter()
        .filter_map(|tiploc| interchange.tiploc_to_crs.get(tiploc))
        .flat_map(|crs| {
            // A link leads to a station group by its public code.
            std::iter::once(crs).chain(interchange.station_of_crs.get(crs))
        })
        .map(String::as_str)
        .collect();
    if direction == Direction::ArriveBy {
        for from in interchange.fixed_links_from_crs.keys() {
            for link in links_in_lookup_order(interchange, from) {
                links
                    .entry(link.to_crs.as_str())
                    .or_default()
                    .push((from, minutes(link), link));
            }
        }
    }
    let mut from = |crs: &str| -> Vec<(&str, u32, &FixedLink)> {
        match direction {
            Direction::DepartAfter => links_in_lookup_order(interchange, crs)
                .into_iter()
                .map(|link| (link.to_crs.as_str(), minutes(link), link))
                .collect(),
            Direction::ArriveBy => links.remove(crs).unwrap_or_default(),
        }
    };

    let mut times = BTreeSet::new();
    let mut known: HashMap<&str, u32> = ends.iter().map(|crs| (*crs, 0)).collect();
    let mut queue: BinaryHeap<Reverse<(u32, &str)>> =
        ends.iter().map(|crs| Reverse((0, *crs))).collect();
    while let Some(Reverse((away, crs))) = queue.pop() {
        if known.get(crs).is_some_and(|nearer| *nearer < away) {
            continue;
        }
        for (next, takes, link) in from(crs) {
            let reached = away + takes;
            let nearest = known.get(next).copied();
            // Past the first link, only the quickest way to each station.
            if takes == 0 || reached > FURTHEST_MINUTES {
                continue;
            }
            if away > 0 && nearest.is_some_and(|nearest| nearest < reached) {
                continue;
            }
            for at in turns(link, date, direction) {
                times.extend(match direction {
                    Direction::DepartAfter => at.checked_sub(away),
                    Direction::ArriveBy => Some(at + reached),
                });
            }
            if nearest.is_none_or(|nearest| reached < nearest) {
                known.insert(next, reached);
                queue.push(Reverse((reached, next)));
            }
        }
    }
    times.into_iter().collect()
}

/// The first minutes (arrive-by: the last) `link` can be started at.
pub(crate) fn turns(link: &FixedLink, date: NaiveDate, direction: Direction) -> Vec<u32> {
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

#[cfg(test)]
mod tests {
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

    fn times(links: &[(&str, &str, i32, &str, &str)], end: &str, direction: Direction) -> Vec<u32> {
        let date = NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
        link_times(&interchange(links), &[end.to_string()], date, direction)
    }

    #[test]
    fn a_link_is_searched_for_when_it_opens_and_before_it_closes() {
        let links = [("AAA", "BBB", 10, "0600", "2200")];
        let (after, by) = (Direction::DepartAfter, Direction::ArriveBy);
        assert_eq!(times(&links, "AAA", after), [360, 1800]);
        // The last leaves at 22:00.
        assert_eq!(times(&links, "BBB", by), [1330, 2770]);
        // Not from the other end.
        assert_eq!(times(&links, "BBB", after), Vec::<u32>::new());
        assert_eq!(times(&links, "AAA", by), Vec::<u32>::new());
        // One that always runs opens once, at the start of the day.
        assert_eq!(
            times(&[("AAA", "BBB", 10, "0000", "2359")], "AAA", after),
            [0]
        );
    }

    #[test]
    fn a_link_after_a_walk_is_searched_for_in_time_to_reach_it() {
        let links = [
            ("AAA", "BBB", 10, "0000", "2359"),
            ("BBB", "CCC", 5, "0600", "2200"),
            // No quicker than the way by BBB.
            ("DDD", "CCC", 5, "0700", "2200"),
            ("AAA", "DDD", 30, "0000", "2359"),
        ];
        assert_eq!(times(&links, "AAA", Direction::DepartAfter), [0, 350, 1790]);
        assert!(times(&links, "CCC", Direction::ArriveBy).contains(&1325));
    }
}
