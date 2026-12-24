# Live times in `/Trips/plan`

`GET /Trips/plan` plans on the timetable, then lays live facts over the plan
(`crates/api/src/data/trip_plan_live.rs`): a late train's later calls, a
cancelled one, and whether each change still works. This page says where the
live delay comes from. The design records are in the distant-signal
repository's `docs/superpowers/specs`.

## Sources

- **In-search snapshot** (`TRIP_PLAN_LIVE_IN_SEARCH`): every train of the
  date TRUST knows to be cancelled or late, from `train_current_state` alone,
  so the first search already runs on live times. TRUST only.
- **Per-train reads** (`fetch_train_lives_for_plan`): the trains of the
  plan being annotated or re-planned, at most `TRIP_PLAN_LIVE_MAX_TRAINS`
  (60), inside the lookback and horizon window. TRUST movements and state,
  `train_reasons`, the station boards (Darwin's LDBWS departures) and the
  Darwin Push Port (`darwin_calls`).

TRUST has no report for a minority of trains (a station outside the line
catalogue, a train with no activation, a stale state) and reports at timing
points only, where the Push Port reports every call.

## Darwin Push Port times (DS-591)

TRUST is the default. Per side (arrival, departure) of each call of a train
read one by one:

1. A call TRUST has reported keeps TRUST's actual. Darwin is not consulted
   for it, so it never lowers a reported delay.
2. Otherwise a Push Port actual (`arrival_at`, `departure_at`) is used: an
   actual always beats a carried estimate.
3. Otherwise TRUST's carried estimate, when the train's TRUST state is fresh
   (updated within `TRIP_PLAN_LIVE_TRUST_MAX_AGE_MINUTES`, 30): the delay
   TRUST last reported, carried flat to the calls ahead. Darwin's forecast
   does not overrule it.
4. Otherwise, with no TRUST state or a stale one, the Push Port forecast
   (`arrival_et`, `departure_et`), as an estimate.

A call the Push Port has cancelled (`darwin_calls.is_cancelled`) gives no
times and is not served (DS-1004), unless TRUST has reported the train
arriving at or leaving it. A leg that boards or alights there is `cancelled`,
its itinerary `liveFeasible: false`, and the plan is searched again without
it. Where Darwin cancels every later call and leaves the train's new last
call uncancelled, no leg can leave from that call, and one can still alight
there. Darwin may instead cancel the booked location and add an arrival-only
(or, for a new start, departure-only) one for the same visit: the one not
cancelled counts.
A call the Push Port has no location for is not known, never cancelled.

A station's departure board that shows the train cancelled says only that
nobody can board there: at the new last stop of a train cut short it reads
"Cancelled" while the train still arrives (distant-signal#464). So with no
Push Port record of the train, a stale one, or the fill switched off, a real
cancellation of an alighting call that only a board shows waits for TRUST.
When the read itself fails, the board counts for alighting too, so a real
journey break is not ended and opened again by one failed read.

A train with no `trains` row at all (TRUST has never seen it) is read too,
and kept only if the Push Port gave it something.

Times are `HH:MM` Europe/London and are dated against the call's own
scheduled instant, so a forecast past midnight and the autumn repeated hour
resolve correctly (`eta_blend::resolve_london_estimate_near`). A call is
found in the Push Port's locations as the platform overlay does
(`pushport_platform::find_call`).

The read is one query per call of `fetch_train_lives_for_plan`, through
`darwin_services_uid_ssd` and `darwin_calls`' primary key, and is skipped for
an empty train list. A failed read is logged and the trains are judged from
TRUST and boards only.

The searches made for a journey (`plan_for_journey`: its alternatives, a
break's suggestions, a regular journey's plan) are the same planner, so they
avoid a call the Push Port has cancelled too. With `results=options` the
re-plan budget can run out on such a train: it is then served marked
cancelled, and never labelled `fastest` or `leavesLatest`.

Not changed: journey feasibility, and the journey breaks and notifications
that follow from it, read trains with `fetch_train_lives`, which asks
the Push Port only whether a train still arrives where a departure board shows
it cancelled, or with `JOURNEY_TIGHT_CONNECTIONS` on
`fetch_train_lives_with_darwin`, which has the Push Port's times too, and its
cancellations only where a departure board agrees; the in-search snapshot
reads no `darwin_calls`.

`TRIP_PLAN_LIVE_DARWIN_ENABLED` (default `true`) turns the Push Port fill
off. `distant_signal_api_trip_plan_darwin_fallback_total{kind="actuals"|"forecasts"}`
counts trains where Darwin filled something in.

## Extra time to change trains (DS-798)

A traveller's own extra minutes to change trains (`users.change_extra_minutes`,
DS-757, 0 to 30) shape the plan too, while `JOURNEY_TIGHT_CONNECTIONS` is on
(the switch the saved journey's judgement needs; off, nothing below applies
and nothing is echoed, though a bad parameter is still a 400).

- **Which value.** `?extraChangeMinutes=0..30`, from any caller, anonymous
  or not: it is the request's own input. Without it, a browser session's
  stored setting (one read of `users` by id, `data::preferences`). Never the
  stored setting for a request with an `Authorization` header (a personal
  token; a delegated client cannot call this route at all) or without a
  session, so a plan cannot reveal the setting to anyone but its owner. The
  parameter wins, `0` included. A failed session or setting read plans
  without it.
- **Where.** At search time, as one more per-request rule in the searches'
  `trip_planner::Restrictions` (`with_change_extra_minutes`): Connection
  Scan, RAPTOR, the arrive-by search, waypoints (their fallback change time
  too), the alternatives and the prefer-operator search all add it to the
  minimum change time of every fresh boarding that is a change, after a
  walk or at a sibling platform group included. The first boarding at the
  origin and staying aboard one train stay free. The cached day graph, the
  interchange data and the in-search snapshot are shared unchanged: nothing
  is keyed by it. A plan with it can have fewer options or arrive later.
- **Live.** The annotation (`interchangeFeasible`, `reliesOnLateDeparture`,
  `liveFeasible`) and the waypoint chain (`departAfter` of a later segment,
  re-plan triggers) charge it on every change, so a change the search
  offered is never judged infeasible on the same times.
- **Echo.** `appliedExtraChangeMinutes` on the response, only when more
  than 0. A request with a session cookie or an `Authorization` header is
  `private, no-store` (`cache_control::default_private`); an anonymous one
  differs only by its URL.
- **Agreement with a saved journey.** A journey planned with E extra
  minutes and saved as planned is `ok` at every change for its owner with
  the same E ([journey-breaks.md](journey-breaks.md), tested in
  `journey_feasibility`'s `planner_consistency`). After a walk the planner
  is the stricter of the two: it charges the walk and then the whole
  minimum change time, where a saved journey needs the larger of the two.
- **Not changed.** A saved journey's alternatives and re-plans
  (`plan_for_journey`) keep applying the owner's setting their own way,
  through the ready time.
