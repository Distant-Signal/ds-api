//! Arrive-by: the LATEST departure from any of a set of origin TIPLOCs that
//! still reaches any of a set of destination TIPLOCs by a deadline, and the
//! journeys that achieve it.
//!
//! A backward Connection Scan: the day's connections (departing no later
//! than the deadline) are walked in reverse order, keeping for every stop
//! the latest time a traveller can be standing there, just arrived, and
//! still make the deadline. Every interchange rule is the exact mirror of
//! `csa.rs`'s forward one, so the two agree:
//!
//! - a fresh boarding at a non-origin stop costs that stop's
//!   `minimum_change_time` (a `NoInterchange` sentinel forbids it), and an
//!   arrival at any same-CRS sibling can use it, charged at the boarding
//!   stop's own figure;
//! - the origin needs no change time;
//! - staying aboard the same UID is free;
//! - fixed links (walk, tube, ...) are relaxed backwards, using the same
//!   `fixed_links_from` choice (shortest valid link per destination at the
//!   walk's own start time) the forward search makes;
//! - [`crate::restrictions`] apply exactly as they do going forward;
//! - waypoints and pass-through vias use [`crate::staged`]'s (stage, via
//!   progress) states, mirrored: a label at a state is "may be here at this
//!   state and still finish", and a LESSER state (fewer waypoints and vias
//!   behind it) dominates.
//!
//! The backward scan yields only the departure time. The journey itself is
//! then produced by the ordinary FORWARD search from that time (over the
//! connections departing by the deadline), so an arrive-by itinerary is
//! built by the same code, with the same legs, as a depart-after one,
//! ranking the journeys arriving by the deadline fewest changes first, then
//! earliest arrival (`csa::Goal::FewestChangesBy`, 2026-10-26). If
//! the forward search ever disagreed (it should not; the unit tests below
//! check it against a brute-force search), [`scan_connections_arrive_by`]
//! falls back to Skye's `train-mcp` approach (`src/tools/plan-journey.ts`,
//! `latestDepartureFor`): a binary search over departure times using the
//! forward search as the probe, which is correct because earliest arrival
//! never decreases as the departure time increases.
//!
//! [`latest_departures_by_trips`] is the round-based (RAPTOR-shaped)
//! version: round *k* answers "latest departure using at most *k* trains",
//! which is what `results=options` needs to offer one itinerary per change
//! count.
//!
//! See docs/superpowers/specs/2026-09-29-trips-plan-arrive-by-avoid-design.md.

use std::cell::RefCell;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::rc::Rc;

use chrono::NaiveDate;
use schedule_query::{
    Connection, FixedLink, InterchangeData, LinkWindow, StopCode, TripCode, fixed_links_between,
    normalize_tiploc, sibling_tiplocs, station_links_from, station_member_crs,
};

use crate::csa::{Goal, Journey, ScanOptions, scan};
use crate::dense::{FxMap, FxSet, ModalBuffer};
use crate::link_times::{link_times, turns};
use crate::options::Direction;
use crate::overlay::ConnectionOverlay;
use crate::raptor::{RaptorJourney, RaptorOptions, raptor_search_restricted};
use crate::restrictions::{self, Restrictions};
use crate::staged::{
    Grid, StagedJourney, StagedOptions, advance, advance_at, raptor_staged, scan_staged,
};
use crate::via::Vias;

pub struct ArriveByOptions<'a> {
    /// Sorted as `build_connections` returns it (same contract as
    /// `ScanOptions::connections`).
    pub connections: &'a [Connection],
    pub interchange: &'a InterchangeData,
    pub from_tiplocs: &'a [String],
    /// Waypoints to call at in order, each as every TIPLOC it covers (see
    /// [`crate::staged`]); empty for a direct search. The Journey-returning
    /// functions ([`scan_connections_arrive_by`], [`raptor_arrive_by`])
    /// need it empty (and `vias` `None`); the `staged_*` ones take any.
    pub waypoints: &'a [Vec<String>],
    pub to_tiplocs: &'a [String],
    /// Pass-through vias, in order (`None`: none). See [`crate::via`].
    pub vias: Option<&'a Vias>,
    /// Latest acceptable arrival, minutes from service-day midnight.
    pub arrive_by_min: u32,
    pub date: NaiveDate,
}

/// The per-stop labels of one backward pass (or one round), per state
/// (see [`crate::staged`]: stage `s` = the first `s` waypoints called at,
/// progress `v` = the first `v` vias passed).
#[derive(Clone)]
struct Labels {
    /// Per stop (by normalized code, DS-225), `(state, latest)`: the latest
    /// time a traveller may have ARRIVED there (by train or walk), at that
    /// state, and still reach the destination by the deadline. At most one
    /// entry per state.
    latest_arrival: FxMap<StopCode, Vec<(usize, u32)>>,
    /// Latest departure from the origin found so far.
    origin_departure: Option<u32>,
    touched: bool,
}

impl Labels {
    fn new() -> Self {
        Self {
            latest_arrival: FxMap::default(),
            origin_departure: None,
            touched: false,
        }
    }

    fn offer_origin(&mut self, departure: u32) {
        if self.origin_departure.is_none_or(|best| departure > best) {
            self.origin_departure = Some(departure);
            self.touched = true;
        }
    }
}

struct Reverse<'a> {
    interchange: &'a InterchangeData,
    restrictions: Option<&'a Restrictions>,
    vias: Option<&'a Vias>,
    grid: Grid,
    date: NaiveDate,
    /// The origin's TIPLOCs, by normalized code.
    origin: FxSet<StopCode>,
    /// `targets[s]`: waypoint `s`'s TIPLOCs (what `staged::change_minutes`
    /// reads), and the same by normalized code.
    targets: Vec<HashSet<String>>,
    target_codes: Vec<FxSet<StopCode>>,
    /// The destination's TIPLOCs, by normalized code: arriving there by bus
    /// or ferry is no change, so it owes no buffer.
    destinations: FxSet<StopCode>,
    /// to-CRS -> every CRS with at least one fixed link into it.
    links_into: HashMap<&'a str, Vec<&'a str>>,
    /// Per stop, the links into it, read on first use (see
    /// [`Reverse::links_back`]).
    links_back: RefCell<FxMap<StopCode, Rc<[LinkBack<'a>]>>>,
    modal: ModalBuffer,
    /// Whether to take a link as it closes when it has by the time it is
    /// needed ([`LinkBack::closings`]).
    before_closing: bool,
}

/// The fixed links into a stop's CRS from one other CRS: every one the
/// restrictions allow (in `fixed_links_between`'s order), their distinct
/// strictly positive minutes ascending, and the other CRS's stops.
struct LinkBack<'a> {
    links: Vec<&'a FixedLink>,
    minutes: Vec<u32>,
    /// The last minutes each can be started at, with its minutes. Empty
    /// unless [`Reverse::before_closing`].
    closings: Vec<(u32, u32)>,
    from: Vec<StopCode>,
}

