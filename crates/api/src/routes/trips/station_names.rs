//! `GET /Trips/plan`'s `stationNames`: a name for each station code in the
//! answer (DS-1224), so a client need not search for each, and so a
//! platform code the station search leaves out (`SPL`, St Pancras's
//! Thameslink platforms) has its station's.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use sqlx::PgPool;

use super::{TripPlanJourney, TripPlanResponse, TripPlanSegment};
use crate::data::queries::{
    normalize_code, station_names_for_crs_batch, tiploc_of_destination_key,
};
use crate::data::trip_planning_itinerary::{OptionLabel, PlannedLeg};

/// How long a finished plan waits for its names.
const READ_LIMIT: Duration = Duration::from_secs(1);

/// The names of `body`'s station codes, by the code as `body` has it. A
/// code with no name is left out. `None` when they can't be read within
/// [`READ_LIMIT`]: a plan is worth serving without them.
///
/// One read of `stations` by key, for the few codes a plan has. Up to two
/// more (`data::crs_names`) only when a code is no station of its own.
pub(super) async fn read(
    pool: &PgPool,
    body: &TripPlanResponse,
) -> Option<BTreeMap<String, String>> {
    names(pool, codes(&body.segments, &body.journeys, &body.via)).await
}

async fn names(pool: &PgPool, codes: BTreeSet<String>) -> Option<BTreeMap<String, String>> {
    let codes = Vec::from_iter(codes);
    let read = tokio::time::timeout(READ_LIMIT, station_names_for_crs_batch(pool, &codes));
    let mut names = match read.await.unwrap_or_else(|elapsed| Err(elapsed.into())) {
        Ok(names) => names,
        Err(error) => {
            tracing::warn!(?error, "serving a trip plan without its station names");
            return None;
        }
    };
    Some(
        codes
            .into_iter()
            .filter_map(|code| {
                let name = names
                    .remove(&code)
                    .or_else(|| names.remove(&normalize_code(&code)))?;
                Some((code, name.trim().to_string()))
            })
            .collect(),
    )
}

/// Every station code in the answer's segments, legs, vias, labels and
/// reasons for finding nothing. A choice (`KGX|EUS`) is its stations. A
/// group (`group:LON`) and a `TfL` or tram stop's id are no station's code.
fn codes(
    segments: &[TripPlanSegment],
    journeys: &[TripPlanJourney],
    vias: &[String],
) -> BTreeSet<String> {
    let mut found: Vec<&str> = vias.iter().map(String::as_str).collect();
    for segment in segments {
        found.extend([
            segment.origin_crs.as_str(),
            segment.destination_crs.as_str(),
        ]);
        for leg in segment.itineraries.iter().flat_map(|i| &i.legs) {
            let (PlannedLeg::Train {
                origin_crs,
                destination_crs,
                ..
            }
            | PlannedLeg::Transfer {
                origin_crs,
                destination_crs,
                ..
            }) = leg;
            found.extend(origin_crs.as_deref());
            found.extend(destination_crs.as_deref());
        }
        // Also holds times and operators' codes.
        if let Some(reason) = &segment.no_result_reason {
            found.extend(reason.values.iter().map(String::as_str));
        }
    }
    for journey in journeys {
        for label in journey.labels.iter().flatten() {
            match label {
                OptionLabel::Alternative { via_crs } => found.extend(via_crs.as_deref()),
                OptionLabel::Fastest
                | OptionLabel::LeavesLatest
                | OptionLabel::FewestChanges
                | OptionLabel::OperatorOnly { operators: _ }
                | OptionLabel::OtherOperator { operators: _ }
                | OptionLabel::MoreTimeToChange
                | OptionLabel::LaterTrain
                | OptionLabel::EarlierTrain => {}
            }
        }
        for via in journey.via_satisfied_by.iter().flatten() {
            found.extend(via.matched_crs.as_deref());
        }
        for waypoint in journey.waypoint_satisfied_by.iter().flatten() {
            found.extend(waypoint.matched_crs.as_deref());
        }
    }
    found
        .into_iter()
        .flat_map(|code| code.split('|'))
        .filter(|code| is_station_code(code))
        .map(str::to_string)
        .collect()
}

