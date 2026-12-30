use ds_store::backlog::reasons::ReasonEvent;
use schedule_query::CallingPointKind;

use super::*;
use crate::data::journey::test_support;

fn at(hhmm: &str) -> DateTime<Utc> {
    // January: London is on UTC.
    format!("2099-01-05T{hhmm}:00Z").parse().expect("instant")
}

/// A stop with its public and working times, each as `HH:MM`.
fn stop(crs: &str, arrives: Option<&str>, departs: Option<&str>) -> JourneyStop {
    let kind = match (arrives, departs) {
        (None, _) => CallingPointKind::Origin,
        (_, None) => CallingPointKind::Terminate,
        _ => CallingPointKind::Intermediate,
    };
    let mut stop = test_support::stop(crs, &format!("{crs}TPL"), kind, None);
    let (arrives, departs) = (arrives.map(at), departs.map(at));
    stop.timetable.working_minute_arrival = arrives;
    stop.timetable.working_arrival = arrives;
    stop.timetable.public_arrival = arrives;
    stop.timetable.working_minute_departure = departs;
    stop.timetable.working_departure = departs;
    stop.timetable.public_departure = departs;
    stop
}

/// ZRA 10:00, passes ZRP 10:20, ZRB 10:30/10:32, ZRC 11:00.
fn stops() -> Vec<JourneyStop> {
    let mut pass = stop("ZRP", None, None);
    pass.kind = Some(CallingPointKind::Intermediate);
    pass.timetable.working_pass = Some(at("10:20"));
    pass.timetable.passing_point = true;
    vec![
        stop("ZRA", None, Some("10:00")),
        pass,
        stop("ZRB", Some("10:30"), Some("10:32")),
        stop("ZRC", Some("11:00"), None),
    ]
}

fn event(crs: &str, kind: &str, planned: &str, actual: &str) -> MovementEventRow {
    MovementEventRow {
        loc_crs: crs.to_string(),
        event_type: Some(kind.to_string()),
        planned_timestamp: Some(at(planned)),
        actual_timestamp: Some(at(actual)),
        variation_status: None,
        gbtt_timestamp: Some(at(planned)),
        platform: None,
    }
}

fn call(crs: &str, wta: &str, wtd: &str) -> TimedCall {
    TimedCall {
        call: DarwinCall {
            tiploc: format!("{crs}TPL"),
            wta: wta.to_string(),
            wtd: wtd.to_string(),
            wtp: String::new(),
            planned_platform: None,
            is_cancelled: false,
            platform: None,
            platform_confirmed: false,
            platform_suppressed: false,
            platform_cis_suppressed: false,
            platform_basis: None,
            arrival_et: None,
            departure_et: None,
            updated_at: at("09:00"),
        },
        arrival_at: None,
        departure_at: None,
    }
}

fn darwin(calls: Vec<TimedCall>) -> DarwinTrain {
    DarwinTrain {
        calls,
        ..DarwinTrain::default()
    }
}

#[test]
fn a_train_that_ran_has_its_times_delays_and_darwins_platforms() {
    let mut a = call("ZRA", "", "10:00");
    a.call.platform = Some("4".to_string());
    a.call.departure_et = Some("10:03".to_string());
    a.departure_at = Some("10:09".to_string());
    let mut b = call("ZRB", "10:30", "10:32");
    b.call.platform = Some("2".to_string());
    b.call.platform_suppressed = true;
    let mut c = call("ZRC", "11:00", "");
    c.arrival_at = Some("11:16".to_string());
    let mut stops = stops();
    stops[0].booked_platform = Some("3".to_string());
    // A board's platform and skipped stop: neither may be recorded.
    stops[3].platform = Some("77X".to_string());
    let reading = read_train(
        Some("completed"),
        true,
        stops,
        &[
            event("ZRA", "DEPARTURE", "10:00", "10:05"),
            event("ZRB", "ARRIVAL", "10:30", "10:42"),
            event("ZRB", "DEPARTURE", "10:32", "10:43"),
        ],
        &StoredReasons::default(),
        &darwin(vec![a, b, c]),
    );
    let stops = &reading.record.stops;
    let crs: Vec<_> = stops.iter().map(|s| s.crs.as_deref().unwrap()).collect();
    assert_eq!(crs, ["ZRA", "ZRB", "ZRC"], "no passing point");
    assert_eq!(
        stops[0].actual_departure,
        Some(at("10:05")),
        "TRUST's first"
    );
    assert_eq!(stops[0].actual_departure_source, Some(ActualSource::Trust));
    assert_eq!(stops[0].departure_delay_minutes, Some(5));
    assert_eq!(stops[0].forecast_departure, Some(at("10:03")));
    assert_eq!(stops[0].platform.as_deref(), Some("4"));
    assert_eq!(stops[0].booked_platform.as_deref(), Some("3"));
    assert_eq!(stops[1].arrival_delay_minutes, Some(12));
    assert_eq!(stops[1].departure_delay_minutes, Some(11));
    assert_eq!(stops[1].platform, None, "Darwin hides it");
    assert_eq!(stops[2].actual_arrival, Some(at("11:16")));
    assert_eq!(stops[2].actual_arrival_source, Some(ActualSource::Darwin));
    assert_eq!(stops[2].arrival_delay_minutes, Some(16));
    assert_eq!(stops[2].platform, None, "a board's");
    assert_eq!(reading.record.cancellation, None);
    assert_eq!(reading.sources, ["timetable", "trust", "darwin"]);
    assert!(reading.missing.is_empty(), "{:?}", reading.missing);
    assert_eq!(reading.last_booked(), Some(at("11:00")));
    let json = serde_json::to_string(&reading.record).unwrap();
    assert!(!json.contains("77X"), "{json}");
    let back: TrainRecord = serde_json::from_str(&json).unwrap();
    assert_eq!(back, reading.record);
}

