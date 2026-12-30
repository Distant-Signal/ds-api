//! Regular journeys, phase 3 (distant-signal's
//! docs/superpowers/specs/2026-11-06-regular-journeys-design.md §6): the
//! day's train for an occurrence of a regular journey with a target, as the
//! plan sweep (`regular_plan_sweep`) chooses it and the journey page shows
//! it.
//!
//! An occurrence's plan lives on its `journeys` row:
//!
//! - `regular_plan`: a [`StoredPlan`], the choice, up to
//!   [`MAX_ALTERNATIVES`] alternatives, why it was chosen, and the train
//!   legs the sweep committed itself (`sweepLegIds`);
//! - `regular_plan_status`: `pending` (nothing planned yet: no timetable
//!   for the day, or the target already passed), `suggested` (remind mode:
//!   nothing committed), `committed` (auto mode committed it, or the owner
//!   accepted a suggestion) or `no_service` (no itinerary on a published
//!   day);
//! - `regular_plan_marker`: the schedule publish it was planned against;
//! - `regular_planned_at`: when, which the accept route checks.
//!
//! `regular_plan` also has `ownerEdits` ([`OwnerEdits`]) once the owner added,
//! edited or deleted a leg of the day. A pause and time away keep that day.
//! Every option stored is one that goes with those edits ([`PlanOption::fit`]),
//! without the legs they deleted, so that what the page shows, what the
//! notifier times and what an accept saves are the same.
//!
//! It has `looseTickets` ([`LooseTickets`]) while a withdrawn train's tickets
//! wait for the leg's next train.
//!
//! The choice ([`choose`]), in order: the itinerary whose trains are the
//! usual itinerary's; else one whose first train leaves within
//! [`SAME_OPERATOR_WINDOW_MINUTES`] of the usual first departure with the
//! same operator (the nearest); else the target's own best (earliest
//! arrival for `depart_after`, latest departure for `arrive_by`).

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, NaiveTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use sqlx::types::Json;

use crate::data::journey_alternatives::{self, Planned, SuggestionLeg};
use crate::data::journeys::{ItineraryLeg, LEG_KIND_TRAIN, LEG_KIND_UNTRACKED, UntrackedLeg};
use crate::data::regular_journeys::UsualItinerary;
use crate::data::trip_planning_itinerary::PlannedItinerary;

/// `journeys.regular_plan_status` (its CHECK constraint).
pub const STATUSES: [&str; 4] = ["pending", "suggested", "committed", "no_service"];

/// At most this many alternatives are kept besides the choice (DS-398:
/// four, up from two; the sweep looks at up to six trains).
pub const MAX_ALTERNATIVES: usize = 4;

/// How far the first train may leave from the usual first departure and
/// still count as "the same train" when the operator matches (a timetable
/// change gives a train a new UID).
pub const SAME_OPERATOR_WINDOW_MINUTES: i64 = 5;

/// One leg of a planned option: a train to track, or a Tube ride, bus or
/// walk saved as an untracked leg (as `POST /Journeys/itinerary` takes
/// it). Times are the timetable's (the booked plan).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(rename = "RegularPlanLeg")]
pub enum PlanLeg {
    Train {
        train_uid: String,
        service_date: NaiveDate,
        origin_crs: Option<String>,
        origin_name: Option<String>,
        destination_crs: Option<String>,
        destination_name: Option<String>,
        departure: DateTime<Utc>,
        arrival: DateTime<Utc>,
        operator: Option<String>,
        operator_name: Option<String>,
    },
    Untracked {
        #[ts(as = "crate::ts_values::TransitMode")]
        #[schemars(with = "crate::ts_values::TransitMode")]
        transit_mode: String,
        origin_name: Option<String>,
        destination_name: Option<String>,
        line_name: Option<String>,
        origin_stop_id: Option<String>,
        destination_stop_id: Option<String>,
        planned_departure: DateTime<Utc>,
        planned_arrival: DateTime<Utc>,
        /// The ride's timetable link, as `POST /Journeys/itinerary` takes it
        /// (`transitLineId` without the network in front); left out when the
        /// ride isn't from a transit network's timetable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        transit_network: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        transit_line_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        headsign: Option<String>,
    },
}

impl PlanLeg {
    /// A walk, or a transfer the plan has no mode for.
    fn is_walk(&self) -> bool {
        matches!(
            self,
            PlanLeg::Untracked { transit_mode, .. }
                if matches!(transit_mode.as_str(), "walk" | "transfer")
        )
    }

    /// A train, or a ride on a transit network's timetable: what a change is
    /// counted between.
    fn is_ride(&self) -> bool {
        matches!(
            self,
            PlanLeg::Train { .. }
                | PlanLeg::Untracked {
                    transit_network: Some(_),
                    ..
                }
        )
    }
}

/// One way to make the day's journey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "RegularPlanOption")]
pub struct PlanOption {
    pub departure: DateTime<Utc>,
    pub arrival: DateTime<Utc>,
    pub change_count: u32,
    pub legs: Vec<PlanLeg>,
}

impl PlanOption {
    /// The trains, in order: what identifies an option across two plans.
    pub fn train_key(&self) -> Vec<(String, NaiveDate)> {
        self.legs
            .iter()
            .filter_map(|leg| match leg {
                PlanLeg::Train {
                    train_uid,
                    service_date,
                    ..
                } => Some((train_uid.clone(), *service_date)),
                PlanLeg::Untracked { .. } => None,
            })
            .collect()
    }

    /// The first train's departure and operator.
    fn first_train(&self) -> Option<(DateTime<Utc>, Option<&str>)> {
        self.legs.iter().find_map(|leg| match leg {
            PlanLeg::Train {
                departure,
                operator,
                ..
            } => Some((*departure, operator.as_deref())),
            PlanLeg::Untracked { .. } => None,
        })
    }

    /// This option on a day its owner edited: without the legs they deleted,
    /// and with a place for each leg they added. `None` when it goes another
    /// way than what they left of the day: a train they deleted isn't in it,
    /// or no train of it calls where they change.
    /// `names` are [`OwnerEdits::names`].
    pub(crate) fn fit(
        &self,
        edits: &OwnerEdits,
        names: &HashMap<String, String>,
        day: &[DayLeg],
    ) -> Option<Self> {
        if *edits == OwnerEdits::default() {
            return Some(self.clone());
        }
        self.without_named(&edits.removed, names)?
            .placed(day, &edits.added)
    }

    /// `None` when the added legs have no place in it.
    fn placed(self, day: &[DayLeg], added: &[i64]) -> Option<Self> {
        place(day, added, &self.new_legs())
            .is_some()
            .then_some(self)
    }

    fn without(&self, removed: &[RemovedLeg]) -> Option<Self> {
        self.without_named(removed, &HashMap::new())
    }

    /// [`Self::without`], with the names of the codes `removed` has for places.
    fn without_named(
        &self,
        removed: &[RemovedLeg],
        names: &HashMap<String, String>,
    ) -> Option<Self> {
        let mut left = self.clone();
        let mut no_train_is_theirs = false;
        for gone in removed {
            if let Some(index) = left.legs.iter().position(|leg| gone.is(leg, names)) {
                let leg = left.legs.remove(index);
                if leg.is_ride() {
                    left.change_count = left.change_count.saturating_sub(1);
                }
            } else if gone.kind == LEG_KIND_TRAIN {
                return None;
            }
            no_train_is_theirs |= gone.kind == LEG_KIND_TRAIN;
        }
        if no_train_is_theirs && left.train_key().is_empty() {
            return None;
        }
        left.departure = leg_departure(left.legs.first()?);
        left.arrival = leg_arrival(left.legs.last()?);
        Some(left)
    }

    fn new_legs(&self) -> Vec<NewLeg<'_>> {
        self.legs.iter().map(NewLeg::from).collect()
    }

    /// Whether, with the legs the owner added, every train leaves after what
    /// comes before it arrives. By the times saved alone, and an added leg
    /// starts when its owner gets there.
    pub(crate) fn connects(&self, day: &[DayLeg], added: &[i64]) -> bool {
        let new = self.new_legs();
        let Some((from, through, order)) = place(day, added, &new) else {
            return false;
        };
        let kept = |leg: &DayLeg| (leg.train, leg.departure, leg.arrival);
        let middle = order.iter().filter_map(|placed| match placed {
            Placed::New(index) => new
                .get(*index)
                .map(|leg| (leg.train, leg.departure, leg.arrival)),
            Placed::Kept(id) => day.iter().find(|leg| leg.id == *id).map(kept),
        });
        let legs = day[..from]
            .iter()
            .map(kept)
            .chain(middle)
            .chain(day[through + 1..].iter().map(kept));
        let mut there: Option<DateTime<Utc>> = None;
        for (train, departure, arrival) in legs {
            let Some(departure) = departure else {
                continue;
            };
            let arrival = arrival.unwrap_or(departure);
            let leaves = there.map_or(departure, |there| there.max(departure));
            if train && leaves > departure {
                return false;
            }
            there = Some(leaves + (arrival - departure));
        }
        true
    }

    /// The legs to save, with each train resolved (train UID and date to
    /// the shared `trains` row id). `None` when one isn't.
    pub fn itinerary_legs(
        &self,
        trains_ids: &HashMap<(String, NaiveDate), i64>,
    ) -> Option<Vec<ItineraryLeg>> {
        self.legs
            .iter()
            .map(|leg| match leg {
                PlanLeg::Train {
                    train_uid,
                    service_date,
                    origin_crs,
                    destination_crs,
                    departure,
                    arrival,
                    ..
                } => Some(ItineraryLeg::Train {
                    trains_id: *trains_ids.get(&(train_uid.clone(), *service_date))?,
                    service_date: *service_date,
                    origin_crs: origin_crs.clone(),
                    destination_crs: destination_crs.clone(),
                    booked: crate::data::booked_call::BookedCall::in_order(
                        Some(*departure),
                        Some(*arrival),
                    ),
                }),
                PlanLeg::Untracked {
                    transit_mode,
                    origin_name,
                    destination_name,
                    line_name,
                    origin_stop_id,
                    destination_stop_id,
                    planned_departure,
                    planned_arrival,
                    ..
                } => Some(ItineraryLeg::Untracked(UntrackedLeg {
                    transit_mode: transit_mode.clone(),
                    origin_place: origin_name.clone(),
                    destination_place: destination_name.clone(),
                    line_name: line_name.clone(),
                    planned_departure: *planned_departure,
                    planned_arrival: *planned_arrival,
                    origin_stop_id: origin_stop_id.clone(),
                    destination_stop_id: destination_stop_id.clone(),
                    timetable: None,
                })),
            })
            .collect()
    }
}

/// Why the choice was made.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[ts(rename = "RegularPlanReason")]
pub enum ChoiceReason {
    /// The usual itinerary's trains.
    Usual,
    /// The usual operator, within 5 minutes of the usual departure.
    SameOperator,
    /// The target's own best: the usual train doesn't run that day.
    Best,
}

/// `journeys.regular_plan`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredPlan {
    #[serde(default)]
    pub reason: Option<ChoiceReason>,
    #[serde(default)]
    pub choice: Option<PlanOption>,
    #[serde(default)]
    pub alternatives: Vec<PlanOption>,
    /// The train legs the sweep committed itself (auto mode); empty
    /// otherwise.
    #[serde(default)]
    pub sweep_leg_ids: Vec<i64>,
    /// The option the owner accepted (0: the choice, then the
    /// alternatives), once they have.
    #[serde(default)]
    pub accepted_index: Option<u8>,
    /// The tickets of the day's withdrawn trains. `None` leaves those stored
    /// as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loose_tickets: Option<Vec<LooseTickets>>,
    /// `no_service` because no train runs, for the notifier to say so. Stored
    /// as `null` without one, which takes an older one out.
    #[serde(default)]
    pub no_trains: Option<NoTrains>,
}

/// The search that found no train in the day's whole timetable, cancelled and
/// left ones included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoTrains {
    /// The regular journey's stations, which can be changed without a new plan.
    pub origin_crs: String,
    pub destination_crs: String,
    /// `depart_after` or `arrive_by`, on the day itself.
    pub target_kind: String,
    pub target_time: NaiveTime,
    /// It kept to the regular journey's vias, avoided stations, operators or limit
    /// on changes.
    pub limited: bool,
}

impl StoredPlan {
    /// The choice, then the alternatives: what an accept's `index` counts.
    pub fn option(&self, index: usize) -> Option<&PlanOption> {
        self.choice.iter().chain(&self.alternatives).nth(index)
    }

