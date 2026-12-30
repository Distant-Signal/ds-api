//! `/Trips/plan?results=options&count=` (DS-1223): up to that many options.
//!
//! First what [`diversify`](super::diversify) gives, so that no route is lost
//! by asking for a count: the Pareto set over (arrival, changes), always whole,
//! and other ways round. Then, while there is room, the best kind first:
//!
//! 1. **Another operator**, over the same line or not: the same search again
//!    without the operator of the best journey's longest ride, then without
//!    that one's too ([`MAX_OPERATOR_SEARCHES`]). `diversify` never finds
//!    these on a line they share, as it bans the line's stations.
//! 2. **More time to change**, when the best journey has a
//!    [tight change](has_tight_change) and every other option too.
//! 3. **The next departures** (arrive-by: the ones before), to fill up. They
//!    are marked, as they are no other way to go. [`Times::fills`] has their
//!    limits. One whose longest ride is on a train already kept is left out:
//!    another way to the same train.
//!
//! The first two keep to [`within_bound`] and to two changes more than the
//! fewest. Each search is one Connection Scan, and there are at most 27.

use schedule_query::{Connection, DsOperator, InterchangeData, OperatorId, OperatorMask};

use super::rides::{TIGHT_CHANGE, Times, change_minutes, has_tight_change, main_ride, rides_of};
use super::{
    Alternative, AlternativeKind, Choice, Direction, DiversifyOptions, OptionJourney, Profile,
    Protected, diversify_up_to, rank, within_bound,
};
use crate::restrictions::{OperatorMode, OperatorRule, Restrictions};

/// Searches without one more operator each.
const MAX_OPERATOR_SEARCHES: usize = 3;
/// Searches for the next departures: many find only another way to a train
/// already kept.
const MAX_DEPARTURE_SEARCHES: usize = 20;

/// What [`compare`] is asked for.
#[derive(Clone, Copy)]
pub struct CompareOptions<'a> {
    /// How many options.
    pub count: usize,
    /// No next departure leaves after this (arrive-by: arrives before it).
    pub until: Option<u32>,
    /// Whether to stop looking, asked before each search but `diversify`'s.
    pub stopped: &'a dyn Fn() -> bool,
}

fn uids<J: OptionJourney>(journey: &J) -> Vec<&str> {
    rides_of(journey).iter().map(|ride| ride.uid).collect()
}

/// Who runs the longest ride: read off `connections`, by booked times, as the
/// ride's may be live ones.
fn main_operator<J: OptionJourney>(journey: &J, connections: &[Connection]) -> Option<OperatorId> {
    let ride = main_ride(&rides_of(journey))?;
    let train = |c: &&Connection| c.uid == ride.uid;
    let near = connections.partition_point(|c| c.departure_min < ride.departure_min);
    let (before, after) = connections.split_at(near);
    after
        .iter()
        .take_while(|c| c.departure_min <= ride.arrival_min)
        .find(train)
        .or_else(|| before.iter().rev().find(train))
        .map(|c| c.operator)
        .filter(|operator| !operator.is_unknown())
}

/// The latest it can set off, `None` with no train.
fn sets_off<J: OptionJourney>(journey: &J, interchange: &InterchangeData) -> Option<u32> {
    let rides = rides_of(journey);
    let first = rides.first()?;
    Some(if first.walked == 0 {
        first.departure_min
    } else {
        let needs = first.walked + change_minutes(interchange, first.from_tiploc);
        first.departure_min.saturating_sub(needs)
    })
}

fn times<J: OptionJourney>(journey: &J) -> Option<Times> {
    Times::new(
        &rides_of(journey),
        (journey.departure_min(), journey.arrival_min()),
    )
}

fn best_of<'j, J: OptionJourney>(
    direction: Direction,
    journeys: impl Iterator<Item = &'j J>,
) -> Option<&'j J> {
    journeys.min_by_key(|journey| {
        rank(
            direction,
            journey.departure_min(),
            journey.arrival_min(),
            journey.changes(),
        )
    })
}

/// What [`compare`] measures the others against.
struct Against<'a, J> {
    options: &'a DiversifyOptions<'a>,
    asked: CompareOptions<'a>,
    /// The request's own restrictions.
    own: Restrictions,
    best: J,
    fewest_changes: u32,
    protected: Protected,
}