/// `tiploc`'s normalized code.
fn code(tiploc: &str) -> StopCode {
    StopCode::new(normalize_tiploc(tiploc))
}

impl<'a> Reverse<'a> {
    fn new(options: &ArriveByOptions<'a>, restrictions: Option<&'a Restrictions>) -> Self {
        let interchange: &'a InterchangeData = options.interchange;
        let mut links_into: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
        // A station group's links are one set (`station_links_from`, as the
        // forward searches read them), keyed by the group's public CRS:
        // once per group, however many members have links of their own.
        let mut grouped: HashSet<&'a str> = HashSet::new();
        for (from_crs, links) in &interchange.fixed_links_from_crs {
            if let Some(station) = interchange.station_of_crs.get(from_crs) {
                if grouped.insert(station.as_str()) {
                    for link in station_links_from(interchange, station) {
                        let sources = links_into.entry(link.to_crs.as_str()).or_default();
                        if !sources.contains(&station.as_str()) {
                            sources.push(station.as_str());
                        }
                    }
                }
                continue;
            }
            for link in links {
                let sources = links_into.entry(link.to_crs.as_str()).or_default();
                if !sources.contains(&from_crs.as_str()) {
                    sources.push(from_crs.as_str());
                }
            }
        }
        let set = |tiplocs: &[String]| -> HashSet<String> {
            tiplocs
                .iter()
                .map(|t| normalize_tiploc(t).to_string())
                .collect()
        };
        let codes =
            |tiplocs: &[String]| -> FxSet<StopCode> { tiplocs.iter().map(|t| code(t)).collect() };
        Self {
            interchange: options.interchange,
            restrictions,
            vias: options.vias,
            grid: Grid::new(options.waypoints.len(), options.vias),
            date: options.date,
            origin: codes(options.from_tiplocs),
            targets: options.waypoints.iter().map(|w| set(w)).collect(),
            target_codes: options.waypoints.iter().map(|w| codes(w)).collect(),
            destinations: codes(options.to_tiplocs),
            links_into,
            links_back: RefCell::default(),
            modal: ModalBuffer::new(&options.interchange.modal_change),
            before_closing: false,
        }
    }

    /// Round 0: standing at the destination (last state) by the deadline,
    /// and every stop a walk from which reaches it in time.
    fn initial_labels(&self, options: &ArriveByOptions<'_>) -> Labels {
        let mut labels = Labels::new();
        for tiploc in options.to_tiplocs {
            self.set_arrival(
                &mut labels,
                self.grid.last(),
                code(tiploc),
                options.arrive_by_min,
            );
        }
        labels
    }

