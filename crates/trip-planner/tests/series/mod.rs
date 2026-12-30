//! `trip_planner::departures` over the crate's own searches, as `api` runs it.

use std::cell::OnceCell;

use chrono::NaiveDate;
use schedule_query::{
    ChangeTime, Connection, InterchangeData, LinkWindow, links_in_lookup_order, minimum_change_time,
};
use trip_planner::options::Direction;
use trip_planner::{
    ArriveByOptions, BeatsWalk, BeatsWalkOptions, Candidate, ConnectionOverlay, Departures,
    DeparturesOptions, DirectBound, DirectOptions, JourneyLeg, RaptorJourney, RaptorOptions,
    TransferLeg, Within, departures, direct_journeys, latest_departures_by_trips_from,
    raptor_arrive_by_waiting, raptor_search_waiting, trim,
};

#[derive(Clone, Copy)]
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
    fn candidate(&self, mut journey: RaptorJourney) -> Candidate<RaptorJourney> {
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
        if start.is_none() {
            // One that waits to start sets off once it can.
            journey.departure_min = self.latest_start(&journey.legs, journey.arrival_min);
        }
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
    fn runs(&self, walk: &TransferLeg, at: u32) -> bool {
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

    /// The latest start of `walks`, one after the other, that ends by `by`,
    /// each in the same minutes and waited for while it isn't running.
    fn latest_start(&self, walks: &[JourneyLeg], by: u32) -> u32 {
        walks.iter().rev().fold(by, |by, leg| match leg {
            JourneyLeg::Transfer(walk) => (0..=by - walk.minutes.unsigned_abs())
                .rev()
                .find(|start| self.runs(walk, *start))
                .unwrap_or(0),
            JourneyLeg::Train(_) => by,
        })
    }

    /// One `options` search from (to) `at`, as far as `within` says.
    pub(crate) fn search(
        &self,
        direction: Direction,
        at: u32,
        Within { limit, worst }: Within,
    ) -> Vec<Candidate<RaptorJourney>> {
        let found = match direction {
            Direction::DepartAfter => {
                let options = RaptorOptions {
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
                };
                trim::worst(worst, || raptor_search_waiting(options, self.overlay, None))
            }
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
                let latest = trim::worst(worst, || {
                    latest_departures_by_trips_from(
                        &options,
                        limit.unwrap_or(0),
                        self.overlay,
                        None,
                        self.max_changes + 1,
                    )
                });
                raptor_arrive_by_waiting(&options, self.overlay, None, &latest)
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

    pub(crate) fn beats_walk(
        &self,
        direction: Direction,
        stop: impl Fn() -> bool,
    ) -> Option<BeatsWalk> {
        let options = BeatsWalkOptions {
            connections: self.connections,
            overlay: self.overlay,
            interchange: self.interchange,
            restrictions: None,
            from_tiplocs: self.from,
            to_tiplocs: self.to,
            date: self.date,
            direction,
        };
        BeatsWalk::new(&options, stop)
    }

    pub(crate) fn departures(&self, options: &DeparturesOptions) -> Departures<RaptorJourney> {
        let direct = self.direct(options.direction, options.bound);
        let beats = OnceCell::new();
        let Ok(found) = departures(
            options,
            direct,
            |at, within| {
                Ok::<_, std::convert::Infallible>(self.search(options.direction, at, within))
            },
            |at, slack| {
                // Built only if a walk is found.
                beats
                    .get_or_init(|| self.beats_walk(options.direction, || false))
                    .as_ref()
                    .and_then(|known| known.next(at, slack, || false))
            },
        );
        found
    }
}
