//! Journey-search algorithms over a `schedule_query::Connection` array and
//! `schedule_query::InterchangeData` -- Connection Scan (`csa`, Phase 3)
//! and RAPTOR (`raptor`, Phase 4), plus the differential test asserting
//! they agree; arrive-by (`reverse`), waypoints (`staged`), avoid lists
//! (`restrictions`), pass-through vias (`via`), diverse journey options
//! (`options`), the next few departures (`departures`), searches that skip the
//! trains they have no use for (`trim`) and
//! virtual access stops for ends with no train of their own (`access`). See
//! docs/superpowers/specs/2026-09-22-dynamic-trip-planning-design.md §1.

pub mod access;
pub mod csa;
mod dense;
pub mod departures;
pub mod direct;
pub mod links;
pub mod options;
pub mod overlay;
pub mod raptor;
pub mod restrictions;
pub mod reverse;
pub mod staged;
pub mod trim;
pub mod via;

pub use access::{AccessEnd, AccessLink, with_access};
pub use csa::{
    Journey, JourneyLeg, ScanOptions, TrainLeg, TransferLeg, scan_connections,
    scan_connections_restricted, scan_connections_with_overlay,
};
pub use departures::{Candidate, Departures, DeparturesOptions, WalkHolds, Within, departures};
pub use direct::{DirectBound, DirectOptions, direct_journeys};
pub use links::{BeatsWalk, BeatsWalkOptions};
pub use options::{
    Alternative, AlternativeKind, Choice, CompareOptions, DiversifyOptions, OptionJourney, compare,
    diversify,
};
pub use overlay::ConnectionOverlay;
pub use raptor::{
    RaptorJourney, RaptorOptions, raptor_search, raptor_search_restricted, raptor_search_waiting,
    raptor_search_with_overlay,
};
pub use restrictions::{OperatorMode, OperatorRule, OperatorScope, PassLeg, Restrictions};
pub use reverse::{
    ArriveByOptions, latest_departure, latest_departures_by_trips, latest_departures_by_trips_from,
    raptor_arrive_by, raptor_arrive_by_from_latest, raptor_arrive_by_waiting,
    scan_connections_arrive_by, staged_arrive_by, staged_raptor_arrive_by_from_latest,
    staged_raptor_arrive_by_waiting,
};
pub use staged::{
    JourneyPart, StagedJourney, StagedOptions, raptor_staged, raptor_staged_waiting, scan_staged,
};
pub use via::{PassSpan, ViaHow, ViaLeg, Vias};
