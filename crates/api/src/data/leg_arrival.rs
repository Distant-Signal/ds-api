//! Each leg's own delay and arrival on the journey page (the evidence of
//! arrival, [`read_evidence_for`], is shared with the sweep that records a
//! leg's outcome, `leg_outcomes`): the delay is
//! measured at the LEG's destination (`journey_legs.destination_crs`, else
//! the subscription's pin, else the train's: `ds_store::trains::leg_crs_sql`,
//! which `list_legs_for_journey` already applies), not at the subscription's
//! pin destination, which can be a later stop than the passenger's.
//!
//! The evidence of arrival is a TRUST report at the leg's destination made
//! AFTER the leg's boarding (later than the train's earliest DEPARTURE at
//! the leg's origin, else, where the leg boards at the subscription's own
//! origin, later than its scheduled departure), and
//! already made: an ARRIVAL; or, for a leg that is not a loop and does not
//! end at its train's origin (so the departure is not the train starting
//! out), a DEPARTURE, because some stations report only that. A loop leg,
//! or a leg ending where its train started, has no such departure to
//! count, so it needs the real ARRIVAL.
//!
//! The rules, in order, for a train leg with a destination:
//!
//! 1. The leg's outcome is recorded (`final_recorded_at`, `leg_outcomes`),
//!    is not a cancellation with no delay, and can be trusted: the evidence
//!    above exists, or the train is `completed`, or the data is settled
//!    (the `trains` row is gone and the date is past, or the service date
//!    is over a day old; an overnight train is still running after
//!    midnight, so "before today" is not enough). The sweep used to record
//!    on any measured report at the destination, a departure from a loop's
//!    start among them, and rows recorded then still carry that delay; it
//!    is why settled data is trusted only once it is over a day old. A recorded cancellation is trusted only with the
//!    evidence. Then arrived; the delay is the measured one at the
//!    destination when the evidence gives one, else the recorded one
//!    (`delayBasis` `public`, not provisional), or none when none was
//!    recorded, never a forecast to another stop. A recorded `completed`
//!    leg with no delay counts as arrived: the train is over and the
//!    passenger presumably got there. This holds with the `trains` row
//!    pruned, which is how an old leg is served.
//! 2. The evidence exists: arrived, `arrivedAt` its time (`null` for a
//!    departure), the delay the one measured there, not provisional. The
//!    train's own status does not matter: a train that carries on and is
//!    cancelled, or is still `en_route`, past the passenger's stop has not
//!    changed what happened at it.
//! 3. Otherwise not arrived: the live forecast at the destination
//!    (provisional). A delay `stop_delays` calls measured without that
//!    evidence (a loop's own departure, a report before boarding) is not
//!    served as measured: the forecast is the running delay (`working`,
//!    provisional).
//!
//! Delay Repay (`journey_tickets::leg_delay_repays`, the `delayRepay` of
//! each owner's leg) judges a leg the same way ([`judge`], with the same
//! evidence for `delay_repay_outcome`): a measured delay and an `arrived`
//! or `departedOnly` outcome only on the evidence, a recorded outcome
//! trusted as above, otherwise the forecast. So does
//! `GET /Journeys/reliability` (`data::reliability::leg_run`), for every
//! leg whose train data is still held; a leg whose train row is gone is
//! read from its recorded outcome as above.
//!
//! The group lists (`GET /groups/{id}/journeys`, `GET
//! /groups/shared-journeys`, `data::groups`) judge each row's summarised
//! train leg the same way, through [`judge_legs`], so a member whose leg
//! ends before the train does is not shown the delay at the pin.
//!
//! Each leg is judged on its own ends: two legs on one subscription do not
//! share an answer. A leg with no destination at all keeps the delay the
//! tracked train state was built with.
//!
//! Known limits: with no reported origin departure, and a leg not boarding
//! at the subscription's origin, nothing bounds the boarding below; and a
//! station the train visits twice uses the first origin departure, so an
//! earlier visit's report can count; and a leg whose evidence is a
//! DEPARTURE takes the latest ARRIVAL at the destination first, which on a
//! route that visits the destination before the origin (a lasso) may be one
//! made before boarding (theoretical).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::data::journeys::JourneyLegWithNamesRow;
use crate::data::stop_delay::{DelayBasis, StopDelay, StopDelayTarget};
use crate::data::train_tracking::TrackedTrainState;

