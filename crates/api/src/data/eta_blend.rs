//! Best-effort Darwin/TRUST correlation, applied at read time only (see
//! this plan's Global Constraints for why it doesn't live in
//! `trust-consumer`). Keyed on `(origin CRS, destination CRS, scheduled
//! departure time)`: a currently-sampled `StationDeparture` must both head
//! for the tracked train's pinned destination/next calling point AND be
//! scheduled within a couple of minutes of the pin's own departure -- see
//! docs/superpowers/specs/2026-08-28-train-tracking-design.md's Open
//! Questions #5. Still deliberately NOT a guaranteed join, but no longer a
//! destination-only one: the scheduled-time half was added for the
//! 2026-09-25 review's High 3 finding, where a departed train's board row
//! being gone meant the NEXT service to the same destination silently became
//! the match (see [`find_darwin_eta`]'s own doc comment).

use chrono::{DateTime, Duration, NaiveTime, Utc};
use common::StationDeparture;

/// How far a departure-board row's own scheduled time may sit from the pin's
/// scheduled departure and still be accepted as the SAME service.
///
/// Deliberately tight. Both values normally describe the same Darwin board
/// row to the exact minute (the pin was created from one), so zero would
/// almost always do; the slack exists only for a pin that came from the CIF
/// picker or manual entry instead, where a half-minute CIF time
/// (`is_half_minute_departure`) can round a minute away from Darwin's own
/// rendering of it. Two minutes is comfortably inside the headway between two
/// services to the SAME destination even on the busiest suburban corridor,
/// which is the discrimination this constant exists to make -- widening it
/// towards `common::MATCH_TOLERANCE` (20 minutes) would re-open exactly the
/// wrong-train bug it was added for.
const SCHEDULED_MATCH_TOLERANCE: Duration = Duration::minutes(2);

/// Looks for a live `StationDeparture` sampled at `pin_origin_crs` that is
/// really THIS tracked train -- its `destination_crs` matches either the
/// pinned destination or the currently-known next calling point, AND its own
/// scheduled time is within [`SCHEDULED_MATCH_TOLERANCE`] of the pin's own
/// `pin_scheduled_departure` -- and returns Darwin's own estimated time for
/// it if that departure isn't cancelled. `estimated` is either `"On time"`,
/// `"Cancelled"`, or an `"HH:MM"` string (see `common::StationDeparture`'s
/// doc comment) -- only the `"HH:MM"` case yields a concrete ETA; `"On time"`
/// has no better estimate to offer than what trust-consumer's own
/// propagation already computed, so this function returns `None` for it
/// rather than fabricating a value from the scheduled time.
///
/// **The time constraint is the 2026-09-25 review's High 3 fix.** This used
/// to match on destination alone (`common::match_darwin_departure`, first
/// non-cancelled row to that destination) -- so the moment the tracked train
/// departed and left its origin's board, the NEXT service to the same
/// destination became the match and ITS estimate was published as this
/// train's ETA, indistinguishably from a real one. See
/// `common::match_darwin_departure_near_time`'s own doc comment for the full
/// account; nothing within tolerance now yields `None`, leaving TRUST's own
/// propagated ETA in place, rather than another train's number.
///
/// **Dating is anchored on the pin's own instant, not on `service_date`.**
/// The previous code built the returned ETA as
/// `london_to_utc(service_date.and_time(estimated))`, which dates a
/// post-midnight estimate a full day EARLY: a 23:58 departure running seven
/// minutes late has `estimated` `"00:05"`, which belongs to `service_date +
/// 1` -- the same class of bug `schedule_query::CallingPoint::day_offset`
/// exists to prevent on the schedule side. [`resolve_london_time_near`] picks
/// the calendar day that puts the wall-clock time CLOSEST to the pin instead,
/// which is correct on both sides of midnight and needs no day-offset field
/// of its own.
///
/// **Known, deliberately-unclosed residual (same review finding):** the value
/// this returns is Darwin's estimated DEPARTURE from the pin's ORIGIN, while
/// the caller (`routes::train::blend_darwin_eta`) writes it into `eta_next`,
/// whose documented meaning is the ETA at the NEXT calling point. The two
/// coincide while the train has not yet left its origin -- which, now that
/// the match is time-scoped to the pin's own departure, is very nearly the
/// only window in which any row still matches at all. Publishing it honestly
/// instead would need a distinct `eta_source` value, and that value is
/// constrained in three places at once (`train_current_state`'s own `CHECK
/// (eta_source IN ('trust-propagated', 'darwin-estimated'))`, the
/// `EtaSource` union in `frontend/lib/types.ts`, and `EtaBadge`'s labelling)
/// -- a wire-contract change well outside a bug fix. Named here rather than
/// silently left.
pub fn find_darwin_eta(
    samples: &[StationDeparture],
    pin_destination_crs: Option<&str>,
    next_calling_point: Option<&str>,
    pin_scheduled_departure: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let target_destination = pin_destination_crs.or(next_calling_point)?;
    // A bus or ferry row is never this train (DS-638).
    let samples = crate::data::board_mode::trains(samples);
    let matched = common::match_darwin_departure_near_time(
        &samples,
        Some(target_destination),
        pin_scheduled_departure,
        SCHEDULED_MATCH_TOLERANCE,
        |time| resolve_london_time_near(pin_scheduled_departure, time),
    )?;
    let estimated = NaiveTime::parse_from_str(&matched.estimated, "%H:%M").ok()?;
    // An estimate, anchored on the time it estimates: see
    // `resolve_london_estimate_near` for the autumn-hour rule.
    resolve_london_estimate_near(pin_scheduled_departure, estimated)
}

