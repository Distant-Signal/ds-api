//! Readable names for CRS codes that have no `stations` row.
//!
//! `stations` holds the bookable stations. The timetable also emits CRS
//! codes for a station's platforms (`RDZ` for Reading's platforms 4A and 4B,
//! `ALE` for Liverpool South Parkway's high level, the Elizabeth line's
//! `PDX` for Paddington), and for places that are not stations at all.
//! Those have a `tiploc_crs` row (the CORPUS name, upper case and often
//! abbreviated) but no `stations` row, so a board's `destinationName`
//! used to be absent for them and the frontend showed the bare code.
//!
//! [`fill_missing_names`] resolves each such code, in order:
//!
//! 1. the line catalogue's `crs_aliases` target (`PDX` -> `PAD`), else the
//!    station whose platforms it is in `station_crs_groups` (`SDI` -> `SFA`),
//!    by that station's `stations.name`;
//! 2. the CORPUS name from `tiploc_crs`, run through
//!    [`normalise_corpus_name`], then the `stations.name` that spells the
//!    same place (`READING` -> `Reading`, `LIVERPOOL SOUTH PW HL` ->
//!    `Liverpool South Parkway`), else the normalised name as it is;
//! 3. nothing: the code stays unresolved.
//!
//! It costs at most two extra queries per call, each over every missing
//! code at once, and none when every code already has a name. The second
//! matches `stations` (about 2,600 rows) by name as well, so it scans it.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use anyhow::Result;
use ds_store::station_groups::StationGroups;
use sqlx::PgPool;

/// Words kept in lower case inside a name.
const SMALL_WORDS: &[&str] = &[
    "AND", "OF", "FOR", "ON", "IN", "BY", "THE", "LA", "LE", "UPON", "UNDER", "WITH",
];

/// Initialisms CORPUS spells without dots.
const ACRONYMS: &[&str] = &["HBF", "CS", "UK"];

/// Whole-word expansions of CORPUS abbreviations seen in `tiploc_crs`
/// names (`WILLESDEN JN.`, `LIVERPOOL SOUTH PW`, `ASHFORD INT`).
const EXPANSIONS: &[(&str, &str)] = &[
    ("JN", "JUNCTION"),
    ("JN.", "JUNCTION"),
    ("PW", "PARKWAY"),
    ("INT", "INTERNATIONAL"),
    ("INTL", "INTERNATIONAL"),
];

/// Trailing words that name a platform group or level of a station, not
/// the place: `READING (PLATS 4A-4B)`, `TAMWORTH HL`, `GLASGOW CENTRAL LOW
/// LEVEL`, `HIGHBURY AND ISLINGTON ELL`, `PADDINGTON CROSSRAIL`, and the
/// London Underground tags (`UPMINSTER L.T.`, `ELEPHANT & CASTLE (LT)`,
/// `HAMMERSMITH (DISTRICT) LUL`). Strips repeatedly, one marker at a time.
const SUFFIXES: &[&str] = &[
    " STN T&WM",
    " T&WM",
    " HIGH LEVEL",
    " LOW LEVEL",
    " CROSSRAIL",
    " L.L.",
    " L.T.",
    " LUL",
    " ELL",
    " HL",
    " LL",
    " LT",
];

/// A trailing `(...)` group that is a platform list or the Crossrail tag.
fn is_platform_group(inner: &str) -> bool {
    let inner = inner.trim();
    matches!(inner, "CROSSRAIL" | "LT" | "L.T." | "LUL") || inner.starts_with("PLAT")
}

/// Strips one trailing platform or level marker; `None` when there is none
/// or stripping would leave nothing.
fn strip_one_suffix(name: &str) -> Option<&str> {
    if let Some(open) = name.rfind('(')
        && name.ends_with(')')
        && is_platform_group(&name[open + 1..name.len() - 1])
    {
        let rest = name[..open].trim_end();
        return (!rest.is_empty()).then_some(rest);
    }
    // ` PLATFORM 2`, ` PLATFORMS 4A/4B`.
    for marker in [" PLATFORMS ", " PLATFORM "] {
        if let Some(at) = name.rfind(marker) {
            let tail = &name[at + marker.len()..];
            if !tail.is_empty() && !tail.contains(' ') {
                let rest = name[..at].trim_end();
                return (!rest.is_empty()).then_some(rest);
            }
        }
    }
    for suffix in SUFFIXES {
        if let Some(rest) = name.strip_suffix(suffix) {
            let rest = rest.trim_end();
            return (!rest.is_empty()).then_some(rest);
        }
    }
    None
}