impl<J: OptionJourney> Against<'_, J> {
    fn profile(&self, journey: &J) -> Profile {
        Profile::of(journey, self.options.connections, self.options.interchange)
    }

    fn operator(&self, journey: &J) -> Option<OperatorId> {
        main_operator(journey, self.options.connections)
    }

    fn has_tight_change(&self, journey: &J) -> bool {
        has_tight_change(
            &rides_of(journey),
            self.options.interchange,
            self.own.change_extra_minutes(),
        )
    }

    /// Whether some choice near the best has no tight change.
    fn has_time_to_change(&self, choices: &[Choice<J>]) -> bool {
        choices
            .iter()
            .any(|choice| !self.has_tight_change(&choice.journey) && self.near(&choice.journey))
    }

    fn done(&self, choices: &[Choice<J>]) -> bool {
        choices.len() >= self.asked.count || (self.asked.stopped)()
    }

    fn near(&self, journey: &J) -> bool {
        within_bound(
            self.options.direction,
            (self.best.departure_min(), self.best.arrival_min()),
            (journey.departure_min(), journey.arrival_min()),
        )
    }

    /// Whether it can be an option at all, beside those `kept`.
    fn sane(&self, journey: &J, kept: &[Choice<J>]) -> bool {
        journey.changes() <= self.options.max_changes
            && journey.changes() <= self.fewest_changes + 2
            && !kept
                .iter()
                .any(|choice| uids(&choice.journey) == uids(journey))
            && !self.profile(journey).backtracks()
    }

    /// The request's restrictions and none of `avoided` either. `None` when
    /// those are all it wants.
    fn without(&self, avoided: &[OperatorId]) -> Option<Restrictions> {
        let mut rule = self
            .own
            .operator_rule()
            .cloned()
            .unwrap_or_else(|| OperatorRule::avoid(OperatorMask::default()).cif_trains_only());
        if rule.mode == OperatorMode::Only {
            let codes = rule.operators.codes();
            let trains = codes.iter().filter_map(|code| OperatorId::from_atoc(code));
            let trams = DsOperator::ALL.into_iter().map(OperatorId::ds);
            rule.operators = OperatorMask::of(trains.chain(trams).filter(|operator| {
                rule.operators.contains(*operator) && !avoided.contains(operator)
            }));
            if rule.operators.is_empty() {
                return None;
            }
        } else {
            for operator in avoided {
                rule.operators.insert(*operator);
            }
        }
        Some(self.own.clone().with_operator_rule(rule))
    }

    /// Kind 1: the best on other operators than the ones before.
    fn other_operators(
        &self,
        choices: &mut Vec<Choice<J>>,
        search: &mut impl FnMut(&Restrictions, Option<u32>) -> Option<J>,
    ) {
        let mut operator = self.operator(&self.best);
        // A route that ties with the best can rank above it.
        let journeys = choices.iter().map(|choice| &choice.journey);
        let mut avoided: Vec<OperatorId> = best_of(self.options.direction, journeys)
            .and_then(|top| self.operator(top))
            .filter(|top| Some(*top) != operator)
            .into_iter()
            .collect();
        for _ in 0..MAX_OPERATOR_SEARCHES {
            let Some(last) = operator.filter(|operator| !avoided.contains(operator)) else {
                return;
            };
            if self.done(choices) {
                return;
            }
            avoided.push(last);
            let Some(journey) = self
                .without(&avoided)
                .and_then(|restrictions| search(&restrictions, None))
                .filter(|journey| self.near(journey))
            else {
                return;
            };
            operator = self.operator(&journey);
            let Some(found) = operator else { return };
            let known = choices.iter().any(|choice| {
                self.operator(&choice.journey) == operator
                    && self
                        .profile(&choice.journey)
                        .similar(&self.profile(&journey), &self.protected)
            });
            if !known && self.sane(&journey, choices) {
                choices.push(marked(journey, AlternativeKind::OtherOperator(found)));
            }
        }
    }

    /// Kind 2.
    fn more_time_to_change(
        &self,
        choices: &mut Vec<Choice<J>>,
        search: &mut impl FnMut(&Restrictions, Option<u32>) -> Option<J>,
    ) {
        if self.done(choices) || self.has_time_to_change(choices) {
            return;
        }
        let restrictions = self
            .own
            .clone()
            .with_change_extra_minutes(self.own.change_extra_minutes() + TIGHT_CHANGE);
        if let Some(journey) = search(&restrictions, None)
            && self.near(&journey)
            && self.sane(&journey, choices)
        {
            choices.push(marked(journey, AlternativeKind::MoreTimeToChange));
        }
    }

    /// Kind 3.
    fn next_departures(
        &self,
        choices: &mut Vec<Choice<J>>,
        search: &mut impl FnMut(&Restrictions, Option<u32>) -> Option<J>,
    ) {
        let direction = self.options.direction;
        let past = |journey: &J, bound: Option<u32>| match direction {
            Direction::DepartAfter => sets_off(journey, self.options.interchange)
                .map(|start| start.max(bound.unwrap_or(0)) + 1),
            Direction::ArriveBy => journey
                .arrival_min()
                .min(bound.unwrap_or(u32::MAX))
                .checked_sub(1),
        };
        let past_until = |times: &Times| {
            self.asked.until.is_some_and(|until| match direction {
                Direction::DepartAfter => times.departure > until,
                Direction::ArriveBy => times.arrival < until,
            })
        };
        // The best so far, another operator's maybe, and which choice it is
        // once a next departure is.
        let top = best_of(direction, choices.iter().map(|choice| &choice.journey));
        let Some((top, mut best)) = top.and_then(|top| Some((top, times(top)?))) else {
            return;
        };
        let mut better = None;
        let mut bound = past(top, None);
        for _ in 0..MAX_DEPARTURE_SEARCHES {
            let Some(at) = bound.filter(|_| !self.done(choices)) else {
                return;
            };
            let Some(journey) = search(&self.own, Some(at)) else {
                return;
            };
            // A walk is found from every minute on.
            let Some(found) = times(&journey) else {
                return;
            };
            if found.far_from(&best, direction) || past_until(&found) {
                return;
            }
            bound = past(&journey, Some(at));
            if !found.fills(&best, direction) {
                continue;
            }
            // Beside one that beats the best, a better one still is no choice.
            let beats = found.beats(&best, direction);
            let beaten = better
                .filter(|_| beats)
                .map(|at: usize| (at, choices.remove(at)));
            let uid = |journey: &J| main_ride(&rides_of(journey)).map(|ride| ride.uid.to_string());
            let ride = uid(&journey);
            let new = !choices.iter().any(|choice| uid(&choice.journey) == ride)
                && self.sane(&journey, choices);
            let mut at = beaten.as_ref().map_or(choices.len(), |(at, _)| *at);
            if new {
                if beats {
                    // Its own operator is no other one now, and with time to
                    // change no option has more. Those come before it.
                    let other = self.operator(&journey).map(AlternativeKind::OtherOperator);
                    let tight = self.has_tight_change(&journey);
                    let more = (!tight).then_some(AlternativeKind::MoreTimeToChange);
                    let count = choices.len();
                    choices.retain(|choice| {
                        let kind = choice.alternative.as_ref().map(|a| a.kind);
                        kind.is_none() || kind != other && kind != more
                    });
                    at -= count - choices.len();
                    // The one it beats may be the only one with that time.
                    let wanted = tight && !self.has_time_to_change(choices);
                    let roomy = beaten.map(|(_, choice)| choice.journey);
                    if let Some(roomy) =
                        roomy.filter(|one| wanted && !self.has_tight_change(one) && self.near(one))
                    {
                        choices.insert(at, marked(roomy, AlternativeKind::MoreTimeToChange));
                        at += 1;
                    }
                }
                choices.insert(at, marked(journey, AlternativeKind::NextDeparture));
                if beats {
                    (best, better) = (found, Some(at));
                }
            } else if let Some((at, choice)) = beaten {
                choices.insert(at, choice);
            }
        }
    }
}

