//! The current leg of a journey: the one a list row shows the journey by.
//! `GET /Journeys/mine` and the group rows (`GET /groups/{id}/journeys`,
//! `GET /groups/shared-journeys`) use this one rule, so a member sees the leg
//! the traveller sees, but for the way to the first train ([`LeadIn`]).
//!
//! It is the earliest leg that isn't over, else the last leg, so a journey
//! always has one. A leg is over:
//!
//! - an untracked leg, once its planned arrival has passed;
//! - a train leg, once the traveller has arrived at the leg's own destination
//!   (`leg_arrival`, as `arrivedAtDestination` on the journey page: evidence,
//!   never a forecast), however far the train still runs;
//! - a train leg with no such evidence, once its train is `completed`, unless
//!   the train's call at the leg's destination was cancelled. A train cut
//!   short beyond that call, or that started late, still made it. That is
//!   about the train alone: it is no proof that the traveller was on it.
//!
//! So a leg whose train was cancelled before the traveller got there stays the
//! current one until they change the plan, and a leg with no train picked is
//! never over.
//!
//! A group row is about the traveller's trains, so it leaves out the untracked
//! legs before the first train leg: while the traveller is still on that walk or
//! Tube ride, the row already shows the train they are on their way to. A
//! journey with no train leg keeps them, and an untracked leg after a train is
//! shown as on the traveller's own list.
//!
//! Nothing is stored: each read judges the legs again. If a report is
//! withdrawn or corrected so that it no longer shows the arrival, the row goes
//! back to that leg.
//!
//! The list queries return every leg of the listed journeys and [`pick`]
//! keeps one row for each, judging all the legs in one batch.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::PgPool;

use crate::data::journeys::{LegEnd, leg_crs_sql, leg_status_sql};
use crate::data::leg_arrival::{LegArrival, LegInput};
use crate::data::leg_visit::alight_cancelled;

/// What the rule needs to know about a leg, from [`leg_facts_sql`].
#[expect(
    clippy::struct_excessive_bools,
    reason = "a query row: each flag is one SQL condition"
)]
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct LegFacts {
    #[sqlx(rename = "cl_id")]
    pub id: i64,
    #[sqlx(rename = "cl_order")]
    pub order: i32,
    /// An untracked leg (a walk, a Tube ride), planned times or not.
    #[sqlx(rename = "cl_untracked")]
    pub untracked: bool,
    /// A train leg with a train picked.
    #[sqlx(rename = "cl_has_train")]
    pub has_train: bool,
    /// An untracked leg's planned arrival.
    #[sqlx(rename = "cl_untracked_end")]
    pub untracked_end: Option<DateTime<Utc>>,
    #[sqlx(rename = "cl_service_date")]
    pub service_date: NaiveDate,
    #[sqlx(rename = "cl_sub_service_date")]
    pub subscription_service_date: Option<NaiveDate>,
    #[sqlx(rename = "cl_trains_id")]
    pub trains_id: Option<i64>,
    #[sqlx(rename = "cl_train_uid")]
    pub train_uid: Option<String>,
    /// The leg's own ends (`leg_crs_sql`: its own code, else the pin's, else
    /// the train's), not the subscription's pin.
    #[sqlx(rename = "cl_origin_crs")]
    pub origin_crs: Option<String>,
    #[sqlx(rename = "cl_destination_crs")]
    pub destination_crs: Option<String>,
    #[sqlx(rename = "cl_pin_origin_crs")]
    pub pin_origin_crs: Option<String>,
    #[sqlx(rename = "cl_pin_departure")]
    pub pin_scheduled_departure: Option<DateTime<Utc>>,
    #[sqlx(rename = "cl_working_delay")]
    pub working_delay_minutes: Option<i32>,
    /// The train's current status is `completed` (not the leg's recorded
    /// outcome).
    #[sqlx(rename = "cl_train_completed")]
    pub train_completed: bool,
    /// The leg's status (`leg_status_sql`), the recorded outcome included, is
    /// `completed`.
    #[sqlx(rename = "cl_completed")]
    pub completed: bool,
    /// That status is `cancelled`, wherever the train was when it happened.
    #[sqlx(rename = "cl_cancelled")]
    pub cancelled: bool,
}

/// [`LegFacts`]' columns, to select from a query that already has them.
pub(crate) const LEG_FACTS_COLUMNS: [&str; 17] = [
    "cl_id",
    "cl_order",
    "cl_untracked",
    "cl_has_train",
    "cl_untracked_end",
    "cl_service_date",
    "cl_sub_service_date",
    "cl_trains_id",
    "cl_train_uid",
    "cl_origin_crs",
    "cl_destination_crs",
    "cl_pin_origin_crs",
    "cl_pin_departure",
    "cl_working_delay",
    "cl_train_completed",
    "cl_completed",
    "cl_cancelled",
];

