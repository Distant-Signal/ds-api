//! Per-(station, operator) `SampleStats`, computed on demand from
//! `station_samples` at read time -- Option C from
//! docs/superpowers/specs/2026-09-03-per-station-stats-research.md.
//! No new table, no new aggregator write path: reuses
//! `queries::latest_station_sample` (already shipping, backs
//! `eta_blend.rs`) and `common::compute_sample_stats` (promoted for this
//! purpose -- design doc Decision 5).

use std::collections::BTreeSet;

use common::{
    Defaults, FullCoverageAvailability, LineDefinition, SampleAvailability, SampleStats,
    StationDeparture, StationFullCoverageSample, StationSample,
};

/// One operator's sample-derived stats at one station. `NoCoverage` never
/// appears here by construction -- the caller (the route handler) only
/// invokes this once it already knows `station_samples` has a row for
/// this CRS at all (design doc Decision 7's 404 gate covers the
/// no-row-at-all case one level up).
pub struct OperatorSampleStats {
    pub operator: String,
    pub availability: SampleAvailability,
    pub full_coverage_stats: Option<SampleStats>,
    pub full_coverage_availability: FullCoverageAvailability,
}

/// Whether a future full-coverage consumer would ever be expected to
/// resolve a signal for this (station, operator) pair -- derived
/// dynamically from `LineDefinition.full_coverage_enabled`
/// (`crates/common/src/lib.rs:498`), the SAME per-line rollout flag the
/// line-level scaffolding already established
/// (docs/superpowers/specs/2026-09-03-full-coverage-metrics-transition-design.md
/// Decision 3). No new per-station config surface: a station's gate is
/// the union, over every line that (a) runs this operator and (b) calls
/// at this CRS, of that line's own flag.
///
/// Route membership (`line.stations`), not `line.sample_stations`, is the
/// right membership check here -- deliberately wider than the LDBWS-only
/// sample-stats path uses. A full-coverage consumer's whole premise (per
/// the deferred doc's Decision 3 "granularity" argument) is "every
/// scheduled service on the line," not the curated 2-5-station LDBWS
/// subset, so gating on the curated list would under-scope exactly the
/// stations full coverage is meant to newly reach.
///
/// `full_coverage_enabled_default` is the global runtime override
/// (`ServiceArguments::full_coverage_enabled_default`,
/// `crates/api/src/data/config.rs`) -- the SAME flag name/semantics as
/// `crates/aggregator`'s own line-level override, threaded down to this
/// pure function rather than read from config directly so its existing
/// callers (this module's own tests) keep calling it with an explicit,
/// literal bool and stay pure-unit-testable. When `true`, a line covering
/// this (crs, operator) counts as enabled regardless of its own
/// `full_coverage_enabled` value. Defaults to `false` at the config layer,
/// so passing it through changes nothing for a deployment that never set
/// it.
fn full_coverage_enabled_for(
    crs: &str,
    operator: &str,
    lines: &[LineDefinition],
    full_coverage_enabled_default: bool,
) -> bool {
    lines.iter().any(|line| {
        (line.full_coverage_enabled || full_coverage_enabled_default)
            && line.operators.iter().any(|op| op == operator)
            && line.stations.iter().any(|s| s.crs == crs)
    })
}

/// True for an operator value shaped like a real ATOC code: `^[A-Za-z]{2}$`,
/// i.e. exactly two ASCII letters. Matches the `tocs.atoc_code CHAR(2)`
/// convention this codebase's real reference data is stored/compared in
/// (`crates/ds-store/migrations/20260706004003_reference_data.sql:28`; always
/// populated uppercase in practice, e.g. `reference.rs`'s own "GR"/"SW"/"ZF"
/// test fixtures) and what LDBWS always sends (`crates/poller-ldbws`) --
/// but this check is deliberately case-insensitive (`is_ascii_alphabetic`,
/// not an uppercase-only check) since it exists to police
/// `full_coverage_rows`, not to enforce that convention itself.
///
/// `full_coverage_rows.operator` comes straight from TRUST's `toc_id`
/// (`crates/full-coverage-consumer/src/station_correlate.rs:34-38,76-91`
/// <- `trust_schema::schema::Activation::toc_id`), which has no such
/// format guarantee end to end -- TRUST's code space is broader than
/// ATOC's and includes freight/engineering/positioning workings that
/// surface as bare numeric strings (e.g. "12", "29", "30", "65", the
/// bogus rows seen alongside real ATOC codes on production's
/// `/stations/EUS` "Sample stats by operator" table). LDBWS-sourced
/// operators are never checked against this -- they're already clean by
/// construction, and this function only ever gates the `full_coverage_rows`
/// half of the union below.
fn looks_like_atoc_code(operator: &str) -> bool {
    operator.len() == 2 && operator.chars().all(|c| c.is_ascii_alphabetic())
}