    /// Mirror of `staged::Forward::relax`: `tiploc` may be arrived at, at
    /// `state`, as late as `time`. Propagates backwards over every fixed
    /// link into it, and -- at a waypoint or via -- to the state before it
    /// (being there at stage `s + 1` is being there at stage `s`, then
    /// calling; likewise for a via's progress).
    ///
    /// The propagation runs latest-first (a max-heap on time), so each stop
    /// is expanded once per call however many links lead back to it. A
    /// depth-first walk re-expanded a stop every time a later arrival
    /// reached it by another route, and with every fixed link usable both
    /// ways (`schedule_query::index_fixed_links_both_ways`) London's links
    /// form one dense component in which that multiplied the work many
    /// times over.
    #[expect(
        clippy::cast_sign_loss,
        reason = "fixed-link minutes are small and strictly positive (see relax_in_round)"
    )]
    fn set_arrival(&self, labels: &mut Labels, state: usize, stop: StopCode, time: u32) {
        if !self.record_arrival(labels, state, stop, time) {
            return;
        }
        // `StopCode` orders by its text, so ties pop as they did when this
        // queue held the TIPLOC strings themselves.
        let mut queue: BinaryHeap<(u32, usize, StopCode)> = BinaryHeap::new();
        queue.push((time, state, stop));
        while let Some((time, state, stop)) = queue.pop() {
            let tiploc = stop.as_str();
            // Superseded: a later arrival for this state was recorded (and
            // expanded) after this entry was queued.
            let current = labels
                .latest_arrival
                .get(&stop)
                .and_then(|found| found.iter().find(|(known, _)| *known == state))
                .map(|&(_, latest)| latest);
            if current != Some(time) {
                continue;
            }
            let mut push = |labels: &mut Labels, state: usize, stop: StopCode, time: u32| {
                if self.record_arrival(labels, state, stop, time) {
                    queue.push((time, state, stop));
                }
            };
            let grid = self.grid;
            let (at_stage, progress) = (grid.stage(state), grid.progress(state));
            if at_stage > 0 && self.target_codes[at_stage - 1].contains(&stop) {
                push(labels, grid.state(at_stage - 1, progress), stop, time);
            }
            // Arriving here with the via before `progress` still to pass
            // passes it on arrival.
            if progress > 0 && advance_at(self.vias, progress - 1, tiploc) >= progress {
                push(labels, grid.state(at_stage, progress - 1), stop, time);
            }

            for back in self.links_back(stop).iter() {
                let just_in_time = back
                    .minutes
                    .iter()
                    .filter_map(|&walk| time.checked_sub(walk));
                let closing = back
                    .closings
                    .iter()
                    .filter(|&&(last, walk)| last + walk < time)
                    .map(|&(last, _)| last);
                for start in just_in_time.chain(closing) {
                    // The forward search takes the shortest link valid at
                    // the walk's start time (`fixed_link_between_where`:
                    // the first in lookup order); accept `start` only if
                    // that link arrives in time.
                    let window = LinkWindow::new(self.date, start);
                    let fits = back
                        .links
                        .iter()
                        .filter(|link| window.applies(link))
                        .min_by(|a, b| (a.minutes, &a.mode).cmp(&(b.minutes, &b.mode)))
                        .is_some_and(|link| start + link.minutes.max(0) as u32 <= time);
                    if !fits {
                        continue;
                    }
                    for &from in &back.from {
                        if state == 0 && self.origin.contains(&from) {
                            labels.offer_origin(start);
                        } else {
                            push(labels, state, from, start);
                        }
                    }
                }
            }
        }
    }

    /// The fixed links into `stop`'s CRS, by the CRS they leave from (see
    /// [`LinkBack`]): read once per search (DS-225).
    fn links_back(&self, stop: StopCode) -> Rc<[LinkBack<'a>]> {
        if let Some(cached) = self.links_back.borrow().get(&stop) {
            return Rc::clone(cached);
        }
        let interchange: &'a InterchangeData = self.interchange;
        let mut backs: Vec<LinkBack<'a>> = Vec::new();
        if let Some(own_crs) = interchange.tiploc_to_crs.get(stop.as_str()) {
            // The CRSs a link can land on this stop through: its own and,
            // in a station group, the group's public CRS (whose TIPLOCs
            // include every member's; see `crs_to_tiplocs`).
            let mut landing: Vec<&'a str> = vec![own_crs.as_str()];
            if let Some(station) = interchange.station_of_crs.get(own_crs.as_str())
                && station != own_crs
            {
                landing.push(station.as_str());
            }
            for crs in landing {
                self.links_back_into(crs, &mut backs);
            }
        }
        let backs: Rc<[LinkBack<'a>]> = backs.into();
        self.links_back.borrow_mut().insert(stop, Rc::clone(&backs));
        backs
    }

    /// The [`LinkBack`]s into `crs`, appended to `backs`.
    #[expect(
        clippy::cast_sign_loss,
        reason = "only links of strictly positive minutes are listed"
    )]
    fn links_back_into(&self, crs: &'a str, backs: &mut Vec<LinkBack<'a>>) {
        let interchange: &'a InterchangeData = self.interchange;
        if let Some(sources) = self.links_into.get(crs) {
            for &from_crs in sources {
                let links: Vec<&'a FixedLink> = if interchange.station_of_crs.contains_key(from_crs)
                {
                    // Exact destination, the whole group's links (the same
                    // set `fixed_link_between_where` reads going forward).
                    station_links_from(interchange, from_crs)
                        .into_iter()
                        .filter(|link| link.to_crs == crs)
                        .filter(|link| restrictions::allows_link(self.restrictions, link))
                        .collect()
                } else {
                    fixed_links_between(interchange, from_crs, crs)
                        .filter(|link| restrictions::allows_link(self.restrictions, link))
                        .collect()
                };
                let mut minutes: Vec<u32> = links
                    .iter()
                    .filter(|link| link.minutes > 0)
                    .map(|link| link.minutes as u32)
                    .collect();
                minutes.sort_unstable();
                minutes.dedup();
                let closings = if self.before_closing {
                    links
                        .iter()
                        .filter(|link| link.minutes > 0)
                        .flat_map(|link| {
                            turns(link, self.date, Direction::ArriveBy)
                                .into_iter()
                                .map(|last| (last, link.minutes as u32))
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                // Every stop of the source station: in a group, every
                // member's (a link leaves the whole station).
                let mut from: Vec<StopCode> = Vec::new();
                for member in station_member_crs(interchange, from_crs) {
                    for tiploc in interchange.crs_to_tiplocs.get(member).into_iter().flatten() {
                        let stop = code(tiploc);
                        if !from.contains(&stop) {
                            from.push(stop);
                        }
                    }
                }
                backs.push(LinkBack {
                    links,
                    minutes,
                    closings,
                    from,
                });
            }
        }
    }

    /// Records that `tiploc` may be arrived at, at `state`, as late as
    /// `time`, unless that is dominated. Returns whether it was recorded
    /// (and so needs propagating).
    fn record_arrival(&self, labels: &mut Labels, state: usize, stop: StopCode, time: u32) -> bool {
        if !restrictions::allows_interchange(self.restrictions, stop.as_str()) {
            return false;
        }
        let grid = self.grid;
        if let Some(existing) = labels.latest_arrival.get_mut(&stop) {
            // Dominated: a plan from here that still has to pass MORE of the
            // waypoints and vias works at least this late, and serves this
            // state too.
            if existing
                .iter()
                .any(|&(known_state, known)| known >= time && grid.covers(state, known_state))
            {
                return false;
            }
            match existing.iter_mut().find(|(known, _)| *known == state) {
                Some(entry) => entry.1 = time,
                None => existing.push((state, time)),
            }
        } else {
            labels.latest_arrival.insert(stop, vec![(state, time)]);
        }
        labels.touched = true;
        true
    }

    /// The mirror of the forward searches' bus and ferry buffer on the
    /// alighting side: owed when leaving `uid` at `to` in `stage` with via
    /// progress `progress`, unless this is the arrival. As going forward,
    /// none at the destination once every via is passed (reached before
    /// the last via, it is a change like any other), nor at the waypoint
    /// the stage calls at (the forward searches advance through it without
    /// a change label).
    fn alighting_extra(&self, stage: usize, progress: usize, to: StopCode, uid: TripCode) -> u32 {
        let extra = self.modal.extra_for(uid);
        if extra == 0 {
            return 0;
        }
        let arriving = if stage == self.targets.len() {
            self.destinations.contains(&to)
                && advance_at(self.vias, progress, to.as_str()) == self.via_count()
        } else {
            self.target_codes[stage].contains(&to)
        };
        if arriving { 0 } else { extra }
    }

    /// One backward sweep over `connections` (descending order). `previous`
    /// is the round whose labels decide where alighting works (`None` for
    /// the single-pass CSA mirror, which reads and writes `current`).
    fn sweep(&self, connections: &[&Connection], previous: Option<&Labels>, current: &mut Labels) {
        let grid = self.grid;
        let vias = self.via_count();
        // Per UID, the states at which a traveller aboard (from its later
        // connections) can stay on and still make it.
        let mut aboard_ok: FxMap<TripCode, Vec<usize>> = FxMap::default();
        // `after[v]`: the via progress after riding this connection from `v`.
        let mut after: Vec<usize> = Vec::with_capacity(vias + 1);
        let mut ok_states: Vec<usize> = Vec::new();
        let mut recorded: Vec<usize> = Vec::new();
        for connection in connections.iter().rev() {
            // Nothing departing at or before the best origin departure found
            // can improve on it (every departure a path yields is no later
            // than its own first connection's).
            if current
                .origin_departure
                .is_some_and(|best| connection.departure_min <= best)
            {
                break;
            }
            let uid = connection.uid;
            if restrictions::blocks(self.restrictions, connection) {
                aboard_ok.remove(&uid);
                continue;
            }
            let to = connection.to_tiploc.normalized();
            after.clear();
            after.extend((0..=vias).map(|v| advance(self.vias, v, connection)));
            // Every state at which riding this connection works, decided
            // before any of them is recorded: alighting at `to`, staying
            // aboard, or -- `to` being this stage's waypoint -- staying
            // aboard through it into the next stage. Each is found from a
            // state AFTER the connection that works. Labels and `aboard_ok`
            // hold the least advanced such states, and every state at least
            // as far along works too; so the least advanced state BEFORE the
            // connection that works is the one whose progress this
            // connection advances to at least that far (`after` is
            // non-decreasing).
            ok_states.clear();
            let mut from_after = |stage: usize, progress_after: usize| {
                if let Some(before) = after.iter().position(|&reached| reached >= progress_after) {
                    ok_states.push(grid.state(stage, before));
                }
            };
            {
                let labels = previous.unwrap_or(&*current);
                if connection.can_alight
                    && let Some(found) = labels.latest_arrival.get(&to)
                {
                    for &(state, latest) in found {
                        if connection.arrival_min
                            + self.alighting_extra(grid.stage(state), grid.progress(state), to, uid)
                            <= latest
                        {
                            from_after(grid.stage(state), grid.progress(state));
                        }
                    }
                }
            }
            if let Some(states) = aboard_ok.get(&uid) {
                for &state in states {
                    let (stage, progress) = (grid.stage(state), grid.progress(state));
                    from_after(stage, progress);
                    if stage > 0 && self.target_codes[stage - 1].contains(&to) {
                        from_after(stage - 1, progress);
                    }
                }
            }
            if ok_states.is_empty() {
                continue;
            }
            // The least advanced states dominate the others (see
            // `set_arrival`): only those are recorded.
            ok_states.sort_unstable();
            ok_states.dedup();
            recorded.clear();
            for &state in &ok_states {
                if !recorded.iter().any(|&known| grid.covers(state, known)) {
                    recorded.push(state);
                }
            }

            let from = connection.from_tiploc.normalized();
            let rides = aboard_ok.entry(uid).or_default();
            for &state in &recorded {
                if !rides.iter().any(|&known| grid.covers(state, known)) {
                    rides.retain(|&known| !grid.covers(known, state));
                    rides.push(state);
                }
            }
            // Someone already aboard may ride on, but nobody boards at a
            // set-down-only stop.
            if !connection.can_board {
                continue;
            }
            self.board(current, connection, from, uid, &recorded);
        }
    }

    /// Records boarding `connection` at `from` for each `recorded` state
    /// (the least advanced states at which riding it works): the origin
    /// departure for state 0 at the origin, else the latest arrival at
    /// `from` (and its siblings) that still makes the change.
    fn board(
        &self,
        current: &mut Labels,
        connection: &Connection,
        from: StopCode,
        uid: TripCode,
        recorded: &[usize],
    ) {
        let grid = self.grid;
        for &state in recorded {
            if state == 0 && self.origin.contains(&from) {
                current.offer_origin(connection.departure_min);
                continue;
            }
            let change_at = |stage: usize| {
                crate::staged::change_minutes(
                    self.interchange,
                    self.restrictions,
                    &self.targets,
                    stage,
                    from.as_str(),
                )
            };
            let (mut at, stage) = (state, grid.stage(state));
            let mut change = change_at(stage);
            // A `NoInterchange` stop that is this stage's waypoint: the
            // forward search boards there at the NEXT stage (arriving
            // advanced it), charging the waypoint fallback. `state` may
            // stand for that boarding: it dominated it in `aboard_ok`
            // when the train reaches another stop of the same waypoint
            // later (an OR group's member, 2026-10-07).
            if change.is_none()
                && stage < self.targets.len()
                && self.target_codes[stage].contains(&from)
            {
                change = change_at(stage + 1);
                at = grid.state(stage + 1, grid.progress(state));
            }
            let Some(change) = change else {
                continue;
            };
            let change = change + self.modal.extra_for(uid);
            let Some(ready_by) = connection.departure_min.checked_sub(change) else {
                continue;
            };
            self.set_arrival(current, at, from, ready_by);
            for sibling in sibling_tiplocs(self.interchange, from.as_str()) {
                self.set_arrival(current, at, code(sibling), ready_by);
            }
        }
    }

    fn via_count(&self) -> usize {
        self.vias.map_or(0, Vias::len)
    }
}

/// Every connection (base plus overlay) departing from `earliest` to
/// `deadline`, in the forward search's order.
fn connections_by<'a>(
    base: &'a [Connection],
    overlay: Option<&'a ConnectionOverlay>,
    earliest: u32,
    deadline: u32,
) -> Vec<&'a Connection> {
    let end = base.partition_point(|c| c.departure_min <= deadline);
    crate::overlay::connections_from(&base[..end], overlay, earliest)
        .take_while(|c| c.departure_min <= deadline)
        .collect()
}

