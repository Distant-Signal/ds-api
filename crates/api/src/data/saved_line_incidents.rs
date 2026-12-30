//! `GET /public/incidents` filtered by a line somebody saved themselves
//! (DS-1253).
//!
//! A catalogue line's incidents are stored (`incidents.affected_lines`), but
//! a saved line's are not: storing them would put private lines in a table
//! everyone's searches read, and need a rewrite whenever a line is edited.
//! So they are worked out here, per request, with the function that decides
//! the line's status (`common::matcher::lines_affected_by`), against the line
//! as it is now beside the catalogue (the aggregator's `MatchSets`). So
//! incidents from before the line was saved count too.
//!
//! One pass of the matcher takes about a millisecond, too long for every
//! incident in the archive. [`SavedLineMatcher::precheck`] first rules out
//! those the matcher could not give to the line, from the summary and the
//! operators alone (a few microseconds each). It only ever says no when the
//! matcher would: `precheck_never_rules_out_a_match` holds the two together
//! over the real catalogue, so a ds-core bump that changes the matcher's
//! rules fails there. What is left goes through the matcher.
//!
//! A request examines at most [`Limits::rows`] incidents and runs at most
//! [`Limits::passes`] passes. One that reaches either answers with what it
//! has, a cursor to carry on from and `total_at_least` for `total`.
//!
//! Each also holds a [`SearchSlot`] from before it loads anything until its
//! last work ends: a few megabytes and a core's worth of work, so only a few
//! run at once, and one a person.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::Duration;

use anyhow::{Context as _, Result};
use common::matcher::{MatchScope, lines_affected_by};
use common::segments::SegmentRegistry;
use common::station_resolver::{
    StationGazetteer, effective_operator, has_network_scope_marker, needs_all_operator_scope,
};
use common::{CustomLine, IncidentMessage, LineDefinition};
use sqlx::PgPool;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::app::App;

use super::incident_cause;
use super::queries::{self, IncidentSearchCursor, IncidentState, IncidentSummaryRow};

/// The process's slots. Two, as the work is CPU and other requests need the
/// cores.
pub static SLOTS: LazyLock<SearchSlots> = LazyLock::new(|| SearchSlots::new(2));

/// How long a request waits for a slot. A search takes a second or two at
/// the most, so this outlasts one, and a page left for another.
pub const SLOT_WAIT: Duration = Duration::from_secs(3);

/// How many searches run at once: so many in all, and one a person, so
/// nobody's tabs take every slot.
pub struct SearchSlots {
    all: Arc<Semaphore>,
    /// Kept while somebody holds or waits for the person's slot.
    people: Mutex<HashMap<String, Weak<Semaphore>>>,
}

/// A search's slot, freed on drop.
#[derive(Debug)]
pub struct SearchSlot {
    _person: OwnedSemaphorePermit,
    _all: OwnedSemaphorePermit,
}

impl SearchSlots {
    fn new(all: usize) -> Self {
        Self {
            all: Arc::new(Semaphore::new(all)),
            people: Mutex::default(),
        }
    }

    /// A slot for `person`, or `None` if there is none within `wait`.
    pub async fn take(&self, person: &str, wait: Duration) -> Option<SearchSlot> {
        let own = self.of_person(person);
        tokio::time::timeout(wait, async {
            // The person's first: their second search then waits for that
            // without keeping a slot from somebody else.
            let person = own.acquire_owned().await.ok()?;
            let all = Arc::clone(&self.all).acquire_owned().await.ok()?;
            Some(SearchSlot {
                _person: person,
                _all: all,
            })
        })
        .await
        .ok()
        .flatten()
    }

    fn of_person(&self, person: &str) -> Arc<Semaphore> {
        let mut people = self.people.lock().unwrap_or_else(PoisonError::into_inner);
        people.retain(|_, own| own.strong_count() > 0);
        if let Some(own) = people.get(person).and_then(Weak::upgrade) {
            return own;
        }
        let own = Arc::new(Semaphore::new(1));
        people.insert(person.to_string(), Arc::downgrade(&own));
        own
    }
}