fn title_word(word: &str, first: bool) -> String {
    if ACRONYMS.contains(&word) {
        return word.to_string();
    }
    // `C.S.`, `T&R.S.M.D.`: initialisms, kept upper case. `ST.` is a word.
    if word.matches('.').count() >= 2 {
        return word.to_string();
    }
    if !first && SMALL_WORDS.contains(&word) {
        return word.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(word.len());
    let mut at_start = true;
    for ch in word.chars() {
        if at_start {
            out.extend(ch.to_uppercase());
        } else {
            out.extend(ch.to_lowercase());
        }
        // A letter starts a word after these; an apostrophe does not
        // (`HARMAN'S` -> `Harman's`).
        at_start = matches!(ch, '(' | '-' | '/');
    }
    out
}

/// A CORPUS station name as a place name: platform and level suffixes
/// stripped, abbreviations expanded, title-cased. `None` for a blank name.
///
/// ```text
/// READING                       -> Reading
/// LIVERPOOL SOUTH PW HL         -> Liverpool South Parkway
/// ASHFORD INT (PLATS 3-4)       -> Ashford International
/// ABERDARE PLATFORM 2           -> Aberdare
/// WILLESDEN JN. HIGH LEVEL      -> Willesden Junction
/// HIGHBURY AND ISLINGTON ELL    -> Highbury and Islington
/// PADDINGTON CROSSRAIL          -> Paddington
/// ```
pub fn normalise_corpus_name(raw: &str) -> Option<String> {
    let mut name = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_uppercase();
    while let Some(rest) = strip_one_suffix(&name) {
        name = rest.to_string();
    }
    if name.is_empty() {
        return None;
    }
    let words: Vec<String> = name
        .split(' ')
        .enumerate()
        .map(|(i, word)| {
            let word = EXPANSIONS
                .iter()
                .find(|(from, _)| *from == word)
                .map_or(word, |(_, to)| to);
            title_word(word, i == 0)
        })
        .collect();
    Some(words.join(" "))
}

/// Every catalogue `crs_aliases` entry (`PDX` -> `PAD`, `SPL` -> `STP`),
/// upper case. Empty when the embedded catalogue does not load.
fn catalogue_aliases() -> &'static HashMap<String, String> {
    static ALIASES: OnceLock<HashMap<String, String>> = OnceLock::new();
    ALIASES.get_or_init(|| {
        let Ok(catalogue) = ds_lines::embedded() else {
            return HashMap::new();
        };
        catalogue
            .iter()
            .flat_map(|line| line.crs_aliases.iter())
            .map(|(from, to)| (from.to_uppercase(), to.to_uppercase()))
            .collect()
    })
}

/// Every CRS the catalogue aliases to another station (`PDX`, `SPL`).
pub(crate) fn catalogue_alias_codes() -> HashSet<String> {
    catalogue_aliases().keys().cloned().collect()
}

/// A CRS is three ASCII letters; a TIPLOC-keyed destination
/// (`tiploc:HTRBUS3`) or anything else is not looked up here.
fn is_crs(code: &str) -> bool {
    code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase())
}

/// The names to try for `normalised` in `stations`: itself, and with
/// ` AND ` as ` & ` (CORPUS spells it out where `stations` uses the sign).
fn station_name_keys(normalised: &str) -> Vec<String> {
    let upper = normalised.to_uppercase();
    let ampersand = upper.replace(" AND ", " & ");
    if ampersand == upper {
        vec![upper]
    } else {
        vec![upper, ampersand]
    }
}

/// Adds a name to `names` for every code in `codes` that has none, by the
/// chain in the module doc. `names` is keyed by normalised CRS, as
/// `queries::station_names_for_crs_batch` builds it; codes that are not a
/// CRS, or that resolve to nothing, are left out.
pub(crate) async fn fill_missing_names(
    pool: &PgPool,
    codes: &[String],
    names: &mut HashMap<String, String>,
) -> Result<()> {
    fill_missing_names_in(pool, codes, names, &crate::data::crs_groups::current()).await
}