/// The base connections departing no later than the deadline -- what the
/// forward searches building an arrive-by journey walk.
fn base_by(base: &[Connection], deadline: u32) -> &[Connection] {
    &base[..base.partition_point(|c| c.departure_min <= deadline)]
}

/// The latest departure from the origin that reaches the destination by
/// `options.arrive_by_min`, any number of changes. `None` when none does.
pub fn latest_departure(
    options: &ArriveByOptions<'_>,
    overlay: Option<&ConnectionOverlay>,
    restrictions: Option<&Restrictions>,
) -> Option<u32> {
    let reverse = Reverse::new(options, restrictions);
    let connections = connections_by(options.connections, overlay, 0, options.arrive_by_min);
    let mut labels = reverse.initial_labels(options);
    reverse.sweep(&connections, None, &mut labels);
    labels.origin_departure
}

/// Element `k - 1`: the latest departure reaching the destination by the
/// deadline using at most `k` trains (`k - 1` changes), for `k` in
/// `1..=max_rounds`. Non-decreasing; `None` until some round reaches it.
pub fn latest_departures_by_trips(
    options: &ArriveByOptions<'_>,
    overlay: Option<&ConnectionOverlay>,
    restrictions: Option<&Restrictions>,
    max_rounds: u32,
) -> Vec<Option<u32>> {
    by_trips(
        &Reverse::new(options, restrictions),
        options,
        0,
        overlay,
        max_rounds,
    )
}

/// [`latest_departures_by_trips`] that need not find a departure before
/// `earliest`: it takes no train that leaves sooner. Unlike that, it takes a
/// link that has closed by the time it is needed before it does, and waits.
pub fn latest_departures_by_trips_from(
    options: &ArriveByOptions<'_>,
    earliest: u32,
    overlay: Option<&ConnectionOverlay>,
    restrictions: Option<&Restrictions>,
    max_rounds: u32,
) -> Vec<Option<u32>> {
    let mut reverse = Reverse::new(options, restrictions);
    reverse.before_closing = true;
    by_trips(&reverse, options, earliest, overlay, max_rounds)
}

fn by_trips(
    reverse: &Reverse<'_>,
    options: &ArriveByOptions<'_>,
    earliest: u32,
    overlay: Option<&ConnectionOverlay>,
    max_rounds: u32,
) -> Vec<Option<u32>> {
    let connections = connections_by(
        options.connections,
        overlay,
        earliest,
        options.arrive_by_min,
    );
    let mut previous = reverse.initial_labels(options);
    let mut out = Vec::with_capacity(max_rounds as usize);
    for _ in 0..max_rounds {
        let mut current = previous.clone();
        current.touched = false;
        reverse.sweep(&connections, Some(&previous), &mut current);
        out.push(current.origin_departure);
        if !current.touched {
            // Nothing changed: every later round would be identical.
            while out.len() < max_rounds as usize {
                out.push(current.origin_departure);
            }
            break;
        }
        previous = current;
    }
    out
}

/// `train-mcp`'s `latestDepartureFor` (see the module doc): the latest
/// departure in `[0, deadline]` whose `probe` journey arrives by `deadline`.
/// Only the fallback when the forward search disagrees with the backward one.
fn latest_by_bisection<T>(deadline: u32, probe: impl Fn(u32) -> Option<T>) -> Option<T> {
    let mut best = probe(0)?;
    let (mut lo, mut hi) = (0u32, deadline);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        match probe(mid) {
            Some(journey) => {
                lo = mid;
                best = journey;
            }
            None => hi = mid - 1,
        }
    }
    Some(best)
}