    /// The options after another edit: without the legs in `gone`, and only
    /// those with a place for every added leg of `day`. With the choice no
    /// longer one of them there are none, until the sweep plans the day again.
    /// As they were on a day with no train left but those its owner added:
    /// accepting one puts it back.
    fn after_edit(&self, gone: &[RemovedLeg], day: &[DayLeg], added: &[i64]) -> Self {
        if !day.iter().any(|leg| leg.train && !added.contains(&leg.id)) {
            return self.clone();
        }
        let options: Vec<(usize, PlanOption)> = self
            .choice
            .iter()
            .chain(&self.alternatives)
            .enumerate()
            .filter_map(|(index, option)| Some((index, option.without(gone)?.placed(day, added)?)))
            .collect();
        let accepted_index = self.accepted_index.and_then(|accepted| {
            let kept = options
                .iter()
                .position(|(index, _)| *index == usize::from(accepted))?;
            u8::try_from(kept).ok()
        });
        let mut options = options.into_iter();
        match options.next() {
            Some((0, choice)) => Self {
                reason: self.reason,
                choice: Some(choice),
                alternatives: options.map(|(_, option)| option).collect(),
                sweep_leg_ids: self.sweep_leg_ids.clone(),
                accepted_index,
                loose_tickets: self.loose_tickets.clone(),
                no_trains: None,
            },
            _ => Self {
                sweep_leg_ids: self.sweep_leg_ids.clone(),
                loose_tickets: self.loose_tickets.clone(),
                ..Self::default()
            },
        }
    }
}

/// `GET /Journeys/{id}`'s `regularPlan` (owner only): the day's train for
/// a regular journey's occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "RegularPlan")]
pub struct RegularPlanResponse {
    /// `pending`, `suggested`, `committed` or `no_service`.
    #[ts(as = "crate::ts_values::RegularPlanStatus")]
    #[schemars(with = "crate::ts_values::RegularPlanStatus")]
    pub status: String,
    /// When it was planned: what `POST .../regular-plan/accept` echoes
    /// back.
    pub planned_at: Option<DateTime<Utc>>,
    /// `null` while `pending` or `no_service`, and while `committed` when no
    /// option goes with the legs the owner added or deleted.
    pub reason: Option<ChoiceReason>,
    pub choice: Option<PlanOption>,
    pub alternatives: Vec<PlanOption>,
    /// The option the owner accepted (0: the choice), `null` until then.
    pub accepted_index: Option<u8>,
}

/// The planner's itineraries for `date` as options, in the planner's
/// order, leaving out any with a cancelled train (known from live data),
/// any with nothing to follow (no train, Tube, DLR or tram), any that leaves before `now`, and
/// any whose times can't be placed.
#[expect(
    clippy::implicit_hasher,
    reason = "the names come from journey_alternatives' lookups, std hasher maps"
)]
pub fn options_from(
    itineraries: &[PlannedItinerary],
    date: NaiveDate,
    now: DateTime<Utc>,
    names: &HashMap<String, String>,
    operator_names: &HashMap<String, String>,
) -> Vec<PlanOption> {
    itineraries
        .iter()
        .filter_map(|itinerary| {
            let planned = Planned {
                itinerary: itinerary.clone(),
                date,
                through_leg_id: 0,
                rejoins_leg_id: None,
                operator_only: None,
                outside_operator_filter: false,
            };
            let legs = journey_alternatives::suggestion_legs(&planned, names, operator_names)?;
            if legs.iter().any(|leg| {
                matches!(
                    leg,
                    SuggestionLeg::Train {
                        cancelled: true,
                        ..
                    }
                )
            }) || !legs.iter().any(|leg| {
                matches!(
                    leg,
                    SuggestionLeg::Train { .. }
                        | SuggestionLeg::Untracked {
                            transit_network: Some(_),
                            ..
                        }
                )
            }) {
                return None;
            }
            let legs: Vec<PlanLeg> = legs.into_iter().map(plan_leg).collect();
            let departure = legs.first().map(leg_departure)?;
            let arrival = legs.last().map(leg_arrival)?;
            (departure >= now).then_some(PlanOption {
                departure,
                arrival,
                change_count: itinerary.change_count,
                legs,
            })
        })
        .collect()
}

fn plan_leg(leg: SuggestionLeg) -> PlanLeg {
    match leg {
        SuggestionLeg::Train {
            train_uid,
            service_date,
            origin_crs,
            origin_name,
            destination_crs,
            destination_name,
            scheduled_departure,
            scheduled_arrival,
            operator,
            operator_name,
            ..
        } => PlanLeg::Train {
            train_uid,
            service_date,
            origin_crs,
            origin_name,
            destination_crs,
            destination_name,
            departure: scheduled_departure,
            arrival: scheduled_arrival,
            operator,
            operator_name,
        },
        SuggestionLeg::Untracked {
            transit_mode,
            origin_name,
            destination_name,
            line_name,
            origin_stop_id,
            destination_stop_id,
            planned_departure,
            planned_arrival,
            transit_network,
            transit_line_id,
            headsign,
        } => PlanLeg::Untracked {
            transit_mode,
            origin_name,
            destination_name,
            line_name,
            origin_stop_id,
            destination_stop_id,
            planned_departure,
            planned_arrival,
            transit_network,
            transit_line_id,
            headsign,
        },
    }
}

fn leg_departure(leg: &PlanLeg) -> DateTime<Utc> {
    match leg {
        PlanLeg::Train { departure, .. } => *departure,
        PlanLeg::Untracked {
            planned_departure, ..
        } => *planned_departure,
    }
}

fn leg_arrival(leg: &PlanLeg) -> DateTime<Utc> {
    match leg {
        PlanLeg::Train { arrival, .. } => *arrival,
        PlanLeg::Untracked {
            planned_arrival, ..
        } => *planned_arrival,
    }
}

/// Minutes from `date`'s midnight on the London clock (past 1440 for the
/// next day).
fn london_minutes(at: DateTime<Utc>, date: NaiveDate) -> i64 {
    let local = common::zone::london_local(at);
    (local.date_naive() - date).num_days() * 1440
        + i64::from(local.hour()) * 60
        + i64::from(local.minute())
}

/// The order `kind` (`depart_after` or `arrive_by`) ranks options by,
/// best first: earliest arrival (then the later departure, then fewer
/// changes) for `depart_after`; latest departure (then the earlier
/// arrival, then fewer changes) for `arrive_by`.
fn target_order(kind: &str, options: &[PlanOption]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..options.len()).collect();
    if kind == "arrive_by" {
        order.sort_by(|&a, &b| {
            let (a, b) = (&options[a], &options[b]);
            b.departure
                .cmp(&a.departure)
                .then(a.arrival.cmp(&b.arrival))
                .then(a.change_count.cmp(&b.change_count))
        });
    } else {
        order.sort_by(|&a, &b| {
            let (a, b) = (&options[a], &options[b]);
            a.arrival
                .cmp(&b.arrival)
                .then(b.departure.cmp(&a.departure))
                .then(a.change_count.cmp(&b.change_count))
        });
    }
    order
}

/// Chooses among `options` (see the module doc) for a target of `kind` on
/// `date`: the choice's index and why, then up to [`MAX_ALTERNATIVES`]
/// alternatives, the closest to the target first taken, listed by
/// departure. `None` with no options.
pub fn choose(
    usual: Option<&UsualItinerary>,
    kind: &str,
    date: NaiveDate,
    options: &[PlanOption],
) -> Option<(usize, ChoiceReason, Vec<usize>)> {
    if options.is_empty() {
        return None;
    }
    let order = target_order(kind, options);
    let usual_trains: Vec<&crate::data::regular_journeys::UsualItineraryLeg> = usual
        .map(|usual| {
            usual
                .legs
                .iter()
                .filter(|leg| leg.kind == LEG_KIND_TRAIN)
                .collect()
        })
        .unwrap_or_default();
    let usual_uids: Vec<&str> = usual_trains
        .iter()
        .filter_map(|leg| leg.train_uid.as_deref())
        .collect();
    let by_uids = (!usual_uids.is_empty() && usual_uids.len() == usual_trains.len())
        .then(|| {
            order.iter().copied().find(|&index| {
                let key = options[index].train_key();
                key.len() == usual_uids.len()
                    && key
                        .iter()
                        .zip(&usual_uids)
                        .all(|((uid, _), usual)| uid.eq_ignore_ascii_case(usual))
            })
        })
        .flatten();
    let (choice, reason) = if let Some(index) = by_uids {
        (index, ChoiceReason::Usual)
    } else if let Some(index) = usual_trains.first().and_then(|first| {
        let departs = first.departs?;
        let usual_min = i64::from(first.departs_day_offset) * 1440
            + i64::from(departs.hour()) * 60
            + i64::from(departs.minute());
        let operator = first.atoc_code.as_deref()?;
        order
            .iter()
            .copied()
            .filter_map(|index| {
                let (departure, train_operator) = options[index].first_train()?;
                let gap = (london_minutes(departure, date) - usual_min).abs();
                (gap <= SAME_OPERATOR_WINDOW_MINUTES
                    && train_operator.is_some_and(|op| op.eq_ignore_ascii_case(operator)))
                .then_some((gap, index))
            })
            .min_by_key(|(gap, _)| *gap)
            .map(|(_, index)| index)
    }) {
        (index, ChoiceReason::SameOperator)
    } else {
        (order[0], ChoiceReason::Best)
    };
    let mut alternatives: Vec<usize> = order
        .into_iter()
        .filter(|&index| index != choice)
        .take(MAX_ALTERNATIVES)
        .collect();
    // Shown in departure order (DS-398); an accept's `index` counts the
    // stored order, so it follows.
    alternatives.sort_by(|&a, &b| {
        (options[a].departure, options[a].arrival).cmp(&(options[b].departure, options[b].arrival))
    });
    Some((choice, reason, alternatives))
}

/// SQL: whether the owner chose how to travel on the occurrence with the id
/// `{journey_id}`, so that the sweep leaves it alone: a train they picked, or
/// a plan of their own, which may have no train.
pub(crate) fn owner_picked_sql(journey_id: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM journey_legs pk_l WHERE pk_l.journey_id = {journey_id} \
                  AND pk_l.kind = 'train' AND pk_l.match_mode = 'manual') \
          OR {})",
        crate::data::journey_revisions::owner_planned_sql(journey_id)
    )
}

/// What the owner changed of a regular journey's day, leg by leg
/// (`regular_plan.ownerEdits`). Written under the journey's row lock.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerEdits {
    /// The legs they added, or edited to their own.
    #[serde(default)]
    pub added: Vec<i64>,
    /// The other legs they deleted, or edited.
    #[serde(default)]
    pub removed: Vec<RemovedLeg>,
}

impl OwnerEdits {
    /// The names of the places the deleted legs have a code for. Until DS-1267
    /// a walk or ride to a station no train called at had the station's code
    /// for a name there, and a new plan has the name.
    pub(crate) async fn names(&self, pool: &PgPool) -> HashMap<String, String> {
        let codes: Vec<String> = self
            .removed
            .iter()
            .filter(|leg| leg.kind == LEG_KIND_UNTRACKED)
            .flat_map(|leg| leg.origin.iter().chain(&leg.destination))
            .filter(|place| {
                is_crs(place) || crate::data::queries::tiploc_of_destination_key(place).is_some()
            })
            .cloned()
            .collect();
        if codes.is_empty() {
            return HashMap::new();
        }
        let mut names = journey_alternatives::station_names(pool, &codes).await;
        names.retain(|code, _| codes.contains(code));
        names
    }
}

/// A leg of the day's that its owner took out: between stations (a CRS each)
/// for a train, between places for any other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct RemovedLeg {
    pub kind: String,
    pub origin: Option<String>,
    pub destination: Option<String>,
}