/// The select list for [`LegFacts`], for a query's `jl` leg, `ts`
/// subscription, `tr` train and `cs` state.
pub(crate) fn leg_facts_sql() -> String {
    let origin = leg_crs_sql(LegEnd::Origin, "jl", "ts", "tr");
    let destination = leg_crs_sql(LegEnd::Destination, "jl", "ts", "tr");
    let status = leg_status_sql("jl", "ts", "cs");
    format!(
        "jl.id AS cl_id, jl.leg_order::int AS cl_order, \
         (jl.kind = 'untracked') AS cl_untracked, \
         (jl.kind = 'train' AND ts.id IS NOT NULL) AS cl_has_train, \
         (CASE WHEN jl.kind = 'untracked' THEN jl.planned_arrival END) AS cl_untracked_end, \
         jl.service_date AS cl_service_date, ts.service_date AS cl_sub_service_date, \
         ts.trains_id AS cl_trains_id, tr.train_uid AS cl_train_uid, \
         {origin} AS cl_origin_crs, {destination} AS cl_destination_crs, \
         COALESCE(ts.pin_origin_crs, tr.origin_crs) AS cl_pin_origin_crs, \
         COALESCE(ts.pin_scheduled_departure, tr.scheduled_departure) AS cl_pin_departure, \
         cs.delay_minutes AS cl_working_delay, \
         COALESCE(cs.status = 'completed', FALSE) AS cl_train_completed, \
         COALESCE({status} = 'completed', FALSE) AS cl_completed, \
         COALESCE({status} = 'cancelled', FALSE) AS cl_cancelled"
    )
}

impl LegFacts {
    /// The date the leg's train is looked up on: the subscription's, as the
    /// journey page's tracked state has it, else the leg's own.
    pub(crate) fn lookup_date(&self) -> NaiveDate {
        self.subscription_service_date.unwrap_or(self.service_date)
    }

    /// The leg as `leg_arrival` judges it; `None` with no train or no
    /// destination.
    pub(crate) fn input(&self) -> Option<LegInput> {
        if !self.has_train {
            return None;
        }
        Some(LegInput {
            leg_id: self.id,
            leg_service_date: self.service_date,
            trains_id: self.trains_id,
            train_uid: self.train_uid.clone(),
            service_date: self.lookup_date(),
            destination: self.destination_crs.clone()?,
            origin: self.origin_crs.clone(),
            working_delay_minutes: self.working_delay_minutes,
            pin_origin_crs: self.pin_origin_crs.clone(),
            pin_scheduled_departure: self.pin_scheduled_departure,
            train_completed: self.train_completed,
        })
    }

    /// Whether the leg is over (the module's rule). `cut_short`: the train's
    /// call at the leg's destination was cancelled.
    fn is_over(&self, arrived: bool, cut_short: bool, now: DateTime<Utc>) -> bool {
        self.untracked_end.is_some_and(|end| end <= now)
            || (self.has_train && (arrived || (self.completed && !cut_short)))
    }
}

/// How each leg was judged, by leg id; a leg `leg_arrival` could not judge has
/// the default.
pub(crate) type Arrivals = HashMap<i64, LegArrival>;

/// What a list does with the untracked legs before a journey's first train leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeadIn {
    /// They are legs like any other: the traveller's own list.
    Shown,
    /// They are left out, unless the journey has no train leg: the group lists.
    Skipped,
}

impl LeadIn {
    /// Drops the legs that the list leaves out; `legs` is one journey's, in
    /// order.
    fn apply<T>(self, legs: &mut Vec<T>, facts: impl Fn(&T) -> &LegFacts) {
        if self == Self::Skipped
            && let Some(first_train) = legs.iter().position(|row| !facts(row).untracked)
        {
            legs.drain(..first_train);
        }
    }
}