/// Resolves a bare Europe/London wall-clock `time` to the instant NEAREST
/// `anchor` -- trying the anchor's own local calendar day and the days either
/// side of it, and keeping whichever lands closest.
///
/// This is what makes a departure board's `"HH:MM"` values datable at all
/// without a day-offset field: a board sampled at 23:58 legitimately carries
/// `"00:05"` rows belonging to the NEXT calendar day, and one sampled at
/// 00:03 carries `"23:58"` rows belonging to the PREVIOUS one. Anchoring on
/// the pin's own instant (never on a bare `service_date`, which is midnight
/// and therefore equidistant from nothing useful) resolves both directions
/// correctly, and keeps the same time resolving to the same instant for both
/// the scheduled-time match and the estimate derived from it.
///
/// `None` only if the wall-clock time exists on none of the three candidate
/// days -- the `LocalResult::None` (spring-forward gap) case below.
///
/// **L12 finding, 2026-09-26 review: the autumn-fallback AMBIGUOUS case
/// (`LocalResult::Ambiguous`) is resolved HERE, against `anchor`, rather
/// than delegated to [`london_to_utc`].** That shared function (still used
/// unmodified by every OTHER caller in this crate, none of which have an
/// anchor of their own to disambiguate against) always takes the earlier
/// (BST) candidate for an ambiguous reading -- fine for a caller with no
/// better information, but wrong here: this function already has the one
/// thing needed to pick correctly, `anchor`, and simply feeding each
/// candidate day's ambiguous reading through `london_to_utc` before the
/// `min_by_key` below would silently always resolve to the BST candidate
/// regardless of which one `anchor` actually sits next to -- exactly the
/// same bug `common::trust_timestamp::reinterpret_as_london_local` was
/// fixed for (its own doc comment: "always picking the earlier candidate
/// only ever moves the result earlier... a GMT-side instant in the
/// ambiguous overlap hour... could be silently, undetectably shifted an
/// hour early"). The fix mirrors that one exactly: whichever of the two
/// candidate UTC instants is genuinely NEARER `anchor` is the one this
/// picks, for every one of the three candidate days, before the overall
/// `min_by_key` chooses among days.
pub(crate) fn resolve_london_time_near(
    anchor: DateTime<Utc>,
    time: NaiveTime,
) -> Option<DateTime<Utc>> {
    resolve_near(anchor, time, AmbiguousPick::Nearest)
}

/// [`resolve_london_time_near`] for an ESTIMATED or actual time whose
/// `anchor` is the SCHEDULED time it estimates (L12 residual, 2026-10-01).
///
/// The one difference is the autumn repeated hour. Nearest-to-schedule
/// misdates a long delay there: a train due 01:20 BST (00:20Z) and 50
/// minutes late shows "01:10", meaning 01:10 GMT (01:10Z), but the BST
/// reading (00:10Z) is nearer the anchor and showed it 10 minutes early.
/// Trains run late far more than early, so of the two readings this takes
/// the earliest one at or after `anchor`, and the nearest only when both
/// are before it (shown running early). No extra distance bound is needed:
/// the readings are an hour apart, so when the earlier one is before
/// `anchor` the later one is less than an hour after it. An exact tie now
/// goes to the later reading.
///
/// Callers: `find_darwin_eta`'s estimate only. Scheduled-vs-scheduled
/// matching (`common::match_darwin_departure_near_time`'s conversion in
/// `find_darwin_eta`) and `stop_board::match_stop`'s board `std` against
/// its poll time have no lateness direction and keep pure nearest.
pub(crate) fn resolve_london_estimate_near(
    anchor: DateTime<Utc>,
    time: NaiveTime,
) -> Option<DateTime<Utc>> {
    resolve_near(anchor, time, AmbiguousPick::AtOrAfterAnchor)
}

/// How [`resolve_near`] chooses between the two readings of an ambiguous
/// (autumn repeated-hour) local time.
#[derive(Clone, Copy)]
enum AmbiguousPick {
    /// Whichever is nearer the anchor; a tie goes to the earlier.
    Nearest,
    /// The earliest at or after the anchor; the nearest if neither is.
    AtOrAfterAnchor,
}

#[expect(
    clippy::match_same_arms,
    reason = "separate arms document distinct cases"
)]
fn resolve_near(
    anchor: DateTime<Utc>,
    time: NaiveTime,
    pick: AmbiguousPick,
) -> Option<DateTime<Utc>> {
    let anchor_local_date = common::zone::london_date(anchor);
    let nearest = |earliest_utc: DateTime<Utc>, latest_utc: DateTime<Utc>| {
        if (earliest_utc - anchor).abs() <= (latest_utc - anchor).abs() {
            earliest_utc
        } else {
            latest_utc
        }
    };
    [-1i64, 0, 1]
        .into_iter()
        .filter_map(|day_offset| {
            let naive = (anchor_local_date + Duration::days(day_offset)).and_time(time);
            match common::zone::london_resolve(naive) {
                common::zone::LocalTime::Single(at) => Some(at),
                common::zone::LocalTime::Ambiguous {
                    earliest: earliest_utc,
                    latest: latest_utc,
                } => Some(match pick {
                    AmbiguousPick::Nearest => nearest(earliest_utc, latest_utc),
                    AmbiguousPick::AtOrAfterAnchor if earliest_utc >= anchor => earliest_utc,
                    AmbiguousPick::AtOrAfterAnchor if latest_utc >= anchor => latest_utc,
                    AmbiguousPick::AtOrAfterAnchor => nearest(earliest_utc, latest_utc),
                }),
                common::zone::LocalTime::Gap => None,
            }
        })
        .filter(|candidate| (*candidate - anchor).abs() <= MAX_ANCHOR_DISTANCE)
        .min_by_key(|candidate| (*candidate - anchor).abs())
}