impl RemovedLeg {
    /// Whether saving `leg` would bring this one back. A place that has a name
    /// in `names` is known by that too, but not only by it: a place's own name
    /// can read like another station's code. Two codes of one name are left to
    /// [`same_platform_walk`], which tells them apart.
    fn is(&self, leg: &PlanLeg, names: &HashMap<String, String>) -> bool {
        let (kind, origin, destination) = match leg {
            PlanLeg::Train {
                origin_crs,
                destination_crs,
                ..
            } => (LEG_KIND_TRAIN, origin_crs, destination_crs),
            PlanLeg::Untracked {
                origin_name,
                destination_name,
                ..
            } => (LEG_KIND_UNTRACKED, origin_name, destination_name),
        };
        let gone = (self.origin.as_deref(), self.destination.as_deref());
        let planned = (origin.as_deref(), destination.as_deref());
        let looked_up = |place: &Option<String>| {
            place
                .as_ref()
                .map(|place| names.get(place).unwrap_or(place).clone())
        };
        let by_name = (looked_up(&self.origin), looked_up(&self.destination));
        let use_names = kind == LEG_KIND_UNTRACKED && by_name.0 != by_name.1;
        let same = |gone: Option<&str>, by_name: &Option<String>, planned: Option<&str>| {
            same_place(gone, planned) || (use_names && same_place(by_name.as_deref(), planned))
        };
        self.kind == kind
            && (origin.is_some() || destination.is_some())
            && ((same(gone.0, &by_name.0, planned.0) && same(gone.1, &by_name.1, planned.1))
                || (leg.is_walk() && same_platform_walk(gone, planned)))
    }
}

/// A walk's ends, by name.
type Ends<'a> = (Option<&'a str>, Option<&'a str>);

/// Whether two walks are one between two codes of a station, saved by either
/// side of DS-1267: "St Pancras (SPL)" to "St Pancras (STP)", or before it
/// "St Pancras" at both ends, or the bare code at an end no train called at.
fn same_platform_walk(a: Ends<'_>, b: Ends<'_>) -> bool {
    let known = |coded: Ends<'_>, plain: Ends<'_>| {
        let (Some(from), Some(to)) = (
            coded.0.and_then(name_and_code),
            coded.1.and_then(name_and_code),
        ) else {
            return false;
        };
        let end = |(name, code): (&str, &str), plain: Option<&str>| {
            same_place(Some(name), plain) || plain == Some(code)
        };
        from.0 == to.0 && from.1 != to.1 && end(from, plain.0) && end(to, plain.1)
    };
    known(a, b) || known(b, a)
}

/// "St Pancras (SPL)" as its name and code.
fn name_and_code(place: &str) -> Option<(&str, &str)> {
    let (name, code) = place.strip_suffix(')')?.rsplit_once(" (")?;
    (!name.is_empty() && is_crs(code)).then_some((name, code))
}

pub(crate) fn is_crs(code: &str) -> bool {
    code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase())
}

fn same_place(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    }
}

/// One of a day's legs as it stands, in order, for [`place`]. Its times are
/// those saved, `None` for a train leg with no train yet.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct DayLeg {
    pub id: i64,
    pub train: bool,
    pub destination_crs: Option<String>,
    pub departure: Option<DateTime<Utc>>,
    pub arrival: Option<DateTime<Utc>>,
}

/// A journey's legs, for [`place`].
pub(crate) async fn read_day<'c, E>(executor: E, journey_id: i64) -> anyhow::Result<Vec<DayLeg>>
where
    E: sqlx::Executor<'c, Database = sqlx::Postgres>,
{
    Ok(sqlx::query_as(
        "SELECT id, kind = 'train' AS train, destination_crs, \
                COALESCE(booked_departure, planned_departure) AS departure, \
                COALESCE(booked_arrival, planned_arrival) AS arrival \
         FROM journey_legs WHERE journey_id = $1 ORDER BY leg_order",
    )
    .bind(journey_id)
    .fetch_all(executor)
    .await?)
}

/// One of the legs that take the place of the day's own, for [`place`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct NewLeg<'a> {
    train: bool,
    destination_crs: Option<&'a str>,
    departure: Option<DateTime<Utc>>,
    arrival: Option<DateTime<Utc>>,
}

impl<'a> From<&'a PlanLeg> for NewLeg<'a> {
    fn from(leg: &'a PlanLeg) -> Self {
        let destination_crs = match leg {
            PlanLeg::Train {
                destination_crs, ..
            } => destination_crs.as_deref(),
            PlanLeg::Untracked { .. } => None,
        };
        Self {
            train: matches!(leg, PlanLeg::Train { .. }),
            destination_crs,
            departure: Some(leg_departure(leg)),
            arrival: Some(leg_arrival(leg)),
        }
    }
}

impl<'a> From<&'a ItineraryLeg> for NewLeg<'a> {
    fn from(leg: &'a ItineraryLeg) -> Self {
        match leg {
            ItineraryLeg::Train {
                destination_crs,
                booked,
                ..
            } => Self {
                train: true,
                destination_crs: destination_crs.as_deref(),
                departure: booked.departure,
                arrival: booked.arrival,
            },
            ItineraryLeg::Unmatched {
                destination_crs, ..
            } => Self {
                train: true,
                destination_crs: destination_crs.as_deref(),
                departure: None,
                arrival: None,
            },
            ItineraryLeg::Untracked(leg) => Self {
                train: false,
                destination_crs: None,
                departure: Some(leg.planned_departure),
                arrival: Some(leg.planned_arrival),
            },
        }
    }
}

/// Where a leg of the new plan comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placed {
    /// The new legs' own, by position.
    New(usize),
    /// One the owner added, with its id.
    Kept(i64),
}

/// Puts `legs` in the place of the day's own, around those the owner `added`:
/// the first and last of the legs replaced (positions in `day`), and what goes
/// there in order. A leg added after one of the day's trains stays after the
/// train to the same station, and is then how the owner makes that change: the
/// plan's own walk or ride there is left out. `None` when no train goes to
/// that station. When every leg is one they added, `legs` go among them by
/// time.
pub(crate) fn place(
    day: &[DayLeg],
    added: &[i64],
    legs: &[NewLeg<'_>],
) -> Option<(usize, usize, Vec<Placed>)> {
    let is_added = |leg: &DayLeg| added.contains(&leg.id);
    let Some(from) = day.iter().position(|leg| !is_added(leg)) else {
        return Some((0, day.len().checked_sub(1)?, by_time(day, legs)));
    };
    let through = day.iter().rposition(|leg| !is_added(leg))?;
    let trains: Vec<(usize, Option<&str>)> = legs
        .iter()
        .enumerate()
        .filter(|(_, leg)| leg.train)
        .map(|(index, leg)| (index, leg.destination_crs))
        .collect();
    let last_train = trains.last().map(|(index, _)| *index);

    // Each leg kept, and how many of `legs` come before it.
    let mut kept: Vec<(usize, i64)> = Vec::new();
    let mut trains_before = 0;
    let mut station: Option<&str> = None;
    for leg in &day[from..=through] {
        if is_added(leg) {
            let after = if trains_before == 0 {
                0
            } else if station.is_some() {
                let (index, _) = trains.iter().find(|(_, to)| same_place(*to, station))?;
                index + 1
            } else {
                // The day's leg doesn't say where to: after as many trains.
                trains
                    .get(trains_before.min(trains.len()).checked_sub(1)?)
                    .map_or(0, |(index, _)| index + 1)
            };
            let after = kept.last().map_or(after, |(before, _)| after.max(*before));
            kept.push((after, leg.id));
        } else if leg.train {
            trains_before += 1;
            station = leg.destination_crs.as_deref();
        }
    }

    let mut order = Vec::with_capacity(legs.len() + kept.len());
    let mut kept = kept.into_iter().peekable();
    let mut theirs = false;
    for (index, leg) in legs.iter().enumerate() {
        while let Some((_, id)) = kept.next_if(|(after, _)| *after == index) {
            order.push(Placed::Kept(id));
            theirs = true;
        }
        if leg.train {
            theirs = false;
        } else if theirs && last_train.is_some_and(|last| last > index) {
            continue;
        }
        order.push(Placed::New(index));
    }
    order.extend(kept.map(|(_, id)| Placed::Kept(id)));
    Some((from, through, order))
}

/// `legs` among those of `day`, each before the first that leaves later.
fn by_time(day: &[DayLeg], legs: &[NewLeg<'_>]) -> Vec<Placed> {
    let mut order = Vec::with_capacity(day.len() + legs.len());
    let mut next = 0;
    for kept in day {
        while let Some(leg) = legs.get(next)
            && leg
                .departure
                .zip(kept.departure)
                .is_some_and(|(new, kept)| new <= kept)
        {
            order.push(Placed::New(next));
            next += 1;
        }
        order.push(Placed::Kept(kept.id));
    }
    order.extend((next..legs.len()).map(Placed::New));
    order
}

/// SQL: whether the owner changed a leg of the day `{journey}` (an alias of
/// `journeys`).
pub(crate) fn owner_edited_sql(journey: &str) -> String {
    format!("COALESCE({journey}.regular_plan ? 'ownerEdits', FALSE)")
}

/// SQL: whether the owner added the leg with the id `{leg_id}` to the day
/// `{journey}` (an alias of `journeys`).
pub(crate) fn owner_added_sql(journey: &str, leg_id: &str) -> String {
    format!(
        "COALESCE({journey}.regular_plan -> 'ownerEdits' -> 'added' @> to_jsonb({leg_id}), FALSE)"
    )
}

/// SQL: the plan bound as `$2`, to be `regular_plan` of the `journeys` row
/// updated, with the owner's edits there now, and the loose tickets unless the
/// plan bound has its own.
pub(crate) const PLAN_WITH_EDITS_SQL: &str = "\
COALESCE((SELECT jsonb_object_agg(kept.key, kept.value) FROM jsonb_each(regular_plan) kept \
           WHERE kept.key IN ('ownerEdits', 'looseTickets')), '{}'::jsonb) || $2::jsonb";

/// SQL: whether every train leg the sweep committed for the day `{journey}` (an
/// alias of `journeys`) is still there, but for those its owner deleted: a
/// replacement puts other legs in their place.
pub(crate) fn sweep_trains_kept_sql(journey: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM jsonb_array_elements( \
                         COALESCE({journey}.regular_plan -> 'sweepLegIds', '[]'::jsonb)) own(id) \
                      WHERE NOT EXISTS (SELECT 1 FROM journey_legs own_l \
                                         WHERE own_l.journey_id = {journey}.id \
                                           AND to_jsonb(own_l.id) = own.id))"
    )
}

/// SQL: whether a withdrawn train of the day `{journey}` (an alias of
/// `journeys`) left tickets that wait for the next one.
pub(crate) fn has_loose_tickets_sql(journey: &str) -> String {
    format!("COALESCE({journey}.regular_plan -> 'looseTickets', '[]'::jsonb) <> '[]'::jsonb")
}

/// The tickets of a train withdrawn from a leg, kept without a train until the
/// leg has another ([`put_back`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LooseTickets {
    pub leg_id: i64,
    pub trains_id: Option<i64>,
    /// The train's operator, as the plan recorded it.
    pub operator: Option<String>,
    pub ticket_ids: Vec<i64>,
}

impl LooseTickets {
    /// Those of the leg `leg_id`, on its subscription `subscription`, before
    /// that is released. `None` with none, or when another journey has the
    /// train too, which keeps them on it.
    pub(crate) async fn of_leg(
        conn: &mut sqlx::PgConnection,
        journey_id: i64,
        leg_id: i64,
        subscription: i64,
    ) -> anyhow::Result<Option<Self>> {
        let (trains_id, operator, ticket_ids): (Option<i64>, Option<String>, Vec<i64>) =
            sqlx::query_as(
                "SELECT ts.trains_id, \
                        (SELECT rl.atoc_code FROM journey_revision_legs rl \
                           JOIN journey_revisions r ON r.id = rl.revision_id \
                          WHERE r.journey_id = $1 AND rl.source_leg_id = $2 \
                            AND rl.trains_id = ts.trains_id AND rl.atoc_code IS NOT NULL \
                          ORDER BY r.revision_no DESC LIMIT 1), \
                        ARRAY(SELECT t.id FROM tracked_train_tickets t \
                               WHERE t.tracked_train_id = ts.id AND t.user_id = ts.user_id \
                                 AND NOT EXISTS (SELECT 1 FROM journey_legs o \
                                                  WHERE o.train_subscription_id = ts.id \
                                                    AND o.id <> $2) \
                               ORDER BY t.id) \
                 FROM train_subscriptions ts WHERE ts.id = $3",
            )
            .bind(journey_id)
            .bind(leg_id)
            .bind(subscription)
            .fetch_one(conn)
            .await?;
        Ok((!ticket_ids.is_empty()).then_some(Self {
            leg_id,
            trains_id,
            operator,
            ticket_ids,
        }))
    }
}

/// The loose tickets of a journey (none for any but a regular journey's day):
/// those of the legs `leg_ids`, and the others.
pub(crate) async fn loose_tickets_of(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    leg_ids: &[i64],
) -> anyhow::Result<(Vec<LooseTickets>, Vec<LooseTickets>)> {
    let stored: Option<Json<serde_json::Value>> =
        sqlx::query_scalar("SELECT regular_plan -> 'looseTickets' FROM journeys WHERE id = $1")
            .bind(journey_id)
            .fetch_one(conn)
            .await?;
    let loose: Vec<LooseTickets> =
        crate::data::regular_journeys::decode_stored(stored).unwrap_or_default();
    Ok(loose
        .into_iter()
        .partition(|tickets| leg_ids.contains(&tickets.leg_id)))
}