/// Why an incident is on a saved line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedLineMatch {
    /// It names places on the line.
    Places,
    /// It is about one of the line's operators as a whole, or doesn't say
    /// where it is.
    Operator,
}

impl SavedLineMatch {
    /// The wire value (`ts_values::SavedLineMatch`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Places => "places",
            Self::Operator => "operator",
        }
    }
}

/// What an incident's summary and operators say about the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Precheck {
    /// The matcher would not put it on the line.
    No,
    /// It would only if the description makes it a network-wide notice.
    IfNetworkWide,
    /// Only the matcher can tell.
    Ask,
}

/// One saved line, ready to match incidents against.
pub struct SavedLineMatcher {
    line_id: String,
    /// The catalogue and the line.
    lines: HashMap<String, LineDefinition>,
    registry: SegmentRegistry,
    gazetteer: StationGazetteer,
    /// Every operator `lines` has.
    operators: HashSet<String>,
    /// Every station `lines` calls at or passes.
    stations: HashSet<String>,
    /// Every line's `excluded_keywords`, lowercased.
    vetoes: Vec<String>,
}

impl SavedLineMatcher {
    pub fn new(
        catalogue: &[LineDefinition],
        line: CustomLine,
        gazetteer: StationGazetteer,
    ) -> Self {
        let line_id = line.id.clone();
        let mut lines: HashMap<String, LineDefinition> = catalogue
            .iter()
            .map(|line| (line.id.clone(), line.clone()))
            .collect();
        lines.insert(line_id.clone(), line.into());
        let stations = lines
            .values()
            .flat_map(|line| {
                let via = line.pass_through.iter().flat_map(|leg| &leg.via);
                line.stations.iter().map(|s| &s.crs).chain(via)
            })
            .cloned()
            .collect();
        Self {
            registry: SegmentRegistry::new(&lines),
            operators: lines.values().flat_map(|l| l.operators.clone()).collect(),
            stations,
            vetoes: lines
                .values()
                .flat_map(|l| l.excluded_keywords.iter().map(|k| k.to_lowercase()))
                .collect(),
            line_id,
            lines,
            gazetteer,
        }
    }

    fn precheck(
        &self,
        summary: &str,
        operators: &[String],
        affected_stations: &[String],
    ) -> Precheck {
        let line = &self.lines[&self.line_id];
        if !affected_stations.is_empty() {
            return Precheck::Ask;
        }
        let places = self
            .gazetteer
            .places_in(summary, |crs| self.stations.contains(crs), true);
        let on_line = places
            .iter()
            .filter(|place| place.crs.iter().any(|crs| line.holds_place(crs)))
            .count();
        // Two places on the line outweigh the operator the feed gives.
        if on_line >= 2 {
            return Precheck::Ask;
        }
        let operators: Vec<String> = operators
            .iter()
            .map(|op| effective_operator(op).to_string())
            .collect();
        let known: HashSet<&str> = self.operators.iter().map(String::as_str).collect();
        let in_scope = needs_all_operator_scope(&operators, &known)
            || line.operators.iter().any(|op| operators.contains(op));
        if !in_scope {
            return Precheck::No;
        }
        // With no place in the summary, the matcher reads the description.
        // A line the summary vetoes takes its stations out of the matcher's
        // reckoning, so a place counted here may not count there.
        let summary = summary.to_lowercase();
        if on_line == 1
            || places.is_empty()
            || self.vetoes.iter().any(|v| summary.contains(v.as_str()))
        {
            return Precheck::Ask;
        }
        Precheck::IfNetworkWide
    }

    fn matches(&self, incident: &IncidentMessage) -> Option<SavedLineMatch> {
        lines_affected_by(incident, &self.lines, &self.registry, &self.gazetteer)
            .into_iter()
            .find(|m| m.line.id == self.line_id)
            .map(|m| match m.scope {
                MatchScope::OperatorOnly => SavedLineMatch::Operator,
                _ => SavedLineMatch::Places,
            })
    }
}