/// How far from the anchor [`resolve_london_time_near`] will place a
/// wall-clock time before declining entirely. Half a day, which is exactly
/// what makes "the nearest of three candidate days" a well-defined answer
/// rather than a coin flip -- and it is what preserves
/// `london_to_utc`'s own "a local time that does not exist yields `None`"
/// contract: without this bound, a 01:30 on a spring-forward Sunday (which
/// London skips entirely) would silently resolve to 01:30 on the day BEFORE
/// or AFTER, a ~24-hour error dressed up as an answer. No real departure
/// board row's wall-clock time is ever half a day from the pin it belongs to.
const MAX_ANCHOR_DISTANCE: Duration = Duration::hours(12);

// Moved to ds_store::trains::london_to_utc (ingest architecture plan 1A.4)
pub(crate) use ds_store::trains::london_to_utc;

#[cfg(test)]
mod tests {
    use super::*;

    /// A board row scheduled at `18:32` local, the time every `pin()` below
    /// is also scheduled for -- so these fixtures describe ONE service seen
    /// from both sides (the pin and the board row), which is what the
    /// time-scoped match now requires.
    fn departure(destination_crs: &str, estimated: &str, is_cancelled: bool) -> StationDeparture {
        departure_at("18:32", destination_crs, estimated, is_cancelled)
    }

    fn departure_at(
        scheduled: &str,
        destination_crs: &str,
        estimated: &str,
        is_cancelled: bool,
    ) -> StationDeparture {
        StationDeparture {
            service_id: "test".to_string(),
            operator: "SW".to_string(),
            destination_crs: destination_crs.to_string(),
            scheduled: scheduled.to_string(),
            estimated: estimated.to_string(),
            is_cancelled,
            delay_minutes: 0,
            cancel_reason: None,
            delay_reason: None,
            headcode: None,
            skipped_stations: vec![],
            platform: None,
            planned_platform: None,
            rsid: None,
            calling_points: Vec::new(),
            mode: None,
        }
    }

    /// The tracked pin's own scheduled departure, as an RFC-3339 string with
    /// an explicit offset (never a bare naive time) -- the anchor every
    /// assertion below is relative to.
    fn pin(rfc3339: &str) -> DateTime<Utc> {
        rfc3339.parse().unwrap()
    }

    #[test]
    fn no_target_destination_means_no_darwin_eta() {
        assert_eq!(
            find_darwin_eta(
                &[departure("WOK", "18:40", false)],
                None,
                None,
                pin("2026-08-28T18:32:00+01:00"),
            ),
            None
        );
    }

    /// August is inside British Summer Time, so Darwin's `18:41` is
    /// 17:41 UTC. The offset is not hardcoded anywhere: `common::zone` derives
    /// it from the date, which `a_winter_estimate_is_utc_because_gmt_is_utc`
    /// below pins down from the other side.
    #[test]
    fn matches_by_pinned_destination_and_parses_hhmm() {
        let samples = vec![departure("WOK", "18:41", false)];
        let eta = find_darwin_eta(
            &samples,
            Some("WOK"),
            None,
            pin("2026-08-28T18:32:00+01:00"),
        );
        assert_eq!(eta, Some("2026-08-28T17:41:00Z".parse().unwrap()));
    }

    #[test]
    fn falls_back_to_next_calling_point_when_no_pinned_destination() {
        let samples = vec![departure("SUR", "18:45", false)];
        let eta = find_darwin_eta(
            &samples,
            None,
            Some("SUR"),
            pin("2026-08-28T18:32:00+01:00"),
        );
        assert_eq!(eta, Some("2026-08-28T17:45:00Z".parse().unwrap()));
    }

    /// The same wall-clock time in January is UTC, because GMT is UTC. Held
    /// alongside the BST case so the pair proves the conversion is
    /// date-driven rather than a constant -- a blanket "subtract an hour"
    /// would fail here, and the original "it's already UTC" bug would fail
    /// the BST cases above.
    #[test]
    fn a_winter_estimate_is_utc_because_gmt_is_utc() {
        let samples = vec![departure("WOK", "18:41", false)];
        let eta = find_darwin_eta(&samples, Some("WOK"), None, pin("2026-01-15T18:32:00Z"));
        assert_eq!(eta, Some("2026-01-15T18:41:00Z".parse().unwrap()));
    }

    /// 01:30 on the spring-forward Sunday never happens in London. The
    /// overlay declines rather than inventing an instant -- the caller then
    /// keeps whatever trust-consumer already computed. Note this is now a
    /// real test of `MAX_ANCHOR_DISTANCE` too: without that bound,
    /// `resolve_london_time_near`'s day-either-side search would have
    /// "resolved" this to 01:30 on the 28th or the 30th instead of declining.
    #[test]
    fn a_nonexistent_local_time_yields_no_eta_rather_than_a_guess() {
        // BST begins at 01:00 on 2026-03-29, so 01:30 exists on neither the
        // anchor's own day nor (within half a day) either neighbour.
        let samples = vec![departure_at("01:25", "WOK", "01:30", false)];
        assert_eq!(
            find_darwin_eta(
                &samples,
                Some("WOK"),
                None,
                pin("2026-03-29T01:25:00Z"), // 01:25 GMT, five minutes before the jump
            ),
            None
        );
    }