/// Puts `loose` on one of the new `subscriptions` of `user_id`, as a
/// replacement moves a train's tickets: the same train, else the first of the
/// same operator, else the first. Not a ticket deleted or on a train since.
pub(crate) async fn put_back(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
    loose: &[LooseTickets],
    subscriptions: &[i64],
) -> anyhow::Result<()> {
    if loose.is_empty() || subscriptions.is_empty() {
        return Ok(());
    }
    let trains: Vec<(i64, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT ts.id, ts.trains_id, \
                (SELECT MIN(sdd.operator_atoc) FROM schedule_destination_departures sdd \
                  WHERE sdd.service_date = tr.service_date AND sdd.train_uid = tr.train_uid) \
         FROM train_subscriptions ts JOIN trains tr ON tr.id = ts.trains_id \
         WHERE ts.id = ANY($1) ORDER BY array_position($1, ts.id)",
    )
    .bind(subscriptions)
    .fetch_all(&mut *conn)
    .await?;
    for tickets in loose {
        let to = trains
            .iter()
            .find(|(_, train, _)| train.is_some() && *train == tickets.trains_id)
            .or_else(|| {
                trains
                    .iter()
                    .find(|(_, _, operator)| operator.is_some() && *operator == tickets.operator)
            })
            .or_else(|| trains.first());
        let Some((to, ..)) = to else { continue };
        sqlx::query(
            "UPDATE tracked_train_tickets SET tracked_train_id = $1 \
             WHERE id = ANY($2) AND user_id = $3 AND tracked_train_id IS NULL",
        )
        .bind(to)
        .bind(&tickets.ticket_ids)
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// [`put_back`] for the leg `leg_id`, whose owner picked a train
/// (`subscription`). The caller holds the journey row lock and hasn't written
/// the row.
pub(crate) async fn put_back_on_pick(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    user_id: &str,
    leg_id: i64,
    subscription: i64,
) -> anyhow::Result<()> {
    let (loose, others) = loose_tickets_of(&mut *conn, journey_id, &[leg_id]).await?;
    if loose.is_empty() {
        return Ok(());
    }
    put_back(&mut *conn, user_id, &loose, &[subscription]).await?;
    sqlx::query(
        "UPDATE journeys SET regular_plan = jsonb_set(regular_plan, '{looseTickets}', $2) \
         WHERE id = $1",
    )
    .bind(journey_id)
    .bind(Json(others))
    .execute(conn)
    .await?;
    Ok(())
}

/// What the owner changed of a day (nothing for any other journey).
pub(crate) async fn read_edits<'c, E>(executor: E, journey_id: i64) -> anyhow::Result<OwnerEdits>
where
    E: sqlx::Executor<'c, Database = sqlx::Postgres>,
{
    let edits: Option<(Option<Json<serde_json::Value>>,)> =
        sqlx::query_as("SELECT regular_plan -> 'ownerEdits' FROM journeys WHERE id = $1")
            .bind(journey_id)
            .fetch_optional(executor)
            .await?;
    Ok(
        crate::data::regular_journeys::decode_stored(edits.and_then(|(edits,)| edits))
            .unwrap_or_default(),
    )
}

/// Records that the owner added the leg `leg_id`. As the other two, only for
/// a regular journey's day, and the caller holds the journey row lock.
pub(crate) async fn note_leg_added(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    leg_id: i64,
) -> anyhow::Result<()> {
    let mut edits = read_edits(&mut *conn, journey_id).await?;
    edits.added.push(leg_id);
    let day = read_day(&mut *conn, journey_id).await?;
    note(conn, journey_id, &edits, &[], &day, None).await
}

/// Records that the owner deletes the leg `leg_id`, before it goes.
pub(crate) async fn note_leg_removed(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    leg_id: i64,
) -> anyhow::Result<()> {
    let mut edits = read_edits(&mut *conn, journey_id).await?;
    let mut gone = Vec::new();
    if edits.added.contains(&leg_id) {
        edits.added.retain(|id| *id != leg_id);
    } else {
        gone.extend(removed_leg(&mut *conn, leg_id).await?);
    }
    edits.removed.extend(gone.iter().cloned());
    let mut day = read_day(&mut *conn, journey_id).await?;
    day.retain(|leg| leg.id != leg_id);
    note(conn, journey_id, &edits, &gone, &day, Some(leg_id)).await
}

/// Records that the owner edits the leg `leg_id`, before it changes: it is
/// theirs from now on.
pub(crate) async fn note_leg_edited(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    leg_id: i64,
) -> anyhow::Result<()> {
    let mut edits = read_edits(&mut *conn, journey_id).await?;
    let mut gone = Vec::new();
    if !edits.added.contains(&leg_id) {
        edits.added.push(leg_id);
        gone.extend(removed_leg(&mut *conn, leg_id).await?);
    }
    edits.removed.extend(gone.iter().cloned());
    let day = read_day(&mut *conn, journey_id).await?;
    note(conn, journey_id, &edits, &gone, &day, None).await
}

async fn removed_leg(
    conn: &mut sqlx::PgConnection,
    leg_id: i64,
) -> anyhow::Result<Option<RemovedLeg>> {
    Ok(sqlx::query_as(
        "SELECT jl.kind, \
                COALESCE(jl.origin_place, jl.origin_crs, ts.pin_origin_crs, tr.origin_crs) \
                    AS origin, \
                COALESCE(jl.destination_place, jl.destination_crs, ts.pin_destination_crs, \
                         tr.destination_crs) AS destination \
         FROM journey_legs jl \
         LEFT JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
         LEFT JOIN trains tr ON tr.id = ts.trains_id \
         WHERE jl.id = $1",
    )
    .bind(leg_id)
    .fetch_optional(conn)
    .await?)
}

/// Stores `edits`, and the day's plan without the legs in `gone` and with a
/// place for those added to `day`, for the sweep to plan again on its next
/// tick. A plan that changed is a new one for an accept: its options are
/// counted anew. `deleted` is no longer one of the legs the sweep committed.
async fn note(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    edits: &OwnerEdits,
    gone: &[RemovedLeg],
    day: &[DayLeg],
    deleted: Option<i64>,
) -> anyhow::Result<()> {
    type Row = (Option<Json<serde_json::Value>>, Option<String>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT regular_plan, regular_plan_status FROM journeys \
         WHERE id = $1 AND source_template_id IS NOT NULL",
    )
    .bind(journey_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((stored, mut status)) = row else {
        return Ok(());
    };
    let stored: StoredPlan =
        crate::data::regular_journeys::decode_stored(stored).unwrap_or_default();
    let mut plan = stored.after_edit(gone, day, &edits.added);
    // Found for the day as it was.
    plan.no_trains = None;
    if plan.choice.is_none() && status.as_deref() == Some("suggested") {
        status = Some("pending".to_string());
    }
    let changed = plan != stored;
    plan.sweep_leg_ids.retain(|id| Some(*id) != deleted);
    let written = plan != stored;
    sqlx::query(
        "UPDATE journeys SET regular_plan = COALESCE(regular_plan, '{}'::jsonb) \
                || CASE WHEN $6 THEN $2::jsonb ELSE '{}'::jsonb END \
                || jsonb_build_object('ownerEdits', $3::jsonb), \
                regular_plan_status = $5, regular_plan_marker = NULL, \
                regular_planned_at = CASE WHEN $4 THEN now() ELSE regular_planned_at END \
         WHERE id = $1",
    )
    .bind(journey_id)
    .bind(Json(plan))
    .bind(Json(edits))
    .bind(changed)
    .bind(status)
    .bind(written)
    .execute(conn)
    .await?;
    Ok(())
}

/// Writes an occurrence's plan, status, marker (`None` keeps it) and
/// `regular_planned_at = now`, and that the journey was updated. The owner's
/// edits stay, and the loose tickets unless `plan` has its own.
pub async fn write(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    plan: &StoredPlan,
    status: &str,
    marker: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    debug_assert!(STATUSES.contains(&status));
    sqlx::query(&format!(
        "UPDATE journeys SET regular_plan = {PLAN_WITH_EDITS_SQL}, regular_plan_status = $3, \
                regular_plan_marker = COALESCE($4, regular_plan_marker), regular_planned_at = $5, \
                updated_at = now() \
         WHERE id = $1"
    ))
    .bind(journey_id)
    .bind(Json(plan))
    .bind(status)
    .bind(marker)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// An occurrence's plan as stored: `(plan, status, marker, planned_at)`.
pub type StoredRow = (
    Option<StoredPlan>,
    Option<String>,
    Option<String>,
    Option<DateTime<Utc>>,
);

/// Reads an occurrence's stored plan.
pub async fn read_stored(pool: &PgPool, journey_id: i64) -> anyhow::Result<StoredRow> {
    type Row = (
        Option<Json<serde_json::Value>>,
        Option<String>,
        Option<String>,
        Option<DateTime<Utc>>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT regular_plan, regular_plan_status, regular_plan_marker, regular_planned_at \
         FROM journeys WHERE id = $1",
    )
    .bind(journey_id)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        Some((plan, status, marker, planned_at)) => (
            crate::data::regular_journeys::decode_stored(plan),
            status,
            marker,
            planned_at,
        ),
        None => (None, None, None, None),
    })
}

/// `GET /Journeys/{id}`'s `regularPlan`: `None` when the sweep never
/// planned the journey.
pub async fn read_response(
    pool: &PgPool,
    journey_id: i64,
) -> anyhow::Result<Option<RegularPlanResponse>> {
    let (plan, status, _, planned_at) = read_stored(pool, journey_id).await?;
    let Some(status) = status else {
        return Ok(None);
    };
    let plan = plan.unwrap_or_default();
    Ok(Some(RegularPlanResponse {
        status,
        planned_at,
        reason: plan.reason,
        choice: plan.choice,
        alternatives: plan.alternatives,
        accepted_index: plan.accepted_index,
    }))
}

/// Whether every one of `trains` (UID and service date) still runs that
/// day in the published timetable: a cancelled (STP `C`) or withdrawn
/// schedule has no calling points.
pub async fn trains_run(pool: &PgPool, trains: &[(String, NaiveDate)]) -> anyhow::Result<bool> {
    let (uids, dates): (Vec<String>, Vec<NaiveDate>) = trains.iter().cloned().unzip();
    let (missing,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM unnest($1::text[], $2::date[]) AS t(uid, service_date) \
         WHERE NOT EXISTS (SELECT 1 FROM schedule_calling_points_full cp \
                           WHERE cp.service_date = t.service_date AND cp.uid = t.uid)",
    )
    .bind(&uids)
    .bind(&dates)
    .fetch_one(pool)
    .await?;
    Ok(missing == 0)
}

/// Whether the timetable of `date` has its calling points, which are published
/// after its departures: until then every train looks withdrawn.
pub(crate) async fn calls_published(pool: &PgPool, date: NaiveDate) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM schedule_calling_points_full WHERE service_date = $1)",
    )
    .bind(date)
    .fetch_one(pool)
    .await?)
}

/// SQL: whether the leg `{leg}` (an alias of `journey_legs`) of the day
/// `{journey}` (an alias of `journeys`) has a train that no longer runs in the
/// published timetable, one its owner didn't add. Never on a date with no
/// calling points. Not one they already know about and left as it is: a break says
/// that it is cancelled, or they answered a break that they aren't travelling.
pub(crate) fn withdrawn_leg_sql(journey: &str, leg: &str) -> String {
    format!(
        "({leg}.kind = 'train' AND NOT {} \
           AND NOT EXISTS (SELECT 1 FROM journey_breaks wd_b \
                 WHERE wd_b.journey_id = {leg}.journey_id \
                   AND ((wd_b.status = 'dismissed' AND wd_b.dismiss_reason = 'notTravelling') \
                        OR (wd_b.cause = 'cancelled' AND wd_b.trigger_leg_id = {leg}.id \
                            AND (wd_b.status = 'open' \
                                 OR (wd_b.status = 'dismissed' AND wd_b.cleared_at IS NULL))))) \
           AND EXISTS ( \
             SELECT 1 FROM train_subscriptions wd_s JOIN trains wd_t ON wd_t.id = wd_s.trains_id \
              WHERE wd_s.id = {leg}.train_subscription_id \
                AND NOT EXISTS (SELECT 1 FROM schedule_calling_points_full wd_c \
                                 WHERE wd_c.service_date = wd_t.service_date \
                                   AND wd_c.uid = wd_t.train_uid) \
                AND EXISTS (SELECT 1 FROM schedule_calling_points_full wd_p \
                             WHERE wd_p.service_date = wd_t.service_date)))",
        owner_added_sql(journey, &format!("{leg}.id"))
    )
}