/// What the journey page serves for one leg's delay and arrival.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LegArrival {
    /// Whether `delay` replaces the state's own (false: the leg could not
    /// be retargeted, leave the state alone).
    pub retargeted: bool,
    pub delay: Option<StopDelay>,
    pub arrived: bool,
    pub arrived_at: Option<DateTime<Utc>>,
}

/// A leg's recorded outcome, as `leg_outcomes` writes it.
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
struct Outcome {
    id: i64,
    final_arrival_delay_minutes: Option<i32>,
    final_train_cancelled: Option<bool>,
    final_recorded_at: Option<DateTime<Utc>>,
}

impl Outcome {
    /// Whether the outcome is recorded, and says the passenger arrived: not
    /// a cancellation with no delay.
    fn arrived(&self) -> bool {
        self.final_recorded_at.is_some()
            && !(self.final_train_cancelled == Some(true)
                && self.final_arrival_delay_minutes.is_none())
    }
}

/// The report that shows the passenger got to the leg's destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Evidence {
    Arrival(DateTime<Utc>),
    /// A departure from the destination: no arrival time.
    Departure,
}

impl Evidence {
    fn at(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Arrival(at) => Some(at),
            Self::Departure => None,
        }
    }
}

/// What `decide` is given for one leg.
#[derive(Debug, Clone, Copy, Default)]
struct Facts {
    outcome: Option<Outcome>,
    evidence: Option<Evidence>,
    /// `stop_delays` at the leg's destination.
    stop_delay: Option<StopDelay>,
    /// The train's running delay.
    working_delay: Option<i32>,
    train_completed: bool,
    /// The train's data is settled: its row is gone and the service date
    /// is past, or the service date is more than a day old (as
    /// `leg_outcomes::decide`'s `stale`). Not merely "before today": an
    /// overnight train is still running.
    settled: bool,
}

/// The pure decision.
fn decide(facts: Facts) -> LegArrival {
    let at = facts.evidence.and_then(Evidence::at);
    if let Some(outcome) = facts.outcome.filter(Outcome::arrived) {
        // A recorded cancellation is an arrival only with evidence that the
        // train reached the destination; any other record needs that
        // evidence, or a finished train, or settled data.
        let trusted = if outcome.final_train_cancelled == Some(true) {
            facts.evidence.is_some()
        } else {
            facts.evidence.is_some() || facts.train_completed || facts.settled
        };
        if trusted {
            // With evidence the measured delay at the stop is the current
            // truth (a record made on an earlier report may differ); the
            // record is the fallback and the answer once the data is gone.
            let measured = facts
                .evidence
                .and(facts.stop_delay)
                .filter(|delay| !delay.provisional);
            let recorded = outcome
                .final_arrival_delay_minutes
                .map(|minutes| StopDelay {
                    minutes,
                    basis: DelayBasis::Public,
                    provisional: false,
                });
            return LegArrival {
                retargeted: true,
                delay: measured.or(recorded),
                arrived: true,
                arrived_at: at,
            };
        }
    }
    if facts.evidence.is_some() {
        return LegArrival {
            retargeted: true,
            delay: facts.stop_delay.filter(|delay| !delay.provisional),
            arrived: true,
            arrived_at: at,
        };
    }
    // Not arrived: never a measured delay without the evidence.
    let delay = match facts.stop_delay {
        Some(delay) if !delay.provisional => facts.working_delay.map(|minutes| StopDelay {
            minutes,
            basis: DelayBasis::Working,
            provisional: true,
        }),
        other => other,
    };
    LegArrival {
        retargeted: true,
        delay,
        arrived: false,
        arrived_at: None,
    }
}

/// Whether a train's data is settled (`Facts::settled`): its row is gone
/// and the service date is past, or the service date is over a day old.
pub(crate) fn settled(row_gone: bool, service_date: chrono::NaiveDate) -> bool {
    settled_on(crate::routes::london_today(), row_gone, service_date)
}

/// [`settled`] as of `today` (London), for a caller handed its own date.
pub(crate) fn settled_on(
    today: chrono::NaiveDate,
    row_gone: bool,
    service_date: chrono::NaiveDate,
) -> bool {
    (row_gone && service_date < today) || service_date < today - chrono::Days::new(1)
}

