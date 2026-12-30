//! What caused an incident, as the incident routes serve and filter it.
//!
//! The enricher reads the cause the operator's text states and stores it in
//! `incidents.extracted_category` (ds-workers' docs/enricher-causes.md).
//! `other` there, nothing stored, and any value this api doesn't know all
//! mean the cause isn't known: they are served as `null`, never guessed at,
//! and found with `cause=none`.
//!
//! `person_hit_by_train` is served, filtered and counted as
//! `emergency_services_incident`. The operator's text says what happened;
//! a label and a list of such incidents would add only distress. The finer
//! value stays in the database and never leaves this api.

/// The causes served, as `ts_values::IncidentCause` spells them: the
/// enricher's `category::CATEGORIES` without `other` and [`FOLDED`]'s.
pub const CAUSES: [&str; 20] = [
    "signal_failure",
    "points_failure",
    "track_fault",
    "power_supply_failure",
    "level_crossing_failure",
    "train_fault",
    "engineering_works",
    "bridge_strike",
    "landslip",
    "flooding",
    "severe_weather",
    "obstruction_on_line",
    "animal_on_line",
    "trespass",
    "fire",
    "emergency_services_incident",
    "vandalism",
    "industrial_action",
    "staff_shortage",
    "operational_incident",
];

/// A stored cause that isn't served, and the one served in its place.
const FOLDED: (&str, &str) = ("person_hit_by_train", "emergency_services_incident");

/// The filter value for incidents whose cause isn't known.
pub const NO_CAUSE: &str = "none";

/// The stored value as served: `None` when the cause isn't known.
pub fn served(stored: Option<&str>) -> Option<&'static str> {
    if stored == Some(FOLDED.0) {
        return Some(FOLDED.1);
    }
    named(stored?)
}

/// The served cause with this name.
fn named(name: &str) -> Option<&'static str> {
    CAUSES.into_iter().find(|cause| *cause == name)
}

/// A `cause` filter named something that isn't a cause.
#[derive(Debug, PartialEq, Eq)]
pub struct UnknownCause;

/// Parses a comma-separated `cause` filter, each cause once. Blank is no
/// filter.
pub fn parse_filter(raw: Option<&str>) -> Result<Option<Vec<&'static str>>, UnknownCause> {
    let mut causes = Vec::new();
    for value in raw
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let cause = if value == NO_CAUSE {
            NO_CAUSE
        } else {
            named(value).ok_or(UnknownCause)?
        };
        if !causes.contains(&cause) {
            causes.push(cause);
        }
    }
    Ok((!causes.is_empty()).then_some(causes))
}

/// SQL for an incident's cause as the filter names it: one of [`CAUSES`],
/// or [`NO_CAUSE`].
pub fn cause_sql() -> String {
    let known = CAUSES.map(|cause| format!("'{cause}'")).join(", ");
    format!(
        "CASE WHEN extracted_category = '{}' THEN '{}' \
              WHEN extracted_category IN ({known}) THEN extracted_category \
              ELSE '{NO_CAUSE}' END",
        FOLDED.0, FOLDED.1,
    )
}

/// SQL that counts the incidents matching `filters` and the causes in `$11`
/// (`NULL` for any), and those matching `filters` with no known cause.
pub fn count_sql(filters: &str) -> String {
    let cause = cause_sql();
    format!(
        "SELECT count(*) FILTER (WHERE $11::text[] IS NULL OR {cause} = ANY($11)), \
                count(*) FILTER (WHERE {cause} = '{NO_CAUSE}') \
         FROM incidents WHERE {filters}"
    )
}

#[cfg(test)]
mod tests {
    use ts_rs::TS as _;

    use super::*;

    #[test]
    fn an_unknown_cause_is_served_as_none() {
        assert_eq!(served(Some("signal_failure")), Some("signal_failure"));
        for stored in [None, Some("other"), Some("none"), Some("Signalling Fault")] {
            assert_eq!(served(stored), None, "{stored:?}");
        }
    }

    #[test]
    fn the_filter_takes_a_list_and_rejects_a_typo() {
        assert_eq!(parse_filter(None), Ok(None));
        assert_eq!(parse_filter(Some(" , ")), Ok(None));
        assert_eq!(
            parse_filter(Some("signal_failure, none")),
            Ok(Some(vec!["signal_failure", "none"]))
        );
        for typo in ["other", "signal-failure", "person_hit_by_train"] {
            assert_eq!(parse_filter(Some(typo)), Err(UnknownCause));
        }
        assert_eq!(
            parse_filter(Some(&"fire,none,".repeat(2000))),
            Ok(Some(vec!["fire", "none"])),
            "each cause once"
        );
    }

    #[test]
    fn a_person_hit_by_a_train_is_served_as_an_emergency_services_incident() {
        assert_eq!(
            served(Some("person_hit_by_train")),
            Some("emergency_services_incident")
        );
        assert!(!CAUSES.contains(&"person_hit_by_train"));
    }

    /// The generated TypeScript union lists exactly the causes served.
    #[test]
    fn the_type_lists_every_cause() {
        let decl = crate::ts_values::IncidentCause::inline(&ts_rs::Config::default());
        let listed: Vec<&str> = decl.split(" | ").map(|v| v.trim_matches('"')).collect();
        assert_eq!(listed, CAUSES);
    }
}