/// The trains of an occurrence's train legs, in order, `None` when one has
/// no train yet. Not those of legs its owner added.
pub async fn committed_trains(
    pool: &PgPool,
    journey_id: i64,
) -> anyhow::Result<Option<Vec<(String, NaiveDate)>>> {
    let rows: Vec<(Option<String>, Option<NaiveDate>)> = sqlx::query_as(&format!(
        "SELECT tr.train_uid, tr.service_date FROM journey_legs jl \
         JOIN journeys j ON j.id = jl.journey_id \
         LEFT JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
         LEFT JOIN trains tr ON tr.id = ts.trains_id \
         WHERE jl.journey_id = $1 AND jl.kind = 'train' AND NOT {} ORDER BY jl.leg_order",
        owner_added_sql("j", "jl.id")
    ))
    .bind(journey_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(uid, date)| Some((uid?, date?)))
        .collect())
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::data::regular_journeys::UsualItineraryLeg;

    const DATE: (i32, u32, u32) = (2099, 6, 17);

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(DATE.0, DATE.1, DATE.2).unwrap()
    }

    /// 2099-06-17 is in BST: London is UTC+1.
    fn at(h: u32, m: u32) -> DateTime<Utc> {
        common::zone::london_to_utc_earliest(date().and_hms_opt(h, m, 0).unwrap()).unwrap()
    }

    #[test]
    fn a_leg_stored_without_a_timetable_link_still_reads_and_is_written_the_same() {
        let stored = serde_json::json!({
            "kind": "untracked", "transitMode": "tube", "originName": "Euston",
            "destinationName": null, "lineName": null, "originStopId": null,
            "destinationStopId": null, "plannedDeparture": "2026-11-02T10:20:00Z",
            "plannedArrival": "2026-11-02T10:28:00Z",
        });
        let leg: PlanLeg = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(serde_json::to_value(leg).unwrap(), stored);
        let leg: SuggestionLeg = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(serde_json::to_value(leg).unwrap(), stored);
    }

    fn option(uid: &str, operator: &str, dep: (u32, u32), arr: (u32, u32)) -> PlanOption {
        PlanOption {
            departure: at(dep.0, dep.1),
            arrival: at(arr.0, arr.1),
            change_count: 0,
            legs: vec![PlanLeg::Train {
                train_uid: uid.to_string(),
                service_date: date(),
                origin_crs: Some("WOK".to_string()),
                origin_name: None,
                destination_crs: Some("WAT".to_string()),
                destination_name: None,
                departure: at(dep.0, dep.1),
                arrival: at(arr.0, arr.1),
                operator: Some(operator.to_string()),
                operator_name: None,
            }],
        }
    }

    fn usual(uid: &str, operator: &str, h: u32, m: u32) -> UsualItinerary {
        UsualItinerary {
            legs: vec![UsualItineraryLeg {
                kind: "train".to_string(),
                train_uid: Some(uid.to_string()),
                service_date: None,
                atoc_code: Some(operator.to_string()),
                origin_crs: Some("WOK".to_string()),
                destination_crs: Some("WAT".to_string()),
                departs: NaiveTime::from_hms_opt(h, m, 0),
                departs_day_offset: 0,
                arrives: None,
                arrives_day_offset: 0,
                transit_mode: None,
                origin_name: None,
                destination_name: None,
                line_name: None,
                minutes: None,
            }],
        }
    }

    fn options() -> Vec<PlanOption> {
        vec![
            option("W00001", "SW", (7, 50), (8, 30)),
            option("W00002", "SW", (8, 12), (8, 45)),
            option("W00003", "GW", (8, 10), (8, 40)),
            option("W00004", "SW", (8, 40), (9, 10)),
        ]
    }

    #[test]
    fn the_usual_train_is_chosen_when_it_runs() {
        let usual = usual("W00002", "SW", 8, 12);
        let (choice, reason, alternatives) =
            choose(Some(&usual), "depart_after", date(), &options()).unwrap();
        assert_eq!((choice, reason), (1, ChoiceReason::Usual));
        // The rest, by departure.
        assert_eq!(alternatives, [0, 2, 3]);
    }

    #[test]
    fn up_to_four_alternatives_are_listed_by_departure() {
        let mut many = options();
        many.push(option("W00005", "SW", (9, 0), (9, 30)));
        many.push(option("W00006", "SW", (6, 30), (7, 10)));
        let (choice, _, alternatives) = choose(None, "depart_after", date(), &many).unwrap();
        // The earliest arrival (W00006) is chosen; the next four by
        // arrival are W00001, W00003, W00002, W00004, listed by departure.
        assert_eq!(choice, 5);
        assert_eq!(alternatives, [0, 2, 1, 3]);
        assert_eq!(alternatives.len(), MAX_ALTERNATIVES);
    }

    #[test]
    fn a_new_uid_falls_back_to_the_same_operator_within_five_minutes() {
        // The timetable change renamed W00002; the usual 08:14 SW train is
        // now the 08:12 (2 minutes off). GW's 08:10 is nearer but not SW.
        let renamed = usual("OLD002", "sw", 8, 14);
        let (choice, reason, _) =
            choose(Some(&renamed), "depart_after", date(), &options()).unwrap();
        assert_eq!((choice, reason), (1, ChoiceReason::SameOperator));
        // Six minutes off is too far: the target's best instead.
        let late = usual("OLD002", "SW", 8, 18);
        let (choice, reason, _) = choose(Some(&late), "depart_after", date(), &options()).unwrap();
        assert_eq!((choice, reason), (0, ChoiceReason::Best));
    }

    #[test]
    fn without_the_usual_train_the_target_decides() {
        let (choice, reason, alternatives) =
            choose(None, "depart_after", date(), &options()).unwrap();
        assert_eq!((choice, reason), (0, ChoiceReason::Best));
        assert_eq!(alternatives, [2, 1, 3]);
        // Arrive by: the latest departure wins.
        let (choice, reason, alternatives) = choose(None, "arrive_by", date(), &options()).unwrap();
        assert_eq!((choice, reason), (3, ChoiceReason::Best));
        // Taken latest departure first, listed by departure.
        assert_eq!(alternatives, [0, 2, 1]);
        assert!(choose(None, "arrive_by", date(), &[]).is_none());
    }

    #[test]
    fn a_stored_plan_round_trips_and_counts_options_from_the_choice() {
        let plan = StoredPlan {
            reason: Some(ChoiceReason::SameOperator),
            choice: Some(options()[1].clone()),
            alternatives: vec![options()[0].clone()],
            sweep_leg_ids: vec![7],
            accepted_index: None,
            loose_tickets: None,
            no_trains: None,
        };
        let value = serde_json::to_value(&plan).unwrap();
        assert_eq!(value["reason"], "same_operator");
        assert_eq!(value["sweepLegIds"], serde_json::json!([7]));
        assert_eq!(value["choice"]["legs"][0]["kind"], "train");
        let back: StoredPlan = serde_json::from_value(value).unwrap();
        assert_eq!(back, plan);
        assert_eq!(back.option(1).unwrap().train_key()[0].0, "W00001");
        assert!(back.option(2).is_none());
        // An empty object (a later version's, or no_service) reads too.
        let empty: StoredPlan = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, StoredPlan::default());
    }

    /// A train between two stations, or a walk between two places.
    fn leg(kind: &str, from: &str, to: &str, dep: (u32, u32), arr: (u32, u32)) -> PlanLeg {
        let (origin, destination) = (Some(from.to_string()), Some(to.to_string()));
        if kind == "train" {
            return PlanLeg::Train {
                train_uid: format!("{from}{to}"),
                service_date: date(),
                origin_crs: origin,
                origin_name: None,
                destination_crs: destination,
                destination_name: None,
                departure: at(dep.0, dep.1),
                arrival: at(arr.0, arr.1),
                operator: None,
                operator_name: None,
            };
        }
        PlanLeg::Untracked {
            transit_mode: kind.to_string(),
            origin_name: origin,
            destination_name: destination,
            line_name: None,
            origin_stop_id: None,
            destination_stop_id: None,
            planned_departure: at(dep.0, dep.1),
            planned_arrival: at(arr.0, arr.1),
            transit_network: None,
            transit_line_id: None,
            headsign: None,
        }
    }

    fn way(legs: Vec<PlanLeg>) -> PlanOption {
        let trains = legs.iter().filter(|leg| leg.is_ride()).count();
        PlanOption {
            departure: leg_departure(&legs[0]),
            arrival: leg_arrival(legs.last().unwrap()),
            change_count: u32::try_from(trains - 1).unwrap(),
            legs,
        }
    }

    fn direct() -> PlanOption {
        way(vec![leg("train", "WOK", "LBG", (8, 0), (8, 50))])
    }

    fn change() -> PlanOption {
        way(vec![
            leg("train", "WOK", "WAT", (8, 0), (8, 30)),
            leg("walk", "Waterloo", "Waterloo East", (8, 30), (8, 35)),
            leg("train", "WAE", "LBG", (8, 40), (8, 45)),
        ])
    }

    fn ends(leg: &PlanLeg) -> String {
        let (from, to) = match leg {
            PlanLeg::Train {
                origin_crs,
                destination_crs,
                ..
            } => (origin_crs, destination_crs),
            PlanLeg::Untracked {
                origin_name,
                destination_name,
                ..
            } => (origin_name, destination_name),
        };
        format!("{} {}", from.as_deref().unwrap(), to.as_deref().unwrap())
    }

    fn removed(kind: &str, from: &str, to: &str) -> RemovedLeg {
        RemovedLeg {
            kind: kind.to_string(),
            origin: Some(from.to_string()),
            destination: Some(to.to_string()),
        }
    }

    /// A leg of the day: a train to a station, or, to none, a bus.
    fn day_leg(id: i64, to: Option<&str>, dep: (u32, u32), arr: (u32, u32)) -> DayLeg {
        DayLeg {
            id,
            train: to.is_some(),
            destination_crs: to.map(str::to_string),
            departure: Some(at(dep.0, dep.1)),
            arrival: Some(at(arr.0, arr.1)),
        }
    }

    #[test]
    fn a_deleted_leg_is_left_out_of_an_option_or_the_option_out_of_the_plan() {
        let left = |gone: &[RemovedLeg]| {
            change()
                .without(gone)
                .map(|option| option.legs.iter().map(ends).collect::<Vec<_>>())
        };
        assert_eq!(left(&[]).unwrap().len(), 3);
        assert_eq!(
            left(&[removed("train", "wok", "WAT")]).unwrap(),
            ["Waterloo Waterloo East", "WAE LBG"]
        );
        assert_eq!(
            left(&[removed("untracked", "Waterloo", "Waterloo East")]).unwrap(),
            ["WOK WAT", "WAE LBG"]
        );
        // A walk this plan doesn't have isn't brought back; a train it goes
        // another way round is.
        assert_eq!(
            left(&[removed("untracked", "Euston", "Kings Cross")])
                .unwrap()
                .len(),
            3
        );
        assert_eq!(left(&[removed("train", "WOK", "CLJ")]), None);
        assert_eq!(
            left(&[
                removed("train", "WOK", "WAT"),
                removed("train", "WAE", "LBG")
            ]),
            None
        );

        // Its times and changes are those of what is left.
        let second = change()
            .without(&[
                removed("train", "WOK", "WAT"),
                removed("untracked", "Waterloo", "Waterloo East"),
            ])
            .unwrap();
        assert_eq!(
            (second.departure, second.arrival, second.change_count),
            (at(8, 40), at(8, 45), 0)
        );
    }

    /// A place's own name can be three capitals that are a station's code too,
    /// at either end, beside an end that is a code for a name.
    #[test]
    fn a_deleted_leg_is_known_by_its_own_name_or_its_codes_name() {
        let names = HashMap::from([
            ("BAR".to_string(), "Bare".to_string()),
            ("EUS".to_string(), "Euston".to_string()),
        ]);
        let kept = |planned: (&str, &str), gone: (&str, &str)| {
            way(vec![
                leg("train", "WOK", "WAT", (8, 0), (8, 30)),
                leg("walk", planned.0, planned.1, (8, 30), (8, 40)),
            ])
            .without_named(&[removed("untracked", gone.0, gone.1)], &names)
            .unwrap()
            .legs
            .len()
                == 2
        };
        for planned in [("BAR", "Euston"), ("Bare", "Euston"), ("BAR", "EUS")] {
            assert!(!kept(planned, ("BAR", "EUS")), "{planned:?}");
        }
        assert!(kept(("BAR", "Euston"), ("Bare", "Euston")));
        assert!(kept(("BAR", "Barking"), ("BAR", "EUS")));
    }

    /// Such a walk had one name at both ends, or a bare code at one, until
    /// DS-1267 put the codes after them: planned before and deleted after, or
    /// the other way round, it is the same walk.
    #[test]
    fn a_deleted_platform_walk_is_known_with_or_without_its_codes() {
        let kept = |mode: &str, planned: (&str, &str), gone: (&str, &str)| {
            way(vec![
                leg("train", "BTN", "SPL", (8, 0), (9, 0)),
                leg(mode, planned.0, planned.1, (9, 0), (9, 5)),
                leg("train", "STP", "LUT", (9, 10), (9, 40)),
            ])
            .without(&[removed("untracked", gone.0, gone.1)])
            .unwrap()
            .legs
            .len()
                == 3
        };
        let old = ("St Pancras", "St Pancras");
        let new = ("St Pancras (SPL)", "St Pancras (STP)");
        for mode in ["walk", "transfer"] {
            for (planned, gone) in [
                (new, new),
                (new, old),
                (old, new),
                (new, ("St Pancras", "STP")),
                (("SPL", "St Pancras"), new),
            ] {
                assert!(!kept(mode, planned, gone), "{mode} {planned:?} {gone:?}");
            }
        }
        // A name can end like a code itself.
        let (new_abc, old_abc) = (
            ("Foo (ABC) (SPL)", "Foo (ABC) (STP)"),
            ("Foo (ABC)", "Foo (ABC)"),
        );
        assert!(!kept("walk", new_abc, old_abc));
        assert!(kept("walk", new_abc, ("Foo", "Foo")));
        // The old names don't say which way it went: taken for either, as a
        // plan has one of the two and the owner deleted it.
        assert!(!kept("walk", ("St Pancras (STP)", "St Pancras (SPL)"), old));
        // Another walk, the walk back, a ride, and places that only look it.
        let back = ("St Pancras (STP)", "St Pancras (SPL)");
        assert!(kept("walk", new, back));
        assert!(kept("walk", new, ("St Pancras", "Euston")));
        assert!(kept("walk", new, ("Euston", "Euston")));
        assert!(kept("walk", new, ("STP", "SPL")));
        assert!(kept("metro", new, old));
        assert!(kept(
            "walk",
            ("Depot (ABC)", "Yard (DEF)"),
            ("Depot", "Yard")
        ));
        assert!(kept("walk", ("Home (ABC)", "Home (ABC)"), ("Home", "Home")));

        // Of two such walks only the one deleted goes.
        let left = way(vec![
            leg("walk", new.0, new.1, (8, 0), (8, 5)),
            leg("train", "STP", "KGX", (8, 10), (8, 40)),
            leg(
                "walk",
                "Kings Cross (KGX)",
                "Kings Cross (KGL)",
                (8, 40),
                (8, 45),
            ),
        ])
        .without(&[removed("untracked", "Kings Cross", "Kings Cross")])
        .unwrap();
        assert_eq!(
            left.legs.iter().map(ends).collect::<Vec<_>>(),
            ["St Pancras (SPL) St Pancras (STP)", "STP KGX"]
        );
    }

    #[test]
    fn an_edit_takes_the_options_that_no_longer_fit_out_of_the_plan() {
        let plan = |choice: PlanOption, alternatives: Vec<PlanOption>| StoredPlan {
            reason: Some(ChoiceReason::Usual),
            choice: Some(choice),
            alternatives,
            sweep_leg_ids: vec![7],
            accepted_index: None,
            loose_tickets: None,
            no_trains: None,
        };
        let gone = [removed("train", "WOK", "WAT")];
        let day = [day_leg(2, Some("LBG"), (8, 40), (8, 45))];
        let trimmed = change().without(&gone).unwrap();

        let after = StoredPlan {
            accepted_index: Some(2),
            ..plan(change(), vec![direct(), change()])
        }
        .after_edit(&gone, &day, &[]);
        let expected = StoredPlan {
            accepted_index: Some(1),
            ..plan(trimmed.clone(), vec![trimmed.clone()])
        };
        assert_eq!(after, expected);
        // The next edit starts from there.
        assert_eq!(expected.after_edit(&[], &day, &[]), expected);

        // The choice is gone: nothing until the sweep plans again.
        let after = plan(direct(), vec![change()]).after_edit(&gone, &day, &[]);
        assert_eq!((after.choice, after.reason), (None, None));
        assert_eq!((after.alternatives, after.sweep_leg_ids), (vec![], vec![7]));

        // With no train of the day's own left, accepting puts one back.
        let bus = [day_leg(1, None, (7, 20), (7, 30))];
        let whole = plan(direct(), vec![]);
        let gone = [removed("train", "WOK", "LBG")];
        assert_eq!(whole.after_edit(&gone, &bus, &[1]), whole);
    }

    #[test]
    fn added_legs_keep_their_place_around_a_new_plan() {
        let placed = |day: &[DayLeg], added: &[i64], new: &PlanOption| {
            place(day, added, &new.new_legs()).map(|(from, through, order)| {
                let order: Vec<String> = order
                    .iter()
                    .map(|placed| match placed {
                        Placed::New(index) => ends(&new.legs[*index]),
                        Placed::Kept(id) => id.to_string(),
                    })
                    .collect();
                (from, through, order.join(", "))
            })
        };
        let bus = |id| day_leg(id, None, (8, 16), (8, 26));
        let train = |id, to| day_leg(id, Some(to), (8, 0), (8, 30));
        // Before and after: outside what is replaced.
        assert_eq!(
            placed(&[bus(1), train(2, "LBG"), bus(3)], &[1, 3], &change()).unwrap(),
            (1, 1, "WOK WAT, Waterloo Waterloo East, WAE LBG".to_string())
        );
        // Between two trains: at the same change, in the place of its walk.
        let between = [train(1, "WAT"), bus(2), bus(3), train(4, "LBG")];
        assert_eq!(
            placed(&between, &[2, 3], &change()).unwrap(),
            (0, 3, "WOK WAT, 2, 3, WAE LBG".to_string())
        );
        // A walk of the plan's own there is replaced, as any of its legs.
        assert_eq!(
            placed(&between, &[2], &change()).unwrap(),
            (0, 3, "WOK WAT, 2, WAE LBG".to_string())
        );
        // No train calls where they change: nowhere.
        assert_eq!(placed(&between, &[2], &direct()), None);
        let elsewhere = way(vec![
            leg("train", "WOK", "CLJ", (8, 0), (8, 20)),
            leg("train", "CLJ", "LBG", (8, 25), (8, 45)),
        ]);
        assert_eq!(placed(&between, &[2], &elsewhere), None);

        // Every leg is theirs: by time.
        let around = [
            day_leg(1, None, (7, 20), (7, 30)),
            day_leg(2, None, (9, 0), (9, 10)),
        ];
        assert_eq!(
            placed(&around, &[1, 2], &direct()).unwrap(),
            (0, 1, "1, WOK LBG, 2".to_string())
        );
        assert_eq!(placed(&[], &[], &direct()), None);
    }

    #[test]
    fn a_way_connects_when_the_added_legs_reach_its_trains() {
        let bus = |dep, arr| day_leg(1, None, dep, arr);
        let train = |id, to| day_leg(id, Some(to), (8, 0), (8, 30));
        for (arrives, connects) in [((8, 0), true), ((8, 1), false)] {
            let day = [bus((7, 40), arrives), train(2, "LBG")];
            assert_eq!(direct().connects(&day, &[1]), connects, "{arrives:?}");
        }
        // One at a change starts when they get there, so it takes until 08:40
        // or 08:41.
        for (arrives, connects) in [((8, 26), true), ((8, 27), false)] {
            let day = [train(2, "WAT"), bus((8, 16), arrives), train(3, "LBG")];
            assert_eq!(change().connects(&day, &[1]), connects, "{arrives:?}");
        }
        // After the last train there is nothing to miss.
        let day = [train(2, "LBG"), bus((8, 10), (8, 20))];
        assert!(direct().connects(&day, &[1]));
    }

    #[test]
    fn london_minutes_count_past_midnight() {
        assert_eq!(london_minutes(at(8, 12), date()), 8 * 60 + 12);
        let next = common::zone::london_to_utc_earliest(
            date().succ_opt().unwrap().and_hms_opt(0, 30, 0).unwrap(),
        )
        .unwrap();
        assert_eq!(london_minutes(next, date()), 1440 + 30);
    }
}