    /// 01:30 on the autumn Sunday happens twice; here the pin's own anchor
    /// sits right next to the EARLIER (BST) occurrence, so that's the one
    /// `resolve_london_time_near` must pick.
    ///
    /// **L12 finding, 2026-09-26 review.** Before this fix, the ambiguous
    /// case was always resolved to the earlier (BST) candidate regardless of
    /// `anchor` -- ONLY correct by coincidence for a BST-side anchor like
    /// this one. `an_ambiguous_local_time_resolves_to_the_later_occurrence_when_the_anchor_is_nearer_it_gmt_case`
    /// below is the case that would previously have gotten this wrong.
    #[test]
    fn an_ambiguous_local_time_resolves_to_the_earlier_occurrence_when_the_anchor_is_nearer_it_bst_case()
     {
        // BST ends at 02:00 on 2026-10-25. The pin is the 01:00 BST
        // departure (00:00Z), so the ambiguous 01:30 estimate is only half an
        // hour away and well inside MAX_ANCHOR_DISTANCE -- and much closer to
        // the BST candidate (00:30Z, 30 minutes away) than the GMT one
        // (01:30Z, 91 minutes away).
        let samples = vec![departure_at("01:00", "WOK", "01:30", false)];
        let eta = find_darwin_eta(
            &samples,
            Some("WOK"),
            None,
            pin("2026-10-25T01:00:00+01:00"),
        );
        assert_eq!(eta, Some("2026-10-25T00:30:00Z".parse().unwrap()));
    }

    /// The counterpart to the test above, proving the resolution genuinely
    /// depends on `anchor` rather than always picking the same (earlier/BST)
    /// branch -- the exact bug the L12 fix (2026-09-26 review) closed. Same
    /// ambiguous board-row shape, but the pin's own anchor now sits right
    /// next to the LATER (GMT) occurrence instead: a train running badly
    /// late, tracked well past the clock change.
    ///
    /// Both the board row's own `scheduled` field ("01:33") and its
    /// `estimated` field ("01:40") are themselves ambiguous local times --
    /// exercising the fix in both of `resolve_london_time_near`'s real call
    /// sites within `find_darwin_eta` (the scheduled-time match `common::
    /// match_darwin_departure_near_time` performs, and the ETA conversion
    /// applied to whatever row that match returns).
    #[test]
    fn an_ambiguous_local_time_resolves_to_the_later_occurrence_when_the_anchor_is_nearer_it_gmt_case()
     {
        // The pin's own anchor: 01:35 GMT (2026-10-25T01:35:00Z is
        // unambiguous as a UTC instant, even though 01:35 LOCAL occurs
        // twice that day) -- 2 minutes from "01:33"'s GMT candidate
        // (01:33Z) but 62 minutes from its BST one (00:33Z), and 5 minutes
        // from "01:40"'s GMT candidate (01:40Z) but 55 minutes from its BST
        // one (00:40Z). Before this fix both would have resolved to their
        // (much farther) BST candidates instead, regardless of `anchor`.
        let samples = vec![departure_at("01:33", "WOK", "01:40", false)];
        let eta = find_darwin_eta(&samples, Some("WOK"), None, pin("2026-10-25T01:35:00Z"));
        assert_eq!(
            eta,
            Some("2026-10-25T01:40:00Z".parse().unwrap()),
            "both the scheduled-time match and the resulting ETA must resolve to the GMT \
             occurrence, genuinely nearer this anchor -- not the earlier BST one a fixed \
             always-pick-BST rule would have wrongly chosen"
        );
    }

    /// L12 residual (2026-10-01): a train due 01:20 BST (00:20Z) and 50
    /// minutes late shows "01:10", which on the autumn Sunday means 01:10
    /// GMT (01:10Z). The BST reading (00:10Z) is nearer the scheduled
    /// anchor, so pure nearest showed the train 10 minutes EARLY. An
    /// estimate prefers the reading at or after the scheduled time.
    #[test]
    fn a_long_delay_across_the_autumn_change_resolves_late_not_early() {
        let samples = vec![departure_at("01:20", "WOK", "01:10", false)];
        let eta = find_darwin_eta(&samples, Some("WOK"), None, pin("2026-10-25T00:20:00Z"));
        assert_eq!(eta, Some("2026-10-25T01:10:00Z".parse().unwrap()));
    }

    /// An exact tie (anchor 00:40Z, readings 00:10Z and 01:10Z) used to go
    /// to the earlier reading; for an estimate it goes to the one at or
    /// after the scheduled time.
    #[test]
    fn an_exact_tie_in_the_autumn_hour_resolves_to_the_later_reading_for_an_estimate() {
        let anchor: DateTime<Utc> = "2026-10-25T00:40:00Z".parse().unwrap();
        let time = NaiveTime::from_hms_opt(1, 10, 0).unwrap();
        assert_eq!(
            resolve_london_estimate_near(anchor, time),
            Some("2026-10-25T01:10:00Z".parse().unwrap())
        );
        // A scheduled time keeps pure nearest, ties to the earlier reading.
        assert_eq!(
            resolve_london_time_near(anchor, time),
            Some("2026-10-25T00:10:00Z".parse().unwrap())
        );
    }

    /// With neither reading at or after the scheduled time (the train is
    /// shown running early), the estimate falls back to the nearest one.
    #[test]
    fn an_early_estimate_in_the_autumn_hour_falls_back_to_the_nearest_reading() {
        // Due 01:50 GMT (01:50Z), estimated "01:45": readings 00:45Z and
        // 01:45Z, both before the anchor.
        let anchor: DateTime<Utc> = "2026-10-25T01:50:00Z".parse().unwrap();
        assert_eq!(
            resolve_london_estimate_near(anchor, NaiveTime::from_hms_opt(1, 45, 0).unwrap()),
            Some("2026-10-25T01:45:00Z".parse().unwrap())
        );
    }