#[test]
fn a_cancelled_train_says_so_and_why() {
    let reasons = StoredReasons {
        cancellation: Some(ReasonEvent {
            code: Some("TG".to_string()),
            canx_type: Some("AT ORIGIN".to_string()),
            loc_stanox: None,
            loc_tiploc: None,
            loc_crs: None,
            event_at: Some(at("09:40")),
        }),
        ..StoredReasons::default()
    };
    let nothing = DarwinTrain::default();
    let reading = read_train(Some("cancelled"), true, stops(), &[], &reasons, &nothing);
    let cancellation = reading.record.cancellation.expect("cancelled");
    assert!(cancellation.full);
    assert_eq!(cancellation.reason_code.as_deref(), Some("TG"));
    assert!(cancellation.reason_text.is_some());
    assert_eq!(cancellation.at, Some(at("09:40")));
    assert!(reading.record.stops.iter().all(|stop| stop.cancelled));
    assert!(reading.missing.is_empty(), "{:?}", reading.missing);
}

#[test]
fn darwins_cancelled_calls_and_deleted_service_count() {
    let mut last = call("ZRC", "11:00", "");
    last.call.is_cancelled = true;
    // An estimate Darwin left on the call it cancelled.
    last.arrival_at = Some("11:00".to_string());
    let mut short = darwin(vec![last]);
    short.cancel_reason = Some("104".to_string());
    let none = StoredReasons::default();
    let left = [event("ZRA", "DEPARTURE", "10:00", "10:00")];
    let reading = read_train(Some("completed"), true, stops(), &left, &none, &short);
    let cancelled: Vec<bool> = reading.record.stops.iter().map(|s| s.cancelled).collect();
    assert_eq!(cancelled, [false, false, true]);
    assert_eq!(reading.record.stops[2].actual_arrival, None);
    let cancellation = reading.record.cancellation.expect("cancelled");
    assert!(!cancellation.full);
    assert_eq!(cancellation.reason_code.as_deref(), Some("104"));
    assert_eq!(reading.missing, ["forecasts", "platforms", "reasons"]);

    let deleted = DarwinTrain {
        deleted: true,
        ..DarwinTrain::default()
    };
    let reading = read_train(None, true, stops(), &[], &none, &deleted);
    assert!(reading.record.cancellation.expect("cancelled").full);
    assert_eq!(reading.sources, ["timetable", "darwin"]);
}

#[test]
fn a_train_run_past_a_stop_is_skipped_there() {
    let reading = read_train(
        Some("completed"),
        true,
        stops(),
        &[event("ZRB", "PASS", "10:30", "10:31")],
        &StoredReasons::default(),
        &DarwinTrain::default(),
    );
    let stop = &reading.record.stops[1];
    assert!(stop.skipped && !stop.cancelled);
    assert_eq!(stop.actual_arrival, None);
}

#[test]
fn a_train_nothing_is_known_of_says_what_is_missing() {
    let none = StoredReasons::default();
    let nothing = DarwinTrain::default();
    let reading = read_train(None, false, Vec::new(), &[], &none, &nothing);
    assert_eq!(reading.record.stops, Vec::new());
    assert_eq!(
        reading.missing,
        ["timetable", "actual_times", "forecasts", "platforms"]
    );
    assert_eq!(reading.sources, [""; 0]);
}