/// [`decide`] for one leg from its parts, for Delay Repay
/// (`journey_tickets::leg_delay_repays`), which judges a leg's arrival
/// exactly as the journey page does. `recorded` is the leg's recorded
/// `(delay, cancelled)`, when it has an outcome.
pub(crate) fn judge(
    recorded: Option<(Option<i32>, Option<bool>)>,
    evidence: Option<Evidence>,
    stop_delay: Option<StopDelay>,
    working_delay: Option<i32>,
    train_completed: bool,
    settled: bool,
) -> LegArrival {
    decide(Facts {
        outcome: recorded.map(|(delay, cancelled)| Outcome {
            id: 0,
            final_arrival_delay_minutes: delay,
            final_train_cancelled: cancelled,
            final_recorded_at: Some(DateTime::<Utc>::UNIX_EPOCH),
        }),
        evidence,
        stop_delay,
        working_delay,
        train_completed,
        settled,
    })
}

/// What [`judge_legs`] needs to judge one train leg: the leg, its train and
/// where the passenger boards and gets off. Built from a journey page's leg
/// and tracked state ([`for_legs`]) or from a group row
/// (`data::groups`), so every surface judges a leg the same way.
#[derive(Debug, Clone)]
pub(crate) struct LegInput {
    pub leg_id: i64,
    /// The leg's own service date (`journey_legs.service_date`), for
    /// whether its data is settled.
    pub leg_service_date: chrono::NaiveDate,
    pub trains_id: Option<i64>,
    pub train_uid: Option<String>,
    /// The subscription's service date, for the delay read.
    pub service_date: chrono::NaiveDate,
    /// The leg's destination (`leg_crs_sql`: the leg's own, else the pin's,
    /// else the train's), where the delay is measured.
    pub destination: String,
    /// The leg's origin, where the passenger boards.
    pub origin: Option<String>,
    pub working_delay_minutes: Option<i32>,
    /// The subscription's pin origin and scheduled departure, each read as
    /// `COALESCE(pin, the train's)`.
    pub pin_origin_crs: Option<String>,
    pub pin_scheduled_departure: Option<DateTime<Utc>>,
    /// The train's current status is `completed`.
    pub train_completed: bool,
}

/// [`decide`] for every leg of a journey, in the legs' order. `states` are
/// the legs' tracked states by subscription id.
pub async fn for_legs<S: std::hash::BuildHasher>(
    pool: &PgPool,
    legs: &[JourneyLegWithNamesRow],
    states: &HashMap<i64, TrackedTrainState, S>,
) -> anyhow::Result<Vec<LegArrival>> {
    let inputs: Vec<Option<LegInput>> = legs
        .iter()
        .map(|leg| {
            let state = leg.train_subscription_id.and_then(|id| states.get(&id))?;
            Some(LegInput {
                leg_id: leg.id,
                leg_service_date: leg.service_date,
                trains_id: state.trains_id,
                train_uid: state.train_uid.clone(),
                service_date: state.service_date,
                destination: leg.destination_crs.clone()?,
                origin: leg.origin_crs.clone(),
                working_delay_minutes: state.working_delay_minutes,
                pin_origin_crs: state.pin_origin_crs.clone(),
                pin_scheduled_departure: state.pin_scheduled_departure,
                train_completed: state.status.as_deref() == Some("completed"),
            })
        })
        .collect();
    judge_legs(pool, &inputs).await
}