const fn marked<J>(journey: J, kind: AlternativeKind) -> Choice<J> {
    Choice {
        journey,
        alternative: Some(Alternative {
            via_tiploc: None,
            kind,
        }),
    }
}

/// `base` (a Pareto set, in its own order, never cut) and what else is worth
/// comparing, up to `asked.count` in all. See the module doc.
/// `search(restrictions, bound)` is the best journey under `restrictions`,
/// leaving from (arrive-by: arriving by) `bound`, or the request's own time.
pub fn compare<J: OptionJourney + Clone>(
    base: Vec<J>,
    options: &DiversifyOptions<'_>,
    asked: CompareOptions<'_>,
    mut search: impl FnMut(&Restrictions, Option<u32>) -> Option<J>,
) -> Vec<Choice<J>> {
    let Some(best) = best_of(options.direction, base.iter()).cloned() else {
        return Vec::new();
    };
    let against = Against {
        options,
        asked,
        own: options.restrictions.cloned().unwrap_or_default(),
        best,
        fewest_changes: base.iter().map(OptionJourney::changes).min().unwrap_or(0),
        protected: Protected::new(options.interchange, &options.protected),
    };
    let mut choices = diversify_up_to(base, options, asked.count, |bans| search(bans, None));
    against.other_operators(&mut choices, &mut search);
    against.more_time_to_change(&mut choices, &mut search);
    against.next_departures(&mut choices, &mut search);
    choices
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use chrono::NaiveDate;

    use super::*;
    use crate::{
        ArriveByOptions, RaptorJourney, RaptorOptions, ScanOptions, StagedOptions,
        raptor_arrive_by, raptor_search_restricted, raptor_staged, scan_connections_arrive_by,
        scan_connections_restricted, scan_staged,
    };

    fn operator(code: &str) -> OperatorId {
        OperatorId::from_atoc(code).expect("an operator")
    }

    /// `uid`, run by `code`, calling at `stops` (TIPLOC, minute) in order.
    fn train(uid: &str, code: &str, stops: &[(&str, u32)]) -> Vec<Connection> {
        stops
            .windows(2)
            .map(|pair| Connection {
                operator: operator(code),
                uid: uid.into(),
                from_tiploc: pair[0].0.into(),
                to_tiploc: pair[1].0.into(),
                departure_min: pair[0].1,
                arrival_min: pair[1].1,
                working_departure_min: pair[0].1,
                working_arrival_min: pair[1].1,
                can_board: true,
                can_alight: true,
            })
            .collect()
    }

    /// Every stop its own station, with five minutes to change.
    fn interchange() -> InterchangeData {
        let stops = ["L", "S", "T", "C", "D", "M"].map(String::from);
        InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: stops.iter().map(|s| (s.clone(), s.clone())).collect(),
            crs_to_tiplocs: stops.iter().map(|s| (s.clone(), vec![s.clone()])).collect(),
            fixed_links_from_crs: HashMap::new(),
        }
    }

    fn asked(count: usize, stopped: &dyn Fn() -> bool) -> CompareOptions<'_> {
        CompareOptions {
            count,
            until: None,
            stopped,
        }
    }

    /// The options from L to M, each as its trains and why it is there, and
    /// the searches they took. Leaving at 09:00, or arriving by `by`.
    fn found(
        trains: &[Vec<Connection>],
        by: Option<u32>,
        own: Option<&Restrictions>,
        count: usize,
    ) -> (Vec<(String, Option<AlternativeKind>)>, usize) {
        found_with(trains, by, own, asked(count, &|| false))
    }

    fn found_with(
        trains: &[Vec<Connection>],
        by: Option<u32>,
        own: Option<&Restrictions>,
        asked: CompareOptions<'_>,
    ) -> (Vec<(String, Option<AlternativeKind>)>, usize) {
        let mut connections = trains.concat();
        connections.sort_by_key(|c| c.departure_min);
        let interchange = interchange();
        let (from, to) = (vec!["L".to_string()], vec!["M".to_string()]);
        let date = NaiveDate::from_ymd_opt(2026, 10, 30).expect("a date");
        let arrive_by = |arrive_by_min| ArriveByOptions {
            connections: &connections,
            interchange: &interchange,
            from_tiplocs: &from,
            waypoints: &[],
            to_tiplocs: &to,
            vias: None,
            arrive_by_min,
            date,
        };
        let base = match by {
            Some(by) => raptor_arrive_by(arrive_by(by), None, own, 6),
            None => raptor_search_restricted(
                RaptorOptions {
                    connections: &connections,
                    interchange: &interchange,
                    from_tiplocs: &from,
                    to_tiplocs: &to,
                    departure_min: 540,
                    date,
                    max_rounds: 6,
                },
                None,
                own,
            ),
        };
        let mut searches = 0;
        let choices = compare(
            base,
            &DiversifyOptions {
                connections: &connections,
                interchange: &interchange,
                restrictions: own,
                protected: [from.clone(), to.clone()].concat(),
                direction: match by {
                    Some(_) => Direction::ArriveBy,
                    None => Direction::DepartAfter,
                },
                max_changes: 4,
            },
            asked,
            |restrictions, bound| {
                searches += 1;
                match by {
                    Some(by) => scan_connections_arrive_by(
                        arrive_by(bound.unwrap_or(by)),
                        None,
                        Some(restrictions),
                    ),
                    None => scan_connections_restricted(
                        ScanOptions {
                            connections: &connections,
                            interchange: &interchange,
                            from_tiplocs: &from,
                            to_tiplocs: &to,
                            departure_min: bound.unwrap_or(540),
                            date,
                        },
                        None,
                        Some(restrictions),
                    ),
                }
                .map(RaptorJourney::from)
            },
        );
        let names = choices
            .iter()
            .map(|choice| {
                let kind = choice.alternative.as_ref().map(|a| a.kind);
                (uids(&choice.journey).join("+"), kind)
            })
            .collect();
        (names, searches)
    }

    fn named(list: &[(&str, Option<AlternativeKind>)]) -> Vec<(String, Option<AlternativeKind>)> {
        list.iter()
            .map(|(name, kind)| ((*name).to_string(), *kind))
            .collect()
    }

    /// FAST and three slower ways: another operator's train over the same
    /// line, and two other lines.
    fn three_ways() -> Vec<Vec<Connection>> {
        vec![
            train(
                "FAST",
                "VT",
                &[("L", 545), ("S", 600), ("T", 630), ("M", 660)],
            ),
            train("VIA_C", "VT", &[("L", 546), ("C", 610), ("M", 670)]),
            train("VIA_D", "VT", &[("L", 547), ("D", 615), ("M", 675)]),
            train(
                "RIVAL",
                "LM",
                &[("L", 548), ("S", 610), ("T", 650), ("M", 700)],
            ),
        ]
    }

    #[test]
    fn what_is_found_without_a_count_comes_first_then_another_operator() {
        let rival = Some(AlternativeKind::OtherOperator(operator("LM")));
        let route = Some(AlternativeKind::Route);
        let all = [
            ("FAST", None),
            ("VIA_C", route),
            ("VIA_D", route),
            ("RIVAL", rival),
        ];
        for count in 1..=4 {
            assert_eq!(
                found(&three_ways(), None, None, count).0,
                named(&all[..count]),
                "{count}"
            );
        }
    }

    #[test]
    fn a_request_for_one_operator_gets_no_other() {
        let of = |code| OperatorMask::of([operator(code)]);
        let only = Restrictions::default().with_operator_rule(OperatorRule::only(of("VT")));
        let route = Some(AlternativeKind::Route);
        assert_eq!(
            found(&three_ways(), None, Some(&only), 5).0,
            named(&[("FAST", None), ("VIA_C", route), ("VIA_D", route)])
        );
        // One it avoids stays avoided while others are.
        let mut trains = three_ways();
        trains.push(train("THIRD", "GR", &[("L", 549), ("S", 612), ("M", 702)]));
        let avoid = Restrictions::default().with_operator_rule(OperatorRule::avoid(of("LM")));
        let options = found(&trains, None, Some(&avoid), 4).0;
        let third = Some(AlternativeKind::OtherOperator(operator("GR")));
        assert_eq!(options[3], named(&[("THIRD", third)])[0]);
        // Asked for two, the other of them.
        let two = OperatorMask::of(["VT", "GR"].map(operator));
        let only = Restrictions::default().with_operator_rule(OperatorRule::only(two));
        assert_eq!(found(&trains, None, Some(&only), 4).0, options);
    }

    /// The way by C ties with the best and leaves later, so it is the best of
    /// the list, and mostly on LM: an LM option is no other one.
    #[test]
    fn another_operator_is_not_that_of_a_route_which_beats_the_best() {
        let trains = [
            train("IN1", "VT", &[("L", 545), ("S", 630)]),
            train("ON", "VT", &[("S", 650), ("M", 660)]),
            train("BYC", "LM", &[("L", 555), ("C", 640)]),
            train("ON2", "VT", &[("C", 650), ("M", 660)]),
            train("LM1", "LM", &[("L", 550), ("S", 640)]),
            train("LM2", "LM", &[("S", 655), ("M", 670)]),
        ];
        let route = Some(AlternativeKind::Route);
        assert_eq!(
            found(&trains, None, None, 5).0,
            named(&[("IN1+ON", None), ("BYC+ON2", route)])
        );
    }

    /// IN1 has 8 minutes to catch ON, IN2 has 20. IN3 has 16 and leaves
    /// later still, so beside it IN2 is no option.
    #[test]
    fn more_time_to_change_goes_once_the_best_has_it() {
        let next = Some(AlternativeKind::NextDeparture);
        let more = Some(AlternativeKind::MoreTimeToChange);
        let on = [("S", 640), ("C", 650), ("M", 665)];
        let trains = [
            train("IN1", "VT", &[("L", 545), ("S", 632)]),
            train("IN2", "VT", &[("L", 547), ("C", 630)]),
            train("ON", "VT", &on),
        ];
        let tight = [("IN1+ON", None), ("IN2+ON", more)];
        assert_eq!(found(&trains, None, None, 5).0, named(&tight));
        let later = [
            &trains[..],
            &[train("IN3", "VT", &[("L", 565), ("C", 634)])],
        ]
        .concat();
        assert_eq!(
            found(&later, None, None, 5).0,
            named(&[("IN1+ON", None), ("IN3+ON", next)])
        );
        // IN4 leaves last, and has 7: then IN3 is the one with more time.
        let last = [&later[..], &[train("IN4", "VT", &[("L", 570), ("C", 643)])]].concat();
        assert_eq!(
            found(&last, None, None, 5).0,
            named(&[("IN1+ON", None), ("IN3+ON", more), ("IN4+ON", next)])
        );
        // Not when the first option has time: IN2, without IN1.
        assert_eq!(
            found(&last[1..], None, None, 5).0,
            named(&[("IN2+ON", None), ("IN4+ON", next)])
        );
    }

    #[test]
    fn a_slow_operator_is_no_option() {
        let trains = [
            train("FAST", "VT", &[("L", 545), ("S", 600), ("M", 660)]),
            train("CRAWL", "LM", &[("L", 548), ("S", 650), ("M", 719)]),
        ];
        // Only as the next departure.
        let next = Some(AlternativeKind::NextDeparture);
        let both = [("FAST", None), ("CRAWL", next)];
        assert_eq!(found(&trains, None, None, 5).0, named(&both));
    }

    /// With one way to go, the next trains, however far off. Not another way
    /// to a train already there: BUS2 meets the same MAIN2 as BUS1.
    #[test]
    fn the_next_departures_fill_the_list() {
        let next = Some(AlternativeKind::NextDeparture);
        let trains = [
            train("DIRECT", "VT", &[("L", 545), ("M", 660)]),
            train("BUS1", "VT", &[("L", 700), ("S", 710)]),
            train("BUS2", "VT", &[("L", 710), ("S", 720)]),
            train("MAIN2", "VT", &[("S", 730), ("M", 800)]),
            train("NIGHT", "VT", &[("L", 1300), ("M", 1400)]),
        ];
        // Three hours on is a normal gap in the country, twelve is no choice.
        let both = [("DIRECT", None), ("BUS1+MAIN2", next)];
        assert_eq!(found(&trains, None, None, 5).0, named(&both));
        assert_eq!(found(&trains, None, None, 1).0, named(&both[..1]));
        assert_eq!(
            found(&trains, Some(1400), None, 5).0,
            named(&[("NIGHT", None)])
        );
    }

    #[test]
    fn a_departure_that_takes_far_longer_does_not_fill_the_list() {
        let next = Some(AlternativeKind::NextDeparture);
        // The best takes 115 minutes, so the most is 57 more.
        let trains = [
            train("BEST", "VT", &[("L", 545), ("M", 660)]),
            train("SLOWER", "VT", &[("L", 600), ("M", 772)]),
            train("CRAWL", "VT", &[("L", 610), ("M", 783)]),
            train("AGAIN", "VT", &[("L", 700), ("M", 815)]),
        ];
        assert_eq!(
            found(&trains, None, None, 5).0,
            named(&[("BEST", None), ("SLOWER", next), ("AGAIN", next)])
        );
        // Arriving by, the ones before.
        assert_eq!(
            found(&trains, Some(900), None, 5).0,
            named(&[("AGAIN", None), ("SLOWER", next), ("BEST", next)])
        );
    }

    /// No later train arrives with the best one and no earlier one leaves
    /// with it, unless it is the better of the two.
    #[test]
    fn a_departure_that_fills_the_list_is_a_later_or_an_earlier_one() {
        let next = Some(AlternativeKind::NextDeparture);
        let trains = [
            train("BEST", "VT", &[("L", 545), ("M", 660)]),
            train("IN", "VT", &[("L", 550), ("S", 600)]),
            train("ON", "VT", &[("S", 610), ("M", 660)]),
        ];
        assert_eq!(found(&trains, None, None, 5).0, named(&[("BEST", None)]));
        // As direct, and it leaves later.
        let trains = [
            train("BEST", "VT", &[("L", 545), ("M", 660)]),
            train("QUICK", "VT", &[("L", 555), ("M", 660)]),
        ];
        assert_eq!(
            found(&trains, None, None, 5).0,
            named(&[("BEST", None), ("QUICK", next)])
        );
        // Of several that do, the last one, and what follows comes after it.
        let trains = [
            train("IN1", "VT", &[("L", 545), ("S", 630)]),
            train("IN2", "VT", &[("L", 555), ("S", 632)]),
            train("IN3", "VT", &[("L", 565), ("S", 634)]),
            train("ON", "VT", &[("S", 650), ("M", 660)]),
            train("NEXT", "VT", &[("L", 600), ("S", 670)]),
            train("ON2", "VT", &[("S", 680), ("M", 700)]),
        ];
        assert_eq!(
            found(&trains, None, None, 5).0,
            named(&[("IN1+ON", None), ("IN3+ON", next), ("NEXT+ON2", next)])
        );
        // One that beats the best is mostly on LM: an LM option is no other.
        let trains = [
            train("IN1", "VT", &[("L", 545), ("S", 630)]),
            train("ON", "VT", &[("S", 650), ("M", 660)]),
            train("LM1", "LM", &[("L", 550), ("S", 640)]),
            train("LM2", "LM", &[("S", 655), ("M", 670)]),
            train("LM3", "LM", &[("L", 560), ("S", 641)]),
        ];
        assert_eq!(found(&trains, None, None, 2).0[1].0, "LM1+LM2".to_string());
        assert_eq!(
            found(&trains, None, None, 5).0,
            named(&[("IN1+ON", None), ("LM3+ON", next)])
        );
        // Nor beside another operator's that beats the best.
        let trains = [
            train("IN1", "VT", &[("L", 545), ("S", 630)]),
            train("ON", "VT", &[("S", 650), ("M", 660)]),
            train("IN2", "VT", &[("L", 555), ("S", 632)]),
            train("LM1", "LM", &[("L", 565), ("S", 634)]),
            train("LM2", "LM", &[("S", 651), ("M", 660)]),
        ];
        let lm = Some(AlternativeKind::OtherOperator(operator("LM")));
        assert_eq!(
            found(&trains, None, None, 5).0,
            named(&[("IN1+ON", None), ("LM1+LM2", lm)])
        );
        let trains = [
            train("BEST", "VT", &[("L", 600), ("S", 640), ("M", 700)]),
            train("SAME", "VT", &[("L", 600), ("M", 690)]),
        ];
        let options = found(&trains, Some(705), None, 5).0;
        assert_eq!(options.len(), 1, "{options:?}");
    }

    /// THRU carries on through the waypoint: one train of 90 minutes, longer
    /// than ON's 60, and no change there.
    #[test]
    fn a_train_that_carries_on_through_a_waypoint_is_one_ride() {
        let next = Some(AlternativeKind::NextDeparture);
        let trains = [
            train("THRU", "VT", &[("L", 545), ("S", 590), ("T", 635)]),
            train("ON", "LM", &[("T", 650), ("M", 710)]),
            train("IN2", "VT", &[("L", 546), ("S", 600), ("T", 648)]),
            train("ON2", "VT", &[("T", 655), ("M", 730)]),
        ];
        let mut connections = trains.concat();
        connections.sort_by_key(|c| c.departure_min);
        let interchange = interchange();
        let [from, by, to] = ["L", "S", "M"].map(|stop| vec![stop.to_string()]);
        let waypoints = [by];
        let staged = StagedOptions {
            connections: &connections,
            interchange: &interchange,
            from_tiplocs: &from,
            waypoints: &waypoints,
            to_tiplocs: &to,
            vias: None,
            date: NaiveDate::from_ymd_opt(2026, 10, 30).expect("a date"),
        };
        let choices = compare(
            raptor_staged(&staged, 540, 6, None, None),
            &DiversifyOptions {
                connections: &connections,
                interchange: &interchange,
                restrictions: None,
                protected: ["L", "S", "M"].map(String::from).to_vec(),
                direction: Direction::DepartAfter,
                max_changes: 4,
            },
            asked(5, &|| false),
            |restrictions, bound| {
                scan_staged(&staged, bound.unwrap_or(540), None, Some(restrictions))
            },
        );
        let found: Vec<_> = choices
            .iter()
            .map(|choice| {
                let kind = choice.alternative.as_ref().map(|a| a.kind);
                (uids(&choice.journey).join("+"), kind)
            })
            .collect();
        assert_eq!(found, named(&[("THRU+ON", None), ("IN2+ON2", next)]));
    }

    #[test]
    fn a_tight_change_has_an_option_with_more_time() {
        let trains = [
            train("FIRST", "VT", &[("L", 545), ("S", 600)]),
            // Five minutes are needed: two to spare, then twelve.
            train("TIGHT", "VT", &[("S", 607), ("M", 660)]),
            train("ROOMY", "VT", &[("S", 617), ("M", 670)]),
        ];
        let roomy = Some(AlternativeKind::MoreTimeToChange);
        assert_eq!(
            found(&trains, None, None, 5).0,
            named(&[("FIRST+TIGHT", None), ("FIRST+ROOMY", roomy)])
        );
        // Not when one option has the time already.
        let mut trains = trains.to_vec();
        trains.push(train("SLOW", "VT", &[("L", 546), ("M", 680)]));
        let options = found(&trains, None, None, 5).0;
        assert!(
            options.iter().all(|(_, kind)| *kind != roomy),
            "{options:?}"
        );
    }

    #[test]
    fn a_full_list_takes_no_search_and_the_pareto_set_is_never_cut() {
        let mut trains = vec![train("SLOW", "VT", &[("L", 546), ("M", 680)])];
        trains.push(train("IN", "VT", &[("L", 545), ("S", 600)]));
        trains.push(train("ON", "VT", &[("S", 610), ("M", 650)]));
        for count in [1, 2] {
            let (options, searches) = found(&trains, None, None, count);
            assert_eq!(options, named(&[("SLOW", None), ("IN+ON", None)]));
            assert_eq!(searches, 0);
        }
    }

    /// Out of time, what a request with no count gets, and what was found.
    #[test]
    fn a_search_that_is_stopped_keeps_what_it_has() {
        let route = Some(AlternativeKind::Route);
        let routes = [("FAST", None), ("VIA_C", route), ("VIA_D", route)];
        let stopped = asked(5, &|| true);
        let options = found_with(&three_ways(), None, None, stopped).0;
        assert_eq!(options, named(&routes));
        let asks = std::cell::Cell::new(0);
        let after_one = || asks.replace(asks.get() + 1) >= 1;
        let options = found_with(&three_ways(), None, None, asked(5, &after_one)).0;
        assert_eq!(options.len(), 4, "{options:?}");
    }

    #[test]
    fn no_departure_fills_the_list_from_past_the_time_given() {
        let trains = [
            train("ONE", "VT", &[("L", 600), ("M", 660)]),
            train("TWO", "VT", &[("L", 630), ("M", 690)]),
            train("THREE", "VT", &[("L", 660), ("M", 720)]),
        ];
        let names = |by, until| {
            let asked = CompareOptions {
                until: Some(until),
                ..asked(5, &|| false)
            };
            let options = found_with(&trains, by, None, asked).0;
            let names: Vec<String> = options.into_iter().map(|(name, _)| name).collect();
            names.join(" ")
        };
        assert_eq!(names(None, 659), "ONE TWO");
        assert_eq!(names(None, 660), "ONE TWO THREE");
        assert_eq!(names(Some(720), 661), "THREE TWO");
        assert_eq!(names(Some(720), 660), "THREE TWO ONE");
    }

    #[test]
    fn there_are_never_more_than_27_searches() {
        // A bus a minute, all to the last train.
        let mut trains: Vec<Vec<Connection>> = (0..60)
            .map(|n| train(&format!("BUS{n}"), "VT", &[("L", 545 + n), ("S", 550 + n)]))
            .collect();
        trains.push(train("LAST", "VT", &[("S", 700), ("M", 900)]));
        let (options, searches) = found(&trains, None, None, 5);
        assert_eq!(options.len(), 1);
        assert!(searches <= 27, "{searches}");
    }
}