/// The arrive-by counterpart of [`crate::scan_connections_restricted`]: the
/// latest-departing journey arriving by `options.arrive_by_min` -- among
/// those departing then, the one with the fewest changes, then the
/// earliest-arriving one (then the least walking). `None` when no journey
/// arrives in time.
#[expect(
    clippy::needless_pass_by_value,
    reason = "public planner API takes its options and overlay by value"
)]
pub fn scan_connections_arrive_by(
    options: ArriveByOptions<'_>,
    overlay: Option<&ConnectionOverlay>,
    restrictions: Option<&Restrictions>,
) -> Option<Journey> {
    let deadline = options.arrive_by_min;
    let departure = latest_departure(&options, overlay, restrictions)?;
    let connections = base_by(options.connections, deadline);
    let forward = |departure_min: u32| {
        scan(
            &ScanOptions {
                connections,
                interchange: options.interchange,
                from_tiplocs: options.from_tiplocs,
                to_tiplocs: options.to_tiplocs,
                departure_min,
                date: options.date,
            },
            overlay,
            restrictions,
            Goal::FewestChangesBy(deadline),
        )
        .filter(|journey| journey.arrival_min <= deadline)
    };
    forward(departure).or_else(|| latest_by_bisection(departure, forward))
}

/// The arrive-by counterpart of [`raptor_search_restricted`]: for each
/// number of trains `k` in `1..=latest.len()` where the latest departure
/// strictly improves on fewer trains', the journey departing then (built by
/// a forward RAPTOR search capped at `k` trains). Fewest changes first.
/// `latest` is [`latest_departures_by_trips`]'s output, or a prefix of it.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a journey has a handful of legs and rounds"
)]
pub fn raptor_arrive_by_from_latest(
    options: &ArriveByOptions<'_>,
    overlay: Option<&ConnectionOverlay>,
    restrictions: Option<&Restrictions>,
    latest: &[Option<u32>],
) -> Vec<RaptorJourney> {
    let deadline = options.arrive_by_min;
    let connections = base_by(options.connections, deadline);
    let mut out: Vec<RaptorJourney> = Vec::new();
    for (index, departure) in latest.iter().enumerate() {
        let Some(departure) = *departure else {
            continue;
        };
        if out.last().is_some_and(|j| departure <= j.departure_min) {
            continue;
        }
        let trains = index as u32 + 1;
        let best = raptor_search_restricted(
            RaptorOptions {
                connections,
                interchange: options.interchange,
                from_tiplocs: options.from_tiplocs,
                to_tiplocs: options.to_tiplocs,
                departure_min: departure,
                date: options.date,
                max_rounds: trains,
            },
            overlay,
            restrictions,
        )
        .into_iter()
        .filter(|j| j.arrival_min <= deadline)
        .min_by_key(|j| (j.arrival_min, j.changes));
        if let Some(journey) = best
            && out
                .last()
                .is_none_or(|j| journey.departure_min > j.departure_min)
        {
            out.push(journey);
        }
    }
    out
}

/// [`raptor_arrive_by_from_latest`] for a caller that takes no journey to
/// mean none is left. The forward search can fail to build any journey from
/// the backward one's departures: it keeps the earliest arrival at a stop,
/// where a link on from it may not run yet. Then this is the latest departure
/// it can build one for, if any.
pub fn raptor_arrive_by_or_earlier(
    options: &ArriveByOptions<'_>,
    overlay: Option<&ConnectionOverlay>,
    restrictions: Option<&Restrictions>,
    latest: &[Option<u32>],
) -> Vec<RaptorJourney> {
    or_earlier(options, latest, |latest| {
        raptor_arrive_by_from_latest(options, overlay, restrictions, latest)
    })
}

/// [`raptor_arrive_by_or_earlier`] through `options.waypoints`.
pub fn staged_raptor_arrive_by_or_earlier(
    options: &ArriveByOptions<'_>,
    overlay: Option<&ConnectionOverlay>,
    restrictions: Option<&Restrictions>,
    latest: &[Option<u32>],
) -> Vec<StagedJourney> {
    or_earlier(options, latest, |latest| {
        staged_raptor_arrive_by_from_latest(options, overlay, restrictions, latest)
    })
}

/// `build(latest)`, or when that is empty `build` for the latest departure,
/// with as many trains, that it is not empty for.
fn or_earlier<T>(
    options: &ArriveByOptions<'_>,
    latest: &[Option<u32>],
    build: impl Fn(&[Option<u32>]) -> Vec<T>,
) -> Vec<T> {
    let found = build(latest);
    let Some(last) = latest.iter().flatten().max().copied() else {
        return found;
    };
    if !found.is_empty() {
        return found;
    }
    let from = |departure: u32| {
        let mut only = vec![None; latest.len()];
        *only.last_mut()? = Some(departure);
        Some(build(&only)).filter(|found| !found.is_empty())
    };
    // Setting off earlier arrives no later, except across the opening of a
    // link from the origin. So between two openings, latest first, the first
    // minute tells whether there is one to find.
    let openings = link_times(
        options.interchange,
        options.from_tiplocs,
        options.date,
        Direction::DepartAfter,
    );
    let mut hi = last;
    let starts = openings.into_iter().rev().chain([0]);
    for start in starts.filter(|start| *start < last) {
        if start >= hi {
            continue;
        }
        let Some(mut best) = from(start) else {
            hi = start;
            continue;
        };
        let mut lo = start;
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            match from(mid) {
                Some(found) => (lo, best) = (mid, found),
                None => hi = mid,
            }
        }
        return best;
    }
    Vec::new()
}

/// [`scan_connections_arrive_by`] through `options.waypoints`: the
/// latest-departing journey calling at every waypoint in order and arriving
/// by the deadline (see [`crate::staged`]).
pub fn staged_arrive_by(
    options: &ArriveByOptions<'_>,
    overlay: Option<&ConnectionOverlay>,
    restrictions: Option<&Restrictions>,
) -> Option<StagedJourney> {
    let deadline = options.arrive_by_min;
    let departure = latest_departure(options, overlay, restrictions)?;
    let staged = StagedOptions {
        connections: base_by(options.connections, deadline),
        interchange: options.interchange,
        from_tiplocs: options.from_tiplocs,
        waypoints: options.waypoints,
        to_tiplocs: options.to_tiplocs,
        vias: options.vias,
        date: options.date,
    };
    let forward = |departure_min: u32| {
        scan_staged(&staged, departure_min, overlay, restrictions)
            .filter(|journey| journey.arrival_min <= deadline)
    };
    forward(departure).or_else(|| latest_by_bisection(departure, forward))
}