/// [`decide`] for each input, in order; a `None` input, or one with no
/// destination, is left at the default (not retargeted). Three batched
/// reads for the whole slice (outcomes, evidence, stop delays), however
/// many legs.
pub(crate) async fn judge_legs(
    pool: &PgPool,
    inputs: &[Option<LegInput>],
) -> anyhow::Result<Vec<LegArrival>> {
    let mut result = vec![LegArrival::default(); inputs.len()];
    // Legs with a destination, and, for those whose train row is held, the
    // target at the leg's own destination.
    let mut candidates: Vec<(usize, &LegInput, Option<StopDelayTarget>)> = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        let Some(input) = input else { continue };
        let destination = input.destination.trim();
        if destination.is_empty() {
            continue;
        }
        let target = crate::data::stop_delay::target(
            input.trains_id,
            input.train_uid.as_deref(),
            input.service_date,
            Some(destination),
            input.working_delay_minutes,
        );
        candidates.push((index, input, target));
    }
    if candidates.is_empty() {
        return Ok(result);
    }

    let leg_ids: Vec<i64> = candidates
        .iter()
        .map(|(_, input, _)| input.leg_id)
        .collect();
    let outcomes: HashMap<i64, Outcome> = sqlx::query_as::<_, Outcome>(
        "SELECT id, final_arrival_delay_minutes, final_train_cancelled, final_recorded_at \
         FROM journey_legs WHERE id = ANY($1)",
    )
    .bind(&leg_ids)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|row| (row.id, row))
    .collect();

    // The live legs, in a fixed order, for the two batched reads.
    let live: Vec<(usize, &LegInput, &StopDelayTarget)> = candidates
        .iter()
        .filter_map(|(index, input, target)| Some((*index, *input, target.as_ref()?)))
        .collect();
    let queries: Vec<EvidenceQuery> = live
        .iter()
        .map(|(_, input, target)| {
            EvidenceQuery::for_pin(
                target.trains_id,
                target.stop_crs.as_deref().unwrap_or_default(),
                input.origin.as_deref(),
                input.pin_origin_crs.as_deref(),
                input.pin_scheduled_departure,
            )
        })
        .collect();
    let evidence = read_evidence_for(pool, &queries).await?;
    let plain: Vec<StopDelayTarget> = live.iter().map(|(.., t)| (*t).clone()).collect();
    let delays = crate::data::stop_delay::stop_delays(pool, &plain).await?;

    let mut live_position: HashMap<usize, usize> = HashMap::new();
    for (position, (index, ..)) in live.iter().enumerate() {
        live_position.insert(*index, position);
    }
    for (index, input, target) in candidates {
        let position = live_position.get(&index).copied();
        let facts = Facts {
            outcome: outcomes.get(&input.leg_id).copied(),
            evidence: position.and_then(|p| evidence.get(&p).copied()),
            stop_delay: position.and_then(|p| delays.get(p).copied().flatten()),
            working_delay: target.as_ref().and_then(|t| t.working_delay_minutes),
            train_completed: input.train_completed,
            settled: settled(target.is_none(), input.leg_service_date),
        };
        // A leg whose train row is gone is only served a recorded outcome.
        if target.is_none() && !facts.outcome.is_some_and(|o| o.arrived()) {
            continue;
        }
        result[index] = decide(facts);
    }
    Ok(result)
}

/// One leg's question to [`read_evidence_for`]: the sweep
/// (`leg_outcomes`) and the journey page ask it the same way.
#[derive(Debug, Clone)]
pub(crate) struct EvidenceQuery {
    pub trains_id: i64,
    /// The leg's destination, upper case.
    pub destination: String,
    /// The leg's origin, upper case, when known.
    pub origin: Option<String>,
    /// The subscription's scheduled departure, when the leg boards at its
    /// pin origin.
    pub planned_departure: Option<DateTime<Utc>>,
}

impl EvidenceQuery {
    /// The question for one leg of `state`'s subscription, asked the same
    /// way by the journey page and by Delay Repay
    /// (`journey_tickets::leg_delay_repays`): `destination` is where the
    /// delay is measured, `leg_origin` where the passenger boards.
    pub(crate) fn for_leg(
        trains_id: i64,
        destination: &str,
        leg_origin: Option<&str>,
        state: &TrackedTrainState,
    ) -> Self {
        Self::for_pin(
            trains_id,
            destination,
            leg_origin,
            state.pin_origin_crs.as_deref(),
            state.pin_scheduled_departure,
        )
    }

    /// [`Self::for_leg`] from the subscription's pin parts (its origin and
    /// scheduled departure, each read as `COALESCE(pin, the train's)`), for
    /// a caller with no `TrackedTrainState`: `GET /Journeys/reliability`.
    pub(crate) fn for_pin(
        trains_id: i64,
        destination: &str,
        leg_origin: Option<&str>,
        pin_origin_crs: Option<&str>,
        pin_scheduled_departure: Option<DateTime<Utc>>,
    ) -> Self {
        let boards_at_pin = match (leg_origin, pin_origin_crs) {
            (Some(origin), Some(pin)) => origin.trim().eq_ignore_ascii_case(pin.trim()),
            _ => false,
        };
        Self {
            trains_id,
            destination: destination.to_string(),
            origin: leg_origin.map(|crs| crs.trim().to_uppercase()),
            // With no reported departure from the leg's origin, the
            // boarding is no earlier than the subscription's scheduled
            // departure, when the leg boards where the subscription does.
            // (A train leg has no planned times of its own.)
            planned_departure: boards_at_pin.then_some(pin_scheduled_departure).flatten(),
        }
    }
}