/// A CRS, or a bus stop's or ferry terminal's `tiploc:` code.
fn is_station_code(code: &str) -> bool {
    (code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase()))
        || tiploc_of_destination_key(code).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::trip_planning_itinerary::{NoResultReason, ViaSatisfied, WaypointSatisfied};
    use crate::routes::trips::SegmentClock;

    fn segment(origin: &str, destination: &str, reason_values: &[&str]) -> TripPlanSegment {
        TripPlanSegment {
            origin_crs: origin.to_string(),
            destination_crs: destination.to_string(),
            itineraries: Vec::new(),
            capped_by_max_changes: false,
            depart_after: None,
            arrive_by: None,
            no_result_reason: Some(NoResultReason {
                constraint: "avoidCombined",
                values: reason_values.iter().map(ToString::to_string).collect(),
                message: String::new(),
                link_operators: Vec::new(),
            }),
        }
    }

    fn clock() -> SegmentClock {
        SegmentClock {
            time: chrono::NaiveTime::MIN,
            day_offset: 0,
        }
    }

    #[test]
    fn the_codes_are_the_stations_and_nothing_else() {
        let segments = [
            segment("BTN", "group:LON", &["CRE", "GR", "09:30", "8"]),
            segment("KGX|EUS", "940GZZLUUXB", &["tiploc:HTRBUS3", "group:LON"]),
        ];
        let journeys = [TripPlanJourney {
            change_count: 0,
            access_change_count: 0,
            departure: clock(),
            arrival: clock(),
            total_duration_minutes: 0,
            exceeds_recommended_changes: None,
            live_feasible: None,
            labels: Some(vec![
                OptionLabel::Fastest,
                OptionLabel::Alternative {
                    via_crs: Some("SHF".to_string()),
                },
            ]),
            via_satisfied_by: Some(vec![ViaSatisfied {
                crs: "group:LON".to_string(),
                matched_crs: Some("SPL".to_string()),
                segment: 0,
                leg: 0,
                how: "call",
            }]),
            waypoint_satisfied_by: Some(vec![WaypointSatisfied {
                crs: "group:LON".to_string(),
                matched_crs: Some("LBG".to_string()),
                segment: 0,
                how: "call",
            }]),
        }];
        let vias = ["group:LON".to_string(), "PDX".to_string()];
        assert_eq!(
            Vec::from_iter(codes(&segments, &journeys, &vias)),
            [
                "BTN",
                "CRE",
                "EUS",
                "KGX",
                "LBG",
                "PDX",
                "SHF",
                "SPL",
                "tiploc:HTRBUS3"
            ]
        );
    }
}

/// Against real rows. `#[sqlx::test]` modules run in the superuser pass
/// only (`SQLX_TEST_SKIPS` in scripts/db-tests.py).
#[cfg(test)]
mod db_tests {
    use super::*;

    /// A lock on `stations` holds up the names, not the plan.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_slow_read_is_given_up(pool: PgPool) {
        sqlx::query("INSERT INTO stations (crs, name) VALUES ('BTN', 'Brighton')")
            .execute(&pool)
            .await
            .unwrap();
        let codes = BTreeSet::from(["BTN".to_string()]);
        let mut lock = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE stations IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await
            .unwrap();
        // Without the limit this would wait for the lock, held until below.
        let read = tokio::time::timeout(READ_LIMIT * 10, names(&pool, codes.clone())).await;
        assert_eq!(read, Ok(None));

        lock.rollback().await.unwrap();
        assert_eq!(
            names(&pool, codes).await,
            Some(BTreeMap::from([(
                "BTN".to_string(),
                "Brighton".to_string()
            )]))
        );
    }
}
