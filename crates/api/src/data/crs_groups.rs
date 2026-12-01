//! The api's copy of ds-core's `station_crs_groups` (DS-638, DS-837): one
//! public CRS standing for several physical stations that each have their
//! own CRS (St Pancras `STP` over Thameslink's `SPL` and the Eurostar
//! platforms' `SPX`; Paddington `PAD` over the Elizabeth line's `PDX`).
//! The semantics are [`ds_store::station_groups::StationGroups`]'s: a
//! group's public CRS expands to every member, a member CRS stays narrow.
//!
//! The table is migration-owned and static between ds-core releases, so
//! the groups are read at startup and again every [`REFRESH_EVERY`] by
//! [`refresh_loop`], and shared as one value ([`current`]). Where each
//! reader uses them:
//!
//! - the station board (`routes::station_board`): a group's board reads
//!   every member's calls, a member's stays narrow;
//! - the stop filters (`data::stop_filters::tiplocs_for_codes_in`): a
//!   group's code covers every member's TIPLOCs;
//! - the station search (`data::reference`): a member's code finds its
//!   group's station;
//! - the timetable searches (DS-638: `/public/trains/search`,
//!   `/public/trains/arrivals`, `/public/stations/{crs}/schedule-departures`
//!   and the live `/public/stations/{crs}/departures`): a group's code reads
//!   every member's calls and matches every member's TIPLOCs, a member's
//!   stays narrow (`queries::search_schedule_calling_point_departures_in`);
//! - [`same_station`]: whether a TRUST arrival's CRS is a station's own.
//!
//! **Tolerant.** A failed read keeps the groups already held (none, at
//! startup) and logs a warning; an empty table is held as empty and logged
//! once per change. With no groups every reader behaves as it did before
//! the table existed, so the api deploys safely against a database that
//! does not have it yet.

use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

use ds_store::station_groups::StationGroups;
use sqlx::PgPool;

/// How often [`refresh_loop`] reads the table again. The table changes
/// only with a ds-core release, so this is slow.
pub const REFRESH_EVERY: Duration = Duration::from_secs(5 * 60);

static CURRENT: LazyLock<RwLock<Arc<StationGroups>>> =
    LazyLock::new(|| RwLock::new(Arc::new(StationGroups::default())));

/// The groups last loaded; none until the first successful read.
#[must_use]
pub fn current() -> Arc<StationGroups> {
    match CURRENT.read() {
        Ok(groups) => Arc::clone(&groups),
        Err(poisoned) => Arc::clone(&poisoned.into_inner()),
    }
}

/// Whether a read of the table has finished (or [`replace`] held groups):
/// what [`wait_first_load`] waits for.
static LOADED: LazyLock<tokio::sync::watch::Sender<bool>> =
    LazyLock::new(|| tokio::sync::watch::channel(false).0);

/// How long [`wait_first_load`] waits for the first read.
const FIRST_LOAD_WAIT: Duration = Duration::from_secs(15);

/// Holds `groups` as the current ones.
pub fn replace(groups: StationGroups) {
    let groups = Arc::new(groups);
    match CURRENT.write() {
        Ok(mut held) => *held = groups,
        Err(poisoned) => *poisoned.into_inner() = groups,
    }
    LOADED.send_replace(true);
}

/// Waits (at most [`FIRST_LOAD_WAIT`]) until the first read of the table has
/// finished, so a graph built right after startup sees the groups. A read
/// that failed (or never ran: a process with no [`refresh_loop`]) counts as
/// finished once the wait ends, and [`current`] is then empty.
pub async fn wait_first_load() {
    let mut loaded = LOADED.subscribe();
    let _ = tokio::time::timeout(FIRST_LOAD_WAIT, loaded.wait_for(|loaded| *loaded)).await;
}

/// Whether `groups` has no group at all.
#[must_use]
pub fn is_empty(groups: &StationGroups) -> bool {
    groups.groups().next().is_none()
}

/// Reads the table and holds it. A failed read (or a table that does not
/// exist yet) keeps what is held and warns; an empty table is held as
/// empty with a warning when that is a change.
pub async fn refresh(pool: &PgPool) {
    match load_tolerant(pool).await {
        Ok(groups) => {
            if is_empty(&groups) {
                if !LOGGED_EMPTY.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    tracing::warn!(
                        "station_crs_groups is empty: station boards, stop filters and search \
                         treat every CRS on its own"
                    );
                }
            } else {
                LOGGED_EMPTY.store(false, std::sync::atomic::Ordering::Relaxed);
            }
            replace(groups);
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "could not read station_crs_groups: keeping the groups already held"
            );
            // A failed first read still ends the wait: the graph is built
            // without groups (and warns) rather than not at all.
            LOADED.send_replace(true);
        }
    }
}

