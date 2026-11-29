//! How far to trust a station board's `likely` platform
//! (`platformConfidence`, DS-638; docs/station-board.md, "Platform
//! confidence"). The tier never changes the platform shown, its
//! `platformStatus` or the precedence: it only grades a prediction the
//! board already makes, from data the board already has for the row (the
//! inbound working's platform, the CIF booked platform, the operator and
//! the station), so it costs no query.
//!
//! The rules ([`platform_confidence`]), from the 2026-11-26 to 2026-11-28
//! re-derivation of every public departure at ten London termini (hit rate
//! against Darwin's final platform):
//!
//! - `strong`: basis `inbound` and the CIF booked platform agrees with it
//!   (97.6 per cent right, n = 6,568).
//! - `weak`: basis `booked` (no inbound) at a station in
//!   [`WEAK_CRS_ENV`] or for an operator in [`WEAK_OPERATORS_ENV`]: where
//!   the measured hit rate was 81 per cent or lower.
//! - `standard`: every other `likely` row (inbound disagreeing with booked:
//!   inbound right 84.2 per cent, booked 6.5; inbound with no booked
//!   platform; booked elsewhere).
//!
//! Platforms are compared after trimming, ASCII case-insensitively and
//! otherwise exactly, as the study compared them: `4` and `4A` differ.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use serde::Serialize;

use crate::data::station_board::{BoardPlatformBasis, BoardPlatformStatus, ResolvedPlatform};

/// Comma-separated ATOC codes whose timetable-only (`booked`) predictions
/// are `weak` (chart: not wired yet).
pub const WEAK_OPERATORS_ENV: &str = "STATION_BOARD_WEAK_PREDICTION_OPERATORS";
/// The default of [`WEAK_OPERATORS_ENV`]: the operators whose booked
/// platform was right 81 per cent of the time or less at the termini
/// (2026-11-26 to 28): Chiltern 80.7, Grand Central 33.3 (n = 21), LNER
/// 75.9, GWR 64.4, West Midlands Trains / London Northwestern 74.9, South
/// Western Railway 73.7 and Avanti West Coast 61.0.
pub const DEFAULT_WEAK_OPERATORS: [&str; 7] = ["CH", "GC", "GR", "GW", "LM", "SW", "VT"];

/// Comma-separated CRS codes whose timetable-only (`booked`) predictions
/// are `weak` (chart: not wired yet).
pub const WEAK_CRS_ENV: &str = "STATION_BOARD_WEAK_PREDICTION_CRS";
/// The default of [`WEAK_CRS_ENV`]: the six London termini that hide their
/// platforms, where a booked-only prediction was right 81 per cent of the
/// time or less (EUS 65.9, STP 66.7, PAD 71.6, KGX 74.7, VIC 80.0, MYB
/// 80.7).
pub const DEFAULT_WEAK_CRS: [&str; 6] = ["EUS", "KGX", "MYB", "PAD", "STP", "VIC"];

/// How far to trust a `likely` platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "StationBoardPlatformConfidence")]
pub enum PlatformConfidence {
    /// The inbound working's platform and the timetable's agree.
    Strong,
    /// A prediction with no reason to rate it up or down.
    Standard,
    /// The timetable's platform alone, where it is often wrong.
    Weak,
}

/// The two lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfidenceSettings {
    pub weak_operators: BTreeSet<String>,
    pub weak_crs: BTreeSet<String>,
}

impl Default for ConfidenceSettings {
    fn default() -> Self {
        Self {
            weak_operators: DEFAULT_WEAK_OPERATORS
                .iter()
                .map(|code| (*code).to_string())
                .collect(),
            weak_crs: DEFAULT_WEAK_CRS
                .iter()
                .map(|code| (*code).to_string())
                .collect(),
        }
    }
}

impl ConfidenceSettings {
    /// Reads [`WEAK_OPERATORS_ENV`] and [`WEAK_CRS_ENV`]: unset is the
    /// default list, set and blank is none. A malformed code is an error,
    /// so a typo stops the api at startup.
    pub fn from_env() -> Result<Self> {
        let defaults = Self::default();
        let weak_operators = match std::env::var(WEAK_OPERATORS_ENV) {
            Err(_) => defaults.weak_operators,
            Ok(raw) => parse_operator_list(&raw)?,
        };
        let weak_crs = match std::env::var(WEAK_CRS_ENV) {
            Err(_) => defaults.weak_crs,
            Ok(raw) => parse_weak_crs_list(&raw)?,
        };
        Ok(Self {
            weak_operators,
            weak_crs,
        })
    }
}

