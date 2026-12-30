# Journey breaks and suggestion pushes

Runbook for mid-journey changes (design:
`docs/superpowers/specs/2026-10-22-mid-journey-changes-design.md`).

## What runs where

- **The api** judges journeys and plans alternatives. A journey page read
  (`GET /Journeys/{id}`, by its owner) opens or ends a break at once. With
  `api.journeyBreaks.enabled`, the break sweep (`crates/api/src/journey_break_sweep.rs`)
  also runs every `api.journeyBreaks.intervalSecs` (60) under the advisory
  lock `journey_breaks` (`dslpjbrk`), so one api replica runs it whatever
  `API_BACKGROUND_LOOPS` says. It looks at today's and yesterday's journeys
  with a train leg leaving inside the live window (at most
  `maxJourneysPerTick`; with more, each tick carries on where the last one
  stopped, so they take turns), opens, updates or ends each break, and plans its
  suggestions through its own planning slot (never a user's).
- **The notifier** (ds-workers' `crates/notifier/src/break_notices.rs`) reads open
  breaks with suggestions every `notifier.journeyBreaksPollIntervalSecs`
  (15) and pushes one notice per break, again only when it gets worse. A
  notice is that train's push: the train's own delay, cancel or predicted
  late start push stays quiet for it.

A page read or a sweep takes a while to judge a plan, and the traveller can
take another plan or undo one meanwhile. What it found is written only while it
holds the journey and the plan is still the one it judged; otherwise the next
read or sweep judges the plan there is by then. So an Undo's reopened break
stays the same break, and is not pushed again.

## The kill switch

`api.journeyBreaks.enabled` (default `false`) turns both the sweep and the
notices on or off. Off, the in-app parts still work: the banner on a
journey page, "I missed this train", the alternatives sheet, accept and
Undo. Turning it off stops pushes at the next notifier restart; open breaks
stay until they are acted on, recover or expire (04:00 after the journey's
last service date).

## Opt-outs

- Per user: `notification_preferences.journey_suggestions`
  (`/account/preferences`, "Suggest other trains when a journey breaks").
- Per journey: `journeys.suggestions_muted` ("Stop suggestions for this
  journey" in the sheet).

Either stops the push only; the train's own push then goes out as before.

A dismissed break stays dismissed: while it is the journey's latest
break and the leg has not recovered since, neither a page read nor the
sweep opens a new one for the same cause on the same leg (so it is never
pushed twice). The fingerprint is not compared: it follows the live times,
which move every few minutes. When a page read or the sweep finds the
journey working again (no break detected), it stamps `cleared_at` on the
dismissed break; after that, the same cause on the same leg going wrong
again opens a new break (and may push). A different cause or a different
leg opens a new break at once, and once any new break exists the dismissal
holds nothing back. `cleared_at` needs ds-core's
`20261117110000_journey_breaks_cleared_at.sql` (api after migration).
Nothing is stamped when the journey cannot be judged (no live timings) or
is all travelled: unknown is not healthy.

## "I missed this train"

The traveller's own word that they did not get on a train. It opens no
break; it shows alternatives (`GET /Journeys/{id}/legs/{legId}/alternatives?cause=missed`),
and taking one (`POST .../replace` with `cause: missed`) records the leg as
missed in a revision of its own (reason `replace`, cause `user_missed`,
fault from the data, never from the tap).

**What "travelled" means.** Two facts that used to be one:

- *The train arrived* (`trainArrived`, `LegArrival::arrived`): the train
  reached the leg's alighting station, by `travel_order::train_arrived_sql`
  (TRUST's reported arrival, else the timetabled arrival plus the live delay,
  else plus 30 minutes). It orders the lists, decides a journey is past and
  freezes "Choose another train". A cancelled train is never counted as
  having arrived while the miss window below is open.
- *The miss window is open* (`journey_breaks::miss_window_open`): the leg's
  service date has not yet ended at 04:00 London the next morning (the rule
  that expires breaks). It is the only guard for the causes `missed`,
  `cancelled` and `connection`, whatever the train did. A missed train very
  often runs on to its destination without the traveller, so DS data never
  blocks the request: the traveller is the authority on whether they boarded.

| Request | Refused when | Answer |
|---|---|---|
| alternatives or replace, cause `missed`, `cancelled`, `connection`, or with a break open on the leg | the first leg's window has closed | `409 miss_window_closed` ("It's too late to change this journey.") |
| alternatives or replace, cause `choice` (no break open) | a replaced leg's train has arrived | `409 leg_travelled` ("This leg is already travelled.") |
| revert, repeat, a regular journey's plan | a replaced leg's train has arrived | `409 leg_travelled` |

A replace over several legs (`throughLegId`, or an accepted break's range)
under the window is judged by its first leg only: later legs of the range
that have already run are replaced too and are `not_used` in the earlier
plan, where the whole replace used to be refused.

Where the browser sees the message only, a delegated client sees the code
as well.

The window is judged before anything else about the request: a closed
window is a `409` whatever `from` says (a code that is not a station
included), and a break still open on the leg turns even a free choice
(`cause=choice`, or none) into a window judgement, so it answers
`miss_window_closed`, not `leg_travelled`. The window closes at 04:00
London exactly (03:59 is open).

A replace sent with an `Idempotency-Key` keeps the opaque ids of the legs it
replaced (they are deleted with it) in the stored response, so a retry that
names them by `l_` id, by number or by one then the other is the same
request and replays the first answer. They are never served.

**Where it searches from.** By default the leg's own boarding station,
at the later of "now" and when the traveller could board (the previous
leg's live arrival plus the change time): right for someone who arrived late
at that station. "Ready" is the one the connection rule judges the change
from (`connection.gapMinutes`): after a walk or a Tube ride between the two
trains it is the shifted time, the late train's arrival plus those legs'
planned minutes (`ready_after`), never the walk's planned arrival; so with
three untracked legs between, a train that leaves before the traveller can
get there plus the change time is never offered, to the minute (an
alternative leaving at `ready - 1 minute` is missed). The same time bounds
"earlier" candidates for the leg
(`GET /Journeys/{id}/legs/{legId}/candidates`). `alternatives?from=<CRS>` searches from another station
instead (the traveller is elsewhere); the code must be a station DS knows
(`400 invalid_station` otherwise), the time floor and the searches to the
destination and back onto a later leg are unchanged. The set's
`trigger.originName` stays the leg's boarding station; its `originCrs` and
`originName` are where the search started.

**The original train.** For `cause=connection` or `cause=choice` on a leg
after the first, the leg's own train is offered too while it can still be
caught: it is served, not cancelled, has not left, and leaves at or after the
ready time above (equal is enough, as the connection rule has it). It is the
current plan, so it is identified by its train: the first train of the
suggestion is the leg's own `trainUid` and `serviceDate`; it appears once
(duplicates by train are dropped), ranked like any other. Not for
`missed` or `cancelled`. The response shape is unchanged.

**After midnight.** A search runs on the leg's own service date, on that
date's clock, so one made between 00:00 and 04:00 the next morning (while
the window is open) is at 1440 minutes or more. From there the alternatives
also search the next service date from the same moment and merge the two
plans (`across_midnight` on `ReplanQuery`, as `/Trips/plan?acrossMidnight=true`
plans: the next date's minutes are shifted a day on, so the three searches,
the next departures one by one and the rejoin onto a later leg, work
unchanged). A train of the next date is offered with `serviceDate` of that
date and its real instants; taking it replaces the leg with one dated the
next day, whose own miss window is 04:00 the morning after that date. The
original leg's window decides whether the request is allowed at all, so a
leg dated the next day never makes it, or the ordering of the journey,
wrong. For a missed, cancelled or connection-missed leg the next date is
searched from 20:00 London on the leg's date, not only past midnight
(`EVENING_ROLLOVER_MINUTE`, wall-clock minutes of that date, so it is 20:00
on a clock-change day too), and also at any hour when the leg's own date
has no train left to offer, so a traveller at 23:47 is offered the first
morning trains at once. The next date is searched from its own midnight and
merged by the same rules: the result is ranked and cut to nine as every set
is, so a morning train only appears where no earlier arrival beats it.
"I'd rather choose another train" (`cause=choice`) is unchanged: it crosses
midnight only once the clock has. Only the alternatives' searches ask for
it: the regular journeys plan sweep never crosses midnight. With no
timetable published for the next date it adds nothing.
`distant_signal_api_replan_across_midnight_total{reason}` counts the searches
that loaded the next date's graph, by `past_midnight`, `evening` or
`nothing_left`. Today's graph and tomorrow's are prewarmed
(`prewarm_graphs`), so after midnight the next date is today's and warm;
the date before it is the one that may need building on the first search.

**What the app can show.** The set carries `leg: {departed, arrived}`:
whether the train has left the boarding station (its live departure has
passed) and whether it ran to the alighting station (never for a cancelled
train). They are facts for a soft confirmation ("This train has already
reached X. Only use this if you didn't get on it."), never a refusal. `leg`
is `null` on a break's stored suggestions.

**Undo.** The just-replaced plan can be gone back to for 2 minutes
(`canRevert` on `GET /Journeys/{id}/revisions`, `POST .../revert`). After an
"I missed this train" (revision cause `user_missed`) it stays possible until
the replacement's first new train leaves, but at most an hour after the
change: the mistake ("I didn't actually miss it") is noticed late. A revert
still replaces the replacement under the arrival freeze, so it is refused
once the replacement has run, and it writes a new revision (reason
`revert`), never rewriting history. Any other revision's rule is unchanged:
an earlier plan can be gone back to while its trains are all still to leave.
A revert sent again with its `Idempotency-Key` gets the first answer, even
once the plan can't be gone back to.

**The journey afterwards.** Nothing is stored about the miss itself: a
journey is Past or Upcoming from its current legs. So a Past journey whose
last leg is replaced by a train still to come is Upcoming again, and goes
Past once the replacement arrives. A journey whose legs are all dated before
the window is still frozen. If the traveller takes no other train, nothing
changes: the leg stays as booked (see below).

**Integrity.** Nothing outside DS is touched: Delay Repay is advisory and DS
submits no claim; the booked plan is revision 1, which is append-only from the
moment a train of it has live data, apart from the fate stamp on the leg. The data, not the request, decides fault
(`missed_fault`: the railway's only when the change onto the leg already
broke on live times), so a late miss cannot make a claim. A user-fault miss
moves the compensation baseline to the replacement plan, as any
passenger-fault change does; the booked plan is still stored. The miss is
counted as `api_journey_missed_total{state}` for audit, labelled by what the
train had done when the traveller said so: `before_departure`, `departed`
or `arrived`. DS does not remember a miss when no other train is taken (no
leg-level missed record): the leg stays as booked.

## Tight connections (`JOURNEY_TIGHT_CONNECTIONS`)

Off by default (DS-638); off, a change below the time it needs is `missed`
and opens a `connection_missed` break, as before. On:

| Change | Onward train | State |
|---|---|---|
| gap >= needed, spare >= 3 min (or no worse than booked) | any | `ok` |
| gap >= needed, spare under 3 min and less than booked | any | `atRisk` |
| gap under needed (or negative) | not left, not cancelled | `tight` |
| gap under needed | left (actual departure in TRUST or the Push Port) | `missed` |

Booked below the minimum and no worse than booked stays `atRisk`. A
cancelled onward train is not judged here (`unknown`): the cancellation is
its own break (`cancelled`). The states only get worse as delay grows
(tested).

- **Breaks.** `detect` opens `connection_missed` for `missed` only. A
  `tight` change opens none, so the notifier (which reads break rows and
  needs no change) sends nothing; an open break whose change is now `tight`
  is ended as recovered by the existing path, and at most one break stays
  open per journey. "I missed this train" still counts a `tight` change as
  the railway's fault (the change did not work on live times).
- **Walk and the minimum change time.** After a leg with `transitMode`
  `walk`, the change needs the minimum change time less the walk's planned
  minutes: the larger of the two, not both. The shifted ready time already
  contains the walk. The alternatives' ready time uses the same figure.
  A fixed link between two stations is still charged plus the minimum change
  time, as the trip planner (`/Trips/plan`) does; this work leaves the
  planner's own rule as it is.
- **Extra time to change (DS-757).** A traveller can allow extra minutes
  on top (`users.change_extra_minutes`, 0 to 30, `PUT
  /preferences/change-time`). It applies only with this switch on, to the
  journey's owner alone, and is added to every change that needs time: the
  minimum change time (after a walk, what is left of it), or a fixed link
  plus the minimum change time, plus the extra. Staying on one train stays
  free and a station that allows no interchange is still not judged. It
  moves only what a change needs: `missed` still means the onward train has
  left or is cancelled, so a bigger requirement opens no break; the 3 minute
  spare is measured after the extra; a journey booked with a gap between the
  minimum and the minimum plus the extra reads `atRisk` from the start (the
  "booked below the minimum" rule above). The alternatives' ready time
  carries it (and the 5 minute fallback becomes 5 plus the extra), except
  for the traveller's own original train, which stays offered while it can
  still be caught without the extra. Only the owner's own read of the
  journey uses it (`connection.minimumChangeMinutes` includes it and
  `connection.extraMinutes` names it); a group member, a share link, a
  follower, a delegated client and a personal token read the change without
  it, so nobody can work the setting out. `/Trips/plan` applies it too
  (DS-798), to a session's own plans or with `?extraChangeMinutes=`, at
  search time ([trip-plan-live.md](trip-plan-live.md), "Extra time to
  change trains"), so a journey planned with it and saved reads `ok`.
- **Hysteresis (DS-638).** A change a `connection_missed` break holds
  (the open break's trigger leg, or the journey's latest break when it is a
  `connection_missed` one the traveller dismissed and has not been seen
  recovered from) stays `missed` while it works by less than
  `RECOVERY_MARGIN_MINUTES` (1): at exactly the time it needs it is still
  missed, with a minute to spare it has recovered. So a live estimate
  wobbling by a minute around the minimum (a Darwin or TRUST update) neither
  ends the break as `recovered` nor stamps `cleared_at` on a dismissed one,
  and coming back it opens no new break: one break, one notice. Only a move
  of two minutes changes the state. It applies under this switch only, and
  only once the onward train has left (what `missed` means here): a train
  still there reads `tight` or better and ends the break as before. A page
  read, the sweep and every alternatives or replace request judge with it
  (`journey_breaks::apply_hysteresis`, in `analyse` and on `GET
  /Journeys/{id}`), so the served `connection.state` and the banner agree.
  Off, nothing is read and nothing changes. `ok`, `atRisk` and `tight` have
  no hysteresis: they are not breaks and push nothing, and holding them
  would need the last state stored (a ds-core column), which nothing has.
- **One rounding rule.** Every instant is floored to its whole minute
  before it is compared or subtracted (`journey_feasibility::floor_minute`),
  so a gap, a slack, a walk's planned minutes, a suggestion's delay against
  the booked arrival and the "can still be caught" test are differences of
  whole minutes. It is the live overlay's own rule (a call's delay is
  floored against its whole-minute public time, so a 7.5 minute delay reads
  7; service minutes are floored), which the trip planner works in, so a
  live time on the minute grid reads the same everywhere. It changes
  nothing for times already on whole minutes (every train time is); a time
  with seconds (a walk or Tube leg's planned times) is floored instead of
  its duration being truncated toward zero, which read a gap 20 seconds
  short as 0, not -1.

## Metrics

| Metric | Labels |
|---|---|
| `api_journey_breaks_detected_total` | `cause`, `fault` |
| `api_journey_breaks_resolved_total` | `status` |
| `api_journey_break_suggestions_seconds` | `trigger` (`request`, `sweep`) |
| `api_journey_break_suggestions_total` | `result` (`found`, `none`, `error`) |
| `api_journey_break_opened_total` | `via` (`push`, `in_app`) |
| `api_journey_replan_accepted_total` | `via`, `rank`, `pick`, `fit` |
| `api_journey_missed_total` | `state` (`before_departure`, `departed`, `arrived`) |
| `api_journey_replan_stale_total` | |
| `api_journey_connection_held_total` | (a change the hysteresis kept `missed`, per judgement) |
| `api_journey_breaks_sweep_seconds` | |
| `api_journey_breaks_sweep_left_over` | (a gauge: live journeys beyond `maxJourneysPerTick` at the last tick; 0 when it took them all) |
| `notifier_journey_break_notice_total` | `result` (`sent`, `opt_out`, `muted`, `not_worse`, `acted`, `unconfirmed`, `in_app`) |

## The funnel

Aggregates only; no per-user data leaves the database.

```sql
SELECT date_trunc('week', detected_at) AS week,
       count(*) AS breaks,
       count(*) FILTER (WHERE notified_at IS NOT NULL) AS notified,
       count(*) FILTER (WHERE notified_at IS NOT NULL AND opened_via = 'push') AS opened_from_push,
       count(*) FILTER (WHERE opened_at IS NOT NULL) AS opened,
       count(*) FILTER (WHERE status = 'accepted') AS accepted,
       percentile_cont(0.5) WITHIN GROUP (ORDER BY resolved_at - detected_at)
           FILTER (WHERE status = 'accepted') AS median_time_to_accept,
       count(*) FILTER (WHERE status = 'dismissed') AS dismissed,
       count(*) FILTER (WHERE status = 'recovered') AS recovered
FROM journey_breaks
GROUP BY 1 ORDER BY 1 DESC;

SELECT dismiss_reason, count(*) FROM journey_breaks
WHERE status = 'dismissed' GROUP BY 1 ORDER BY 2 DESC;
```

Success for the first month: at least half of notified breaks opened, and
at least a third of opened breaks accepted.
