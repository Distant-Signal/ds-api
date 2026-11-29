//! The Darwin TIPLOCs of stations whose timetable and Darwin disagree on
//! the TIPLOC of the same call (DS-638), for the station board's batched
//! lookups ([`crate::data::station_board`]).
//!
//! The High Speed 1 stations have a domestic and an international TIPLOC
//! under one STANOX. The CIF timetable books Southeastern's high-speed
//! trains at the domestic one, which `tiploc_crs` maps to the station's
//! public CRS, but Darwin reports every one of those calls at the
//! international one, which CORPUS maps to another CRS. Looked up by the
//! public CRS alone, the board found no Darwin call for any of them.
//! Production, service date 2026-11-28, Southeastern departures:
//!
//! | CRS | CIF TIPLOC | Darwin TIPLOC (its `tiploc_crs` CRS) | Departures |
//! |---|---|---|---|
//! | `STP` | `STPADOM` | `STPANCI` (`SPX`) | 59 |
//! | `SFA` | `STFODOM` | `STFORDI` (`SDI`) | 118 |
//! | `EBD` | `EBSFDOM` | `EBSFLTI` (`EBF`) | 121 |
//!
//! Every other busy terminus checked (EUS, KGX, PAD, VIC, WAT, LST, LBG,
//! CHX, MYB, MAN, BHM) and Ashford International (`ASHFKY` on both sides)
//! matched every call, so the list is these three rows and nothing else.
//! `schedule-reference`'s STANOX tie-breaks record the same pairs for
//! TRUST.
//!
//! This list is only for that Darwin-versus-CIF TIPLOC mismatch (and, as a
//! fallback, the STANOX CRS pairs). Which CRS codes are one station, and
//! which sub-stations a board covers, is `station_crs_groups`
//! ([`crate::data::crs_groups`]).

/// One station: its public CRS, the TIPLOC the timetable books it at, the
/// TIPLOC Darwin reports the same calls at and the CRS that TIPLOC's STANOX
/// resolves to (what a TRUST movement's `loc_crs` carries: production
/// `stanox_crs` 63631 is `SPX`, 52215 `SDI`, 89530 `EBF`). Sorted by CRS.
const ALIASES: &[(&str, &str, &str, &str)] = &[
    ("EBD", "EBSFDOM", "EBSFLTI", "EBF"),
    ("SFA", "STFODOM", "STFORDI", "SDI"),
    ("STP", "STPADOM", "STPANCI", "SPX"),
];

/// `tiplocs` (the station's `tiploc_crs` TIPLOCs) with the Darwin TIPLOCs
/// of `crs` added, each once.
#[must_use]
pub fn with_darwin_aliases(crs: &str, mut tiplocs: Vec<String>) -> Vec<String> {
    let crs = crs.trim();
    for &(_, _, darwin, _) in ALIASES
        .iter()
        .filter(|(station, _, _, _)| station.eq_ignore_ascii_case(crs))
    {
        if !tiplocs.iter().any(|t| t == darwin) {
            tiplocs.push(darwin.to_string());
        }
    }
    tiplocs
}

/// Whether TIPLOCs `a` and `b` name the same calls: equal, or the two
/// TIPLOCs of one row of the list.
#[must_use]
pub fn same_calls(a: &str, b: &str) -> bool {
    a == b
        || ALIASES.iter().any(|&(_, booked, darwin, _)| {
            (a == booked && b == darwin) || (a == darwin && b == booked)
        })
}

/// Whether CRS codes `a` and `b` are a public CRS and the CRS its STANOX
/// resolves to (`STP` and `SPX`), either way round, any case. This is the
/// pre-`station_crs_groups` rule for a TRUST arrival, stamped with the
/// STANOX's CRS and never the public one the timetable and the board use;
/// [`crate::data::crs_groups::same_station`] ORs it with the groups' own
/// answer, so an empty groups table behaves as the api always did. With the
/// table loaded it adds nothing (every pair here is in one group).
#[must_use]
pub fn stanox_crs_pair(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    ALIASES.iter().any(|&(public, _, _, stanox)| {
        (a.eq_ignore_ascii_case(public) && b.eq_ignore_ascii_case(stanox))
            || (a.eq_ignore_ascii_case(stanox) && b.eq_ignore_ascii_case(public))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(tiplocs: &[&str]) -> Vec<String> {
        tiplocs.iter().map(|t| (*t).to_string()).collect()
    }

    #[test]
    fn st_pancras_gains_the_international_tiploc_darwin_uses() {
        assert_eq!(
            with_darwin_aliases("stp ", owned(&["STPADOM", "STPX"])),
            owned(&["STPADOM", "STPX", "STPANCI"])
        );
        assert_eq!(
            with_darwin_aliases("SFA", owned(&["STFODOM"])),
            owned(&["STFODOM", "STFORDI"])
        );
        assert_eq!(
            with_darwin_aliases("EBD", owned(&["EBSFDOM"])),
            owned(&["EBSFDOM", "EBSFLTI"])
        );
    }

    #[test]
    fn other_stations_and_present_aliases_are_unchanged() {
        assert_eq!(
            with_darwin_aliases("EUS", owned(&["EUSTON"])),
            owned(&["EUSTON"])
        );
        assert_eq!(
            with_darwin_aliases("STP", owned(&["STPANCI", "STPADOM"])),
            owned(&["STPANCI", "STPADOM"])
        );
        // The international CRS is not widened: only the public one is.
        assert_eq!(
            with_darwin_aliases("SPX", owned(&["STPANCI"])),
            owned(&["STPANCI"])
        );
    }

    #[test]
    fn a_booked_tiploc_and_its_darwin_tiploc_are_the_same_calls() {
        assert!(same_calls("EUSTON", "EUSTON"));
        assert!(same_calls("STPADOM", "STPANCI"));
        assert!(same_calls("STPANCI", "STPADOM"));
        assert!(same_calls("STFODOM", "STFORDI"));
        assert!(!same_calls("STPX", "STPANCI"));
        assert!(!same_calls("STPADOM", "STFORDI"));
    }

    #[test]
    fn a_public_crs_and_its_stanox_crs_are_a_pair() {
        assert!(stanox_crs_pair("STP", "SPX"));
        assert!(stanox_crs_pair(" spx", "STP"));
        assert!(stanox_crs_pair("SFA", "SDI"));
        assert!(stanox_crs_pair("EBD", "EBF"));
        assert!(!stanox_crs_pair("EUS", "eus"));
        assert!(!stanox_crs_pair("STP", "SDI"));
        assert!(!stanox_crs_pair("EUS", "SPX"));
        assert!(!stanox_crs_pair("SPX", "SDI"));
    }
}