#[test]
fn a_leg_finds_its_own_stops() {
    let recorded = |crs: &str, arrives: Option<&str>, departs: Option<&str>| RecordedStop {
        crs: Some(crs.to_string()),
        public_arrival: arrives.map(at),
        public_departure: departs.map(at),
        ..RecordedStop::default()
    };
    // Round a loop twice: A B A B.
    let stops = [
        recorded("ZRA", None, Some("10:00")),
        recorded("ZRB", Some("10:30"), Some("10:31")),
        recorded("ZRA", Some("11:00"), Some("11:01")),
        recorded("ZRB", Some("11:30"), None),
    ];
    let find = |from: &str, to: &str, departs: Option<&str>, arrives: Option<&str>| {
        leg_stops(&stops, from, to, departs.map(at), arrives.map(at))
    };
    assert_eq!(
        find("zra", "ZRB", Some("10:00"), Some("10:30")),
        Some((0, 1))
    );
    assert_eq!(
        find("ZRA", "ZRB", Some("11:03"), Some("11:33")),
        Some((2, 3))
    );
    assert_eq!(
        find("ZRA", "ZRB", Some("10:00"), Some("11:30")),
        Some((0, 3))
    );
    assert_eq!(find("ZRA", "ZRB", None, None), None, "can't be told");
    assert_eq!(find("ZRA", "ZRB", Some("20:00"), Some("20:30")), None);
    assert_eq!(
        find("ZRB", "ZRA", None, None),
        Some((1, 2)),
        "the only pair"
    );
    assert_eq!(find("ZRA", "ZRX", Some("10:00"), None), None);
}

#[test]
fn a_record_is_closed_once_its_train_is_over() {
    let train = |status: Option<&str>| HeldTrain {
        trains_id: 1,
        train_uid: "RV0001".to_string(),
        service_date: at("12:00").date_naive(),
        status: status.map(str::to_string),
    };
    let over = |status: Option<&str>, last: &str, now: &str| {
        let now = now.parse().expect("instant");
        is_over(&train(status), last.parse().ok(), now)
    };
    let last = "2099-01-05T11:00:00Z";
    let night = "2099-01-06T07:00:00Z";
    for (status, last, now, closed) in [
        (Some("completed"), last, "2099-01-05T20:00:00Z", false),
        (Some("completed"), last, "2099-01-06T00:05:00Z", true),
        (Some("cancelled"), last, "2099-01-06T00:05:00Z", true),
        (Some("in_transit"), last, "2099-01-06T23:00:00Z", false),
        (None, last, "2099-01-07T00:05:00Z", true),
        (Some("cancelled"), night, "2099-01-06T09:59:00Z", false),
        (Some("cancelled"), night, "2099-01-06T10:00:00Z", true),
    ] {
        assert_eq!(over(status, last, now), closed, "{status:?} {last} {now}");
    }
}

#[test]
fn a_row_is_recorded_only_for_a_change_or_a_train_since_it_was_switched_on() {
    let open = |kept_at: &str, date: &str| Open {
        journey_id: 1,
        trains_id: 1,
        train_uid: "RV0001".to_string(),
        kept_at: kept_at.parse().expect("instant"),
        service_date: date.parse().ok(),
        status: None,
        stored: None,
    };
    let since = at("12:00");
    for (kept_at, date, expected) in [
        ("2099-01-05T12:00:00Z", "2099-01-05", "recorded"),
        ("2099-01-05T11:59:00Z", "2099-01-05", "rebuilt"),
        ("2099-01-04T11:59:00Z", "2099-01-06", "recorded"),
        ("2099-01-09T11:59:00Z", "2099-01-01", "recorded"),
    ] {
        assert_eq!(provenance(&open(kept_at, date), since), expected);
    }
}

#[test]
fn the_setting_is_a_time_or_off() {
    assert_eq!(parse_since(None).unwrap(), None);
    assert_eq!(parse_since(Some("  ")).unwrap(), None);
    assert_eq!(
        parse_since(Some("2099-01-05T13:00:00+01:00")).unwrap(),
        Some(at("12:00"))
    );
    for bad in ["true", "2099-01-05", "2099-01-05T12:00:00"] {
        let err = parse_since(Some(bad)).unwrap_err().to_string();
        assert!(err.contains(SINCE_ENV), "{err}");
    }
}