/// A search's matcher and the slot it runs on. Work off the async threads has
/// a share of it, so the slot stays taken until that ends, even if the client
/// has left.
pub struct SavedLineSearch {
    matcher: SavedLineMatcher,
    _slot: SearchSlot,
}

impl SavedLineSearch {
    /// Reads the station names and builds the matcher, which takes some 15
    /// milliseconds, off the async threads.
    pub async fn new(app: &App, line: CustomLine, slot: SearchSlot) -> Result<Arc<Self>> {
        // `ds_store::incidents::load_station_gazetteer`'s query, without
        // its building the gazetteer on this thread.
        let names: Vec<(String, String)> = sqlx::query_as("SELECT crs::text, name FROM stations")
            .fetch_all(&app.database)
            .await?;
        let app = Arc::clone(app);
        tokio::task::spawn_blocking(move || {
            let names = StationGazetteer::new(names);
            Arc::new(Self {
                matcher: SavedLineMatcher::new(&app.config.lines, line, names),
                _slot: slot,
            })
        })
        .await
        .context("building a saved line's matcher")
    }

    /// Runs `work` off the async threads.
    async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&SavedLineMatcher) -> T + Send + 'static,
    ) -> Result<T> {
        let search = Arc::clone(self);
        tokio::task::spawn_blocking(move || work(&search.matcher))
            .await
            .context("matching a saved line's incidents")
    }
}

/// The archive's other filters, as [`queries::search_incidents_at`] takes them.
pub struct OtherFilters {
    pub operators: Option<Vec<String>>,
    pub is_planned: Option<bool>,
    pub state: Option<IncidentState>,
    pub priority_min: Option<i32>,
    pub priority_max: Option<i32>,
    pub first_seen_from: Option<chrono::DateTime<chrono::Utc>>,
    pub first_seen_to: Option<chrono::DateTime<chrono::Utc>>,
    pub text: Option<String>,
    pub causes: Option<Vec<&'static str>>,
    pub now: chrono::DateTime<chrono::Utc>,
}

/// The most one request does.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Incidents read at a time.
    pub batch: i64,
    /// Incidents examined.
    pub rows: usize,
    /// Passes of the matcher.
    pub passes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            batch: 1_000,
            rows: 20_000,
            passes: 1_500,
        }
    }
}

/// One page of a saved line's incidents, newest first.
#[derive(Debug)]
pub struct SavedLinePage {
    pub results: Vec<(IncidentSummaryRow, SavedLineMatch)>,
    /// Where to carry on. Also set on a short or empty page, when the
    /// request reached its [`Limits`] before the end of the archive.
    pub next_cursor: Option<IncidentSearchCursor>,
    /// Every match, on the first page, unless it reached its limits.
    pub total: Option<i64>,
    /// The matches found, on a first page that reached its limits.
    pub total_at_least: Option<i64>,
    /// With a cause filter, how many incidents on the line match the other
    /// filters but have no known cause. Counted with `total`; `None` when the
    /// filter asks for those too, as in [`queries::IncidentSearchPage`].
    pub without_cause: Option<i64>,
}

/// The fields of an incident the matcher reads, and the rest left blank
/// (`lines_affected_by`'s docs list them).
#[derive(sqlx::FromRow)]
struct IncidentText {
    incident_id: String,
    summary: String,
    description: String,
    operators: Vec<String>,
    affected_stations: Vec<String>,
}

impl From<IncidentText> for IncidentMessage {
    fn from(text: IncidentText) -> Self {
        Self {
            incident_id: text.incident_id,
            summary: text.summary,
            description: text.description,
            operators: text.operators,
            affected_stations: text.affected_stations,
            priority: 0,
            validity: Vec::new(),
            is_planned: false,
            is_cleared: false,
        }
    }
}

/// What a batch came to: the matches by position in it, and the position of
/// the first incident it had no passes left for.
struct BatchVerdict {
    matches: Vec<(usize, SavedLineMatch)>,
    stopped_at: Option<usize>,
    passes: usize,
}