/// [`StationGroups::load`], which selects ds-core's `label` column, or, on a
/// database whose `station_crs_groups` does not have the column yet (the
/// migrate image that adds it is pinned before the api, but a rollback or a
/// slow migrate Job must not cost the api its groups), the groups without
/// labels: the board then labels a member from its names, as before.
async fn load_tolerant(pool: &PgPool) -> anyhow::Result<StationGroups> {
    match StationGroups::load(pool).await {
        Err(error) if is_undefined_column(&error) => {
            tracing::warn!(
                "station_crs_groups has no label column yet: reading the groups without labels"
            );
            let rows: Vec<(String, String, String)> =
                sqlx::query_as("SELECT group_crs, member_crs, role FROM station_crs_groups")
                    .fetch_all(pool)
                    .await?;
            StationGroups::from_rows(rows)
        }
        other => other,
    }
}

/// Whether `error` is Postgres's `undefined_column` (SQLSTATE 42703).
fn is_undefined_column(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<sqlx::Error>()
        .and_then(|error| error.as_database_error())
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code == "42703")
}

static LOGGED_EMPTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// [`refresh`] now and every [`REFRESH_EVERY`], until `stop` completes.
pub async fn refresh_loop(pool: PgPool, stop: impl Future<Output = ()>) {
    let work = async {
        let mut tick = tokio::time::interval(REFRESH_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            refresh(&pool).await;
        }
    };
    tokio::select! {
        () = work => {}
        () = stop => {}
    }
}

/// The label a platform group's member's calls carry on the group's board,
/// from the member's own names (`raw`: its CORPUS name, `display`: the name
/// the board gives it), never from a list of stations. A marker word names
/// it (`HL`, `HIGH LEVEL`: "High level"; `LL`, `LOW LEVEL`: "Low level";
/// `CROSSRAIL`: "Crossrail platforms"), else a bracketed word does
/// ("London St Pancras (Eurostar)": "Eurostar"; "(PLATS 4A-4B)":
/// "Platforms 4A-4B"). `None` when neither name says what tells the member
/// apart (`SPL` and `SDI` are named as their group is).
#[must_use]
pub fn label_from_names(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| label_from_name(name))
}

fn label_from_name(name: &str) -> Option<String> {
    let upper = name.to_uppercase();
    let words: Vec<&str> = upper
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let level = |first: &str, second: &str, short: &str| {
        words.contains(&short) || words.windows(2).any(|w| w[0] == first && w[1] == second)
    };
    if words.contains(&"CROSSRAIL") {
        return Some("Crossrail platforms".to_string());
    }
    if level("HIGH", "LEVEL", "HL") {
        return Some("High level".to_string());
    }
    if level("LOW", "LEVEL", "LL") {
        return Some("Low level".to_string());
    }
    let open = name.find('(')?;
    let inner = name[open + 1..].split(')').next()?.trim();
    if inner.is_empty() {
        return None;
    }
    let (first, rest) = inner.split_once(' ').unwrap_or((inner, ""));
    let inner = if first.eq_ignore_ascii_case("PLATS") || first.eq_ignore_ascii_case("PLATFORMS") {
        format!("Platforms {rest}").trim().to_string()
    } else if inner.chars().any(|c| c.is_ascii_lowercase()) {
        inner.to_string()
    } else {
        let lower = inner.to_lowercase();
        let mut chars = lower.chars();
        chars
            .next()
            .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())?
    };
    Some(inner)
}

/// The label of each of `members` (CRS codes). First the data's own, ds-core's
/// `station_crs_groups.label` ([`StationGroups::label_of`]: "Thameslink
/// platforms", "International platforms"); for a member the data does not
/// label (the column is empty until the migrate image carrying it is
/// deployed, and some members have none), [`label_from_names`] of the
/// member's CORPUS name (`tiploc_crs`, `tiploc_crs_crs_idx`), else the display
/// name in `names` (the board's name for it, which for a station with its own
/// `stations` row carries a bracketed word, "London St Pancras (Eurostar)").
/// One read, none when the data labels every member; a member with no label
/// is absent.
#[expect(
    clippy::implicit_hasher,
    reason = "the board's names map is a plain HashMap"
)]
pub async fn member_labels(
    pool: &PgPool,
    groups: &StationGroups,
    members: &[String],
    names: &std::collections::HashMap<String, String>,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    let mut out = std::collections::HashMap::new();
    let mut codes: Vec<String> = Vec::new();
    for member in members {
        let member = member.to_uppercase();
        match groups.label_of(&member) {
            Some(label) => {
                out.insert(member, label.to_string());
            }
            None => codes.push(member),
        }
    }
    if codes.is_empty() {
        return Ok(out);
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT UPPER(crs), station_name FROM tiploc_crs WHERE UPPER(crs) = ANY($1) \
         ORDER BY tiploc",
    )
    .bind(&codes)
    .fetch_all(pool)
    .await?;
    for member in &codes {
        let corpus = rows
            .iter()
            .filter(|(crs, _)| crs == member)
            .map(|(_, name)| name.as_str());
        let display = names.get(member).map(String::as_str);
        let candidates: Vec<&str> = corpus.chain(display).collect();
        if let Some(label) = label_from_names(&candidates) {
            out.insert(member.clone(), label);
        }
    }
    Ok(out)
}