/// Keeps the current leg's row for each journey in `rows` (one row per leg),
/// with the journeys in the order they first appear. `journey` names a row's
/// journey, which can be listed twice (once per group). `input` is the leg as
/// it is to be judged, `None` for one not to judge. A fixed number of batched
/// reads, however many rows.
pub(crate) async fn pick<T, K: Eq + Hash>(
    pool: &PgPool,
    rows: Vec<T>,
    now: DateTime<Utc>,
    lead_in: LeadIn,
    journey: impl Fn(&T) -> K,
    facts: impl Fn(&T) -> &LegFacts,
    input: impl Fn(&T) -> Option<LegInput>,
) -> (Vec<T>, Arrivals) {
    let mut asked = HashSet::new();
    let inputs: Vec<Option<LegInput>> = rows
        .iter()
        .filter_map(&input)
        .filter(|input| asked.insert(input.leg_id))
        .map(Some)
        .collect();
    let judged = match crate::data::leg_arrival::judge_legs(pool, &inputs).await {
        Ok(judged) => judged,
        Err(err) => {
            tracing::warn!(error = ?err, "could not read leg arrivals; going by the trains alone");
            vec![LegArrival::default(); inputs.len()]
        }
    };
    let arrivals: Arrivals = inputs
        .iter()
        .flatten()
        .map(|input| input.leg_id)
        .zip(judged)
        .collect();
    let arrived = |leg: &LegFacts| arrivals.get(&leg.id).is_some_and(|a| a.arrived);

    let mut slots: HashMap<K, usize> = HashMap::new();
    let mut journeys: Vec<Vec<T>> = Vec::new();
    for row in rows {
        let slot = *slots.entry(journey(&row)).or_insert_with(|| {
            journeys.push(Vec::new());
            journeys.len() - 1
        });
        journeys[slot].push(row);
    }

    // Only a finished train that the traveller is not known to have got off
    // needs asking about.
    let unclear: Vec<(i64, Option<&str>)> = journeys
        .iter()
        .filter(|legs| legs.len() > 1)
        .flatten()
        .map(&facts)
        .filter(|leg| leg.train_completed && !arrived(leg))
        .filter_map(|leg| Some((leg.trains_id?, Some("completed"))))
        .collect();
    let cancelled = if unclear.is_empty() {
        HashMap::new()
    } else {
        crate::data::cancellation::cancelled_runs(pool, &unclear)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(error = ?err, "could not read which trains were part cancelled");
                HashMap::new()
            })
    };

    let current = journeys
        .into_iter()
        .filter_map(|mut legs| {
            legs.sort_by_key(|row| facts(row).order);
            lead_in.apply(&mut legs, &facts);
            let at = legs
                .iter()
                .position(|row| {
                    let leg = facts(row);
                    let stops = leg
                        .trains_id
                        .and_then(|id| cancelled.get(&id)?.stops.as_deref());
                    let cut_short = stops.zip(leg.destination_crs.as_deref()).is_some_and(
                        |(stops, destination)| {
                            let chosen = arrivals.get(&leg.id).and_then(|a| a.calls);
                            alight_cancelled(stops, destination, chosen)
                        },
                    );
                    !leg.is_over(arrived(leg), cut_short, now)
                })
                .unwrap_or(legs.len() - 1);
            legs.into_iter().nth(at)
        })
        .collect();
    (current, arrivals)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-12-25T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn a_train_leg_is_over_on_arrival_or_a_completed_train_not_on_a_cancellation() {
        let running = LegFacts {
            has_train: true,
            ..LegFacts::default()
        };
        let completed = LegFacts {
            completed: true,
            ..running.clone()
        };
        assert!(!running.is_over(false, false, now()));
        assert!(
            running.is_over(true, false, now()),
            "got off, still running"
        );
        assert!(
            running.is_over(true, true, now()),
            "a report beats the cancellation"
        );
        assert!(completed.is_over(false, false, now()), "outcome not known");
        assert!(!completed.is_over(false, true, now()), "cut short before");
    }

    #[test]
    fn an_untracked_leg_goes_by_its_planned_arrival_and_an_open_leg_is_never_over() {
        let walk = |end: &str| LegFacts {
            untracked_end: Some(end.parse().unwrap()),
            ..LegFacts::default()
        };
        assert!(walk("2026-12-25T12:00:00Z").is_over(false, false, now()));
        assert!(!walk("2026-12-25T12:01:00Z").is_over(false, false, now()));
        assert!(!LegFacts::default().is_over(false, false, now()));
    }

    #[test]
    fn a_group_list_leaves_out_only_the_untracked_legs_before_the_first_train_leg() {
        // `u` is an untracked leg, `t` a train leg.
        let kept = |lead_in: LeadIn, kinds: &str| {
            let mut legs: Vec<LegFacts> = kinds
                .chars()
                .map(|kind| LegFacts {
                    untracked: kind == 'u',
                    ..LegFacts::default()
                })
                .collect();
            lead_in.apply(&mut legs, |leg| leg);
            legs.iter()
                .map(|leg| if leg.untracked { 'u' } else { 't' })
                .collect::<String>()
        };
        for (kinds, group) in [
            ("ut", "t"),
            ("uutut", "tut"),
            ("tut", "tut"),
            ("tu", "tu"),
            ("uu", "uu"),
        ] {
            assert_eq!(kept(LeadIn::Skipped, kinds), group, "{kinds}");
            assert_eq!(kept(LeadIn::Shown, kinds), kinds, "{kinds}");
        }
    }

    #[test]
    fn the_columns_are_the_ones_the_query_selects() {
        let sql = leg_facts_sql();
        for column in LEG_FACTS_COLUMNS {
            assert!(sql.contains(&format!(" AS {column}")), "{column}");
        }
        assert_eq!(sql.matches(" AS cl_").count(), LEG_FACTS_COLUMNS.len());
    }
}