/// Matches one batch: `candidates` are positions and prechecks, in order.
fn match_batch(
    matcher: &SavedLineMatcher,
    candidates: Vec<(usize, Precheck, IncidentMessage)>,
    max_passes: usize,
    max_matches: usize,
) -> BatchVerdict {
    let mut verdict = BatchVerdict {
        matches: Vec::new(),
        stopped_at: None,
        passes: 0,
    };
    for (position, precheck, incident) in candidates {
        if verdict.matches.len() >= max_matches {
            break;
        }
        if precheck == Precheck::IfNetworkWide
            && !has_network_scope_marker(&incident.summary, &incident.description)
        {
            continue;
        }
        if verdict.passes >= max_passes {
            verdict.stopped_at = Some(position);
            break;
        }
        verdict.passes += 1;
        if let Some(found) = matcher.matches(&incident) {
            verdict.matches.push((position, found));
        }
    }
    verdict
}

fn cursor_of(row: &IncidentSummaryRow) -> IncidentSearchCursor {
    IncidentSearchCursor {
        first_seen_at: row.first_seen_at,
        incident_id: row.incident_id.clone(),
    }
}

/// The page of `limit` incidents on the line after `after`. The first page
/// (no `after`) also counts every match, and with a cause filter the ones it
/// leaves out for having no known cause. Only the matcher can tell which of
/// those are on the line, so that page reads them too.
pub async fn search(
    pool: &PgPool,
    saved_line: &Arc<SavedLineSearch>,
    filters: &OtherFilters,
    after: Option<IncidentSearchCursor>,
    limit: usize,
    limits: Limits,
) -> Result<SavedLinePage> {
    let counting = after.is_none();
    let mut results: Vec<(IncidentSummaryRow, SavedLineMatch)> = Vec::new();
    let mut found: i64 = 0;
    let mut without_cause: i64 = 0;
    let count_without_cause = counting
        && filters
            .causes
            .as_ref()
            .is_some_and(|causes| !causes.contains(&incident_cause::NO_CAUSE));
    let mut causes = filters.causes.clone();
    if count_without_cause {
        causes
            .get_or_insert_default()
            .push(incident_cause::NO_CAUSE);
    }
    let mut examined = 0;
    let mut passes_left = limits.passes;
    let mut cursor = after;
    // Where the request gave up, if it did.
    let mut gave_up_at = None;

    loop {
        let batch = queries::search_incidents_at(
            pool,
            filters.operators.clone(),
            None,
            filters.is_planned,
            filters.state,
            filters.priority_min,
            filters.priority_max,
            filters.first_seen_from,
            filters.first_seen_to,
            filters.text.as_deref(),
            causes.as_deref(),
            cursor.as_ref(),
            limits.batch,
            filters.now,
        )
        .await?;
        let enough = if counting {
            usize::MAX
        } else {
            (limit + 1).saturating_sub(results.len())
        };
        let verdict = judge_batch(pool, saved_line, &batch.results, passes_left, enough).await?;
        passes_left -= verdict.passes;
        examined += batch.results.len();
        if let Some(position) = verdict.stopped_at {
            // Never at the first of all: a request has at least one pass.
            gave_up_at = match position.checked_sub(1) {
                Some(last) => batch.results.get(last).map(cursor_of),
                None => cursor.clone(),
            };
        }
        let mut rows: Vec<Option<IncidentSummaryRow>> =
            batch.results.into_iter().map(Some).collect();
        for (position, why) in verdict.matches {
            let Some(row) = rows[position].take() else {
                continue;
            };
            if count_without_cause
                && incident_cause::served(row.extracted_category.as_deref()).is_none()
            {
                without_cause += 1;
                continue;
            }
            found += 1;
            if results.len() <= limit {
                results.push((row, why));
            }
        }
        if gave_up_at.is_some() || (!counting && results.len() > limit) {
            break;
        }
        cursor = batch.next_cursor;
        if cursor.is_none() {
            break;
        }
        if examined >= limits.rows {
            gave_up_at = cursor;
            break;
        }
    }

    let more = results.len() > limit;
    results.truncate(limit);
    let complete = gave_up_at.is_none();
    Ok(SavedLinePage {
        next_cursor: if more {
            results.last().map(|(row, _)| cursor_of(row))
        } else {
            gave_up_at
        },
        results,
        total: (counting && complete).then_some(found),
        total_at_least: (counting && !complete).then_some(found),
        without_cause: (count_without_cause && complete).then_some(without_cause),
    })
}