/// The labels of the group members among `stations` (the CRS codes rows
/// were read at), for a request on `requested`: [`member_labels`] of every
/// code but `requested` itself (a row at the requested CRS is the station's
/// own and has none). No read at all when every row is at `requested`, as
/// for a station in no group.
pub async fn labels_for<'a>(
    pool: &PgPool,
    groups: &StationGroups,
    requested: &str,
    stations: impl IntoIterator<Item = &'a str>,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    let mut members: Vec<String> = stations
        .into_iter()
        .map(str::to_uppercase)
        .filter(|crs| !crs.eq_ignore_ascii_case(requested))
        .collect();
    members.sort_unstable();
    members.dedup();
    if members.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let names = crate::data::queries::station_names_for_crs_batch(pool, &members).await?;
    member_labels(pool, groups, &members, &names).await
}

/// Whether CRS codes `a` and `b` are one station: equal, or members of one
/// group ([`StationGroups::same_station`]), or a public CRS and the CRS its
/// STANOX resolves to ([`crate::data::station_tiploc_aliases::stanox_crs_pair`],
/// kept so an empty table behaves as the api did before it).
#[must_use]
pub fn same_station(groups: &StationGroups, a: &str, b: &str) -> bool {
    groups.same_station(a, b) || crate::data::station_tiploc_aliases::stanox_crs_pair(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded() -> StationGroups {
        StationGroups::from_csv(ds_store::station_groups::STATION_CRS_GROUPS_CSV).unwrap()
    }

    #[test]
    fn a_members_label_comes_from_its_names() {
        // The production CORPUS names of the members (2026-11-29).
        let label = |names: &[&str]| label_from_names(names);
        assert_eq!(
            label(&["PADDINGTON CROSSRAIL"]).as_deref(),
            Some("Crossrail platforms")
        );
        assert_eq!(
            label(&["LIVERPOOL ST CROSSRAIL"]).as_deref(),
            Some("Crossrail platforms")
        );
        assert_eq!(
            label(&["WILLESDEN JN. HIGH LEVEL"]).as_deref(),
            Some("High level")
        );
        assert_eq!(
            label(&["WILLESDEN JN LOW LEVEL"]).as_deref(),
            Some("Low level")
        );
        assert_eq!(label(&["TAMWORTH HL"]).as_deref(), Some("High level"));
        assert_eq!(
            label(&["LIVERPOOL SOUTH PW HL"]).as_deref(),
            Some("High level")
        );
        assert_eq!(
            label(&["GLASGOW QUEEN STREET LL"]).as_deref(),
            Some("Low level")
        );
        assert_eq!(
            label(&["GLASGOW CENTRAL LOW LEVEL"]).as_deref(),
            Some("Low level")
        );
        // Eurostar's CORPUS name says nothing; its station name does.
        assert_eq!(
            label(&["ST PANCRAS INTERNATIONAL", "London St Pancras (Eurostar)"]).as_deref(),
            Some("Eurostar")
        );
        assert_eq!(
            label(&["READING (PLATS 4A-4B)"]).as_deref(),
            Some("Platforms 4A-4B")
        );
        assert_eq!(label(&["FOO (DOMESTIC)"]).as_deref(), Some("Domestic"));
        // Named as their group is: no label.
        assert_eq!(label(&["ST PANCRAS INTERNATIONAL"]), None);
        assert_eq!(label(&["STRATFORD INTERNATIONAL"]), None);
        assert_eq!(
            label(&["HIGHBURY & ISLINGTON", "Highbury & Islington"]),
            None
        );
        assert_eq!(label(&[]), None);
    }

    #[test]
    fn an_empty_set_of_groups_is_empty() {
        assert!(is_empty(&StationGroups::default()));
        assert!(!is_empty(&seeded()));
    }

    #[test]
    fn the_stanox_crs_pairs_are_the_same_station_in_every_group_set() {
        // The STANOX behaviour the TRUST platform checks were fixed for
        // (production `stanox_crs`: 63631 is SPX, 52215 SDI, 89530 EBF).
        for groups in [StationGroups::default(), seeded()] {
            assert!(same_station(&groups, "STP", "SPX"));
            assert!(same_station(&groups, " spx", "STP"));
            assert!(same_station(&groups, "SFA", "SDI"));
            assert!(same_station(&groups, "EBD", "EBF"));
            assert!(same_station(&groups, "EUS", "eus"));
            assert!(!same_station(&groups, "STP", "SDI"));
            assert!(!same_station(&groups, "EUS", "SPX"));
            assert!(!same_station(&groups, "SPX", "SDI"));
        }
    }

    #[test]
    fn the_groups_make_every_member_one_station_and_the_empty_set_does_not() {
        let groups = seeded();
        assert!(same_station(&groups, "SPL", "STP"));
        assert!(same_station(&groups, "SPL", "SPX"));
        assert!(same_station(&groups, "PAD", "pdx"));
        assert!(!same_station(&groups, "SPL", "PAD"));
        let none = StationGroups::default();
        assert!(!same_station(&none, "SPL", "STP"));
        assert!(!same_station(&none, "PAD", "PDX"));
    }

    /// ds-core's own labels (v0.20.1): a member's, none for a public CRS, a
    /// member without one or a station in no group.
    #[test]
    fn the_data_labels_a_member_and_leaves_the_rest_to_the_names() {
        let groups = seeded();
        assert_eq!(groups.label_of("SPL"), Some("Thameslink platforms"));
        assert_eq!(groups.label_of("SPX"), Some("International platforms"));
        assert_eq!(groups.label_of("HII"), Some("Overground platforms"));
        assert_eq!(groups.label_of("STP"), None, "a public CRS has no label");
        assert_eq!(groups.label_of("RDZ"), None, "an unlabelled member");
        assert_eq!(groups.label_of("KGX"), None, "a station in no group");
    }

    #[test]
    fn a_missing_column_is_recognised_by_its_sqlstate_only() {
        assert!(!is_undefined_column(&anyhow::anyhow!("boom")));
        assert!(!is_undefined_column(&anyhow::Error::from(
            sqlx::Error::RowNotFound
        )));
    }
}

/// `#[sqlx::test]` (a database per test, so CREATEDB: `SQLX_TEST_SKIPS` in
/// `scripts/db-tests.py`, run as the superuser).
#[cfg(test)]
mod sqlx_tests {
    use super::*;
    use std::collections::HashMap;

    /// The migrations' own table gives the data labels, and `member_labels`
    /// takes them first: the data wins over a name-derived label, a member
    /// the data leaves unlabelled falls back to its names, and a member with
    /// neither has none.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn member_labels_prefer_the_data_and_fall_back_to_the_names(pool: PgPool) {
        let groups = StationGroups::load(&pool).await.unwrap();
        assert_eq!(groups.label_of("SPL"), Some("Thameslink platforms"));
        let names: HashMap<String, String> = [
            ("SPX", "London St Pancras (Eurostar)"),
            ("RDZ", "Reading (Plats 4A-4B)"),
        ]
        .into_iter()
        .map(|(crs, name)| (crs.to_string(), name.to_string()))
        .collect();
        let members: Vec<String> = ["spl", "SPX", "RDZ"].map(String::from).to_vec();
        let labels = member_labels(&pool, &groups, &members, &names)
            .await
            .unwrap();
        assert_eq!(labels["SPL"], "Thameslink platforms");
        // The data's label, not the name's "Eurostar".
        assert_eq!(labels["SPX"], "International platforms");
        // No data label: the existing name-derived one.
        assert_eq!(labels["RDZ"], "Platforms 4A-4B");
        // No labels from the data at all (an older table, or a group built
        // without them): every label comes from the names.
        let unlabelled = StationGroups::from_rows(
            [("STP", "STP", "public"), ("STP", "SPX", "member")]
                .iter()
                .copied(),
        )
        .unwrap();
        let labels = member_labels(&pool, &unlabelled, &["SPX".to_string()], &names)
            .await
            .unwrap();
        assert_eq!(labels["SPX"], "Eurostar");
    }

    /// The api starts, and keeps refreshing, against a `station_crs_groups`
    /// without the `label` column (the migrate image that adds it not yet
    /// run): the groups load, with no labels.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_table_without_the_label_column_still_loads_its_groups(pool: PgPool) {
        assert!(StationGroups::load(&pool).await.is_ok());
        sqlx::query("ALTER TABLE station_crs_groups DROP COLUMN label")
            .execute(&pool)
            .await
            .unwrap();
        // ds-core's own loader selects `label` and fails on the old shape.
        let error = StationGroups::load(&pool).await.unwrap_err();
        assert!(is_undefined_column(&error), "{error:#}");
        let groups = load_tolerant(&pool).await.unwrap();
        assert_eq!(groups.expand("STP"), ["STP", "SPL", "SPX"]);
        assert_eq!(groups.label_of("SPL"), None);
        // A table that is not there is still a failed read.
        sqlx::query("DROP TABLE station_crs_groups")
            .execute(&pool)
            .await
            .unwrap();
        assert!(load_tolerant(&pool).await.is_err());
    }
}