/// Pins [`london_minutes`] (the London wall clock, not elapsed time) around
/// both clock changes of 2025 and 2026.
#[cfg(test)]
mod dst_pinning_tests {
    use super::*;

    /// `(date, instant, minutes from the date's London midnight by the wall
    /// clock)`.
    #[rustfmt::skip]
    const MINUTES: &[(&str, &str, i64)] = &[
        ("2025-03-29", "2025-03-29T22:00:00Z", 1320),
        ("2025-03-28", "2025-03-29T22:00:00Z", 2760),
        ("2025-03-30", "2025-03-29T22:00:00Z", -120),
        ("2025-03-29", "2025-03-29T23:00:00Z", 1380),
        ("2025-03-28", "2025-03-29T23:00:00Z", 2820),
        ("2025-03-30", "2025-03-29T23:00:00Z", -60),
        ("2025-03-29", "2025-03-29T23:30:00Z", 1410),
        ("2025-03-28", "2025-03-29T23:30:00Z", 2850),
        ("2025-03-30", "2025-03-29T23:30:00Z", -30),
        ("2025-03-30", "2025-03-30T00:00:00Z", 0),
        ("2025-03-29", "2025-03-30T00:00:00Z", 1440),
        ("2025-03-31", "2025-03-30T00:00:00Z", -1440),
        ("2025-03-30", "2025-03-30T00:30:00Z", 30),
        ("2025-03-29", "2025-03-30T00:30:00Z", 1470),
        ("2025-03-31", "2025-03-30T00:30:00Z", -1410),
        ("2025-03-30", "2025-03-30T00:59:00Z", 59),
        ("2025-03-29", "2025-03-30T00:59:00Z", 1499),
        ("2025-03-31", "2025-03-30T00:59:00Z", -1381),
        ("2025-03-30", "2025-03-30T01:00:00Z", 120),
        ("2025-03-29", "2025-03-30T01:00:00Z", 1560),
        ("2025-03-31", "2025-03-30T01:00:00Z", -1320),
        ("2025-03-30", "2025-03-30T01:01:00Z", 121),
        ("2025-03-29", "2025-03-30T01:01:00Z", 1561),
        ("2025-03-31", "2025-03-30T01:01:00Z", -1319),
        ("2025-03-30", "2025-03-30T01:30:00Z", 150),
        ("2025-03-29", "2025-03-30T01:30:00Z", 1590),
        ("2025-03-31", "2025-03-30T01:30:00Z", -1290),
        ("2025-03-30", "2025-03-30T01:59:00Z", 179),
        ("2025-03-29", "2025-03-30T01:59:00Z", 1619),
        ("2025-03-31", "2025-03-30T01:59:00Z", -1261),
        ("2025-03-30", "2025-03-30T02:00:00Z", 180),
        ("2025-03-29", "2025-03-30T02:00:00Z", 1620),
        ("2025-03-31", "2025-03-30T02:00:00Z", -1260),
        ("2025-03-30", "2025-03-30T02:30:00Z", 210),
        ("2025-03-29", "2025-03-30T02:30:00Z", 1650),
        ("2025-03-31", "2025-03-30T02:30:00Z", -1230),
        ("2025-03-30", "2025-03-30T03:00:00Z", 240),
        ("2025-03-29", "2025-03-30T03:00:00Z", 1680),
        ("2025-03-31", "2025-03-30T03:00:00Z", -1200),
        ("2025-03-30", "2025-03-30T12:00:00Z", 780),
        ("2025-03-29", "2025-03-30T12:00:00Z", 2220),
        ("2025-03-31", "2025-03-30T12:00:00Z", -660),
        ("2025-03-30", "2025-03-30T22:59:00Z", 1439),
        ("2025-03-29", "2025-03-30T22:59:00Z", 2879),
        ("2025-03-31", "2025-03-30T22:59:00Z", -1),
        ("2025-03-31", "2025-03-30T23:00:00Z", 0),
        ("2025-03-30", "2025-03-30T23:00:00Z", 1440),
        ("2025-04-01", "2025-03-30T23:00:00Z", -1440),
        ("2025-03-31", "2025-03-30T23:30:00Z", 30),
        ("2025-03-30", "2025-03-30T23:30:00Z", 1470),
        ("2025-04-01", "2025-03-30T23:30:00Z", -1410),
        ("2025-03-31", "2025-03-31T00:30:00Z", 90),
        ("2025-03-30", "2025-03-31T00:30:00Z", 1530),
        ("2025-04-01", "2025-03-31T00:30:00Z", -1350),
        ("2025-10-25", "2025-10-25T22:00:00Z", 1380),
        ("2025-10-24", "2025-10-25T22:00:00Z", 2820),
        ("2025-10-26", "2025-10-25T22:00:00Z", -60),
        ("2025-10-26", "2025-10-25T23:00:00Z", 0),
        ("2025-10-25", "2025-10-25T23:00:00Z", 1440),
        ("2025-10-27", "2025-10-25T23:00:00Z", -1440),
        ("2025-10-26", "2025-10-25T23:30:00Z", 30),
        ("2025-10-25", "2025-10-25T23:30:00Z", 1470),
        ("2025-10-27", "2025-10-25T23:30:00Z", -1410),
        ("2025-10-26", "2025-10-26T00:00:00Z", 60),
        ("2025-10-25", "2025-10-26T00:00:00Z", 1500),
        ("2025-10-27", "2025-10-26T00:00:00Z", -1380),
        ("2025-10-26", "2025-10-26T00:30:00Z", 90),
        ("2025-10-25", "2025-10-26T00:30:00Z", 1530),
        ("2025-10-27", "2025-10-26T00:30:00Z", -1350),
        ("2025-10-26", "2025-10-26T00:59:00Z", 119),
        ("2025-10-25", "2025-10-26T00:59:00Z", 1559),
        ("2025-10-27", "2025-10-26T00:59:00Z", -1321),
        ("2025-10-26", "2025-10-26T01:00:00Z", 60),
        ("2025-10-25", "2025-10-26T01:00:00Z", 1500),
        ("2025-10-27", "2025-10-26T01:00:00Z", -1380),
        ("2025-10-26", "2025-10-26T01:01:00Z", 61),
        ("2025-10-25", "2025-10-26T01:01:00Z", 1501),
        ("2025-10-27", "2025-10-26T01:01:00Z", -1379),
        ("2025-10-26", "2025-10-26T01:30:00Z", 90),
        ("2025-10-25", "2025-10-26T01:30:00Z", 1530),
        ("2025-10-27", "2025-10-26T01:30:00Z", -1350),
        ("2025-10-26", "2025-10-26T01:59:00Z", 119),
        ("2025-10-25", "2025-10-26T01:59:00Z", 1559),
        ("2025-10-27", "2025-10-26T01:59:00Z", -1321),
        ("2025-10-26", "2025-10-26T02:00:00Z", 120),
        ("2025-10-25", "2025-10-26T02:00:00Z", 1560),
        ("2025-10-27", "2025-10-26T02:00:00Z", -1320),
        ("2025-10-26", "2025-10-26T02:30:00Z", 150),
        ("2025-10-25", "2025-10-26T02:30:00Z", 1590),
        ("2025-10-27", "2025-10-26T02:30:00Z", -1290),
        ("2025-10-26", "2025-10-26T03:00:00Z", 180),
        ("2025-10-25", "2025-10-26T03:00:00Z", 1620),
        ("2025-10-27", "2025-10-26T03:00:00Z", -1260),
        ("2025-10-26", "2025-10-26T12:00:00Z", 720),
        ("2025-10-25", "2025-10-26T12:00:00Z", 2160),
        ("2025-10-27", "2025-10-26T12:00:00Z", -720),
        ("2025-10-26", "2025-10-26T22:59:00Z", 1379),
        ("2025-10-25", "2025-10-26T22:59:00Z", 2819),
        ("2025-10-27", "2025-10-26T22:59:00Z", -61),
        ("2025-10-26", "2025-10-26T23:00:00Z", 1380),
        ("2025-10-25", "2025-10-26T23:00:00Z", 2820),
        ("2025-10-27", "2025-10-26T23:00:00Z", -60),
        ("2025-10-26", "2025-10-26T23:30:00Z", 1410),
        ("2025-10-25", "2025-10-26T23:30:00Z", 2850),
        ("2025-10-27", "2025-10-26T23:30:00Z", -30),
        ("2025-10-27", "2025-10-27T00:30:00Z", 30),
        ("2025-10-26", "2025-10-27T00:30:00Z", 1470),
        ("2025-10-28", "2025-10-27T00:30:00Z", -1410),
        ("2025-12-31", "2025-12-31T22:00:00Z", 1320),
        ("2025-12-30", "2025-12-31T22:00:00Z", 2760),
        ("2026-01-01", "2025-12-31T22:00:00Z", -120),
        ("2025-12-31", "2025-12-31T22:59:00Z", 1379),
        ("2025-12-30", "2025-12-31T22:59:00Z", 2819),
        ("2026-01-01", "2025-12-31T22:59:00Z", -61),
        ("2025-12-31", "2025-12-31T23:00:00Z", 1380),
        ("2025-12-30", "2025-12-31T23:00:00Z", 2820),
        ("2026-01-01", "2025-12-31T23:00:00Z", -60),
        ("2025-12-31", "2025-12-31T23:30:00Z", 1410),
        ("2025-12-30", "2025-12-31T23:30:00Z", 2850),
        ("2026-01-01", "2025-12-31T23:30:00Z", -30),
        ("2025-12-31", "2025-12-31T23:59:00Z", 1439),
        ("2025-12-30", "2025-12-31T23:59:00Z", 2879),
        ("2026-01-01", "2025-12-31T23:59:00Z", -1),
        ("2026-01-01", "2026-01-01T00:00:00Z", 0),
        ("2025-12-31", "2026-01-01T00:00:00Z", 1440),
        ("2026-01-02", "2026-01-01T00:00:00Z", -1440),
        ("2026-01-01", "2026-01-01T00:30:00Z", 30),
        ("2025-12-31", "2026-01-01T00:30:00Z", 1470),
        ("2026-01-02", "2026-01-01T00:30:00Z", -1410),
        ("2026-01-01", "2026-01-01T00:59:00Z", 59),
        ("2025-12-31", "2026-01-01T00:59:00Z", 1499),
        ("2026-01-02", "2026-01-01T00:59:00Z", -1381),
        ("2026-01-01", "2026-01-01T01:00:00Z", 60),
        ("2025-12-31", "2026-01-01T01:00:00Z", 1500),
        ("2026-01-02", "2026-01-01T01:00:00Z", -1380),
        ("2026-01-01", "2026-01-01T01:30:00Z", 90),
        ("2025-12-31", "2026-01-01T01:30:00Z", 1530),
        ("2026-01-02", "2026-01-01T01:30:00Z", -1350),
        ("2026-01-01", "2026-01-01T01:59:00Z", 119),
        ("2025-12-31", "2026-01-01T01:59:00Z", 1559),
        ("2026-01-02", "2026-01-01T01:59:00Z", -1321),
        ("2026-01-01", "2026-01-01T02:00:00Z", 120),
        ("2025-12-31", "2026-01-01T02:00:00Z", 1560),
        ("2026-01-02", "2026-01-01T02:00:00Z", -1320),
        ("2026-01-01", "2026-01-01T02:30:00Z", 150),
        ("2025-12-31", "2026-01-01T02:30:00Z", 1590),
        ("2026-01-02", "2026-01-01T02:30:00Z", -1290),
        ("2026-01-15", "2026-01-15T22:00:00Z", 1320),
        ("2026-01-14", "2026-01-15T22:00:00Z", 2760),
        ("2026-01-16", "2026-01-15T22:00:00Z", -120),
        ("2026-01-15", "2026-01-15T22:59:00Z", 1379),
        ("2026-01-14", "2026-01-15T22:59:00Z", 2819),
        ("2026-01-16", "2026-01-15T22:59:00Z", -61),
        ("2026-01-15", "2026-01-15T23:00:00Z", 1380),
        ("2026-01-14", "2026-01-15T23:00:00Z", 2820),
        ("2026-01-16", "2026-01-15T23:00:00Z", -60),
        ("2026-01-15", "2026-01-15T23:30:00Z", 1410),
        ("2026-01-14", "2026-01-15T23:30:00Z", 2850),
        ("2026-01-16", "2026-01-15T23:30:00Z", -30),
        ("2026-01-15", "2026-01-15T23:59:00Z", 1439),
        ("2026-01-14", "2026-01-15T23:59:00Z", 2879),
        ("2026-01-16", "2026-01-15T23:59:00Z", -1),
        ("2026-01-16", "2026-01-16T00:00:00Z", 0),
        ("2026-01-15", "2026-01-16T00:00:00Z", 1440),
        ("2026-01-17", "2026-01-16T00:00:00Z", -1440),
        ("2026-01-16", "2026-01-16T00:30:00Z", 30),
        ("2026-01-15", "2026-01-16T00:30:00Z", 1470),
        ("2026-01-17", "2026-01-16T00:30:00Z", -1410),
        ("2026-01-16", "2026-01-16T00:59:00Z", 59),
        ("2026-01-15", "2026-01-16T00:59:00Z", 1499),
        ("2026-01-17", "2026-01-16T00:59:00Z", -1381),
        ("2026-01-16", "2026-01-16T01:00:00Z", 60),
        ("2026-01-15", "2026-01-16T01:00:00Z", 1500),
        ("2026-01-17", "2026-01-16T01:00:00Z", -1380),
        ("2026-01-16", "2026-01-16T01:30:00Z", 90),
        ("2026-01-15", "2026-01-16T01:30:00Z", 1530),
        ("2026-01-17", "2026-01-16T01:30:00Z", -1350),
        ("2026-01-16", "2026-01-16T01:59:00Z", 119),
        ("2026-01-15", "2026-01-16T01:59:00Z", 1559),
        ("2026-01-17", "2026-01-16T01:59:00Z", -1321),
        ("2026-01-16", "2026-01-16T02:00:00Z", 120),
        ("2026-01-15", "2026-01-16T02:00:00Z", 1560),
        ("2026-01-17", "2026-01-16T02:00:00Z", -1320),
        ("2026-01-16", "2026-01-16T02:30:00Z", 150),
        ("2026-01-15", "2026-01-16T02:30:00Z", 1590),
        ("2026-01-17", "2026-01-16T02:30:00Z", -1290),
        ("2026-03-28", "2026-03-28T22:00:00Z", 1320),
        ("2026-03-27", "2026-03-28T22:00:00Z", 2760),
        ("2026-03-29", "2026-03-28T22:00:00Z", -120),
        ("2026-03-28", "2026-03-28T23:00:00Z", 1380),
        ("2026-03-27", "2026-03-28T23:00:00Z", 2820),
        ("2026-03-29", "2026-03-28T23:00:00Z", -60),
        ("2026-03-28", "2026-03-28T23:30:00Z", 1410),
        ("2026-03-27", "2026-03-28T23:30:00Z", 2850),
        ("2026-03-29", "2026-03-28T23:30:00Z", -30),
        ("2026-03-29", "2026-03-29T00:00:00Z", 0),
        ("2026-03-28", "2026-03-29T00:00:00Z", 1440),
        ("2026-03-30", "2026-03-29T00:00:00Z", -1440),
        ("2026-03-29", "2026-03-29T00:30:00Z", 30),
        ("2026-03-28", "2026-03-29T00:30:00Z", 1470),
        ("2026-03-30", "2026-03-29T00:30:00Z", -1410),
        ("2026-03-29", "2026-03-29T00:59:00Z", 59),
        ("2026-03-28", "2026-03-29T00:59:00Z", 1499),
        ("2026-03-30", "2026-03-29T00:59:00Z", -1381),
        ("2026-03-29", "2026-03-29T01:00:00Z", 120),
        ("2026-03-28", "2026-03-29T01:00:00Z", 1560),
        ("2026-03-30", "2026-03-29T01:00:00Z", -1320),
        ("2026-03-29", "2026-03-29T01:01:00Z", 121),
        ("2026-03-28", "2026-03-29T01:01:00Z", 1561),
        ("2026-03-30", "2026-03-29T01:01:00Z", -1319),
        ("2026-03-29", "2026-03-29T01:30:00Z", 150),
        ("2026-03-28", "2026-03-29T01:30:00Z", 1590),
        ("2026-03-30", "2026-03-29T01:30:00Z", -1290),
        ("2026-03-29", "2026-03-29T01:59:00Z", 179),
        ("2026-03-28", "2026-03-29T01:59:00Z", 1619),
        ("2026-03-30", "2026-03-29T01:59:00Z", -1261),
        ("2026-03-29", "2026-03-29T02:00:00Z", 180),
        ("2026-03-28", "2026-03-29T02:00:00Z", 1620),
        ("2026-03-30", "2026-03-29T02:00:00Z", -1260),
        ("2026-03-29", "2026-03-29T02:30:00Z", 210),
        ("2026-03-28", "2026-03-29T02:30:00Z", 1650),
        ("2026-03-30", "2026-03-29T02:30:00Z", -1230),
        ("2026-03-29", "2026-03-29T03:00:00Z", 240),
        ("2026-03-28", "2026-03-29T03:00:00Z", 1680),
        ("2026-03-30", "2026-03-29T03:00:00Z", -1200),
        ("2026-03-29", "2026-03-29T12:00:00Z", 780),
        ("2026-03-28", "2026-03-29T12:00:00Z", 2220),
        ("2026-03-30", "2026-03-29T12:00:00Z", -660),
        ("2026-03-29", "2026-03-29T22:59:00Z", 1439),
        ("2026-03-28", "2026-03-29T22:59:00Z", 2879),
        ("2026-03-30", "2026-03-29T22:59:00Z", -1),
        ("2026-03-30", "2026-03-29T23:00:00Z", 0),
        ("2026-03-29", "2026-03-29T23:00:00Z", 1440),
        ("2026-03-31", "2026-03-29T23:00:00Z", -1440),
        ("2026-03-30", "2026-03-29T23:30:00Z", 30),
        ("2026-03-29", "2026-03-29T23:30:00Z", 1470),
        ("2026-03-31", "2026-03-29T23:30:00Z", -1410),
        ("2026-03-30", "2026-03-30T00:30:00Z", 90),
        ("2026-03-29", "2026-03-30T00:30:00Z", 1530),
        ("2026-03-31", "2026-03-30T00:30:00Z", -1350),
        ("2026-06-30", "2026-06-30T22:00:00Z", 1380),
        ("2026-06-29", "2026-06-30T22:00:00Z", 2820),
        ("2026-07-01", "2026-06-30T22:00:00Z", -60),
        ("2026-06-30", "2026-06-30T22:59:00Z", 1439),
        ("2026-06-29", "2026-06-30T22:59:00Z", 2879),
        ("2026-07-01", "2026-06-30T22:59:00Z", -1),
        ("2026-07-01", "2026-06-30T23:00:00Z", 0),
        ("2026-06-30", "2026-06-30T23:00:00Z", 1440),
        ("2026-07-02", "2026-06-30T23:00:00Z", -1440),
        ("2026-07-01", "2026-06-30T23:30:00Z", 30),
        ("2026-06-30", "2026-06-30T23:30:00Z", 1470),
        ("2026-07-02", "2026-06-30T23:30:00Z", -1410),
        ("2026-07-01", "2026-06-30T23:59:00Z", 59),
        ("2026-06-30", "2026-06-30T23:59:00Z", 1499),
        ("2026-07-02", "2026-06-30T23:59:00Z", -1381),
        ("2026-07-01", "2026-07-01T00:00:00Z", 60),
        ("2026-06-30", "2026-07-01T00:00:00Z", 1500),
        ("2026-07-02", "2026-07-01T00:00:00Z", -1380),
        ("2026-07-01", "2026-07-01T00:30:00Z", 90),
        ("2026-06-30", "2026-07-01T00:30:00Z", 1530),
        ("2026-07-02", "2026-07-01T00:30:00Z", -1350),
        ("2026-07-01", "2026-07-01T00:59:00Z", 119),
        ("2026-06-30", "2026-07-01T00:59:00Z", 1559),
        ("2026-07-02", "2026-07-01T00:59:00Z", -1321),
        ("2026-07-01", "2026-07-01T01:00:00Z", 120),
        ("2026-06-30", "2026-07-01T01:00:00Z", 1560),
        ("2026-07-02", "2026-07-01T01:00:00Z", -1320),
        ("2026-07-01", "2026-07-01T01:30:00Z", 150),
        ("2026-06-30", "2026-07-01T01:30:00Z", 1590),
        ("2026-07-02", "2026-07-01T01:30:00Z", -1290),
        ("2026-07-01", "2026-07-01T01:59:00Z", 179),
        ("2026-06-30", "2026-07-01T01:59:00Z", 1619),
        ("2026-07-02", "2026-07-01T01:59:00Z", -1261),
        ("2026-07-01", "2026-07-01T02:00:00Z", 180),
        ("2026-06-30", "2026-07-01T02:00:00Z", 1620),
        ("2026-07-02", "2026-07-01T02:00:00Z", -1260),
        ("2026-07-01", "2026-07-01T02:30:00Z", 210),
        ("2026-06-30", "2026-07-01T02:30:00Z", 1650),
        ("2026-07-02", "2026-07-01T02:30:00Z", -1230),
        ("2026-07-15", "2026-07-15T22:00:00Z", 1380),
        ("2026-07-14", "2026-07-15T22:00:00Z", 2820),
        ("2026-07-16", "2026-07-15T22:00:00Z", -60),
        ("2026-07-15", "2026-07-15T22:59:00Z", 1439),
        ("2026-07-14", "2026-07-15T22:59:00Z", 2879),
        ("2026-07-16", "2026-07-15T22:59:00Z", -1),
        ("2026-07-16", "2026-07-15T23:00:00Z", 0),
        ("2026-07-15", "2026-07-15T23:00:00Z", 1440),
        ("2026-07-17", "2026-07-15T23:00:00Z", -1440),
        ("2026-07-16", "2026-07-15T23:30:00Z", 30),
        ("2026-07-15", "2026-07-15T23:30:00Z", 1470),
        ("2026-07-17", "2026-07-15T23:30:00Z", -1410),
        ("2026-07-16", "2026-07-15T23:59:00Z", 59),
        ("2026-07-15", "2026-07-15T23:59:00Z", 1499),
        ("2026-07-17", "2026-07-15T23:59:00Z", -1381),
        ("2026-07-16", "2026-07-16T00:00:00Z", 60),
        ("2026-07-15", "2026-07-16T00:00:00Z", 1500),
        ("2026-07-17", "2026-07-16T00:00:00Z", -1380),
        ("2026-07-16", "2026-07-16T00:30:00Z", 90),
        ("2026-07-15", "2026-07-16T00:30:00Z", 1530),
        ("2026-07-17", "2026-07-16T00:30:00Z", -1350),
        ("2026-07-16", "2026-07-16T00:59:00Z", 119),
        ("2026-07-15", "2026-07-16T00:59:00Z", 1559),
        ("2026-07-17", "2026-07-16T00:59:00Z", -1321),
        ("2026-07-16", "2026-07-16T01:00:00Z", 120),
        ("2026-07-15", "2026-07-16T01:00:00Z", 1560),
        ("2026-07-17", "2026-07-16T01:00:00Z", -1320),
        ("2026-07-16", "2026-07-16T01:30:00Z", 150),
        ("2026-07-15", "2026-07-16T01:30:00Z", 1590),
        ("2026-07-17", "2026-07-16T01:30:00Z", -1290),
        ("2026-07-16", "2026-07-16T01:59:00Z", 179),
        ("2026-07-15", "2026-07-16T01:59:00Z", 1619),
        ("2026-07-17", "2026-07-16T01:59:00Z", -1261),
        ("2026-07-16", "2026-07-16T02:00:00Z", 180),
        ("2026-07-15", "2026-07-16T02:00:00Z", 1620),
        ("2026-07-17", "2026-07-16T02:00:00Z", -1260),
        ("2026-07-16", "2026-07-16T02:30:00Z", 210),
        ("2026-07-15", "2026-07-16T02:30:00Z", 1650),
        ("2026-07-17", "2026-07-16T02:30:00Z", -1230),
        ("2026-10-24", "2026-10-24T22:00:00Z", 1380),
        ("2026-10-23", "2026-10-24T22:00:00Z", 2820),
        ("2026-10-25", "2026-10-24T22:00:00Z", -60),
        ("2026-10-25", "2026-10-24T23:00:00Z", 0),
        ("2026-10-24", "2026-10-24T23:00:00Z", 1440),
        ("2026-10-26", "2026-10-24T23:00:00Z", -1440),
        ("2026-10-25", "2026-10-24T23:30:00Z", 30),
        ("2026-10-24", "2026-10-24T23:30:00Z", 1470),
        ("2026-10-26", "2026-10-24T23:30:00Z", -1410),
        ("2026-10-25", "2026-10-25T00:00:00Z", 60),
        ("2026-10-24", "2026-10-25T00:00:00Z", 1500),
        ("2026-10-26", "2026-10-25T00:00:00Z", -1380),
        ("2026-10-25", "2026-10-25T00:30:00Z", 90),
        ("2026-10-24", "2026-10-25T00:30:00Z", 1530),
        ("2026-10-26", "2026-10-25T00:30:00Z", -1350),
        ("2026-10-25", "2026-10-25T00:59:00Z", 119),
        ("2026-10-24", "2026-10-25T00:59:00Z", 1559),
        ("2026-10-26", "2026-10-25T00:59:00Z", -1321),
        ("2026-10-25", "2026-10-25T01:00:00Z", 60),
        ("2026-10-24", "2026-10-25T01:00:00Z", 1500),
        ("2026-10-26", "2026-10-25T01:00:00Z", -1380),
        ("2026-10-25", "2026-10-25T01:01:00Z", 61),
        ("2026-10-24", "2026-10-25T01:01:00Z", 1501),
        ("2026-10-26", "2026-10-25T01:01:00Z", -1379),
        ("2026-10-25", "2026-10-25T01:30:00Z", 90),
        ("2026-10-24", "2026-10-25T01:30:00Z", 1530),
        ("2026-10-26", "2026-10-25T01:30:00Z", -1350),
        ("2026-10-25", "2026-10-25T01:59:00Z", 119),
        ("2026-10-24", "2026-10-25T01:59:00Z", 1559),
        ("2026-10-26", "2026-10-25T01:59:00Z", -1321),
        ("2026-10-25", "2026-10-25T02:00:00Z", 120),
        ("2026-10-24", "2026-10-25T02:00:00Z", 1560),
        ("2026-10-26", "2026-10-25T02:00:00Z", -1320),
        ("2026-10-25", "2026-10-25T02:30:00Z", 150),
        ("2026-10-24", "2026-10-25T02:30:00Z", 1590),
        ("2026-10-26", "2026-10-25T02:30:00Z", -1290),
        ("2026-10-25", "2026-10-25T03:00:00Z", 180),
        ("2026-10-24", "2026-10-25T03:00:00Z", 1620),
        ("2026-10-26", "2026-10-25T03:00:00Z", -1260),
        ("2026-10-25", "2026-10-25T12:00:00Z", 720),
        ("2026-10-24", "2026-10-25T12:00:00Z", 2160),
        ("2026-10-26", "2026-10-25T12:00:00Z", -720),
        ("2026-10-25", "2026-10-25T22:59:00Z", 1379),
        ("2026-10-24", "2026-10-25T22:59:00Z", 2819),
        ("2026-10-26", "2026-10-25T22:59:00Z", -61),
        ("2026-10-25", "2026-10-25T23:00:00Z", 1380),
        ("2026-10-24", "2026-10-25T23:00:00Z", 2820),
        ("2026-10-26", "2026-10-25T23:00:00Z", -60),
        ("2026-10-25", "2026-10-25T23:30:00Z", 1410),
        ("2026-10-24", "2026-10-25T23:30:00Z", 2850),
        ("2026-10-26", "2026-10-25T23:30:00Z", -30),
        ("2026-10-26", "2026-10-26T00:30:00Z", 30),
        ("2026-10-25", "2026-10-26T00:30:00Z", 1470),
        ("2026-10-27", "2026-10-26T00:30:00Z", -1410),
    ];

    #[test]
    fn london_minutes_match_the_table() {
        for &(date, at, expected) in MINUTES {
            assert_eq!(
                london_minutes(at.parse().unwrap(), date.parse().unwrap()),
                expected,
                "{at} since {date}"
            );
        }
    }
}