    /// Spring change, 2026-03-29: nothing is ambiguous, so a late estimate
    /// across the jump resolves as before, and a time inside the skipped
    /// hour still yields `None`.
    #[test]
    fn a_late_estimate_across_the_spring_change_is_unaffected() {
        // Due 00:50 GMT (00:50Z), estimated "02:10" BST (01:10Z), 20 late.
        let samples = vec![departure_at("00:50", "WOK", "02:10", false)];
        let eta = find_darwin_eta(&samples, Some("WOK"), None, pin("2026-03-29T00:50:00Z"));
        assert_eq!(eta, Some("2026-03-29T01:10:00Z".parse().unwrap()));
        let anchor: DateTime<Utc> = "2026-03-29T00:50:00Z".parse().unwrap();
        assert_eq!(
            resolve_london_estimate_near(anchor, NaiveTime::from_hms_opt(1, 30, 0).unwrap()),
            None
        );
    }

    #[test]
    fn a_cancelled_departure_never_matches() {
        let samples = vec![departure("WOK", "18:41", true)];
        assert_eq!(
            find_darwin_eta(
                &samples,
                Some("WOK"),
                None,
                pin("2026-08-28T18:32:00+01:00")
            ),
            None
        );
    }

    #[test]
    fn on_time_yields_no_concrete_eta_to_prefer_over_trust() {
        let samples = vec![departure("WOK", "On time", false)];
        assert_eq!(
            find_darwin_eta(
                &samples,
                Some("WOK"),
                None,
                pin("2026-08-28T18:32:00+01:00")
            ),
            None
        );
    }

    /// **The 2026-09-25 High 3 regression test.** The tracked 18:32 to Woking
    /// has departed and dropped off its origin's board; the only remaining
    /// Woking row is the NEXT service, the 19:02, running three minutes late.
    ///
    /// Before this fix `find_darwin_eta` matched on destination alone and
    /// took the first non-cancelled row, so it returned the 19:02's `19:05`
    /// estimate and `blend_darwin_eta` published it as the tracked train's
    /// own `eta_next`, labelled "Live departure board" -- a different train's
    /// number presented as this one's, with nothing anywhere to indicate it.
    /// Now the board row's own scheduled time must be within
    /// `SCHEDULED_MATCH_TOLERANCE` of the pin's, and 30 minutes is not, so
    /// the overlay declines and TRUST's own propagated ETA survives.
    #[test]
    fn the_next_service_to_the_same_destination_is_not_this_train() {
        let samples = vec![departure_at("19:02", "WOK", "19:05", false)];
        assert_eq!(
            find_darwin_eta(
                &samples,
                Some("WOK"),
                None,
                pin("2026-08-28T18:32:00+01:00"),
            ),
            None,
            "the 19:02 to WOK is a different service from the pinned 18:32 to WOK, and its \
             estimate must never be published as the pinned train's ETA"
        );
    }

    /// The other half of the same fix: with BOTH rows on the board -- the
    /// tracked train AND the following service to the same destination, in
    /// that order and then in the other -- the pinned service's own estimate
    /// is the one returned, whichever order the board happens to list them
    /// in. (Destination-only matching returned whichever came first.)
    #[test]
    fn the_pinned_service_is_picked_out_of_a_board_carrying_both() {
        let pinned = pin("2026-08-28T18:32:00+01:00");
        let expected: Option<DateTime<Utc>> = Some("2026-08-28T17:41:00Z".parse().unwrap());

        let following_first = vec![
            departure_at("19:02", "WOK", "19:05", false),
            departure_at("18:32", "WOK", "18:41", false),
        ];
        assert_eq!(
            find_darwin_eta(&following_first, Some("WOK"), None, pinned),
            expected
        );

        let pinned_first = vec![
            departure_at("18:32", "WOK", "18:41", false),
            departure_at("19:02", "WOK", "19:05", false),
        ];
        assert_eq!(
            find_darwin_eta(&pinned_first, Some("WOK"), None, pinned),
            expected
        );
    }

    /// The post-midnight dating bug, also from the 2026-09-25 review: a 23:58
    /// departure running seven minutes late has `estimated` `"00:05"`, which
    /// belongs to the day AFTER the pin's own. The old code built
    /// `service_date.and_time(estimated)` and dated it a full day early --
    /// an ETA roughly 24 hours in the past, which the frontend renders as a
    /// long-overdue train.
    #[test]
    fn a_post_midnight_estimate_is_dated_on_the_following_day() {
        let samples = vec![departure_at("23:58", "SOU", "00:05", false)];
        let eta = find_darwin_eta(
            &samples,
            Some("SOU"),
            None,
            pin("2026-08-28T23:58:00+01:00"),
        );
        assert_eq!(
            eta,
            Some("2026-08-28T23:05:00Z".parse().unwrap()),
            "00:05 BST on the 29th is 23:05Z on the 28th -- seven minutes after the pin, not \
             nearly a day before it"
        );
    }

    /// A bus row (DS-638) at the same time and destination as the train is
    /// never the train: its estimate must not become the train's ETA.
    #[test]
    fn a_bus_or_ferry_row_never_feeds_a_trains_eta() {
        let mut bus = departure("WOK", "18:55", false);
        bus.mode = Some(common::ServiceMode::Bus);
        let mut ferry = departure("WOK", "18:50", false);
        ferry.mode = Some(common::ServiceMode::Ferry);
        let pinned = pin("2026-08-28T18:32:00+01:00");
        assert_eq!(
            find_darwin_eta(&[bus.clone(), ferry], Some("WOK"), None, pinned),
            None
        );
        // With the train beside it, the train's own estimate is the answer.
        let train = departure("WOK", "18:41", false);
        let eta = find_darwin_eta(&[bus, train], Some("WOK"), None, pinned);
        assert_eq!(eta, Some(pin("2026-08-28T18:41:00+01:00")));
    }
}

/// Pins the Europe/London resolution of a board time against an anchor around
/// both clock changes of 2025 and 2026: the three candidate days, the
/// missing hour, the two readings of the repeated hour, the 12 hour limit
/// and the choice between them. Expected values come from the IANA rules via
/// an unrelated implementation of the documented rules.
#[cfg(test)]
mod dst_pinning_tests {
    use super::*;