/// Prechecks `rows`, reads the descriptions of those left and matches them.
async fn judge_batch(
    pool: &PgPool,
    saved_line: &Arc<SavedLineSearch>,
    rows: &[IncidentSummaryRow],
    max_passes: usize,
    max_matches: usize,
) -> Result<BatchVerdict> {
    let light: Vec<(String, String, Vec<String>, Vec<String>)> = rows
        .iter()
        .map(|row| {
            (
                row.incident_id.clone(),
                row.summary.clone(),
                row.operators.clone(),
                row.affected_stations.clone(),
            )
        })
        .collect();
    let left: Vec<(usize, Precheck, String)> = saved_line
        .run(move |matcher| {
            light
                .into_iter()
                .enumerate()
                .filter_map(|(position, (id, summary, operators, stations))| {
                    let precheck = matcher.precheck(&summary, &operators, &stations);
                    (precheck != Precheck::No).then_some((position, precheck, id))
                })
                .collect()
        })
        .await?;

    let ids: Vec<&str> = left.iter().map(|(_, _, id)| id.as_str()).collect();
    let texts: Vec<IncidentText> = sqlx::query_as(
        "SELECT incident_id, summary, description, operators, affected_stations \
         FROM incidents WHERE incident_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let mut texts: HashMap<String, IncidentText> = texts
        .into_iter()
        .map(|text| (text.incident_id.clone(), text))
        .collect();
    let candidates: Vec<(usize, Precheck, IncidentMessage)> = left
        .into_iter()
        .filter_map(|(position, precheck, id)| {
            Some((position, precheck, texts.remove(&id)?.into()))
        })
        .collect();
    saved_line
        .run(move |matcher| match_batch(matcher, candidates, max_passes, max_matches))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(operators: &[&str], stations: &[&str]) -> CustomLine {
        CustomLine {
            id: "custom-commute".to_string(),
            name: "Commute".to_string(),
            operators: operators.iter().map(ToString::to_string).collect(),
            stations: stations.iter().map(ToString::to_string).collect(),
            headcode_prefixes: vec![],
            destination_crs_filter: vec![],
        }
    }

    /// Station names by code, from the catalogue's reference list.
    fn names() -> HashMap<String, String> {
        ds_lines::reference_data::CRS_TIPLOC_CSV
            .lines()
            .skip(1)
            .filter_map(|row| {
                let mut fields = row.splitn(3, ',');
                let crs = fields.next()?;
                let name = fields.nth(1)?;
                Some((crs.to_string(), name.trim_matches('"').to_string()))
            })
            .collect()
    }

    fn matcher(line: CustomLine) -> SavedLineMatcher {
        let catalogue = ds_lines::embedded().expect("the embedded catalogue parses");
        SavedLineMatcher::new(&catalogue, line, StationGazetteer::new(names()))
    }

    #[tokio::test]
    async fn a_person_has_one_slot_and_leaves_the_others() {
        const SOON: Duration = Duration::from_millis(20);
        let slots = SearchSlots::new(2);
        let first = slots.take("a", SOON).await.expect("a free slot");
        assert!(slots.take("a", SOON).await.is_none(), "one a person");
        let other = slots.take("b", SOON).await.expect("somebody else's");
        assert!(slots.take("c", SOON).await.is_none(), "two in all");
        // Refused, they keep nothing.
        drop(other);
        let other = slots.take("c", SOON).await.expect("the slot b left");
        // One that waits gets the slot when it is free.
        let (waited, ()) = tokio::join!(slots.take("a", SLOT_WAIT), async {
            tokio::time::sleep(SOON).await;
            drop(first);
        });
        assert!(waited.is_some());
        drop((waited, other));
        assert_eq!(slots.all.available_permits(), 2);
        // Nobody is remembered once they have finished.
        let _last = slots.take("d", SOON).await.expect("a free slot");
        assert_eq!(slots.people.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_slot_stays_taken_until_the_work_of_a_client_that_left_ends() {
        const SOON: Duration = Duration::from_millis(20);
        let slots = SearchSlots::new(1);
        let search = Arc::new(SavedLineSearch {
            matcher: matcher(saved(&["SW"], &["WAT", "WOK"])),
            _slot: slots.take("a", SOON).await.expect("a free slot"),
        });
        let (starts, started) = tokio::sync::oneshot::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let request = tokio::spawn(async move {
            search
                .run(move |_| {
                    starts.send(()).expect("the test waits");
                    finished.recv().expect("the test finishes it");
                })
                .await
        });
        started.await.expect("the work starts");
        // The client leaves: its request is dropped, but not the work.
        request.abort();
        assert!(request.await.expect_err("dropped").is_cancelled());
        assert!(slots.take("a", SOON).await.is_none());
        assert!(slots.take("b", SOON).await.is_none());

        finish.send(()).expect("the work is still running");
        assert!(slots.take("b", SLOT_WAIT).await.is_some());
    }

    fn incident(summary: &str, description: &str, operators: &[&str]) -> IncidentMessage {
        IncidentText {
            incident_id: "I".to_string(),
            summary: summary.to_string(),
            description: description.to_string(),
            operators: operators.iter().map(ToString::to_string).collect(),
            affected_stations: vec![],
        }
        .into()
    }

    /// The whole path for one incident: precheck, then the matcher.
    fn verdict(matcher: &SavedLineMatcher, incident: IncidentMessage) -> Option<SavedLineMatch> {
        let precheck = matcher.precheck(
            &incident.summary,
            &incident.operators,
            &incident.affected_stations,
        );
        if precheck == Precheck::No {
            return None;
        }
        match_batch(matcher, vec![(0, precheck, incident)], 1, 1)
            .matches
            .first()
            .map(|(_, why)| *why)
    }

    #[test]
    fn an_incident_is_on_the_line_by_its_places_not_just_its_operator() {
        let line = matcher(saved(&["SW"], &["WAT", "CLJ", "WOK", "GLD"]));
        let on = |summary, operators: &[&str]| verdict(&line, incident(summary, "", operators));

        assert_eq!(
            on("Disruption between Woking and Guildford", &["SW"]),
            Some(SavedLineMatch::Places)
        );
        // The same operator, nowhere near.
        assert_eq!(
            on("Disruption between Exeter Central and Honiton", &["SW"]),
            None
        );
        // Another operator, on the line's own stretch.
        assert_eq!(
            on("Disruption between Woking and Guildford", &["XC"]),
            Some(SavedLineMatch::Places)
        );
        // Another operator's own business.
        assert_eq!(on("Disruption to some services", &["GR"]), None);
    }

    #[test]
    fn an_incident_that_cannot_be_placed_is_kept_and_says_why() {
        let line = matcher(saved(&["SW"], &["WAT", "CLJ", "WOK", "GLD"]));
        assert_eq!(
            verdict(&line, incident("Disruption to some services", "", &["SW"])),
            Some(SavedLineMatch::Operator)
        );
        // Named places elsewhere, but the description makes it everyone's.
        assert_eq!(
            verdict(
                &line,
                incident(
                    "No trains at Honiton",
                    "<p>This is because of industrial action.</p>",
                    &["SW"]
                )
            ),
            Some(SavedLineMatch::Operator)
        );
    }

    /// The precheck may only rule out what the matcher would.
    #[test]
    fn precheck_never_rules_out_a_match() {
        // A fixed xorshift, so a failure repeats.
        let mut state: u64 = 0x1253;
        let mut pick = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % n as u64).expect("below n")
        };
        let names = names();
        let catalogue = ds_lines::embedded().expect("the embedded catalogue parses");
        let vetoes: Vec<&String> = catalogue
            .iter()
            .flat_map(|line| &line.excluded_keywords)
            .collect();
        let mut off = 0;
        let mut on = 0;
        for saved_line in [
            saved(&["SW"], &["WAT", "CLJ", "WOK", "GLD"]),
            saved(&["LM", "XC"], &["BHM", "WVH", "COV", "MKC"]),
            saved(&[], &["LDS", "YRK", "DHM"]),
            // Where lines' names veto each other.
            saved(&["HX", "GW"], &["PAD", "HXX", "SLO", "RDG"]),
        ] {
            let matcher = matcher(saved_line);
            let line = &matcher.lines[&matcher.line_id];
            for _ in 0..250 {
                let route = &catalogue[pick(catalogue.len())];
                let mut place = || {
                    let stations = if pick(3) == 0 {
                        &line.stations
                    } else {
                        &route.stations
                    };
                    let crs = &stations[pick(stations.len())].crs;
                    names.get(crs).cloned().unwrap_or_default()
                };
                let (a, b) = (place(), place());
                let affected_stations: Vec<String> = match pick(12) {
                    0 => vec![line.stations[0].crs.clone()],
                    1 => vec![route.stations[0].crs.clone(), "???".to_string()],
                    _ => vec![],
                };
                let mut summary = match pick(8) {
                    0 => "Disruption to some services".to_string(),
                    1 => format!("Delays at {a}"),
                    2 => format!("{} trains delayed at {a}", route.name),
                    3 => format!("Reduced timetable between {a} and London"),
                    _ => format!("Disruption between {a} and {b}"),
                };
                // Words that take a line out of the matcher's reckoning.
                if pick(4) == 0 {
                    let veto = vetoes[pick(vetoes.len())];
                    let veto = if pick(2) == 0 {
                        veto.to_uppercase()
                    } else {
                        veto.clone()
                    };
                    summary = format!("{summary} and on {veto} trains");
                }
                let description = match pick(4) {
                    0 => format!("<p>A fault at {b}.</p><p>Change at Reading.</p>"),
                    1 => "<p>Industrial action affects every route.</p>".to_string(),
                    _ => String::new(),
                };
                // None, several, unknown ones, aliases and stray spaces.
                let operators: Vec<String> = (0..[0, 1, 1, 1, 2, 3][pick(6)])
                    .map(|_| {
                        let code = match pick(8) {
                            0 => "ZN",
                            1 => "LN",
                            2 => "",
                            3 | 4 => line.operators.first().map_or("GR", String::as_str),
                            _ => route.operators.first().map_or("??", String::as_str),
                        };
                        match pick(5) {
                            0 => format!(" {code} "),
                            1 => code.to_lowercase(),
                            _ => code.to_string(),
                        }
                    })
                    .collect();
                let codes: Vec<&str> = operators.iter().map(String::as_str).collect();
                let incident = IncidentMessage {
                    affected_stations: affected_stations.clone(),
                    ..incident(&summary, &description, &codes)
                };
                let truth = matcher.matches(&incident);
                let answer = verdict(&matcher, incident);
                assert_eq!(
                    answer, truth,
                    "{operators:?} {affected_stations:?}: {summary} / {description}"
                );
                off += usize::from(truth.is_none());
                on += usize::from(truth.is_some());
            }
        }
        assert!(on > 40 && off > 40, "{on} on, {off} off");
    }

    #[test]
    fn a_batch_stops_at_its_last_pass_and_says_where() {
        let line = matcher(saved(&["SW"], &["WAT", "WOK"]));
        let on_line = || incident("Delays at Woking", "", &["SW"]);
        let verdict = match_batch(
            &line,
            vec![
                (3, Precheck::Ask, on_line()),
                (5, Precheck::Ask, on_line()),
                (9, Precheck::Ask, on_line()),
            ],
            2,
            usize::MAX,
        );
        assert_eq!(verdict.matches.len(), 2);
        assert_eq!(verdict.stopped_at, Some(9));
    }
}