/// [`raptor_arrive_by_from_latest`] through `options.waypoints`, trains
/// (and so changes) counted over the whole journey.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a journey has a handful of legs and rounds"
)]
pub fn staged_raptor_arrive_by_from_latest(
    options: &ArriveByOptions<'_>,
    overlay: Option<&ConnectionOverlay>,
    restrictions: Option<&Restrictions>,
    latest: &[Option<u32>],
) -> Vec<StagedJourney> {
    let deadline = options.arrive_by_min;
    let staged = StagedOptions {
        connections: base_by(options.connections, deadline),
        interchange: options.interchange,
        from_tiplocs: options.from_tiplocs,
        waypoints: options.waypoints,
        to_tiplocs: options.to_tiplocs,
        vias: options.vias,
        date: options.date,
    };
    let mut out: Vec<StagedJourney> = Vec::new();
    for (index, departure) in latest.iter().enumerate() {
        let Some(departure) = *departure else {
            continue;
        };
        if out.last().is_some_and(|j| departure <= j.departure_min) {
            continue;
        }
        let best = raptor_staged(&staged, departure, index as u32 + 1, overlay, restrictions)
            .into_iter()
            .filter(|j| j.arrival_min <= deadline)
            .min_by_key(|j| (j.arrival_min, j.changes));
        if let Some(journey) = best
            && out
                .last()
                .is_none_or(|j| journey.departure_min > j.departure_min)
        {
            out.push(journey);
        }
    }
    out
}

/// [`latest_departures_by_trips`] then [`raptor_arrive_by_from_latest`].
#[expect(
    clippy::needless_pass_by_value,
    reason = "public planner API takes its options and overlay by value"
)]
pub fn raptor_arrive_by(
    options: ArriveByOptions<'_>,
    overlay: Option<&ConnectionOverlay>,
    restrictions: Option<&Restrictions>,
    max_rounds: u32,
) -> Vec<RaptorJourney> {
    let latest = latest_departures_by_trips(&options, overlay, restrictions, max_rounds);
    raptor_arrive_by_from_latest(&options, overlay, restrictions, &latest)
}

#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    reason = "test code: casts of small known test values; scenario tests read top to bottom"
)]
mod tests {
    use super::*;
    use crate::JourneyLeg;
    use crate::csa::scan_connections_restricted;
    use schedule_query::FixedLink;

    fn conn(uid: &str, from: &str, to: &str, dep: u32, arr: u32) -> Connection {
        Connection {
            operator: schedule_query::OperatorId::UNKNOWN,
            uid: uid.to_string().into(),
            from_tiploc: from.to_string().into(),
            to_tiploc: to.to_string().into(),
            departure_min: dep,
            arrival_min: arr,
            working_departure_min: dep,
            working_arrival_min: arr,
            can_board: true,
            can_alight: true,
        }
    }

    fn sorted(mut connections: Vec<Connection>) -> Vec<Connection> {
        connections.sort_by(|a, b| {
            (a.departure_min, &a.uid, &a.from_tiploc).cmp(&(
                b.departure_min,
                &b.uid,
                &b.from_tiploc,
            ))
        });
        connections
    }