    /// `(anchor, London time, nearest reading, estimate reading)`.
    #[rustfmt::skip]
    const NEAR: &[(&str, &str, Option<&str>, Option<&str>)] = &[
        ("2026-10-25T00:30:00Z", "00:30", Some("2026-10-24T23:30:00Z"), Some("2026-10-24T23:30:00Z")),
        ("2026-10-25T00:30:00Z", "01:00", Some("2026-10-25T00:00:00Z"), Some("2026-10-25T01:00:00Z")),
        ("2026-10-25T00:30:00Z", "01:30", Some("2026-10-25T00:30:00Z"), Some("2026-10-25T00:30:00Z")),
        ("2026-10-25T00:30:00Z", "01:45", Some("2026-10-25T00:45:00Z"), Some("2026-10-25T00:45:00Z")),
        ("2026-10-25T00:30:00Z", "02:00", Some("2026-10-25T02:00:00Z"), Some("2026-10-25T02:00:00Z")),
        ("2026-10-25T00:30:00Z", "02:30", Some("2026-10-25T02:30:00Z"), Some("2026-10-25T02:30:00Z")),
        ("2026-10-25T00:30:00Z", "12:00", Some("2026-10-25T12:00:00Z"), Some("2026-10-25T12:00:00Z")),
        ("2026-10-25T00:30:00Z", "23:30", Some("2026-10-24T22:30:00Z"), Some("2026-10-24T22:30:00Z")),
        ("2026-10-25T01:00:00Z", "00:30", Some("2026-10-24T23:30:00Z"), Some("2026-10-24T23:30:00Z")),
        ("2026-10-25T01:00:00Z", "01:00", Some("2026-10-25T01:00:00Z"), Some("2026-10-25T01:00:00Z")),
        ("2026-10-25T01:00:00Z", "01:30", Some("2026-10-25T00:30:00Z"), Some("2026-10-25T01:30:00Z")),
        ("2026-10-25T01:00:00Z", "01:45", Some("2026-10-25T00:45:00Z"), Some("2026-10-25T01:45:00Z")),
        ("2026-10-25T01:00:00Z", "02:00", Some("2026-10-25T02:00:00Z"), Some("2026-10-25T02:00:00Z")),
        ("2026-10-25T01:00:00Z", "02:30", Some("2026-10-25T02:30:00Z"), Some("2026-10-25T02:30:00Z")),
        ("2026-10-25T01:00:00Z", "12:00", Some("2026-10-25T12:00:00Z"), Some("2026-10-25T12:00:00Z")),
        ("2026-10-25T01:00:00Z", "23:30", Some("2026-10-24T22:30:00Z"), Some("2026-10-24T22:30:00Z")),
        ("2026-10-25T01:30:00Z", "00:30", Some("2026-10-24T23:30:00Z"), Some("2026-10-24T23:30:00Z")),
        ("2026-10-25T01:30:00Z", "01:00", Some("2026-10-25T01:00:00Z"), Some("2026-10-25T01:00:00Z")),
        ("2026-10-25T01:30:00Z", "01:30", Some("2026-10-25T01:30:00Z"), Some("2026-10-25T01:30:00Z")),
        ("2026-10-25T01:30:00Z", "01:45", Some("2026-10-25T01:45:00Z"), Some("2026-10-25T01:45:00Z")),
        ("2026-10-25T01:30:00Z", "02:00", Some("2026-10-25T02:00:00Z"), Some("2026-10-25T02:00:00Z")),
        ("2026-10-25T01:30:00Z", "02:30", Some("2026-10-25T02:30:00Z"), Some("2026-10-25T02:30:00Z")),
        ("2026-10-25T01:30:00Z", "12:00", Some("2026-10-25T12:00:00Z"), Some("2026-10-25T12:00:00Z")),
        ("2026-10-25T01:30:00Z", "23:30", Some("2026-10-24T22:30:00Z"), Some("2026-10-24T22:30:00Z")),
        ("2026-10-25T02:00:00Z", "00:30", Some("2026-10-24T23:30:00Z"), Some("2026-10-24T23:30:00Z")),
        ("2026-10-25T02:00:00Z", "01:00", Some("2026-10-25T01:00:00Z"), Some("2026-10-25T01:00:00Z")),
        ("2026-10-25T02:00:00Z", "01:30", Some("2026-10-25T01:30:00Z"), Some("2026-10-25T01:30:00Z")),
        ("2026-10-25T02:00:00Z", "01:45", Some("2026-10-25T01:45:00Z"), Some("2026-10-25T01:45:00Z")),
        ("2026-10-25T02:00:00Z", "02:00", Some("2026-10-25T02:00:00Z"), Some("2026-10-25T02:00:00Z")),
        ("2026-10-25T02:00:00Z", "02:30", Some("2026-10-25T02:30:00Z"), Some("2026-10-25T02:30:00Z")),
        ("2026-10-25T02:00:00Z", "12:00", Some("2026-10-25T12:00:00Z"), Some("2026-10-25T12:00:00Z")),
        ("2026-10-25T02:00:00Z", "23:30", Some("2026-10-24T22:30:00Z"), Some("2026-10-24T22:30:00Z")),
        ("2026-03-29T00:30:00Z", "00:30", Some("2026-03-29T00:30:00Z"), Some("2026-03-29T00:30:00Z")),
        ("2026-03-29T00:30:00Z", "01:00", None, None),
        ("2026-03-29T00:30:00Z", "01:30", None, None),
        ("2026-03-29T00:30:00Z", "01:45", None, None),
        ("2026-03-29T00:30:00Z", "02:00", Some("2026-03-29T01:00:00Z"), Some("2026-03-29T01:00:00Z")),
        ("2026-03-29T00:30:00Z", "02:30", Some("2026-03-29T01:30:00Z"), Some("2026-03-29T01:30:00Z")),
        ("2026-03-29T00:30:00Z", "12:00", Some("2026-03-29T11:00:00Z"), Some("2026-03-29T11:00:00Z")),
        ("2026-03-29T00:30:00Z", "23:30", Some("2026-03-28T23:30:00Z"), Some("2026-03-28T23:30:00Z")),
        ("2026-03-29T01:00:00Z", "00:30", Some("2026-03-29T00:30:00Z"), Some("2026-03-29T00:30:00Z")),
        ("2026-03-29T01:00:00Z", "01:00", None, None),
        ("2026-03-29T01:00:00Z", "01:30", None, None),
        ("2026-03-29T01:00:00Z", "01:45", None, None),
        ("2026-03-29T01:00:00Z", "02:00", Some("2026-03-29T01:00:00Z"), Some("2026-03-29T01:00:00Z")),
        ("2026-03-29T01:00:00Z", "02:30", Some("2026-03-29T01:30:00Z"), Some("2026-03-29T01:30:00Z")),
        ("2026-03-29T01:00:00Z", "12:00", Some("2026-03-29T11:00:00Z"), Some("2026-03-29T11:00:00Z")),
        ("2026-03-29T01:00:00Z", "23:30", Some("2026-03-28T23:30:00Z"), Some("2026-03-28T23:30:00Z")),
        ("2026-03-29T01:30:00Z", "00:30", Some("2026-03-29T00:30:00Z"), Some("2026-03-29T00:30:00Z")),
        ("2026-03-29T01:30:00Z", "01:00", None, None),
        ("2026-03-29T01:30:00Z", "01:30", None, None),
        ("2026-03-29T01:30:00Z", "01:45", None, None),
        ("2026-03-29T01:30:00Z", "02:00", Some("2026-03-29T01:00:00Z"), Some("2026-03-29T01:00:00Z")),
        ("2026-03-29T01:30:00Z", "02:30", Some("2026-03-29T01:30:00Z"), Some("2026-03-29T01:30:00Z")),
        ("2026-03-29T01:30:00Z", "12:00", Some("2026-03-29T11:00:00Z"), Some("2026-03-29T11:00:00Z")),
        ("2026-03-29T01:30:00Z", "23:30", Some("2026-03-28T23:30:00Z"), Some("2026-03-28T23:30:00Z")),
        ("2025-10-26T00:30:00Z", "00:30", Some("2025-10-25T23:30:00Z"), Some("2025-10-25T23:30:00Z")),
        ("2025-10-26T00:30:00Z", "01:00", Some("2025-10-26T00:00:00Z"), Some("2025-10-26T01:00:00Z")),
        ("2025-10-26T00:30:00Z", "01:30", Some("2025-10-26T00:30:00Z"), Some("2025-10-26T00:30:00Z")),
        ("2025-10-26T00:30:00Z", "01:45", Some("2025-10-26T00:45:00Z"), Some("2025-10-26T00:45:00Z")),
        ("2025-10-26T00:30:00Z", "02:00", Some("2025-10-26T02:00:00Z"), Some("2025-10-26T02:00:00Z")),
        ("2025-10-26T00:30:00Z", "02:30", Some("2025-10-26T02:30:00Z"), Some("2025-10-26T02:30:00Z")),
        ("2025-10-26T00:30:00Z", "12:00", Some("2025-10-26T12:00:00Z"), Some("2025-10-26T12:00:00Z")),
        ("2025-10-26T00:30:00Z", "23:30", Some("2025-10-25T22:30:00Z"), Some("2025-10-25T22:30:00Z")),
        ("2025-10-26T01:30:00Z", "00:30", Some("2025-10-25T23:30:00Z"), Some("2025-10-25T23:30:00Z")),
        ("2025-10-26T01:30:00Z", "01:00", Some("2025-10-26T01:00:00Z"), Some("2025-10-26T01:00:00Z")),
        ("2025-10-26T01:30:00Z", "01:30", Some("2025-10-26T01:30:00Z"), Some("2025-10-26T01:30:00Z")),
        ("2025-10-26T01:30:00Z", "01:45", Some("2025-10-26T01:45:00Z"), Some("2025-10-26T01:45:00Z")),
        ("2025-10-26T01:30:00Z", "02:00", Some("2025-10-26T02:00:00Z"), Some("2025-10-26T02:00:00Z")),
        ("2025-10-26T01:30:00Z", "02:30", Some("2025-10-26T02:30:00Z"), Some("2025-10-26T02:30:00Z")),
        ("2025-10-26T01:30:00Z", "12:00", Some("2025-10-26T12:00:00Z"), Some("2025-10-26T12:00:00Z")),
        ("2025-10-26T01:30:00Z", "23:30", Some("2025-10-25T22:30:00Z"), Some("2025-10-25T22:30:00Z")),
        ("2025-03-30T00:30:00Z", "00:30", Some("2025-03-30T00:30:00Z"), Some("2025-03-30T00:30:00Z")),
        ("2025-03-30T00:30:00Z", "01:00", None, None),
        ("2025-03-30T00:30:00Z", "01:30", None, None),
        ("2025-03-30T00:30:00Z", "01:45", None, None),
        ("2025-03-30T00:30:00Z", "02:00", Some("2025-03-30T01:00:00Z"), Some("2025-03-30T01:00:00Z")),
        ("2025-03-30T00:30:00Z", "02:30", Some("2025-03-30T01:30:00Z"), Some("2025-03-30T01:30:00Z")),
        ("2025-03-30T00:30:00Z", "12:00", Some("2025-03-30T11:00:00Z"), Some("2025-03-30T11:00:00Z")),
        ("2025-03-30T00:30:00Z", "23:30", Some("2025-03-29T23:30:00Z"), Some("2025-03-29T23:30:00Z")),
        ("2025-03-30T01:30:00Z", "00:30", Some("2025-03-30T00:30:00Z"), Some("2025-03-30T00:30:00Z")),
        ("2025-03-30T01:30:00Z", "01:00", None, None),
        ("2025-03-30T01:30:00Z", "01:30", None, None),
        ("2025-03-30T01:30:00Z", "01:45", None, None),
        ("2025-03-30T01:30:00Z", "02:00", Some("2025-03-30T01:00:00Z"), Some("2025-03-30T01:00:00Z")),
        ("2025-03-30T01:30:00Z", "02:30", Some("2025-03-30T01:30:00Z"), Some("2025-03-30T01:30:00Z")),
        ("2025-03-30T01:30:00Z", "12:00", Some("2025-03-30T11:00:00Z"), Some("2025-03-30T11:00:00Z")),
        ("2025-03-30T01:30:00Z", "23:30", Some("2025-03-29T23:30:00Z"), Some("2025-03-29T23:30:00Z")),
        ("2026-07-15T12:00:00Z", "00:30", Some("2026-07-15T23:30:00Z"), Some("2026-07-15T23:30:00Z")),
        ("2026-07-15T12:00:00Z", "01:00", Some("2026-07-15T00:00:00Z"), Some("2026-07-15T00:00:00Z")),
        ("2026-07-15T12:00:00Z", "01:30", Some("2026-07-15T00:30:00Z"), Some("2026-07-15T00:30:00Z")),
        ("2026-07-15T12:00:00Z", "01:45", Some("2026-07-15T00:45:00Z"), Some("2026-07-15T00:45:00Z")),
        ("2026-07-15T12:00:00Z", "02:00", Some("2026-07-15T01:00:00Z"), Some("2026-07-15T01:00:00Z")),
        ("2026-07-15T12:00:00Z", "02:30", Some("2026-07-15T01:30:00Z"), Some("2026-07-15T01:30:00Z")),
        ("2026-07-15T12:00:00Z", "12:00", Some("2026-07-15T11:00:00Z"), Some("2026-07-15T11:00:00Z")),
        ("2026-07-15T12:00:00Z", "23:30", Some("2026-07-15T22:30:00Z"), Some("2026-07-15T22:30:00Z")),
        ("2026-01-15T23:30:00Z", "00:30", Some("2026-01-16T00:30:00Z"), Some("2026-01-16T00:30:00Z")),
        ("2026-01-15T23:30:00Z", "01:00", Some("2026-01-16T01:00:00Z"), Some("2026-01-16T01:00:00Z")),
        ("2026-01-15T23:30:00Z", "01:30", Some("2026-01-16T01:30:00Z"), Some("2026-01-16T01:30:00Z")),
        ("2026-01-15T23:30:00Z", "01:45", Some("2026-01-16T01:45:00Z"), Some("2026-01-16T01:45:00Z")),
        ("2026-01-15T23:30:00Z", "02:00", Some("2026-01-16T02:00:00Z"), Some("2026-01-16T02:00:00Z")),
        ("2026-01-15T23:30:00Z", "02:30", Some("2026-01-16T02:30:00Z"), Some("2026-01-16T02:30:00Z")),
        ("2026-01-15T23:30:00Z", "12:00", Some("2026-01-15T12:00:00Z"), Some("2026-01-15T12:00:00Z")),
        ("2026-01-15T23:30:00Z", "23:30", Some("2026-01-15T23:30:00Z"), Some("2026-01-15T23:30:00Z")),
        ("2026-07-15T23:30:00Z", "00:30", Some("2026-07-15T23:30:00Z"), Some("2026-07-15T23:30:00Z")),
        ("2026-07-15T23:30:00Z", "01:00", Some("2026-07-16T00:00:00Z"), Some("2026-07-16T00:00:00Z")),
        ("2026-07-15T23:30:00Z", "01:30", Some("2026-07-16T00:30:00Z"), Some("2026-07-16T00:30:00Z")),
        ("2026-07-15T23:30:00Z", "01:45", Some("2026-07-16T00:45:00Z"), Some("2026-07-16T00:45:00Z")),
        ("2026-07-15T23:30:00Z", "02:00", Some("2026-07-16T01:00:00Z"), Some("2026-07-16T01:00:00Z")),
        ("2026-07-15T23:30:00Z", "02:30", Some("2026-07-16T01:30:00Z"), Some("2026-07-16T01:30:00Z")),
        ("2026-07-15T23:30:00Z", "12:00", Some("2026-07-16T11:00:00Z"), Some("2026-07-16T11:00:00Z")),
        ("2026-07-15T23:30:00Z", "23:30", Some("2026-07-15T22:30:00Z"), Some("2026-07-15T22:30:00Z")),
    ];

    #[test]
    fn resolve_london_time_near_and_estimate_near_match_the_table() {
        for &(anchor, time, nearest, estimate) in NEAR {
            let anchor: DateTime<Utc> = anchor.parse().unwrap();
            let time: NaiveTime = format!("{time}:00").parse().unwrap();
            let parse = |raw: Option<&str>| raw.map(|r| r.parse::<DateTime<Utc>>().unwrap());
            assert_eq!(
                resolve_london_time_near(anchor, time),
                parse(nearest),
                "nearest {time} near {anchor}"
            );
            assert_eq!(
                resolve_london_estimate_near(anchor, time),
                parse(estimate),
                "estimate {time} near {anchor}"
            );
        }
    }
}