/// One entry per distinct `operator` value observed in `sample`'s current
/// departures, UNIONED with every operator that has a `full_coverage_rows`
/// entry for this station (design doc Decision 4) -- not every ATOC code
/// this app knows about, only the ones with at least one departure on
/// today's board right now OR a resolved full-coverage row. A station can
/// have a real full-coverage row for an operator with zero current LDBWS
/// departures, since full coverage's route-membership gate
/// (`full_coverage_enabled_for`) is structurally wider than LDBWS's
/// `sample_stations`-only reach -- the union, not intersection, is
/// deliberate. Sorted alphabetically by ATOC code (via `BTreeSet`) for
/// deterministic wire output, mirroring `dedup_sample_stations`'s
/// (`crates/api/src/data/samples.rs:11-23`) own rationale.
///
/// The `full_coverage_rows` half of the union is filtered through
/// [`looks_like_atoc_code`] first -- see that function's doc for why
/// (TRUST `toc_id` values are not format-guaranteed the way ATOC codes
/// are). A row that fails the check is skipped for this aggregation only;
/// it stays untouched in `full_coverage_rows` itself and everywhere else
/// that consumes it.
#[expect(
    clippy::cast_possible_wrap,
    reason = "collection lengths stay far below i64::MAX"
)]
pub fn compute_station_operator_stats(
    sample: &StationSample,
    defaults: &Defaults,
    full_coverage_rows: &[StationFullCoverageSample],
    lines: &[LineDefinition],
    full_coverage_enabled_default: bool,
) -> Vec<OperatorSampleStats> {
    // Bus and ferry rows are not trains: they neither count in the stats nor
    // name an operator here (DS-638).
    let operators: BTreeSet<&str> = sample
        .departures
        .iter()
        .filter(|d| crate::data::board_mode::is_train(d))
        .map(|d| d.operator.as_str())
        .chain(
            full_coverage_rows
                .iter()
                .map(|r| r.operator.as_str())
                .filter(|operator| looks_like_atoc_code(operator)),
        )
        .collect();

    operators
        .into_iter()
        .map(|operator| {
            let relevant: Vec<&StationDeparture> = sample
                .departures
                .iter()
                .filter(|d| crate::data::board_mode::is_train(d))
                .filter(|d| d.operator == operator)
                .collect();
            let availability = if (relevant.len() as i64) < defaults.min_sample_size {
                SampleAvailability::BelowThreshold {
                    observed: relevant.len(),
                    required: defaults.min_sample_size,
                }
            } else {
                let stats = common::compute_sample_stats(
                    &relevant,
                    defaults.delay_threshold_minutes,
                    |d| d.skipped_stations.iter().any(|crs| crs == &sample.crs),
                );
                SampleAvailability::Available(stats)
            };

            let full_coverage_availability = if full_coverage_enabled_for(
                &sample.crs,
                operator,
                lines,
                full_coverage_enabled_default,
            ) {
                match full_coverage_rows.iter().find(|r| r.operator == operator) {
                    Some(row) => FullCoverageAvailability::Available(row.stats.clone()),
                    None => FullCoverageAvailability::Pending,
                }
            } else {
                FullCoverageAvailability::NotEnabled
            };
            // Reuses the existing accessor (lib.rs:858-863) rather than
            // re-deriving the same match a second time.
            let full_coverage_stats = full_coverage_availability.full_coverage_stats();

            OperatorSampleStats {
                operator: operator.to_string(),
                availability,
                full_coverage_stats,
                full_coverage_availability,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn departure(
        operator: &str,
        delay_minutes: i32,
        is_cancelled: bool,
        skipped_stations: Vec<&str>,
    ) -> StationDeparture {
        StationDeparture {
            service_id: "svc".to_string(),
            operator: operator.to_string(),
            destination_crs: "WAT".to_string(),
            scheduled: "10:00".to_string(),
            estimated: "10:00".to_string(),
            is_cancelled,
            delay_minutes,
            cancel_reason: if is_cancelled {
                Some("fault".to_string())
            } else {
                None
            },
            delay_reason: None,
            headcode: None,
            skipped_stations: skipped_stations.into_iter().map(str::to_string).collect(),
            platform: None,
            planned_platform: None,
            rsid: None,
            calling_points: Vec::new(),
            mode: None,
        }
    }

    fn sample(crs: &str, departures: Vec<StationDeparture>) -> StationSample {
        StationSample {
            truncated_to: None,
            crs: crs.to_string(),
            polled_at: chrono::Utc::now(),
            departures,
        }
    }

    #[test]
    fn two_operators_one_above_and_one_below_threshold_are_both_reported_alphabetically() {
        let defaults = Defaults {
            min_sample_size: 2,
            ..Defaults::default()
        };
        let sample = sample(
            "EDB",
            vec![
                departure("SR", 0, false, vec![]),
                departure("GR", 0, false, vec![]),
                departure("GR", 0, false, vec![]),
            ],
        );

        let stats = compute_station_operator_stats(&sample, &defaults, &[], &[], false);

        assert_eq!(stats.len(), 2);
        // Alphabetical: GR before SR.
        assert_eq!(stats[0].operator, "GR");
        assert!(matches!(
            stats[0].availability,
            SampleAvailability::Available(_)
        ));
        assert_eq!(stats[1].operator, "SR");
        assert!(matches!(
            stats[1].availability,
            SampleAvailability::BelowThreshold {
                observed: 1,
                required: 2
            }
        ));
    }

    #[test]
    fn empty_departures_yields_empty_vec_not_a_panic_or_synthetic_entry() {
        let defaults = Defaults::default();
        let sample = sample("EDB", vec![]);

        let stats = compute_station_operator_stats(&sample, &defaults, &[], &[], false);

        assert!(stats.is_empty());
    }

    #[test]
    fn skipped_stations_matching_this_crs_counts_toward_skipped() {
        let defaults = Defaults {
            min_sample_size: 1,
            ..Defaults::default()
        };
        let sample = sample("EDB", vec![departure("GR", 0, false, vec!["EDB"])]);

        let stats = compute_station_operator_stats(&sample, &defaults, &[], &[], false);

        assert_eq!(stats.len(), 1);
        match &stats[0].availability {
            SampleAvailability::Available(s) => assert_eq!(s.skipped, 1),
            other => panic!("expected Available, got {other:?}"),
        }
    }

    #[test]
    fn skipped_stations_matching_a_different_crs_does_not_count() {
        let defaults = Defaults {
            min_sample_size: 1,
            ..Defaults::default()
        };
        // This departure skips some other station on the route, not the
        // one being asked about -- Decision 4's per-station (not
        // per-route) definition means this must not count as skipped.
        let sample = sample("EDB", vec![departure("GR", 0, false, vec!["HYM"])]);

        let stats = compute_station_operator_stats(&sample, &defaults, &[], &[], false);

        assert_eq!(stats.len(), 1);
        match &stats[0].availability {
            SampleAvailability::Available(s) => assert_eq!(s.skipped, 0),
            other => panic!("expected Available, got {other:?}"),
        }
    }

    #[test]
    fn a_cancelled_departure_with_a_matching_skipped_station_is_not_double_counted() {
        let defaults = Defaults {
            min_sample_size: 1,
            ..Defaults::default()
        };
        let sample = sample("EDB", vec![departure("GR", 0, true, vec!["EDB"])]);

        let stats = compute_station_operator_stats(&sample, &defaults, &[], &[], false);

        assert_eq!(stats.len(), 1);
        match &stats[0].availability {
            SampleAvailability::Available(s) => {
                assert_eq!(s.cancelled, 1);
                assert_eq!(s.skipped, 0);
            }
            other => panic!("expected Available, got {other:?}"),
        }
    }

    fn line(
        id: &str,
        operators: &[&str],
        stations: &[&str],
        full_coverage_enabled: bool,
    ) -> LineDefinition {
        LineDefinition {
            id: id.to_string(),
            name: id.to_string(),
            mode: "national-rail".to_string(),
            category: "main-line".to_string(),
            operators: operators.iter().map(ToString::to_string).collect(),
            stations: stations
                .iter()
                .map(|crs| common::Station {
                    crs: (*crs).to_string(),
                    tiploc: None,
                    role: "minor".to_string(),
                    segment: None,
                })
                .collect(),
            sample_stations: vec![],
            match_keywords: vec![],
            excluded_keywords: vec![],
            severity_overrides: HashMap::default(),
            destination_crs_filter: vec![],
            headcode_prefixes: vec![],
            full_coverage_enabled,
            pass_through: Vec::new(),
            crs_aliases: std::collections::BTreeMap::new(),
            trunk_for: Vec::new(),
            opens: None,
        }
    }

    fn full_coverage_row(
        crs: &str,
        operator: &str,
        stats: SampleStats,
    ) -> StationFullCoverageSample {
        StationFullCoverageSample {
            crs: crs.to_string(),
            operator: operator.to_string(),
            resolved_at: chrono::Utc::now(),
            stats,
        }
    }

    fn sample_stats(total: usize) -> SampleStats {
        SampleStats {
            total,
            delayed: 0,
            cancelled: 0,
            skipped: 0,
            avg_delay_minutes: 0.0,
        }
    }

    #[test]
    fn full_coverage_enabled_for_true_only_when_a_line_covers_both_the_crs_and_the_operator() {
        // Covers this CRS but not this operator -> false.
        let lines = vec![line("L1", &["SR"], &["EDB"], true)];
        assert!(!full_coverage_enabled_for("EDB", "GR", &lines, false));

        // Covers this operator but at a different station -> false.
        let lines = vec![line("L1", &["GR"], &["WAT"], true)];
        assert!(!full_coverage_enabled_for("EDB", "GR", &lines, false));

        // Two lines cover this (crs, operator); only one is enabled -> true
        // (union over every covering line).
        let lines = vec![
            line("L1", &["GR"], &["EDB"], false),
            line("L2", &["GR"], &["EDB"], true),
        ];
        assert!(full_coverage_enabled_for("EDB", "GR", &lines, false));
    }

    /// The four-way OR-gate matrix `full_coverage_enabled_for` must satisfy:
    /// (default flag, line's own flag) -> enabled. Only (false, false) is
    /// disabled; the other three are enabled, including the NEW case this
    /// task adds -- (true, false) -- where the global override alone turns
    /// a line on.
    #[test]
    fn full_coverage_enabled_for_default_false_own_false_is_disabled_unchanged_behavior() {
        let lines = vec![line("L1", &["GR"], &["EDB"], false)];
        assert!(!full_coverage_enabled_for("EDB", "GR", &lines, false));
    }

    #[test]
    fn full_coverage_enabled_for_default_false_own_true_is_enabled_unchanged_behavior() {
        let lines = vec![line("L1", &["GR"], &["EDB"], true)];
        assert!(full_coverage_enabled_for("EDB", "GR", &lines, false));
    }

    #[test]
    fn full_coverage_enabled_for_default_true_own_false_is_enabled_new_override_case() {
        let lines = vec![line("L1", &["GR"], &["EDB"], false)];
        assert!(full_coverage_enabled_for("EDB", "GR", &lines, true));
    }

    #[test]
    fn full_coverage_enabled_for_default_true_own_true_is_enabled_redundant_but_not_broken() {
        let lines = vec![line("L1", &["GR"], &["EDB"], true)];
        assert!(full_coverage_enabled_for("EDB", "GR", &lines, true));
    }

    #[test]
    fn enabled_line_with_no_matching_row_yields_pending() {
        let defaults = Defaults {
            min_sample_size: 1,
            ..Defaults::default()
        };
        let sample = sample("EDB", vec![departure("GR", 0, false, vec![])]);
        let lines = vec![line("L1", &["GR"], &["EDB"], true)];

        let stats = compute_station_operator_stats(&sample, &defaults, &[], &lines, false);

        assert_eq!(stats.len(), 1);
        assert_eq!(
            stats[0].full_coverage_availability,
            FullCoverageAvailability::Pending
        );
        assert!(stats[0].full_coverage_stats.is_none());
    }

    #[test]
    fn enabled_line_with_a_matching_row_yields_available_and_the_accessor_round_trips() {
        let defaults = Defaults {
            min_sample_size: 1,
            ..Defaults::default()
        };
        let sample = sample("EDB", vec![departure("GR", 0, false, vec![])]);
        let lines = vec![line("L1", &["GR"], &["EDB"], true)];
        let row_stats = sample_stats(52);
        let rows = vec![full_coverage_row("EDB", "GR", row_stats.clone())];

        let stats = compute_station_operator_stats(&sample, &defaults, &rows, &lines, false);

        assert_eq!(stats.len(), 1);
        assert_eq!(
            stats[0].full_coverage_availability,
            FullCoverageAvailability::Available(row_stats.clone())
        );
        assert_eq!(stats[0].full_coverage_stats, Some(row_stats));
    }

    #[test]
    fn no_line_has_full_coverage_enabled_yields_not_enabled_even_with_a_stray_row_present() {
        let defaults = Defaults {
            min_sample_size: 1,
            ..Defaults::default()
        };
        let sample = sample("EDB", vec![departure("GR", 0, false, vec![])]);
        // A line covers this (crs, operator) but full_coverage_enabled is
        // false -- the real, current state of every catalogued line today.
        let lines = vec![line("L1", &["GR"], &["EDB"], false)];
        // A stray full-coverage row exists anyway -- must not flip the gate.
        let rows = vec![full_coverage_row("EDB", "GR", sample_stats(10))];

        let stats = compute_station_operator_stats(&sample, &defaults, &rows, &lines, false);

        assert_eq!(stats.len(), 1);
        assert_eq!(
            stats[0].full_coverage_availability,
            FullCoverageAvailability::NotEnabled
        );
        assert!(stats[0].full_coverage_stats.is_none());
    }

    #[test]
    fn full_coverage_enabled_default_true_enables_a_line_whose_own_flag_is_false() {
        let defaults = Defaults {
            min_sample_size: 1,
            ..Defaults::default()
        };
        let sample = sample("EDB", vec![departure("GR", 0, false, vec![])]);
        // Same setup as the test above (a line covering this (crs,
        // operator) with its own flag false, plus a stray row) -- the
        // only difference is `full_coverage_enabled_default: true` this
        // time, which must flip the gate on despite the line's own flag
        // staying false (the new OR-gate case this task adds).
        let lines = vec![line("L1", &["GR"], &["EDB"], false)];
        let row_stats = sample_stats(10);
        let rows = vec![full_coverage_row("EDB", "GR", row_stats.clone())];

        let stats = compute_station_operator_stats(&sample, &defaults, &rows, &lines, true);

        assert_eq!(stats.len(), 1);
        assert_eq!(
            stats[0].full_coverage_availability,
            FullCoverageAvailability::Available(row_stats.clone())
        );
        assert_eq!(stats[0].full_coverage_stats, Some(row_stats));
    }

    #[test]
    fn an_operator_with_a_full_coverage_row_but_zero_ldbws_departures_still_appears_union_not_intersection()
     {
        let defaults = Defaults::default();
        // No departures at all in the sample.
        let sample = sample("EDB", vec![]);
        let lines = vec![line("L1", &["GR"], &["EDB"], true)];
        let rows = vec![full_coverage_row("EDB", "GR", sample_stats(30))];

        let stats = compute_station_operator_stats(&sample, &defaults, &rows, &lines, false);

        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].operator, "GR");
        assert!(matches!(
            stats[0].availability,
            SampleAvailability::BelowThreshold { observed: 0, .. }
        ));
        assert_eq!(
            stats[0].full_coverage_availability,
            FullCoverageAvailability::Available(sample_stats(30))
        );
    }

    /// A `full_coverage_rows` entry whose operator isn't a 2-letter ATOC
    /// shape (bare TRUST `toc_id` values like "12"/"65", never validated
    /// anywhere in the ingestion chain) must be excluded from the
    /// operator-stats union, while a legitimate 2-letter code from the
    /// SAME `full_coverage_rows` slice, in the SAME call, still comes
    /// through -- proving this is a selective filter on the bad shape,
    /// not a blanket exclusion of `full_coverage_rows` entries in
    /// general. Both good and bad rows also share a CRS with no LDBWS
    /// departures at all, so nothing here rides in via the departures
    /// half of the union.
    #[test]
    fn full_coverage_rows_with_a_non_atoc_shaped_operator_are_excluded_while_legitimate_ones_survive()
     {
        let defaults = Defaults::default();
        let sample = sample("EUS", vec![]);
        let rows = vec![
            full_coverage_row("EUS", "GW", sample_stats(65)),
            full_coverage_row("EUS", "12", sample_stats(29)),
            full_coverage_row("EUS", "SW", sample_stats(30)),
            full_coverage_row("EUS", "65", sample_stats(12)),
        ];

        let stats = compute_station_operator_stats(&sample, &defaults, &rows, &[], false);

        let operators: Vec<&str> = stats.iter().map(|s| s.operator.as_str()).collect();
        assert_eq!(operators, vec!["GW", "SW"]);
    }

    /// Reproduces production's actual `/stations/EUS` shape as closely as
    /// this fixture set allows: an LDBWS-sourced departure for a real
    /// operator ("VT", clean by construction -- LDBWS-sourced operators
    /// are never filtered) alongside a full-coverage row for the SAME
    /// station carrying a bogus numeric TRUST `toc_id` ("65", one of the
    /// exact bogus codes seen on production). Only the legitimate,
    /// LDBWS-sourced operator should survive into the table.
    #[test]
    fn a_bogus_full_coverage_operator_does_not_pollute_a_station_with_a_real_ldbws_operator() {
        let defaults = Defaults {
            min_sample_size: 1,
            ..Defaults::default()
        };
        let sample = sample("EUS", vec![departure("VT", 0, false, vec![])]);
        let rows = vec![full_coverage_row("EUS", "65", sample_stats(12))];

        let stats = compute_station_operator_stats(&sample, &defaults, &rows, &[], false);

        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].operator, "VT");
    }

    /// Bus and ferry rows are not trains: they count in no operator's stats
    /// and name no operator (DS-638).
    #[test]
    fn bus_and_ferry_rows_are_left_out_of_the_train_stats() {
        let defaults = Defaults {
            min_sample_size: 1,
            ..Defaults::default()
        };
        let mut bus = departure("RB", 30, true, vec![]);
        bus.mode = Some(common::ServiceMode::Bus);
        let mut late_bus = departure("GR", 45, false, vec![]);
        late_bus.mode = Some(common::ServiceMode::Other);
        let board = sample(
            "EDB",
            vec![bus, late_bus, departure("GR", 0, false, vec![])],
        );

        let stats = compute_station_operator_stats(&board, &defaults, &[], &[], false);

        assert_eq!(stats.len(), 1, "the bus operator is not listed");
        assert_eq!(stats[0].operator, "GR");
        let SampleAvailability::Available(available) = &stats[0].availability else {
            panic!("one train row meets a minimum of one");
        };
        assert_eq!(available.total, 1);
        assert_eq!(available.delayed, 0);
    }
}