/// [`fill_missing_names`] with `groups` as the platform groups.
async fn fill_missing_names_in(
    pool: &PgPool,
    codes: &[String],
    names: &mut HashMap<String, String>,
    groups: &StationGroups,
) -> Result<()> {
    let mut missing: Vec<String> = codes
        .iter()
        .map(|c| crate::data::queries::normalize_code(c))
        .filter(|c| is_crs(c) && !names.contains_key(c))
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if missing.is_empty() {
        return Ok(());
    }

    let aliases = catalogue_aliases();
    let alias_target: HashMap<&String, &str> = missing
        .iter()
        .filter_map(|code| {
            let station = aliases
                .get(code)
                .map(String::as_str)
                .or_else(|| groups.group_of(code))?;
            Some((code, station))
        })
        .collect();

    // The CORPUS name of each code with no alias target.
    let corpus_codes: Vec<String> = missing
        .iter()
        .filter(|code| !alias_target.contains_key(code))
        .cloned()
        .collect();
    let mut derived: HashMap<String, String> = HashMap::new();
    if !corpus_codes.is_empty() {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT UPPER(crs), station_name FROM tiploc_crs \
             WHERE UPPER(crs) = ANY($1) ORDER BY tiploc",
        )
        .bind(&corpus_codes)
        .fetch_all(pool)
        .await?;
        for (crs, corpus_name) in rows {
            if let Some(name) = normalise_corpus_name(&corpus_name) {
                derived.entry(crs).or_insert(name);
            }
        }
    }

    // One `stations` read: the alias targets by CRS, the derived names by
    // name (the station's own spelling wins over ours).
    let target_crs: Vec<String> = alias_target.values().map(|t| (*t).to_string()).collect();
    let name_keys: Vec<String> = derived
        .values()
        .flat_map(|name| station_name_keys(name))
        .collect();
    let mut by_crs: HashMap<String, String> = HashMap::new();
    let mut by_name: HashMap<String, String> = HashMap::new();
    if !target_crs.is_empty() || !name_keys.is_empty() {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT TRIM(crs), name FROM stations \
             WHERE crs = ANY($1::bpchar[]) OR UPPER(name) = ANY($2)",
        )
        .bind(&target_crs)
        .bind(&name_keys)
        .fetch_all(pool)
        .await?;
        let wanted_names: HashSet<&String> = name_keys.iter().collect();
        for (crs, name) in rows {
            if wanted_names.contains(&name.to_uppercase()) {
                by_name
                    .entry(name.to_uppercase())
                    .or_insert_with(|| name.clone());
            }
            by_crs.insert(crs, name);
        }
    }

    for code in &missing {
        let resolved = alias_target
            .get(code)
            .and_then(|target| by_crs.get(*target))
            .cloned()
            .or_else(|| {
                let name = derived.get(code)?;
                station_name_keys(name)
                    .iter()
                    .find_map(|key| by_name.get(key))
                    .cloned()
                    .or_else(|| Some(name.clone()))
            });
        if let Some(name) = resolved {
            names.insert(code.clone(), name);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_names_from_the_timetable_read_as_places() {
        for (raw, want) in [
            ("READING", "Reading"),
            ("LIVERPOOL SOUTH PW HL", "Liverpool South Parkway"),
            ("WORCESTERSHIRE PARKWAY HL", "Worcestershire Parkway"),
            ("TAMWORTH HL", "Tamworth"),
            ("GLASGOW CENTRAL LOW LEVEL", "Glasgow Central"),
            ("GLASGOW QUEEN STREET LL", "Glasgow Queen Street"),
            ("LIVERPOOL LIME STREET LL", "Liverpool Lime Street"),
            ("WILLESDEN JN. HIGH LEVEL", "Willesden Junction"),
            ("WILLESDEN JN LOW LEVEL", "Willesden Junction"),
            ("HIGHBURY & ISLINGTON", "Highbury & Islington"),
            ("HIGHBURY AND ISLINGTON ELL", "Highbury and Islington"),
            ("CANONBURY ELL", "Canonbury"),
            ("ABERDARE PLATFORM 2", "Aberdare"),
            ("ASHFORD INT (PLATS 3-4)", "Ashford International"),
            ("READING (PLATFORMS 4A-4B)", "Reading"),
            ("READING PLATFORMS 4A/4B", "Reading"),
            ("PADDINGTON CROSSRAIL", "Paddington"),
            ("ABBEY WOOD (CROSSRAIL)", "Abbey Wood"),
            ("RETFORD LOW LEVEL", "Retford"),
            ("LICHFIELD TRENT VALLEY HL", "Lichfield Trent Valley"),
            ("ELEPHANT & CASTLE (LT)", "Elephant & Castle"),
            ("UPMINSTER L.T.", "Upminster"),
            ("HAMMERSMITH (DISTRICT) LUL", "Hammersmith (District)"),
            ("AIRPORT (NEWCASTLE)", "Airport (Newcastle)"),
            ("MOORFIELDS", "Moorfields"),
            ("MILLFIELD STN T&WM", "Millfield"),
            ("STADIUM OF LIGHT STN T&WM", "Stadium of Light"),
            ("BONN HBF", "Bonn HBF"),
            ("MARNE-LA-VALLEE", "Marne-La-Vallee"),
            ("HARMAN'S CROSS (SWANAGE R)", "Harman's Cross (Swanage R)"),
            ("AMSTERDAM C.S.", "Amsterdam C.S."),
            ("  UPMINSTER  ", "Upminster"),
        ] {
            assert_eq!(normalise_corpus_name(raw).as_deref(), Some(want), "{raw}");
        }
    }

    #[test]
    fn only_trailing_markers_are_stripped_and_never_the_whole_name() {
        // `HL`/`LL` inside or alone are not suffixes.
        assert_eq!(
            normalise_corpus_name("HL JUNCTION").as_deref(),
            Some("Hl Junction")
        );
        assert_eq!(normalise_corpus_name("HL").as_deref(), Some("Hl"));
        assert_eq!(normalise_corpus_name("   "), None);
        assert_eq!(normalise_corpus_name(""), None);
        // Not a recognised suffix: kept as the data has it.
        assert_eq!(
            normalise_corpus_name("LIVERPOOL CENTRAL (WIRRAL)").as_deref(),
            Some("Liverpool Central (Wirral)")
        );
    }

    #[test]
    fn the_catalogue_aliases_are_loaded() {
        let aliases = catalogue_aliases();
        assert_eq!(aliases.get("PDX").map(String::as_str), Some("PAD"));
        assert_eq!(aliases.get("SPL").map(String::as_str), Some("STP"));
    }

    #[test]
    fn only_three_letter_codes_are_looked_up() {
        assert!(is_crs("RDZ"));
        assert!(!is_crs("TIPLOC:HTRBUS3"));
        assert!(!is_crs("RD"));
        assert!(!is_crs("R1Z"));
    }
}

/// Against real rows. `#[sqlx::test]` modules run in the superuser pass
/// only (`SQLX_TEST_SKIPS` in scripts/db-tests.py).
#[cfg(test)]
mod db_tests {
    use std::collections::HashMap;

    use ds_store::station_groups::StationGroups;
    use sqlx::PgPool;

    use super::fill_missing_names_in;
    use crate::data::queries::station_names_for_crs_batch;

    async fn corpus(pool: &PgPool, tiploc: &str, crs: &str, name: &str) {
        sqlx::query(
            "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
             VALUES ($1, $2, $3, '99901', 1)",
        )
        .bind(tiploc)
        .bind(crs)
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn station(pool: &PgPool, crs: &str, name: &str) {
        sqlx::query("INSERT INTO stations (crs, name) VALUES ($1, $2)")
            .bind(crs)
            .bind(name)
            .execute(pool)
            .await
            .unwrap();
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn platform_codes_resolve_to_a_readable_name_in_one_batch(pool: PgPool) {
        station(&pool, "RDG", "Reading").await;
        station(&pool, "LPY", "Liverpool South Parkway").await;
        station(&pool, "PAD", "London Paddington").await;
        corpus(&pool, "RDNG4AB", "RDZ", "READING").await;
        corpus(&pool, "ALERTN", "ALE", "LIVERPOOL SOUTH PW HL").await;
        corpus(&pool, "PADTLL", "PDX", "PADDINGTON CROSSRAIL").await;
        // No station of that name: our own normalised spelling.
        corpus(&pool, "ZZWJHL", "ZZH", "ZED JN. HIGH LEVEL").await;

        let codes: Vec<String> = ["rdz", "ALE", "PDX", "ZZH", "RDG", "ZZQ", "tiploc:HTRBUS3"]
            .map(String::from)
            .into();
        let names = station_names_for_crs_batch(&pool, &codes).await.unwrap();

        assert_eq!(names["RDZ"], "Reading");
        assert_eq!(names["ALE"], "Liverpool South Parkway");
        // The catalogue alias wins over the CORPUS name.
        assert_eq!(names["PDX"], "London Paddington");
        assert_eq!(names["ZZH"], "Zed Junction");
        assert_eq!(names["RDG"], "Reading");
        // Nothing known about it: left out, the caller keeps the code.
        assert!(!names.contains_key("ZZQ"));
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_lookups_use_the_indexes_and_a_real_station_is_untouched(pool: PgPool) {
        station(&pool, "RDG", "Reading").await;
        // A real station's own name is never replaced by a CORPUS one.
        corpus(&pool, "RDNGSTN", "RDG", "READING (CORPUS)").await;
        let names = station_names_for_crs_batch(&pool, &["RDG".to_string()])
            .await
            .unwrap();
        assert_eq!(names["RDG"], "Reading");

        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await
            .unwrap();
        let plan: Vec<String> = sqlx::query_scalar(
            "EXPLAIN SELECT UPPER(crs), station_name FROM tiploc_crs \
             WHERE UPPER(crs) = ANY($1::text[]) ORDER BY tiploc",
        )
        .bind(vec!["RDZ".to_string()])
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        let plan = plan.join("\n");
        assert!(plan.contains("tiploc_crs_crs_idx"), "{plan}");
    }

    /// Every platform code of a station that the station search leaves out,
    /// with the CORPUS name it has where the catalogue has no alias for it
    /// (DS-1224).
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn every_platform_code_has_its_stations_name(pool: PgPool) {
        let platforms: &[(&str, &[&str])] = &[
            ("STP London St Pancras International", &["SPL"]),
            ("PAD London Paddington", &["PDX"]),
            ("LST London Liverpool Street", &["LSX"]),
            ("ABW Abbey Wood", &["ABX"]),
            ("LPY Liverpool South Parkway", &["ALE"]),
            ("WOP Worcestershire Parkway", &["WPH"]),
            ("ZFD Farringdon", &["FDX"]),
            ("ZLW Whitechapel", &["WHX"]),
            ("GLC Glasgow Central", &["GCL"]),
            ("GLQ Glasgow Queen Street", &["GQL"]),
            ("HHY Highbury & Islington", &["HII", "XHZ"]),
            ("CNN Canonbury", &["XIC"]),
            ("WIJ Willesden Junction", &["WJH", "WJL"]),
            ("RDG Reading", &["RDZ"]),
            ("TAM Tamworth", &["TAH"]),
            ("LIV Liverpool Lime Street", &["LVL"]),
            ("LVC Liverpool Central", &["XLV"]),
            ("MRF Moorfields", &["XMR"]),
            ("LTV Lichfield Trent Valley", &["LIF"]),
            ("RET Retford", &["XRO"]),
            ("ABA Aberdare", &["XCB"]),
            ("UPM Upminster", &["XUP"]),
            ("AFK Ashford International", &["ASI"]),
            ("BLY Bletchley", &["BLU"]),
            ("WED Wedgwood", &["WER"]),
        ];
        for (tiploc, crs, name) in [
            ("ASHFKI", "ASI", "ASHFORD INT (PLATS 3-4)"),
            ("BLTCHHL", "BLU", "BLETCHLEY HIGH LEVEL"),
            ("WEDGORB", "WER", "WEDGWOOD"),
        ] {
            corpus(&pool, tiploc, crs, name).await;
        }
        let mut want = HashMap::new();
        for (listed, codes) in platforms {
            let (crs, name) = listed.split_once(' ').unwrap();
            station(&pool, crs, name).await;
            want.extend(
                codes
                    .iter()
                    .map(|code| (code.to_string(), name.to_string())),
            );
        }
        let codes: Vec<String> = want.keys().cloned().collect();
        assert_eq!(
            station_names_for_crs_batch(&pool, &codes).await.unwrap(),
            want
        );
    }

    /// The international platforms are in `station_crs_groups` alone: with
    /// no groups loaded they still have a readable name.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_platform_group_member_has_its_stations_name(pool: PgPool) {
        station(&pool, "SFA", "Stratford International").await;
        station(&pool, "EBD", "Ebbsfleet International").await;
        corpus(&pool, "STFORDI", "SDI", "STRATFORD INTL").await;
        corpus(&pool, "EBSFLTI", "EBF", "EBBSFLEET").await;
        let codes = ["SDI", "EBF"].map(String::from);
        let loaded = StationGroups::load(&pool).await.unwrap();
        for (groups, ebbsfleet) in [
            (loaded, "Ebbsfleet International"),
            (StationGroups::default(), "Ebbsfleet"),
        ] {
            let mut names = HashMap::new();
            fill_missing_names_in(&pool, &codes, &mut names, &groups)
                .await
                .unwrap();
            assert_eq!(names["SDI"], "Stratford International");
            assert_eq!(names["EBF"], ebbsfleet);
        }
    }
}