/// The evidence of arrival for each query, keyed by its position. One
/// indexed lookup per leg.
pub(crate) async fn read_evidence_for(
    pool: &PgPool,
    queries: &[EvidenceQuery],
) -> anyhow::Result<HashMap<usize, Evidence>> {
    if queries.is_empty() {
        return Ok(HashMap::new());
    }
    let train_ids: Vec<i64> = queries.iter().map(|q| q.trains_id).collect();
    let destinations: Vec<String> = queries.iter().map(|q| q.destination.clone()).collect();
    let origins: Vec<Option<String>> = queries.iter().map(|q| q.origin.clone()).collect();
    let planned: Vec<Option<DateTime<Utc>>> = queries.iter().map(|q| q.planned_departure).collect();
    let rows = sqlx::query_as::<_, (i64, DateTime<Utc>, String)>(
        "SELECT k.ord, a.actual_timestamp, a.event_type \
         FROM UNNEST($1::bigint[], $2::text[], $3::text[], $4::timestamptz[]) \
              WITH ORDINALITY AS k(trains_id, destination, origin, planned_departure, ord) \
         CROSS JOIN LATERAL ( \
             SELECT e.actual_timestamp, e.event_type \
             FROM train_movement_events e \
             WHERE e.trains_id = k.trains_id AND UPPER(e.loc_crs) = k.destination \
               AND e.actual_timestamp IS NOT NULL AND e.actual_timestamp <= now() \
               AND (e.event_type = 'ARRIVAL' \
                    OR (e.event_type = 'DEPARTURE' \
                        AND k.origin IS DISTINCT FROM k.destination \
                        AND k.destination IS DISTINCT FROM \
                            (SELECT UPPER(t.origin_crs) FROM trains t WHERE t.id = k.trains_id))) \
               AND e.actual_timestamp > COALESCE( \
                     (SELECT MIN(d.actual_timestamp) FROM train_movement_events d \
                       WHERE d.trains_id = k.trains_id AND d.event_type = 'DEPARTURE' \
                         AND d.actual_timestamp IS NOT NULL AND UPPER(d.loc_crs) = k.origin), \
                     k.planned_departure, '-infinity'::timestamptz) \
             ORDER BY (e.event_type = 'ARRIVAL') DESC, e.received_at DESC, e.id DESC \
             LIMIT 1) a",
    )
    .bind(&train_ids)
    .bind(&destinations)
    .bind(&origins)
    .bind(&planned)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(ord, at, kind)| {
            let position = usize::try_from(ord - 1).ok()?;
            let evidence = if kind == "ARRIVAL" {
                Evidence::Arrival(at)
            } else {
                Evidence::Departure
            };
            Some((position, evidence))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(hour: u32) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&format!("2026-12-16T{hour:02}:00:00Z"))
            .unwrap()
            .into()
    }

    fn delay(minutes: i32, provisional: bool) -> StopDelay {
        StopDelay {
            minutes,
            basis: DelayBasis::PublicSchedule,
            provisional,
        }
    }

    fn recorded(delay: Option<i32>, cancelled: bool) -> Outcome {
        Outcome {
            id: 1,
            final_arrival_delay_minutes: delay,
            final_train_cancelled: Some(cancelled),
            final_recorded_at: Some(at(15)),
        }
    }

    #[test]
    fn before_arrival_the_forecast_at_the_leg_destination_stands() {
        let got = decide(Facts {
            stop_delay: Some(delay(50, true)),
            ..Facts::default()
        });
        assert!(got.retargeted && !got.arrived);
        assert_eq!(got.delay, Some(delay(50, true)));
        assert_eq!(got.arrived_at, None);
    }

    #[test]
    fn an_arrival_serves_the_measured_delay_and_time() {
        let got = decide(Facts {
            evidence: Some(Evidence::Arrival(at(14))),
            stop_delay: Some(delay(-3, false)),
            ..Facts::default()
        });
        assert!(got.arrived);
        assert_eq!(got.arrived_at, Some(at(14)));
        assert_eq!(got.delay, Some(delay(-3, false)));
    }

    #[test]
    fn a_departure_is_evidence_without_an_arrival_time() {
        let got = decide(Facts {
            evidence: Some(Evidence::Departure),
            stop_delay: Some(delay(1, false)),
            ..Facts::default()
        });
        assert!(got.arrived);
        assert_eq!(got.arrived_at, None);
        assert_eq!(got.delay, Some(delay(1, false)));
    }

    #[test]
    fn a_measured_delay_without_evidence_is_served_as_the_forecast() {
        let got = decide(Facts {
            stop_delay: Some(delay(7, false)),
            working_delay: Some(7),
            ..Facts::default()
        });
        assert!(!got.arrived);
        assert_eq!(
            got.delay,
            Some(StopDelay {
                minutes: 7,
                basis: DelayBasis::Working,
                provisional: true
            })
        );
        let none = decide(Facts {
            stop_delay: Some(delay(7, false)),
            ..Facts::default()
        });
        assert_eq!(none.delay, None);
    }

    #[test]
    fn a_recorded_outcome_needs_evidence_a_finished_train_or_settled_data() {
        let base = Facts {
            outcome: Some(recorded(Some(7), false)),
            stop_delay: Some(delay(7, false)),
            working_delay: Some(7),
            ..Facts::default()
        };
        assert!(!decide(base).arrived, "same day, no evidence");
        assert!(
            decide(Facts {
                evidence: Some(Evidence::Arrival(at(14))),
                ..base
            })
            .arrived
        );
        assert!(
            decide(Facts {
                train_completed: true,
                ..base
            })
            .arrived
        );
        let past = decide(Facts {
            settled: true,
            ..base
        });
        assert!(past.arrived);
        assert_eq!(
            past.delay,
            Some(StopDelay {
                minutes: 7,
                basis: DelayBasis::Public,
                provisional: false
            })
        );
    }

    #[test]
    fn a_trusted_recorded_leg_with_no_delay_is_not_given_a_forecast() {
        let got = decide(Facts {
            outcome: Some(recorded(None, false)),
            stop_delay: Some(delay(50, true)),
            settled: true,
            ..Facts::default()
        });
        assert!(got.arrived);
        assert_eq!(got.delay, None);
    }

    #[test]
    fn a_recorded_cancellation_with_no_delay_is_not_an_arrival() {
        let got = decide(Facts {
            outcome: Some(recorded(None, true)),
            settled: true,
            ..Facts::default()
        });
        assert!(!got.arrived);
    }

    #[test]
    fn a_recorded_cancellation_is_an_arrival_only_with_evidence() {
        let base = Facts {
            outcome: Some(recorded(Some(7), true)),
            train_completed: true,
            settled: true,
            stop_delay: Some(delay(7, false)),
            working_delay: Some(7),
            ..Facts::default()
        };
        assert!(!decide(base).arrived);
        assert!(
            decide(Facts {
                evidence: Some(Evidence::Arrival(at(14))),
                ..base
            })
            .arrived
        );
    }

    #[test]
    fn the_measured_delay_beats_an_earlier_record_when_there_is_evidence() {
        let got = decide(Facts {
            outcome: Some(recorded(Some(7), false)),
            evidence: Some(Evidence::Arrival(at(14))),
            stop_delay: Some(delay(2, false)),
            ..Facts::default()
        });
        assert_eq!(got.delay, Some(delay(2, false)));
        let fallback = decide(Facts {
            outcome: Some(recorded(Some(7), false)),
            evidence: Some(Evidence::Arrival(at(14))),
            ..Facts::default()
        });
        assert_eq!(fallback.delay.map(|d| d.minutes), Some(7));
    }

    #[test]
    fn a_recorded_cancellation_after_alighting_is_an_arrival() {
        let got = decide(Facts {
            outcome: Some(recorded(Some(2), true)),
            evidence: Some(Evidence::Arrival(at(14))),
            stop_delay: Some(delay(2, false)),
            ..Facts::default()
        });
        assert!(got.arrived);
        assert_eq!(got.delay.map(|d| d.minutes), Some(2));
    }
}
