//! `trip_planner::departures` over the crate's own searches, as `api` runs it.

use chrono::NaiveDate;
use schedule_query::{
    ChangeTime, Connection, InterchangeData, LinkWindow, links_in_lookup_order, minimum_change_time,
};
use trip_planner::options::Direction;
use trip_planner::{
    ArriveByOptions, Candidate, ConnectionOverlay, Departures, DeparturesOptions, DirectBound,
    DirectOptions, JourneyLeg, RaptorJourney, RaptorOptions, TransferLeg, departures,
    direct_journeys, latest_departures_by_trips_from, link_times, raptor_arrive_by_or_earlier,
    raptor_search_restricted,
};

pub(crate) struct Plan<'a> {
    pub(crate) connections: &'a [Connection],
    pub(crate) interchange: &'a InterchangeData,
    pub(crate) from: &'a [String],
    pub(crate) to: &'a [String],
    pub(crate) date: NaiveDate,
    pub(crate) overlay: Option<&'a ConnectionOverlay>,
    pub(crate) max_changes: u32,
}

impl Plan<'_> {
    fn candidate(&self, journey: RaptorJourney) -> Candidate<RaptorJourney> {
        let rides: Vec<String> = journey
            .legs
            .iter()
            .filter_map(|leg| match leg {
                JourneyLeg::Train(train) => Some(train.uid.clone()),
                JourneyLeg::Transfer(_) => None,
            })
            .collect();
        let train = journey
            .legs
            .iter()
            .enumerate()
            .find_map(|(at, leg)| match leg {
                JourneyLeg::Train(train) => Some((at, train)),
                JourneyLeg::Transfer(_) => None,
            });
        let start = train.map(|(at, train)| {
            let change = match minimum_change_time(self.interchange, &train.from_tiploc) {
                ChangeTime::Finite(minutes) if at > 0 => minutes,
                _ => 0,
            };
            self.latest_start(&journey.legs[..at], train.departure_min - change)
        });
        Candidate {
            start,
            arrival: journey.arrival_min,
            takes: journey.arrival_min - journey.departure_min,
            changes: journey.changes,
            transfers: journey.legs.len() - rides.len(),
            rides,
            journey,
        }
    }

    /// Whether `walk` can be taken from `at`, in as many minutes.
    pub(crate) fn runs(&self, walk: &TransferLeg, at: u32) -> bool {
        let window = LinkWindow::new(self.date, at);
        let crs = |tiploc: &String| &self.interchange.tiploc_to_crs[tiploc];
        links_in_lookup_order(self.interchange, crs(&walk.from_tiploc))
            .iter()
            .any(|link| {
                link.to_crs == *crs(&walk.to_tiploc)
                    && link.minutes == walk.minutes
                    && window.applies(link)
            })
    }

    /// The latest start of `walks`, one after the other, that ends by `by`
    /// with each still running, in the same minutes.
    fn latest_start(&self, walks: &[JourneyLeg], by: u32) -> u32 {
        let walks: Vec<&TransferLeg> = walks
            .iter()
            .filter_map(|leg| match leg {
                JourneyLeg::Transfer(walk) => Some(walk),
                JourneyLeg::Train(_) => None,
            })
            .collect();
        let total: u32 = walks.iter().map(|walk| walk.minutes.unsigned_abs()).sum();
        let runs = |start: u32| {
            let mut at = start;
            walks.iter().all(|walk| {
                let from = at;
                at += walk.minutes.unsigned_abs();
                self.runs(walk, from)
            })
        };
        let last = by - total;
        (0..=last).rev().find(|start| runs(*start)).unwrap_or(last)
    }

    /// One `options` search from (to) `at`, as far as `limit`.
    pub(crate) fn search(
        &self,
        direction: Direction,
        at: u32,
        limit: Option<u32>,
    ) -> Vec<Candidate<RaptorJourney>> {
        let found = match direction {
            Direction::DepartAfter => raptor_search_restricted(
                RaptorOptions {
                    connections: limit.map_or(self.connections, |limit| {
                        let end = self
                            .connections
                            .partition_point(|c| c.departure_min < limit);
                        &self.connections[..end]
                    }),
                    interchange: self.interchange,
                    from_tiplocs: self.from,
                    to_tiplocs: self.to,
                    departure_min: at,
                    date: self.date,
                    max_rounds: self.max_changes + 2,
                },
                self.overlay,
                None,
            ),
            Direction::ArriveBy => {
                let options = ArriveByOptions {
                    connections: self.connections,
                    interchange: self.interchange,
                    from_tiplocs: self.from,
                    waypoints: &[],
                    to_tiplocs: self.to,
                    vias: None,
                    arrive_by_min: at,
                    date: self.date,
                };
                let latest = latest_departures_by_trips_from(
                    &options,
                    limit.unwrap_or(0),
                    self.overlay,
                    None,
                    self.max_changes + 1,
                );
                raptor_arrive_by_or_earlier(&options, self.overlay, None, &latest)
            }
        };
        found
            .into_iter()
            .filter(|journey| journey.changes <= self.max_changes)
            .map(|journey| self.candidate(journey))
            .collect()
    }

    /// Every direct train from (to) `bound`.
    pub(crate) fn direct(&self, direction: Direction, bound: u32) -> Vec<Candidate<RaptorJourney>> {
        direct_journeys(
            &DirectOptions {
                connections: self.connections,
                from_tiplocs: self.from,
                to_tiplocs: self.to,
            },
            match direction {
                Direction::DepartAfter => DirectBound::DepartAfter(bound),
                Direction::ArriveBy => DirectBound::ArriveBy(bound),
            },
            usize::MAX,
            self.overlay,
            None,
        )
        .into_iter()
        .map(|journey| self.candidate(journey.into()))
        .collect()
    }

    pub(crate) fn link_times(&self, direction: Direction) -> Vec<u32> {
        let end = match direction {
            Direction::DepartAfter => self.from,
            Direction::ArriveBy => self.to,
        };
        link_times(self.interchange, end, self.date, direction)
    }

    pub(crate) fn departures(&self, options: &DeparturesOptions<'_>) -> Departures<RaptorJourney> {
        let direct = self.direct(options.direction, options.bound);
        let Ok(found) = departures(options, direct, |at, limit| {
            Ok::<_, std::convert::Infallible>(self.search(options.direction, at, limit))
        });
        found
    }
}