    fn interchange(change_times: &[(&str, i32)]) -> InterchangeData {
        InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: change_times
                .iter()
                .map(|(t, m)| ((*t).to_string(), *m))
                .collect(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        }
    }

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 9, 29).unwrap()
    }

    fn s(v: &str) -> Vec<String> {
        vec![v.to_string()]
    }

    fn uids(journey: &Journey) -> Vec<String> {
        journey
            .legs
            .iter()
            .filter_map(|leg| match leg {
                JourneyLeg::Train(t) => Some(t.uid.clone()),
                JourneyLeg::Transfer(_) => None,
            })
            .collect()
    }

    fn arrive_by<'a>(
        connections: &'a [Connection],
        interchange: &'a InterchangeData,
        from: &'a [String],
        to: &'a [String],
        deadline: u32,
    ) -> ArriveByOptions<'a> {
        ArriveByOptions {
            connections,
            interchange,
            from_tiplocs: from,
            waypoints: &[],
            to_tiplocs: to,
            vias: None,
            arrive_by_min: deadline,
            date: date(),
        }
    }

    #[test]
    fn the_latest_direct_train_arriving_in_time_is_chosen() {
        let connections = sorted(vec![
            conn("U1", "A", "B", 480, 540),
            conn("U2", "A", "B", 510, 570),
            conn("U3", "A", "B", 540, 601),
        ]);
        let ic = interchange(&[]);
        let (from, to) = (s("A"), s("B"));
        let journey =
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 600), None, None)
                .expect("U2 arrives by 10:00");
        assert_eq!(uids(&journey), vec!["U2"]);
        assert_eq!(journey.departure_min, 510);
        assert!(
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 539), None, None)
                .is_none()
        );
    }

    #[test]
    fn a_change_must_respect_the_minimum_change_time() {
        // Via B (change time 5): U1 then U3 works (arrive 530, depart 535);
        // U2 then U3 does not (arrive 532). The latest workable departure is
        // U1's 480, not U2's 490.
        let connections = sorted(vec![
            conn("U1", "A", "B", 480, 530),
            conn("U2", "A", "B", 490, 532),
            conn("U3", "B", "C", 535, 600),
        ]);
        let ic = interchange(&[("B", 5)]);
        let (from, to) = (s("A"), s("C"));
        let journey =
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 600), None, None)
                .expect("a journey exists");
        assert_eq!(uids(&journey), vec!["U1", "U3"]);
        assert_eq!(journey.departure_min, 480);
    }

    #[test]
    fn staying_aboard_is_free_and_a_sentinel_blocks_only_fresh_boardings() {
        // B is a NoInterchange sentinel: U1 through B is fine, a change there
        // (U2 -> U3) is not.
        let connections = sorted(vec![
            conn("U1", "A", "B", 480, 500),
            conn("U1", "B", "C", 501, 560),
            conn("U2", "A", "B", 520, 530),
            conn("U3", "B", "C", 540, 580),
        ]);
        let ic = interchange(&[("B", 99)]);
        let (from, to) = (s("A"), s("C"));
        let journey =
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 600), None, None)
                .expect("U1 works");
        assert_eq!(uids(&journey), vec!["U1"]);
    }

    #[test]
    fn a_walk_into_the_destination_counts_against_the_deadline() {
        // Train to EUSTON, then a 10-minute tube to KINGX.
        let connections = sorted(vec![
            conn("U1", "MKC", "EUSTON", 480, 530),
            conn("U2", "MKC", "EUSTON", 500, 552),
        ]);
        let mut ic = interchange(&[]);
        for (crs, tiploc) in [("EUS", "EUSTON"), ("KGX", "KINGX"), ("MKC", "MKC")] {
            ic.tiploc_to_crs.insert(tiploc.to_string(), crs.to_string());
            ic.crs_to_tiplocs
                .insert(crs.to_string(), vec![tiploc.to_string()]);
        }
        ic.fixed_links_from_crs.insert(
            "EUS".to_string(),
            vec![FixedLink {
                only_without: schedule_query::OperatorId::UNKNOWN,
                operator: schedule_query::OperatorId::UNKNOWN,
                mode: "TUBE".to_string(),
                to_crs: "KGX".to_string(),
                minutes: 10,
                valid_from: "0000".to_string(),
                valid_to: "2359".to_string(),
                days_mask: "1111111".to_string(),
            }],
        );
        let (from, to) = (s("MKC"), s("KINGX"));
        // U2 arrives 552 + 10 = 562 > 560; U1 (540) is the answer.
        let journey =
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 560), None, None)
                .expect("U1 plus the tube works");
        assert_eq!(uids(&journey), vec!["U1"]);
        assert_eq!(journey.arrival_min, 540);
        let journey =
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 562), None, None)
                .expect("U2 plus the tube works");
        assert_eq!(uids(&journey), vec!["U2"]);
    }

    #[test]
    fn the_rounds_offer_a_later_departure_for_one_more_change() {
        // Direct D1 leaves 420; with one change at B, U1 + U2 leaves 450.
        let connections = sorted(vec![
            conn("D1", "A", "C", 420, 590),
            conn("U1", "A", "B", 450, 500),
            conn("U2", "B", "C", 510, 580),
        ]);
        let ic = interchange(&[("B", 5)]);
        let (from, to) = (s("A"), s("C"));
        let options = arrive_by(&connections, &ic, &from, &to, 600);
        assert_eq!(
            latest_departures_by_trips(&options, None, None, 4),
            vec![Some(420), Some(450), Some(450), Some(450)]
        );
        let journeys = raptor_arrive_by(options, None, None, 4);
        let shape: Vec<(u32, u32)> = journeys
            .iter()
            .map(|j| (j.changes, j.departure_min))
            .collect();
        assert_eq!(shape, vec![(0, 420), (1, 450)]);
    }

    #[test]
    fn an_overnight_deadline_takes_the_latest_train_across_midnight() {
        // Minutes run on past 1440 for a service day's post-midnight calls:
        // U2 leaves 23:30 and arrives 00:20 the next morning (1460).
        let connections = sorted(vec![
            conn("U1", "A", "B", 1380, 1430),
            conn("U2", "A", "B", 1410, 1460),
            conn("U3", "A", "B", 1425, 1475),
        ]);
        let ic = interchange(&[]);
        let (from, to) = (s("A"), s("B"));
        // By 00:30 the next morning (1470): U2, not U3 (00:35).
        let journey =
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 1470), None, None)
                .expect("U2 arrives by 00:30");
        assert_eq!(uids(&journey), vec!["U2"]);
        assert_eq!((journey.departure_min, journey.arrival_min), (1410, 1460));
        // By 23:59 the same evening: U1. U2's 00:20 is not "20 minutes".
        let journey =
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 1439), None, None)
                .expect("U1 arrives by 23:59");
        assert_eq!(uids(&journey), vec!["U1"]);
    }

    #[test]
    fn a_change_across_midnight_still_needs_its_change_time() {
        // At B (5 min): U0 arrives 00:02 (1442), too late for V1's 00:05
        // (1445); U1 arrives 23:55 (1435) and makes it.
        let connections = sorted(vec![
            conn("U1", "A", "B", 1420, 1435),
            conn("U0", "A", "B", 1430, 1442),
            conn("V1", "B", "C", 1445, 1470),
        ]);
        let ic = interchange(&[("B", 5)]);
        let (from, to) = (s("A"), s("C"));
        let journey =
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 1480), None, None)
                .expect("U1 then V1");
        assert_eq!(uids(&journey), vec!["U1", "V1"]);
        assert_eq!(journey.departure_min, 1420);
    }

    #[test]
    fn the_round_cap_is_a_max_changes_cap() {
        // As above: direct D1 leaves 420, U1 + U2 (one change) leaves 450.
        // One round (`maxChanges=0`) offers only D1; the latest departure
        // with no change is 420 even though 450 exists with one.
        let connections = sorted(vec![
            conn("D1", "A", "C", 420, 590),
            conn("U1", "A", "B", 450, 500),
            conn("U2", "B", "C", 510, 580),
        ]);
        let ic = interchange(&[("B", 5)]);
        let (from, to) = (s("A"), s("C"));
        let options = arrive_by(&connections, &ic, &from, &to, 600);
        let journeys = raptor_arrive_by(options, None, None, 1);
        let shape: Vec<(u32, u32, usize)> = journeys
            .iter()
            .map(|j| (j.changes, j.departure_min, j.legs.len()))
            .collect();
        assert_eq!(shape, vec![(0, 420, 1)]);
    }

    #[test]
    fn restrictions_apply_backwards_too() {
        // The only change point is B; avoiding changes there leaves the
        // slower direct train.
        let connections = sorted(vec![
            conn("D1", "A", "C", 420, 590),
            conn("U1", "A", "B", 450, 500),
            conn("U2", "B", "C", 510, 580),
        ]);
        let ic = interchange(&[("B", 5)]);
        let (from, to) = (s("A"), s("C"));
        let avoid = Restrictions::new(["B".to_string()], [], HashMap::new());
        let journey = scan_connections_arrive_by(
            arrive_by(&connections, &ic, &from, &to, 600),
            None,
            Some(&avoid),
        )
        .expect("D1 still works");
        assert_eq!(uids(&journey), vec!["D1"]);

        // A train calling at B cannot be ridden at all under no_call, even
        // straight through.
        let through = sorted(vec![
            conn("T1", "A", "B", 450, 500),
            conn("T1", "B", "C", 502, 560),
            conn("D1", "A", "C", 400, 590),
        ]);
        let no_call = Restrictions::new([], ["B".to_string()], HashMap::new());
        let journey = scan_connections_arrive_by(
            arrive_by(&through, &ic, &from, &to, 600),
            None,
            Some(&no_call),
        )
        .expect("D1 still works");
        assert_eq!(uids(&journey), vec!["D1"]);
        let journey = scan_connections_arrive_by(
            arrive_by(&through, &ic, &from, &to, 600),
            None,
            Some(&avoid),
        )
        .expect("T1 straight through B is fine when only changing there is avoided");
        assert_eq!(uids(&journey), vec!["T1"]);
    }

    #[test]
    fn a_live_overlay_delay_moves_the_answer_earlier() {
        let connections = sorted(vec![
            conn("U1", "A", "B", 480, 540),
            conn("U2", "A", "B", 510, 570),
        ]);
        let ic = interchange(&[]);
        let (from, to) = (s("A"), s("B"));
        let overlay =
            ConnectionOverlay::new(["U2".to_string()], vec![conn("U2", "A", "B", 525, 585)]);
        let journey = scan_connections_arrive_by(
            arrive_by(&connections, &ic, &from, &to, 580),
            Some(&overlay),
            None,
        )
        .expect("U1 works");
        assert_eq!(uids(&journey), vec!["U1"]);
    }

    /// Two routes leaving on S at 480 and arriving at 600 on F from M: one
    /// with four changes reaching M first, one with two reaching it later
    /// (as `csa`'s `two_and_four_change_network`).
    #[test]
    fn of_two_journeys_leaving_together_the_one_with_fewer_changes_wins() {
        let connections = sorted(vec![
            conn("S", "O", "P", 480, 490),
            conn("T2", "P", "B", 495, 505),
            conn("U2", "P", "M", 500, 532),
            conn("T3", "B", "C", 510, 515),
            conn("T4", "C", "M", 520, 525),
            conn("F", "M", "Z", 540, 600),
        ]);
        let ic = interchange(&[]);
        let (from, to) = (s("O"), s("Z"));
        let journey =
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 600), None, None)
                .unwrap();
        assert_eq!((journey.departure_min, journey.arrival_min), (480, 600));
        assert_eq!(uids(&journey), ["S", "U2", "F"]);
    }

    #[test]
    fn arrive_by_takes_fewer_changes_over_an_earlier_arrival_on_the_same_departure() {
        // Both leave on S at 480: changing at P arrives 560, staying on S
        // arrives 600. Both are in time for 610; the direct one wins.
        let connections = sorted(vec![
            conn("S", "O", "P", 480, 490),
            conn("C", "P", "Z", 500, 560),
            conn("S", "P", "Z", 491, 600),
        ]);
        let ic = interchange(&[]);
        let (from, to) = (s("O"), s("Z"));
        let journey =
            scan_connections_arrive_by(arrive_by(&connections, &ic, &from, &to, 610), None, None)
                .unwrap();
        assert_eq!((journey.departure_min, journey.arrival_min), (480, 600));
        assert_eq!(uids(&journey), ["S"]);
    }

    /// Brute force: the latest departure minute whose forward earliest
    /// arrival is in time, over a small pseudo-random network, must equal
    /// the backward scan's answer -- with and without restrictions. Some
    /// intermediate calls are set-down-only or pick-up-only, so both
    /// directions agree on where boarding and alighting are allowed.
    #[test]
    fn the_backward_scan_agrees_with_a_brute_force_forward_search() {
        let stops = ["A", "B", "C", "D", "E", "F"];
        let mut seed: u64 = 0x5eed;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let (mut found, mut total) = (0, 0);
        for case in 0..60 {
            let mut connections = Vec::new();
            for train in 0..25 {
                let mut at = stops[next(stops.len() as u64) as usize];
                let mut time = 300 + next(600) as u32;
                let mut can_board_at = true;
                let hops = 1 + next(4);
                for hop in 0..hops {
                    let mut to = stops[next(stops.len() as u64) as usize];
                    if to == at {
                        to =
                            stops[(stops.iter().position(|s| *s == at).unwrap() + 1) % stops.len()];
                    }
                    let run = 5 + next(60) as u32;
                    // An intermediate call is set-down-only (D) or
                    // pick-up-only (U) one time in seven each.
                    let (board_next, alight) = match (hop + 1 < hops, next(7)) {
                        (true, 0) => (false, true),
                        (true, 1) => (true, false),
                        _ => (true, true),
                    };
                    let mut connection = conn(&format!("T{train}"), at, to, time, time + run);
                    connection.can_board = can_board_at;
                    connection.can_alight = alight;
                    connections.push(connection);
                    time += run + next(3) as u32;
                    at = to;
                    can_board_at = board_next;
                }
            }
            let connections = sorted(connections);
            // With no fixed links, a journey's departure is always some
            // train's departure from A: only those minutes need trying.
            let mut candidates: Vec<u32> = connections
                .iter()
                .filter(|c| c.from_tiploc == "A")
                .map(|c| c.departure_min)
                .collect();
            candidates.sort_unstable();
            candidates.dedup();
            candidates.reverse();
            let ic = interchange(&[("C", 3), ("D", 99), ("E", 0)]);
            let (from, to) = (s("A"), s("F"));
            let restrictions = Restrictions::new(["B".to_string()], [], HashMap::new());
            for restricted in [None, Some(&restrictions)] {
                for deadline in [600u32, 800, 1000] {
                    let brute = candidates
                        .iter()
                        .copied()
                        .filter(|&dep| dep <= deadline)
                        .find(|&dep| {
                            scan_connections_restricted(
                                ScanOptions {
                                    connections: &connections,
                                    interchange: &ic,
                                    from_tiplocs: &from,
                                    to_tiplocs: &to,
                                    departure_min: dep,
                                    date: date(),
                                },
                                None,
                                restricted,
                            )
                            .is_some_and(|j| j.arrival_min <= deadline)
                        });
                    let options = arrive_by(&connections, &ic, &from, &to, deadline);
                    let backward = latest_departure(&options, None, restricted);
                    assert_eq!(backward, brute, "case {case}, deadline {deadline}");
                    let journey = scan_connections_arrive_by(options, None, restricted);
                    assert_eq!(journey.as_ref().map(|j| j.departure_min), brute);
                    total += 1;
                    found += usize::from(brute.is_some());

                    // Per number of trains, against forward RAPTOR.
                    let options = arrive_by(&connections, &ic, &from, &to, deadline);
                    let by_trips = latest_departures_by_trips(&options, None, restricted, 8);
                    // Fewest changes among the latest departures: the first
                    // round to reach that departure.
                    if let Some(journey) = &journey {
                        let fewest = by_trips
                            .iter()
                            .position(|d| *d == Some(journey.departure_min))
                            .expect("some round reaches the latest departure");
                        let trains = journey
                            .legs
                            .iter()
                            .filter(|leg| matches!(leg, JourneyLeg::Train(_)))
                            .count();
                        assert_eq!(
                            trains.saturating_sub(1),
                            fewest,
                            "case {case}, deadline {deadline}: fewest changes"
                        );
                    }
                    for (index, backward) in by_trips.iter().take(4).enumerate() {
                        let trains = index as u32 + 1;
                        let brute = candidates
                            .iter()
                            .copied()
                            .filter(|&dep| dep <= deadline)
                            .find(|&dep| {
                                raptor_search_restricted(
                                    RaptorOptions {
                                        connections: &connections,
                                        interchange: &ic,
                                        from_tiplocs: &from,
                                        to_tiplocs: &to,
                                        departure_min: dep,
                                        date: date(),
                                        max_rounds: trains,
                                    },
                                    None,
                                    restricted,
                                )
                                .iter()
                                .any(|j| j.arrival_min <= deadline)
                            });
                        assert_eq!(
                            *backward, brute,
                            "case {case}, deadline {deadline}, {trains} trains"
                        );
                    }
                }
            }
        }
        // The generator must actually produce reachable cases.
        assert!(
            found * 3 > total,
            "only {found} of {total} cases were reachable"
        );
    }
}