/// A comma-separated list of 2-character ATOC codes (as the board's
/// `operator` filter takes them), upper-cased and deduplicated.
pub fn parse_operator_list(raw: &str) -> Result<BTreeSet<String>> {
    parse_codes(
        raw,
        WEAK_OPERATORS_ENV,
        "a 2-character ATOC code",
        |entry| entry.len() == 2 && entry.bytes().all(|b| b.is_ascii_alphanumeric()),
    )
}

/// A comma-separated list of 3-letter CRS codes, upper-cased and
/// deduplicated.
pub fn parse_weak_crs_list(raw: &str) -> Result<BTreeSet<String>> {
    parse_codes(raw, WEAK_CRS_ENV, "a 3-letter station code", |entry| {
        entry.len() == 3 && entry.bytes().all(|b| b.is_ascii_alphabetic())
    })
}

fn parse_codes(
    raw: &str,
    env: &str,
    what: &str,
    valid: fn(&str) -> bool,
) -> Result<BTreeSet<String>> {
    let mut codes = BTreeSet::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if !valid(entry) {
            bail!("{env}: {entry:?} is not {what}");
        }
        codes.insert(entry.to_ascii_uppercase());
    }
    Ok(codes)
}

/// The tier of `resolved`, `None` unless it is `likely`. `booked` is the
/// row's CIF booked platform (whatever was shown), `operator` its ATOC code
/// and `station` the board's CRS.
#[must_use]
pub fn platform_confidence(
    resolved: &ResolvedPlatform,
    booked: Option<&str>,
    operator: Option<&str>,
    station: &str,
    settings: &ConfidenceSettings,
) -> Option<PlatformConfidence> {
    if resolved.status != BoardPlatformStatus::Likely {
        return None;
    }
    let listed =
        |list: &BTreeSet<String>, code: &str| list.contains(&code.trim().to_ascii_uppercase());
    Some(match resolved.basis? {
        BoardPlatformBasis::Inbound => {
            let agrees = resolved
                .platform
                .as_deref()
                .zip(booked.map(str::trim).filter(|b| !b.is_empty()))
                .is_some_and(|(inbound, booked)| inbound.trim().eq_ignore_ascii_case(booked));
            if agrees {
                PlatformConfidence::Strong
            } else {
                PlatformConfidence::Standard
            }
        }
        BoardPlatformBasis::Booked => {
            if listed(&settings.weak_crs, station)
                || operator.is_some_and(|code| listed(&settings.weak_operators, code))
            {
                PlatformConfidence::Weak
            } else {
                PlatformConfidence::Standard
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::station_board::resolve_platform;

    /// A hidden Darwin call, so every prediction is `likely`.
    fn likely(inbound: Option<&str>, booked: Option<&str>) -> ResolvedPlatform {
        let hidden = crate::data::station_board::DarwinPlatform {
            platform: None,
            confirmed: false,
            hidden: true,
            cancelled: false,
        };
        resolve_platform(Some(hidden), None, inbound, booked, false)
    }

    fn tier(
        inbound: Option<&str>,
        booked: Option<&str>,
        operator: Option<&str>,
        station: &str,
    ) -> Option<PlatformConfidence> {
        platform_confidence(
            &likely(inbound, booked),
            booked,
            operator,
            station,
            &ConfidenceSettings::default(),
        )
    }

    #[test]
    fn inbound_agreeing_with_booked_is_strong() {
        assert_eq!(
            tier(Some("12"), Some("12"), Some("GW"), "PAD"),
            Some(PlatformConfidence::Strong)
        );
        // Trimmed and case-insensitive, but otherwise exact.
        assert_eq!(
            tier(Some("4a"), Some(" 4A "), None, "RDG"),
            Some(PlatformConfidence::Strong)
        );
        assert_eq!(
            tier(Some("4"), Some("4A"), None, "RDG"),
            Some(PlatformConfidence::Standard)
        );
    }

    #[test]
    fn inbound_disagreeing_with_booked_is_standard() {
        assert_eq!(
            tier(Some("12"), Some("3"), Some("VT"), "EUS"),
            Some(PlatformConfidence::Standard)
        );
    }

    #[test]
    fn inbound_with_no_booked_platform_is_standard() {
        assert_eq!(
            tier(Some("12"), None, Some("VT"), "EUS"),
            Some(PlatformConfidence::Standard)
        );
        assert_eq!(
            tier(Some("12"), Some("  "), None, "EUS"),
            Some(PlatformConfidence::Standard)
        );
    }

    #[test]
    fn booked_only_for_a_weak_operator_or_at_a_weak_station_is_weak() {
        for operator in DEFAULT_WEAK_OPERATORS {
            assert_eq!(
                tier(None, Some("3"), Some(operator), "MAN"),
                Some(PlatformConfidence::Weak),
                "{operator}"
            );
        }
        assert_eq!(
            tier(None, Some("3"), Some(" vt "), "MAN"),
            Some(PlatformConfidence::Weak)
        );
        for station in DEFAULT_WEAK_CRS {
            assert_eq!(
                tier(None, Some("3"), Some("LE"), station),
                Some(PlatformConfidence::Weak),
                "{station}"
            );
        }
        assert_eq!(
            tier(None, Some("3"), None, "kgx"),
            Some(PlatformConfidence::Weak)
        );
    }

    #[test]
    fn booked_only_elsewhere_is_standard() {
        assert_eq!(
            tier(None, Some("3"), Some("LE"), "LST"),
            Some(PlatformConfidence::Standard)
        );
        assert_eq!(
            tier(None, Some("3"), None, "MAN"),
            Some(PlatformConfidence::Standard)
        );
    }

    #[test]
    fn only_likely_rows_have_a_tier() {
        let settings = ConfidenceSettings::default();
        let announced = crate::data::station_board::DarwinPlatform {
            platform: Some("3"),
            confirmed: true,
            hidden: false,
            cancelled: false,
        };
        let cases = [
            // confirmed
            resolve_platform(Some(announced), None, Some("3"), Some("3"), false),
            // expected
            resolve_platform(
                Some(crate::data::station_board::DarwinPlatform {
                    confirmed: false,
                    ..announced
                }),
                None,
                None,
                Some("3"),
                false,
            ),
            // booked
            resolve_platform(None, None, None, Some("3"), false),
            // toBeAnnounced
            likely(None, None),
            // none
            resolve_platform(None, None, None, None, false),
        ];
        for resolved in &cases {
            assert_ne!(resolved.status, BoardPlatformStatus::Likely);
            assert_eq!(
                platform_confidence(resolved, Some("3"), Some("VT"), "EUS", &settings),
                None,
                "{resolved:?}"
            );
        }
    }

    #[test]
    fn the_lists_can_be_overridden_or_emptied() {
        let none = ConfidenceSettings {
            weak_operators: parse_operator_list("").unwrap(),
            weak_crs: parse_weak_crs_list(" , ").unwrap(),
        };
        let resolved = likely(None, Some("3"));
        assert_eq!(
            platform_confidence(&resolved, Some("3"), Some("VT"), "EUS", &none),
            Some(PlatformConfidence::Standard)
        );
        let custom = ConfidenceSettings {
            weak_operators: parse_operator_list("le, xr").unwrap(),
            weak_crs: parse_weak_crs_list("lst").unwrap(),
        };
        assert_eq!(
            platform_confidence(&resolved, Some("3"), Some("XR"), "RDG", &custom),
            Some(PlatformConfidence::Weak)
        );
        assert_eq!(
            platform_confidence(&resolved, Some("3"), Some("ZZ"), "LST", &custom),
            Some(PlatformConfidence::Weak)
        );
        assert_eq!(
            platform_confidence(&resolved, Some("3"), Some("VT"), "EUS", &custom),
            Some(PlatformConfidence::Standard)
        );
    }

    #[test]
    fn the_lists_are_validated_upper_cased_and_deduplicated() {
        assert_eq!(
            parse_operator_list("vt, GW ,vt,,").unwrap(),
            BTreeSet::from(["GW".to_string(), "VT".to_string()])
        );
        assert!(parse_operator_list("VTX").is_err());
        assert!(parse_operator_list("V-").is_err());
        assert_eq!(
            parse_weak_crs_list("eus,EUS").unwrap(),
            BTreeSet::from(["EUS".to_string()])
        );
        assert!(parse_weak_crs_list("EU5").is_err());
        let err = parse_weak_crs_list("PADD").unwrap_err().to_string();
        assert!(err.contains(WEAK_CRS_ENV), "{err}");
        let err = parse_operator_list("A").unwrap_err().to_string();
        assert!(err.contains(WEAK_OPERATORS_ENV), "{err}");
    }

    #[test]
    fn the_defaults_are_valid_codes() {
        let settings = ConfidenceSettings::default();
        assert_eq!(
            settings.weak_operators,
            parse_operator_list(&DEFAULT_WEAK_OPERATORS.join(",")).unwrap()
        );
        assert_eq!(
            settings.weak_crs,
            parse_weak_crs_list(&DEFAULT_WEAK_CRS.join(",")).unwrap()
        );
    }
}
