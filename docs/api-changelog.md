# API changelog

Changes to the Distant Signal (DS) HTTP API that a client such as DS-MCP
needs to know about. Newest first. Field names are as served (camelCase).

## 2026-12-30: confirming before giving lasting access, and tokens in "Log out everywhere" (DS-1407)

Additive. Nothing changes for a client that sends what it sent before.

**Off by default (`CONFIRM_LASTING_ACCESS_ENABLED`): a recent log-in for new access.**

- `POST /public/account/personal-tokens` and `POST /public/account/connected-apps/{client}`
  can answer `403 {"error": "recent_login_required", "message": "..."}`, as
  `DELETE /public/account` does, with the same 15 minutes. Send the browser to
  `GET /public/auth/login?reauth=1&return_to=<path>` and try again.
- `confirmLastingAccess` in `GET /public/auth/session` says whether it is on. It is
  `false` when logged out.
- The log-in starts a new session, so load the consent page again for a new
  `confirmationToken`. Keep what the person typed in the browser, not in `return_to`.
- Apps that are connected already, their token renewals, disconnecting and revoking
  never ask.
- It stays off for now. A new log-in still ends the person's other sessions and
  connected apps, which making a token mustn't do. DS-1402 changes that first. Until a
  website that knows this refusal is live, people would only see that it didn't work.

**On at once: revoking tokens with "Log out everywhere".**

- `POST /public/auth/logout-everywhere` takes an optional JSON body
  `{"revokePersonalTokens": true}`, which also revokes every personal API token.
  Without it they keep working, as before.
- Its answer has `personalTokensRevoked`, the number revoked. An api from before this
  ignores the body, so offer the option only with this one or later.

## 2026-12-30: how recent a log-in is (DS-1385)

`DELETE /public/account` measures the recent log-in from when the login service says
that the person last logged in there. The request and the answers are unchanged: on
`403 recent_login_required`, send the browser to
`GET /public/auth/login?reauth=1&return_to=<path>` and try again.

- Sessions from before this release need that once.
- `sessions` in the account export has `authenticated_at`, null when it isn't known.

## 2026-12-30: 16 more lines, and 79 stations that were on none (DS-1305)

Data only; no field changes. The catalogue has 271 lines (was 255), so a client that
keeps its own copy of the list should read it again. No line id changes or goes away.

- New: `greater-anglia-ipswich-peterborough`, `gwr-gloucester-worcester`,
  `lnwr-birmingham-liverpool`, `northern-brigg-line`, `northern-crewe-manchester`,
  `northern-ellesmere-port-helsby`, `northern-hull-york`,
  `northern-liverpool-newton-manchester`, `northern-newcastle-chathill`,
  `northern-sheffield-doncaster`, `northern-sheffield-york`,
  `northern-stalybridge-bolton-wigan`, `northern-stoke-manchester`,
  `northern-styal-line`, `southern-wivelsfield-lewes`, `swr-eastleigh-fareham`.
- Three names are longer, as the lines go further: `northern-erewash-valley` (to
  Sheffield), `northern-liverpool-st-helens-wigan` (to Preston) and
  `southern-metro-sutton` (to Epsom).
- A new line has no trains or delay figures until the first timetable after the
  deploy. Other lines' delay figures move then too, as trains count on their own line.
- A custom line saved with operator `LN` or `WM` is read as `LM`, the code that its
  trains and notices have.

## 2026-12-30: moving a journey that went wrong (DS-1362)

`POST /Journeys/{id}/move` with a break open:

- To another day, the new plan becomes the `isCompensationBaseline`, and its `fault` is
  `none`. Its `cause` still says what led to it. Delay Repay used to be worked out against
  the first day, so a cancelled train moved to the next day looked a day late, and
  one moved to the day before looked early even when its train was late. Another day is a
  first departure on another date and more than four hours earlier or later, so the 00:10
  taken for a cancelled 23:50 still counts as late.
- In the plan before, the leg that broke gets its real `fate`, such as `cancelled`. It was
  `not_used`, as the other legs are.

Moves made before this keep what was stored.

## 2026-12-30: a plan is kept once its trains have live data (DS-1362)

Additive: no field changes. A change to a journey used to rewrite its first plan until
the first departure, or until something went wrong. It now does so only while no train
of the plan has live data. After that the change is stored as a new plan and the one
before it is kept, so what happened to its trains can still support a claim.

- Live data is a report that the train is running or cancelled, a forecast, a platform
  or a station board. A cancellation days ahead counts. A change in the timetable
  doesn't.
- So `revisionNo` can be above 1, and `undoRevisionNo` set, before the first departure,
  and `GET /Journeys/{id}/revisions` can list several plans by then.
- A plan we change on a regular journey's day is kept in the same way. The new revision
  has the reason `auto_shift`, no `cause` and the actor `system`.
- Going back to an earlier plan (`POST .../revisions/{no}/revert`) moves
  `isCompensationBaseline` back with it, unless the change undone was the railway's.
- `canRevert` is `false`, and `undoRevisionNo` is `null`, for a plan with a leg that had
  no train or no times: going back to it was always refused.
- `POST /JourneyTemplates/{id}/skip` answers `409` for a day that has had a break or has
  an earlier plan, as skipping it would delete them. The same days stay when a regular
  journey is paused, changed or deleted.
- `GET /Journeys/{id}/repeat` with `basis=booked` plans from the last plan chosen before
  the journey started or went wrong. That is still what the person planned, but it is no
  longer always revision 1.

## 2026-12-30: logging out can end the log-in service's session too (DS-1368)

`POST /auth/logout` can answer `200` with a body, where it was always a `204`. Off by
default (`SSO_BROWSER_LOGOUT_URL`), and then it is still a `204`. Clients that don't
read the answer need no change: the Distant Signal session is over in both cases.

`{"loginServiceLogoutUrl": "https://...", "loginServiceReachable": true}`

- Send the browser (a top-level navigation) to `loginServiceLogoutUrl`. It ends the
  log-in service's session in this browser only and comes back to `/logged-out` on the
  site. Other devices and connected apps are left alone.
- When `loginServiceReachable` is `false`, don't. Tell the person that they are logged
  out of Distant Signal but the log-in service may still remember this browser, and let
  them send the request again: without a session it answers the same.
- Logging out also sends `Cache-Control: no-store` now.

## 2026-12-30: stricter forced log-ins (DS-1363)

`GET /public/auth/login?reauth=1`, the new log-in at our login service that deleting an
account needs. No change to the request.

- A second one could be refused with `login=failed`. It now asks for the log-in again,
  unless the last one was within the past minute.
- It needs a live session when it starts. Without one it redirects to `return_to` with
  `login=failed`: use an ordinary log-in. That session may have ended by the time it
  comes back.
- It has to come back for the account that started it, or it is `login=failed` too.
- The login service has to send an `auth_time`, no more than five minutes ahead of the
  api's clock. A log-in without one used to be accepted.
- `SESSION_RECENT_LOGIN_MINUTES` is at least 2 (it was 1).

Ordinary log-ins are as before.

## 2026-12-30: a log-in can name the option to use (DS-1352)

Additive. `GET /public/auth/login` takes `with`: `discord`, `google`, `microsoft` or
`staff`, spelled exactly so. It is passed on to the login service as `ds_login`, so a
service that knows it can lead straight to that option instead of showing its choice
screen. One that doesn't shows the screen as before.

- Anything else is ignored and starts the ordinary log-in, never an error.
- It works with `return_to`. With `reauth=1` it is ignored: a forced log-in always
  starts at the ordinary screen.
- It is only a hint: the person can still log in another way, and the session doesn't
  say which was used.

## 2026-12-30: old platform walks say which platforms when a journey is repeated or moved (DS-1290)

`GET /Journeys/{id}/repeat` keeps a journey's own walk before its first train and
after its last. One between two platforms of a station that was saved with the same
name at both ends (or a bare code at one) now has each end's code, as new ones do:
"London St Pancras International (SPL)" to "London St Pancras International (STP)".
No fields change.

- The train beside the walk tells one code, and the other is the station's only other
  one of that name. Where it has several, the walk is as it was saved.
- Walks already saved are not changed. A moved journey has the new names.

## 2026-12-30: "Track this journey again" keeps to the limit on changes (DS-1315)

`GET /Journeys/{id}/repeat` on a regular journey's day keeps to `maxChanges` in that
regular journey's `planOptions`: neither `choice` nor `alternatives` has more changes. It
had no effect. A journey, or a usual itinerary, with more changes raises the limit to its
own; so does a usual itinerary for the weekday of the date asked for.

It has a new field, `changeLimit`. Additive. It is the limit when a faster way than
`choice` (or than the first of the `alternatives`, without a `choice`) was left out for
it, else `null`, so with it `reason: "best"` means the quickest way with at most that many
changes. With `no_service` and no `alternatives`, every way that can still be caught has
more changes: say that, not that there is no way there or that the original trains don't
run. Those a journey is shared with get it too, as they do `via`.

It also has `search`, additive too: the `origin` and `destination` it planned between, as
`GET /Trips/plan` takes them, and the regular journey's `planOptions` without `maxChanges`
and `transit`. With them a client can plan the same route without the limit. Only the
journey's owner in the web app gets `planOptions`: it is `null` for those the journey is
shared with and for connected apps. `search` is `null` when `unsupported`.

## 2026-12-30: a regular journey's limit on changes (DS-1306)

`maxChanges` in a regular journey's `planOptions` is now a limit on the plan of each
day: neither `choice` nor `alternatives` in `regularPlan` has more changes. It had no
effect. A day with no way there within it is `no_service`.

A usual itinerary with more changes than that raises the limit to its own. Changes are
counted as `changeCount` counts them: walks and Tube links between stations aren't any.

## 2026-12-30: which journeys "stop tracking" means (DS-1323)

Additive. `DELETE /Train/{trackingId}` takes `journeys`, a comma-separated list of up
to 20 journey ids: only those of the train's own one-leg journeys are deleted. Without
it, all of them are, as before.

A train that a journey with several legs also uses keeps its id when tracking stops,
and tracking it again makes a new journey for the same id. So send the ids the person
was shown (`singleLegJourneyPublicIds`) if the request may be sent twice: the second
one then can't stop the new tracking.

- An empty list deletes no journey. The train itself still goes if no journey uses it.
- An id that names none of the train's own journeys is ignored. One that isn't a
  journey id at all, or more than 20, is a `400`.

## 2026-12-30: a line with no trains today (DS-1299)

A line's status has `noTrains` when the published timetable has no trains for it
today: a once-a-week service, a closed Sunday, engineering work. Additive. It is on
`GET /Line/Mode/{mode}/Status`, `GET /Line/{ids}/Status` and
`GET /StopPoint/{crs}/Disruption`:
`{"date": "2027-01-06", "nextDate": "2027-01-09", "buses": false}`.

- `lineStatuses` is as before: "Good Service" when nothing is reported, else the
  disruption. Say that there are no trains instead of "Good Service", and beside a
  disruption.
- `nextDate` is the next day with trains, up to two weeks ahead. It is absent when we
  don't know it, and for the first moments after a new timetable.
- `buses`: buses run along at least part of the line.
- **Absent doesn't mean that trains run.** It is absent when the line has trains, when
  there is no timetable for the day or it couldn't be read, when no line at all has
  services that day (as 25 December can be), when live reports have seen a train, for
  the first moments after the api starts, and after midnight until the evening's last
  trains are off the line (until noon when we don't know them). It is absent all day
  when one of last night's trains calls after midnight, and when more than half of the
  lines look empty outside Christmas. TfL's own lines and custom lines never have it.
- A day counts as one without trains when none is the line's own and no other train
  or ferry calls at two of its stations.
- It is about the line, not its stations: another line's trains may call at them. Don't
  say that a station has no trains because none of its lines has any.

`GET /StopPoint/{crs}/Disruption?allLines=true` also has the station's lines with
nothing reported, with their "Good Service" status, so that a client can show which of
them have no trains. Without it the answer is as before.

`GET /public/lines/{id}/timetable` has the same field for its `date`, whatever the
filters, on a page without trains. `nextDate` is only there for today.

## 2026-12-30: a second withdrawn train on a regular journey's day (DS-1291)

A day whose `regularPlan.status` is already `no_service` can still have a train of ours
on another leg. When that one is withdrawn from the timetable too, it now comes off its
leg as the first did, also after a break, past the target time, or when every other way
there has left. It stayed on. Its ticket details wait for the leg's next train.

## 2026-12-29: past incidents on a saved line (DS-1257)

Additive, on `GET /public/incidents`. `line` also takes the id of a line the caller
saved, or one shared with a group they are in (`custom-...`), with their session.

- Incidents are matched by the rules that decide the line's status, against its
  stations and operators as they are now. So incidents from before it was saved or
  edited count too.
- Each result has `savedLineMatch`: `places` when the incident names places on the
  line, `operator` when it is about one of its operators as a whole or doesn't say
  where it is. It is `null` in any other search.
- A line without operators only has the incidents whose own operator is unknown, or
  that name two or more places on it.
- A search examines at most 20,000 incidents at a time, and fewer when many are near
  the line. If it stops before the end of the archive, `total` is `null`, the new
  `totalAtLeast` has the matches found so far, and the page can be short or empty but
  still have a `nextCursor`: go on until that is `null`. `totalAtLeast` is `null`
  otherwise.
- `cause` works with it, and `withoutCause` then only counts incidents on the line. It
  is `null` when `totalAtLeast` is set, as they are not all counted.
- Any line the caller may not use is a `400` (`unknown line`), whether or not it
  exists. Answers for a `custom-...` id are `Cache-Control: private, no-store`.
- Each page is matched against the line as it is then. If the line is edited between
  pages, the next page is the edited line's, so start again to have a list and `total`
  that agree. If it is deleted or no longer shared, the next page is the `400`.
- One search by a saved line runs at a time for each person, and a few in all. A request
  that waits three seconds for its turn is a `503` with a `Retry-After`, like
  `/Trips/plan`'s: try again.

## 2026-12-29: a line's timetable opens on last night's service day after midnight (DS-14)

`GET /public/transit/{network}/lines/{line}/timetable` with no `date` used the
calendar day, so just after midnight it answered with a day whose first tram was
hours away. Until 04:00 in London (03:00 for `tfl`) it now uses the day before, from
the hour before now on its clock: at 00:20 on Sunday, `date` is Saturday and the
window is `23:00` to `26:00`. The answer's `date` says which day it is. No fields
change.

- A `from` without a `date` is on that day too: at 00:20, `from=08:00` is yesterday's
  08:00, not the morning to come. Send `date` with `from` to choose the day.
- A request that gives `date` is as before, yesterday's included. `from` and `to`
  still take times past midnight (`from=22:00&to=26:00`), which is how to see an
  evening to its end.
- Manchester Metrolink's trams after midnight are on the evening they end once
  ds-pollers has its own DS-14 change: Friday's last tram, at 01:49 on Saturday, was
  listed at 01:49 on Friday. That goes for this route, the stop boards and
  `GET /Trips/plan`, where they are on `date`'s plan past midnight, as trains are.

## 2026-12-29: how many options to compare (DS-1223)

`GET /Trips/plan?results=options` takes `count`, 1 to 5: how many options to look
for. It was a `400`. Without it nothing changes.

- The options you get without `count` still come first, in the same order: those that
  differ in time and changes, which are never cut, then up to two other routes
  (`{"kind": "alternative", "viaCrs": "SHF"}`). With `count=5` none of them is
  missing. The rest, up to `count`, are in this order, each with its label:
  - `{"kind": "otherOperator", "operators": ["LM"]}`: the longest ride is with that
    operator, not the best option's. It can be on the same line. With `operator`, it
    is another of those asked for.
  - `{"kind": "moreTimeToChange"}`: when every option so far has less than five
    minutes to spare at a change, one with five more. Not once a later train beats
    the best option and has that time too.
  - `{"kind": "laterTrain"}`, or with `arriveBy` `{"kind": "earlierTrain"}`: the
    next departures, or the ones before, to fill the list. They are no other way to
    go, so show them apart.
- A later train leaves and arrives after the best option (an earlier one, before
  it), within four hours of it. It takes at most half as long again, or 20 minutes
  longer if that is more, and never over 90 minutes longer. So there can be fewer
  than `count`. With a TfL stop at an end, it is also within two hours of the time
  asked for, as the waits for its trains are worked out for that long.
- A train that beats the best option of the search is the best one itself: it has
  `fastest` (`leavesLatest`), not `laterTrain` (`earlierTrain`). An option has at
  most one of `alternative`, `otherOperator`, `moreTimeToChange`, `laterTrain` and
  `earlierTrain`, and each can come with `fewestChanges` or `operatorOnly`. The
  first three can come with `fastest` or `leavesLatest` too.
- `count` is in the answer. The options are in the order above, not by departure,
  and there is no `resumeFrom`.
- It can be used with `waypoints`, `via`, `acrossMidnight` and the operator filters,
  and without a time. It is a `400` with `alternatives=false` or `direct`.
- `preferOperator`'s option is one of the `count`. When those that differ in time and
  changes fill it, the option is left out and `preferOperatorResult` is `noRoom`, a
  new value.
- The extra searches stop after a time budget (`TRIP_PLAN_COMPARE_BUDGET_MS`, 1,500
  unless set), and the answer has what they found. A live re-plan has its own.
- Only `TRIP_PLAN_COMPARE_SLOTS` (2 unless set) of the `TRIP_PLAN_SLOTS` plans that
  run at once can have a `count` with `results=options`. When they are busy the
  answer is the same `503` as when every slot is.

## 2026-12-29: walks between two platforms of one station (DS-1267)

A walk or transfer between two codes of one station, such as St Pancras's `SPL` and
`STP`, had the same name at both ends. Where the api makes such a leg (another way
after a missed train, and a regular journey's day), `originName` and
`destinationName` now have the code after the name, as the website saves them:
"London St Pancras International (SPL)" to "London St Pancras International (STP)".
Show it as a change of platforms at that station.

- A walk between two stations has their names as before. Legs already saved keep the
  names they have.
- `firstOriginName` and `lastDestinationName`, in `GET /Journeys/mine` and the lists
  of shared journeys, have the station's name alone when the first or last leg is
  such a walk. So does the calendar feed. Name a journey from these.

## 2026-12-29: one person's changes at the same moment (DS-1227, DS-1228)

- Sharing a train with a group, renaming or untracking one, picking a leg's train,
  adding a leg before another, saving a leg's ticket or pausing a regular journey, at
  the same moment as another change to a journey that uses the train, could be a
  `500`. Each now waits for the other.
- When the account was just deleted, these are a `401` ("session expired or
  unknown"), with or without an `Idempotency-Key`: adding or changing a time-away
  period, making a journey (`POST /Journeys`, `/Journeys/itinerary` and
  `/Journeys/irish-train`) or a regular one (`POST /JourneyTemplates`), and tracking
  a train (`POST /Train/track` and `/Train/by-uid/{uid}/{date}/track`).
  `POST /Journeys/{id}/legs/{legId}/train` is a `404`. Most were a `500`; changing a
  time-away period and adding a leg without a key were a `404`.

## 2026-12-29: a journey changed during a pause (DS-1233)

Accepting a suggestion on a regular journey's day, or moving the day, while the
regular journey was being paused could be a `500` for either. Both now go through.

## 2026-12-29: a break read during a replan or an Undo (DS-1229)

`GET /Journeys/{id}` overlapping a replan no longer answers without `openBreak` and
with a `revisionCount` of 0. A break that an Undo opened again keeps its id. A read
that had started before the Undo could end it, and a new one with another id followed.

## 2026-12-29: what caused an incident (DS-1255)

`GET /public/incidents` and `GET /public/incidents/{id}` have a new field, `cause`, such
as `signal_failure`, `train_fault` or `flooding`. Additive.

- It is read by software from the operator's text, so present it as that, not as an
  official finding. `null` means the cause isn't known: the text gives none, or gives one
  outside the list. Say nothing then. A client should also say nothing for a value it
  doesn't know, as the list may grow.
- An incident where a person was hit by a train is an `emergency_services_incident`, in
  the field, the filter and the counts. Only its own text says more.
- `GET /public/incidents?cause=` filters by it, as a comma-separated "any of". `none`
  finds incidents with no known cause. Any other value is a `400`.
- With `cause`, the first page has `withoutCause`: how many incidents match the other
  filters but have no known cause, so a client can say what the filter leaves out. It is
  `null` without `cause`, when `cause` includes `none` (they are in the results), and on
  later pages, like `total`.

## 2026-12-29: `GET /Trips/plan` names its stations (DS-1224)

A plan has `stationNames`, from station code to name, so a client needn't look each
code up: `{"BTN": "Brighton", "SPL": "London St Pancras International"}`. Additive.

- It covers the codes in `segments` (ends, legs and `noResultReason.values`), `via`,
  an `alternative` label's `viaCrs` and every `matchedCrs`. A choice (`KGX|EUS`) has
  a name for each station. A station group (`group:LON`) and a TfL or tram stop's id
  have none: stops are named where they are given. Nor do codes that are only in
  `avoid`, `avoidStop`, `avoidChange`, `stationGroups` or the candidates in
  `access`.
- A platform code has its station's name. `GET /public/stations?q=SPL` answers with
  the station (`STP`), so a client that looked for `SPL` itself found nothing.
- A code with no name is left out. The whole field is absent only when the names
  could not be read in about a second.

## 2026-12-29: which timetable a pending repeat waits for (DS-1219)

`GET /Journeys/{id}/repeat` has a new field, `missing`: when `status` is `pending`,
the timetables that don't have the day, else an empty list. Each has

- `network`: the Tube, DLR or tram network, as a leg's `transitNetwork`, or `null`
  for trains;
- `reason`: `not_out_yet` (it doesn't go as far as that day yet, so an earlier date
  may do), `ended` (its last day has gone and there is no newer one, so another
  date won't help) or `absent` (there is none, or it has nothing on that day but has
  later ones, so a later date may do).

More than one can be missing. A journey with only Tube, DLR or tram rides needs the
trains' timetable for the day too, so it can have `network: null` as well. The list is also empty when a timetable couldn't be
read, so keep a general sentence for `pending`. Nothing else changes.

## 2026-12-29: legs changed on a regular journey's day (DS-1226)

A leg its owner adds to, edits on or deletes from a day of a regular journey (`POST`,
`PUT` and `DELETE` under `/Journeys/{id}/legs`) stays as they left it. No fields change.

- The day's plan takes the place of the day's own legs only, and an added leg keeps its
  id and its place among them. It was dropped. `POST /Journeys/{id}/regular-plan/accept`
  does the same.
- A deleted leg isn't planned again. The options in `regularPlan` are without it (their
  `legs`, `departure`, `arrival` and `changeCount`), so an accept saves what they show.
  An option that goes another way than what is left of the day isn't one of them.
- Adding, editing or deleting a leg can change the options, and then `plannedAt`: read
  the journey again before an accept, which is a 409 `plan_changed` with the old one. When
  the choice itself no longer goes, `status` is `pending` for a few minutes, until the day
  is planned again. While `committed`, `choice` and `reason` can now be `null`.
- `status` is also `no_service` when no option goes with what is left of the day. A train
  we chose that is then withdrawn from the timetable comes off its leg, which is
  `unmatched` again. A day with no leg of its own left isn't planned.
- That goes for any day, edited or not, also once its plan has broken, and an open break
  then ends, and also once its target time has passed. It stayed on. A day on which its owner
  replaced one of our trains is left alone, as is a train a break says is cancelled, and a
  day they said they aren't travelling on.
- The withdrawn train's ticket details are kept, and go on the leg's next train, ours or the
  one they pick.
- Pausing the regular journey and time away keep an edited day. They deleted it.

## 2026-12-29: repeat a journey with no train (DS-1216)

`GET /Journeys/{id}/repeat` plans a journey that has a Tube, DLR or tram ride saved
with its timetable link (`transitNetwork`) and no train. It answered `unsupported:
"transit"`. No fields change.

- `reason` is `best`, as there is no usual train: `choice` is the way that arrives
  first, leaving at or after `time`. `choice` and `alternatives` may have no
  `train` leg. A client should offer them to save all the same: `POST
  /Journeys/itinerary` and `POST /Journeys/{id}/move` take them.
- The operators, vias, avoids and changes of the regular journey it came from are for
  trains, and aren't applied to it.
- `status: "pending"` can also mean that the ride's network has no timetable for the
  day.
- `unsupported: "transit"` is now only for a journey that starts or ends at a stop
  whose timetable isn't available any more.
- A journey with only buses, walks, or rides saved without their timetable is still
  `unsupported: "incomplete"`.

## 2026-12-29: a regular journey's day moved to a way with no train (DS-1217)

A day of a regular journey that its owner moved (`POST /Journeys/{id}/move`), or
replaced before it started (`POST /Journeys/{id}/legs/{legId}/replace`), stays as
they left it even when the new way has no train. The day's plan put the usual
trains back, and pausing the regular journey or time away deleted the day. Both
already kept a day with a train the owner picked. No fields change.

## 2026-12-29: requests during an account deletion (DS-1213)

- A change to a journey whose account is deleted while it runs is a `404`. It could
  be a `500`, or make the deletion one. This covers "Run now" (`POST
  /JourneyTemplates/{id}/materialize`), a move, a replan or an undo without an
  `Idempotency-Key`, adding, editing or deleting a leg, picking its train, deleting a
  journey (a delegated client's too) or saving it again, untracking or renaming a
  train, saving a leg's ticket, changing time away, and sharing a train, a journey or
  a custom line with a group. A new invite link is refused as for someone who isn't
  an admin.
- Saving a leg's ticket (`PUT /Journeys/{id}/legs/{legId}/ticket`) is also a `404`
  when the leg's train is untracked or changed for another while it runs. It was a
  `500`.
- `DELETE /public/account` that meets another request of the same user at the
  wrong moment is run once more before it answers. It could be a `500`.

## 2026-12-29: a missed train and an Undo sent again (DS-1214)

`POST /Journeys/{id}/legs/{legId}/replace` and `POST
/Journeys/{id}/revisions/{no}/revert` with an `Idempotency-Key` give a retry the
first answer before any other check. A retried replace with `cause: "missed"` and
no break open was a `404`, as its leg was gone, and a retried revert could be a
`409` `revision_gone`. A request without a key, or for a journey that isn't the
caller's, is answered as before, except that a replace on such a journey is a
`404` before its legs are checked (it could be a `400`).

`POST /Journeys/{id}/replan/accept` does the same: a retry after an Undo had opened
the break again could be a `404` or a `409`. A revert that can't open the break again
changes nothing. It answered `500` with the plan already gone back.

## 2026-12-29: a saved ride on the first day of a closure (DS-1215)

A saved Tube, DLR or tram leg's `timetable.state` is `noService` on the first day
its line is closed. It was `notInTimetable`, as the day before's service was
counted. The day is now the service day the leg's planned time belongs to: before
04:00, and for as long after it as a night service goes on, the day before's. So a
ride just after midnight is `noService` when the day before was closed, even if the
line runs again that morning.

## 2026-12-29: a save sent again is safe (DS-1204, DS-1207)

For a client that didn't get the answer to a save and sends it again. All
additive: a request without an `Idempotency-Key` works as before.

- **More routes take an `Idempotency-Key`**: `POST /Journeys`, `POST
  /Journeys/{id}/legs`, `POST /JourneyTemplates` and `POST /Journeys/{id}/move`,
  with the rules of `POST /Journeys/itinerary`. It is optional, 1 to 200 visible
  ASCII characters, the user's own across every route, and kept for 24 hours. The
  same request again gets the first answer and makes nothing more. When the first
  is still running, the second waits for it and gets its answer. The same key with
  another body, or on another route, is a `409` (a sentence, as these routes'
  errors are). A refused request leaves its key unused.
- "The same body" on the first three routes means the same JSON. The order of the
  fields doesn't matter, but a field left out is not the same as one sent as
  `null`. For `POST /Journeys/{id}/legs` the journey and `before` count too.
- **A retry after a delete saves the journey again.** A key whose journey was
  deleted is unused again. `POST /Journeys/itinerary` answered a retry with the id
  of a journey that no longer existed. It now saves a new one, for a delegated
  client too, with this body or another. The same goes for `POST /Journeys`, for a
  regular journey, and for a leg that was deleted or replaced (`POST
  /Journeys/{id}/legs`). So drop a key once its answer has arrived, and don't send
  it again after the user deletes what it saved. A new save counts towards the
  caps like any other. A move or a leg for a journey that was deleted is a `404`.
- **A regular journey with a return** is never made twice by a retry, and the
  answer never names a half that is gone. When only the return was deleted, the
  answer has the outbound one, with `returnTemplateId` and
  `returnTemplatePublicId` `null`, and the return is not made again. When only the
  outbound one was deleted, it alone is made again. It is linked to the return
  that is still there when that has no other pair by now and still runs the other
  way on the same days, dates and bank holidays. When it differs, or is paused,
  the two are not linked, and changing one leaves the other as it is. The answer
  names the return either way. The key with another body is a `409` while either is
  there.
- **`503` when the wait is too long.** A request with a key waits about two
  seconds for another one that holds the same key or journey. After that it is the
  usual `503`, with `"error": "service_unavailable"`, `"retryable": true` and
  `Retry-After`. This request saved nothing, but the one it waited for may have, so
  send it again with the same key. It applies to `POST /Journeys/itinerary` and
  the replan routes too, which waited without such a limit.
- A request with a key whose account is deleted while it runs is a `401`, or a
  `404` for a move or a replan, not a `500`.
- **A move keeps a ride the timetable doesn't have.** `POST /Journeys/{id}/move`
  answered `400` for a Tube, DLR or tram leg whose `transitNetwork`,
  `transitLineId` or stop ids are well formed but not in our data. It now saves
  the leg without its timetable, by the same rules as `POST
  /Journeys/itinerary` (below), and its answer has `timetableNotSaved`: a list of
  `{legPublicId, reason}`, with the reasons given there. It is absent when there
  are none. `POST /Journeys/{id}/legs/{legId}/replace` still refuses such a ride.
- A retried move without a key still works, but it writes over anything changed
  since the first one, and once a journey has had a break it adds a second
  revision, whose Undo goes back to the first move. After the new plan has started
  it is a `409`. With a key, none of that happens.
- Of two different moves of a journey at once, the second is a `409` ("This
  journey's plan changed; reload the journey."), as the plan it would replace is
  no longer there. It was often a `404`.

## 2026-12-29: repeat and move a journey with a Tube, DLR or tram ride (DS-1195)

`GET /Journeys/{id}/repeat` now plans a journey that has a train and a ride
saved with its timetable link (`transitNetwork`), or that came from a regular
journey planned with `transit=true`. It answered `unsupported: "transit"`
before. A journey with neither gets the same answer as before.

- The plan runs from the first train or such ride to the last one. The untracked
  legs before and after are kept and moved, as before.
- `choice` and `alternatives` have the rides as `untracked` legs, with three new
  fields as `POST /Journeys/itinerary` and `POST /Journeys/{id}/move` take them:
  `transitNetwork`, `transitLineId` (without the network in front) and `headsign`.
  They are left out when a leg has none. A client that drops them still saves a
  valid leg, without its timetable. The same optional fields are in the types of
  a regular journey's plan and of a journey's alternatives, which don't have
  such rides yet.
- `originalTime` and the default `time` are the first ride's. That is the first
  train's, as before, unless a Tube, DLR or tram ride comes first.
- `reason: "usual"` means the same trains. The rides to and from them may be
  other ones.
- When the way through the usual changes finds none of the usual trains, the way
  without them may be planned too. `choice` is then the one with the same operator
  near the usual time, else the one that arrives first, and the other one's comes
  first in `alternatives`.
- A `time` before 04:00 also looks at the trains and Tubes of the service date
  before, which are still running then.
- With a ride, a way that leaves over two hours after `time` and after the night
  (04:00) is not a `choice`. When there is nothing before it, `status` is
  `no_service`, which now means that nothing suitable leaves before the night
  ends, not that there is no way at all. The ways found are in `alternatives`, and
  clients should show them. A long wait by day is still `planned`.
- An option may have no train, when a Tube, DLR or tram is quicker all the way.
- `unsupported: "transit"` now means a journey with rides and no train, or one
  that starts or ends at a stop we no longer have a timetable for. When only the
  chosen date has no timetable for that stop, `status` is `pending`. So it is when
  nothing suitable is found and a ride between two trains has no timetable for
  that date; any other ways found are in `alternatives` then too.

## 2026-12-29: save a journey with no train (DS-1195)

Two changes to `POST /Journeys/itinerary`. A request that worked before gets
the same answer.

- **No train needed.** An itinerary now needs at least one train, Tube, DLR or
  tram leg (`transitMode` `tube`, `dlr` or `tram`), not at least one train. When
  it has no train leg, the answer's `trackingId` and `trackingPublicId` are
  `null`. They are never `null` when there is one. Walks, buses and other modes
  alone are still `400 invalid_itinerary`.
- **A ride the timetable no longer has is saved.** When a Tube, DLR or tram
  leg's `transitNetwork`, `transitLineId` or stop ids are well formed but not in
  our data at the moment, the leg is saved without `transitNetwork`,
  `transitLineId` and `headsign`, instead of the whole itinerary being a `400`.
  Its leg in the answer then has `timetableNotSaved`, absent otherwise:
  - `network_unavailable`: the network is unknown or has no timetable now
  - `line_unknown`: the line isn't in the network's timetable
  - `stop_unknown`: a stop isn't known. That stop id is left out too, and the
    names stay. A leg sent with stop ids and no `transitNetwork` can have this
    too. It is also the reason when a tram network is switched off, and the only
    one given when the network or line is unknown as well.
- An unknown stop is still a `400` when its place name (`originName` or
  `destinationName`) wasn't sent, as nothing would say where that end is. It is
  also still a `400` on a `metro` leg.
- Malformed values are still a `400`: a line id with its network in front
  (`tfl:victoria`), a missing line or stop id, a `headsign` over 100 characters,
  or a network on a leg that isn't Tube, DLR or tram.
- A retry with the same `Idempotency-Key` and body gets the first answer,
  `timetableNotSaved` included, even if the timetable has the ride by then. To
  link it, save again with a new key. A `400` leaves the key unused, so it can
  be sent again with a corrected body.
- `POST /Journeys`, `POST /Journeys/{id}/legs`, `POST
  /Journeys/{id}/legs/{legId}/replace` and `POST /Journeys/{id}/move` still
  answer `400` for such a ride or stop (a move no longer does, see above).
- The calendar event of a journey with no train ends when its last leg does.
  Before, it had an end only with a single leg.

## 2026-12-28: the next few departures in one plan (DS-1068)

`GET /Trips/plan` takes `results=departures`, for a list of departures instead
of one journey. **Off unless `TRIP_PLAN_DEPARTURES` is true**, and then refused
with the same `400` as before. Nothing changes for any other request.

It serves the next `count` sensible departures (1 to 8, 5 unless asked) after
`departAfter`, or the last ones that arrive by `arriveBy`, in departure order.
It works with waypoints, `via`, the avoid lists, `operator`, `avoidOperator`,
`acrossMidnight`, `live` and a TfL stop at either end. `maxChanges` is a hard
limit with the default of `results=options`, and the same limit on waypoints
and vias applies. `direct` and `preferOperator` are `400`s.

- A journey is left out when another leaves no earlier, arrives no later and
  has no more changes, or when one already listed with as many changes leaves up
  to 5 minutes before it and arrives no later. A direct train is never left out
  for either, so a stopping train that a faster one overtakes is listed.
- A walk or a Tube ride that isn't running yet is waited for, first or on the
  way, as a train is. A transfer can then start later than the leg before it
  ends. It has no times of its own, so take when it ends from the next leg or
  from the journey's `arrival`, not from its `minutes`. Every other kind of plan
  still takes such a ride at once or not at all, so it can find nothing where
  this finds a journey.
- A walk or a Tube ride with no train can start at any time, so each page it
  is found for lists it once, as near the time asked for as it can be: first
  (`arriveBy`: last). A quicker train later on is still listed. The walk is not
  one of the `count`, so drop it from every page but the first.
- `count` is echoed. More are served when several leave (`arriveBy`: arrive) in
  the same minute as the last, so that a page never splits them.
- Up to two other routes come after the departures, in the same aligned lists.
  Their `labels` hold `{"kind": "alternative", "viaCrs": ...}`; every other
  journey's `labels` are `[]`. They are on top of `count` and not in departure
  order. `alternatives=false` turns them off: use it for every page but the
  first.
- A page covers four hours of the day (`TRIP_PLAN_DEPARTURES_PAGE_MINUTES`, 240
  unless set) from `departAfter`, or up to `arriveBy`, so it can have fewer than
  `count`. It then lists the first departure after them too (arrive by: the last
  one before), if the search has already found it, and `resumeFrom` goes on from
  past that. It isn't listed when it leaves (`arriveBy`: arrives) in the same
  minute as others and they would make more than `count`, nor with a TfL stop at
  an end: the next page has it. With no departure in the four hours, the page
  goes on to the first one after and ends there. A walk or a Tube ride with no
  train is not a departure here. However few there are, a page with a
  `resumeFrom` is not the last, and one without it is: nothing is left within
  the two days it can ask about. The page after a `resumeFrom` can still turn
  out to be empty. An empty page with no `resumeFrom` is the end. With
  `acrossMidnight` a page can be empty and have one, when what one date has left
  is worse than a later train of the other's: go on from it.
- `resumeFrom` means what it does with `count` (below): the `departAfter`
  (`arriveBy` for an arrive-by plan) and `dayOffset` of the next page, absent
  when nothing more is left. There is also none when the next page would start
  two days or more after `date`: ask again with a later `date`. Use it rather
  than a time worked out from the journeys: the search can know of a later
  departure with others still to be found before it. With `acrossMidnight`, keep
  that while `resumeFrom.dayOffset` is 1 and drop it otherwise.
- For the first page the other way, ask as for `results=options`: `arriveBy` a
  minute before the earliest arrival, or `departAfter` a minute after the last
  departure, of the journeys not labelled `alternative` that take a train. That
  page has a `resumeFrom` of its own.
- **Paging can still miss a journey**, in these cases:
  - Where a walk or a Tube ride goes the whole way, a train that would save less
    than 5 minutes on it. With a waypoint or a `via` it can be one that saves
    more, in the minutes when the ride stops running or starts to take longer.
  - Paging back, one that left before the first page's time and arrives after the
    first of its journeys does, if it has fewer changes than that or is a direct
    train that was overtaken: it is on neither page. Asking from an earlier
    `departAfter` lists it.
  - With a waypoint or a `via`, a direct train that is overtaken.
  - With `acrossMidnight`, one that leaves up to 5 minutes after another and
    arrives no sooner, if it has more changes.
  - With a TfL stop at an end and a ride that goes the whole way, one more than
    two hours from the time asked for, when no train is found in those two
    hours. The ride is judged on the waits at the time asked for, so one that
    only a longer wait would make worth taking can leave before the train the
    page goes on to. With no such train, the page has the ride alone. It has a
    `resumeFrom` and `searchCutShort` if a train could beat the ride with 15
    minutes more to wait, and neither if none could. With a waypoint or a
    `via` too, nothing tells when a train could beat the ride: the page goes
    no further than the two hours, and has both fields while trains still run.
  - One whose live times change between two requests.
- `searchCutShort` is `true` when the search stopped at a limit before it had
  `count`, and absent otherwise. It is absent when the page's four hours are
  over, as that is a whole page. The limits are a time budget for the whole
  request (`TRIP_PLAN_DEPARTURES_BUDGET_MS`, 2,000 unless set), a number of
  searches, and, with a TfL stop at an end, two hours from the time asked for
  once it has a train: the waits for its trains are worked out for that long. So
  with a TfL stop it only means that there is more to come, not that the search
  ran out of time. What it found is served, which can be nothing. `resumeFrom`
  goes on from there.
- A journey that no longer works on live times is planned again once, as with
  `results=options`, but only if as much of the budget is left as the first plan
  took, and never for a shorter page. Otherwise it stays on the page with
  `liveFeasible: false`.
- Only `TRIP_PLAN_DEPARTURES_SLOTS` (2 unless set) of the `TRIP_PLAN_SLOTS` plans
  that run at once can be of this kind. When they are busy the answer is the
  same `503` as when every slot is, while other plans still run.
- With it on, the `400` for an unknown `results` names `departures` too.
- Live times move between two requests, so drop a journey on trains already
  shown.

One request counts once against the rate limit, and reads live data once for
all its journeys.

## 2026-12-28: a later search moves on past the last journey (DS-1067)

Fixes to `GET /Trips/plan`, and one new field, `resumeFrom`. Asking again from a minute after the
`journeys[].departure` last served now finds the next journey, on every kind of
plan. The searches made for a journey (its alternatives and re-plans, a regular
journey's plan) use the same code.

- A late train that leaves before `departAfter` is no longer offered. The first
  search uses the delay TRUST last reported. When a station board or an actual
  time then said the train left sooner, it was served at that time, before the
  one asked for, and every later search found it again. It is now
  `liveFeasible: false`, which plans again without it, within the re-plans
  already allowed (`live.replans`). If they run out, it can still be served,
  marked `false`.
- A journey that starts with a transfer leaves as late as still makes its first
  train, as one from a TfL stop already did. `journeys[].departure` and
  `totalDurationMinutes` count from then, not from `departAfter`, so both the
  time and the duration can change for such a journey. `extraChangeMinutes` is
  allowed for, from a TfL stop as well. `count` listed one such train several
  times, each a minute on; it now lists each train once, and a route that is
  only a walk or a Tube ride once.
- An arrive-by journey that starts with a transfer sets off for the departure
  its first train's leg shows. When that train was less late than TRUST last
  said, `journeys[].departure` was later than that: too late to make it.
- A train leg more than three hours ahead now has its `live` when the search
  used that train's delay, so the leg explains the journey's times. Before, it
  was `null` there.
- `journeys[].departure` stays within the hours of the walk or Tube ride it
  starts with, from a TfL stop as well, and before the time that ride starts to
  take longer. A walk to a waypoint also leaves just in time for the train after
  it.
- Not changed: an `arriveBy` search only takes a walk or a Tube ride that runs
  at the last minute it could start for the train. When it has stopped by then,
  that train isn't found by that ride, though another route may still be
  offered.
- `count` no longer ends at a journey that is only a walk or a Tube ride. It
  lists that once and looks up to an hour further, five minutes at a time, for a
  train that beats it, even when it has filled the list. A regular journey's
  daily plan steps past one too, within its six searches.
- `count` with `direct=all` lists no direct train past the point the search for
  connections got to in the time allowed. The list can be shorter than `count`
  with more still to find.
- New: `resumeFrom` (`{time, dayOffset}`), with `count` only. It is the
  `departAfter` (`arriveBy` for an arrive-by plan) and `dayOffset` of the next
  page, past everything this one searched. It is absent when nothing more is
  left on the service date: no journey, or, where a walk or a Tube ride is
  always possible, no train that could beat it. That is judged generously, so
  the last few pages can be empty. A page at any time of day can list only the
  walk, or a journey again, or be empty, and still have one. When nothing is
  found because the only ride away from the origin has stopped for the night,
  it is when that ride starts again. It can still be absent too early when the
  ride that has stopped comes after a train.

To page with `count`, use `resumeFrom`. Otherwise ask with `departAfter` a
minute after a journey's departure, or `arriveBy` a minute before its arrival.
With `results=options`, step from the journey that arrives first (`arriveBy`:
that leaves last), not from the last to leave: an option with fewer changes can
leave hours later, with other journeys between.
From a journey that is only a walk or a Tube ride, step a few minutes: it can
start at any time, so a minute on finds it again.

## 2026-12-25: a candidate that waits over midnight arrives on its own day (DS-987)

A fix, no new fields. On `GET /Journeys/{id}/legs/{legId}/candidates`,
`legDestinationArrivalDayOffset` is now the arrival's day. A train that arrives
at the leg's destination before midnight and leaves it after had the
departure's day there, so its arrival read as a day late. A client that built
`bookedArrival` from it had the pick refused with a `422`. Its `live` times and
the terminus's `destinationArrivalDayOffset` are unchanged.

## 2026-12-25: a leg's stop with an unconfirmed cancellation

`GET /Journeys/{id}` and the shared-journey read gain an optional
`unconfirmedSkip` on each leg (`originSkipped`, `destinationSkipped`, the
shape of `legSkip`): an early report says the train will not call there and
nothing else agrees yet. It is for display only. No break, revision or
notification comes from it; once confirmed, `legSkip` or a break says so and
the field is left out. On a train that calls twice it is about the leg's own
call. A whole train that only the early report cancels sets both flags.
The mark also goes once the train has run or the call is over an hour past.
Off unless `JOURNEY_UNCONFIRMED_SKIP_ENABLED` is true, and the field is
left out entirely while it is off.

## 2026-12-25: the station board keeps room for upcoming trains (DS-1015)

A change of meaning, no new fields. On `GET /public/stations/{crs}/board`, both
boards:

- Late trains (booked before now) take at most half of the rows asked for,
  rounded up. Before, they came first and could fill the board. When there are
  too few upcoming trains to fill the rest, late ones still do.
- When not all of them fit, the late trains with the soonest `expected` are
  kept, then "delayed, time unknown", then `overdue`, then cancelled ones and
  ones with no live data. Rows are still in booked order.
- With `limit=1` the row is a late train only when one has an `expected` time,
  or when nothing is upcoming.
- `hasMore` is also `true` when only late trains were left out, so the rows not
  shown can be before the ones shown as well as after.

## 2026-12-25: a National Rail incident that never ends has no `toDate`

No shape change. An incident period whose end the National Rail feed gives as
a date in the year 9999 now has `toDate: null` and `isNow: true`, as a period
with no end already did. Before, that date was sent as it came. This is so
wherever such a period is served: the incident reads and the `validityPeriods`
of a line. A start in that year is always sent as 9999-01-01T00:00:00Z.

This comes with `poller-incidents`, not with an api build:
Distant-Signal/ds-pollers build
`build.51777645336-42dc54f41f8a3b82fcd8df37af30b04eb188c5cd` or later
(ds-pollers #54). The feed is not known to send such a date. DS-MCP: no change
needed if it already reads `toDate: null` as no known end.

## 2026-12-25: a TfL status that never ends has no `toDate`

No shape change. On a TfL line, a `validityPeriods` entry whose end TfL gives
as a date in the year 9999 now has `toDate: null`, as an entry with no end
already did. Before, that date was sent as it came. A start in that year is
always sent as 9999-01-01T00:00:00Z.

This comes with `poller-tfl`, not with an api build: Distant-Signal/ds-pollers
build `build.51734030868-841a5a2f95570ecbf4804a3a5e0378cfeab28be4` or later
(ds-pollers #52). TfL is not known to send such a date. DS-MCP: no change
needed if it already reads `toDate: null` as no known end.

## 2026-12-25: a journey's row follows the traveller to the next leg (distant-signal#471)

A change of meaning, no new fields. A list row shows a journey by one leg, and
that leg now moves on when the traveller does.

**The current leg** is the earliest leg that isn't over, else the last leg. A
leg is over:

- for a train, once the traveller has arrived at the leg's own destination
  (`arrivedAtDestination` on `GET /Journeys/{id}`: a report or a recorded
  outcome, never a forecast), even if the train runs on; with no such evidence,
  once the train is `completed`, unless its call at that destination was
  cancelled;
- for an untracked leg, once its planned arrival has passed, as before.

A leg whose train was cancelled before the traveller got there stays the current
one until the plan is changed. So does a leg with no train picked.

`GET /Journeys/mine` showed a train's leg until that train was `completed` at the
end of its run. These fields are the current leg's, so they now change to the
next leg earlier: `legId`, `legPublicId`, `originCrs`, `originName`,
`destinationCrs`, `destinationName`, `serviceDate`, `matchMode`,
`trainSubscriptionId`, `trainSubscriptionPublicId`, `resolutionStatus`, `status`,
`delayMinutes`, `delayBasis`, `delayProvisional`, `trainDetail`, `snapshotAt`,
`kind`, `transitMode`, `lineName`, `plannedDeparture`, `plannedArrival`,
`untrackedStatus`, `trackingPhase`, `firstReportExpectedAt`, `cancellation` and
`irishTrain`. A row whose `status` was `en_route` can turn to the next train's
status, or to `null` on a walk. Don't read the row as "this train is still
running". The first and last ends, `legCount`, `trainLegCount`,
`unmatchedLegCount`, `travelled`, `departsAt` and the order of the list are
unchanged.

Three counts change for a leg that the traveller has arrived on and whose train
is then cancelled beyond their stop. It worked, so it is now left out of
`cancelledLegCount` and counted in `finishedLegCount` and `startedLegCount`.
This holds for a journey of one leg too, though its row's own `status` is still
the train's, `cancelled`. `finishedLegCount` still goes by the clock when no
arrival is reported, so it can count a leg that is still the current one.

`finalArrivalDelayMinutes` is no longer `null` when the last train was cancelled
beyond the traveller's stop after they had arrived on it: it is the delay they
arrived with, never provisional. It is still `null` when that train was cancelled
before they arrived. The calendar feed's Delay Repay reminder goes by this delay
for such a journey, and no longer calls its train cancelled.

`GET /groups/{id}/journeys` and `GET /groups/shared-journeys` stayed on the
journey's first train leg, whatever happened. They now show the current leg by
the same rule, with one difference: a walk or a Tube ride before the first train
is left out. While the traveller is still on it, `GET /Journeys/mine` shows it
and the group lists already show the train. This changes `trainUid`, `status`,
the delay and `pin*` fields, `resolutionStatus`, `serviceMode`, `liveTracking`,
`trackingPhase`, `firstReportExpectedAt`, `irishTrain`, `trainDetail`,
`snapshotAt`, `arrivedAtDestination`, `arrivedAt`, `legServiceDate` and `kind`
with its planned times. `kind: "untracked"` no longer means that the journey has
no train: it can be the walk between two, or after the last. `serviceDate` is
still the journey's first leg's date.

## 2026-12-24: a leg remembers which call was picked (DS-987)

For a train that calls twice at a leg's origin or destination. All additive.

- New optional `bookedDeparture` and `bookedArrival` (RFC 3339) on
  `POST /Journeys/{id}/legs/{legId}/train`, on a `knownTrain` leg of
  `POST /Journeys` and `POST /Journeys/{id}/legs`, and on a train leg of
  `POST /Journeys/itinerary`, `POST /Journeys/{id}/legs/{legId}/replace` and
  the "Move this journey" save. They are the timetabled times of the calls
  picked, as the train's row or the plan showed them, never live times. Either
  may be sent alone. In the hour that repeats when the clocks go back, either
  reading of a time is accepted.
- `422` when the train makes no such calls in that order, or does not let
  passengers on or off there (itinerary code `train_does_not_call_then`), and
  when the leg names no stations (`booked_call_needs_stations`). A train with
  no published timetable is accepted, and the times are not kept.
- The calls picked come before the window, the pinned departure and the first
  call in the rule below, wherever a leg is judged. A call at exactly the time
  stored comes first. After a retiming they count only while they are clearly
  one of the train's calls.
- An older api refuses a body with the two fields on the itinerary, replace and
  "Move this journey" saves (they allow no unknown field), and ignores them
  elsewhere. Send them only once the api is known to have them.
- Picking a train without the two fields clears the ones stored. There is no
  other way to change them on a saved leg.
- `GET /Journeys/{id}`: each leg has `calls`, `{ boardStop, alightStop,
  departure, arrival }`: which entries of `trackedTrainState.journeyStops`
  (from 0) the leg boards and ends at, and their timetabled times. `null`
  when the train calls once at each station, or its calls are not held.
- `GET /public/account/export`: each journey leg gains `booked_departure` and
  `booked_arrival`. `GET /Journeys/recently-deleted` legs gain
  `bookedDeparture` and `bookedArrival`, which "Save again" puts back while
  the train still makes those calls.
- `GET /Journeys/{id}/revisions`: a leg's booked times are those of the call
  picked, at the time it had when that revision was written. A retiming does
  not change a revision already written, so the time to leave follows it only
  once a new revision is written. Going back to an earlier plan does not bring
  the choice back.

## 2026-12-24: a leg ends at one call on a train that calls twice (DS-987)

A change of meaning, no new fields. On a train that calls twice at a leg's
origin or destination, everything about the leg's end is now read at one
call: `arrivedAtDestination`, `arrivedAt`, `trackedTrainState.delayMinutes`,
`delayRepay`, `connection` (`GET /Journeys/{id}`), the group journey rows and
`GET /Journeys/reliability`. Before, the arrival was the latest one reported at
the station, so it moved when the train came back.

- The leg boards at the only call inside its departure window, else the one the
  pinned departure names (among the window's calls first), else the first; it
  ends at the first call after that where passengers can get off. A pinned
  departure still names its call after the train is retimed, unless the retiming
  puts another call at exactly that minute.
- No arrival is claimed from another call. When the train did not make the
  leg's call (it ran through, or Darwin cancelled it and the train has reported
  beyond it), `arrivedAtDestination` is `false` and `delayRepay.outcome` is
  `notReached`, even if the train calls there later. When it is not clear which
  call was cancelled, or which one a report is for, nothing is claimed.
- The delay is against that call's own public time.
- `delayRepay.boardingActualDeparture` and `boardingDelayMinutes` are from the
  call the leg boards at.
- With no timetable held for the train, the old rule stands.
- `GET /Journeys/{id}/legs/{legId}/candidates` (`legDestinationArrival` and the
  arrival window) uses the first call too, where it gave the terminus time for
  a train that also ends at the station.

Outcomes already recorded for finished legs are not rewritten, and an arrival
already recorded stays an arrival, except a recorded cancellation with a delay,
which needs a report at the leg's own call. A call the train did not make is
recorded once the service date is past and three hours after it was booked, so a
late report still counts. So is a call with nothing reported on a train that has
finished, as not known: `arrivedAtDestination` is `false` while the train's data
is held, and after that `true` with no delay or time, as for any leg with no
known outcome. While a train's data is held, a recent
finished leg's delay is read afresh from its own call, so the delay it shows can
change.

## 2026-12-24: station board rows say what they are (DS-1015)

Two new fields on every row of `GET /public/stations/{crs}/board`, departures
and arrivals: `serviceMode` (`train`, `replacementBus`, `bus` or `ferry`) and
`liveTracking` (`false` for anything but a train), as on the train search.
Unlike there, **both are left out when what the service is is unknown** (its
mode is not published yet or could not be read): do not read that as a train.
Where the mode is unknown, headcode `0B00` still gives `bus` (a replacement bus
then reads as `bus` too) and `0S00` gives `ferry`.
A row of unknown mode keeps its platform. A bus or ferry no longer shows one:
`platform` is `null` and `platformStatus` `none`.

## 2026-12-24: the station board keeps late trains (DS-1015)

One new field and a change of meaning. On `GET /public/stations/{crs}/board`,
both boards:

- A train running late stays until it leaves (arrives), however long ago it
  was booked, up to 12 hours. Before, it went 15 minutes after its booked time.
  Rows are still in booked order, so late trains come first.
- Just after midnight the trains booked before it are there too.
- A train whose forecast time has passed with no report stays up to 5 minutes,
  where it went at once. It has `expected` and `delayMinutes` `null` and
  `status` `delayed` if it was late, else `booked`; never `onTime`.
- New `overdue` (boolean): `true` on those rows, `false` on all others. A
  `booked` row with `overdue` `false` has no live data.
- A train Darwin has seen at a later stop, or whose service it has closed, goes
  at once, even with a forecast here still ahead.
- `delayMinutes` is right across a clock change, where it was an hour out.
- "Delayed, time unknown" stays up to 2 hours after the booked time, where it
  was 15 minutes.
- A train cancelled while running late stays, as `cancelled`, until 5 minutes
  past its last forecast. If it was "delayed, time unknown", it stays until then
  or 30 minutes after its booked time, whichever is later.

Other cancelled trains and trains with no live data stay as long as before.

## 2026-12-24: a date before 4713 BC is a 400

A bad date that used to get a server error. A date the database cannot hold,
one before 4713 BC such as `-9999-01-01`, is now
`400 That date is too far in the past.` on every route that looks it up or
saves it, where it was a 500:

- `date` on `GET /public/lines/{id}/schedule`, `/trains` and `/timetable`, and
  on `GET /Trips/plan`;
- `date` on `GET /public/transit/{network}/lines/{line}` and its `/timetable`,
  and on `/stops/{stop}` and its `/departures`, for a network whose timetable
  gives no first day (otherwise such a date is outside the timetable, as
  before);
- the date in `GET /Train/by-uid/{trainUid}/{date}` and
  `GET /public/island-of-ireland/trains/{trainCode}/{date}`;
- `serviceDate` on the journey leg candidates and on the routes that add a
  journey, a leg or an itinerary;
- `startsOn` on a saved regular journey, and the date of a skip, an extra date
  or a journey made from it;
- `departureDate` on a leg's ticket saved from a Wallet pass.

No other date is answered differently.

## 2026-12-24: one Wallet pass read at a time per user (DS-1016)

`POST /Journeys/{id}/legs/{legId}/ticket/pkpass` answers `429` while the
same user's previous upload is still being read. It has a `Retry-After`
header, as every 429 does, and a plain-text message, as the route's other
errors do.

## 2026-12-24: getting off where a cut-short train now ends still works (DS-1004)

A bug fix, no new fields (distant-signal#464). At the new last stop of a train
cut short, the station's departure board shows it cancelled, though it still
arrives. A leg that alights there read as cancelled: on `GET /Trips/plan`
(`live.cancelled`, `liveFeasible: false`), and on a saved journey, which could
open a false `part_cancelled` break and send a notification. A departure board
now rules out boarding only.

Alighting is ruled out by TRUST, or by Darwin's own record of the call. A saved
journey uses that record only where a departure board shows the train cancelled
too, so no `part_cancelled` break is opened that was not opened before. The
change after such a leg is now judged, where it was `unknown`, so a journey
whose next train cannot be made from the new last stop can open a
`connection_missed` break.

If Darwin has no record of the train, has a stale one, or
`TRIP_PLAN_LIVE_DARWIN_ENABLED=false`, a departure board on its own no longer
marks an alighting call cancelled: that waits for TRUST. If reading Darwin's
record fails, the board still counts, as before.

## 2026-12-24: `GET /Trips/plan` knows the calls Darwin has cancelled (DS-1004)

A change of meaning, no new fields. A train leg that boards or alights at a
call Darwin's Push Port has cancelled is now `live.cancelled: true` and
`live.status: "Cancelled"`, with `liveFeasible: false` on its itinerary, and
the plan is searched again without it, as for a train TRUST has cancelled.
Before, such a leg read as running unless TRUST or a station board said
otherwise. It includes boarding at the last call a part-cancelled train still
makes, as every call after it is cancelled. Getting off there still works.

`live.reason` stays `null` when only the Push Port says so. A call Darwin does
not know, or one TRUST has reported the train at, is not cancelled by this.
Nor is a call Darwin has cancelled and replaced with an arrival-only or
departure-only one, where a train now ends or starts; a stop's
`platformStatus` follows the same match, so it is no longer `cancelled` there
for that reason.

The other searches of the planner follow the same rule: a journey's
alternatives, a break's suggestions and a regular journey's plan no longer
offer such a train. When a journey is judged broken, or a change missed, is
unchanged.

With `results=options`, a journey with a cancelled train is no longer
labelled `fastest` or `leavesLatest`: the best one without a cancelled train
is, and when every one has a cancelled train none is.

`TRIP_PLAN_LIVE_DARWIN_ENABLED=false` turns the Push Port's cancellations off
with its times.

## 2026-12-24: group journey rows carry their leg's date (DS-989)

One new field, no change of meaning. Each row of `GET /groups/{id}/journeys`
and `GET /groups/shared-journeys` has `legServiceDate` (`"YYYY-MM-DD"`), the
service date of the leg the row summarises: the journey's first train leg,
else its first leg. It is the date the row's train, delay and tracking phase
are read for. `serviceDate` stays the journey's first leg's date, which is
earlier when, say, a walk late in the evening leads to a train after
midnight. A train that runs past midnight keeps the date it started on, so an
earlier `legServiceDate` alone does not mean the train has finished: check
`status` too (`en_route` is still running). It is never `null`: a journey
always has a leg. The other fields are unchanged.

## 2026-12-20: a part-cancelled train is cancelled where it no longer leaves (DS-1003)

A change of meaning, no new fields. Darwin cancels a part-cancelled service
call by call and leaves the last call it still runs uncancelled. On
`GET /public/stations/{crs}/board` with `board=departures`, a row whose
service has a later public call, every one of them cancelled, is now
`status: "cancelled"` (`isCancelled: true`, no platform), where it read as
running: the train reaches the station but leaves for nowhere. The arrivals
board is unchanged, as that train does arrive. The late-start prediction
check on journey legs reads the same call, so at such a call it no longer
counts Darwin's forecast and keeps the prediction, as it already does at a
fully cancelled call.

## 2026-12-18: group journey rows judge the leg like the page (DS-981)

A change of meaning and two new fields. `GET /groups/{id}/journeys` and
`GET /groups/shared-journeys` summarise a journey by its first train leg.
They measured that leg's `delayMinutes` at the subscription's pin
destination, often the train's terminus, so a member whose leg ended before
the train did read the delay at a stop they never reach. They now judge the
leg as `GET /Journeys/{id}` does (the 2026-12-16 and 2026-12-17 entries
below, one shared rule, `data::leg_arrival`):

- `delayMinutes`, `delayBasis` and `delayProvisional` are the delay at the
  leg's own destination (the leg's code, else the pin's, else the train's),
  measured only with the evidence of arrival there after boarding (an
  ARRIVAL; a DEPARTURE for a leg that is not a loop and does not end at its
  train's origin), a trusted recorded outcome (the evidence, a `completed`
  train or settled data) otherwise, or else the running delay as a
  forecast (`delayProvisional: true`, `delayBasis` `working`). A leg whose
  train row is gone is served a recorded outcome other than a cancellation;
  a recorded cancellation is trusted only with arrival evidence (which a
  pruned train cannot give) or the leg's kept copy, so a pruned leg recorded
  as cancelled with a delay shows that delay only when the copy was kept, as
  on the page.
- New on each row: `arrivedAtDestination` (bool) and `arrivedAt` (the
  arrival report's time, `null` before it, for a departure and for a leg
  recorded without one), the same as on a journey page's `legs[]`. `status`
  is still the train's own, so a train cancelled after the passenger got
  off reads `cancelled` with `arrivedAtDestination: true`.
- Unchanged: the `pin*` fields still name the subscription's pin; the rows
  carry no `delayRepay`, ticket or share token; an untracked leg or one with
  no matched train has no delay. `GET /groups/{id}/trains` and
  `GET /groups/shared-trains` are about the sharer's tracked train, not a
  journey leg, and keep the delay at the sharer's pin destination.
- Known differences from the page: a pruned leg dated the same day as the
  read, with a plain recorded outcome, shows that outcome on a row (the
  leg-snapshot contract) where the page, which trusts a record only with
  evidence, a finished train or settled data, shows none; dated before
  today they agree. A pruned leg's `status` on a row is the recorded
  outcome's, where the page's is `null` without a copy. The row's
  `serviceDate` is still the journey's first leg's date, as before; the
  tracking phase, service mode, Irish-train and delay lookups now use the
  summarised leg's train subscription's date (as the page's tracked state
  has it), and an Irish train takes its board state
  before the leg is judged, as on the page.
- Cost: one extra batched read of the legs' recorded outcomes and one
  evidence lookup per distinct leg (index-driven on
  `train_movement_events (trains_id, received_at)`), however many groups
  and members share a journey.

## 2026-12-17: the reliability rollup judges arrival like the page (DS-966)

A change of meaning and one new field (`delayProvisional` on each of
`trains[]`). `GET /Journeys/reliability` makes the same arrival and delay
judgement for each train leg as `GET /Journeys/{id}` and its `delayRepay` do
(the 2026-12-16 and 2026-12-17 entries below), closing the gap noted under
DS-964. (`notReached` is still decided by the rollup's own simpler rule:
cancelled with no measured delay.)

- `trains[].delayProvisional` is `true` when `delayMinutes` is the train's
  running delay, a forecast, not a measured one (a leg not recorded, or
  recorded without the evidence). A client counting punctuality should use
  only legs with `delayProvisional: false`.

- A delay is final (`trains[].delayMinutes` of a `recorded` leg, and a
  journey's `isMeasured: true` and `provisional: false`) only with the
  evidence the train got to the leg's destination after boarding: an
  ARRIVAL there, or, for a leg that is not a loop and does not end at its
  train's origin, a DEPARTURE. Without it the leg's delay is the train's
  running delay, `provisional: true`, `isMeasured: false`.
- A recorded outcome (`recorded: true`) is trusted only with that evidence,
  a `completed` train, or settled data (the train's data gone and the date
  past, or the date over a day old). So a row the sweep recorded from a
  circle leg's own departure before the fix of 2026-12-17 reads as an
  unrecorded leg (`recorded: false`, a forecast) while its train is held
  and younger than that, as it does on the page.
- A recorded cancellation that carries a delay (cancelled after the
  passenger got off) is a final estimate only with the evidence, as on
  the page. With the train's data held it is `notReached` (the rollup's
  own rule; the page may serve no outcome for a train cancelled `EN ROUTE`
  at or after the destination, e.g. a circle leg ending at the train's
  origin). After the data is pruned it still counts as a cancelled train
  (`cancelled: true`, `delayMinutes` `null`), but its journey has no
  estimate and is not `notReached`: whether it got there is not known.
- Unchanged: thresholds and wording; a recorded
  cancellation with no delay is still `notReached`; a leg whose train is
  gone is read from its record alone.
- Limit: a circle row recorded on the origin departure stays as recorded
  once its date is over a day old (settled data is trusted, as on the
  page), unless the train's arrival report is still held, which then
  supplies the measured delay.

## 2026-12-17: Delay Repay on a leg needs the evidence of arrival (DS-964)

A change of meaning, no new fields. `delayRepay` on a train leg of
`GET /Journeys/{id}` (the owner's read; a share link or group member gets
none) used to measure the delay at the leg's destination with any TRUST
report there, and `outcome` `departedOnly` ("the delay is final, measured
on that departure") with any departure there. For a loop or circle leg (the
destination is the leg's origin or the train's origin, or a stop the train
calls at twice) that report was the train's own departure from the start,
so a leg could read `departedOnly` with that departure's delay while the
passenger was still on the way, for as long as the train was held (about 30
days). `delayRepay` now uses the evidence of arrival the journey page and
the outcome sweep use (2026-12-16 and 2026-12-17 above):

- `outcome` `arrived` or `departedOnly`, and a measured (`provisional:
  false`) `delayMinutes`, only with the evidence: an ARRIVAL at the leg's
  destination after boarding, or, for a leg that is not a loop and does not
  end at its train's origin, a DEPARTURE there. A leg whose recorded
  outcome is trusted, or whose train has finished, is `arrived` as the page
  judges it (a recorded outcome without a delay stays `null`).
- Without it the leg is not reached yet: `outcome` is `null` and
  `delayMinutes` the train's running delay, `provisional: true`
  (`delayBasis` `working`), so the estimate is the projection; a train
  cancelled before the destination is still `notReached`.
- `delayRepay`'s `delayMinutes` and `provisional` equal the leg's
  `trackedTrainState.delayMinutes` and `delayProvisional`. The claim
  thresholds and wording are unchanged.
- A recorded cancellation that carries a delay (cancelled after the
  passenger got off) is `arrived` only with the evidence, as on the page,
  so such a leg whose train data has been pruned reads `outcome` `null`
  with no delay until it is corrected. In plain words: after the 30-day
  prune, a leg recorded as cancelled with a delay reads `outcome` `null`;
  claim windows are 28 days, so no entitlement is lost, and the claim link
  is always shown.
- A completed train whose destination never reports goes from "N minutes
  late so far" (provisional) to no delay once the sweep records the leg
  (no delay, not cancelled). Accepted: it matches the page, and the claim
  link is always shown.
- The guarantee that `delayRepay` and the page agree covers
  `GET /Journeys/{id}`; `GET /Journeys/reliability` makes the same arrival
  and delay judgement from the entry above (DS-966).
- Limits: those of the 2026-12-16
  entry (a station visited twice uses the first origin departure), and a
  train cancelled `EN ROUTE` is placed against the destination's first
  call, so a circle leg's mid-loop cancellation can read `null` rather
  than `notReached`.

## 2026-12-17: a leg's recorded outcome needs the evidence of arrival (DS-959)

A change of meaning, no new fields. The hourly sweep that records a train
leg's final outcome (`finalArrivalDelayMinutes`, `finalTrainCancelled`, and
so a journey's history, Delay Repay claims and a leg's snapshot) used to
record the delay as soon as the train had any measured report at the leg's
destination. For a loop or circle leg (the destination is the leg's origin
or the train's origin, or a stop the train calls at twice) that report was
the train's own departure from the start, so the leg was recorded shortly
after that departure with that delay, long before the passenger arrived; a
cancelled train was recorded the same way. A delay is now recorded only on
the evidence of arrival the journey page uses: an ARRIVAL at the leg's
destination after boarding, or, for a leg that is not a loop and does not
end at its train's origin, a DEPARTURE there. Without it a `completed` or
two-day-old leg is still recorded, with no delay, and a train cancelled
before the destination is recorded as cancelled with no delay; one
cancelled after the passenger got off keeps the measured delay. A leg's
outcome is still written once. Rows already recorded are not rewritten.

## 2026-12-16: journey detail legs are judged at the leg's own destination (DS-954)

A change of meaning, plus two additive fields. On `GET /Journeys/{id}`, its
share-link twin `GET /Journeys/shared/{token}` and a group member's read of a
journey, each leg's `trackedTrainState.delayMinutes` (with `delayBasis` and
`delayProvisional`) used to be measured at the subscription's PIN
destination, which can be a later stop than the one the passenger gets off
at (a leg Euston to Milton Keynes on a train pinned to Stafford showed the
forecast to Stafford, hours after the passenger arrived). It is now measured
at the LEG's destination: the leg's own `destinationCrs`, else the pin, else
the train's. A leg with no destination anywhere is unchanged. The rule, in
order:

1. The leg's outcome is recorded (`final_recorded_at`), is not a
   cancellation with no delay, and can be trusted: the evidence in rule 2
   exists, or the train is `completed`, or its data is settled (the
   train's data is gone and the service date is past, or the service date
   is over a day old). "Before today" alone is not enough: the hourly
   sweep can record a leg on a departure from a loop's start, and an
   overnight train is still running after midnight. A recorded
   cancellation is trusted only with the rule 2 evidence. Then
   `delayMinutes` is the delay measured at the destination when the
   evidence gives one, else the recorded delay (`delayBasis: "public"`,
   `delayProvisional: false`), or `null` when none was recorded, never a
   forecast to another stop. A recorded `completed` train with no delay
   counts as arrived (the train is over). This holds after the train's
   data is pruned (about 30 days), which is how an old leg is served.
2. The evidence of arrival, a TRUST report at the leg's destination made
   after the leg's boarding (later than the train's earliest departure
   from the leg's origin; with none reported, later than the
   subscription's scheduled departure where the leg boards at the
   subscription's own origin) and already made: an arrival, with
   `delayMinutes` that arrival's variation against the public timetable,
   not provisional; or, for a leg that is not a loop and does not end at
   its train's origin, a departure from there (some stations report only
   that), with `arrivedAt` `null`. A loop leg, or one ending at its
   train's origin, needs the real arrival. Limits: with no reported origin
   departure and a leg not boarding at the subscription's origin, nothing
   bounds the boarding below; a station visited twice uses the first
   origin departure.
3. Otherwise `delayMinutes` is the live forecast at the leg's destination,
   `delayProvisional: true`, as before. A delay measured without the
   evidence above (a loop's own departure, a report before boarding) is
   not served as measured: it is the train's running delay,
   `delayBasis: "working"`, provisional.

Each leg is judged on its own ends, so two legs on one tracked train do not
share an answer. New on each leg in the response, additive (always present, so DS-MCP and
other clients that model the response as a closed type must add both):

- `arrivedAtDestination` (bool): rule 1 or 2 held, with or without the
  train's data. It does not wait for the
  train to finish: the whole train may still be `en_route`, or be cancelled
  beyond the leg's destination, and the leg has still arrived (the train's
  `status` stays the whole train's). `false` for an untracked leg, one
  with no destination, and one with no matched train and no trusted
  recorded outcome.
- `arrivedAt` (ISO 8601 or `null`): when TRUST reported the arrival at the
  leg's destination; `null` before it and for a leg recorded without one.

A cancelled train that reported an arrival at the leg's destination before
the cancellation is not a cancelled leg: the journey page's break logic
and the break sweep no longer treat it as one. Clients should read a finished leg from
`arrivedAtDestination`, not from the whole train's `status` being
`completed`. Not changed: `GET /groups/{id}/journeys` and
`GET /groups/shared-journeys` still measure at the first train leg's pin
destination (see the table below); `GET /Journeys/mine` already used the
current leg's destination.

## 2026-12-16: `GET /public/freshness` reports station samples and timetable publishes (DS-945)

Additive. Two new fields, each an ISO 8601 timestamp or `null`, in the
endpoint's existing snake_case:

- `station_samples`: when the LDBWS station samples (the delay and
  cancellation data on every station board) last arrived. From the
  `ingest_freshness` marker with source `station-samples`, the "data as of"
  time of the newest applied snapshot.
- `timetables_published`: when the trip planner's timetable data was last
  published, `MAX(completed_at)` of `schedule_reference_publishes`. A row is
  written when a whole delivery has finished publishing and is updated if
  the same delivery is published again, so the value can move forward
  without a new timetable. Unlike `schedule_feed`, which is when the CIF
  file arrived, this is when the derived tables the planner searches
  became current. It is a different clock from the
  `DistantSignalScheduleReferencePublishStale` alert (the delivery's own
  timestamp) and the same read as the planner graph cache's
  `latest_schedule_publish`.

Both are `null` until the source first reports; after that the last time,
however old. `station_samples` is at most 2 minutes in the future (the
writer's clamp): treat a future value as "just now". A client built against
an older api sees the fields absent, so treat `undefined` and `null` alike.
No existing value changes; three doc comments were corrected
(`schedule_feed` is the newest `schedule_feed_ingests.delivered_at`, not a
`/private` push; `tfl` is the `tfl` marker, not `line_status.computed_at`;
`corpus` is `GREATEST(MAX(delivered_at), MAX(redelivered_at))`, a
redelivery time that can read younger than the weekly extract). DS-MCP: no change needed.

## 2026-12-15: `GET /public/freshness` reports the Darwin Push Port (DS-939)

Additive. One new field, an ISO 8601 timestamp or `null`, in the endpoint's
existing snake_case:

- `darwin_pushport`: when live train data last arrived from the Darwin Push
  Port (the newest Darwin message time, from the same marker as the station
  board's `liveDataAsOf`).

`null` until the feed first reports; after that the last message time,
however old (at most 2 minutes in the future: treat a future value as "just
now"). A client built against an older api sees the field absent, so treat
`undefined` and `null` alike. DS-MCP: no change needed.

## 2026-12-14: planner station groups can run in shadow (DS-937)

No new fields, values or breaking change. `TRIP_PLAN_STATION_GROUPS` (off by
default) now also takes `shadow`: `GET /Trips/plan` is answered exactly as
with the flag off, and for a sampled fraction of requests
(`TRIP_PLAN_STATION_GROUPS_SHADOW_SAMPLE`, default 0, so none) the api plans
again in the background with the groups and only counts how the two differ.
Clients need nothing. See docs/trip-planner-station-groups.md.

## 2026-12-11: station board `liveDataAvailable` and `liveDataAsOf` (DS-921)

Additive. `GET /public/stations/{crs}/board` gains two fields:

- `liveDataAvailable` (boolean, always present): `false` when the Darwin feed
  has been silent past a limit (15 minutes; 90 minutes inside the 02:00-03:00
  UTC nightly quiet window), so `booked` rows mean "no live word" rather than
  "nothing wrong". Always `true` until the owner turns
  `STATION_BOARD_LIVE_STALE_NOTE` on. A client built against an older api
  treats an absent field as `true`.
- `liveDataAsOf` (optional RFC 3339 UTC string): the newest Darwin message time,
  present only with the note on and a marker to report.

No row changes. See docs/station-board.md, "Live data note".

## 2026-12-11: station board `inbound` platforms can come from Darwin's live links (DS-914)

No new fields, values or breaking change. Behind `STATION_BOARD_DARWIN_TURNAROUND`
(default `off`; `shadow` only counts): a `likely` platform with `platformBasis`
`inbound` may now rest on Darwin's own next-working association, so more
unannounced departures get a predicted platform (the unit's arrival platform),
and a unit arriving at a different platform from the timetable's is followed.
Same labelling as before: `likely`, never `confirmed`, and a platform Darwin
hides is never shown. Clients need nothing; keep labelling `likely` as a
prediction.

## 2026-12-11: `GET /Journeys/{id}/legs/{legId}/candidates` runs in train-day order and past midnight

Additive field, plus a fix to ordering. Rows (`results` and `earlier`) carry
`dayOffset`: `0`, or `1` for a departure after the service date's midnight
that is still the same train day (the same `dayOffset` the other schedule
rows serve). Pages now run in train-day order, `(dayOffset, scheduled, uid)`,
as `/public/trains/search` does, so a "later" page carries on past midnight
instead of stopping (the cursor holds the day offset; a cursor from before
still works).

- **Before.** The list ordered and paged on the time of day alone, so a
  00:30 departure of the service date (`dayOffset` 1) sorted before the
  morning's first train, and a `departAfter` of 22:00 or a cursor after 23:50
  could never reach it.
- **Bounds.** `departAfter` bounds the day's own clock (a departure after
  midnight passes any such bound); `departBefore` ends the day at that time,
  so a search with an end time never reaches past midnight. With no end time
  the list runs to the last departure of the service date, never into the
  next service date.
- No client change is required: a client that ignores `dayOffset` sees the
  after-midnight trains last.

## 2026-12-11: `GET /Journeys/{id}/legs/{leg}/candidates` rows carry `live` (DS-915)

Additive. Each row of `results` and `earlier` has a new `live` field, the same
object `/public/trains/search` rows carry (`LineTrainSummaryLive`: `status`,
`delayMinutes`, `delayProvisional`, `cancelled`, `cancelReason`,
`lastReportedLocation`), or `null` when nothing live is known for the train on
the search's service date (a future day, a train not yet running).

- **The delay is the train's own**, as at its last report, not a forecast for
  this leg's stations: a client that shows an expected time adds it to the
  booked one and should call it expected.
- **No platform or per-station times yet.** The row still has booked times
  only; a platform and Darwin's forecast at the leg's stations are a later
  addition.
- A failed live read leaves `live` `null`; the list is never refused for it.
- **`predictedStart`** (same object as the train view's, DS-127), on the same
  rows: a late start predicted from the incoming working, `null` unless the
  train has no TRUST report yet, is within 3 hours of departure, and the
  previous working's delay exceeds the booked turnaround. Unlike the train
  view it is also `null` when Darwin already forecasts this departure (its
  forecast supersedes it). With `confidence` medium or high it has
  `lateMinutes`; show it as a hedged "might start late", never as an
  expected time. One batched read per page (`predict_for_trains`).

## 2026-12-11: `GET /Journeys/{id}` lists the groups the journey is shared into (DS-638)

Additive. `JourneyDetailResponse` gains `sharedWithGroups`, an array of
`{ id, name }` (the same `LineGroupRef` as a custom line's), alphabetical.

- **Owner only.** Empty (`[]`, never absent) for a fellow group member, a
  share-link visitor and a delegated caller, so nobody learns which other
  groups the owner shared the journey into. It lists only groups the owner
  is still a member of.
- **Nothing else changed.** Sharing is still `POST /groups/{id}/journeys`
  (idempotent, `204`) and unsharing `DELETE /groups/{id}/journeys/{journeyId}`
  (the sharer or a group admin or owner, `204`, `404` when not shared); both
  take the journey's `publicId`. A client can now offer only the groups not
  in `sharedWithGroups` and an unshare for each that is.

## 2026-12-04: `/Trips/plan` default `maxChanges` raised from 4 to 8, and configurable (DS-638)

No new fields and no breaking change. Behaviour only: with `results=options`,
an omitted or empty `maxChanges` is now 8 (was 4), because real cross-country
journeys were found that need more than 5 changes. The hard ceiling stays 12
and an explicit `maxChanges` is used exactly as sent.

- **Same answers where one was found.** A search that already succeeded
  returns the same itineraries: the Pareto set only adds a change when it
  arrives strictly earlier. The extra headroom matters only for a journey
  that found nothing at 4 (`cappedByMaxChanges: true` with no itinerary),
  or an extra option that is faster for more changes. On prod's timetable
  measured on 2026-10-24, no answer differed between caps 6 and 16 and the
  most changes in any answer was 6. A caller that wants the old behaviour
  sends `maxChanges=4`.
- **Echoed.** The top-level `maxChanges` is still the value used; an
  omitted one now echoes 8 (or less, below).
- **Search-size guard.** The guard is unchanged (`(waypoints + 1) * (2 *
  vias + 1) * (maxChanges + 2)` at most 252 by default), so an omitted
  `maxChanges` with many waypoints and vias steps down from 8 towards 2
  until it fits, and never fails where it fitted before. Waypoints that
  keep the full default of 8: all 20 with no vias, 7 with 1 via, 4 with 2
  vias, 2 with 3 vias (at 4: 20, 13, 7 and 5).
- **`results=fastest` is unchanged.** Its omitted `maxChanges` stays 4: it
  is only the `exceedsRecommendedChanges` threshold there, so the flag still
  means "more than 4 changes".
- **Journey replans** (`plan_suggestions`) search with the larger of the
  train legs being replaced and the configured default, so they also get 8.
- **Setting.** `TRIP_PLAN_DEFAULT_MAX_CHANGES` (chart value
  `api.tripPlanDefaultMaxChanges`, unset means the code default 8) sets the
  default for an omitted `maxChanges`. It is read once at startup and
  clamped to 2..=12; an unparseable value logs a warning and uses 8. It is
  listed in `--print-config-defaults` (default `8`). Setting `4` restores the
  previous default.
- **Error text.** The 400 for an out-of-range `maxChanges` names the
  configured default: `maxChanges must be a whole number from 0 to 12
  (default 8), not '13'`.

## 2026-12-01: schedule-ingest downloads the CIF timetable first, and reports what it leaves (DS-638)

No HTTP change, migration, grant or new setting. The bucket source used to
download new objects oldest first, at most `BUCKET_MAX_DOWNLOADS_PER_POLL`
(default 2) a poll. The publisher re-uploads about 500 old `NLC*.xml.gz`
objects (new generations) just before `timetable_full.zip` each day, so the
zip waited behind them for about 21 hours (500 objects, 2 a poll, one poll
every 5 minutes). Now a poll downloads by kind (the CIF timetable, then
`CORPUSExtract.json.gz`, then `NLC*.xml.gz`, then anything else), oldest
first within a kind, and one CIF object a poll has a slot of its own that
the cap does not count: a backlog of the other kinds can never delay a
timetable by more than one poll. The byte budgets, the verified-then-deleted
rule and the cap's default are unchanged. Other kinds are capped as before.

Metrics, registered at 0 for every `kind` (`cif`, `corpus` for the JSON
extract, `nlc`, `other`) beside `source="bucket"`, set every successful
poll:

- `distant_signal_schedule_feed_source_unhandled_objects{source,kind}`:
  expected objects not yet downloaded.
- `distant_signal_schedule_feed_source_oldest_unhandled_age_seconds{source,kind}`:
  the age of the oldest of them by creation time, 0 when none.

A poll that leaves objects because of the cap logs one warn line naming the
count and kinds. Suggested alert: `cif` oldest unhandled age above 30
minutes for 10 minutes.

## 2026-12-01: `API_REJECT_NUMERIC_IDS` and `TRIP_PLAN_STATION_GROUPS` listed in `--print-config-defaults` (DS-638)

No behaviour change. Both switches (default `false`) were read outside the
config table, so ds-deploy's config-defaults check could not accept a chart
value for them. They are now listed, ahead of the chart values
`api.rejectNumericIds` and `api.tripPlanStationGroups`. Neither is enabled by
this change.

## 2026-12-01: changing a leg's train clears the old train's recorded outcome (DS-638)

Behaviour only, no schema or type change. `POST /Journeys/{id}/legs/{legId}/train`
(the change-train repick) used to drop only the old train's saved copy; the
recorded outcome (`finalArrivalDelayMinutes`, cancelled flag and its
recorded time) stayed, so a finished leg could still show the old train's
delay after its train was changed. The outcome now clears with the copy and
the sweep records the new train's once it is over.

## 2026-12-01: labelled gaps on the live departures: `truncatedTo` and `fetchFailure` (DS-638)

Additive. Reads ds-core v0.22.0 (the api pin moves from v0.21.0). The
`station_sample_failures` table and `station_samples.truncated_to` arrive
with the next `ds-migrate` pin; until then the api serves boards without
the labels and never errors for want of them. `api-types/api.ts` gains
`StationDepartures` and `FetchFailureJson`; `api-types/openapi/v1.json` is
unchanged. Nothing is hidden: the last good board is always served.

- **`GET /public/stations/{crs}/departures`**, headers on the bare array,
  each only when set: `X-Truncated-To` (the `numRows` the sample was fetched
  with after a 503, so later services may be missing) and, only while the
  latest failed fetch is newer than the board's poll, `X-Fetch-Failing-Since`
  (RFC 3339, when the run began), `X-Fetch-Failure-Last-At`,
  `X-Fetch-Failure-Count` and `X-Fetch-Failure-Reason` (`network`,
  `timeout`, `rate_limited`, `upstream_error`, `other`; tolerate an unknown
  word). The rows are what they were.
- **`?envelope=true`** answers `{polledAt, truncatedTo?, fetchFailure?,
  departures}` instead of the array (`fetchFailure`: `{firstFailedAt,
  lastFailedAt, consecutiveFailures, reason}`), the same as the Irish
  board's. Both keys are absent when there is nothing to say. A platform
  group's board carries its members' smallest `truncatedTo` and earliest
  `fetchFailure`. See `docs/station-board.md`.

## 2026-12-01: the trip planner's timetable snapshot has its own max age and an optional split version (DS-866)

No change to any response. With `TRIP_PLAN_SNAPSHOT_ENABLED=true` the
snapshot is now rebuilt when it is older than
`TRIP_PLAN_SNAPSHOT_MAX_AGE_SECS` (default `86400`, 24 hours) instead of the
graph cache's 6 hours, so an unchanged schedule publish and feed set no longer
re-read every service date's calling points several times a day. The graph
cache's `TRIP_PLAN_GRAPH_CACHE_MAX_AGE_SECS` is unchanged. New, off by
default: `TRIP_PLAN_SNAPSHOT_SPLIT_VERSION=true` rebuilds only the transit
feeds when only a transit feed was activated. New counters
`distant_signal_planner_snapshot_builds_total{reason}` and
`distant_signal_planner_snapshot_date_loads_total`. See
`docs/trip-planner-snapshot.md`.
## 2026-12-01: `operatorName` is no longer `null` for `LF`, `TW` and `QC`; Lumo is named correctly (DS-638)

Additive: no field, type or route changes, and the OpenAPI document and
`api-types/api.ts` are unchanged. `operatorName` (station boards, train
detail, line trains, journey alternatives and regular-journey options) and
the `name` of `GET /public/trains/search/operators` and `GET /Trips/operators`
now come from one chain: the `tocs` name, else DS's own
`operator-names.csv`, else `null` (show the code).

- **Newly named.** `LF` is `Lumo` (the West Coast company, London Euston -
  Stirling; `LD`, the East Coast company, was already `Lumo` in `tocs`),
  `TW` is `Tyne and Wear Metro` and `QC` is `CalMac`. Before, boards and
  train detail served `operatorName: null` for them.
- **Naming fix.** `GET /Trips/operator-groups`'s `names.LF` was
  `Grand Union (London - Stirling)`, a guess; it is `Lumo`. `names.QC` was
  `CalMac ferries`; it is `CalMac`.
- **Delay Repay.** A train or ticket with ATOC code `LF` gets Lumo's DR30
  scheme and its claim link, as `LD` does; it used to fall back to DR15 and
  the generic claim link.
- **Guard.** `distant_signal_operator_codes_unnamed{code}` counts the
  `schedule_services` rows from today on of each operator code the chain
  cannot name (at most 50 codes), so a new unnamed code can be alerted on.
  See `docs/operator-names.md`.

## 2026-12-01: `TRIP_PLAN_STATION_GROUPS` plans changes inside a station group (DS-638, off by default)

Additive, and off: with `TRIP_PLAN_STATION_GROUPS` unset (chart value
`api.tripPlanStationGroups`, to be added in ds-deploy) nothing changes.
Reads ds-core v0.21.0 (the api pin moves to it) and the groups the api already
loads (`station_crs_groups`); no migration, grant or new response field.

- **On**, a journey can change between the members of a station group
  (St Pancras `STP`, `SPL`, `SPX`; Paddington `PAD`, `PDX`; Reading `RDG`,
  `RDZ`; Liverpool and the others in ds-core's table) at the boarded TIPLOC's
  own change time, not "no change possible": Thameslink to a main-line train
  at St Pancras 15 minutes, boarding at the international platforms 35,
  Elizabeth line to GWR at Paddington 15, Reading 4A to 4B 7. `/Trips/plan`
  (forward and `arriveBy`) and the saved-journey checks agree.
- A group's public CRS in `from`, `to`, `via`, `avoid`, `avoidStop` and
  `avoidChange` covers every member (`from=STP` includes the Thameslink
  departures); a member's own CRS stays narrow (`from=SPL`). Legs still name
  the member station they used.
- The groups are read at startup and baked into the cached graphs: a ds-core
  release that changes them reaches the planner with the next restart.
- `api.ts` and the OpenAPI document are unchanged.

## 2026-12-01: bus and ferry rows on the live departures, data labels for platform members (DS-638)

Additive. Reads ds-core v0.20.1 (the api pin moves from v0.19.0); the
`station_crs_groups.label` column arrives with the next `ds-migrate` pin, and
until then the api reads the groups without it. `api-types/api.ts` gains
`BoardMode` and `StationDeparture.mode`; `api-types/openapi/v1.json` is
unchanged.

- **`GET /public/stations/{crs}/departures`**: a row for a bus or ferry
  service (LDBWS's `busServices` and `ferryServices`) has **`mode`**
  (`"bus"`, `"ferry"` or `"other"`). It is absent for a train, so every
  train row is byte-for-byte what it was. A client must tolerate a value it
  does not know. Such a row is on the board like any other, with the live
  data the sample carries and no more: show it as a bus or ferry. Rows with a
  `mode` are never matched to a train: they give no train a platform, delay,
  estimate or skipped stop, and are not counted in
  `/public/stations/{crs}/sample-stats`.
- **`stationLabel`** (the station board, the train search and arrivals, the
  schedule departures and the leg candidates) for a platform group's member
  is now ds-core's own label where it has one: `SPL` "Thameslink platforms",
  `SPX`, `SDI` and `EBF` "International platforms", `HII` "Overground
  platforms". Where it has none (`RDZ`, and every member until the column is
  migrated) it is the name-derived label as before ("Eurostar", "Crossrail
  platforms", "High level"), else `null`. The text of a label can change once
  the column is live (`SPX`: "Eurostar" to "International platforms"); the
  field's shape does not.

DS-MCP: no change needed. A client that lists departures can show a `mode`
row as a bus or ferry.

## 2026-11-29: `API_REJECT_NUMERIC_IDS` refuses numeric ids in requests (stage 3 of the opaque ids, off by default)

No change in behaviour until the switch is turned (DS-534). The chart's
`api.extraEnv` sets `API_REJECT_NUMERIC_IDS=true` to start stage 3 with no new
image; unset, empty or `false` (the default) accepts numeric ids as before,
and anything else is a startup error. The OpenAPI document and
`api-types/api.ts` are unchanged. Independent of `API_SERVE_NUMERIC_IDS`
(responses); both can be set. Runbook: `docs/opaque-ids-stage-3.md`.

- **What changes when it is `true`.** A numeric id is no longer one of the
  two accepted forms, for every family that has an opaque id (journey, leg,
  tracking, device, break, regular journey, deleted-journey record, token,
  webhook destination, time-away period): in a path, in a JSON body (a
  number, or a string of digits) and in the `before` query. Each such request
  is answered as a segment that is neither form always was: `400` whose
  message names the opaque form only, for example
  `Invalid URL: a leg id is a l_ id (numeric ids are no longer accepted)`
  (a body id: the usual `400` for a body that does not parse, with that
  message). The exception is `DELETE /public/account/personal-tokens/{id}`:
  an unparsable segment is still `204` there, but a number is a `400` with
  the same kind of message, so a client is told its revoke did nothing.
  Opaque ids, unknown or other users' opaque ids (the usual `404`) and
  everything else are unchanged. Nothing is stored differently.
- **Counters.** A refused numeric id is still counted in
  `distant_signal_legacy_id_requests_total{kind}`, so the owner can see who is
  still calling. `distant_signal_api_reject_numeric_ids` is `1` when the
  switch is on and `0` when off.
- **The gate for turning it on.** The legacy-id counters (per kind, see the
  entries above) have been flat at zero for 30 days, the website and DS-MCP
  send only opaque ids, and DS-MCP has been told first.
- **Rollback.** Remove the env var (or set it to `false`) and restart:
  numeric ids are accepted again.

## 2026-11-29: platform groups on the train search, arrivals and the station departures (DS-638)

Additive. No migration or grant; needs the same `station_crs_groups` as the
entry below, and with it empty or unreadable every route is the exact-code
read it was. `api-types/api.ts` gains `ScheduleDepartureRow.stationCrs` and
`.stationLabel` and `stationLabel` on `TrainSearchResult`,
`TrainArrivalResult` and `LegCandidate` (always `null` on the last); `api-types/openapi/v1.json` is unchanged.

- **`GET /public/trains/search`** for a platform group's public CRS
  (`station=STP`) now has the departures from every member (`SPL`, `SPX`),
  merged in train-day order, a train read at two members once, across pages
  and with `across_midnight`. A member's CRS (`station=SPL`) is its own
  departures alone. `origin`, `terminates_at` and `stops_at` of a group's
  public CRS match any member (`origin=STP`: a train that started at `SPL`
  or `SPX`; `stops_at=STP`: one that calls at, or ends at, either); a
  member's is narrow. `calls_at`, `via`, `avoid` and the other stop filters
  already did, and the searched station's own place on each train now
  includes every member's TIPLOCs for a group.
- **`GET /public/trains/arrivals`** the same way: the arrivals (calls and
  termini) at every member for a group's `station`, and `origin` and
  `terminates_at` of a group's CRS match any member.
- **`GET /public/stations/{crs}/schedule-departures`** for a group's CRS is
  the next ten departures from every member. A station with no timetable
  rows still falls back to its stored board, now trying each member in turn.
- **`GET /public/stations/{crs}/departures`** (the live board) for a group's
  CRS merges the polled boards of the group's own CRS and of every member
  that has one (a member's board alone when the group's has none), a service
  once, ordered by scheduled time; `X-Generated-At` is the oldest poll. A
  member's CRS is its own board, and a `404` still when it has none. Its
  rows carry no `stationCrs`: a polled board does not say which platform set
  a row left.
- **`stationCrs`** (every `TrainSearchResult`, `TrainArrivalResult` and
  `ScheduleDepartureRow`): the CRS of the station the call is at; for a
  group's CRS, the member each row was read at, so it can differ between
  rows of one response (it was the requested CRS on the search and arrivals
  rows, and is new on `ScheduleDepartureRow`).
  **`stationLabel`** (string or `null`): as on the station board, "Eurostar",
  "Crossrail platforms", "High level"; `null` for the group's own calls, for
  a station in no group and for a member whose name tells nothing.
- There is no `parentCrs` here: these responses are lists, not a station's
  own page (`GET /public/stations/{crs}/board` has it).
- Unchanged and still exact-code: `/Trips/plan` and its graph and
  interchange, and the journey leg candidates (a leg is between the two
  stations it names).

DS-MCP: no change needed. A client that shows a search row can show
`stationLabel` beside `stationCrs`.

## 2026-11-29: platform groups on the station board, filters and search (DS-837)

Additive. Needs ds-core v0.19.0's `station_crs_groups` (migrated and granted
to the api); with the table empty or unreadable the api behaves as before.
`api-types/api.ts` gains `StationBoardDeparture.stationCrs` and
`.stationLabel`, `StationBoardArrival.stationCrs` and `.stationLabel`, and
`StationBoard.parentCrs`; `api-types/openapi/v1.json` is unchanged.

- **`GET /public/stations/{crs}/board` for a platform group's public CRS**
  (`STP`, `SFA`, `EBD`, `PAD`, `ZFD`, `ZLW`, `LST`, `LPY`, `GLC`, `GLQ`,
  `HHY`, `WIJ`, `RDG`, `TAM`) now has the calls at every member, both
  boards, merged in time order with no call twice: St Pancras has
  Thameslink (`SPL`) and Eurostar (`SPX`) as well as the domestic high-speed
  trains, Paddington the Elizabeth line (`PDX`), and so on. A Eurostar call
  has no Darwin data and is `booked`, as any call Darwin does not carry.
- **`stationCrs`** (string, every row): the CRS of the station the call is
  at. **`stationLabel`** (string or `null`): a short label for a member's
  calls on its group's board, such as "Eurostar", "Crossrail platforms",
  "High level", "Low level", read from the member's name; `null` for the
  group's own calls, on any other board, and for a member whose name does
  not tell it apart from its group (`SPL`, `SDI`, `EBF`, `HII`, `RDZ` on
  2026-11-29): show `stationCrs` there, or nothing.
- **`parentCrs`** (string, absent unless the requested `crs` is a member,
  `SPL`, `PDX`...): the group's public CRS. A member's board is unchanged,
  its own calls alone; link to the parent's for the whole station.
- **Stop filters**: `calls_at`, `via`, `avoid`, `avoid_stop`,
  `previously_calls_at` and `previously_stops_at` of a group's public CRS
  cover every member's TIPLOCs (`calls_at=STP` matches a Thameslink or a
  Eurostar call at St Pancras); a member's own CRS stays narrow.
- **`GET /public/stations?q=`**: a member's code (`SPL`, `PDX`) finds the
  group's station first. Groups are still not listed again.

DS-MCP: no change needed; a client that shows a board can show
`stationLabel`.

## 2026-11-29: Irish station search, arrivals, instants and attribution (DS-638)

Additive. No migration or grant; `api-types/api.ts` gains
`IslandOfIrelandArrivalResponse`, `IslandOfIrelandArrivals`,
`IslandOfIrelandDepartures`, `IslandOfIrelandStations` and four fields on
`IslandOfIrelandDepartureResponse`; `api-types/openapi/v1.json` is
unchanged. No existing response changes shape or loses a field. Routes and
rules: [public-api.md](public-api.md), "Island of Ireland routes".

- **`GET /public/island-of-ireland/stations?q=<text>`** (`search` is the
  same parameter) ranks the catalogue by a case-, accent- and
  punctuation-insensitive match: an exact code (`liveCode` or `id`), an
  exact name, a name prefix, a live code prefix, a name containing the text,
  the source's own name. `network` still filters; `limit` (default 50, at
  most 200) caps the matches. Without `q` (or with a blank one) it is the
  whole catalogue, as before.
- **`GET /public/island-of-ireland/stations/{id}/arrivals`**: the live
  board sample `departures` reads, as the trains that have an arrival time,
  in arrival order. Same ids, `X-Polled-At` and `Last-Modified` headers, and
  `404` (no `liveCode`, no board yet) and `200` (empty list) rules. The
  body is `{polledAt, attribution, arrivals}`.
- **Instants** `scheduledArrivalAt`, `scheduledDepartureAt`,
  `expectedArrivalAt` and `expectedDepartureAt` on every `departures` row
  (and the two arrival ones on every arrival): the board's
  `HH:MM` strings as RFC 3339 with the Irish offset
  (`2026-11-29T23:58:00+00:00`), read against the poll time (a time after
  midnight is the next day's; the clock changes are handled). `null` for
  an absent time, the feed's `00:00` "no time" and a time in the skipped
  hour. The `HH:MM` fields stay.
- **`attribution`**, `{licence, text}` as the other public routes carry:
  `LicenseRef-Irish-Rail-Realtime` ("Live Irish Rail data from Iarnród
  Éireann, provided "as is"."), `CC-BY-4.0` (the NTA's GTFS timetable) and
  `OGL-UK-3.0` (Translink via OpenDataNI). On the arrivals body always; on
  `stations` and `departures` only with `?envelope=true`, which answers
  `{attribution, stations}` and `{polledAt, attribution, departures}`
  instead of the bare array (the default stays a bare array).
- **`Link: </attribution>; rel="license"`** is now sent on every
  `/public/island-of-ireland/*` response.

DS-MCP: search with `stations?q=`, read `arrivals` or `departures?envelope=true`
for the credit, and republish the `attribution` text with the data.

## 2026-11-29: station search finds stops with no `stations` row, `mode` (DS-828)

Additive. No migration or grant; `api-types/api.ts` gains
`Suggestion.mode` and `StationSearchMode`; `api-types/openapi/v1.json` is
unchanged.

- **`GET /public/stations?q=` also returns stops the timetable calls at that
  have a `tiploc_crs` row but no `stations` row**: Tyne and Wear Metro
  stops (`PAW` Pelaw, `SGH` South Gosforth), London Underground stops,
  rail replacement bus stops and the like, matched by CRS or name and named
  from their CORPUS name (`Pelaw Tyne & Wear Metro`). Before, they could not
  be found, and `/stations/{crs}` had no page for them. A stop counts when
  a timetabled train has its call on one of the next 7 service dates. A
  rail platform group of a listed station (`RDZ`, the catalogue's `PDX`
  and `SPL`) is not listed again.
- **`mode`** on those results (and only on them): `rail`, `metro`,
  `underground` or `bus`. A National Rail station has no `mode`; read
  absent as `rail` (a National Rail station).
- **Ranking is unchanged for National Rail stations**: an exact code is
  first, then a name prefix, then the rest; within each tier a stop with no
  `stations` row follows every station. The result cap is as before.
- `GET /public/stations/{crs}/board` already answered for such a code (a
  `tiploc_crs` row is enough); it is now findable. `GET
  /public/stations/{crs}/accessibility`, `/stations/codes` and
  `/stations/index` still list `stations` rows only.

DS-MCP: no change needed; a client that shows search results can show
`mode`.
## 2026-11-29: station board `hasMore`, and a booked-only train stays 15 minutes (DS-828)

Additive, and a behaviour change for rows with no live data. No migration or
grant; `api-types/api.ts` gains `StationBoard.hasMore`;
`api-types/openapi/v1.json` is unchanged.

- **`hasMore`** (boolean, always present) on `GET /public/stations/{crs}/board`,
  either board: `true` when more rows are on the board, in the window asked
  for, after the `limit` rows served. There is still no cursor: ask for a
  larger `limit` (at most 30), or show "more trains" copy.
- **A train with no live data stays on the board for 15 minutes past its
  booked time**, instead of leaving at its booked minute: Eurostar, and any
  call Darwin does not carry. Its row is as before (`status` `booked`,
  `expected` and `delayMinutes` `null`; never `onTime` or a departure
  without Darwin's word), so a `booked` row whose `scheduled` is already
  past means "no word that it left": label it so. The same hold covers
  Darwin's "delayed, time unknown". A row with a Darwin forecast or actual
  is unchanged (a departed train still leaves at once; an on-time forecast
  leaves at its minute). Applies to the arrivals board too.

DS-MCP: no change needed.

## 2026-11-29: empty station board for a known quiet station (DS-638)

No field, schema or migration change; `api-types/` is unchanged.

- **`GET /public/stations/{crs}/board` is `200` with an empty list, not
  `404`, for a known station with no timetable rows on the date** (closed
  for engineering works, or nothing running): `departures: []` (and
  `arrivals: []` for `board=arrivals`) in the usual envelope. A code that
  is not a station (no `stations` or `tiploc_crs` row: a typo, a platform
  pseudo-CRS) is still `404`. See [station-board.md](station-board.md).
  A client that read `404` as "no board" now shows its empty-board state
  for the closed station.

DS-MCP: no change needed.

## 2026-11-29: connection hysteresis and one minute rounding rule (DS-638)

No route, field, schema or migration change; `api-types/` is unchanged.

- **Hysteresis, behind `JOURNEY_TIGHT_CONNECTIONS` only.** On `GET
  /Journeys/{id}` (`legs[].connection.state`), in the break sweep and in
  the alternatives and replace requests, a change a `connection_missed`
  break holds (open, or dismissed and not yet seen recovered) stays
  `missed` while it has less than one minute to spare after what it needs,
  once the onward train has left. So a one minute wobble of a live estimate
  no longer ends that break as `recovered` and opens a new one (with a new
  push) a minute later: **fewer suggestion pushes**, never more, and a
  break may stay open a little longer. With the switch off nothing changes.
  See [journey-breaks.md](journey-breaks.md), "Tight connections".
  `api_journey_connection_held_total` counts the changes held.
- **Rounding.** Every instant a journey's judgement compares is floored to
  its whole minute first (`journey_feasibility::floor_minute`), the rule
  the live overlay and the trip planner already work in. Times on whole
  minutes, as every train time is, read exactly as before; a walk or Tube
  leg's planned time with seconds is floored instead of its duration being
  truncated toward zero. `delayMinutes` on a suggestion follows the same
  rule.

DS-MCP: no change needed.

## 2026-11-29: `GET /Trips/plan?extraChangeMinutes=` and `appliedExtraChangeMinutes` (DS-798)

Additive, and only while `JOURNEY_TIGHT_CONNECTIONS` is on (off, the plan is
as before and nothing is echoed). No migration, no grant, no change to
`api-types/openapi/v1.json`; `api-types/api.ts` gains
`TripPlanResponse.appliedExtraChangeMinutes`.

- `?extraChangeMinutes=0..30` (whole minutes): plan every change with that
  much more than the station's minimum change time, from any caller. A `400`
  (`extraChangeMinutes must be a whole number from 0 to 30, not '<value>'`)
  for anything else, before any database read; absent or empty is not given.
- Without it, a browser session's own `changeExtraMinutes` setting
  (`PUT /public/preferences/change-time`) applies. The parameter overrides
  it; `extraChangeMinutes=0` plans without it. A request with an
  `Authorization` header (a personal token) or no session never gets the
  stored setting.
- `appliedExtraChangeMinutes`: the minutes applied, present only when more
  than 0. A session's response is `private, no-store`.
- The first boarding and staying aboard are free; a change after a walk or
  at a waypoint needs it too. A plan with it may have fewer options or a
  later arrival. Live `interchangeFeasible` and `liveFeasible` use it.
  See [trip-plan-live.md](trip-plan-live.md).

DS-MCP: no change needed. It calls `/Trips/plan` without a session, so the
stored setting never applies; it may pass `extraChangeMinutes` for a user
who asks for more time to change.

## 2026-11-28: platform pseudo-CRS names on boards and train lists (DS-800)

Names only, no shape change. A destination or origin the timetable gives as
a platform-level CRS with no `stations` row (`RDZ` for Reading's platforms
4A and 4B, `ALE` for Liverpool South Parkway's high level, `GCL`, `GQL`,
`WPH`, `TAH`, `XUP`) used to have a `null` `destinationName`, which clients
showed as the bare code. It now carries the place's name (`Reading`,
`Liverpool South Parkway`), from the catalogue's `crs_aliases` station or
the CORPUS name with platform and level suffixes stripped. A code with no
name anywhere is still `null`. Every route that resolves names through the
shared batched lookup (boards, departures, train search, journeys) gets it.

## 2026-11-29: station board `platformConfidence` (DS-638)

Additive. `GET /public/stations/{crs}/board` rows (departures and arrivals)
gain `platformConfidence`: `"strong"`, `"standard"` or `"weak"` when
`platformStatus` is `likely`, else `null`; `api-types/api.ts` gains
`StationBoardPlatformConfidence`. `platform`, `platformStatus`,
`platformBasis` and the precedence are unchanged. No migration, no grant, no
change to `api-types/openapi/v1.json`; still behind `STATION_BOARD_ENABLED`.

- `strong`: basis `inbound` and the CIF booked platform agrees with it.
- `weak`: basis `booked` at a station in `STATION_BOARD_WEAK_PREDICTION_CRS`
  (default `EUS,KGX,MYB,PAD,STP,VIC`) or for an operator in
  `STATION_BOARD_WEAK_PREDICTION_OPERATORS` (default `CH,GC,GR,GW,LM,SW,VT`).
- `standard`: every other `likely` row.

The rules and the measured hit rates behind them are in
[station-board.md](station-board.md), "Platform confidence". A client must
tolerate a value it does not know. Configuration: the two new lists (unset is
the default; set and blank means none; a malformed code fails startup); the
chart does not set them yet.

## 2026-11-28: `via` on station board rows (DS-795)

Additive, behind the same `STATION_BOARD_ENABLED` switch. Every
`StationBoardDeparture` and `StationBoardArrival` row gains `via`
(`string | null`, `api-types/api.ts`), `null` except for a loop (circular)
working: a departure whose `destinationCrs` is the board's own station, or an
arrival whose `originCrs` equals its `destinationCrs`. It is the station name
of the stop nearest the middle of the journey by booked time (the apex of the
loop), derived from the timetable's calling pattern in one extra batched read
over the rows kept; the client shows "London Waterloo via Hounslow". No
migration, no grant, no new ingest, no change to `api-types/openapi/v1.json`.
**A client must tolerate a field it does not know.**

## 2026-11-28: custom lines no longer take `headcodePrefixes` (DS-804)

`POST /public/lines` and `PUT /public/lines/{id}` now answer `400` ("Headcode prefixes
aren't supported, because live departure data doesn't include headcodes.
Leave the list empty.") when `headcodePrefixes` is a non-empty list. The
field is still accepted when it is missing or `[]`, and `GET /public/lines/{id}`
still serves it (always `[]` for a line written from now on). The filter
never worked: the sampled departure boards carry no headcode, so a line that
set prefixes lost every sample and never got an inferred status (the
aggregator now ignores prefixes for a departure without a headcode). No
production custom line set one. No migration, no grant, no change to
`api-types/api.ts` or `api-types/openapi/v1.json`.

DS-MCP: no change needed, unless it sends `headcodePrefixes` when creating or
editing a custom line; it should send `[]` or leave the field out.

## 2026-11-28: `GET /public/stations/{crs}/board?board=arrivals` (DS-765)

Additive, behind the same `STATION_BOARD_ENABLED` switch as the board. The
query gains `board` (`departures`, the default, or `arrivals`; anything else
is a `400`). The response gains `board` (the echo), and, only for
`board=arrivals`, an `arrivals` array of `StationBoardArrival` rows
(`api-types/api.ts`: `StationBoardArrival`, `StationBoardKind`): `scheduled`
and `expected` are the public and Darwin's actual or forecast arrival, with
`originCrs`, `originName`, `destinationCrs`, `destinationName` and
`terminates` (the train ends at this station); `departures` is then an empty
array. A departures response (the default) is unchanged apart from `board`.
Services that start at the station are not arrivals; a train Darwin reports
as arrived is dropped. The platform rules are the departures board's, except
that the station's own LDBWS board (departures only) is not used. No
migration, no grant, no change to `api-types/openapi/v1.json`.

## 2026-11-28: `PUT /public/preferences/change-time` and `changeExtraMinutes` (DS-757)

Additive. Relies on ds-core v0.18.6's migration (`users.change_extra_minutes`,
`SMALLINT NOT NULL DEFAULT 0`, 0 to 30; the migrate hook runs before this api).
No flag: the default 0 changes nothing. `api-types/api.ts` gains
`ChangeTimeUpdate`, `Preferences.changeExtraMinutes` and
`LegConnection.extraMinutes`; `api-types/openapi/v1.json` gains
`changeExtraMinutes` on the personal-token `Preferences` (never served there).
**A client must tolerate a field it does not know.**

- `PUT /public/preferences/change-time` `{"extraMinutes": 0..30}`: the whole
  minutes the caller allows on top of a station's minimum change time. 204; 400
  with a sentence for another number, a missing or unknown field or a body that
  is not JSON. Cookie session only (not a delegated or personal-token route),
  with the Origin check. The UI offers 0, 5, 10 and 15; the api takes any whole
  number from 0 to 30.
- `GET /public/preferences` gains `changeExtraMinutes` (0 when none) for the
  caller's own session. It is **omitted** for a delegated client (DS-MCP) and a
  personal token: the setting is personal and is not served to them.
- `GET /Journeys/{id}`: `legs[].connection` gains `extraMinutes`, present only
  on the journey owner's own session read, when the extra applies to that
  change (it is omitted when 0, staying on one train, and for everyone else).
  `minimumChangeMinutes` there includes it ("needs M, including E extra").
- Applies only while `JOURNEY_TIGHT_CONNECTIONS` is on, to the owner's own
  journeys: the change needs the extra on top; `missed` still means the onward
  train has left or is cancelled, so it opens no break; a journey booked inside
  the extra reads `atRisk` from the start. Alternatives offered when a change
  breaks are searched from the buffered ready time, except the traveller's own
  train. Anyone else reading the journey (a group member, a share link, a
  follower, a delegated client) sees the change as before, with no
  `extraMinutes`. `/Trips/plan` is unchanged. See
  [journey-breaks.md](journey-breaks.md).
- The account export's `account` gains `change_extra_minutes`.

DS-MCP: no change needed. It does not receive the setting (`GET /preferences`
is not a delegated route and its journey reads leave out `extraMinutes`).

## 2026-11-28: station board `likely` platform and `platformBasis` (DS-766)

Additive. `GET /public/stations/{crs}/board` rows (departures and arrivals) gain `platformBasis`
(`"inbound"`, `"booked"` or `null`), and `platformStatus` gains `likely`;
`api-types/api.ts` gains `StationBoardPlatformBasis` and widens
`StationBoardPlatformStatus`. No migration, no grant, no change to
`api-types/openapi/v1.json`. The route is still behind `STATION_BOARD_ENABLED`.

`likely` is a prediction from independent data, never Darwin's word, and a
client must show it labelled as not announced. `platformBasis` says what it
rests on: `inbound` (the working that forms the service arrives at that
platform at this station: stock normally leaves from where it arrived) or
`booked` (the timetable's plan). It is `null` for every other status.
`likely` replaces what used to be `toBeAnnounced` where Darwin hides the
call's platform but a prediction exists; the hidden Darwin value itself is
still never served, and a hidden inbound arrival is never a source.
`toBeAnnounced` now means Darwin hides it (or the station is listed, below)
and nothing independent predicts one. `booked` is unchanged (a timetable
platform with no Darwin word, not hidden). Any platform Darwin announces
(`confirmed`, `expected`) takes over automatically, so a row can change from
`likely` to a different platform when the real one is announced.

Configuration: `STATION_BOARD_NO_BOOKED_PLATFORM_CRS` now defaults to empty
(it was `VIC,EUS,PAD,KGX,MYB,STP`). A listed station shows its booked
platform as `likely` with basis `booked` instead of withholding it; set it to
a list for that, blank for none. ds-deploy's chart default for
`api.stationBoard.noBookedPlatformCrs` should change to match.

## 2026-11-28: account continuity removed (DS-638)

No route, field or schema change; `api-types/` is unchanged. Configuration
removed: `SSO_DISCORD_ID_CLAIM`, `SSO_PRIMARY_SUB_CLAIM`,
`ACCOUNT_CONTINUITY_REQUIRE_STRONG_MATCH` and
`ACCOUNT_CONTINUITY_REVOKE_TOKENS_ON_REKEY` (and the chart values
`api.sso.discordIdClaim` and `api.sso.primarySubClaim`). A deployment that
still sets them starts normally; the api ignores environment variables it
does not declare. Behaviour: a login is keyed on the ID token's `sub` alone
and never re-keys an existing account, whatever other claims the token
carries; the api neither reads nor writes `users.discord_id`, so a
database that has the column (nullable) or not both work. Gone with it: the
`account_rekeyed`, `account_rekey_refused` and `account_continuity_conflict`
audit lines, the `distant_signal_api_account_rekeys_total`,
`distant_signal_api_account_rekey_refused_total` and
`distant_signal_api_account_continuity_conflicts_total` metrics, the
`409` a continuity conflict could answer at login, and the `rekey` value of
the session revocation `reason` label. DS-MCP: no change.

## 2026-11-28: `GET /public/stations/{crs}/board`, behind `STATION_BOARD_ENABLED` (DS-638)

Additive. A new route; `api-types/api.ts` gains `StationBoard`,
`StationBoardDeparture`, `StationBoardPlatformStatus` and `StationBoardStatus`.
No migration, no grant, no change to `api-types/openapi/v1.json`. Existing
routes are unchanged.

Off by default: with `STATION_BOARD_ENABLED` unset or `false` the route answers
`404`. With it on, it answers a station's next departures (`limit` 1 to 30,
default 8; optional `date` and `operator`) from the published timetable with
Darwin's live times and platforms: per row `scheduled`, `expected`,
`destinationCrs`/`destinationName`, `operator`, `platform`, `platformStatus`
(`confirmed`, `expected`, `booked`, `toBeAnnounced`, `none`), `status`
(`cancelled`, `delayed`, `onTime`, `booked`), `delayMinutes`, `isCancelled`,
`cancelReason`, and the body's `attribution`. **A client must tolerate a
`platformStatus` or `status` it does not know.**

- A platform Darwin hides from the public is never served: the row is
  `toBeAnnounced`, with no fallback to a booked platform.
- At the stations in `STATION_BOARD_NO_BOOKED_PLATFORM_CRS` (default
  `VIC,EUS,PAD,KGX,MYB,STP`) a booked platform is never served either.
- `status: booked` means no live data: a row is never `onTime` without Darwin's
  word.
- `Cache-Control: public, s-maxage=20, stale-while-revalidate=30`.

See [station-board.md](station-board.md).

## 2026-11-28: `POST /auth/logout-everywhere` and `logoutEverywhereEnabled`, behind `LOGOUT_EVERYWHERE_ENABLED` (DS-638)

Additive. `api-types/api.ts` gains `LogoutEverywhereResponse` and the
`SessionInfo` field `logoutEverywhereEnabled` (`GET /auth/session`; `false`
when logged out). No migration, no grant, no change to `api-types/openapi/v1.json`.
**A client must tolerate a `SessionInfo` field it does not know.**

Off by default: with `LOGOUT_EVERYWHERE_ENABLED` unset or `false` the route
answers `404`, `logoutEverywhereEnabled` is `false` and nothing else changes.
With it on (it needs `SSO_END_SESSION_URL`, the identity provider's
end-session URL; the api refuses to start without a valid https one):

- `POST /auth/logout-everywhere`: cookie session only (not a delegated or
  personal-token route), the same Origin/Referer check as `POST /auth/logout`
  (`403` cross-site, `401` without a session). Ends every session the caller
  holds, this browser's included, clears the session cookie, and answers
  `200 {"endSessionUrl": "<SSO_END_SESSION_URL>"}` with `Cache-Control:
  no-store`. The site then navigates the browser to that URL, which ends the
  browser's identity provider session; the provider's back-channel logout to
  `POST /auth/backchannel-logout` follows and revokes the user's connected-app
  grants (a no-op for the sessions, which are already gone).
- Connected-app grants are kept by the call itself, but refuse tokens issued
  before it (as "log out other sessions" does).
- Session metrics and logs gain the reason `logout_everywhere`.

See [session-revocation.md](session-revocation.md), "Log out everywhere".

## 2026-11-28: `connection.state` gains `tight`, behind `JOURNEY_TIGHT_CONNECTIONS` (DS-638)

Additive. `api-types/api.ts` and `api-types/openapi/v1.json` gain the
`tight` member of `ConnectionState` (`ok`, `atRisk`, `tight`, `missed`,
`unknown`). No migration, no grant. **A client must tolerate a `state` it
does not know** (treat an unknown one as `atRisk`); the website and DS-MCP
read `connection.state` on `GET /Journeys/{id}`.

`ConnectionState` is now declared in the OpenAPI document as an extensible
enum (`x-extensible-enum`, as `LeaveByBasis` is), not a closed one: the
breaking-change check rejects a new value in a closed enum, and the set may
gain more. The members are the same five.

Off by default: with `JOURNEY_TIGHT_CONNECTIONS` unset or `false` nothing
changes and `tight` is never served. With it on (ds-deploy's chart sets it,
a later change):

- `tight`: the gap to the next train is under the time the change needs
  (any slack, even a negative estimated one: the train is expected to leave
  before the traveller can be there) but the train has not left (no actual
  departure from the boarding stop in TRUST or the Push Port) and is not
  cancelled. `missed` is now only a change that cannot be made *and* whose
  train has gone. `atRisk` still means feasible but thin, or booked below
  the minimum and no worse than booked.
- A `tight` change opens no `connection_missed` break, so no push and no
  suggestions; a break already open for a change that is now `tight` ends as
  recovered by the usual rule (the sweep or a read finds nothing broken).
  `GET /Journeys/{id}`'s `openBreak` is therefore null for it.
- After a walk between two trains (a leg with `transitMode` `walk`),
  `connection.minimumChangeMinutes` is the minimum change time less that
  walk's planned minutes (never negative): the larger of the two is
  charged, not both. A Tube ride, bus or timetabled leg is not a walk.
- Departures are also read from the Push Port for these judgements.

See [journey-breaks.md](journey-breaks.md), "Tight connections".

## 2026-11-27: session lifecycle metrics and logs (DS-638)

Observability only; no API change, no migration, no regenerated types, no
change to any lifetime, check or response (a refused session still answers
`401` with the same two messages, and `GET /auth/session` still answers `200`
with `authenticated: false`). New Prometheus series
`distant_signal_api_session_events_total{event, reason}`,
`distant_signal_api_sessions_deleted_total{reason}` and
`distant_signal_api_session_probe_total{result}`, and one structured INFO log
line per session created, extended, revoked or refused for a lapse, naming a
pseudonym of the user and no identifier or credential. See
[session-revocation.md](session-revocation.md), "Session metrics and logs".

## 2026-11-24: `POST /groups/{id}/transfer-ownership` hands a group to another member (DS-616)

Additive. `api-types/api.ts` and `api-types/openapi/v1.json` gain
`TransferOwnershipResponse`. No migration. Cookie session only: not a
delegated route, and the usual Origin check applies.

- **Request**: `{ "memberId": "m_..." }`, the opaque id of the member who
  becomes the owner (the member list's `memberId`; `memberPublicId` is
  accepted as an alias).
- **Success, `200`**: `{ ownerMemberId, memberId, role }`: the new owner's
  member id, the caller's own, and the caller's role now (`member`). The
  previous owner stays in the group as a plain member; their shares,
  follows and custom-line grants are untouched.
- **Errors**: `403` when the caller is not the owner (also a retry after a
  success); `404` when the group is not the caller's, or the target is not a
  member (never was, left or was removed); `400` `cannot_transfer_to_self`;
  `409` `ownership_changed` when a concurrent transfer or leave got there
  first. Typed errors are JSON `{ "error", "message" }`; clients match on
  `error`.

## 2026-11-24: `journeyStops[]` keeps the arrival actual after the train departs (DS-638)

Additive. No shape change, so no regenerated types. A change of value only:
`actualArrival` is now also present on a stop whose latest TRUST report is a
DEPARTURE.

- **Additive: `actualArrival` now present after departure.** Before, a stop
  showed one report: once the DEPARTURE arrived (it wins as the latest), the
  stop's `actualArrival` went back to `null`. Now, when a DEPARTURE wins a
  stop's visit and the visit also has an ARRIVAL report with an actual time
  (including one rejoined across a long dwell), `actualArrival` is that
  arrival's time (the latest received if corrected) and `actualArrivalIsActual`
  is `true`.
- **Unchanged**: which report wins, so `lastEventType`, `variationStatus`,
  `delayMinutes` and `delayBasis` stay measured on the departure; `actualDeparture`;
  a PASS (still sets both at a non-booked point and neither at a booked calling
  point); a loop's origin never takes its terminus's arrival. A client that
  read "`actualArrival` is `null` means the train has left" must read
  `lastEventType` or `actualDeparture` instead.

## 2026-11-24: `GET /Journeys/reliability` journeys say whether `actualArrival` is measured (DS-638)

Additive. `api-types/api.ts` and `api-types/openapi/v1.json` gain
`isMeasured` on `ReliabilityJourney`. No new route and no migration.

- **New on each `journeys[]` entry**, next to `actualArrival`, always present:
  `isMeasured` (boolean).
- **`actualArrival` is derived, not reported.** It is the last leg's booked
  public arrival plus its delay in whole minutes; no TRUST arrival time is
  read into it. Where the journey was measured against the booked plan after
  a railway-fault change, the same derivation applies to the last leg.
- **`isMeasured` is `true` only when that delay was measured**: the train
  reported at the destination, or the leg recorded its outcome there
  (`provisional` is `false`). It is `false` when `actualArrival` is `null`,
  when the delay is a forecast (`provisional` is `true`), when the train did
  not reach the destination (`outcome` `notReached`, where `actualArrival` is
  `null`) and when the current plan ends somewhere else
  (`differentDestination`, where `actualArrival` is the other station's
  derived arrival and says nothing about the booked destination). `false`
  never means "on time".
## 2026-11-24: `journeyStops[]` says which actual times are recorded (DS-638)

Additive. `api-types/api.ts` and `api-types/openapi/v1.json` gain the two
fields below on `JourneyStop`. No new route and no migration. Nothing else
changes: which TRUST report wins a stop, `lastEventType`, `variationStatus`,
`delayMinutes`, `delayBasis` and every `actual*` and `estimated*` value are as
before. Needs ds-core v0.18.0.

- **New on every `journeyStops[]` entry** (train, journey leg and public train
  responses alike), always present:
  - `actualArrivalIsActual` (boolean): `true` exactly when `actualArrival`
    was set from a TRUST movement report (a PASS's time included).
  - `actualDepartureIsActual` (boolean): the same for `actualDeparture`.
- **`false` means "no recorded actual"**: the time is `null` (no report yet, a
  report with no actual time, a PASS at a booked calling point, or a station
  TRUST does not report at). It never means "on time" and never means "this is
  an estimate": an estimate is `estimatedArrival`/`estimatedDeparture`, which
  is only ever set while the flag is `false`.
- **Why always present, not absent-when-false.** `POST /Trips/plan`'s
  `legs[].live.arrivalIsActual` is absent rather than `false`, which suits a
  field a client usually ignores. Here a client has to branch on "is this
  time real", and an explicit `false` cannot be mistaken for an older api that
  did not send the field. Both conventions are documented in
  `docs/actual-vs-estimated-times.md`, which also lists every field that says
  a time is actual, estimated or booked, and the `estimateSource` values.

## 2026-11-22: a leg's Delay Repay says when its train left the boarding station (DS-638)

Additive. `api-types/api.ts` and `api-types/openapi/v1.json` gain the four
fields below on `LegDelayRepay`. No new route and no migration. They are
evidence for "when did my train actually leave where I boarded", next to the
existing destination-side `delayMinutes`.

- **New on `legs[].delayRepay`** of `GET /Journeys/{id}` (and the delegated
  and `/v1` forms, for the owner's tracked GB train legs). They are always present on a leg that has a `delayRepay`
  object, `null` when unknown:
  - `boardingCrs` (string or `null`): where the passenger boards, the leg's
    origin CRS, else the tracked train's pinned boarding station (itself the
    train's own origin when nothing was pinned). An intermediate boarding
    station is the leg's origin CRS, so it is what this names.
  - `boardingActualDeparture` (RFC 3339 or `null`): when the train ACTUALLY
    left `boardingCrs`, from TRUST's DEPARTURE report there (the latest one if
    it was corrected). `null` when no departure was reported there: TRUST only
    reports at timing points, so a boarding station that is not one never has
    one, and an ARRIVAL or a PASS there is not a departure. Never a booked
    time, an estimate or a guess. Also `null` for a bus or ferry leg, for a leg
    with no matched train and for a train whose data was pruned (a snapshot
    keeps no movement events). There is no recency limit: a train pinned for
    months still answers while its movement events are held.
  - `boardingDelayMinutes` (integer or `null`): `boardingActualDeparture`
    minus the booked PUBLIC departure at `boardingCrs`, whole minutes truncated
    toward zero, positive is late. `null` when either side is missing (no
    departure reported, or no public or working time to measure against).
  - `boardingDelayBasis` (`"public"`, `"publicSchedule"`, `"working"` or
    `null`): which baseline `boardingDelayMinutes` used, spelled as
    `delayBasis` and with the same rules (TRUST's own public time, else the
    schedule's public time at that call, else the working time). It can differ
    from the leg's `delayBasis`, which is judged at the destination, hence its
    own field. `null` exactly when `boardingDelayMinutes` is.
- `GET /Journeys/reliability` journeys do not gain these: they roll up one
  Delay Repay reading per journey, not per leg.
## 2026-11-22: delegated refusals say why, in a `reason` field (DS-638)

Additive. The delegated listener's refusals gain a string `reason` (and
`scope` for a missing scope) beside `error` and `message`. `error`, `message`,
the status codes and `WWW-Authenticate` are unchanged, so existing clients
keep working; ignore an unknown or absent `reason`. No migration and no
OpenAPI change (these errors are not in the document).

- `403 delegation_not_granted`: `no_account`, `never_granted`,
  `revoked_by_user`, `revoked_by_admin`, `revoked_by_backchannel_logout`,
  `revoked_by_client_logout`, `revoked_inactive`, `revoked_client_disabled`.
  A revoked grant reads as `never_granted` once its record is purged, 365
  days after revocation.
- `401 invalid_token`: `client_disabled`, `token_before_grant`.
- `403 insufficient_scope`: `missing_scope` (with `scope`) and
  `route_not_delegated`.
- Only a token that verified gets a `reason`; one that does not gets the
  plain 401 without it. Table of what the user should do:
  connected-apps.md, "Errors".

## 2026-11-24: group and shared journey rows say where each row's train detail comes from (DS-684)

Additive. `api-types/api.ts` gains the two fields below on `GroupJourney` and
`SharedJourney`. No new route and no migration; the OpenAPI document is
unchanged (these types are not in it).

- **New on each row of `GET /groups/{id}/journeys` and the "shared with me"
  journey list**, for the row's summarised leg, with the meaning
  `GET /Journeys/mine` gave them on 2026-11-22:
  - `trainDetail` (`"live"`, `"snapshot"`, `"unavailable"` or `null`): `live`
    while the train's data is held; `snapshot` when it was pruned but the leg
    kept its own copy; `unavailable` when pruned and no copy was kept; `null`
    for an open or untracked leg.
  - `snapshotAt` (RFC 3339 or `null`): when the copy was last written; set
    only with `snapshot`.
- **A pruned train's recorded outcome now fills the row.** For a matched leg
  whose train was pruned, `status` is `completed` or `cancelled` and
  `delayMinutes` (with `delayBasis` `public`) the arrival delay, from the
  outcome the leg recorded when it ended; both stay `null` when none was
  recorded. Before this, such a row read as a matched train with no status.
- A member sees no more than before: status, delay and where the detail comes
  from. The copy's document is never read, and the query gains no join.

## 2026-11-22: `GET /Journeys/mine` says where each row's train detail comes from (DS-638)

Additive. `api-types/api.ts` and `api-types/openapi/v1.json` gain the two
fields below on `JourneyListItem`. No new route and no migration.

- **New on each row of `GET /Journeys/mine`** (own, followed and group-shared
  journeys alike; also its delegated and `/v1` forms), for the row's current
  leg, with the same meaning as on `GET /Journeys/{id}`'s legs:
  - `trainDetail` (`"live"`, `"snapshot"`, `"unavailable"` or `null`): `live`
    while the train's data is held; `snapshot` when it was pruned but the leg
    kept its own copy; `unavailable` when pruned and no copy was kept; `null`
    for an open or untracked leg.
  - `snapshotAt` (RFC 3339 or `null`): when the copy was last written; set
    only with `snapshot`.
- **A pruned train's recorded outcome now fills the row.** For a matched leg
  whose train was pruned (`snapshot` or `unavailable`), `status` is
  `completed` or `cancelled` and `delayMinutes` (with `delayBasis` `public`)
  the arrival delay, from the outcome the leg recorded when it ended; both
  stay `null` when none was recorded. The journey-level counts
  (`finishedLegCount`, `cancelledLegCount`, `startedLegCount`), the choice of
  current leg and `finalArrivalDelayMinutes` read it too, so a journey whose
  trains were all pruned reads as finished, not as one that was never
  reported. Before this, such a row read as a matched train with no status.
- Nothing is read from the copy's document: the outcome comes from the leg's
  own `final_*` columns, and the query gains no join.

## 2026-11-22: `GET /Train/by-uid/{uid}/{date}` keeps serving a tracked train after it is pruned (DS-638)

Additive. `api-types/api.ts` and `api-types/openapi/v1.json` gain the two
fields below on `PublicTrainResponse`. No new route and no migration.

- **New on `GET /Train/by-uid/{uid}/{date}`** (and `/v1/Train/by-uid/...` for a
  personal token):
  - `trainDetail` (`"live"`, `"snapshot"` or `null`, the journey legs'
    `trainDetail` semantics): `live` when the shared `trains` row is held;
    `snapshot` when it is gone and the body is a journey leg's own copy
    (`journey_legs.final_snapshot`, DS-643): the train UID and id, headcode,
    ends, booked stops, origin platform, skipped stops and the recorded
    outcome (`status` `completed` or `cancelled`, `delayMinutes` at the leg's
    destination). A snapshot has no live movements, estimates, reasons,
    operator or `trackingPhase` (`null`). `null` for a timetable no train has
    reported on yet (`trainsId` 0), as before.
  - `snapshotAt` (RFC 3339 or `null`): when the copy was last written; set only
    with `snapshot`.
- **A held `trains` row is served without timetable rows.** The timetable
  tables are kept about 8 days and `trains` longer; the route reads the stops,
  platforms, matched ends and the movements, state and reasons from the
  `trains` row, so a train held after its timetable went was already served
  (its operator and service mode need the timetable and are then `null` and
  `train`). Covered by a test now.
- **The copy is only for a caller who may read the leg.** When neither a
  `trains` row nor timetable rows exist, the route looks for a journey leg with
  that train UID and service date and serves its copy only if the caller
  holds a session that may read the leg's journey (the owner, a group it is
  shared into, a follower), or sends the journey's share-link token in an
  `X-Journey-Share-Token` header. Anyone else, and a UID and date nobody has a
  copy of, get the same `404` as before; the route is otherwise still public.
  The session cookie must therefore reach this route: the website's
  `getPublicTrainByUidAndDate` does not forward it yet, so until it does only
  a call with a cookie or the share header (DS-MCP, a personal token) sees a
  snapshot.
- ds-workers keeping a journey's tracked `trains` rows live for the
  journey's lifetime (DS-638) makes `snapshot` the rare case: a leg whose train
  was already pruned, or restored from the archive.

## 2026-11-21: a train leg keeps its train's detail after the train is pruned (DS-643)

Additive. `api-types/api.ts` and `api-types/openapi/v1.json` gain the
fields below (and the `TrainDetail` schema). Needs ds-core v0.17.5 (`journey_legs.final_train_uid`,
`final_snapshot`, `final_snapshot_at`).

- **New on each leg of `GET /Journeys/{id}` and `GET /Journeys/shared/{token}`:**
  - `trainDetail` (`"live"`, `"snapshot"`, `"unavailable"` or `null`): where
    a matched train leg's `trackedTrainState` detail comes from. `live`: the
    train's data is held. `snapshot`: it was pruned (about 30 days after the
    service date) but the leg kept its own copy, so the train UID and id,
    booked times and stops, origin platform, skipped stops and the recorded
    outcome (`delayMinutes`, `status` `completed` or `cancelled`) are still
    served; there are no live movements, estimates, boards or reasons.
    `unavailable`: pruned and no copy was kept (a leg that finished before
    this change), so the stops are empty and the client should say the
    train's detail is no longer held, not that it is waiting for a first
    movement. `null`: no matched train yet, or an untracked leg.
  - `snapshotAt` (RFC 3339 or `null`): when the copy was last written; set
    only with `snapshot`.
- The copy is written by the hourly retention pass as soon as a leg has a
  train with calling points (the timetable is static), and again, with the
  outcome, when the leg completes. It is deleted with its leg and journey,
  exported in "Download my data" as the leg's `final_*` columns, removed with
  the account, and cleared when the leg's train is changed or untracked.
- `GET /Journeys/mine` rows are unchanged (they gain the same fields on 2026-11-22).

## 2026-11-20: opaque ids for deleted-journey records, personal tokens, webhook destinations and time-away periods (DS-534, wave 3)

Additive; the numeric ids stay in every schema. `api-types/api.ts` gains the
fields below; none of these types is in the `/v1` OpenAPI document, so
`api-types/openapi/v1.json` is unchanged.

- **New `publicId` (string), beside the numeric `id`, on** the rows of four
  tables, each with its own prefix and 32 lowercase hex digits (122 random
  bits, not derived from `id`):
  - `x_` deleted-journey records, `delegated_deletions`: `RecentlyDeletedJourney`
    (`GET /Journeys/recently-deleted` items) and `ConnectedAppDeletion`
    (`GET /public/account/connected-apps` `recentDeletions`). One id serves
    both lists.
  - `k_` personal API tokens: `PersonalTokenRow` (the `tokens` list, and
    `tokenNotice` of `GET /public/account/connected-apps-notice`) and
    `CreatedPersonalTokenResponse` (`POST /public/account/personal-tokens`).
  - `w_` webhook destinations: `WebhookDestination` (the `destinations` list,
    and the create and update responses).
  - `a_` time-away periods: `TimeAwayPeriod` (`GET`, and `period` of the
    `POST` and `PUT` responses of `/public/preferences/time-away`).
- **Every route that takes one of these ids accepts the number or the
  opaque id** in the path: `POST /Journeys/recently-deleted/{id}/restore`,
  `DELETE /Journeys/recently-deleted/{id}`,
  `DELETE /public/account/personal-tokens/{id}`,
  `PATCH` and `DELETE /public/account/webhooks/{id}`,
  `PUT` and `DELETE /public/preferences/time-away/{period_id}`. An opaque
  id that no row has, or another user's, answers what an unknown number
  does (404, and 204 for the two deletes that are idempotent: a token and a
  webhook destination); a segment that is neither a number nor that
  family's id answers 400, except a token's, which is still a 204 as it was
  for any non-number. A request body never carries one of these ids.
- Webhook destinations keep their numeric id as the primary key and as the
  additional authenticated data of the stored signing secret: the opaque id
  is only an alias resolved to the number before anything is decrypted, so
  no secret is re-sealed. The notifier's `token-created-{id}` tags and the
  delivery ids are unchanged.
- **Stage 2b** (`API_SERVE_NUMERIC_IDS=false`, as above) covers the four
  families by the naming rule: their `id` is served as `0` and the
  `publicId` stays. Before turning it off, the website must read `publicId`
  for these lists (the deployed one still reads `id`). `deletedJourneyIds`
  on the time-away and template responses has no opaque partner and is
  served as before; it leaves with the `deletedJourneyCount` cleanup.
- **Stage 3**: numeric ids in these paths are counted per family in
  `distant_signal_legacy_id_requests_total{kind="deletion"|"token"|"webhook"|"away"}`
  (registered at 0). Once a family has been at zero for 30 days its routes
  stop accepting numbers, as the earlier families will.
- The account export carries each row's `public_id` beside its numeric `id`
  (`connectedAppDeletions`, `recentlyDeletedJourneys`, `personalApiTokens`,
  `webhookDestinations`, `timeAway`).
- Requires ds-core v0.17.4 (`public_id` on the four tables, filled for
  existing rows).

## 2026-11-20: rate-limit series registered at 0, per-class fill gauges, and a bucket of their own for link-preview reads

Metrics and rate-limit behaviour, additive (DS-534); no route, field or
schema change, and the OpenAPI document and `api-types/api.ts` are
unchanged. No limit value changes.

- `distant_signal_api_rate_limited_total{class,caller}`,
  `distant_signal_api_rate_limit_peer_fallback_total{class}` and
  `distant_signal_api_rate_limit_service_auth_rejected_total{class,reason}`
  are registered at 0 when the api starts, for every label set the limiter
  can produce (and the personal-token listener's three), so `increase()`
  sees the first hit after a restart.
- New gauges, refreshed every 15 s (one pass over the limiter's table, never
  per request), labelled by `class` and `caller` only (never a client
  address or key):
  `distant_signal_api_rate_limit_max_fill_ratio` is the fullest tracked
  bucket, 0 when idle and 1 when that client's next request would be
  refused; `distant_signal_api_rate_limit_keys_near_limit` counts tracked
  buckets at or above 0.8. Sampled, so use `max_over_time` for history.
- `GET /Train/by-uid/*` carrying `X-DS-Preview: 1` (the frontend's
  link-preview reads, which carry no `X-Real-IP` so Next's data cache is
  shared) is charged to one bucket of its own, `caller="preview"`
  (`svc:preview`), instead of the frontend pod's shared per-peer
  `train_by_uid` bucket: a crawler spending it no longer fails other
  peer-keyed reads, and they no longer fail previews. Sized by
  `API_RATE_LIMIT_TRAIN_PREVIEW_PER_MINUTE` (default 600) and
  `API_RATE_LIMIT_TRAIN_PREVIEW_BURST` (default 200), settable through
  `api.extraEnv`. The marker is honoured only from a peer whose
  `X-Real-IP` is believed (`API_RATE_LIMIT_TRUST_X_REAL_IP`,
  `API_RATE_LIMIT_TRUSTED_PROXIES`), only on `/Train/by-uid/*`, and only
  for an anonymous request; the frontend's `/api` proxy never forwards it.
  Without the header nothing changes.
- Docs fix: `POST /public/events` under an MCP bearer is charged to the
  `svc:mcp` bucket of the `events` class, not per IP.

## 2026-11-20: ids nothing uses are no longer served; `deletedJourneyCount` added (DS-534)

Cookie-only website responses; none of these types is in `/v1`
(`api-types/openapi/v1.json`) or reachable by a personal token or a
delegated client, so the `/v1` breaking-change check is not engaged. No
migration, grant or schema change: the database columns stay (the account
export, which serialises the rows, is unchanged).

- **Removed** (the website reads none of them; DS-MCP's types have none of
  them; each was a counter of the owner's own rows with no route to take it):
  - `RevisionLeg.ticketIds` (`GET /Journeys/{id}/revisions`). Retention still
    reads `journey_revision_legs.ticket_ids` internally.
  - `JourneyTemplateLegDetailResponse.id`, a regular journey's leg
    (`GET /JourneyTemplates/{id}`). A leg is identified by its position.
  - `RecentlyDeletedJourney.journeyId` and `ConnectedAppDeletion.journeyId`
    (`GET /Journeys/recently-deleted` and the Connected apps page): the id of
    a journey that no longer exists.
- **Added**: `deletedJourneyCount` (integer, the length of
  `deletedJourneyIds`) beside `deletedJourneyIds` on `TimeAwayResponse`
  (`POST`/`PUT /public/preferences/time-away`), `SetTemplateActiveResponse`
  (pause, resume, pause until) and `SkipTemplateDateResponse` (skip).
- **Not removed yet**: `deletedJourneyIds` is still served, because the
  deployed website reads its length. Stage 2, a later change after a frontend
  that reads `deletedJourneyCount` is deployed: drop `deletedJourneyIds` from
  the three responses (and its entries in the numeric-id guard's allowlist).
  A client should read the count, not the array.
- The stage 2b list of ids "not changed" (2026-11-18) therefore shrinks to
  the time away, webhook, personal token and deleted-journey record ids and
  `deletedJourneyIds`.

## 2026-11-19: a missed train's alternatives offer the next morning's first trains from 20:00, not only after midnight

Behaviour change, additive (DS-534); no field, schema, migration or grant
change, and the OpenAPI document and `api-types/api.ts` are unchanged.

- `GET /Journeys/{id}/legs/{legId}/alternatives?cause=missed|cancelled|connection`
  (and the suggestions stored for a break of those causes) searched the
  leg's own service date and the next only once the clock was past that
  date's midnight, so at 23:47 a traveller who missed the last train was
  offered no morning train until 00:00. Now the next service date is
  searched too from 20:00 London on the leg's date (wall-clock, so also on
  the clock-change days), and at any hour when the leg's own date has no
  train left to offer. The next date's trains are searched from its midnight
  and merged as before (`serviceDate` of that date, real instants), then
  ranked and cut to nine like every set: a morning train appears where no
  earlier arrival beats it, so a late train of the leg's date still ranks
  first. A request is still allowed only inside the miss window (`409
  miss_window_closed` after 04:00 London the next morning); no bound is put on
  the next date's departures, so the 05:00 first train is offered.
- `cause=choice` is unchanged: it adds the next date only once past midnight,
  as before.
- `distant_signal_api_replan_across_midnight_total` gains a `reason` label
  (`past_midnight`, `evening`, `nothing_left`); the unlabelled series is
  replaced by the three, so sum over `reason`.

## 2026-11-18: `API_SERVE_NUMERIC_IDS` withholds the numeric ids beside opaque ones (stage 2b of the opaque ids, off by default)

No change in behaviour until the switch is turned (DS-534). The chart's
`api.extraEnv` sets `API_SERVE_NUMERIC_IDS=false` to start stage 2b with no
new image; unset, empty or `true` (the default) serves the numeric ids as
before, and anything else is a startup error. The OpenAPI document and
`api-types/api.ts` are unchanged: every numeric field stays in its schema,
required where it was required, so the `/v1` breaking-change check does not
see this.

- **What changes when it is `false`.** In every JSON response on the public,
  delegated and personal-token listeners, a numeric id that has an opaque id
  beside it is served as `0` (each number of an id array as `0`, so an array
  keeps its length and its order against its `...PublicIds` array). A
  `null` stays `null` (a non-owner's `openBreakId`, a journey with no
  source regular journey). The opaque ids are untouched. The pairs are found
  by name: `publicId` beside `id`, `<x>PublicId` beside `<x>Id`,
  `<x>PublicIds` beside `<x>Ids`. That is every family with opaque ids:
  journeys (`id`, `legId`, `trainSubscriptionId`, `openBreakId`,
  `sourceTemplateId`, `journeyId` in the group, reliability, replace,
  restore, itinerary, tracking and Irish-train responses), legs (`legId`,
  `legIds`, `newLegIds`, `replacesLegIds`, `triggerLegId`, `throughLegId`,
  `rejoinsLegId`, `fromLegId`, `sourceLegId`), tracked trains (`id`,
  `trackingId`, `trainSubscriptionId`, `journeyIds`,
  `singleLegJourneyIds`), push devices (`id`), breaks (`id`, `breakId`,
  `openBreak.id`) and regular journeys (`id`, `templateId`, `templateIds`,
  `returnTemplateId`, `pairedTemplateId`, `sourceTemplateId`). Group member
  ids were never numeric.
- **Not changed, because they have no opaque id yet:** time away period ids,
  webhook and personal token ids, connected-app deletion ids,
  `RecentlyDeletedJourney.id` and `.journeyId`, a template leg's `id`,
  `RevisionLeg.ticketIds`, `deletedJourneyIds` (and `trainsId`, already
  `0`). The account export keeps its numeric ids: it is the owner's own data
  and its rows join on them.
- **A new response type is covered when it names its ids the same way.** A
  test reads the generated `api-types/api.ts` and fails for a numeric id in a
  type that has opaque ids but no opaque partner of its own.
- **Requests are not changed.** A numeric id is still accepted in a path or a
  body (stage 3), and still counted in
  `distant_signal_legacy_id_requests_total{kind}`.
- **Metrics.** `distant_signal_api_serve_numeric_ids{mode}` is `1` on the
  current mode (`served` or `withheld`) and `0` on the other;
  `distant_signal_api_numeric_ids_withheld_responses_total` counts rewritten
  responses; `distant_signal_api_numeric_ids_unprocessed_total{reason}`
  counts a JSON response too large (over 16 MiB) or of unknown size, sent
  unchanged.
- **The gate for turning it on.** Seven days after both the website and DS-MCP
  are on a build that reads the opaque ids only, and
  `distant_signal_legacy_id_requests_total` shows no numeric id sent by
  either (the request side; reads are what this changes). The website's
  remaining reads of a numeric id (React keys, set membership and ordering
  that compare ids) must be fixed first: see the pull request. Stage 3, the
  api refusing numeric ids in requests, follows once the counter has been at
  zero for 30 days.
- **Rollback.** Remove the env var (or set it to `true`) and restart: the
  numeric ids are served again. Nothing is stored differently.

## 2026-11-18: `stanox_crs` gains five stations the CIF leaves ambiguous (DS-534)

No schema or route change. `GET /public/stanox-crs` (and the TRUST movement
consumers, which read the same table) gain five rows, from a reviewed
tie-break table in `crates/schedule-reference/src/stanox_tiebreak.rs`.
A STANOX that the CIF `TI` records map to two real CRS (the international
and domestic sides of one station) used to be left out of `stanox_crs`
entirely, so TRUST movements at it were dropped. Now:

| STANOX | CRS | TIPLOC | Other CRS under it (still in `tiploc_crs`) |
| --- | --- | --- | --- |
| `52215` | `SDI` | `STFORDI` | `SFA` |
| `63631` | `SPX` | `STPANCI` | `STP` (served by STANOX `63630`) |
| `86935` | `POO` | `POOLE` | `PFT` |
| `89428` | `AFK` | `ASHFKY` | `ASI` |
| `89530` | `EBF` | `EBSFLTI` | `EBD` |

`87981` (two Brighton sidings, `X` pseudo-codes only) stays excluded, as does
any STANOX not in the table. No STANOX that already resolved changes.
`stanox_crs` stays one CRS per STANOX, so the other CRS of each pair still
has no `stanox_crs` row; `tiploc_crs` is unchanged.

Rollout: the rows appear on the next `schedule-reference` publish after the
new image runs (that service only; `schedule-ingest` is not rebuilt by this
change). The TRUST consumers reload the table every `STANOX_CRS_RELOAD_SECS`
(3600), so movements at these stations start resolving within an hour of the
publish.

## 2026-11-18: Opaque break and regular-journey ids; `trainsId` is always `0` (wave 2 of the opaque ids, stage 1)

Additive, plus two behaviour changes below (DS-534). Needs ds-core v0.17.3's
`journey_breaks.public_id` and `journey_templates.public_id` migrations
applied first (`20261118140000` to `20261118150200`). The `/v1` OpenAPI
document only gains optional `...PublicId` properties and a `deprecated`
flag, so the breaking-change check passes: no field is removed, made
optional or retyped.

- **Formats.** `b_` a break and `r_` a regular journey (a `journey_templates`
  row), each followed by 32 lowercase hex digits (34 characters, 122 random
  bits, not derived from the numeric id). Opaque strings; never all digits.
- **Routes take either form.** The break in `POST
  /Journeys/{journeyId}/breaks/{breakId}/dismiss`; the regular journey in
  `{templateId}` of `GET`, `PUT` and `DELETE /JourneyTemplates/{templateId}`
  and of its `materialize`, `active`, `extra-dates`, `extra-dates/{date}`,
  `paused-until`, `skip`, `skip/{date}` and `pair` routes. Request bodies
  take either, as a number or a string: `breakId` of `POST
  /Journeys/{id}/replan/preview` and `POST /Journeys/{id}/replan/accept`. A
  segment that parses as an integer is a numeric id; anything else must have
  the kind's shape, else `400` (another kind's id is a `400`). An id nobody
  has, someone else's, and a numeric id nobody owns answer the same `404`
  (`409 break_gone` on `replan/preview`, as an unknown numeric `breakId`
  always did).
- **Idempotency.** `POST /Journeys/{id}/replan/accept` hashes the break it
  resolved to, so a retry with the same `Idempotency-Key` that names the
  break in the other form is the same request, not a `409
  idempotency_conflict`.
- **Responses add the opaque id next to the numeric one**, named as for
  journeys. Breaks: `publicId` beside `id` on the break (`BreakResponse`:
  `GET .../breaks/current`, the `replan/preview` answer, the `409
  suggestion_stale` body's `break`) and on `openBreak` of `GET
  /Journeys/{id}` (and `/v1`); `openBreakPublicId` beside `openBreakId` on
  the journeys list (`GET /Journeys/mine`, `/v1/Journeys/mine`);
  `breakPublicId` beside `breakId` on `GET /Journeys/{id}/revisions`
  (`null` with it). Regular journeys: `publicId` beside `id` on `GET
  /JourneyTemplates/mine` and `GET /JourneyTemplates/{id}`;
  `pairedTemplatePublicId` beside `pairedTemplateId` on both;
  `sourceTemplatePublicId` beside `sourceTemplateId` on `GET
  /Journeys/{id}` and the journeys list (owner only, as the numeric one);
  `templatePublicId` and `returnTemplatePublicId` beside `templateId` and
  `returnTemplateId` on `POST /JourneyTemplates`; `templatePublicIds` beside
  `templateIds` (same order) on `PUT .../active`, `PUT .../paused-until` and
  `POST .../skip`. The data export's `journeyBreaks` and `journeyTemplates`
  rows carry a `public_id` column.
- **Behaviour change: a non-owner reader does not get the break's number.**
  For a reader who does not own the journey (a group member, or a follower),
  `GET /Journeys/{id}` serves `openBreak.id` as `0` (still a required
  integer) and `openBreak.publicId`; the journeys list serves `openBreakId`
  as `null` and `openBreakPublicId` for a followed or group-shared journey.
  The owner keeps the real `id` until stage 2b. The anonymous share view
  still serves no `openBreak` (`disrupted` says there is one), as before.
- **Behaviour change: `trainsId` is always `0`.** `GET
  /Train/by-uid/{uid}/{date}` (and `/v1/Train/by-uid/...`) and the
  `liveStatus` of the line trains (`GET /public/lines/{id}/trains`) used to
  carry the shared train catalogue's row number, `0` only for a
  schedule-only train. It is now `0` always: nothing a client can do with
  it (no route takes it) and it grew when anyone looked a train up. The
  field stays a required integer, so a client that validates it as a number
  keeps working, and it is marked `deprecated` in the OpenAPI document.
- **Counter.** `distant_signal_legacy_id_requests_total{kind}` also has
  `kind="break"` and `kind="template"` (registered at 0): a request that
  named a break or a regular journey by its numeric id.
- **Not changed yet:** the numeric ids stay in the owner's responses, a
  template leg's `id`, `RevisionLeg.ticketIds`, `deletedJourneyIds`, and the
  webhook, personal token, time away and deleted-journey ids are a later
  stage or not planned.
- **Plan.** Stage 2b: the owner's responses stop returning the real
  `id`, `openBreakId`, `breakId`, `sourceTemplateId` and the template
  ids (`0` or `null` in `/v1`, which only grows), 7 days after the website
  and DS-MCP use the opaque ids. Stage 3: numeric ids are refused once the
  legacy counter for the kind has been at zero for 30 days. The break
  notification's link (`?break=<n>`) moves to the `b_` id in the notifier.

## 2026-11-18: `GET /Trips/plan` train legs add `live.arrivalIsActual`

Additive (DS-534); no schema, migration or grant change, and the OpenAPI
document is untouched (the planner is not in the personal-token surface).

- `legs[].live.arrivalIsActual` is `true` when the arrival at the alighting
  stop is an actual: TRUST reported the train arriving at (or passing) it, or
  the Push Port has an actual arrival there. Then `live.arrivalDelayMinutes`
  is how late the train arrived (`0` for on time). It is absent, never
  `false`, when the arrival is still an estimate: a delay carried forward
  from an earlier call, a Push Port forecast or the board's estimate.
- A client that does not read it is unchanged; one that does should treat
  absent as "expected".

## 2026-11-18: member ids take an `m_` prefix; the members routes accept both forms

Additive for the api (DS-534); no schema change in this release. It works
against the current schema and the one after the ds-core migration that
follows, so it can deploy first.

- `memberId`, `ownerMemberId` and `addedByMemberId`/`grantedByMemberId` are
  opaque strings. Today they are 32 lowercase hex digits; once ds-core's
  `20261118130000` has run they are `m_` and the same 32 hex digits (34
  characters, the member's existing id with the prefix, so every id stays
  stable). Clients must not parse them, check their length or compare them
  across the change: store and send back whatever the api returned.
- The `{member}` segment of the members routes (`DELETE`, `.../promote`,
  `.../demote`) accepts the `m_` form and the bare 32 hex form, before and
  after the migration, and both name the same member. An id that names no
  member of that group (another group's included) is the same `404` as
  before. The caller's own account id is still accepted there for leaving.
  A segment that is not an id is a `404` too, not a `400`, because an
  account id is an arbitrary string.
- The bare form is deprecated and will be dropped once
  `distant_signal_legacy_member_id_requests_total` stays at zero.

## 2026-11-18: `GET /Trips/plan` live times fall back to Darwin where TRUST has no data

Behaviour change, additive (DS-591); no schema, migration or grant change
(the generated types and the OpenAPI document are untouched). A train leg's
`live.delayMinutes`, `live.arrivalDelayMinutes` and `liveFeasible` are the
same fields as before, now more often right.

- TRUST has no report for a minority of trains (and reports at timing
  points only), so a late train it has not reported was planned as on time. For the
  trains of the plan being annotated or re-planned, a call TRUST has no data
  for now gets Darwin's Push Port times: an actual time where there is one,
  else its forecast when the train has no TRUST state or a stale one. A late
  first leg can now make a change infeasible, re-plan the journey onto a
  later train, and show its `arrivalDelayMinutes`.
- TRUST stays the default. A call TRUST has reported keeps TRUST's delay (a
  Darwin time never lowers it), and a train with fresh TRUST state keeps its
  carried delay for the calls ahead, except where Darwin has an actual time
  for a call TRUST never reported.
- Not changed: saved-journey feasibility, journey breaks and notifications
  do not use Darwin times. `TRIP_PLAN_LIVE_DARWIN_ENABLED=false` turns the
  fill off. See `docs/trip-plan-live.md`.

## 2026-11-18: `GET /Journeys/{id}/legs/{legId}/candidates?earlier=N` adds the trains just before the search

Additive (DS-589); no migration or grant change. Without `earlier` the
response is exactly what it was, so the order of deploys does not matter.

- `earlier=N` (a whole number, default `0`, at most `5`; more is clamped;
  anything else is a `400`) adds `earlier`: up to N trains leaving
  just before the search's earliest departure (`departAfter`, the leg's or
  an edited search's), in departure order, with the same row shape as
  `results`. They search the same stations, filters and operator as the
  window. `earlier` is absent when none were asked for or found, and on any
  page after the first (`after` set). With no `departAfter` the window
  already starts with the day's first train, so there is none.
- Only trains the traveller can still catch are offered. On today's
  (London) date, a train that has already left (its timetabled departure is
  before now) is not; a past date has none; a future date has no such
  bound (planning ahead). For a leg after the first, a train that leaves
  before the traveller is ready for it is not either: the previous leg's
  arrival (live where it is running, else timetabled) plus the change time,
  the time the "Choose another train" flow uses. When the journey's legs
  cannot be read, none are offered.
- The window's own rows are unchanged: they still list every train in the
  search, including ones already gone today. The currently picked train is
  not marked in either list; compare its `uid`.

## 2026-11-18: the anonymous share view serves no numeric ids (stage 2a of the opaque ids)

Behaviour change for `GET /Journeys/shared/{token}` only (DS-534); no
migration, grant or schema change (the generated types and the OpenAPI
document are untouched).

- `GET /Journeys/shared/{token}` (no session) now returns `0` in every
  numeric id field, where it returned the real row id. `0` means "not
  available: use `publicId`". The fields stay in the schema as required
  integers and strings.
  - `id` (the journey's) and each `legs[].id` are `0`.
  - Each `legs[].trackedTrainState.id` is `0` and its `publicId` is `""`.
    Its `journeyIds`, `journeyPublicIds`, `singleLegJourneyIds` and
    `singleLegJourneyPublicIds` are absent, as in every read but the owner's
    `GET /Train/{trackingId}`.
  - `sourceTemplateId` is `null` and each leg's `replacesLegIds` and
    `replacesLegPublicIds` are `[]`.
- The journey's `publicId` (`j_...`) and each leg's `publicId` (`l_...`) are
  still served: they are what a signed-in visitor follows the journey by and
  what keys a leg. Everything else the view shows is unchanged.
- Every authenticated read serves the real ids exactly as before: the owner's
  `GET /Journeys/{id}` and `GET /Train/{trackingId}`, a group member's view,
  and a signed-in visitor who follows through the link (the trimmed view,
  with its numeric ids), until stage 2b.
- The website's share page, preview and card never read the numeric ids (they
  use `publicId`), so it needs no change.

## 2026-11-18: after midnight, a journey's alternatives include the next service date's trains

Additive behaviour (DS-534); no field, migration or grant change, and the
generated types are untouched.

- `GET /Journeys/{id}/legs/{legId}/alternatives`, `POST .../replan/preview`,
  `POST .../replan/accept`'s re-plan and the break sweep's suggestions search
  a service date on its own clock. Past that date's midnight (the search
  starts at 00:00 or later the next morning, which the miss window allows
  until 04:00) they used to see only the leg's own date, so a traveller who
  missed the last train at 23:50 was offered nothing when the next one was
  at 05:00 the next morning. They now also search the next service date from
  the same moment, as `/Trips/plan?acrossMidnight=true` does, and merge the
  two plans: more alternatives, none removed.
- The extra suggestions' first train carries `serviceDate` of the next day
  (`legs[].serviceDate`), with `departure`/`arrival` (and `scheduledDeparture`
  and `scheduledArrival`) as the real instants. A client replaces with it as
  with any other: `POST .../legs/{legId}/replace` with that `serviceDate`
  (inside the 28-day tracking horizon, as before); the journey's leg is then
  dated the next day and its own miss window runs to 04:00 the morning after
  that date. The original leg's window, `leg.departed` and `leg.arrived`,
  `originCrs` and the idempotency hash are as before.
- Only searches that start past midnight on the leg's date do this; a search
  made before midnight is unchanged and does not see the next morning's
  trains (a separate decision). With no timetable published for the next
  date the search is the leg's own date's, as before. A regular journey's
  plan sweep never crosses midnight.
- `distant_signal_api_replan_across_midnight_total` counts the searches that
  loaded the next date's graph.

## 2026-11-18: `?before=` takes a leg's opaque id; an idempotent replace retried by opaque id

Additive (DS-534); no field, migration or grant change.

- `POST /Journeys/{id}/legs?before={legId}` ("add a leg at the start" and
  before any other leg) takes the leg's `publicId` (`l_...`) as well as its
  numeric `id`: the last query parameter that took only a number. An
  unknown `l_` id is the same `404` as an unknown number
  (`no journey leg with that id to add before`), another traveller's leg is
  a `404`, and a value that is neither form (a `t_` id, a short id, text,
  an empty value) is a `400` whose message says `a leg id is a number or a
  l_ id`. A numeric `before` is counted in
  `distant_signal_legacy_id_requests_total{kind="leg"}`.
- **Every place that takes a journey, leg, tracked-train or device id now
  takes the opaque form** (stage 3 can refuse numbers): the paths
  `{journeyId}`, `{legId}`, `{trackingId}`, `{trainSubscriptionId}` and a
  device's `{id}` on every route including `/v1` and the delegated
  routes; the bodies `throughLegId` (`replace`), `fromLegId`
  (`replan/preview`), `trainSubscriptionId` (`POST /groups/{id}/trains`)
  and `journeyId` (`POST /groups/{id}/journeys`, and `POST /JourneyTemplates`
  `fromJourney`); and now the `before` query. The numeric ids that remain
  are not one of those four kinds and are a later wave: journey templates
  (`/JourneyTemplates/{id}`), a break (`{breakId}`, `breakId` in the
  `replan/preview` and `replan/accept` bodies), a revision number, a
  recently deleted journey's record (`/Journeys/recently-deleted/{id}`),
  tickets (`/Train/tickets/{ticketId}`), time away periods, webhooks and
  personal tokens.
- **A retry of `POST .../legs/{legId}/replace` that names the replaced legs
  by their `l_` ids is the same request.** A replace deletes the legs it
  replaces, so a retry made after the first request went through could no
  longer look the `l_` id up (in the path or `throughLegId`) and was a
  `409 idempotency_conflict` instead of the replayed answer, the case an
  `Idempotency-Key` exists for. The api now keeps each replaced leg's
  opaque id with the stored response, so a retry by opaque ids, by numbers
  or by one then the other replays the first response (nothing is written
  twice). A different request under the same key, and an `l_` id the key
  never replaced, are still `409`. The stored ids are never served.
- **Do not rely on `replacesLegPublicIds`.** A leg a replacement replaced
  no longer exists, so every entry of `replacesLegPublicIds` (beside
  `replacesLegIds` on `GET /Journeys/{id}` legs) is an empty string, by
  design, and `sourceLegPublicId` of a revision leg is `null` for the same
  reason. Use the revisions (`GET /Journeys/{id}/revisions`, each leg's
  `trainUid` and `fate`) to read what a plan replaced. Stage 2b may drop
  `replacesLegIds` and `replacesLegPublicIds` together.
- A stored break's suggestions carry no opaque leg ids (older ones never
  did); they are filled when the break or the alternatives are served,
  with one lookup for the whole set. A leg that no longer exists leaves its
  `throughLegPublicId`, `legPublicId` or `fromLegPublicId` as `""` (and
  `rejoinsLegPublicId` as `null`): a client that needs one re-plans
  (`POST /Journeys/{id}/replan/preview`) rather than reading a stored set.

## 2026-11-18: `DELETE /groups/{id}` can refuse a group that has changed

Additive (DS-534); no field, migration or grant change. Older callers keep
the unconditional delete, so the order of deploys does not matter.

- `DELETE /groups/{id}` takes an optional query parameter
  `expectedMemberCount` (an integer): how many members, the owner included,
  the caller was shown (`memberCount` of `GET /groups/{id}`). When it is
  given and the group's member count is different at the moment of the
  delete (read under the same lock as the delete, so a join cannot slip in
  between), the route answers `409` and deletes nothing:
  `{"error":"group_changed","message":"This group has changed since you opened it. Check who is in it before deleting.","memberCount":<current>}`
  (`application/json`; clients match on `error`). A value that is not an
  integer is a `400`.
- Without the parameter nothing changes: the owner's delete is
  unconditional and `204`. Authorisation is unchanged (owner only: `403` for
  another member, `404` for a non-member), and a non-owner never sees a
  count. A retried delete is still `404`.
- Why: a client that asks a sole owner to confirm deleting a group nobody
  else is in (see below) would otherwise delete a group someone joined in
  the meantime.

## 2026-11-18: Opaque leg, tracking and device ids (stage 1 of 3)

Additive (DS-534); needs ds-core v0.17.0's `public_id` migrations on
`journey_legs`, `train_subscriptions` and `push_subscriptions` applied first
(`20261118100000` to `20261118120200`). Same reason and same plan as the
journey ids below: the numeric ids are global sequences. Journey legs,
tracked trains (`train_subscriptions`, the "tracking id") and push devices
now have an opaque id and the numeric one is **deprecated**.

- **Formats.** Each is a one-letter prefix, an underscore and 32 lowercase
  hex digits (122 random bits, not derived from the numeric id), 34
  characters: `l_` a leg, `t_` a tracked train, `d_` a push device (`j_` a
  journey, as before). Treat them as opaque strings. They can never be all
  digits.
- **Routes take either form.** A leg in `{legId}` on `/Journeys/{journeyId}/legs/{legId}`
  and its `candidates`, `train`, `ticket`, `ticket/pkpass`, `alternatives`
  and `replace`; a tracked train in `/Train/{trackingId}` and
  `/Train/{trackingId}/name`, and in `DELETE
  /groups/{id}/trains/{trainSubscriptionId}`; a device in `DELETE
  /notifications/devices/{id}`. Request bodies take either, as a number or a
  string: `throughLegId` of `POST .../legs/{legId}/replace` (an `Idempotency-Key`
  retry that names the leg in the other form is the same request, not a
  `409`) and `trainSubscriptionId` of `POST /groups/{id}/trains`. A segment
  that parses as an integer is a numeric id; anything else must have the
  kind's shape, else `400` (another kind's id, such as a `t_` id where a leg
  is expected, is a `400`).
- **`404` is uniform**, as for journeys: an id nobody has, someone else's,
  and a numeric id nobody owns answer the same `404`.
- `POST /Journeys/{id}/replan/preview` takes either form in `fromLegId` too.
- **Responses add the opaque id next to the numeric one**, named as for
  journeys: `publicId` on the object itself, `<thing>PublicId` for a
  reference and `...PublicIds` arrays in the same order as the numeric ones.
  - Legs: `publicId` beside `id` on a journey leg (`GET /Journeys/{id}`,
    `/v1/Journeys/{id}`); `legPublicId` beside `legId` on the journeys list
    (`GET /Journeys/mine`, `/v1/Journeys/mine`), `POST /Journeys`, `POST
    /Journeys/{id}/legs`, `POST /Journeys/itinerary` (the answer and each of
    its `legs`) and the reliability trains (`null` for a replaced train);
    `legPublicIds` beside `legIds` on the template `materialize` answer;
    `newLegPublicIds` beside `newLegIds` on the replace, accept and revert
    answer; `triggerLegPublicId` beside `triggerLegId` on the break and the
    journey's `openBreak`; on the alternatives (`ReplanSuggestion`)
    `throughLegPublicId` and `rejoinsLegPublicId`, on the set `fromLegPublicId`,
    on its `trigger` `legPublicId` (filled each time a set is served: a leg's
    id is as short-lived as its plan); `sourceLegPublicId` beside
    `sourceLegId` on `GET /Journeys/{id}/revisions` legs (`null` when the leg
    no longer exists, as a replaced leg does not); and
    `replacesLegPublicIds` beside `replacesLegIds`, whose entries are empty
    strings for legs that have been replaced and so no longer exist.
  - Tracked trains: `publicId` beside `id` on `GET /Train/mine` and
    `GET /Train/{trackingId}` (also the `trackedTrainState` of a journey
    leg); `trackingPublicId` beside `trackingId` on `POST /Journeys`, `POST
    /Journeys/{id}/legs`, `POST /Journeys/itinerary`, `POST
    /Journeys/irish-train`, `POST /Train/track` and `POST
    /Train/by-uid/{uid}/{date}/track`; `trainSubscriptionPublicId` beside
    `trainSubscriptionId` on the group and shared trains and on the journeys
    list.
  - Devices: `publicId` beside `id` on `GET /notifications/devices`.
  - `journeyIds` is filled only on the owner's `GET /Train/{trackingId}`,
    never on a journey's or a group's view of a train.
  - ICS event identifiers: a journey created before 2026-11-25T00:00:00Z
    keeps `UID:journey-{id}@host` (and `claim-{id}@host` for its Delay Repay
    reminder), so no event is replaced in a subscriber's calendar; one
    created at or after it uses `journey-{publicId}@host` (and
    `claim-{publicId}@host`). The single-journey download's file name
    follows: `journey-{publicId}.ics` for a new journey, `journey-{id}.ics`
    for an older one. The feed lists only journeys that have not set off, so
    the numeric UIDs age out.
- **Not changed yet:** the numeric ids stay in every response, including the
  anonymous `GET /Journeys/shared/{token}`; journey templates, template legs,
  breaks, tickets, webhooks, personal tokens and the other numeric ids that
  are not a journey, leg, tracked train or device are a later wave; so is
  `trainsId` on the train responses.
- **Counter.** `distant_signal_legacy_id_requests_total{kind}` counts the
  requests that named an object by its numeric id (`kind` is `journey`,
  `leg`, `tracking` or `device`; registered at 0). It is the evidence for
  stage 3 below.
- **Plan** (journeys included): stage 1c, the website, the notifier and
  DS-MCP move to the opaque ids. Stage 2a: the anonymous share view stops
  returning numeric ids, tracked-train ids and the template id (the numeric
  fields become optional in the types). Stage 2b: no response returns the
  numeric `id`, `journeyId`, `journeyIds`, `singleLegJourneyIds`, `legId`,
  `legIds`, `newLegIds`, `replacesLegIds`, `trackingId`,
  `trainSubscriptionId` or a device's `id` (breaking, `/v1` and delegated
  included); not before the website that reads the opaque ids has been
  deployed for 7 days, DS-MCP is released on them and the personal-token
  OpenAPI document has shown this notice for the same 7 days. Stage 3: numeric
  ids are refused (`400`) once `distant_signal_legacy_id_requests_total` has
  been flat at zero for 30 days; old notifications, bookmarks and downloaded
  `.ics` files that carry numeric ids stop resolving then.

## 2026-11-17: Undoing "I missed this train" lasts until the replacement leaves

**Behaviour change** (DS-534, the missed-train redesign, part 3); no field, migration or grant change.

- `canRevert` on `GET /Journeys/{id}/revisions` and `POST
  /Journeys/{id}/revisions/{no}/revert` (the plan before a replacement the
  traveller made with `cause: missed`, revision cause `user_missed`) now
  hold until the replacement's first new train leaves, at most an hour
  after the change. Before, it was 2 minutes for every cause, so a revert
  was refused once a missed train had been noticed to be a mistake. Other
  causes keep the 2 minutes, and an earlier plan can still be gone back to
  while all its trains are still to leave. A revert is refused with `409
  revision_gone` as before once it no longer applies, and with `409
  leg_travelled` once the replacement has run.
- A journey that had gone to Past because its last train arrived is
  Upcoming again once a replacement for a train still to come is accepted
  (the lists derive it from the current legs); no field changes.

## 2026-11-17: Alternatives can start from another station and say what the train did

**Additive** (DS-534, the missed-train redesign, part 2); no migration or grant. The deployed frontend is unaffected: it sends neither new thing.

- `GET /Journeys/{id}/legs/{legId}/alternatives` takes an optional `from`
  (a station CRS, any case): search from there instead of the leg's
  boarding station. `from` that is not three letters, or not a station DS
  knows, is `400` (`invalid_station`: "Enter a valid station. Station codes
  are three letters, like WOK or EUS." / "We don't recognise that
  station."). The search time is unchanged (the later of now and when the
  traveller could board). The route rejects unknown query parameters, so a
  client sends `from` only once the api serving it is at this version.
- The returned `SuggestionSet` gains `leg: {departed, arrived} | null`
  (`AlternativesLegFacts`): whether the leg's train has left its boarding
  station and whether it ran to its alighting station (never `true` for a
  cancelled train). Facts for a confirmation, never a refusal. `null` on a
  break's stored suggestions, as before this change.
- `trigger.originName` is the leg's boarding station even when `from`
  moves the search; `originCrs` and `originName` are where it started.

## 2026-11-17: The sole owner can't leave a group; they delete it

**Behaviour change** (DS-534, round-2 security assessment); no field, migration or grant change. An older frontend shows its generic failure message for the new `409` until the frontend change ships, so deploy this api first.

- `DELETE /groups/{id}/members/{member}` (`{member}` the opaque member id or
  the caller's own account id) by the group's owner when they are its only
  member is refused with `409` and nothing is written:
  `{"error":"owner_must_delete","message":"You are the only member and the owner of this group, so leaving would delete it. Delete the group instead.","memberCount":1}`
  (`application/json`; every other error from this route stays plain text).
  Before, it answered `204` and deleted the group, with its shared trains,
  journeys and links, with no confirmation. `DELETE /groups/{id}` (owner
  only, `204`) is unchanged and is how a sole owner deletes the group.
  `memberCount` is the group's member count, always `1` here; `GET
  /groups/{id}` already gives `role` and `memberCount` for a client that
  wants to ask first.
- Unchanged: an owner who leaves a group with other members still hands
  ownership over (to the longest-standing admin, else the
  longest-standing member) and gets `204`; members and admins leave as
  before; deleting an account still deletes the groups it solely owns.
- Not changed: there is no route to hand ownership over without leaving.

## 2026-11-17: "I missed this train" no longer waits for the train to arrive

**Behaviour change** (DS-534, the missed-train redesign, part 1); no new field, migration or grant. Additive for every client; nothing a client calls changes shape.

- `GET /Journeys/{id}/legs/{legId}/alternatives?cause=missed|cancelled|connection`
  and `POST .../replace` with those causes (or with a break open on the
  leg) are judged by a *miss window* instead of by the train's arrival: open
  until 04:00 London the morning after the leg's service date. Before, they
  were refused with `409 leg_travelled` once the train had reached the leg's
  alighting station (or 30 minutes after its timetabled arrival), which is
  exactly when someone who got to the station too late asks. DS data never
  blocks a missed request: the traveller says whether they boarded.
- New `409 miss_window_closed` ("It's too late to change this journey.")
  once the window has closed, for those same causes. `cause=choice` ("Choose
  another train") with no break open keeps `409 leg_travelled` once the train
  has arrived, as do revert, repeat and a regular journey's plan.
- A replace over several legs (`throughLegId`, or an accepted break's
  range) for those causes is judged by its first leg's window only. Later
  legs of the range that have already run are replaced too and are
  `not_used` in the earlier plan; before, the whole replace was refused
  with `409 leg_travelled`.
- A cancelled train is never counted as having arrived while its miss window
  is open. Before, `leg_travelled` (and the break detector's "already
  travelled") applied to a cancelled train 30 minutes after its timetabled
  arrival: "Find another way" was refused and no cancelled or missed
  connection break was opened. Break detection and the alternatives now
  work on it until the window closes.
- New counter `api_journey_missed_total{state=before_departure|departed|arrived}`
  (`distant_signal_` prefix; registered at 0), one per accepted `cause:
  missed` replacement, by what the train had done when the traveller said so.

## 2026-11-17: Cookie mutations need a same-origin signal; push endpoints with userinfo refused

**Behaviour change** (DS-534, round-2 security assessment); no field, migration or grant change. Not part of the 2026-11-17 deploy 2.

- Session-cookie mutations (POST, PUT, PATCH, DELETE) are now refused with
  `403` ("cross-origin request rejected") unless they show they came from
  this app's own origin: a matching `Origin`, or with no `Origin` a
  matching `Referer` origin, or with neither `Sec-Fetch-Site: same-origin`.
  Before, a request with none of the three was accepted ("judged as
  before"), so `PUT /groups/{id}` with only the cookie returned `200`.
  `Sec-Fetch-Site` `cross-site`, `same-site`, `none` or any other value
  with no `Origin` is refused. The frontend proxy forwards the browser's
  `Origin` and `Referer` origin, and a browser always sends `Origin` on a
  non-GET `fetch`, so the site is unaffected; a non-browser client that
  authenticated with the session cookie alone must send `Origin`. Requests
  with no session cookie (personal tokens on `/v1`, delegated access, the
  service token, public anonymous writes) are not judged by this check.
- `POST /notifications/subscribe`: a push endpoint with a username or
  password (`https://user:pw@host/path`) is refused with the same `400`
  ("That push address can't be used. It must be a public https
  address.") as every other bad endpoint. It was accepted with `204`.

## 2026-11-17: Webhook address refusals share one message; group names refuse control characters

Behaviour fixes (DS-534, round-2 security assessment); no field, migration or grant change. Not part of the 2026-11-17 deploy 2.

- `POST /public/account/webhooks`: every refused address (not a URL, not
  https, a username or password, a `#fragment`, a private or loopback
  address, a name that does not resolve) is the same `400` with the message
  "That address can't be used. It must be a public https address.". The
  distinct messages ("address must be a valid URL", "address must start
  with https://", "address must be a public https address that resolves")
  were an internal-DNS probe; the reason stays in the server log. A private
  address and an unresolvable name now give identical responses. Name and
  secret messages are unchanged.
- `POST /groups` and rename of a group: a name with a line break or
  another control character is refused with `400` ("A group name can't
  contain line breaks or control characters."), as place and leg names
  already were. It was accepted with `200`.

## 2026-11-17: Personal account responses are `private, no-store`

Behaviour fix (DS-534, round-2 security assessment); no field, migration or grant change. Not part of the 2026-11-17 deploy 2. The personal-token, webhook, connected-app and calendar-feed account routes (`/public/account/personal-tokens`, `/public/account/webhooks`, `/public/account/connected-apps` and its consent step, `/public/account/calendar-feed`) and the account data export sent `Cache-Control: no-store`; they now send `private, no-store`, as every other personal response does. The frontend proxy relays the value. `/v1` responses are unchanged.

## 2026-11-17: Webhook secrets are sealed for their row (secret box stage 1b)

No change to any request or response (DS-534). The api now creates a
webhook destination by inserting the row, then sealing its secret for that
row's id and writing the sealed value in the same transaction, using
ds-core's context-aware secret box (`seal_in` with `webhook_destinations`
`secret_ciphertext` and the row id). The stored format is still the legacy
one (12-byte nonce), so the nonce CHECK holds and every existing row and
every older reader keeps working. Needs ds-core v0.16.0's library only: no
migration, no grants. Stage 2 (ds-core's write-format flip and CHECK
relaxation) is what makes new rows v2; see ds-core's docs/secret-box-aad.md.

## 2026-11-17: Opaque journey ids (stage 1 of 3)

Additive (DS-534); needs ds-core's `journeys.public_id` migration
(`20261117100000`) applied first. The numeric journey id is a global
sequence: it shows how many journeys the platform holds and invites probing
of neighbouring ids. Journeys now have an opaque `publicId`; the numeric
`id` is **deprecated** and will stop being returned.

- **Format.** `j_` and 32 lowercase hex digits (122 random bits, not derived
  from the numeric id), 34 characters. Treat it as an opaque string. It can
  never be all digits.
- **Every route that takes a journey id takes either form** in the path
  (`/Journeys/{journeyId}` and everything under it: legs, `calendar.ics`,
  `share-link`, `station-buffer`, `follow`, `repeat`, `move`,
  `regular-plan/accept`, tickets, `alternatives`, `replace`, `breaks`,
  `replan`, `revisions`, `suggestions-muted`, `operator-filter`;
  `DELETE /groups/{id}/journeys/{journeyId}`), including the delegated routes
  and `/v1/Journeys/{journeyId}` for personal tokens. `POST
  /groups/{id}/journeys` and `POST /JourneyTemplates` (`fromJourney`) take
  either in `journeyId`, as a number or a string. A segment that parses as
  an integer is a numeric id; anything else must have the `j_` shape, else
  `400`.
- **`404` is uniform.** Ownership is still decided in SQL on the resolved
  journey. A public id nobody has, one that is someone else's, and a numeric
  id nobody owns answer the same `404`.
- **Responses add the opaque id next to the numeric one.** `publicId` beside
  `id` on `GET /Journeys/mine` rows and `GET /Journeys/{id}`. `journeyPublicId`
  beside `journeyId` on `POST /Journeys`, `POST /Journeys/itinerary`, `POST
  /Journeys/irish-train`, tracking a train by pin and `POST
  /Train/by-uid/{uid}/{date}/track`, the template `materialize` response, the
  saved-again answer of Recently deleted (`restore`), the
  replace, accept and revert answer (`ReplaceResponse`), breaks, `GET
  /Journeys/reliability` (trains and journeys), and the group and shared
  journey rows. `journeyPublicIds` and `singleLegJourneyPublicIds` beside
  `journeyIds` and `singleLegJourneyIds` on the tracked-train list and state,
  in the same order.
- **Not changed yet:** the numeric ids stay in every response and on the
  tracked-train and journey template routes (a template's own id is a
  different id); `deletedJourneyIds`, a recently deleted journey's
  `journeyId` and a connected app's deletion log name journeys that no
  longer exist, so they have no public id; the calendar feed's event UIDs
  (`journey-{id}@host`) keep their numeric id so subscribers do not see every
  event replaced.
- **Plan.** Stage 2 (after the website and notifier use `publicId`): stop
  returning the numeric `id`, `journeyId`, `journeyIds` and
  `singleLegJourneyIds` (a breaking change, announced here first). Stage 3:
  stop accepting numeric ids on the routes.

## 2026-11-17: Per-group member tags

Behavioural, no field or type change; no migration or grant (DS-534). The
anonymous tag shown beside a member who has no showable name (`displayTag`
on `GET /groups/{id}/members`, `ownerTag` on `GET /groups/{id}`,
`addedByTag` on the shared trains, journeys and journey-follow
attributions, `grantedByTag` on shared custom lines) was a hash of the
member's account id, so one person wore the same tag in every group and two
groups' member lists could be joined on it.

It is now a hash of the group's id and the account id. The format is
unchanged: six lowercase hex characters (24 bits, so the collision odds in
one group are exactly what they were: about 1 in 90,000 for 20 members). The
same person has an unrelated tag in each group; the caller sees their own
tag as everyone else does; the tag is stable while the account is a member
and also across leaving and being re-added (unlike `memberId`, which is new
for a new membership). It is derived from the group id and not from
`memberId` because a custom line's grant outlives its grantor's membership,
so the grantor's `memberId` is gone while their `grantedByTag` must still
resolve.

Every displayed tag changes once on this release, a one-time reshuffle. A
client must treat the tag as an opaque display string, never store or
compare it across groups or releases.

## 2026-11-17: Opaque member ids in group responses

Additive (DS-534 assessment L12); needs ds-core v0.16.0's
`group_members.public_id` (a migration, applied first). The website must
move to `memberId` in the same deploy: a client that still sends another
member's `userId` to the member routes gets `404` (see below).

A group response used to carry every member's account id (`users.id`, the
login subject) to every co-member. It now carries an opaque id for the
membership instead: random, stable for that (group, user) membership,
different in every group, and not an account id.

- `GET /groups/{id}/members`: each member has `memberId` and `isMe`.
- `GET /groups/{id}`: `ownerMemberId` (the owner's) and `memberId` (the
  caller's own).
- `GET /groups/{id}/trains`, `/groups/{id}/journeys`,
  `/groups/{id}/lines/custom`, `/groups/shared-trains`,
  `/groups/shared-journeys`, `/groups/shared-custom-lines`: `addedByMemberId` or `grantedByMemberId` (null when
  the sharer has left the group) and `addedByIsMe` or `grantedByIsMe`.
- `DELETE /groups/{id}/members/{member}` and `POST
  /groups/{id}/members/{member}/promote` and `.../demote`: `{member}` is a
  `memberId`. The caller's own account id is still accepted for their own
  membership (leaving a group).
- `POST .../promote` and `.../demote` return `memberId`.

Deprecated, removed in a later release once the frontend has moved:
`GroupMember.userId`, `GroupDetail.ownerId`, `addedBy`, `grantedBy` and
`RoleChangeResponse.userId` are now present ONLY when the id is the
caller's own and are `null` for everybody else. They are typed
`string | null`. A client that sent another member's `userId` to the member
routes must send `memberId`: an account id other than the caller's gets
`404`. The tag (`displayTag`, `addedByTag`, `ownerTag`, `grantedByTag`)
was unchanged by this; it now changes per group, see 2026-11-17 "Per-group
member tags".

## 2026-11-17: Revoke the share and invite links on "log out other sessions"

No migration, grant or response change (DS-534).

- `POST /public/auth/sessions/revoke-others` takes two more optional body
  flags beside `revokeCalendarFeed` and `revokePersonalTokens`:
  `revokeShareLinks` revokes the journey share links the caller created,
  and `revokeInviteLinks` the group invite links the caller created. Both
  default to false (an empty body or `{}` is as before), and each is
  independent: `revokeShareLinks` leaves the calendar feed link alone (it
  has its own flag), and neither touches another user's links.

## 2026-11-17: an account re-key ends the old sessions; stricter re-key match (both optional)

No route, field or schema change. When account continuity re-keys an
existing account to a new login subject, the account's other sessions now
end (the login that caused the re-key keeps its own), so the previous
holder's cookies stop working; personal API tokens and delegated grants
are kept, as before. `ACCOUNT_CONTINUITY_REVOKE_TOKENS_ON_REKEY` (default
`false`) also revokes them. `ACCOUNT_CONTINUITY_REQUIRE_STRONG_MATCH`
(default `false`) makes a primary-sub match need a matching Discord id; a
weak one is declined and the login creates a new account
(`distant_signal_api_account_rekey_refused_total{reason}`, registered at 0).
`distant_signal_api_account_rekeys_total` and the `account_rekeyed` audit
line stay, and the line gains the revoked counts. See
[connected-apps.md](connected-apps.md), "What a re-key revokes" and "Strong
match". DS-MCP: no change needed; a user whose grants were revoked connects
again.

## 2026-11-17: Overnight walks, replayed movements and whole-word incident keywords

Behaviour fixes that arrive with ds-core v0.15.0 (DS-534); no field,
route, migration or grant change in the API.

- `POST /Trips/plan` (and the journey replan): a walk, tube link or
  transfer that runs only on some days of the week is judged on the day
  the minute falls on, not the service date. A Saturday service's 00:20
  arrival can take a link that runs on Sundays, and no longer takes one
  that runs only on Saturdays.
- A train's live position and next stop: a replayed or older TRUST
  movement no longer rewrites them. A newer movement, a completed one, or
  one that carries more of the next calling point and its forecast
  replaces the stored state; a completed train stays completed.
- A train's stops (`GET /Train/by-uid` and the journey legs built from
  them): a Darwin stop that a newer schedule message dropped no longer
  shows platform or forecast data.
- Line status `reason` and the incidents that feed it: an incident's
  keywords match whole words, so "LNER" no longer matches "vulnerable".
  Shared track and the junctions at listed stations (Thameslink core,
  Great Northern and Thameslink Cambridge, and the BCU, LLJ, SKI, LAN, CNF
  and DAR junctions) now count as shared segments: the lines an incident
  matches are unchanged, but its `reason` gains `Also affects other lines
  on this route.` there. Line-status history already stored keeps the old
  wording.

## 2026-11-17: Quotas hold under concurrent requests; shares per group are capped

No migration, grant or schema change (DS-534, review L10).

- The per-user caps (journeys, tracked trains, custom lines, journey
  templates, groups) are now counted inside the write's transaction under a
  per-user lock, so a burst of concurrent requests can no longer pass them
  together. The caps, statuses and messages are unchanged.
- New cap: a group holds at most 200 shared journeys and trains together.
  `POST /groups/{id}/trains` and `POST /groups/{id}/journeys` answer `400`
  "This group already has 200 shared journeys and trains, which is the
  maximum. Remove some to make room." for a share that would pass it;
  sharing something already shared still answers `204`. No group is near it
  today (the largest has a dozen).

## 2026-11-17: Itinerary idempotency and Wallet ticket provenance

Security assessment findings (DS-534). One additive field each way and one
stricter check; no migration or grant change.

- `POST /Journeys/itinerary` with a browser session honours an
  `Idempotency-Key` (optional there, 1 to 200 visible ASCII characters), as
  a delegated client's always did: per user, remembered 24 hours, a repeat
  with the same body returns the first response (`200`) and creates
  nothing, a concurrent duplicate waits and gets the same answer, and the
  same key with another body, or after it was used on another route, is
  `409 idempotency_conflict`. Without the key each request saves a journey,
  as before. The key's hash now also names the route, so a key a delegated
  client claimed in the 24 hours before this release and retries after it
  is a `409` rather than a replay.
- `POST /Journeys/{id}/legs/{legId}/ticket/pkpass` answers with a new
  `prefillToken` (valid for an hour, for that leg and that `departureDate`
  only). `PUT .../ticket` takes it back as `prefillToken`, and accepts
  `source: "wallet"` only with a matching token, or when re-saving a ticket
  already saved from a pass with the same `departureDate`; otherwise it is a
  `400`. `source: "manual"` (or none) is always accepted. A client built
  before this release saves a fresh pass's details as `400` until it sends
  the token (distant-signal's `LegTicketDetails` does once it takes the
  api-types of this release).

## 2026-11-17: Test credentials on the API hostname (off by default)

Additive (DS-534); no migration, grant, schema or OpenAPI change. Off
unless `TEST_AUTH_ENABLED` (chart `api.testAuth.enabled`). When on, the
personal-token listener (the API hostname, `/v1`) also accepts a ds-sso
client-credentials JWT from the `distant-signal-test` provider whose
`groups` contains `ds-test` ([test-auth.md](test-auth.md)):

- Only `GET` on the `lines:read` and `trains:read` routes (line status,
  stop disruption, a train by uid, an Irish train, station departures),
  wrapped as `{data, attribution}` like a personal token's response.
- `/v1/me`, `/v1/Journeys/*` and `/v1/preferences*`: `403
  insufficient_scope`. Another method: `405 method_not_allowed`.
- With a session cookie or a second `Authorization` header: `400
  ambiguous_credentials`.
- On the website's API or the delegated listener: `401 invalid_token`,
  whether or not the feature is on.

Personal tokens and every other route are unchanged.

## 2026-11-17: A repeat of a dismissed break opens once the leg has recovered

Behaviour fix (DS-534, the J1 follow-up); no field or grant change, but a
ds-core migration (`journey_breaks.cleared_at`, nullable) must be applied
first.

- A dismissed break held back the same cause on the same leg for as long as
  it was the journey's latest, even after the leg recovered and then went
  wrong the same way again. When `GET /Journeys/{id}` or the break sweep
  finds the journey working again, the dismissed break is now marked
  cleared (`cleared_at`), and a repeat of that cause on that leg opens a
  new break (`openBreak` is set, and the notifier may push it). Until then,
  and across live-time changes alone, it stays held back. A different
  cause or leg opens a new break as before.

## 2026-11-17: Calendar feed, Delay Repay, custom line and token fixes

Behaviour fixes (DS-534); no field, migration or grant change.

- A re-keyed account (a first `ds-sso` login matched to an older account)
  keeps its calendar feed: the old feed address keeps working, and
  `GET`/`DELETE /public/account/calendar-feed` see and revoke it.
- The calendar feed has no Delay Repay reminder for a journey whose last
  train is an Iarnród Éireann train or has no destination, late or
  cancelled. It now reads up to 500 journeys (the journeys list's cap is
  100), so planned journeys no longer push out last week's journeys or a
  reminder from up to 28 days ago.
- A leg's `delayRepay` (`GET /Journeys/{id}`) and `GET
  /Journeys/reliability`: a train cancelled after it reported at the
  leg's destination is no longer `outcome: notReached` once its train
  data is pruned; it keeps its measured delay and estimate.
- A leg's recorded outcome never holds a forecast now: a train that
  terminated without reporting at the leg's destination, or a leg with no
  destination, records no delay (it used to record the forecast, or the
  delay wherever the train last reported, which read back as measured).
  Rows already recorded for a leg with no destination are read without
  their delay: only their cancellation counts.
- `POST /public/lines` (custom lines): a new line's `id` is the slug of
  its name plus a random suffix (`custom-my-commute-k3x9q2ab`) instead of
  the bare slug with `-2`, `-3` on a clash, which showed that another user
  had a line of that name. Existing ids are unchanged; treat an id as
  opaque.
- Ticket upload: the operator, station and ticket type text read from a
  `.pkpass` is cut to 200 characters; a pass with a huge text field was a
  `500`.
- Personal API tokens: a `403 insufficient_scope` is charged to the
  token's own rate bucket, so a token past it gets `429 rate_limited`.

## 2026-11-17: Authenticated-stage security fixes

Behaviour changes from the DS-534 assessment; no migration, grant or
response-shape change.

- A NUL character (U+0000) in any user text is now a `400` ("That text
  contains a character that can't be used."), not a `500`: a JSON body with
  a `\u0000` escape in a string (custom names, group names, line names,
  notes, labels and every other field) or a `%00` in the URL is refused up
  front, on the public and the token listeners. Postgres cannot store it.
- `POST /notifications/subscribe`: every refused push endpoint (not https,
  a private or loopback address, a name that does not resolve, malformed)
  is the same `400`, "That push address can't be used. It must be a public
  https address.". The distinct reasons were an internal-DNS probe; they
  stay in the server log, without the URL.
- `POST /public/lines` and `PUT /public/lines/{id}` (custom lines): at
  most 100 stations per line (was 200; the longest catalogue line has 61).
  Repeated station codes (ignoring case and spaces) are folded into one,
  as before, before the "at least 2 stations" and the cap are checked.
- Session-cookie mutations (POST, PUT, PATCH, DELETE) with no `Origin`
  header are refused with `403` when `Sec-Fetch-Site` is `cross-site`
  (defence in depth; the frontend proxy checks too). A request with
  neither header (a non-browser client), or with `same-origin`,
  `same-site` or `none`, is judged as before; a present `Origin` still
  decides on its own. `same-site` stays allowed.

## 2026-11-17: Journey break and replan fixes

Behaviour fixes (DS-534); no field, migration or grant change.

- A dismissed break stays dismissed: while it is the journey's latest
  break, `GET /Journeys/{id}` and the break sweep no longer open a new one
  for the same cause on the same leg, even after that leg recovers and goes
  wrong again (`openBreak` stays `null`, nothing is pushed again). A
  different cause or leg still opens one.
- `POST /Journeys/{id}/revisions/{no}/revert` to a plan with more legs after
  the current ones now brings them back (it was a `409 revision_gone`); a
  plan with an untracked leg missing its times or mode is refused with
  `409 revision_gone` instead of being restored without that leg.
- An `Idempotency-Key` on `.../replan/accept`, `.../legs/{legId}/replace` and
  `.../revert` now covers the journey (and leg) in the path: the same key
  sent for another journey or leg is a `409 idempotency_conflict`, never the
  first request's answer replayed.
- `DELETE /Journeys/{id}/legs/{legId}` on a journey's last leg records the
  journey under Recently deleted when that is on, as `DELETE /Journeys/{id}`
  does.
- `PUT /Journeys/{id}/operator-filter` answers `404` for a journey that isn't
  the caller's before checking the filter (it could answer `400` first).

## 2026-11-17: Share-link journey view trimmed

Additive for the website (DS-534); no migration, grant or schema change.
`GET /Journeys/shared/{token}`, the link anyone holding the token can open,
no longer carries the owner's own metadata:

- `legs[].trackedTrainState.customName` is `null` (the label the owner typed
  for the train).
- `legs[].searchFilters` is `null` (the owner's saved search picks).
- `openBreak` is `null`: its cause, fault, severity and suggestions are not
  served. The new `disrupted` says only that the journey has one.

The field names and types are unchanged (all three were already nullable).
`GET /Journeys/{id}` for someone who follows the journey only through the
share link (not through a group) gets the same trimmed view. It is unchanged
for the owner and for a group member, and
now also has `disrupted` (`true` exactly when `openBreak` is not `null`,
else `false`).

## 2026-11-17: Recent login for account deletion; revoke-others options

No migration, grant or schema change (DS-534, security review L11).
Response shapes are unchanged.

- `DELETE /public/account` now needs a recent login. When the session's
  login (`sessions.created_at`, set by a login and carried over by "log out
  other sessions") is older than `SESSION_RECENT_LOGIN_MINUTES` (default
  15, 1 to 1440), it answers `403` with `{"error":
  "recent_login_required", "message": "..."}` and deletes nothing. The
  check runs after the same-origin check and before the confirmation
  phrase. A client satisfies it by sending the browser to
  `GET /public/auth/login?reauth=1&return_to=<path>` and retrying
  afterwards.
- `GET /public/auth/login` accepts `reauth=1` (or `true`): the provider is
  sent `prompt=login` and `max_age=0` (OIDC Core 3.1.2.1), so it asks the
  user to authenticate again even with a live provider session. The
  callback refuses (a redirect with `login=failed`, no new session) when the ID token's `auth_time` is older than
  the recent-login window, or when the login is for a different account
  than the session the browser carried. A token without `auth_time` is
  accepted: the prompt is then the only control. `return_to` is validated
  as for any login.
- `POST /public/auth/sessions/revoke-others` takes an optional JSON body
  `{"revokeCalendarFeed": false, "revokePersonalTokens": false}`; both
  default to false (an empty body is as before: only the sessions end,
  and delegated tokens issued before it are refused). `true` also revokes
  the calendar feed link, and every personal API token, in the same
  transaction. The reissued session keeps the caller's original login
  time, so ending other sessions does not make the session count as a
  recent login.
- Account deletion already removed every credential by cascade (sessions,
  personal API tokens, delegated grants, push subscriptions, webhooks,
  group invite links, share links and the calendar feed link); the feed
  link is now also deleted by name, and the tests cover each.

## 2026-11-17: Review fixes: boards, stop points, line trains, groups

No migration, grant or schema change (DS-534). Response shapes are
unchanged.

- `GET /public/trains/by-headcode`: a live-only train whose `trains` row
  holds no origin is no longer listed. Such a row had `stationCrs: ""`;
  every row now has a real `stationCrs`. The query also rejects rows on
  the TRUST id first, so its cost no longer grows with the date's
  `trains` rows.
- `GET /StopPoint/{crs}/Disruption`: the code is normalised, so `wat`
  answers as `WAT` does (it was a `404` "no line coverage").
- `GET /public/lines/{id}/trains?view=summary`: a window that cannot hold
  anything is a `400` (`from` the next morning with an earlier `to`, such
  as `from=26:00&to=01:00`, or `to=00:00` alone), not an empty `200`.
- `GET /public/stations/{crs}/schedule-departures`: the ten departures are
  the next ten by the time shown (`scheduled`, the public time else the
  working one), in that order. They were the next ten by working time,
  which could drop a train shown earlier than one listed.
- `GET /public/stations/index`: while a refresh is running, the previous
  answer is served at once; a failed load is retried after 10 seconds,
  the previous answer (else the same `503`/`500`) being served meanwhile.
- `POST /groups/{id}/trains` and `/groups/{id}/journeys`: a share racing
  the sharer's removal from the group is a `404` and stores nothing.
- Delegated calls: a request the client's bucket refuses no longer spends
  the user's own bucket.
- `POST /Journeys/{id}/regular-plan/accept`: `index`'s doc now says 1 to 4
  for the alternatives (up to four since DS-398), and `regularPlan`'s
  doc up to four alternatives; docs only.

## 2026-11-17: Security hardening

No request or response shape changes (DS-534); behaviour for ordinary
clients is unchanged. New limits are generous and aimed at abuse.

- Responses to requests carrying a session cookie or an `Authorization`
  header, and any response that sets a cookie, are sent with
  `Cache-Control: private, no-store` unless the route sets its own (the
  public reference routes keep theirs).
- `GET /public/auth/callback` answers a failed login (an `error` from the
  identity provider, or a failed code exchange) with a `303` back to the
  site with `login=failed` appended, not a `502`.
- `POST /public/auth/backchannel-logout` refuses a body over 32 KiB (`413`)
  and a `logout_token` over 16 KiB (`400`); a JWT `kid` over 128 bytes is
  malformed, and the unknown-`kid` cache is capped.
- Personal-token listener: a full failed-authentication bucket no longer
  refuses a request carrying a valid token; requests that fail to
  authenticate while it is full still get `429`. The api warns at startup
  when `PERSONAL_TOKENS_TRUST_CF_CONNECTING_IP` is not set.
- Rate limiter: a full key table evicts the keys that recover soonest
  instead of being cleared. New `API_RATE_LIMIT_TRUSTED_PROXIES`
  (comma-separated CIDRs, default empty = any direct caller, as before):
  when set, `X-Real-IP` is believed only from a peer in those ranges.
- Group rename, delete, promote, demote and invite rotate/revoke, journey
  share-link extend/revoke and break dismissal check the caller's role or
  ownership inside the write itself as well as in the route.
- A handler panic answers a plain `500` (no detail) instead of dropping the
  connection (counted in `api_handler_panics_total`); `POST
  /Journeys/irish-train`'s date check no longer panics on the largest date.

## 2026-11-17: Ignored bucket object names

Additive, configuration and metrics only (DS-534); no HTTP change,
migration or grant. schedule-ingest's bucket source gains
`BUCKET_IGNORED_KEYS`: comma-separated, case-insensitive `*` globs of known
benign root-level object names the publisher drops beside the feed (the
same matcher as `BUCKET_EXPECTED_KEYS`), such as the SMART
`CORPUSExtract.csv.gz`. Unset or blank (the default) ignores nothing, so
behaviour is unchanged.

- An object whose name matches an ignored glob, and not an expected one, is
  handled as an unexpected object (never downloaded, deleted unread with
  `ifGenerationMatch` once `BUCKET_DELETE_MIN_AGE_SECS` old) but is not
  counted in `distant_signal_schedule_feed_source_unexpected_objects_total`
  and is logged once per generation at info, not warn.
- Expected wins: a name both lists match is expected (and, if it does not
  route or is too big, still unexpected). An unsafe name (a path, a hidden
  name, control characters, too long) is unexpected whatever the list says.
- `distant_signal_schedule_feed_source_ignored_objects_total{source}`: a
  counter, one per ignored generation, registered at 0.
- Startup refuses a glob containing `/` or `\`, starting with `.`, holding a
  control character, or made only of `*`.

## 2026-11-16: Stops for live-only trains

Additive (DS-534), behind two api settings that default off; no migration,
grant or schema change. A live-only train (a `trains` row with no CIF
schedule, such as a late-added special or charter) had no stops at all.

- `GET /Train/by-uid/{uid}/{date}` gains `scheduleSource`: where
  `journeyStops` came from, `cif` (the timetable, every scheduled train),
  `darwin` (the Darwin Push Port's schedule for a train the timetable
  lacks) or `trust` (only the stops the train has reported so far; no stops
  ahead are known), `null` when there are no stops. A CIF schedule always
  wins.
- `DARWIN_STOPS_FALLBACK_ENABLED` (default `false`): a live-only train's
  stops come from Darwin's schedule for its UID and date, else for its
  TRUST id's headcode on the date when exactly one Darwin-only service
  with no `trains` row of its own carries it. Cancelled calls are left
  out, passing points are passes, and displayed times are public times
  where Darwin has them, working times otherwise (a working stop has no
  boarding or alighting). Platforms and live times overlay as for any
  train. A deleted Darwin service, or one with every call cancelled,
  gives no stops; a part-cancelled one keeps its other calls. With `darwin` stops, an empty `originCrs`,
  `destinationCrs` (and their names) and `scheduledDeparture` are filled
  from the first and last stops. Darwin's rows are pruned a few days after
  the service date, so an older train has no Darwin stops.
- `TRUST_STOPS_FALLBACK_ENABLED` (default `false`): when Darwin has no row
  for the train, its stops are the arrivals and departures TRUST has
  reported, at locations with a CRS. Such a train is never marked finished
  from its stops, since the last one is only the latest report.
- Only this route uses the fallbacks; tracked trains, journeys, replans,
  live trip planning and cancellation inference keep CIF-only stops.
- Metric: `distant_signal_api_journey_stops_fallback_total{source}`
  (`darwin`, `trust`), one per train served from a fallback, registered
  at 0.

For ds-deploy's chart: two api env values, `DARWIN_STOPS_FALLBACK_ENABLED`
and `TRUST_STOPS_FALLBACK_ENABLED`, both default `false`.

## 2026-11-16: Headcode for live-only trains

Additive (DS-532); no migration, grant or schema change. A live-only train
is a `trains` row with no schedule row for its uid and date, such as a late
STP or VSTP working the full timetable lacks. It had a `null` `headcode` and
could not be found by headcode. Its headcode is now the one embedded in its
TRUST train id (characters 3 to 6 of the 10-character id: `161Z721T16` is
`1Z72`), only when those characters have a headcode's shape.

- `GET /Train/by-uid/{uid}/{date}` and the line-trains live state: `headcode`
  carries that headcode for a live-only train. A CIF headcode is never
  overridden, and a scheduled train whose schedule rows disagree stays
  `null`. `trainId` is unchanged. Origin, destination and stops stay `null`
  or empty when the `trains` row holds none; none are invented.
- `GET /public/trains/by-headcode`: also returns live-only trains whose
  parsed headcode matches on the date, once each, merged with the schedule's
  results in departure order (a train with no known departure last), still
  at most 50. Such a row has `identity` set and `originCrs`,
  `destinationCrs` and `scheduled` from the `trains` row, `null` where it
  holds nothing. A date with nothing published is still a `404` unless a
  live-only train matches.

## 2026-11-16: Per-kind bucket source metrics

Additive, metrics only (DS-531); no HTTP change, migration or grant.
schedule-ingest's bucket source gains three series with a `kind` label
(`cif` for `timetable_full.zip`, `corpus` for `CORPUSExtract.json.gz` and
`NLC*.xml.gz`) beside `source="bucket"`, all registered at 0:

- `distant_signal_schedule_feed_source_last_new_object_seconds{source,kind}`:
  Unix seconds of the last new object of that kind, restored from the seen
  ledger on start. The existing gauge without `kind` is unchanged (the
  newest of either kind).
- `distant_signal_schedule_feed_source_last_object_bytes{source,kind}`: the
  size of that object.
- `distant_signal_schedule_feed_source_deliveries_total{source,kind}`: a
  counter, one per newly downloaded object.

`distant_signal_schedule_feed_source_errors_total{kind}` is unchanged, with
`kind` one of `auth`, `list`, `get`, `verify`, `delete`, `size`. `auth`
covers both revoked access (`..._access_revoked` is 1) and a transient
token exchange failure (it stays 0), which `DistantSignalScheduleBucketReadErrors`
does not count; tell them apart with `access_revoked`.

## 2026-11-14: Operator on a timetabled leg's line

Additive (DS-522, the DS-514 follow-up). `GET /Journeys/{id}` (and the other
responses that carry a leg's `timetable`) gains an optional `operator` on
`timetable.line`, so a timetabled untracked leg (a Tube, DLR, tram or
Metrolink ride) shows who runs it, as a tracked train leg does with
`trackedTrainState.operatorCode`. Nothing existing changes. No migration and
no grant.

- `timetable.line.operator`: the planner's operator code for the line,
  `LT` for the Underground, else a `ds:` code (`ds:DLR`, `ds:LONDON_TRAMS`,
  `ds:METROLINK`...). Absent when none is known, and with the line itself
  when the active feed no longer has it. Code only: the api has no names for
  the `ds:` codes, so a client resolves names itself.
- Other untracked legs (a bus, a walk, a ride with no network line) and open
  window legs still have no operator: there is no service to name.

## 2026-11-12: Station schedule departures are available all day

`GET /public/stations/{crs}/schedule-departures` (DS-435). No field,
parameter or status changes; the same rows are now there when they should
be.

- It used to be a `404` for every station from London midnight until the
  day's schedule publish (about 21:35 UTC), and after that held the first ten
  departures from publish time, nearly all gone. It is now the next ten
  departures from now (boardable calls only, in train-day order; the time
  compared is the public departure, else the working one), computed from the
  same timetable `GET /public/trains/search` reads, so it works from London
  midnight for today and for yesterday (`?date=`, the after-midnight calls
  still to come).
- `404` still means the station has no timetable that day; `200 []` means
  nothing is left to come.
- A station with no timetable rows still gets its stored board, as before.

## 2026-11-12: Station index

Additive: one new public, unauthenticated route that lists every station
with its name and whether its page has content (DS-170), for the web app's
A to Z station pages and sitemap, which today read a name per station and
guess at coverage. Nothing existing changes (`GET /public/stations/codes`
is as it was). No migration and no grant: it reads `stations` and
`schedule_destination_departures`, which the api role can already read.
DS-MCP needs no change.

- **New: `GET /public/stations/index`**: `{"stations": [{"crs": "AAP",
  "name": "Alexandra Palace", "served": true}, ...]}`, every station sorted
  by CRS (about 2,600 rows, 150 KB uncompressed, much less gzipped), with
  no pagination. An empty database gives `{"stations": []}`.
- `served` is `true` when the station's page has real content: a line in
  the catalogue lists the station (the stations `GET
  /StopPoint/{crs}/Disruption` answers for; custom lines are never
  counted), or a train in the published timetable calls there on one of
  the next 7 London service dates, from today. Live-sample statistics and
  accessibility data are not counted: nearly every station has them, so
  they would not tell the pages apart.
- It sends `Cache-Control: public, max-age=3600`, is answered from a
  five-minute in-process cache, and is not rate limited, like
  `/public/stations/codes`.

## 2026-11-11: Recently deleted journeys

A deleted journey can be saved again for a few days (DS-474). Additive,
and off unless `RECENTLY_DELETED_ENABLED` (chart
`api.recentlyDeleted.enabled`, default false); with it off nothing below
changes and the new routes are `404`. No migration: it reuses
`delegated_deletions`, the record of a connected app's deletes.

- With it on, the user's own deletes (`DELETE /Journeys/{id}` and
  `DELETE /Train/{trackingId}`, which deletes the train's one-leg journey)
  record what the journey was, in the delete's own transaction, as a
  `delegated_deletions` row with `client` `web`. They are kept
  `RECENTLY_DELETED_RETENTION_DAYS` days (chart
  `api.recentlyDeleted.retentionDays`, default 7, 7 to 31; any other value
  stops the api at startup), then the hourly sweep deletes them, whether or
  not the feature is still on. A connected app's deletes keep their 30
  days and stay on the Connected apps page. Retention deletes, regular
  journey changes and account deletion record nothing.
- New cookie-only routes (not delegated, not personal-token routes; a row
  of another user's is `404`):
  - `GET /Journeys/recently-deleted`: `{retentionDays,
    connectedAppRetentionDays, items}`, newest first, at most 200. Each
    item is `{id, journeyId, client, deletedAt, expiresAt, summary}`;
    `client` is `web` for the user's own delete, else the app's name (an
    app's deletes are listed here too, so they can be saved again);
    `summary` is the `DeletedJourneySummary` the Connected apps page
    already shows.
  - `POST /Journeys/recently-deleted/{id}/restore`, "Save again": `201
    {journeyId, legs: [{leg, outcome, reason?}]}`. A new journey (new id,
    `createdVia` `web`) with the deleted one's name and legs, and the row
    leaves the list. `outcome` per leg (`leg` is its position in the
    deleted journey, from 1): `tracked` (its train tracked again),
    `untracked`, `without_train` (stations and date back, no train;
    `reason` `no_train`, `train_gone` for a past train whose record has
    gone, `train_changed` when it no longer calls there, or
    `too_far_ahead`) or `left_out` (`incomplete` or `too_old`). Its
    history does not come back: revisions, breaks, tickets, share links,
    follows, group shares, its regular journey, operator filter and
    leave-by settings. `409 journey_limit` or `pin_limit` at the same caps
    as `POST /Journeys/itinerary`; `422 nothing_to_restore` when no leg
    can come back (the row stays).
  - `DELETE /Journeys/recently-deleted/{id}`, "Delete permanently": `204`.
  - `DELETE /Journeys/recently-deleted`, "Empty now": `204`; every row of
    the caller's, a connected app's included.
- `GET /auth/session` gains `recentlyDeletedEnabled` (false when logged
  out or off).
- `DeletedJourneySummary`'s legs gain `plannedArrival` (an untracked leg's,
  so it can be saved again); rows from before lack it.
- `GET /public/account/export` gains `recentlyDeletedJourneys` (the
  user's own deletes, without `grant_id`), and `connectedAppDeletions` now
  lists only a connected app's. Account deletion removes both with the
  user.

DS-MCP: no change. Its deletes are recorded and kept as before, and a web
delete never counts towards its daily delete cap.

## 2026-11-11: Calendar feed day-before alarm

No field or route changes. The journey calendar's Delay Repay reminder now
has two alarms (two `VALARM`s with the same text): 7 days and 1 day before
its date (was 7 days only), so a journey whose 7-day date has passed when
the feed is first read still gets one. Some calendar apps, such as Google
Calendar, ignore alarms on subscribed feeds.

## 2026-11-10: Calendar feed wording

Text only; no field or route changes. The journey calendar's events
(`/public/calendar/{token}.ics` and `/Journeys/{id}/calendar.ics`) change
their wording:

- The Delay Repay reminder's title is `Check Delay Repay: {origin} to
  {destination}` (was `Delay Repay claim deadline: ...`), and its alarm
  now carries its own text (check the train company's own rules, claims
  are usually open for up to N days) instead of repeating the title.
  The description says the journey "may have arrived late enough to
  claim", words the rule as the company's own only for an operator with a
  rule of its own, and gives a cancelled train its own sentence.
- The credits block starts "Credits:" and ends "Full credits:
  {site origin}/attribution", an absolute address (was `/attribution`).

## 2026-11-10: Leave by for a train nobody has picked

Regular journeys' `leaveBy` (the "Leave by" countdown) now also covers a
remind-me occurrence whose train hasn't been picked yet. Additive; no
migration (ds-core's `leave_by_sql`, the release that adds the new bases).

- `leaveBy.basis` gains two values, `usual` and `closest`. Until now a
  remind-me occurrence had no `leaveBy` until its owner tracked a train.
  It now has one from the plan sweep's suggestion (`regularPlan.status`
  `suggested`, not yet accepted): `usual` when the suggestion is the usual
  train, `closest` when it is the usual operator's nearest train within 5
  minutes of the usual departure (a retimed train, or a new UID after a
  timetable change). `leaveBy.departure` is the suggested train's
  departure, from the timetable, so a retime the plan hasn't caught up with
  is in it; `leaveBy.at` is that less the station buffer.
- A suggestion that is the day's `best` (the usual train doesn't run and
  nothing is near it) has no `leaveBy`, nor does one whose train is
  cancelled. Accepting the suggestion or tracking a train gives the train's
  own `leaveBy` with basis `booked`.
- `basis` is declared in the OpenAPI document as an extensible enum
  (`x-extensible-enum`: `booked`, `suggestion`, `usual`, `closest`), not a
  closed one, because the field may gain values. Treat an unknown value as
  `booked`. `booked` is timed from the plan's first timed leg; `suggestion`
  from the open break's best covered suggestion when the first train is
  cancelled.
- Clients that switch on `basis` should treat `usual` and `closest` as "for
  a train that is not tracked or booked yet": the train is a suggestion.

DS-MCP: a client that only reads `at` and `departure` needs no change.

`GET /public/account/export` also gains `webhookDestinations` (the caller's
outbound webhook destinations, without the encrypted secret; always empty
until the webhook settings routes ship), for ds-core's `webhook_destinations`
table. Account deletion removes them with the user.

## 2026-11-09: Outbound webhooks

Notifications can also go to a user's own webhook destinations (DS-415;
ds-core's `webhook_destinations` table, ds-workers' notifier). Additive. Off
unless `WEBHOOKS_ENABLED` (the chart's `api.webhooks.enabled`, default
false): until then every route below is `404 feature_disabled`. Secrets are
encrypted at rest (AES-256-GCM) with the key ring in `WEBHOOK_SECRET_KEYS`;
enabled without a usable one the routes stay off and the log says so. The
notifier sends only with its own `WEBHOOKS_ENABLED` and the same key ring,
which waits for the chart's egress policy.

- `GET /public/account/webhooks` lists the presets (`generic`, `ntfy`,
  `gotify`, each with whether a `secret` is `none`, `optional` or
  `required`), the cap (`maxDestinations`, 5) and the user's destinations.
  A destination has `id`, `kind`, `name`, `url`, `hasSecret`, `enabled`,
  `disabledReason`, `lastSuccessAt`, `lastFailureAt`, `lastError` and
  `createdAt`. A secret is never returned.
- `POST /public/account/webhooks` `{kind, name, url, secret?}` creates one:
  an `https` address that resolves to a public address (`400` otherwise),
  `409 webhook_limit` at the cap and `409 webhook_exists` for a repeated
  address. A `generic` destination gets a generated signing secret in the
  `201` response's `secret`, once. `ntfy` takes an optional access token and
  `gotify` its app token as `secret`.
- `PATCH /public/account/webhooks/{id}` `{enabled}` switches one; turning it
  on clears the failure count and `disabledReason` the notifier set when it
  turned the destination off after repeated failures.
  `DELETE /public/account/webhooks/{id}` deletes one (`204`).
- Session cookie only, with the same-origin check on the mutations; a
  personal token or delegated grant cannot reach them.
- `GET /public/auth/session` gains `webhooksEnabled` (false logged out).
- The signed JSON a `generic` destination receives is documented as the
  OpenAPI document's `webhooks.notification` and the `WebhookNotification`
  schema (`/v1/openapi.json`).

## 2026-11-09: Journey calendar feed and Delay Repay reminders

An opt-in iCalendar feed of the caller's journeys, a single-journey
download and a Delay Repay claim reminder (docs/calendar-feed.md).
Additive. Off unless `CALENDAR_FEED_ENABLED` (the chart's
`api.calendarFeed.enabled`, default false): until then every route below is
`404` (`feature_disabled` on the account route). No migration: the secret
link is an `unlisted_links` row of type `calendar_feed`, hashed like a
journey share link.

- `GET /public/account/calendar-feed` gives `{active}`; `POST` makes the
  link (revoking an earlier one) and gives `{token}` once; `DELETE` revokes
  it (`204`). Session cookie only, the mutations same origin.
- `GET /public/calendar/{token}` (the site's `/api/calendar/{token}.ics`) is
  the feed, authenticated by the token alone: `text/calendar`,
  `Cache-Control: private`, `404` for any token that doesn't work. A plan,
  not live status: one event per journey from a week ago on, with its two
  ends and first departure only, and a whole-day claim-deadline event
  (alarm 7 days earlier) for a journey that arrived at least its operator's
  minimum delay late (15, 30, 31 or 60 minutes) or had a cancelled train,
  while the operator's claim window (28 days for every operator checked)
  is open (`delay_repay_rules::claim_rule_for`, docs/calendar-feed.md).
- `GET /Journeys/{id}/calendar.ics` downloads one of the caller's own
  journeys; session cookie only.
- `GET /public/auth/session` gains `calendarFeedEnabled` (false logged out).

DS-MCP: no change needed; delegated callers can't reach any of these.

## 2026-11-07: Regular journeys: a different time on some days

The scheduling options' R3 (distant-signal's
`docs/superpowers/specs/2026-11-06-regular-journeys-design.md`; ds-core
v0.13.0 and v0.14.0), such as "Fridays an hour earlier". Additive. Off
unless `REGULAR_JOURNEY_DAY_OVERRIDES_ENABLED` (the chart's
`api.regularJourneys.dayOverrides.enabled`, default false): until then a
request below that sets one is a 400 ("A different time on some days isn't
available yet."). It goes on only after the notifier that mints one
weekday's legs (ds-workers eac006c) is deployed.

- A day override is `{weekday, target, usualItinerary}`: an ISO weekday (1
  Monday to 7 Sunday, not `daysOfWeek`'s bits), that day's own target
  (`{kind, time, dayOffset}`, as `target`) and the usual train picked for
  it (as `usualItinerary`, checked the same way, `422` when the train
  doesn't call there). At most one per weekday; one for a day the journey
  doesn't run on has no effect. The journey's stations and plan options
  are the template's.
- `POST /JourneyTemplates` `mode: "plan"` takes `dayOverrides`, and
  `return` its own `dayOverrides`: a return journey's different times are
  its own, not the outbound's.
- `PUT /JourneyTemplates/{id}` takes `dayOverrides`, for that template
  only: absent keeps them, a list replaces them, `[]` clears them. 400 for
  a template without a target. `legs` stay the template's own legs.
- `GET /JourneyTemplates/{id}` gains `dayOverrides` (weekday order, empty
  for none); `GET /JourneyTemplates/mine` items gain `dayOverrides` with
  each `weekday` and `target` only. `legs` and `legCount` are the
  template's own legs.
- On an override's weekday a journey is made from that day's usual train,
  by the notifier's mint and by `POST /JourneyTemplates/{id}/materialize`
  alike, and the plan sweep plans that day's target with that day's usual
  train (a stored plan's `reason: "usual"` then means that day's usual
  train).
- `GET /public/auth/session` gains `regularJourneyDayOverridesEnabled`
  (false logged out).
- The account export's journey templates gain `day_overrides`; their
  `legs` gain `variant_weekday` (null for the template's own legs).

DS-MCP: no change needed; it doesn't read templates.

## 2026-11-08: A regular journey's plan offers up to four other trains

`GET /Journeys/{id}`'s `regularPlan.alternatives` holds up to four
`RegularPlanOption`s (DS-398), up from two. Additive: a client that lists
what it is given shows more.

- The alternatives are listed by departure. Which ones are kept is as
  before: the trains closest to the target, taken in the target's order
  (earliest arrival leaving after, latest departure arriving by), the
  choice excluded.
- `POST /Journeys/{id}/regular-plan/accept`'s `index` still counts the
  choice as 0, then the alternatives in the order served, so 1 to 4 now
  pick an alternative.

DS-MCP: no change needed.

## 2026-11-08: `/Trips/plan` lists every direct train with `direct=all`

`GET /Trips/plan` takes `direct=all` with `count` (DS-398). Additive:
without it, `count` is unchanged.

- Every direct train from `departAfter` (or reaching the destination by
  `arriveBy`), in departure order, including a stopping train that a
  later, faster one overtakes. Direct means one train, boarded at the
  origin and left at the destination.
- Merged with the `count` series' journeys that change. Each of those is
  the fastest from its own time, so it is only listed where no direct
  train leaves later and arrives sooner (a route with no direct train at
  all is the series).
- Up to `count` in all: the first `count` by departure, or arrive-by the
  last. Page as with `count`: "later" from a minute after the last
  departure shown, "earlier" by a minute before the first arrival shown.
- The plan options apply as usual: avoid lists and `operator` or
  `avoidOperator` rule direct trains out too, and the live overlay drops
  a cancelled train. With `via` the list is the series alone.
- A 400 for `direct` without `count`, or for any value but `all`.
- The body gains `direct: "all"` (absent without it).

DS-MCP: no change needed.

## 2026-11-07: `/Trips/plan` lists several trains with `count`

`GET /Trips/plan` takes `count=1..8` (DS-398). Additive: without it
nothing changes.

- With `results=fastest` and `departAfter` or `arriveBy`: up to `count`
  trains in the one segment's `itineraries` (and `journeys`), in
  departure order. The first is the usual `fastest` answer; each next
  search starts a minute after the last train found left, or, arrive-by,
  must arrive a minute before it did. So each train is the fastest from
  its own time, and one overtaken by a later, faster train isn't listed.
  Fewer come back when fewer run; none is not an error.
- Page with the same searches: "later" is `departAfter` a minute after
  the last departure shown, "earlier" `arriveBy` a minute before the
  first arrival shown.
- A 400 for a count outside 1 to 8, or with `results=options`, with no
  `departAfter` or `arriveBy`, with `waypoints` or with `acrossMidnight`.
- One request: one planning slot (the usual 503 when none is free) and
  one step of the trip plan rate limit, however many searches it runs.
- The body gains `count`, the count asked for (absent without it).

Fixed at the same time: the plan sweep's searches for an arrive-by
regular journey found their first train twice, so `GET /Journeys/{id}`'s
`regularPlan.alternatives` could repeat its `choice`. Each search now
arrives a minute before the last train found.

DS-MCP: no change needed; `count` is there if a tool wants several
departures.

## 2026-11-07: Delegated errors are always JSON

On the delegated listener every error is now `{error, message}`
(DS-392). Before, a few were plain text: `GET /Journeys/{id}/repeat`'s
503 when every planning slot is busy, an unparsable path or query
(`/Journeys/abc`, `?date=soon`) and a 500 from
`GET /public/preferences/notifications`. Their `error` follows the
status: `bad_request`, `not_found`, `rate_limited`,
`service_unavailable` (the busy 503 keeps its `Retry-After`),
`internal_error`. Errors that were already JSON are unchanged.

DS-MCP: can drop its plain-text fallback for these; reading `message`
works as for any other delegated error.

## 2026-11-07: Regular journeys: every few weeks, extra dates, a list of dates

The scheduling options' R2 (distant-signal's
`docs/superpowers/specs/2026-11-06-regular-journeys-design.md`; ds-core
v0.12.0). Additive. Off unless `REGULAR_JOURNEY_RECURRENCE_ENABLED` (the
chart's `api.regularJourneys.recurrence.enabled`, default false): until
then any request below that sets a pattern is a 400 ("Repeating every few
weeks, or on dates you choose, isn't available yet."), and every regular
journey stays weekly, every week.

- `POST /JourneyTemplates` `mode: "plan"`, `PUT /JourneyTemplates/{id}`
  and `POST /JourneyTemplates/preview-dates` take:
  - `recurrenceKind`: `"weekly"` (the weekdays; the default) or `"dates"`
    (only `extraDates`; `daysOfWeek` is then ignored).
  - `intervalWeeks`: every 1 to 4 weeks (default 1). Above 1 needs
    `anchorWeek`, any day of a week that runs ("Starting this week" sends
    this week's Monday); it is stored as that week's Monday.
  - `extraDates`: dates it also runs on (for `"dates"` its only dates),
    from today to 400 days ahead, at most 100; it replaces the stored list.
  On `PUT` each absent field keeps its value. A pattern is written to the
  return journey too, as the days are.
- `GET /JourneyTemplates/mine` items and `GET /JourneyTemplates/{id}` gain
  `recurrenceKind`, `intervalWeeks`, `anchorWeek` (`null` every week) and
  `extraDates` (from today on). `nextDate`, `nextSkips` and
  `upcomingDates` follow the pattern. A kind a client doesn't know: show
  its dates, not its days.
- `POST /JourneyTemplates/{id}/extra-dates` `{serviceDate}` adds one date
  to this regular journey only (not its return): "Add a date" for a date
  after tomorrow, which the evening-before mint then adds. 204; 400 for a
  past date, over 400 days ahead, past 100 dates or while off; 404.
  `DELETE /JourneyTemplates/{id}/extra-dates/{date}` removes one (204,
  404); a journey already added for it is kept.
- `preview-dates`'s `daysOfWeek` may be absent (for `"dates"`).
- `GET /public/auth/session` gains `regularJourneyRecurrenceEnabled`, so a
  client offers the patterns only when they are on (false logged out).
- The account export's journey templates gain `recurrence_kind`,
  `interval_weeks`, `anchor_week` and `extra_dates`.

DS-MCP: no change needed; it doesn't read templates.

## 2026-11-07: Regular journeys: time away and pause until

The scheduling options' R1 (distant-signal's
`docs/superpowers/specs/2026-11-06-regular-journeys-design.md`; ds-core
v0.11.0). Everything here is additive; cookie only, none of it delegated.

- `GET /preferences/time-away`: the caller's time away that hasn't ended,
  soonest first: `[{id, startsOn, endsOn, label}]`. Time away applies to
  every regular journey they have.
- `POST /preferences/time-away` `{startsOn, endsOn, label?}` adds a period
  (inclusive dates; at most a year long, not already over, starting at
  most a year ahead; `label` up to 60 characters, blank is none). It
  answers `{period, deletedJourneyIds}`: journeys already added for those
  dates that nobody had touched (every train still unpicked or picked by
  the sweep, no ticket, not started) are deleted, without skip markers.
  400 for bad dates, 409 at 50 periods. `PUT /preferences/time-away/{id}`
  replaces one the same way (404 if not the caller's); `DELETE` removes
  one (204, 404). Journeys a period held back come back on the next mint
  once it is moved or deleted, if they are still due. A period is deleted
  the day after it ends.
- `PUT /JourneyTemplates/{id}/paused-until` `{pausedUntil: date | null}`
  pauses the regular journey and its return until a date (after today, at
  most a year ahead): nothing is made for a date before it, and it runs
  again on it with nothing to do. Untouched journeys dated before it are
  deleted, without skip markers. `null` ends the pause. It answers as
  `PUT .../active`: `{templateIds, deletedJourneyIds}`. `active: false` is
  still the pause with no end.
- `GET /JourneyTemplates/mine` items and `GET /JourneyTemplates/{id}` gain
  `pausedUntil` (`null` when not paused that way).
- `nextSkips[].reason` and `upcomingDates[].skipReason` gain `"paused"`
  and `"away"`. When several apply: `paused`, then `away`, then `skipped`,
  then `bank_holiday`. `nextDate` passes over them.
- The account export gains `timeAway`.

DS-MCP: no change needed; it doesn't read templates.

## 2026-11-07: Regular journeys: upcoming dates, skipping several, preview

The scheduling options' R0 (distant-signal's
`docs/superpowers/specs/2026-11-06-regular-journeys-design.md`; ds-core
v0.10.0's `ds_store::recurrence`, the one rule the notifier's mint uses
too). Everything here is additive.

- `GET /JourneyTemplates/mine` items and `GET /JourneyTemplates/{id}` gain
  `upcomingDates: [{date, skipReason}]`: the next 8 dates the regular
  journey is scheduled on from London's today (from tomorrow once today's
  journey has started), due or skipped, in date order. `skipReason` is
  `null` for a date a journey is made for, else as `nextSkips`' `reason`.
  It is a superset of `nextSkips`. More reasons will follow (`"away"`,
  `"paused"`): a client should show a reason it doesn't know as skipped.
- `nextDate` and `nextRunOn` now look up to 400 days ahead, past any number
  of skipped dates (they used to give up after a week plus one day per
  skip, so a long run of skips could show no next date).
- `POST /JourneyTemplates/{id}/skip` takes `serviceDates: [date]` (up to
  60, each at most 366 days ahead), with `serviceDate` if given too. All
  are skipped in one transaction, or none: 409 when any of them has a
  journey that has started, 400 for a past date. The response gains
  `serviceDates` (ascending); `serviceDate` is the first.
- `POST /JourneyTemplates/preview-dates` `{daysOfWeek, startsOn?, endsOn?,
  skipBankHolidays? (default true), count? (1 to 31, default 8)}`
  returns `{nextDate, upcomingDates}` for a recurrence not saved yet, with
  the caller's bank holidays. It saves nothing. Cookie only.
- `PUT /JourneyTemplates/{id}` on one of a pair now writes `daysOfWeek`,
  `startsOn`, `endsOn` and (when given) `skipBankHolidays` to the return
  journey too, in the same transaction. The two directions always share
  their days; `DELETE /JourneyTemplates/{id}/pair` unlinks them so they
  can differ. Before this, an edit changed one direction only.

DS-MCP: no change needed; it doesn't read templates.
## 2026-11-06: Track a journey again, move a journey

Everything here is additive.

- `GET /Journeys/{id}/repeat?date=&time=&basis=` plans a journey's route
  again and saves nothing. It plans from the first train's boarding
  station to the last train's alighting station, via the stations the
  trains changed at (then without them when that finds nothing), and
  chooses as the regular plan sweep does: the same trains (`reason:
  usual`), else the same operator within 5 minutes of the time
  (`same_operator`), else the earliest arrival (`best`).
  - `basis`: `booked` (default) repeats revision 1, the booked plan;
    `current` reads the plan as it stands, which is what a move previews
    (owner only).
  - `date` (today or later; 400 before) defaults to today if the first
    train's time is still ahead today, else tomorrow. `time` (`HH:MM`
    London) defaults to the first train's booked time. At another time
    than that, the same trains are not preferred, and the same operator
    is looked for near the time asked.
  - The body is `{status, unsupported, date, time, originalTime, reason,
    choice, alternatives, via}`. `status` is `planned`, `pending` (no
    timetable for the date yet), `no_service` or `unsupported`.
    `unsupported` says why: `irish` (an Irish train), `transit` (a ride on
    a transit network, or a regular journey planned with transit),
    `waypoints` (a stop of over two hours between trains, or a regular
    journey planned with waypoints) or `incomplete` (a train leg with no
    train or stations).
  - `choice` and up to two `alternatives` are `RegularPlanOption`s, never
    leaving before `time`. The untracked legs before the first train and
    after the last are included, moved by as much as the train next to
    them. Save one with `POST /Journeys/itinerary`.
  - Owner, or a session that can read the journey through a group (404
    otherwise). A delegated route with `journeys:read`, own journeys only.
    It shares `/Trips/plan`'s rate limit, and is a 503 when every
    planning slot is busy.
- `POST /Journeys/{id}/move` `{legs}` (cookie only, owner only, 404
  otherwise) replaces every leg of a journey that hasn't started. The legs
  are as `POST /Journeys/itinerary` takes them. It answers as `POST
  .../replace` does (`ReplaceResponse`). Before a break, revision 1 becomes
  the moved plan; otherwise the move is the next revision and resolves an
  open break. The journey keeps its id, name and `sourceTemplateId`; a
  regular plan the sweep made for it is cleared. 409 once a leg has left
  (the body says the journey has started).
- `GET /JourneyTemplates/mine` lists the most recently used regular journey
  first: the one with the newest journey made from it, else the newest.
  It was newest first.
- `POST /JourneyTemplates` `mode: "plan"` takes `daysOfWeek` absent or
  `null`: a regular journey with no days, a saved route. It has no next
  date and nothing is made from it until the owner adds a date. A mask of
  0 is still a 400.

DS-MCP: nothing needed. It can offer "plan this journey again" with
`GET .../repeat` and save the choice with `POST /Journeys/itinerary`.

## 2026-11-06: reliability and Delay Repay on journey legs; tickets simplified

Reliability now counts the trains the caller actually took, Delay Repay is
estimated on every tracked GB train leg with no ticket needed, and a
ticket is a few optional details on a leg. distant-signal's
`docs/superpowers/specs/2026-10-22-mid-journey-changes-design.md` §9.

- `GET /Journeys/reliability` (new): `{trains, journeys}` for the
  caller's own journeys (never a followed or shared one), finished legs
  only (dated before today in London, or with their outcome recorded),
  newest first, up to 400 journeys. A session, or a delegated client with
  `journeys:read`.
  - `trains[]`: one per train leg of each journey's current plan:
    `{journeyId, legId, trainUid, serviceDate, originCrs, destinationCrs,
    destinationName, delayMinutes, cancelled, recorded, replacedBecause}`.
    `recorded` is `true` for the leg's recorded outcome, `false` when read
    from the train's live state. A booked train replaced after a railway
    fault (a revision with cause `cancelled`, `part_cancelled`,
    `connection_missed` or `skipped_stop`) is its own entry with `legId:
    null`, `cancelled: true` and `replacedBecause` set to that cause. A
    train left by choice (`user_choice`), missed through the traveller's
    own fault (`user_missed`) or swapped while still planning is not
    counted. A leg with nothing known is left out.
  - `journeys[]`: once per finished journey, the Delay Repay fields
    (`DelayRepayFields`, flattened: `delayMinutes`, `provisional`,
    `outcome`, `estimate`, `claimUrl`, `disclaimer`...) plus `{journeyId,
    customName, serviceDate, destinationCrs, destinationName,
    bookedArrival, actualArrival, againstBookedPlan,
    differentDestination}`. After a railway-fault change the delay is the
    end-to-end delay at the booked final station against the booked
    arrival (`againstBookedPlan: true`); otherwise the last train leg's
    own delay. A re-route ending elsewhere has `differentDestination:
    true` and no estimate.
- `GET /Journeys/{id}`: each leg gains, for the owner only (`null` for
  anyone else and on untracked legs):
  - `delayRepay`: `DelayRepayFields` plus `serviceMode`, `liveTracking`,
    `unmeasurableReason` and `ticketKnown` (whether the leg's ticket says
    single or return; when `false` the 120-minute band shows both
    readings). On every tracked GB train leg, with or without a ticket;
    `null` on an Iarnród Éireann train.
  - `ticket`: `{ticketType, operatorOnly, operatorCode, name, source,
    departureDate} | null`. `ticketType` is `single`, `return`,
    `advance`, `offPeak`, `season` or `unknown`; `operatorCode` is the
    ATOC code of the one company it is valid on, set exactly when
    `operatorOnly` is; `source` is `manual` or `wallet`.
- `PUT /Journeys/{id}/legs/{legId}/ticket` `{ticketType, operatorOnly?,
  name?, source?, departureDate?}` saves a leg's ticket details and
  answers with them; `DELETE` removes them (204). 404 if not the caller's
  leg, 409 for a leg with no train yet, 400 for `operatorOnly` on a train
  whose company isn't known. Two legs on one train share them. Cookie
  only.
- `POST /Journeys/{id}/legs/{legId}/ticket/pkpass` (multipart `file`, up
  to 8 MiB): reads an Apple Wallet pass and answers `{ticketType,
  operatorOnly, ticketTypeText, departureDate,
  departureDateMatchesLeg}`. Nothing is saved. Same 413/415/422/503/504
  answers as the old upload. Cookie only.
- **Removed, 410 Gone for one release:** every `/Train/tickets...` and
  `/Train/{trackingId}/tickets...` route: `POST /Train/tickets`, `GET
  /Train/tickets/mine`, `POST /Train/tickets/pkpass`, `POST
  /Train/tickets/pdf`, `DELETE /Train/tickets/{ticketId}`, `POST
  /Train/tickets/{ticketId}/attach`, `POST /Train/tickets/{ticketId}/name`,
  `GET /Train/tickets/{ticketId}/journey-leg-proposal`, `GET` and `POST
  /Train/{trackingId}/tickets`, `POST /Train/{trackingId}/tickets/pkpass`,
  `POST /Train/{trackingId}/tickets/pdf` and `GET
  /Train/{trackingId}/tickets/{ticketId}/delay-repay`. PDF tickets are no
  longer read at all.
- The account export keeps `tickets` (each a leg's ticket details, on its
  `trackedTrainId`).
- Regular journeys' retention: "a leg's train has a ticket" is now "a leg
  has ticket details"; a recorded plan's ticket ids keep an occurrence
  only while those details still exist.
- The alternatives' ticket fit reads a leg's one-company flag.

DS-MCP: can add a reliability tool on `GET /Journeys/reliability`
(`journeys:read`); nothing it calls was removed.

## 2026-11-06: Bank holidays

Phase 5 of regular journeys (distant-signal's
`docs/superpowers/specs/2026-11-06-regular-journeys-design.md` §8; ds-core
v0.9.0). Everything here is additive.

- `GET /JourneyTemplates/mine` items and `GET /JourneyTemplates/{id}`
  gain:
  - `skipBankHolidays` (default true): the regular journey skips the bank
    holidays of its owner's division.
  - `nextSkips: [{date, reason}]`: the due dates from London's today up
    to, not including, `nextDate` that it passes over, in date order.
    `reason` is `"skipped"` (a skip marker, `POST
    /JourneyTemplates/{id}/skip`) or `"bank_holiday"` (a bank holiday in
    the owner's division, with `skipBankHolidays` on); when both apply to
    one date it is `"skipped"`. Only days in `daysOfWeek` count. Empty
    when `nextDate` is `null`.
  - `nextDate` (and the legacy `nextRunOn`) now pass over those bank
    holidays too, and so does the default date of `POST
    /JourneyTemplates/{id}/skip`.
- `POST /JourneyTemplates` `mode: "plan"` takes `skipBankHolidays`
  (default true; the return journey gets the same). `PUT
  /JourneyTemplates/{id}` takes it optionally: absent keeps it.
- `GET /preferences` gains `bankHolidayDivision`: `"england-and-wales"`,
  `"scotland"`, `"northern-ireland"`, or `null` until chosen (England and
  Wales's holidays are used then). `PUT /preferences/bank-holiday-division`
  `{division}` sets it (`null` goes back to the default); 204, 400 for
  another value. Cookie only.
- The holidays come from GOV.UK's bank holidays JSON (Open Government
  Licence v3.0), fetched once a day for the whole service when
  `BANK_HOLIDAYS_ENABLED` (off by default). Until the first fetch nothing
  is skipped.
- The account export's `account` gains `bank_holiday_division`, and each
  journey template `skip_bank_holidays`.

DS-MCP: no change needed; it doesn't read templates.

## 2026-11-06: each train leg's final arrival is recorded

No route changes. Each retention pass (the api's hourly loop or the
`api-maintenance` CronJob) now first records, on the leg, a train leg's
final arrival delay at its destination and whether its train was
cancelled, once the train is over (`data::leg_outcomes`, DS-379; ds-core
v0.8.0's `journey_legs.final_*` columns). The regular-journey retention
rule (`REGULAR_JOURNEY_RETENTION_DAYS`, still off at 0) reads them instead
of the train's live state, which ds-workers prunes after about 30 days. The
account export's journey legs gain the three columns. DS-MCP: no change
needed.
## 2026-11-06: Leave by

Phase 2 of regular journeys (distant-signal's
`docs/superpowers/specs/2026-11-06-regular-journeys-design.md` §5.2).
Everything here is additive.

- `JourneyListItem` (`GET /Journeys/mine`) and `GET /Journeys/{id}` gain:
  - `stationBufferMinutes`: the minutes to get to the station, margin
    included, or `null` for none.
  - `leaveBy: {at, departure, basis} | null`. `departure` is the first leg
    with a time (a train leg's booked departure, or an untracked leg's
    planned one); `at` is `departure` less the buffer. Lateness never moves
    it. `basis` is `booked`, or `suggestion` when the first train is
    cancelled and the open break's best suggestion is covered by the
    ticket; then `departure` is that suggestion's. It is `null` with no
    buffer, no timed leg, or a cancelled first train with nothing
    suggested. The detail still serves it after departure.
  - Both are the owner's only: `null` on a followed, shared or share-link
    journey. DS-MCP reads them on the caller's own journeys and can ignore
    them.
- `PUT /Journeys/{id}/station-buffer` `{minutes}` (0 to 120, or `null`)
  sets one journey's buffer and answers with `{stationBufferMinutes,
  leaveBy}`. 400 out of range, 404 if not the caller's. Cookie only.
- `POST /JourneyTemplates` `mode: "plan"` (and its `return`) and
  `PUT /JourneyTemplates/{id}` take `stationBufferMinutes` (0 to 120). In
  the PUT an absent field keeps it and `null` clears it. `GET
  /JourneyTemplates/{id}` serves it. A journey made from a template (the
  evening mint, "Add a date") copies it, so a later change to the template
  doesn't move a day already made.
- `GET /JourneyTemplates/station-buffer?crs=WOK` `{minutes}`: the buffer
  the caller last used from that station (their most recently updated
  template from there, else their most recently updated journey), to
  pre-fill the form. 400 for an invalid code.
- `GET`/`PUT /preferences/notifications` gain `leaveBy` (default true),
  `leaveByQuietHours` (default true: leave-by pushes still come in quiet
  hours; a snooze always stops them), `leaveByLeadMinutes` (0 to 5,
  default 0) and `morningSummary` (default false). The PUT takes each
  optionally, as before; a lead outside 0 to 5 is a 400.
- The account export's `notificationState` gains `leaveBy` and
  `morningSummaries`.
## 2026-11-06: Regular journeys: the day's train

Phase 3 of regular journeys (distant-signal's
`docs/superpowers/specs/2026-11-06-regular-journeys-design.md` §6). A
background sweep in the api (off unless `REGULAR_PLAN_SWEEP_ENABLED`)
plans the target of each regular journey with one for its journeys dated
today and tomorrow, and chooses the day's train: the usual trains, else the
usual operator within 5 minutes of the usual departure, else the target's
best (earliest arrival for `depart_after`, latest departure for
`arrive_by`). In remind mode it only suggests; in auto mode it saves the
choice over the journey's legs (as `auto` legs). It never touches a journey
that has started, has had a break, or has a train its owner picked. All
additive.

- `GET /Journeys/{id}` gains `regularPlan`, owner only, `null` for anyone
  else and for a journey the sweep never planned: `{status, plannedAt,
  reason, choice, alternatives, acceptedIndex}`.
  - `status`: `pending` (nothing decided yet: no timetable for the day, or
    the target has passed), `suggested`, `committed` or `no_service` (no
    way there on a published day).
  - `reason`: `usual`, `same_operator` or `best` (the usual train doesn't
    run that day); `null` while `pending` or `no_service`.
  - `choice` and up to two `alternatives`: `{departure, arrival,
    changeCount, legs}`. A leg is `kind: "train"` (`trainUid`,
    `serviceDate`, stations and names, booked `departure` and `arrival`,
    `operator`, `operatorName`) or `kind: "untracked"` (as a replan
    suggestion's untracked leg).
  - `acceptedIndex`: the option the owner accepted (0 is the choice).
- `POST /Journeys/{id}/regular-plan/accept` `{index, plannedAt}`
  (cookie-only, owner-only): replaces every leg of the journey with option
  `index` (0 is the choice, then the alternatives), saved as the owner's
  own pick, and sets `status` to `committed`. While the journey is still
  being planned this refreshes the booked plan (revision 1). Answers as
  `POST .../replan/accept` does. 404 when there is nothing to pick or no
  such option; 409 when `plannedAt` isn't the plan's (it changed since it
  was read), when the journey has started or has a break, or when the
  option's first leg has left.

New types: `RegularPlan`, `RegularPlanOption`, `RegularPlanLeg`,
`RegularPlanReason`, `RegularPlanStatus` and `RegularPlanAcceptRequest`.
The personal-token OpenAPI document gains `regularPlan`. The accept route
isn't a delegated route; DS-MCP needs no change.

## 2026-11-06: usage events for the regular journeys pages

`POST /public/events` takes the regular journeys pages' templates in place
of the journey templates pages': `/journeys/regular`,
`/journeys/regular/[id]` and `/journeys/regular/new`, instead of
`/journeys/templates` and `/journeys/templates/[id]`. The website's
templates pages moved there, and the old paths now redirect. Until the new
website is deployed, a view of the old pages is dropped like any unknown
route. DS-MCP: no change needed.

## 2026-11-06: Regular journeys: targets, pairs and skip next

Phase 1 of regular journeys (distant-signal's
`docs/superpowers/specs/2026-11-06-regular-journeys-design.md` §4.2). The
website calls journey templates "regular journeys"; the API keeps
`JourneyTemplate`. Everything here is additive. Templates stay out of the
delegated routes, so DS-MCP sees none of it.

- `POST /JourneyTemplates` gains `mode: "plan"`, a regular journey made
  from a trip plan:
  - The body has `originCrs` and `destinationCrs`, and `target: {kind, time,
    dayOffset}`. `kind` is `depart_after` or `arrive_by`, `time` is
    `HH:MM`, and `dayOffset` is 0 or 1 (absent is 0).
  - Optional `planOptions` holds `/Trips/plan`'s `waypoints`, `via`,
    `avoid`, `avoidStop`, `avoidChange`, `maxChanges`, `transit`,
    `operator`, `avoidOperator` and `preferOperator`.
  - `usualItinerary: {legs}` is the itinerary picked as the usual train. A
    train leg has `trainUid`, `originCrs`, `destinationCrs`, `departs`
    (`HH:MM`), and optionally `atocCode`, `arrives`, the day offsets and a
    `serviceDate`. The `serviceDate` is the planned date; it is checked
    against the timetable (422, as `POST /Journeys/itinerary`) and not
    stored. An untracked leg has `kind: "untracked"`, `transitMode`,
    optional place names, `lineName` and `minutes`.
  - `daysOfWeek` is required. `startsOn`, `endsOn` and `defaultMatchMode`
    (`manual` by default) are optional.
  - An optional `return` has its own `target`, `usualItinerary`,
    `planOptions` and `customName`. The return template runs from
    `destinationCrs` back to `originCrs` on the same days, and the two are
    linked as a pair in one transaction. The 50-template cap counts both.
  - The template's legs are the itinerary's train legs, each with a
    departure window 5 minutes either side of its departure.
  - The response gains `returnTemplateId` (`null` without `return`, and
    for the other modes).
- `GET /JourneyTemplates/mine` rows and `GET /JourneyTemplates/{id}` gain:
  - `originCrs`, `originName`, `destinationCrs`, `destinationName`,
    `target` and `pairedTemplateId`. These are `null` for a template
    without a target.
  - `nextDate`: the next due date on or after London's today that isn't
    skipped, and isn't today once today's journey has started. It is
    `null` when paused, not recurring or past `endsOn`. This is the date
    "Skip next" skips; `nextRunOn` is unchanged.
  - `skippedDates`: skipped dates from today on.
  - The list also gains `startsOn` and `endsOn`. The detail also gains
    `planOptions` and `usualItinerary`.
- `PUT /JourneyTemplates/{id}` takes optional `originCrs`,
  `destinationCrs`, `target`, `planOptions` and `usualItinerary`. An absent
  one keeps its stored value, so a client that doesn't know them changes
  nothing. A target needs both stations unless the template already has
  one, and the options and itinerary need a target (400 otherwise).
- `PUT /JourneyTemplates/{id}/active` takes `{active}`. It pauses or
  resumes the template and its pair in one transaction.
  - Pausing also deletes their journeys dated today or later that haven't
    started and that the owner hasn't touched. Untouched means every train
    leg is still unmatched or was picked by the sweep, and no train has a
    ticket. No skip markers are written.
  - The response is `{templateIds, deletedJourneyIds}`.
- `POST /JourneyTemplates/{id}/skip` takes `{serviceDate?, pair?}`. It
  skips `serviceDate` (default: `nextDate`), and with `pair: true` the
  pair's date too.
  - A journey already added for that date is deleted, as deleting it by
    hand would be.
  - It answers 409 once that journey has started or when there is no next
    date, and 400 for a past date or one more than a year ahead.
  - The response is `{serviceDate, templateIds, deletedJourneyIds}`.
- `DELETE /JourneyTemplates/{id}/skip/{date}` undoes a skip. The next
  sweep adds the journey again if it is still due.
- `DELETE /JourneyTemplates/{id}/pair` unlinks a pair, both sides.
- `GET /Journeys/mine` rows and `GET /Journeys/{id}` gain
  `sourceTemplateId`: the regular journey the journey was made from. It is
  only set on the caller's own journeys, and is `null` otherwise.
- Retention: `REGULAR_JOURNEY_RETENTION_DAYS` (off at 0 by default; the
  chart will set 90) deletes a journey made from a regular journey this
  many days after its last leg. It does so only when no train on it has a
  ticket, was cancelled or was at least 15 minutes late. The rest keep the
  548-day rule. See `docs/personal-data-retention.md`.

Types: `api-types/api.ts` gains `TemplateTarget`, `PlanOptions`,
`UsualItinerary`, `UsualItineraryLeg`, `ReturnJourneyRequest`, and the
active and skip request and response types. The personal-token OpenAPI
document gains `sourceTemplateId`.

## 2026-11-06: journey template times and next run

Additive, except that one request a template could make before is now
refused (below).

- `GET /JourneyTemplates/mine` rows gain:
  - `defaultMatchMode` (`"manual"` or `"auto"`, as the detail serves it);
  - `nextRunOn` (`YYYY-MM-DD` or `null`): the next London date the
    recurring sweep will add the template's journey on. `null` when the
    template is paused, not recurring (`daysOfWeek` `null`), past its
    `endsOn`, or has no matching day left. Today counts until today's
    journey has been added; skipped dates (a deleted occurrence) don't;
  - `hasOpenLegs`: whether any leg has none of its four time bounds.
- `POST /JourneyTemplates` with `mode: "fromJourney"`: a train leg with no
  time window (one made by tracking a known train, or saved from a trip
  plan) now becomes a template leg with a departure window of 5 minutes
  either side of its train's booked departure from the leg's origin (the
  timetable's public time, else the working one, else the tracked train's
  pinned departure when the leg boards there). Previously it became a leg
  with no time, which `"auto"` mode committed to the first train of the
  day. A leg whose train's departure isn't known is still copied with no
  time; a leg with a window keeps it.
- `PUT /JourneyTemplates/{id}` refuses `defaultMatchMode: "auto"` while any
  leg has no departure or arrival time, with 400 and the body "Add a
  departure or arrival time to each leg so we can pick your train."
  `"manual"` still accepts such legs. Existing `"auto"` templates with such
  a leg are left as they are; the notifier no longer picks a train for
  that leg (it treats it as `"manual"`, with no reminder, until it has a
  time).

Types: `JourneyTemplateListItem` gains the three fields in
`api-types/api.ts`. DS-MCP: no change needed.

## 2026-11-06: Iarnród Éireann trains in groups, delegated and token APIs

Additive; existing keys keep their names and values' meaning.

- The group lists (`GET /public/groups/{id}/trains`, `/{id}/journeys`,
  `/public/groups/shared-trains` and `/shared-journeys`): shared trains
  and journeys (`GroupTrain`, `GroupJourney`, `SharedTrain`,
  `SharedJourney`) gain `irishTrain` (`{ trainCode, serviceDate }` or
  `null`), and name an Irish train's ends and state as `GET /Train/{id}`
  does (the boards' `Origin` and `Destination`, `null` CRS).
- Delegated API: `POST /Journeys/irish-train` joins `DELEGATED_ROUTES`
  with the `journeys:write` scope; its errors are the delegated JSON shape
  (code `invalid_request` for a 400). No `Idempotency-Key` is needed: a
  repeat tracks nothing new and answers 200 with the existing journey.
- Personal tokens: new `GET /v1/island-of-ireland/trains/{trainCode}/{date}`
  (`trains:read`, the train bucket, `Cache-Control: private, max-age=30`),
  the same body as `GET /public/island-of-ireland/trains/{trainCode}/{date}`.
  Its `sources` credit `Iarnród Éireann` (new `irishRailRealtime` in
  `ATTRIBUTION_SOURCES`). The OpenAPI document (`/v1/openapi.json`)
  describes it.

Types: the wider group types in `api-types/api.ts`; the OpenAPI document
gains the route and `IslandOfIrelandTrainResponse`. DS-MCP: can track an
Irish train through the delegated route, and read it as above.

## 2026-11-06: tracking Iarnród Éireann trains

Additive; existing keys keep their names and values' meaning.

- New: `POST /Journeys/irish-train` (session cookie, `PublicWrite`
  rate-limit budget), body `{ trainCode, serviceDate, fromStation? }`.
  Tracks an Iarnród Éireann train as a one-leg journey and answers
  `{ journeyId, trackingId }`: 201 when it made one, 200 with the existing
  journey when the caller already tracks the train.
  - `trainCode` is trimmed and upper-cased (1 to 8 letters and digits);
    `serviceDate` must be Dublin's today or yesterday; `fromStation`, a
    live `StationCode`, must be one the train was seen at. Otherwise 400.
  - 404, "We haven't seen this train on a departure board.", when no
    board has shown it: there is no Irish timetable, so an unseen train
    can't be tracked.
  - The journey's caps (`MAX_FUTURE_PINS_PER_USER`, the journey cap)
    apply as for GB trains.
- A tracked Irish train's `trainUid` is `ie:<trainCode>`. `GET /Train/{id}`
  (and the journey detail's `trackedTrainState`), `GET /Train/mine` and
  `GET /Journeys/mine` rows gain `irishTrain`: `{ trainCode, serviceDate }`
  for an Irish train, `null` for every GB train. Link to the Irish train
  page with it.
- For an Irish train:
  - the station names (`pinOriginName`, `pinDestinationName`,
    `scheduleDestinationName`, a journey's and a leg's `originName` and
    `destinationName`) are the boards' `Origin` and `Destination`, with
    every CRS `null`;
  - `status`, `delayMinutes` (the boards' `Late`, `delayBasis`
    `working`), `lastReportedLocation` (a place name) and
    `lastEventType` (`DEPARTURE` or `ARRIVAL`) come from the departure
    boards, at most about 5 minutes behind. With no report yet the status
    is `awaiting_activation` and the delay `null`, never 0;
  - `operatorName` is `Iarnród Éireann` and `operatorCode` `null`;
  - `journeyStops`, `cancellation`, `predictedStart`, `trackingPhase` and
    the skip flags are `null`: the boards don't say. An Irish train is
    never `cancelled`.
- `GET /Train/by-uid/{uid}/{date}` stays GB-only: an `ie:` uid, in any
  case, is a 404 (it is no longer upper-cased into a GB key).

Types: `TrackIrishTrainRequest`, `TrackIrishTrainResponse` and
`IrishTrain`, and the wider `TrackedTrainState`, `TrackedTrainListItem`
and `JourneyListItem` in `api-types/api.ts`. DS-MCP: no change needed;
an Irish journey in `GET /Journeys/mine` or `GET /Journeys/{id}` carries
the fields above.

## 2026-11-05: Iarnród Éireann train pages

Additive; existing keys keep their names and values' meaning.

- `GET /public/island-of-ireland/stations/{id}/departures` rows gain
  `trainDate` (`YYYY-MM-DD`, the day the train started, which stays the
  same past midnight), `originTime` and `destinationTime` (`HH:MM`), and
  `lastLocation` (the feed's last report, e.g. `Departed Dundalk`). Each is
  `null` until the Irish Rail poller sends it.
- New: `GET /public/island-of-ireland/trains/{trainCode}/{date}`, public
  and `Cache-Control: no-store`, in the `/Train/by-uid` rate-limit budget.
  One Iarnród Éireann train's history from the departure boards, kept 14
  days:
  - `trainCode`, `serviceDate`, `origin`, `destination`, `originTime` and
    `destinationTime`;
  - `live`: `state` (`noReport`, `running`, `arrived` or
    `notSeenRecently`), `lateMinutes` (signed; `null` unless the train is
    reporting, never a guessed 0), `lastLocation` (`{event: "departed" |
    "arrived", place}` or `null`) and `observedAt`;
  - `calls`: each station whose board showed the train, in running order,
    with `stationCode`, `stationId` (the catalogue station, or `null`),
    `name` and the board's scheduled and expected times;
  - `firstSeenAt` and `lastSeenAt`.

  404 when no board has shown that train on that date; 400 for a code that
  isn't 1 to 8 letters and digits or a date that isn't `YYYY-MM-DD`.
- The usage-event allowlist gains
  `/island-of-ireland/[network]/trains/[train]/[date]`.

Types: `IslandOfIrelandTrainResponse` (with `IslandOfIrelandTrainLive`,
`IslandOfIrelandTrainCall`, `LiveState`, `LastLocation` and
`LastLocationEvent`) and the wider `IslandOfIrelandDepartureResponse` in
`api-types/api.ts`. DS-MCP: no change needed.

## 2026-11-04: island of Ireland live codes, line colours and display names

Additive; existing keys keep their names and values' meaning.

- `GET /public/island-of-ireland/stations` rows gain `liveCode` (Iarnród
  Éireann's live-board `StationCode`, e.g. `BFSTC`, or `null` when the
  station has no live board or no confident match; always `null` for
  NI Railways stations) and `rawName` (the source's own name when `name`
  is a tidied form of it, else `null`). NI Railways names are now display
  names: `HOLLYWOOD RAIL HALT` is served as `Holywood` with that raw name.
  Station ids are unchanged.
- `GET /public/island-of-ireland/lines` rows gain `shortName`, `agency`
  (the operator's name), `color` and `textColor` (`#RRGGBB` or `null`).
  A corridor the GTFS feed splits by direction is now one row under its
  base id (`DUB-BFT` "Dublin - Belfast" replaces `DUB-BFT-I` and
  `DUB-BFT-O`), once the new GTFS poller has run.
- `GET /public/island-of-ireland/stations/{id}/departures` accepts a
  catalogue station id (answered from its `liveCode`'s board) as well as
  a live `StationCode`; 404 when the station has no live code. The body is
  unchanged; the board's age is in two new headers, `X-Polled-At` (RFC
  3339) and `Last-Modified`.

Types: `IslandOfIrelandStationResponse`, `IslandOfIrelandLineResponse`
and `IslandOfIrelandDepartureResponse` in `api-types/api.ts`. DS-MCP: no
change needed.

## 2026-11-04: usage events for the island of Ireland pages

Additive. `POST /public/events` accepts four more page templates,
`/island-of-ireland`, `/island-of-ireland/[network]`,
`/island-of-ireland/[network]/lines/[line]` and
`/island-of-ireland/[network]/stations/[station]`, the website's
Iarnród Éireann and NI Railways pages. DS-MCP: no change needed.

## 2026-11-04: `GET /public/freshness` reports the island-of-Ireland feeds

Additive. Three new fields, each an ISO 8601 timestamp or `null`, in the
endpoint's existing snake_case:

- `irish_rail_timetable`: when the Republic of Ireland timetable (Irish
  Rail's services from the National Transport Authority, daily) last
  landed;
- `irish_rail_live`: when the Irish Rail live departure boards (every 5
  minutes) were last polled;
- `northern_ireland_stations`: when the Northern Ireland stations and
  lines (Translink, via OpenDataNI, daily) last landed.

Each is `null` until its feed first reports, which on an install that does
not run that feed is always: treat `null` as "not offered here" and leave
the source out, rather than showing it as stale. DS-MCP: no change needed.

## 2026-11-04: `GET /public/version` names each image's own repository

No shape change. Each entry's `source` is now the repository that built
that image (`ds-api`, `ds-pollers`, `ds-ingest`, `ds-workers`, `ds-core` or
`distant-signal`), not `distant-signal` for every image, so `source` and
`revision` together name the exact commit. The list can also include
`ds-migrate`, whose `revision` is its ds-core release tag (`vX.Y.Z`), not a
commit hash. DS-MCP: no change needed.

## 2026-11-04: account continuity across a change of login provider (off by default)

No route or response changes. Behind `SSO_DISCORD_ID_CLAIM` and
`SSO_PRIMARY_SUB_CLAIM` (both unset), the login callback re-keys an
existing account to a new OIDC `sub` when the ID token's Discord id or
forwarded primary sub matches it, so `users.id` (the `sub` a delegated
token, `POST /delegated-grants/revoke {sub}` and back-channel logout carry)
changes for that user at their first login through the new provider. A
login whose claims match two accounts is answered `409`. See
[connected-apps.md](connected-apps.md), "Account continuity". DS-MCP: no
code change; its grants are keyed by `sub`, so after the switch to
`ds-sso` each user connects again, and until their first DS login their
delegated calls get `403 not_granted`.

## 2026-11-04: the OpenAPI document in the api image

Additive, no HTTP change. The api image
(`ghcr.io/distant-signal/images/api`) carries the personal-token API's
OpenAPI document at `/usr/share/distant-signal/openapi-v1.json`, beside the
TypeScript types at `/usr/share/distant-signal/api-types.ts`, in the
image's top two layers. Once the api has its own repository, the website
reads both from the image it pins, and a client can do the same for the
build it runs against. DS-MCP: no change needed.

## 2026-11-03: usage events for the developer pages

Additive. `POST /public/events` accepts two more page templates,
`/developers` and `/developers/api`, the personal API's guide and
reference on the website. DS-MCP: no change needed.

## 2026-11-03: the personal-token API's OpenAPI document

New: `GET /v1/openapi.json` on the personal-token API hostname, no token
needed, is an OpenAPI 3.1 document of every `/v1` route: its scope
(`x-ds-scope`), parameters, the `{data, attribution}` envelope, the error
body and each typed response's JSON Schema. The repository keeps a copy at
`api-types/openapi/v1.json`, and CI fails on a breaking change to it, so v1
changes only additively; a breaking change means a `/v2`. The line status,
disruption and departures routes are documented as TfL-shaped objects
without their fields. DS-MCP: no change needed.
## 2026-11-03: `tokenNotice` on the connected-apps notice

Additive. `GET /public/account/connected-apps-notice` gains `tokenNotice`:
the newest unrevoked personal API token created in the last 7 days
(`{id, name, hint, scopes, createdAt, expiresAt, lastUsedAt}`, never the
token), or `null`; always `null` while personal tokens are off. The site
shows it as a banner on every page, and the notifier sends one "New API
token created" web push per new token, whatever the quiet hours, as it
does for a newly connected app. DS-MCP: no change needed.

## 2026-11-03: read-only personal API tokens (off by default)

New, behind `api.personalTokens.enabled` (off). A user creates a `dsp_`
token on the Connected apps page (`GET`, `POST` and `DELETE
/public/account/personal-tokens`, session cookie only; the `POST`
response is the only place the token appears) and uses it as
`Authorization: Bearer dsp_...` on a separate API hostname, served by its
own listener. That listener serves only `/v1` read routes: `GET
/v1/status` (no token), `/v1/me`, `/v1/Journeys/mine`,
`/v1/Journeys/{journeyId}`, `/v1/Line/Mode/{mode}/Status`,
`/v1/Line/{ids}/Status`, `/v1/StopPoint/{crs}/Disruption`,
`/v1/Train/by-uid/{trainUid}/{date}`, `/v1/stations/{crs}/departures`,
`/v1/preferences` and `/v1/preferences/notifications`, each needing one of
`journeys:read`, `lines:read`, `trains:read` or `preferences:read`. A
`2xx` body is `{data, attribution}`, where `data` is what the website's
route returns; errors are `{error, message}`. Responses carry
`Cache-Control: private, max-age=N`, a weak `ETag` (a matching
`If-None-Match` gets `304`) and `DS-Poll-Interval: 60`. A `dsp_` token
sent to the website's API (or the delegated listener) is answered `401
invalid_token`. `GET /public/preferences` now also accepts a personal
token on the token listener; for the website it is unchanged. The account
export gains `personalApiTokens` (without the hash), and `GET
/public/auth/session` gains `personalTokensEnabled` (`false` when logged
out). DS-MCP: no change
needed. Spec: [personal-api-tokens.md](specs/personal-api-tokens.md);
operator guide: [personal-api-tokens.md](personal-api-tokens.md).
## 2026-11-03: Atom feeds of line status and incidents

New, unauthenticated, `application/atom+xml`: `GET /public/feeds/network`
(every public National Rail and TfL line), `GET /public/feeds/lines/{id}`
(a catalogue or TfL line; `404` for a custom, transit or unknown id) and
`GET /public/feeds/operators/{code}` (an operator's lines as
`GET /public/operators/{code}` rolls them up, the synthetic `TfL` included;
`404` for an unknown code). The site serves them at `/api/feeds/...`. Each
entry is a change of a line's severity rank or a Knowledgebase incident,
the newest 50 from the last 30 days, with stable `tag:` ids; every feed
and entry carries its data credits in `<rights>`. Responses carry
`Cache-Control: public, max-age=300, s-maxage=300,
stale-while-revalidate=300` and an `ETag`; a matching
`If-None-Match` gets a `304`. Rate limited per client IP in the
`/Train/by-uid` budget. The frontend proxy now relays `If-None-Match` and
`ETag`, and passes a `304` through instead of treating it as a redirect.
See docs/feeds.md. DS-MCP: no change needed.

## 2026-11-03: `attribution` on the TfL-shaped routes, served publicly

Additive. Each element of the bare-array answers of `GET
/Line/Mode/{modes}/Status`, `/Line/{ids}/Status`,
`/StopPoint/{crs}/Disruption`, `/Line/{id}/Status/{from}/to/{to}` and
the six `/Line/{id}/Stats/...` routes gains `attribution`, an array of
`{licence, text}` (the transit networks' attribution shape): the credits
its data needs. A National Rail line's status carries "powered by
NationalRail (Train Information Services Ltd)" and the Knowledgebase
incidents credit (Rail Delivery Group), its statistics the first only;
a `tfl-` line carries "Powered by TfL Open Data", which a National Rail
line with a `tflStatus` overlay also gains. `licence` is
`LicenseRef-RDM-Data-Sharing-Agreement` or
`LicenseRef-TfL-Transport-Data-Service`.

The site now serves these routes anonymously at the same paths
(`https://ds.cursed.solutions/Line/Mode/national-rail/Status`), cached,
with no cookie forwarded; see `docs/public-api.md`. The api routes
themselves are unchanged otherwise. DS-MCP: no change needed.

## 2026-11-02: `GET /public/version`

New, unauthenticated: the images this deployment runs and the source each
was built from, for AGPL-3.0 §13 (Distant Signal is now
AGPL-3.0-or-later). The body is `{images: [{service, image, source,
revision}]}`: `service` is the workload (`api`, `frontend`, ...), `image`
the reference its pods pull (`<repository>@<digest>` when pinned),
`source` the repository URL and `revision` the commit, or `null` when the
chart wasn't packaged by CI. `images` is empty outside the chart. The site
serves it at `/api/version`. DS-MCP: no change needed.

## 2026-11-02: sliding browser sessions

Browser sessions (the `distant_signal_session` cookie) no longer end a
fixed 14 days after sign-in. A session now ends after 14 days without an
authenticated request (`SESSION_TTL_DAYS`), or 90 days after sign-in
however active it is (`SESSION_MAX_AGE_DAYS`); an authenticated request
moves the expiry to 14 days from then, at most once a day
(`SESSION_EXTEND_THROTTLE_HOURS`). The cookie's `Max-Age` is now the
90-day cap (was 14 days); the server-side expiry enforces the idle
timeout, so a cookie can outlive its session and then reads as signed out
(`GET /public/auth/session`, `401` elsewhere). Logout, log out everywhere
and revocation still end a session at once. Service tokens (DS-MCP) are
unaffected.

## 2026-11-02: Tube hops walk to and from their Tube stations (`stationWalks`)

Additive, and some Tube hops take longer. A `/Trips/plan` Tube hop
between two National Rail stations (`kind: "transfer"`, `mode: "TUBE"`,
or a `TRANSFER` naming a Tube stop at both ends) that names both its
Tube stations (`originStop`, `destinationStop`) gains `stationWalks`,
`{originMinutes, destinationMinutes}`: the walks from the station to its
Tube station and from the far Tube station to its station that the leg's
`minutes` include. The ride is the rest. Each walk is timed as a
`transitWalk`'s `walkMinutes` (the straight line, at the same speed, 2 to
15 minutes); it is left out when the walks would leave no time to ride,
or when a station is over a kilometre from its Tube station (a wrong
position).

The timetable's short Tube links have too few minutes to walk to the
Tube, wait and walk out (Euston to Victoria is 9 minutes at the peak with
7 on the train). Each London Underground link is now charged at least
the two walks, 3 minutes' wait and `TfL`'s timetabled running time on one
line between the two Tube stations. A link already that long is
unchanged, and so is one whose running time alone exceeds the link.
From prod's data, at the weekday peak: Euston to Victoria 9 to 15
minutes, Euston to King's Cross 5 to 9, Euston to St Pancras 5 to 10,
King's Cross to Victoria and to Liverpool Street 11 to 16, Marylebone to
Paddington 7 to 10. Vauxhall to Euston (22), Euston to Waterloo (20),
London Bridge to Euston (23) and the other long links are unchanged. Of
prod's 4,710 Tube link rows (both ways, every time band), 137 rise, by 1
to 8 minutes.
Saved journeys' connection checks (`connection` on `GET /Journeys/{id}`)
use the same minutes. The web app shows the walks as rows of their own
("Walk VXH · Vauxhall (National Rail) to Vauxhall (Tube), 2 min") and
saves them as walk legs around the Tube leg. DS-MCP: no change needed;
to show the walks it can read `stationWalks` the same way.

## 2026-11-02: tram rides timed in both directions

No shape change. TfL publishes London Trams timetables only from
Wimbledon, so the trams' routes the other way (towards Wimbledon, and New
Addington to Church Street) had no running times, and `/Trips/plan` timed
rides on them by its distance estimate. poller-tfl now gives each such
step the same two stops' timetabled time in the other direction, never
replacing a time TfL publishes. On `/Trips/plan` and in saved journeys,
tram rides on those routes get timetable-based durations, so their times
can differ by a minute or two from before. Other lines are unchanged.
DS-MCP: no change needed.

## 2026-11-01: a walk to a `TfL` station says the station's modes

Additive. On `/Trips/plan`, a walk between a National Rail station and a
`TfL` station (`kind: "transfer"`, `mode: "WALK"`, `transitWalk` with
`network: "tfl"`) now carries the station's `tfl_stops` modes as
`transitWalk.stop.modes` (`["tube"]`, `["dlr"]`, `["tram"]`, or more than
one), as an access leg's `originStop`/`destinationStop` already do. Left
out when none are known (a Metrolink stop). The web app uses it to say
which end of the walk is which ("Walk VXH · Vauxhall (National Rail) to
Vauxhall (Tube)") instead of "Vauxhall to Vauxhall", and a saved
journey's walk now stores its place names that way ("Vauxhall (National
Rail)", "Vauxhall (Tube)"; DS-239). DS-MCP: no change needed to read it;
to stop its own plan text reading "Vauxhall to Vauxhall", it can add each
end's kind the same way (the stop's modes, else its id: `940GZZLU` Tube,
`940GZZDL` DLR, `940GZZCR` tram), and "(National Rail)" on the station
end when the two names match.
## 2026-11-01: a timetabled TfL leg's live arrivals filter (`liveArrivals`)

Additive (DS-237, phase C). On `GET /Journeys/{id}`, a timetabled leg on
`tfl` gains `timetable.liveArrivals`, `{stopId, lineId, destinations}`.
It says which of `GET /public/tfl/stops/{stopId}/arrivals`' predictions
are for the leg: the groups whose `lineId` is the leg's line, and in them
the trains whose `destination` is one of `destinations`, the last
stations of the line's timetabled patterns that call at the boarding stop
and then the alighting one. Compare names ignoring case and anything but
letters and digits. The web app shows them from an hour before the
planned departure until the planned arrival, as "Next trains at ...
(live from TfL)". These are indicative: a prediction is never the leg's
own ride, and the leg's times stay the timetable's. A Northern line train
can share a destination with the other branch, so a client should say to
check the train's destination. Absent on Metrolink (no live data) and
when no pattern serves the two stops.

## 2026-11-01: timetabled legs re-timed after a late train (`nextTimetabled`)

Additive (DS-237, phase B). On `GET /Journeys/{id}`, the `connection`
onto a timetabled leg (one with `timetable`) can gain `nextTimetabled`,
`{departure, arrival}`. That is the first ride on the leg's line between
its stops that leaves once the traveller gets there, when it is not the
planned one: after a late train, or when the timetable has moved the
ride. The change after the leg is then judged from that ride's
arrival, not from the planned ride shifted by the delay. A
timetabled leg's own `connection` stays `ok`: the traveller takes the
next ride. Scheduled times only. The mid-journey break sweep judges the
same way, so a late train before a Tube ride can now break the change
after it when the timetable says the next ride gets in too late.

## 2026-11-01: timetabled untracked legs (`transitNetwork`, `timetable`)

Additive (DS-237). A Tube, DLR, London tram or Metrolink ride saved from a
plan's `kind: "transit"` leg can say which network ride it is, so the
journey page finds it in the network's timetable. It is still an
untracked leg (`kind: "untracked"`): no train, no live times, no breaks
or pushes.

- **Saving** (`POST /Journeys/itinerary`, `POST /Journeys` and
  `POST /Journeys/{id}/legs` with `mode: "untracked"`, the leg edit and
  `.../replace`): an untracked leg takes `transitNetwork` (the plan leg's
  `network`, `tfl` or `metrolink`), `transitLineId` (its line's local id,
  the part of `line.id` after `network:`, such as `victoria`) and
  `headsign`. With a network, the leg must be `tube`, `dlr` or `tram`, have
  both `originStopId` and `destinationStopId`, and the line must be in the
  network's current timetable; otherwise a `400` with a sentence. A train
  leg takes none of them. An edit that leaves out `transitNetwork` keeps
  the leg's network ride while its stops stay the same.
- **Reading** (`GET /Journeys/{id}`, the shared and delegated reads): each
  leg gains `transitNetwork`, `transitLineId` and `headsign` (`null` unless
  saved), and a timetabled leg gains `timetable`:
  `{network, line: {id, name, colour, mode} | null, state,
  scheduledDeparture, scheduledArrival, headsign, calls, headwayMinutes?,
  notices}`.
  - `state`: `matched` (the timetable has the ride at the planned times),
    `retimed` (the nearest ride, within 10 minutes, runs at other times;
    `scheduledDeparture` and `scheduledArrival` are its), `notInTimetable`
    (no ride near the planned time, though the line still runs between
    the stops that day), `noService` (nothing on the line between the
    stops that day) or `noTimetable` (no timetable for the date). The
    leg's own `plannedDeparture` and `plannedArrival` never change.
  - `calls`: the ride's stops from boarding to alighting,
    `{stopId, name, platform, scheduledArrival, scheduledDeparture}`;
    empty without a ride.
  - `notices`: the line's current disruption, as a plan's transit leg
    has them, now with `situationId` where the status comes from a
    situation (its page is `/transit/{network}/incidents/{situationId}`).
  - Scheduled times only: never `expected`, `delay`, `cancelled` or
    `live`.
- **Revisions** (`GET /Journeys/{id}/revisions`): each leg gains
  `originStopId`, `destinationStopId`, `transitNetwork`, `transitLineId`
  and `headsign`, and going back to an earlier plan now restores them (it
  dropped an untracked leg's stops before).
- **Plans** (`/Trips/plan`): a transit leg's `notices` gain `situationId`
  where there is one.
## 2026-11-01: station search answered from memory

`GET /public/stations?q=` now matches against a list of every station
the api keeps in memory and reads again every five minutes, instead of an
`ILIKE` scan per request. The matches and their order are the same; a
station added or renamed is found within five minutes. The `?stops=true`
bus stops and ferry terminals are still read per request. DS-MCP needs no
change.

## 2026-11-01: Tube access rides wait by the timetable's headways

No new fields. `/Trips/plan`'s Tube, DLR and tram access legs (a `TfL`
stop end planned without the transit networks) now count the wait for
the train from the `TfL` timetable for the plan's date and time (DS-234):
a ride's `minutes` (and its candidate's in `access`) are 2 minutes'
walk in plus the average wait for a train calling at both stops over the
two hours from `departAfter` (or up to `arriveBy`; the whole service day
with neither), at most 15, instead of a flat 5; a branch change's wait is
the same model's at the junction instead of a flat 5. A sparse branch
plans longer (Uxbridge to Heathrow by the Piccadilly, a train every 20
to 24 minutes from Uxbridge: about 88 to 91 minutes, was 78 to 84); a
frequent trunk about the same or a minute shorter. A date the timetable
does not cover keeps the flat waits.

## 2026-11-01: a `TRANSFER` that is a Tube hop is a Tube leg

Additive, following the `transfer` leg below (#95). A timetable
`TRANSFER` link between two different stations is now known to be a Tube
hop when London Underground runs it (its `operator` is `LT`: the pair also
has a `TUBE` link) or both its ends are Tube stops.

- **`/Trips/plan`**: such a `TRANSFER` leg (`kind: "transfer"`, `mode:
  "TRANSFER"`) between two stations that both map to a Tube stop now
  carries `originStop` and `destinationStop`, as a `TUBE` leg does, and
  `line` when the two stops share exactly one. With only one end a Tube
  stop it carries neither, as before. `mode` is unchanged.
- **Replan suggestions** (`/Journeys/{journeyId}/legs/{legId}/alternatives`,
  the break's stored set): a known Tube hop is an untracked leg with `transitMode:
  "tube"` (with the stops' ids and names when the plan has them), not
  `transfer`. Any other `TRANSFER` between stations is still `transfer`.
- **Ranking**: a `TRANSFER` between two stations now counts as a Tube or
  bus ride (the "no Tube" pick and the transfer weight), as `TUBE`, `BUS`
  and `METRO` links do. A change within one station still does not.

DS-MCP: no change needed. A client saving a plan's `TRANSFER` leg can
save a Tube hop as `tube` by the same rule (the web planner does).

## 2026-10-31: one transit disruption, `GET /public/transit/{network}/situations/{situationId}`

New, unauthenticated, cached for a minute like the other transit reads
(DS-228). One situation of a served network (a Metrolink disruption), for
its own page, `/transit/{network}/incidents/{situationId}`. The id is the
`id` of an entry in `/situations` or a line's `situations`, or a status
entry's `situationId`. `404` for an unknown id, or a network not served.

The body is the listing's situation (`id`, `summary`, `description`,
`infoUrl`, `planned`, `reason`, `scope`, `lines`, `stops`, `advice`,
`validity`, and `starts` while upcoming, with no time limit here), plus:

- `state`: `active` (in effect now), `upcoming` (a validity period starts
  later) or `ended` (no longer published, or every period is over);
- `endedAt`: when the feed stopped listing it (it is then `ended`), else
  `null`; `validityEndedAt`: for one still listed but `ended`, when its
  last validity period ended (`null` when unknown);
- `severity` and `severityDescription`: its worst status on the lines it
  affects (`26`, Information, when it changes none: a stop notice);
- `affects`: `{id, name, severity, description}` per line whose status
  it changes, worst first;
- `firstSeenAt` and `updatedAt` (the snapshot that last listed it), and
  the network's `status` (`{state, asOf}`, as on `/transit/{network}`).

A situation the feed stops listing now stays readable here for 7 days,
as `ended`; the listings (`/situations`, a line's `situations`, a stop's
`notices`) still drop it at once.

## 2026-10-31: `transfer`, a twelfth untracked-leg `transitMode`

Additive: an untracked leg's `transitMode` may now be `transfer`
(everywhere one is accepted or served: `POST /Journeys/itinerary`, the
leg add and edit routes, the replan suggestions; DS-216). It is a
timetable `TRANSFER` link between two different stations, such as Euston
to Victoria in 19 minutes: often a Tube hop, but the link does not say
which way it goes. The planner's save and the mid-journey alternatives
used to drop every `TRANSFER` transfer leg as a change within one
station, so a saved journey lost the hop. They now send a `TRANSFER`
between different station codes as a `transfer` leg on its planned times;
one with the same code at both ends is still left out. A client that
does not know the mode should show it as it shows `other`. The `400`
message for an unknown mode lists the new one.

## 2026-10-31: Between stations filters on a journey's window legs

Additive: a window leg can carry the `/trains` Between stations filters,
saved with it, and its candidates list only the trains they allow
(DS-215; `crates/api/src/routes/trains/leg_filters.rs`). A request without
them is answered exactly as before.

- `POST /Journeys/{journeyId}/legs` with `mode: "window"` takes an
  optional `filters` object: `operator`, `startsAt`, `terminatesAt`,
  `previouslyCallsAt`, `previouslyStopsAt`, `callsAt`, `via`, `avoid`,
  `avoidStop`. Each value is the text `GET /public/trains/search` takes
  for `operator`, `origin`, `terminates_at`, `previously_calls_at`,
  `previously_stops_at`, `calls_at`, `via`, `avoid` and `avoid_stop`
  (comma-separated lists, the same caps and syntax), and means what it
  does there with `station` the leg's origin and `stops_at` its
  destination. Starts at is `startsAt` because a leg's `origin` is where
  the traveller boards. Blank values are dropped. `400` for whatever the
  search refuses between those two stations (its messages name the
  search's parameter), including an operator code the timetable does not
  know on the leg's date; an unknown key is a `422`. `POST /Journeys`'s
  window leg does not take `filters`.
- `GET /Journeys/{id}` (and the shared view): each leg gains
  `searchFilters`, the saved filters with codes upper case and unset ones
  absent (`{"operator": "SW", "startsAt": "WAT"}`), or `null`.
- `GET /Journeys/{journeyId}/legs/{legId}/candidates` applies the leg's
  saved filters. `operator`, as before any text and never a `400`,
  replaces the saved operator. An edited search (`origin`, `destination`,
  `serviceDate`, ...) has only the filters given with it: `operator` and
  the new `startsAt`, `terminatesAt`, `previouslyCallsAt`,
  `previouslyStopsAt`, `callsAt`, `via`, `avoid` and `avoidStop`
  parameters, which are a `400` without one.
- `POST /Journeys/{journeyId}/legs/{legId}/train`'s `search` takes the
  same optional `filters`, checked the same way and saved with it;
  absent clears the leg's.
- Paging is unchanged: a page holds up to `limit` trains that pass the
  filters.

## 2026-10-31: Journeys remember their operator filter

Additive (planner operator filtering spec, phase P5).

- **`POST /Journeys/itinerary`** takes an optional last field
  `"operatorFilter": {"mode": "only" | "avoid" | "prefer", "entries":
  ["VT", "group:GTR"]}`: the `/plan` filter the route was planned with.
  Entries are checked as `/Trips/plan`'s `operator` checks them (ATOC codes
  named directly against the train legs' dates); a bad one is a **400** and
  saves nothing. A body without it hashes as before, so idempotency keys
  are unchanged.
- **`GET /Journeys/{id}`** (owner only) gains `operatorFilter: {mode,
  codes, entries}`: `codes` as applied (groups expanded), `entries` as
  chosen. Absent when the journey has none.
- **`PUT /Journeys/{id}/operator-filter`** with `{"operatorFilter": {mode,
  entries}}` sets it, `{"operatorFilter": null}` clears it: **204**, **400**
  for a bad filter, **404** for someone else's journey.
- **Replans honour it.** `only`/`avoid` apply to every replan search, and
  narrow the ticket's "same operator" search. `prefer` adds one route on
  only those operators, within twice the detour allowance, labelled with
  the suggestion's new `operatorOnly: ["GR"]`. When `only`/`avoid` leaves
  no suggestion at all, the best one without it is offered, with
  `outsideOperatorFilter: true`. Both suggestion fields are absent
  otherwise.

## 2026-10-31: `preferOperator` on `/Trips/plan` (Compare options)

Additive (planner operator filtering spec, phase P3).

- **`preferOperator=GR`** (`results=options` only) takes the same entries
  as `operator` (codes, `ds:` operators, `group:NAME`). It doesn't filter
  anything. After the options and their alternatives are found, it runs
  one more search on only those operators, every way of riding them as
  `operator` defines it.
  - If the result is already an option, that option gains the label
    `{"kind": "operatorOnly", "operators": ["GR"]}`.
  - Otherwise the result is added with that label, but only if it is
    within twice the alternatives' detour allowance of the best option
    (40 to 180 minutes later; arrive-by: earlier, and at most that much
    longer) and keeps to `maxChanges`. When the list is already full (5
    options), it replaces the last alternative.
- **Echo:** `preferOperator` (always present, `[]` when unused).
  `preferOperatorResult`, with `preferOperator` only, is `added`,
  `labelled`, `tooSlow` (found, but too far behind) or `none` (no route on
  only those operators).
- **400** for `preferOperator` without `results=options`, and for more
  than one of `operator`, `avoidOperator` and `preferOperator`. Its
  entries get the same checks as `operator`'s.
- Clients that switch on a label's `kind` should treat an unknown kind as
  "other". `operatorOnly` is new.

## 2026-10-31: `GET /Trips/operators`, the planner's operator choices

New, unauthenticated, `Cache-Control: public, max-age=300`. It returns
what the `/plan` operator picker offers (planner operator filtering spec,
phase P2):

- `operators`: `[{code, name}]`, every ATOC code the published timetable
  runs from today on, sorted by code. `name` is the `tocs` name, else DS's
  own (`TW` "Tyne and Wear Metro"), else `null`. A `tocs` code with no
  train in the window is left out, unlike `GET
  /public/trains/search/operators`.
- `groups` and `dsOperators`: as `GET /Trips/operator-groups`.

## 2026-10-31: operator filters on `/Trips/plan` (`operator`, `avoidOperator`)

Additive. A request without these parameters is answered as before,
apart from the two additive fields on transfer legs below (planner
operator filtering spec,
docs/superpowers/specs/2026-10-31-planner-operator-filtering-design.md,
phase P1).

- **`operator=VT,group:GTR,ds:DLR`**: ride only these operators.
  **`avoidOperator=LT`**: never these. Use at most one of the two.
  - Each is a comma-separated list of up to 8 entries.
  - An entry is a 2-character ATOC code, a DS operator (`ds:DLR`,
    `ds:LONDON_TRAMS`, `ds:METROLINK`, `ds:NET`, for operators that run no
    National Rail trains) or a named group (`group:GTR`).
  - Entries are case-insensitive.
- **An operator covers every way of riding it**: its trains, buses and
  ferries (one ATOC code), its fixed links and its `TfL` access rides.
  - `LT` (London Underground) covers its CIF trains, every `TUBE` link,
    every `TRANSFER` link between a pair of stations that also has a
    `TUBE` link, and Tube access rides.
  - `ds:DLR` and `ds:LONDON_TRAMS` cover their `METRO` links and rides.
  - `ds:METROLINK` and `ds:NET` cover their trams.
  - So `operator=VT,SN` leaves out the Tube: add `LT` to cross London by
    Tube.
  - Walks always pass, and so does anything DS can't attribute to an
    operator: some `BUS`, `FERRY`, `TRAM` and `TRANSFER` links.
- **Estimated walks.** When a filter leaves out `LT`, a pair of stations
  joined by the Tube gets an estimated walk of at most 30 minutes, where
  both stations have a position. Such a walk is a transfer leg with
  `"estimatedWalk": true`. A request that doesn't leave out `LT` never
  uses one.
- **400** (plain text) for:
  - both parameters at once;
  - a malformed entry;
  - an unknown `group:` or `ds:` name;
  - more than 8 entries;
  - an ATOC code named directly that neither `tocs` nor the timetable of
    the searched dates knows.

  A known code that runs nothing that day is not a 400; see
  `operatorsNotRunning`.
- **Echo** (always present): `operator` and `avoidOperator` (the list as
  applied, groups expanded, `[]` when unused), `operatorGroups` (each
  named group and its members, `{}` when none) and `operatorsNotRunning`
  (the listed operators with nothing in `date`'s graph).
- **`noResultReason`** gains `constraint` values `operator` and
  `avoidOperator`.
  - Either is reported when an itinerary exists without the filter but
    none with it, or (`operator` only) when none of the chosen operators
    runs that day.
  - `values` holds the filter's codes, in code order.
  - A new optional `linkOperators` names the operators whose links or
    rides, not trains, the route needs, e.g. `["LT"]`: "the route needs
    LT, which this filter leaves out".
  - A filter that fails only together with the avoid lists is
    `avoidCombined`, whose `values` then include the operator codes.
- **Transfer legs** gain `operator` (`"LT"`, `"ds:DLR"`, ...; absent for
  a walk or an unknown operator) and `estimatedWalk` (present and `true`
  only for an estimated walk).
- **`GET /Trips/operator-groups`** (new, unauthenticated,
  `Cache-Control: public, max-age=3600`) returns:
  - `groups`: `[{code, name, members}]`, e.g. GTR, SWR, TFL;
  - `dsOperators`: `[{code, name}]`;
  - `names`: display names for timetable codes `tocs` doesn't name, e.g.
    `{"TW": "Tyne and Wear Metro"}`.

## 2026-10-31: `/Trips/plan` bus and ferry legs carry their `operator`

A value change, no new fields. A train leg's `operator` (the schedule's
ATOC code) is now read from `schedule_services`, which has a row for every
schedule, instead of `schedule_destination_departures`, which lacks one
for about 850 buses and ferries a day. Those legs used to be served with
`"operator": null`; they now carry their operator's code, e.g. `"GW"` for a
GWR rail-replacement bus. Every other leg is unchanged. The same source
now drives a journey's "same operator" alternatives, which can now offer
that operator's own buses and ferries (planner operator filtering spec,
docs/superpowers/specs/2026-10-31-planner-operator-filtering-design.md,
phase P0).

## 2026-10-31: `/Trips/plan` rides the Underground, the DLR and the trams by their timetable

Additive, and off until `API_TRIP_PLAN_TRANSIT_NETWORKS` lists `tfl`
(DS-212, the TfL transit design's P4; `crates/api/src/data/transit_planning.rs`).

- **`tfl` may be listed** in `API_TRIP_PLAN_TRANSIT_NETWORKS` (with
  `API_TRANSIT_NETWORKS`). Its trips then join the day graph like
  Metrolink's: a plan that sends `transit=true` may ride the Underground,
  the DLR and London Trams anywhere in a journey, on their timetable,
  changing between lines.
- **A `TfL` stop end** (`940GZZLUKSX`) is planned on the timetable only
  when the request sends `transit=true` and the timetable covers its
  date. Otherwise, as before, it stays a `TfL` stop and gets the
  estimated access legs (`access`): a client that doesn't opt in sees no
  change.
- **`kind: "transit"` legs gain two `serviceMode` values:** `tube` and
  `dlr` (a tram is still `tram`). Their stops are `TfL`'s stop-area ids
  (`940GZZLUKSX`), and `line.id` is `tfl:victoria`. Their `notices` are
  `TfL`'s own line status (every status that isn't good service).
- **Walks between two stations of one `TfL` hub** (Bank's Underground and
  DLR stations) are `kind: "transfer"`, `mode: "WALK"` legs with both
  `*Crs` `null` and `originStop`/`destinationStop` set, as an access leg's
  are (`{id, name, modes, lines}`, `lines` empty).
- A walk between a National Rail station and a `TfL` station is a
  `transitWalk` as for a tram stop, with `network: "tfl"`.

## 2026-10-30: `previously_calls_at`, `previously_stops_at` and `terminates_at` on the `/trains` boards

Additive: three optional query parameters on `GET /public/trains/search`
and `GET /public/trains/arrivals`, for finding one specific train by
where it has already been or where it ends (DS-213;
`crates/api/src/data/stop_filters.rs`). A request without them is
answered exactly as before. They are not on `/Trips/plan`.

- They look only at the part of the train's run BEFORE `station` (on the
  search with `stops_at`, before `station`, the first of the two), the
  part a passenger does not ride. A call after `station` never counts.
- `previously_calls_at=A,B`: the train made a passenger call (a public
  arrival or departure time) at each, in this order, before `station`.
  The train's origin counts, so `previously_calls_at=X` finds every train
  `origin=X` finds, and more.
- `previously_stops_at=A,B`: the same, but the train's origin does not
  count: it was already running when it stopped there. The origin is the
  schedule's first location, the one `originCrs` names.
- A working-only call or a passing point is never a previous call or
  stop.
- On the arrivals board every list already looks before `station`, so
  there `previously_calls_at` means the same as `calls_at`.
- The same syntax and cap as `calls_at`: at most 3 entries, each a CRS, a
  `tiploc:` code or an OR choice (`KGX|EUS`, `group:LON`), not the same
  twice in a row. `400` (plain text naming the parameter) for: too many
  entries; an unknown code or group; a single-station entry that is
  `station` or `stops_at`; and, on the arrivals board only, an entry
  wholly in `avoid` or `avoid_stop`.
- `terminates_at=X` (one 3-letter station code): only trains whose true
  terminus (each row's `destinationCrs`) is X, exactly: `origin`'s
  counterpart. With `stops_at` it is where the train goes on to end (it
  may be `stops_at` itself). It may be `station`: on the arrivals board
  that keeps the trains that end there (`terminates: true`), and on the
  search a working that comes back to end where it started. `400` for a
  malformed code, and, on the search without `stops_at` (where the stop
  filters look on to the end of the train), a `terminates_at` in `avoid`
  or `avoid_stop`.
- `origin` is unchanged: it still means "starts at" exactly. One new
  `400`: on the arrivals board, where the stop filters look back to the
  train's origin, an `origin` in `avoid` or `avoid_stop`. The `/trains`
  page now offers it as "Starts at" in Advanced options, beside
  "Terminates at".

## 2026-10-31: line branches, a stop's first and last departures, TfL stop ids

Additive (DS-212, the TfL transit design's P2;
`crates/api/src/routes/transit.rs`, `ds_store::transit::read`).

- **`/public/transit/{network}/lines/{line}`** gains `branches`:
  `[{id, direction, name, stations: [{id, name}], sharePercent}]`, the runs
  of stations the line's trips make each way, busiest first. A trip that
  makes part of a longer run counts for it; a run under 5% of its
  direction's trips is left out. `name` is `<first> to <last>`, with
  `via <station>` when two share their ends (`Edgware to Morden via
  Bank`). `id` (`outbound-1`) is stable for a timetable version.
- **`.../lines/{line}/timetable?branch=<id>`** shows that branch: its
  stations are the rows and only the trips that stay on it are listed;
  the body says `branch` (`null` without one, or for an unknown id or
  another direction's, which show the whole direction as before).
- **`/public/transit/{network}/stops/{stop}?date=`** gains `firstLast`:
  `[{line, direction, towards, first, last}]`, the station's first and
  last departures that day per line and way (`HH:MM`; trips ending there
  and replacement buses left out), in line order.
- **The `tfl` network takes TfL's stop-area spelling** for a stop
  (`/public/transit/tfl/stops/940GZZLUKSX` and its `/departures` are
  `9400ZZLUKSX`'s), so a client holding TfL's stop id can ask for its
  timetable directly.

## 2026-10-31: the `tfl` transit network, line modes and frequencies

Additive, and dark until `API_TRANSIT_NETWORKS` lists `tfl` (DS-212;
docs/superpowers/specs/2026-10-30-tfl-transit-design.md;
`crates/api/src/routes/transit.rs`).

- **A new network id, `tfl`:** TfL's Underground, DLR and London Trams
  from TfL's own timetable. Its lines are TfL's ids (`victoria`,
  `hammersmith-city`, `dlr`, `tram`); public ids `tfl:victoria`. Station
  ids are NaPTAN access nodes (`9400ZZLUBXN`); TfL's stop pages use the
  stop-area spelling (`940GZZLUBXN`).
- **Every line** (`/public/transit/{network}`'s `lines[]`, a line, and a
  board row's `line`) gains `mode` (`tube`, `dlr`, `tram`, or the
  network's own mode, `tram` for Metrolink and NET) and `statusLineId`:
  the `line_status` id its `status` comes from and a pin of it should
  store. It is the line's public id, except on `tfl`, where it is TfL's
  own line (`tfl-victoria`): those pins are TfL line pins, as before.
- **`/public/transit/{network}` and `/public/transit/{network}/lines/{line}`**
  gain `statusSource`: `situations` (the network's published disruptions,
  as before) or `tfl` (TfL's own line status, from `tfl-<line>` rows;
  `situations` lists are then always empty, and `/Line/tfl-<line>/Status`
  has the detail). `/public/transit/tfl` also has `nationalRailLines`
  (`[{id, name}]`): TfL's lines that are National Rail catalogue lines
  here (the Elizabeth line and the Overground lines).
- **`/public/transit/{network}/lines/{line}?date=YYYY-MM-DD`** gains
  `frequency` (default date: today in London): `{date, outsideHorizon,
  directions: [{direction, station: {id, name}, first, last, bands:
  [{band, from, to, departures, minGapMinutes, maxGapMinutes}]}]}`. For
  each direction, its departures (replacement buses left out) from its
  busiest station: the first and last (`HH:MM`), and per band of the day
  (`early` to 07:00, `morning-peak`, `daytime` 10:00 to 16:00,
  `evening-peak`, `evening` 19:00 to 22:00, `late` from 22:00) the count
  and the shortest and longest gap in whole minutes (`null` with one
  departure; gaps under a minute, two branches meeting, are left out).
  Scheduled only, like every transit route.

## 2026-10-30: stop filters on the `/trains` boards (`calls_at`, `via`, `avoid`, `avoid_stop`)

Additive: four optional query parameters on `GET /public/trains/search`
and `GET /public/trains/arrivals`, the trip planner's `waypoints`, `via`,
`avoid` and `avoidStop` applied to one train (DS-210;
`crates/api/src/data/stop_filters.rs`). Rows and response fields are
unchanged; a request without them is answered exactly as before.

- They look only at the part of the train a passenger rides: after
  `station` on the search (to the end of the train), between `station`
  and `stops_at` when `stops_at` is set (to the call the search matched,
  both ends excluded), and before `station` on the arrivals board.
- `calls_at=A,B`: the train makes a passenger call (a public arrival or
  departure time) at each, in this order. `via=A,B`: it calls at or runs
  through each, in order, a working-only call included; running through
  is only visible where the timetable records a passing point (timing
  points), as for `/Trips/plan`'s `via`. `avoid=A,B`: it neither calls at
  nor runs through any of them. `avoid_stop=A,B`: it makes no call there,
  passenger or working-only; running through is fine.
- Comma-separated, as `/Trips/plan`'s lists. `calls_at` and `via` take at
  most 3 entries, each a CRS, a `tiploc:` code or an OR choice (`KGX|EUS`,
  `group:LON`), not the same twice in a row; `avoid` and `avoid_stop` take
  at most 8 stations or groups each, and no `|`.
- `400` (plain text naming the parameter) for: too many entries; an
  unknown code or group; an avoided `station` or `stops_at`; a
  single-station `calls_at` or `via` that is `station` or `stops_at`; a
  `via` entry wholly in `avoid`; a `calls_at` entry wholly in `avoid` or
  `avoid_stop`; `|` in an avoid list.
- Paging is unchanged (`limit`, `nextCursor`, `after`): a page holds up to
  `limit` trains that pass the filters.

## 2026-10-30: `accessChangeCount`, changes within `TfL` access legs

Additive. `changeCount` is unchanged: it still counts changes between
National Rail trains only, and `maxChanges`, `exceedsRecommendedChanges`
and the `fewestChanges` label still use it (DS-205;
`crates/api/src/data/trip_planning_itinerary.rs`).

- `GET /Trips/plan`: every `segments[s].itineraries[j]` and every
  `journeys[j]` gains `accessChangeCount`, the number of changes made
  within `TfL` access legs: one per leg whose `access` has `changeAt`.
  It is `0` when there are none, including for a plan with no `TfL` stop
  end. Uxbridge (`940GZZLUUXB`) to Heathrow Terminals 2 & 3
  (`940GZZLUHRC`) is one Piccadilly line leg that changes at Acton Town:
  `changeCount` 0, `accessChangeCount` 1. A client that wants every
  change adds the two; DS-MCP can show it as "1 change (on the Tube)".

## 2026-10-30: Tube access rides timed by `TfL`'s timetable

No shape change; some access legs' `minutes` change (DS-206;
`crates/api/src/data/tfl_access.rs`).

- `GET /Trips/plan` with a `TfL` stop end: a ride's minutes on the train
  are now `TfL`'s timetabled running times between its stops, from
  poller-tfl's routes job. A step `TfL`'s timetable has no time for is
  still its distance at the line's speed (Tube 30 km/h), as every ride
  was before. The fixed parts are unchanged: 5 minutes in, 3 out to a
  station, and 5 plus 5 for a change between branches. So
  `segments[].itineraries[].legs[].minutes` for an access leg, and
  `access.{origin,destination}.candidates[].minutes`, change. Rides on the
  outer branches get quicker and rides through central London slower,
  and the quickest candidate may be a different one. Uxbridge to
  Heathrow Terminals 2 & 3 is 37 minutes to Acton Town and 26 on, 80 in
  all (82 before). Paddington to Liverpool Street on the Hammersmith &
  City is 20 minutes on the train (15 before).
- Until the routes job has run with this change, and on any line it
  cannot time, rides are timed as before.

## 2026-10-30: `results=options` adds alternative routes, with `labels`

Additive. DS-MCP can keep reading the itineraries as before; the list may
be longer, and it should read `labels` to say what each option is
(DS-196; `crates/trip-planner/src/options.rs`).

- `GET /Trips/plan?results=options` used to return only the Pareto set
  over arrival and changes from one departure time, which is a single
  journey whenever the fastest train is direct. After that set (same
  order as before) it now adds up to two alternative routes: other
  corridors or stations, found by banning the calls and changes of the
  routes already kept and searching again. An alternative is kept only
  when it arrives (arrive-by: leaves) at most half the best option's
  duration later (earlier), between 20 and 90 minutes, takes at most that
  much longer, needs no more than `maxChanges` and at most two changes
  more than the fewest-change option, never calls at a station twice, and
  is not mostly the same stations as an option already listed. The ends,
  waypoints and vias are never banned, and `avoid`, `avoidStop` and
  `avoidChange` still apply. The same train at another time is not an
  alternative. At most five options in all.
- Each journey in `options` mode gains `labels`, on `journeys[j]` and on
  every segment's `itineraries[j]`: a list of `{"kind": "fastest"}`
  (depart-after; `{"kind": "leavesLatest"}` for arrive-by) on the best
  journey, `{"kind": "fewestChanges"}` on the best journey with the fewest
  changes when the change counts differ, and
  `{"kind": "alternative", "viaCrs": "MYB"}` on each alternative, naming
  the station that tells it apart from the fastest (`null` when none
  does). `fastest` mode responses are unchanged and carry no `labels`.
- `?alternatives=false` (default `true`) returns the bare Pareto set as
  before. Any other value is a 400.
- With `acrossMidnight=true`, alternatives from either date are kept when
  still within the bound of the merged best journey.

## 2026-10-30: a station's arrivals, and trains by headcode

Additive: two new public, unauthenticated reads over the published
timetable, for the frontend's Trains section (DS-192;
`crates/api/src/routes/trains/boards.rs`). DS-MCP needs no change; both
may be useful to it.

- `GET /public/trains/arrivals?station=RDG[&date=][&from=][&to=][&from_day_offset=][&to_day_offset=][&origin=][&operator=][&limit=][&after=]`:
  a station's scheduled arrivals, in arrival order. Every train that can
  set down there, terminating trains included (the calling-point search,
  `/public/trains/search`, only sees departures). `date`, the time window,
  `origin`, `operator`, `limit` and `after` work as on the search, the
  window bounding the arrival. Today's board starts at `now` unless `from`
  is given. Only `date`'s own trains: no `across_midnight`. A row is the
  search's row plus `arrival` (`"HH:MM"`, public else working),
  `arrivalDayOffset` and `terminates`; `stationCrs` is the station,
  `scheduled`/`dayOffset` the departure onward (`scheduled` `null` and no
  `dayOffset` for a terminating train). `200 {"results", "nextCursor",
  "serviceDate", "window": {"from", "to"}}` plus `provisional`; `404` when
  nothing is published for the date; `400` for a bad parameter, an unknown
  name or a cursor from another request.
- `GET /public/trains/by-headcode?headcode=1S00[&date=]`: every train
  running under that headcode on the date (today by default), each as a
  search row at its first station (`stationCrs` the origin, `scheduled`
  its departure), in departure order, at most 50. `200 {"results",
  "serviceDate"}` plus `provisional`; an empty list when no train runs as
  it (or the date's train list is not published yet); `404` when nothing at
  all is published for the date; `400` for a headcode that is not a
  digit, a letter and two digits.

## 2026-10-30: opt-in usage analytics

Additive. DS-MCP needs no change and should not call the new routes (DS-190;
[usage-analytics.md](usage-analytics.md)).

- `POST /public/events`: one usage event from a browser that opted in,
  `{"name", "route_template", "props"?}`, checked against an allowlist
  (`crates/api/src/usage_events.rs`). Always `204`, counted or not; not
  counted with `Sec-GPC: 1` or `DNT: 1`, or from a signed-in user who has
  not opted in. Bodies over 1 KiB get `413`. Its own rate limit,
  `API_RATE_LIMIT_EVENTS_PER_MINUTE` (60) and `_BURST` (30) per client IP;
  `429` past it.
- `GET`/`PUT /public/preferences/analytics`: the signed-in user's choice,
  `{"optIn": false}` by default. `PUT` answers `204`; both need a session
  (`401` without).
- `GET /public/auth/session` gains `analyticsOptIn` (`false` when logged
  out).
- The account export's `account` gains `analytics_opt_in`.
- No other response changes. The api now also counts some outcomes
  (tracking a train, planning a trip, share links, push subscriptions,
  group joins, connected apps) in Prometheus, with no identifiers.
  The new Trains reads (`/public/trains/arrivals`, `/by-headcode`) get no
  counter of their own: the request metrics already count them by route.

## 2026-10-30: Tube rides change trains when quicker, and use a station's other stops

Additive. DS-MCP can show `boardStop` and `alightStop` where present; the
numbers are better (DS-191; `crates/api/src/data/tfl_access.rs`).

- `GET /Trips/plan` with a TfL stop end: a ride measured along TfL's
  routes changed trains (`changeAt`) only where no one train goes. Round a
  loop, one train goes almost everywhere: Paddington to Liverpool Street
  came out as one Circle train round by Victoria, 13 km and 31 minutes,
  and Paddington to King's Cross 38. A ride with one change is now taken
  whenever its minutes, the change's 10 included, are fewer than one
  train's (Paddington to Liverpool Street with a change at Edgware Road,
  30); a tie keeps the one train. Still at most one change, never at
  either end.
- A stop's station may have other stop areas: stops of one TfL hub within
  400 m (Paddington and Paddington (H&C Line), Hammersmith's two, Bank's
  DLR and Tube stops). A ride from or to a stop may now start or end at
  one of them, its `minutes` including the walk between the two.
  Paddington to Liverpool Street is the Hammersmith & City or Circle from
  Paddington (H&C Line): 5 to walk there, 20 riding, 25 in all, no change;
  Paddington to King's Cross is about 19.
- New on candidates (`access.origin.candidates[]`,
  `access.destination.candidates[]`) and on an access leg's `access`:
  `boardStop` (the stop the ride is boarded at, when it is not the plan's
  own stop end but another stop of its station) and `alightStop` (likewise
  where the ride is left), each a stop (`id`, `name`, `modes`, `lines`),
  absent otherwise. The leg's `originStop` and `destinationStop` stay the
  plan's own stops. A line candidate's `stationStop` is unchanged.

## 2026-10-29: Tube rides without route data no longer go round loops

No shape change. DS-MCP needs nothing new; the numbers are better (DS-187;
`crates/api/src/data/tfl_access.rs`).

- `GET /Trips/plan` with a TfL stop end, on a line with no routes in
  `tfl_line_routes` (production until poller-tfl's routes job first runs):
  a ride's `minutes` and `distanceMetres` (candidates, `access` legs and
  the direct ride) were measured along a spanning tree of the line's
  stops, which cut each loop. Euston to Old Street came out as 8.7 km and
  23 minutes round by Charing Cross and Bank. The fallback now closes the
  loops the tree cut, and the same ride is about 3.4 km and 12 or 13
  minutes. As before, such a ride has no `stopCount` or `changeAt`.
- With routes, nothing changes: Euston to Old Street is 12 minutes,
  `stopCount` 3, no `changeAt`, either way.

## 2026-10-27: `cancellation` on list rows, and reasons in pushes

Additive. DS-MCP can keep reading `status`; it should read `cancellation`
to tell a train that terminates short from one that does not run at all
(DS-184; `crates/api/src/data/cancellation.rs`).

- `GET /Journeys/mine` rows (the current leg's train) and `GET /Train/mine`
  rows gain `cancellation`, `null` when no part of the train's run is
  cancelled (and for an open or untracked leg):

  ```json
  "cancellation": {
    "kind": "partial",
    "startsFrom": null,
    "terminatesAt": { "crs": "YRK", "name": "York" },
    "reason": { "code": "IA", "text": "Signal failure (including no fault found)", "source": "trust" }
  }
  ```

  It is the detail's `cancellation` (2026-10-26 below) without the
  stop-indexed fields: `kind` `full` or `partial`; `startsFrom` and
  `terminatesAt` (`{crs, name}`, `name` may be `null`) when the train
  starts or ends short; `reason` as on the detail. A row can have `status:
  "cancelled"` with a `partial` cancellation (TRUST marks a train cancelled
  en route as cancelled), or a running status with one (a change of
  origin).
- Push notifications (no API change): a cancellation push now says where
  the train runs ("Your train terminates at York", "now starts from
  York", "is part cancelled") and why ("Reason: Signal failure."). When
  the reason is not known yet, one follow-up with the same tag replaces
  the push if the reason arrives within 15 minutes.

## 2026-10-27: a train's push switch sticks, and covers its suggestions

Behaviour only; no field changes. DS-MCP needs no change.

- `notificationsEnabled` FALSE on a tracked train (`PATCH
  /Train/{trackingId}`) now stays FALSE when the same user and train are
  used again: tracking it again, or a journey leg (picked or
  auto-committed) on the same train, returns the same subscription with
  its switch as it was. Only a brand-new subscription starts with it on.
  Before, any such reuse turned it back on.
- A train with its pushes off sends no journey break suggestion for a
  break it triggers either (the break and its suggestions still show in
  the app), and such a break no longer holds back the pushes of the
  journey's other trains.

## 2026-10-26: notification settings

Additive. Nothing existing changes for a client that does not use the new
routes. DS-MCP needs no change.

- **New: `DELETE /public/notifications/subscribe`** `{endpoint}` (session
  only): forgets the caller's push subscription for that endpoint, "Turn
  off on this device". `204`; `404` when the caller has none for it
  (including another user's endpoint). Unknown fields are refused (`422`).
- **New: `PATCH /Train/{trackingId}`** `{notificationsEnabled}` (session
  only, owner only): turns that tracked train's pushes (delay,
  cancellation, skipped stop, predicted late start) on or off. `200` with
  the body echoed; `404` for a train that is not the caller's. Unknown
  fields are refused (`422`).
- `GET /Train/{trackingId}` and the owner's `GET /Journeys/{id}` (each
  leg's `trackedTrainState`) gain `notificationsEnabled`. Absent on every
  other reader's view.
- `GET /public/preferences/notifications` gains a switch per kind of
  push, each `true` unless turned off: `lineStatus`, `trainDelay`,
  `trainCancel`, `predictedStart`, `stationSkip` and `templateAttention`
  (beside `journeySuggestions`); `delayThresholdMinutes` (`5`, `10`, `15`
  or `30`, `null` for the default, 15); and `quietHours` (`{start, end,
  timezone}`: `HH:MM` local times, `end` may be before `start`, and an
  IANA zone; `null` for none). In quiet hours line and train pushes are
  held and the latest state is sent when they end; cancellations still go
  through, and the "app connected" notice is never held.
- `PUT /public/preferences/notifications` takes any of those fields and
  changes only the ones present (`journeySuggestions` is no longer
  required; `null` clears the threshold or the quiet hours), and answers
  with every setting instead of echoing the body. `400` for a threshold
  outside the four, quiet hours that start and end at the same time or
  an unknown zone; unknown fields are still refused (`422`).
- `GET`/`PUT /public/preferences/notifications` also take
  `snoozedUntil` (RFC 3339, at most a week ahead, else `400`; `null` to
  resume): pushes are held as in quiet hours until then. It reads as
  `null` once past.
- New delegated scope `preferences:read`: a connected app holding it may
  read `GET /public/preferences/notifications` on the delegated listener
  (read only). Additive; DS-MCP needs it in its client's `maxScopes`, in
  its token request and in a tool before it can use it
  (docs/connected-apps.md).
- **New: `PUT /public/preferences/pinned-lines/{lineId}/alerts`**
  `{notify}`: whether a pinned line's status changes are pushed. Pinning
  and alerting are separate; every existing pin alerts, and so does a new
  one until this says otherwise. `204`; `404` when the caller has not
  pinned that line. `PUT /public/preferences/pinned-lines` keeps the
  switch of every line it keeps pinned.
- `GET /public/preferences` gains `silentPinnedLines`: the pinned lines
  whose alerts are off.
- **New: `GET /public/notifications/devices`**: the caller's devices with
  push on, most recently used first: `[{id, label, createdAt, lastUsedAt,
  endpointSha256}]`. `label` names the browser ("Chrome on Android"), from
  the User-Agent sent when it subscribed, or is `null`; `lastUsedAt` is
  the later of the last push delivered and the last subscribe;
  `endpointSha256` (hex) lets a browser find itself by hashing its own
  endpoint. The endpoint and keys are never sent.
- **New: `DELETE /public/notifications/devices/{id}`**: stops pushes to
  one of the caller's devices. `204`; `404` when it is not theirs.

## 2026-10-26: `cancellation`, full or partial, with its reason

Additive. DS-MCP can keep reading `cancelled` and `cancelReason*`, which
are unchanged, but should prefer `cancellation` (DS-181; rules in
`crates/api/src/data/cancellation.rs`, docs/trust-reason-codes.md).

- New on `GET /Train/by-uid/{uid}/{date}`, `GET /Train/{trackingId}` and
  each journey leg's `trackedTrainState`: `cancellation`, `null` when no
  part of the run is cancelled (including a train reinstated from where it
  was cancelled):

  ```json
  "cancellation": {
    "kind": "partial",
    "startsFrom": null,
    "terminatesAt": { "crs": "RAY", "name": "Raynes Park", "stopIndex": 5 },
    "from": { "crs": "RAY", "name": "Raynes Park", "stopIndex": 5 },
    "to": { "crs": "WAT", "name": "London Waterloo", "stopIndex": 11 },
    "sections": [{ "from": { ... }, "to": { ... } }],
    "reason": { "code": "JP", "text": "Failure to maintain vegetation ...", "source": "trust" },
    "at": "2026-10-25T20:50:00Z"
  }
  ```

  `kind` is `full` or `partial`. `sections` are the parts of the route not
  run, each named by the calls either side ("cancelled between `from` and
  `to`"). `startsFrom`/`terminatesAt` name the first/last call still
  served when the train starts or terminates short. `from`/`to` repeat the
  only section's ends, `null` with several. `stopIndex` indexes
  `journeyStops`. `reason.source` is `ldbws` (Darwin's own sentence from a
  live departure board) ahead of `trust` (the delay attribution code and
  its Network Rail glossary text, `text` `null` for `PD`/`ZW`); `darwin`
  is reserved for Darwin Push Port and will rank first. `at` is when the
  cancellation was made.
- New on every `journeyStops[]`: `cancelled` (boolean), the call is in a
  cancelled part of the run. A skipped call is not counted.
- Changed: `journeyStops[].status` is `Cancelled` only for those calls. A
  train cancelled en route used to mark every stop it had not reached; a
  terminated-short train's stops up to where it ends no longer read
  `Cancelled`, and a section cancelled between two stations now does, even
  before a later reported stop (it used to read `NoReport`).
- `cancelled`, `cancelReasonCode` and `cancelReason` keep their meaning
  (`status == "cancelled"`). A train started short by a change of origin
  has `cancelled: false` but a partial `cancellation`.
- New on the compact `live` object of the line summary and schedule lists:
  `cancelReason`, the TRUST glossary text while `cancelled`.
- Ingest: TRUST `0005` Reinstatements, and `0002`/`0006` messages without a
  reason code, are now kept (`train_reasons`), so reinstatement and
  location are known for them. Only messages processed after the deploy.

## 2026-10-26: `platformBasis: "confirmed"` and `platformSuppressed` from the Darwin Push Port (DS-152)

Additive. DS-MCP needs no change; it may show "confirmed". Pre-departure
prediction phase 3 (docs/superpowers/specs/2026-10-21-pre-departure-prediction-design.md,
section 6.2 item 4), off by default (`darwinRelay.enabled`).

- On `JourneyStop` (tracked trains' journey legs, `GET /Train/{id}` and the
  by-uid endpoint), `platform` can now come from the Darwin Push Port for
  any stop of the train, terminating and set-down stops included, not
  only from a station's departure board. A board row polled after
  Darwin's last change that shows another platform still wins.
- The operator's confirmation of that platform is one more source of
  `platformBasis: "confirmed"`, beside the TRUST evidence (DS-180): the
  same value, the same rule. `"board"` stays the value for a live,
  unconfirmed one.
- `platformChanged` compares that platform with `bookedPlatform` as before;
  without a booked platform, with Darwin's planned one (`plannedPlatform`
  falls back to it).
- `platformStatus` is `"cancelled"` when Darwin cancelled the train's call
  there.
- New `platformSuppressed: boolean`: Darwin has a platform for this stop
  but suppresses it from public display (as station screens do). That
  platform is not served: `platform` stays as any board shows it and
  `displayPlatform` falls back to the booked one. So a hidden platform and
  one not yet allocated are told apart. `false` without Push Port data.

## 2026-10-26: `predictedStart` prefers Darwin's next-working links; joins and divides cap it (DS-152)

Additive; no new field. DS-MCP needs no change. Pre-departure prediction
phases 2 and 3 (docs/superpowers/specs/2026-10-21-pre-departure-prediction-design.md,
sections 3a and 4).

- `predictedStart.previousWorking.link` (train level: `GET /Train/{id}`,
  the by-uid endpoint and journey legs) may now be `"association"`: the
  incoming train is Darwin's live next-working link for this train
  (Darwin Push Port, off by default), which is preferred over the
  timetable inference (`"inferred"`) whenever it exists. Clients that
  ignore `link` keep working. An association link is never capped by
  operator, so Thameslink and Chiltern trains can reach `high` on it.
- An `"inferred"` link where either train joins or divides that day (a
  timetable `JJ`/`VV` association) is capped at `confidence: "medium"`:
  it is still shown with its minutes, but never `high`, so it never
  pushes.

## 2026-10-26: arrival boards give alighting stops a live platform (DS-152)

Additive; no new field. DS-MCP needs no change. Pre-departure prediction
phase 3 (docs/superpowers/specs/2026-10-21-pre-departure-prediction-design.md,
section 6.2 item 3), off by default (`pollers.ldbws.trackedStopArrivals`).

- On `JourneyStop` (tracked trains' journey legs, `GET /Train/{id}` and the
  by-uid endpoint), a stop with a booked arrival where the train terminates
  or only sets down (usually the user's destination) can now have a live
  `platform`, `platformStatus` and `displayPlatform`, with `platformBasis:
  "board"`: the platform from that station's LDBWS arrival board, polled
  for the tracked train. Before, such a stop only ever had its booked
  platform (`platformBasis: "booked"`), because departure boards never list
  it.
- Only a unique, fresh (at most 10 minutes old) match counts, by RSID and
  booked arrival time (else operator, origin and time), as for departure
  boards. A cancelled arrival keeps its platform with `platformStatus:
  "cancelled"`. `platformChanged` compares it with `bookedPlatform`.
  `board` (the departure board's row) is unchanged and stays `null` there.

## 2026-10-26: journey lists in one travel order, shared journeys merged in

Additive parameter and fields; two lists change order. DS-MCP needs no
change: a delegated caller's `GET /Journeys/mine` is unchanged.

- `GET /Journeys/mine?include=` now takes a comma-separated list:
  `followed` (as before), `shared`, or `followed,shared`. `shared` adds the
  journeys other members shared into the caller's groups (exactly the ones
  `GET /public/groups/shared-journeys` lists) to the SAME list as the
  caller's own: one travel order, one cap (100), so own and shared rows
  interleave by when they travel. Each such row has `sharedVia`: one
  `{groupId, groupName, addedByName, addedByTag, addedAt}` per group, newest
  share first, and like a followed row no `createdVia` and a `null`
  `trainSubscriptionId`. A followed journey that is also shared carries both
  `followedFrom` and `sharedVia`, once. Anything else in `include` is still
  `400`. A delegated caller gets its own journeys only, whatever it asks.
- New on every `GET /Journeys/mine` row: `departsAt`, the list's sort key,
  the first leg's departure (an untracked leg's planned departure; a train
  leg's timetabled departure from its origin, else its pinned departure,
  else its train's scheduled departure, else the London start of its date).
  New on every `GET /Train/mine` row: `departsAt`, likewise (the pinned
  departure, else the train's, else the start of its date).
- The order every journey list now uses (it was already `GET
  /Journeys/mine`'s): still to come or under way, soonest `departsAt`
  first; then travelled, newest first; newest journey id on a tie.
  `GET /public/groups/{id}/journeys` (was oldest share first) and `GET
  /public/groups/shared-journeys` (was newest share first; still one row per
  group and journey, a journey's rows together, newest share first) now come
  in it, and their caps count journeys in that order.

## 2026-10-26: `results=fastest` takes the fewest changes on a tie

Changed plans, no new fields. DS-MCP needs no change.

- `departAfter`: of the itineraries arriving earliest, `/Trips/plan` now
  returns the one with the fewest changes, then the one leaving latest,
  then the one walking least. It used to return whichever it found first,
  often with more changes than needed (6 where 4 arrive as early). The
  arrival time is never later than before; `changes` can be lower, the
  legs and departure can differ, and `exceedsRecommendedChanges` is set
  less often.
- `arriveBy`: of the itineraries leaving latest, the one with the fewest
  changes, then the earliest-arriving. It used to be the earliest-arriving
  one, so an answer can now arrive later (never after `arriveBy`) when
  that saves a change. The departure is unchanged.
- `results=options`, and `results=fastest` with `waypoints` or `via`, are
  unchanged.

## 2026-10-26: platforms confirmed from tracking data

Changed values, no new fields. DS-MCP needs no change, though it may now
see `platformBasis: "confirmed"` (until now reserved). DS-180.

- `journeyStops[].platformBasis` is `confirmed` when tracking data ties
  this train to the platform: its own automatic (train describer)
  arrival or departure report at that stop named it, or, at the origin
  before departure, the train that forms it has arrived at that platform
  and not moved since. A timetable-inferred previous working only
  confirms the booked platform; it never moves it.
- On a confirmed stop `platform` and `displayPlatform` are the confirmed
  platform (even when a live board shows another), `platformStatus` is
  `active`, `plannedPlatform` is the booked platform when the timetable
  has one (else the board's first-seen platform, as before), and
  `platformChanged` compares the confirmed platform with it. So a train
  booked into platform 3 that arrived at platform 5 now reads `platform:
  "5"`, `plannedPlatform: "3"`, `bookedPlatform: "3"`, `platformChanged:
  true`, `platformBasis: "confirmed"`.
- A stop the train has called at used to lose its platform once it left
  the board (`platform: null`, `platformBasis: "booked"`). It now keeps
  the reported one. Reports from before this release carry no platform,
  so older trains are unchanged.

## 2026-10-24: a TfL stop with its own station gets rides too

Changed candidates and plans, no new fields. DS-MCP needs no change. See
docs/superpowers/specs/2026-10-23-trips-plan-tfl-stop-ends-design.md §2.

- A stop with a National Rail station of its own (a hub: Old Street,
  Euston, Harrow-on-the-Hill) used to have that station's walk (`basis:
  "hub"`) as its only candidate. It now also has `line` and `walk`
  candidates, as a stop with no station does: `access.*.candidates` for
  such a stop is longer (at most 16, the hub walk always kept, and its
  station never offered another way), and plans from or to it can ride
  the Tube to another station instead.
- When the other end is a station whose own Tube stop shares a line with
  the stop, that station is always a candidate, `basis: "line"`, at the
  ride's own minutes (no walk out at the station end). So `EUS` to
  `940GZZLUODS` is one Northern line transfer leg (`access.end:
  "destination"`), not a train via Moorgate and a walk.

## 2026-10-24: `/Trips/plan` plans with trams (`transit=true`)

Additive and opt-in. Without `transit=true` (and without a tram stop as
an end) every response is byte-identical to before, also once the switch
is on; while `api.tripPlanTransitNetworks` is empty (the default) the
parameter is ignored. **For DS-MCP:** nothing changes until it sends
`transit=true`; before it does, it must handle the new leg `kind`. See
docs/superpowers/specs/2026-10-24-transit-trip-planning-design.md.

- New query parameter `transit=true|false` (default `false`; anything else
  is a `400` while the switch is on). With it, the plan may ride the trams
  of the networks the switch lists (Manchester Metrolink first) anywhere
  in a journey: rail into Piccadilly, the tram to Victoria, rail on.
- `origin` and `destination` may be a tram stop of such a network: its
  station code (`9400ZZMAPIC`), the stop-area spelling (`940GZZMAPIC`) or a
  platform (`9400ZZMAPIC1`, folded to its station), any case. Naming one
  opts in as `transit=true` does, and the segment echoes the station code.
  A `9400…` code no listed network knows is a `400` ("'9400ZZXXXX' is not
  a stop the planner knows") when the request opted in; the same station
  at both ends is a `400`; a tram stop end on a date the network has no
  timetable for is a `400`. Waypoints, vias and the avoid lists still take
  stations only (a tram stop there is a `400`).
- A new leg, `kind: "transit"`, for a tram or a replacement bus run from
  the tram timetable:
  `{kind, network, serviceMode: "tram" | "replacementBus", liveTracking:
  false, realtime: false, serviceDate, scheduledDeparture,
  scheduledArrival, departureDayOffset, arrivalDayOffset, line: {id, name,
  colour} | null, headsign, originCrs: null, destinationCrs: null,
  originStop: {id, name, platform}, destinationStop, headwayMinutes?,
  notices: [{kind: "disruption", lineId, severity, description, message,
  reason}]}`.
  - **Scheduled, never live:** `realtime` and `liveTracking` are always
    `false`; it never has `live`, `expected`, `delay`, `cancelled`,
    `status`, `public*`, `working*`, `trainUid`, `operator` or `headcode`.
    The live overlay never changes it. Show "Scheduled times, not live".
  - `headwayMinutes`: the median gap between trams of the same line and
    direction from the boarding platform in the hour around the leg
    ("about every 6 min"); absent with fewer than three.
  - It counts as a change like a train (rail, tram, rail is 2 changes).
  - Saving it: as an untracked leg (`transitMode: "tram"`, or `"bus"` for
    a replacement bus), with its own scheduled times and its stop ids.
- The walk between a rail station and a tram stop is a `kind: "transfer"`,
  `mode: "WALK"` leg whose tram end's `originCrs`/`destinationCrs` is
  `null`, with new `transitWalk: {network, stop: {id, name}, towardsStop,
  walkMinutes, estimated: true}`. `walkMinutes` is the estimated walk;
  `minutes` also holds the tram-side change time (2 minutes by default).
- Only on a request planned with transit: each itinerary's new
  `scheduledOnly` (`true` when a leg is `kind: "transit"`), and the
  top-level `transitNotices: [{network, reason: "noTimetable", message}]`
  for each network whose timetable does not cover the date (past its
  60-day horizon, or a gap): the plan was made without it. It never means
  "no trams".
- `GET /public/transit/networks`: while the planner switch lists any
  network, each network gains `tripPlanning` (`true` when `/Trips/plan`
  can plan with it); absent otherwise.
- An untracked journey leg's `originStopId`/`destinationStopId` may be a
  tram station of a planner network (`9400ZZMAPIC`) as well as a TfL stop
  id.

## 2026-10-24: a second transit network, `net` (dark)

Additive, and nothing changes until it is switched on: `net`, Nottingham
Express Transit, is a network id the `/public/transit/{network}/...` routes
can serve once `API_TRANSIT_NETWORKS` lists it (empty in production; see
docs/superpowers/specs/2026-10-24-nottingham-net-design.md). The routes and
bodies are Metrolink's, with these differences a client may see:

- Line ids are `net:1` and `net:2` (local ids `1` and `2`), stops NET's
  NaPTAN codes (`9400ZZNONOT`, Nottingham Station).
- Its lines' `status.state` is always `none`: no source publishes NET's
  disruptions, so `/transit/net/situations` is empty and stops carry no
  notices. Boards are scheduled only (`"realtime": false`), as Metrolink's.
- `/transit/networks` and `/transit/net` carry its `attribution`:
  "Contains public sector information licensed under the Open Government
  Licence v3.0. Timetables: Traveline National Dataset (Traveline
  Information Ltd). Stops: NaPTAN (Department for Transport)." Show it
  with the data.
- `/transit/rail-links?crs=NOT` (and `BLW`, `HKN`) gains NET's stop.

**For ds-mcp:** nothing to change; a transit tool that lists
`/transit/networks` will see `net` once it is on.

## 2026-10-24: `/Trips/plan` `maxChanges` cap raised to 12, default 4

No new fields. Every request that was valid before is still valid. See
docs/superpowers/specs/2026-10-24-trips-plan-max-changes-12-design.md.

- **Cap raised:** `maxChanges` accepts 0 to 12 (was 0 to 6). Out of range
  is a 400: `maxChanges must be a whole number from 0 to 12 (default 4),
  not '13'`.
- **Default raised:** an omitted or empty `maxChanges` is now 4 (was 2).
  With `results=options`, a journey that needs 3 or 4 changes is now
  returned instead of an empty segment with `cappedByMaxChanges: true`.
  With `results=fastest`, `exceedsRecommendedChanges` is now `true` only
  above 4 changes. A caller that wants the old behaviour sends
  `maxChanges=2`.
- **Default and the search-size guard:** with `results=options`, an
  omitted `maxChanges` is 4 only where `(waypoints + 1) * (2 * vias + 1) *
  (maxChanges + 2)` fits the guard (252 by default). Where it doesn't, the
  default is the highest value that fits, down to 2, so a request that
  fitted at the old default still fits. The top-level `maxChanges` echoes
  the value used.
- **Guard limits at the new caps** (default bound 252): without vias, all
  20 waypoints up to `maxChanges=10`, 18 at 11 and 17 at 12; with 1 via, 7,
  6 and 5 waypoints at 8, 10 and 12; with 3 vias, 2, 2 and 1. The chart's
  `api.tripPlanMaxOptionsSearchSize` now accepts 14-504 (was 8-504).

DS-MCP: its own default of 4 now matches DS. Its schema's ceiling of 24
is above DS's 12; values 13 to 24 are a 400 from DS.

Correction (2026-11-01): DS-MCP's ceiling is now 12 as well (its
fix-max-changes-12 release), so its schema and DS agree and no value it
accepts is a 400 from DS. The paragraph above describes DS-MCP as it was
on 2026-10-24.

## 2026-10-26: station code and TfL stop id lists

Additive: two new public, unauthenticated routes for the web app's
`/sitemap.xml`. Nothing existing changes. DS-MCP needs no change.

- **New: `GET /public/stations/codes`**: `{"codes": ["AAP", ...]}`, every
  station's CRS code, sorted. Just the codes; names come from
  `GET /public/stations?q=`.
- **New: `GET /public/tfl/stops/ids`**: `{"ids": ["940GZZLUEUS", ...]}`,
  every TfL Tube, DLR and tram stop id, sorted (empty until the TfL stops
  job has run).
- Both send `Cache-Control: public, max-age=3600` and are not rate limited.
## 2026-10-24: Tube access legs charge a change between branches

Additive fields, changed estimates. DS-MCP needs no change. See
docs/superpowers/specs/2026-10-23-trips-plan-tfl-stop-ends-design.md §3.

- Once TfL's route sequences are loaded (`pollers.tfl.stops.routes`), an
  access ride is measured along the line's routes, and a ride that no one
  route covers (Uxbridge to Rickmansworth, Uxbridge to Heathrow) changes
  trains at the branch junction: its `minutes` include 10 more (5 to
  change, 5 waiting). A ride needing two changes on one line is no longer
  offered. So `access.*.candidates`, their `minutes` and
  `distanceMetres`, and the plans built on them can differ.
- New on each `access.origin/destination.candidates[]` entry: `stopCount`
  (stops ridden, when measured along routes) and `changeAt` (the junction
  stop, `{id, name, modes, lines}`, when the ride changes). Both absent
  otherwise.
- New on an access leg's `access`: `changeAt`, as above, absent when the
  ride has no change.

## 2026-10-23: no `email` in the account export

A field removed. `GET /public/account/export`'s `account` object (the user's
`users` row, keys as stored) no longer has `email`: the column is dropped
(`20261026090000_drop_users_email.sql`). Nothing has written one since
2026-09-30, when the app stopped requesting the `email` scope, and it was
`null` for every production account.
Nothing else changes; `/auth/session` has served `username` instead of
`email` since then. **For ds-mcp:** nothing to change, it never read it.

## 2026-10-23: `/Trips/plan` takes a TfL stop as its origin or destination

Additive. A request with station codes gets exactly the response it got
before. DS-MCP needs no change; it may offer stops later. See
docs/superpowers/specs/2026-10-23-trips-plan-tfl-stop-ends-design.md.

- `origin` and `destination` of `GET /Trips/plan` may each be a TfL Tube,
  DLR or tram stop id (`940GZZLUUXB`, Uxbridge), as `GET
  /public/tfl/stops` lists them, as well as a CRS or a `tiploc:` code.
  The plan runs from or to the best of the stop's candidate National Rail
  stations, with a Tube (or DLR or tram, `METRO`) ride or a walk for the
  part between the stop and the station. An unknown stop, a stop with no
  station near it, and the same stop at both ends are `400`s. Waypoints,
  vias and the avoid lists still take stations only.
- The access leg is an ordinary `kind: "transfer"` leg (`mode` `TUBE`,
  `METRO` or `WALK`, `minutes`, `line`), with:
  - `originCrs` (from a stop) or `destinationCrs` (to a stop) `null`, and
    the stop as `originStop`/`destinationStop` (`{id, name, modes,
    lines}`); a ride also names the stop it reaches at the station end
    (Harrow-on-the-Hill);
  - new `access`: `{end: "origin" | "destination" | "both", basis: "hub" |
    "line" | "walk" | "nearest", distanceMetres}`. `both` is a ride
    straight from a stop origin to a stop destination on one line. Its
    `minutes` are an estimate, not TfL data.
  Saving it as an untracked leg (`originStopId` and `originName` from
  `originStop`) works as for any Tube transfer.
- A depart-after itinerary that starts with an access leg leaves as late
  as still makes its first train: `journeys[].departure` and
  `totalDurationMinutes` count from then, not from `departAfter`.
- New top-level `access`, only when an end is a stop: `{origin,
  destination}`, each `{stop, candidates: [{crs, mode, minutes, basis,
  line?, stationStop?, distanceMetres}]}` quickest first, or `null` for a
  station end. `segments[].originCrs`/`destinationCrs` carry the stop id
  as given.

## 2026-10-23: a TfL stop and its live arrivals

Additive: two new public, unauthenticated routes for the web app's
`/tfl/stops/{id}` page. Nothing existing changes. DS-MCP needs no change
(it may use them).

- **New: `GET /public/tfl/stops/{id}`**, one Tube, DLR or tram stop by its
  `NaPTAN` id (`940GZZLURSQ`): `{id, name, modes, lines: [{id, name}],
  railStations: [{crs, name}]}`. `railStations` are the National Rail
  stations at the stop, best first (the same mapping as
  `GET /public/tfl/stops/rail-crs`; `name` is `null` for a station with no
  reference row), often `[]`. `404` for an id that is not a stop.
- **New: `GET /public/tfl/stops/{id}/arrivals`**, `TfL`'s live predictions
  for the stop: `{stopId, fetchedAt, groups: [{lineId, lineName,
  platformName, direction?, arrivals: [{id, destination, expectedArrival,
  timeToStationSecs, currentLocation?}]}]}`. Groups are by line, then
  platform (`Westbound - Platform 1`; `platformName` may be `""`), ordered
  by line name then platform; arrivals soonest first, at most 8 per group.
  `timeToStationSecs` is counted from the response, never negative;
  `destination` is the cleaned destination name (`Cockfosters`), else
  `TfL`'s `towards`. `fetchedAt` is when `TfL` was asked: the api caches
  each stop's answer for about 30 s. `404` for an id that is not a stop.
  `503` `{"error":"tfl_unavailable","retryable":true,"message":...}` (with
  `Retry-After`) when `TfL` cannot be reached, answers with an error, or the
  feature is off; `message` is fit to show a user.
- The arrivals route shares the `/Train/by-uid/*` rate limit (by default
  120 a minute, burst 60, per client; `API_RATE_LIMIT_TRAIN_BY_UID_*`).

## 2026-10-23: `reliesOnLateDeparture` on changes made only by a late train

Additive; no field is removed or changes meaning. DS-MCP needs no change,
but may show it.

The live planner keeps a late train late (no recovery is modelled), so it
can offer a change that works only because the train changed onto is
running late. If that train makes up time it could leave before the
traveller can reach it. Such a change is now flagged with
`reliesOnLateDeparture`, an object absent when not set:

```json
{"scheduledDeparture": "10:20:00", "expectedDeparture": "10:35:00",
 "delayMinutes": 15, "slackIfOnTimeMinutes": -7}
```

- `scheduledDeparture`: the train's timetabled (public) departure;
  `expectedDeparture`: its live one, which the change was judged on;
  `delayMinutes`: the difference; `slackIfOnTimeMinutes`: the spare
  minutes after the minimum change time were the train on time, always
  negative.
- Set when the change works on the expected departure but would not on
  the timetabled one (the traveller's live arrival, plus any walk, plus
  the change time). A change that also works on the timetabled time is
  never flagged, however tight. Never for staying aboard one train, or a
  first leg.
- `GET /Trips/plan`: on a train leg's `live` (the leg changed onto), with
  clock times like `scheduledDeparture`. Inside the live window only, as
  the rest of `live`. Judged on the same times as `interchangeFeasible`.
- `GET /Journeys/{journeyId}`: on a leg's `connection`, with instants.
  `state` is unchanged (usually `ok`, `atRisk` when also tight).
- Alternatives (`GET .../legs/{legId}/alternatives`, the open break's
  suggestions): on each train leg of a suggestion, with instants. The
  ranking adds 5 minutes to such an option's `cost`, so it is never
  Recommended over an otherwise equal one that doesn't rely on a late
  train.

## 2026-10-23: a train leg with no stations of its own names its train's route

Values only; no request or response shape changes. DS-MCP needs no change.

- A train leg saved for a train whose timetable was not known yet stored
  no stations: its `originCrs`/`destinationCrs` stayed `null` for good,
  and so did every name read from them. Wherever a train leg's ends are
  served, a `null` stored end now falls back to the leg's train pin, else
  its train's own origin or destination, as `GET /Train/mine` already
  does. An end the leg stored still wins. This covers each leg of
  `GET /Journeys/{journeyId}` and `GET /Journeys/shared/{token}`
  (`originCrs`, `originName`, `destinationCrs`, `destinationName`), the
  current leg's ends and `firstOriginCrs`/`firstOriginName`/
  `lastDestinationCrs`/`lastDestinationName` of `GET /Journeys/mine`, and
  `firstOriginCrs`/`firstOriginName`/`lastDestinationCrs`/
  `lastDestinationName` of a group's and a member's shared journeys.
  `GET /Journeys/mine`'s travel order reads the same ends.
- An untracked leg with a `TfL` stop but no place serves the stop's name
  as `originPlace`/`destinationPlace` (and as the names above). Saving
  such a leg already names a blank place after its stop.
- A new train leg on a subscription with no pins stores its train's
  route, when the train knows it, rather than nothing.
- The stored values follow: when a train's route arrives (schedule
  matching, or the enrichment after tracking it), its legs' missing
  stations and its subscriptions' missing pins are filled on the same
  write, and a migration fills the rows saved before this release. A
  station or pin already set is never changed. Push notifications name
  such a leg by its route too.

## 2026-10-23: `POST .../legs/{legId}/missed` removed; breaks expire hourly

- **Removed: `POST /Journeys/{id}/legs/{legId}/missed`.** It now answers
  `404`. The web app stopped calling it (below); DS-MCP never did. To
  record a missed train, take an alternative with `POST
  .../legs/{legId}/replace` `{cause: "missed", ...}`.
- Open journey breaks whose journey is over now expire in the api's
  hourly maintenance (the `api-maintenance` pass and the in-process
  loop), whether or not the break sweep (`JOURNEY_BREAKS_ENABLED`) runs.
  Before, only the sweep expired them.

## 2026-10-23: "I missed this train" only looks; ticket advice

Cookie-only journey routes; no field is added or removed. DS-MCP needs no
change.

- The web app's "I missed this train" no longer calls `POST
  /Journeys/{id}/legs/{legId}/missed`. It looks with `GET
  .../legs/{legId}/alternatives?cause=missed` and records the miss only
  when the traveller takes a train, with `POST .../legs/{legId}/replace`
  `{cause: "missed", ...}`. The `missed` route still works as before
  (since removed, above).
- `alternatives?cause=missed` (with no break open on the leg) ranks with
  the fault the data decides, as `missed` does: `operator` when the change
  onto the leg no longer works on live times, else `user`.
- `replace` with `cause: "missed"` and no break open records a revision
  with `cause` `user_missed` and that same fault (it was always `user`),
  and is always its own revision with an Undo, even before the journey's
  first departure (it was a planning edit of the booked plan then).
- A suggestion set's `hint` is now always present and reads as ticket
  advice: station staff first unless the ticket is flexible, worded by
  who broke the journey (spec §8.3). "Add your ticket to see which trains
  it covers" is gone.
- A one-off migration dismisses (`dismissReason` `other`) every open
  `user_missed` break: each was opened by the old sheet just by loading.

## 2026-10-24: following a shared journey

Additive. A journey shared with someone, through a group or a share link,
can be followed: it then lists among their own journeys, read-only. The
new routes are cookie-only (a delegated token is refused, like every
route outside the delegated list); nothing changes for a request that
doesn't use them. DS-MCP needs no change: `GET /Journeys/mine` without
`include` is unchanged, and a delegated caller never gets followed
journeys.

- **`POST /Journeys/{journeyId}/follow`**, optional JSON body `{"groupId"}`
  or `{"shareToken"}` (not both: `400`). No body: through any group the
  journey is shared into that the caller is in. `shareToken`: through the
  journey's live share link (in the body, not the path, so it stays out of
  logs). Idempotent. `200` with the follow's `followedFrom` (below); `404`
  when there is no such journey or the share doesn't let the caller in;
  `409` for the caller's own journey.
- **`DELETE /Journeys/{journeyId}/follow`**: stops following. `204` either
  way.
- **`GET /Journeys/mine?include=followed`**: also lists the journeys the
  caller follows, in the same travel order and under the same cap as their
  own, each with **`followedFrom`**: `{via: "group" | "link", ownerName,
  ownerTag, groupId, groupName, followedAt}`. `ownerName`/`ownerTag` follow
  the group member label rules (`GroupJourney.addedByName`/`addedByTag`);
  a link follow has `null` for both and for the group fields, since a share
  link shows nothing about its owner. On such a row `createdVia` is absent
  and `trainSubscriptionId` is `null` (they are the owner's). Any other
  `include` value is a `400`. A delegated caller's `include` is ignored.
- **`GET /Journeys/{journeyId}`** (session callers who don't own it): new
  **`followedFrom`** when following, and **`canFollow: true`** when the
  journey is shared into one of the caller's groups and not yet followed.
  A follower who came through a share link can read the journey here too,
  while the link lives.
- **`GET /groups/{id}/journeys`** and **`GET /groups/shared-journeys`**:
  new per-row **`following`** (bool).
- A follow ends when the share does: the journey is unshared from the
  group, the follower leaves it, the link is revoked, regenerated or
  expires, or the journey is deleted. Every read also re-checks the share.
- Followers get no push notifications.

## 2026-10-23: train search across midnight, and every timetable operator

`GET /public/trains/search`, plus a new `GET /public/trains/search/operators`.
All additive: a request that worked before returns what it did, apart from
one `400` that becomes a `200` (the operator bullet). DS-MCP's
`search_trains` needs no change; it can pass `across_midnight` through to
see yesterday's late trains.

- **`across_midnight=true`** (`true`/`false`, any case, absent `false`;
  anything else is a `400`): also return the PREVIOUS service date's
  trains still running after its midnight (its `dayOffset: 1` rows) whose
  departure falls inside the window on `date`'s clock. At 00:30 with the
  `now` default, a search for today also lists yesterday's 00:40. They are
  merged in time order with `date`'s own rows. Without the parameter a
  search is `date`'s own services only, as before. `/trains` sends it when
  no date is picked.
- **New per-row `serviceDate`** (`"YYYY-MM-DD"`): the row's own service
  date, the key of its `GET /Train/by-uid/{uid}/{serviceDate}`. It is
  `date` for every row unless `across_midnight` added the row, when it is
  the day before. A row's `dayOffset`, `workingDayOffset` and
  `stopsAt*DayOffset` count from its own `serviceDate`, so yesterday's
  00:40 is `dayOffset: 1`.
- **New top-level `acrossMidnight`** (bool, as asked) and
  **`serviceDates`** (every date the rows can be of, earliest first). The
  top-level `serviceDate` stays the date searched.
- **`nextCursor`** gains a fourth part for a row of the previous date. It
  is still opaque; such a cursor is a `400` on a search without
  `across_midnight`.
- **`operator`: known now also means in the published timetable.** A code
  is accepted when it is in the operator reference list (`tocs`) or names
  the operator of a train in the timetable on a date the search covers
  (`date`, and the day before with `across_midnight`). On 2026-10-22 the
  timetable carried `TW`, `QC` and `LF`, which the reference list lacks,
  so their trains could not be filtered; now they can. A code in neither
  is still a `400`.
- **`GET /public/trains/search/operators`**: `200 {"operators": [{"code",
  "name"}]}`, sorted by code. Every reference-list operator with its name,
  plus each other code the published timetable carries with `name: null`
  (show the code).

## 2026-10-23: train search operator filter and the whole train day

`GET /public/trains/search`. New parameters and fields are additive; a
request that worked before still works, but three behaviours change (the
last three bullets). For DS-MCP: `search_trains` can pass `operator` and
the `*_day_offset`s straight through, and `serviceDate`/`window` say what
was searched.

- **`operator=SW,GW`**: comma-separated ATOC codes, "any of" (a row's
  `operator`). Trimmed and uppercased; repeats and empty entries ignored.
  A code that is not two letters or digits, or not a known operator, is a
  `400` with a plain sentence (`operator ZZ is not a known train operator
  code`).
- **`from_day_offset`, `to_day_offset`, `arrival_from_day_offset`,
  `arrival_to_day_offset`** (`0` or `1`, each needing its time): `1` puts
  that bound after `date`'s midnight, on `date`'s trains, as
  `/Trips/plan`'s `dayOffset`. `date=FRI&from=00:30&from_day_offset=1` is
  Friday's trains leaving from 00:30 on Saturday morning. Without one, a
  `to` earlier than an explicit `from` is the next morning
  (`from=22:00&to=01:30`), and likewise `arrival_to` against
  `arrival_from` (else an explicit `from`); never against the `now`
  default. Anything but `0`/`1`, or an offset without its time, is a `400`.
- **New top-level `serviceDate`** (`"YYYY-MM-DD"`, the date searched) and
  **`window`** (`{from, to, arrivalFrom, arrivalTo}`, each `{time,
  dayOffset}` or `null`): the window as applied, with the `now` default
  and every inferred day offset filled in.
- **Behaviour: a search covers the whole train day of `date`**, every
  service of that service date, so rows now run in train-day order:
  after-midnight departures (`dayOffset: 1`) come last, after 23:59, where
  they used to come first. The previous date's trains still running after
  midnight are not included (search that date for them).
- **Behaviour: time bounds compare in train-day minutes on the public
  basis**: each row's `scheduled` (public, else working, to the minute)
  with its `dayOffset`, and for `arrival_from`/`arrival_to` the public
  arrival at `stops_at` (else the working one, `stopsAtWorkingArrival`).
  They used to be wall-clock bounds on the working time, so `to=01:30`
  never reached an after-midnight departure and `arrival_from=10:30`
  dropped a 00:19 arrival the next morning; now it keeps it.
- **Behaviour: `nextCursor`** gains a third part for a row after midnight.
  It is still opaque; a cursor from before this change still works.

## 2026-10-23: `/Trips/plan` searches on live times

Additive fields; one count changes meaning. Design:
`docs/superpowers/specs/2026-10-22-trips-plan-in-search-live-design.md`.

- With live data applied (`live=true`, today's or yesterday's service
  date), the search itself now runs on every train TRUST knows today to be
  cancelled, cut short, starting late or running late, not only on the
  trains of a plan already found. A later leg is therefore never planned
  to leave before the earlier leg's live arrival plus the minimum change
  time, and a late train can be offered where it now makes a connection
  the timetable says it misses (its leg carries `live.delayMinutes`).
  `live.replans` is usually `0` now.
- Top-level `live` gains `inSearch` (bool: the search ran on that
  snapshot) and `snapshotTrains` (how many trains it changed).
  `adjustedTrains` now counts every train the final search saw changed,
  the snapshot's included (hundreds on a busy day), not only the trains
  re-planned around.
- A waypoint plan's later `segments[].departAfter` is the previous
  segment's live arrival plus the change time (was the timetabled arrival
  whenever the change still worked and nothing was re-planned).
- Train legs still serve `scheduled*`/`working*` as the timetable and the
  live times under `live`; `totalDurationMinutes`, `journeys[].departure`
  and `arrival` are live, as before.

## 2026-10-23: mid-journey changes and suggestions

Additive; nothing existing changes meaning. Every new route is
cookie-only (a delegated client gets `401`/`403` as for any route outside
its list). Design:
`docs/superpowers/specs/2026-10-22-mid-journey-changes-design.md`.

- **`GET /Journeys/{id}`** gains `openBreak` (`null`, or `{id, cause,
  fault, severity, triggerLegId, detectedAt, suggestionsReady, stale,
  stationName, destinationName, suggestionCount, firstArrival}`: the
  journey stopped working, `cause` one of `cancelled`, `part_cancelled`,
  `connection_missed`, `user_missed`, `skipped_stop`), `revisionCount` (1
  while only the booked plan exists), `suggestionsMuted` (owner only) and
  per leg `replacesLegIds` (the previous plan's legs this one replaced,
  usually `[]`). Delegated readers see them too. For the owner the read
  itself opens a break when a train is cancelled or cut short, a stop is
  skipped or a change no longer works on live times (`connection.state`
  `missed`), and ends one the plan has recovered from.
- **`GET /Journeys/mine`** rows gain `openBreakId`.
- **New, cookie-only, owner-only** (404 for someone else's journey):
  - `GET /Journeys/{id}/legs/{legId}/alternatives?cause=missed|cancelled|connection|choice`:
    ranked alternatives from one train leg (a suggestion set: `fromLegId`,
    `originCrs`, `destinationCrs`, `bookedArrival`, `hint`, `trigger`,
    `fingerprint`, `suggestions[]` of `{id, departure, arrival,
    changeCount, delayMinutes, throughLegId, rejoinsLegId, legs, fit,
    fitLabel, fitReason, picks, pickLabels, card}`; cards first, at most
    three: Recommended, then up to two badged picks).
  - `POST /Journeys/{id}/legs/{legId}/missed`: "I missed this train". Opens
    a `user_missed` break (fault `operator` when the change onto the leg no
    longer worked on live times, else `user`), plans at once and answers
    the break with its suggestions. `409 leg_travelled` on a travelled leg.
  - `GET /Journeys/{id}/breaks/current[?src=push]`: the open break with its
    stored suggestions and `stale`; stamps when it was first opened. 404
    when none is open.
  - `POST /Journeys/{id}/replan/preview` `{breakId}` (or `{fromLegId}` for a
    free choice): plans again now and stores the result on the break.
  - `POST /Journeys/{id}/replan/accept` `{breakId, suggestionId,
    fingerprint}`, optional `Idempotency-Key`: takes a suggestion. Answers
    `{journeyId, revisionNo, newLegIds, undoRevisionNo}`; `409
    suggestion_stale` with the fresh `break` when that option no longer
    works.
  - `POST /Journeys/{id}/legs/{legId}/replace` `{cause, legs, throughLegId?}`
    (legs as `POST /Journeys/itinerary` takes them), optional
    `Idempotency-Key`: the general replacement. Before the journey starts,
    with no break, it updates the booked plan (`undoRevisionNo: null`).
  - `POST /Journeys/{id}/breaks/{breakId}/dismiss` `{reason: willMakeIt |
    notTravelling | other}`: 204.
  - `GET /Journeys/{id}/revisions`: every plan, newest first, with its legs
    (booked public times, ticket ids, `fate`) and `canRevert`.
  - `POST /Journeys/{id}/revisions/{no}/revert`: back to an earlier plan
    (the Undo), written as a new revision; `409 revision_gone` once it no
    longer works.
  - `PUT /Journeys/{id}/suggestions-muted` `{muted}`: 204.
  - `GET`/`PUT /public/preferences/notifications` `{journeySuggestions}`.
- A replacement never deletes a ticket: tickets on a replaced train move
  to the new train of the same operator (else the first new train), or are
  kept as standalone tickets.
- The planning routes (`alternatives`, `missed`, `replan/preview`,
  `replan/accept`) share `/Trips/plan`'s rate limit and planning slots
  (`503` when busy).
- **Account export** (`GET /public/account/export`) gains
  `journeyBreaks` and `notificationPreferences`, and each of `journeys`
  gains `revisions` (its booked plan and every change since, each with its
  `legs`).
- **For ds-mcp.** Nothing to change. `get_my_journey` may show
  `openBreak` ("connection at York missed"); every new route is
  cookie-only, so it cannot accept or replace.
- **Suggestion pushes** (behind `api.journeyBreaks.enabled`, off by
  default): the api's break sweep opens breaks without a page read and
  plans their suggestions; the notifier pushes one notice per break,
  linking to `/journeys/{id}?break={breakId}&src=push`. Opening that link
  calls `GET /Journeys/{id}/breaks/current?src=push`, which counts it as
  opened from the push. Runbook: `docs/journey-breaks.md`.

## 2026-10-22: one Tube leg for a ride through a station

`GET /Trips/plan`: two `transfer` legs in a row that are one ride (the
same `mode` and `line`, the `TfL` stop one ends at is the stop the next
starts from, and the ride carries on the same way through it rather than
doubling back) are now served as ONE `transfer` leg, from the first leg's
`originCrs`/`originStop` to the last one's `destinationCrs`/
`destinationStop`, with their `minutes` added. A leg into a requested via
is never merged. Euston to Victoria then Victoria to Vauxhall, both
southbound on the Victoria line, is one `Victoria` leg, Euston to
Vauxhall; the Northern line to Euston then the Victoria line on stays two
legs. A client sees fewer legs, never different times.

The curated Vauxhall-Victoria `TUBE` link is now 14 minutes (19 off-peak
and Sundays; was 11 and 16): at 11, Euston-Victoria plus
Victoria-Vauxhall came in under the feed's own 22-minute Euston-Vauxhall
link, and plans from Milton Keynes to Vauxhall split one Victoria line ride
at Victoria. Euston, King's Cross and St Pancras to Vauxhall take the
direct link again; Vauxhall to Victoria alone plans 3 minutes longer.

## 2026-10-22: each change in a journey, judged on live times

Additive. Design: `docs/superpowers/specs/2026-10-22-mid-journey-changes-design.md`,
Phase 0.

- `GET /Journeys/{id}` (and the share-link read) gains `connection` on
  every leg: `null` on the first leg, and on every later one
  `{gapMinutes, minimumChangeMinutes, state}`, the change onto that leg
  from the one before. `gapMinutes` is from the previous leg's expected
  arrival (reported, else estimated, else timetabled) to this leg's
  expected departure, so a late next train is credited; negative when it
  leaves first. `minimumChangeMinutes` is the station's minimum change
  time, a fixed link's minutes plus that when the change is between two
  stations, or 0 staying on one train; `null` when not known or when the
  leg is a walk or a Tube ride. `state` is `ok`, `atRisk` (delays leave
  under 3 minutes to spare, or a change booked below the minimum is no
  worse), `missed` or `unknown` (a time unknown, a train cancelled at
  either end, a station with no interchange, or two stations with no
  link). The field is absent when the api couldn't work it out; a client
  should then fall back to its own check. Delegated readers see it too.
- **"Change train" on any train leg.** `GET .../legs/{legId}/candidates`
  and `POST .../legs/{legId}/train` already served legs that were never
  window-searched (pinned, "I know the train", planner-saved); the web
  page now offers it on them, sending a search made from the leg's
  stations, date and booked departure. Nothing changed in the api.
- **For ds-mcp.** Nothing to change. A `GET /Journeys/{id}` read carries
  the new field; showing a missed or tight change is optional.

## 2026-10-22: booked platforms, and a predicted late start before departure

Additive; one existing field's comparison changes (below). See
docs/superpowers/specs/2026-10-21-pre-departure-prediction-design.md.

- **`JourneyStop.platformBasis`** (new): `'booked' | 'board' | 'confirmed'
  | null`, what `displayPlatform` rests on. `booked`: only the
  timetable's platform is known, so it is provisional ("booked, not
  confirmed"); `board`: a live departure board shows it (which is not a
  confirmation: boards show the booked platform until it changes);
  `confirmed` is reserved and not served yet. `null` when no platform is
  known. Treat an unknown value as `board`.
- **`JourneyStop.displayPlatform`** (new): the platform to show, the live
  `platform` when known, else `bookedPlatform`. `platform` stays the live
  value only, `bookedPlatform` the timetable's.
- **`JourneyStop.platformChanged`** now compares the live `platform`
  against `bookedPlatform` whenever both are known (case, spaces and a
  sub-platform letter on one side only are ignored: "4" is "4A"). Only
  without a booked platform does it fall back to the first platform the
  poller saw (`plannedPlatform`). It catches a change made before the
  poller first saw the train, and survives poller restarts.
- **`JourneyStop.estimateSource`** (new): `'previous-working'` when the
  stop's `estimatedArrival`/`estimatedDeparture` come from a predicted late
  start (below), else `null`. Uses the `EtaSource` vocabulary, which gains
  `'previous-working'`; treat an unknown value as a generic estimate.
- **`predictedStart`** (new, nullable) on `GET /Train/{id}`, `GET
  /Train/by-uid/{uid}/{date}` and each journey leg's `trackedTrainState`:
  `{ lateMinutes, confidence, basis, computedAt, previousWorking }`, an
  estimate of how late a train not yet reported by TRUST will start,
  from its previous working (the train whose unit forms it).
  - `confidence`: `high`, `medium` or `low`. `lateMinutes` is `null` at
    `low`: say "may start late", never a number.
  - `basis` is `'previous-working'`.
  - `previousWorking`: `{ trainUid, serviceDate, link ('inferred' from the
    timetable's platform sequence, or 'association' later), status,
    delayMinutes, observedAt, bookedTurnaroundMinutes }`.
  - `null` once the train has its own TRUST report, when the origin's
    departure board shows a time for it, when the incoming train is
    cancelled, or more than 3 hours before departure.
- Stop platforms can also come from new targeted board polls for tracked
  trains' own stops (off by default in the chart); nothing in the wire
  shape changes for that.
- **For ds-mcp.** Show `displayPlatform`, marked provisional when
  `platformBasis` is `booked`. Mention a `predictedStart` only as an
  estimate ("expected to start about 7 min late, based on the incoming
  train"), and at `low` without a number.

## 2026-10-22: a tracked train is a one-leg journey

Every route stays; the fields below are additive. Two behaviours change.
Design: `docs/superpowers/specs/2026-10-21-tracked-trains-as-journeys-design.md`.

- **A train tracked on its own is a journey.** `POST /Train/track` and
  `POST /Train/by-uid/{uid}/{date}/track` now make a one-leg journey, as
  `POST /Journeys` does, and return its `journeyId` beside `trackingId`.
  By-uid on a train one of your journeys already has makes nothing and
  returns that subscription and journey. Both now also hit the journey cap
  (`400`, 1000 journeys). Existing trains tracked on their own became
  one-leg journeys in migration `20261022090000` (their tracking ids are
  unchanged), so they now appear in `GET /Journeys/mine`.
- **`DELETE /Train/{trackingId}` ("Stop tracking")** deletes the train's
  own one-leg journeys, and the train with them unless a multi-leg journey
  still uses it. Still `204` / `404`.
- `GET /Train/mine` rows gain `singleLegJourneyIds` (the train's own
  journeys, which "Stop tracking" deletes). `journeyIds` is no longer
  empty for a train tracked on its own. The owner's `GET /Train/{trackingId}`
  gains `journeyIds` and `singleLegJourneyIds`. `sharedGroupCount` now
  counts groups the train's own journey is shared into too.
- `POST /Train/{trackingId}/name` also renames the train's own journeys.
- **Group shares are journey shares.** `POST /groups/{id}/trains` shares
  the train's own journey (`group_journeys`); only a train with none is
  still shared as a train. `DELETE /groups/{id}/trains/{trackingId}` also
  removes those journey shares. Existing train shares moved onto their
  journeys, so `GET /groups/{id}/trains` and `GET /groups/shared-trains`
  list fewer rows and `GET /groups/{id}/journeys` and
  `GET /groups/shared-journeys` more.
- **For ds-mcp.** Nothing to change: it calls none of the `/Train/*`
  tracking or `/groups/*` routes. `list_my_journeys` may list a few more
  one-leg journeys (one in production). Those are web-made, so a delegated
  delete refuses them (`404`) as before.

## 2026-10-21: a Tube stop's station, and editing a journey leg's search

Additive; nothing existing changes meaning.

- **`GET /public/tfl/stops/rail-crs?ids=940GZZLUEUS[,...]`** (new,
  unauthenticated): each `TfL` stop's National Rail stations as CRS
  codes, best first, as `{ "940GZZLUEUS": ["EUS"] }`. The reverse of
  `/tfl/stops/by-crs`: a London terminus's pinned stop, then the hub
  crosswalk (hub links before `TIPLOC` ones), then the nearest station
  within 300 m. A stop with no station is absent. Up to 20 ids; 400
  without `ids` or with one that isn't a stop id. The web app uses it to
  start the next leg after a Tube leg at that leg's station.
- **`GET /Journeys/{id}/legs/{legId}/candidates`** takes an optional
  edited search: `origin`, `destination`, `serviceDate` (all three
  together) and `departAfter`, `departBefore`, `arriveAfter`,
  `arriveBefore` (`HH:MM`, at least one). Given, it is searched instead of
  the leg's stored search, and not saved. The rules are those of adding a
  window leg (400 otherwise).
- **`POST /Journeys/{id}/legs/{legId}/train`** takes an optional
  `search: { originCrs, destinationCrs, departWindow, arriveWindow }`
  (the window-leg fields; the date is the body's `serviceDate`). Given, it
  becomes the leg's own search (origin, destination, date, window;
  `windowSearched: true`) in the same transaction as the pick, so the leg
  and its train always agree. The train is checked against the new origin
  and destination. Absent, the route behaves as before.
- **For ds-mcp.** Nothing to change. To re-search a leg, pass the new
  search to `candidates` and the same `search` with the pick.

## 2026-10-21: whole-journey summary on `GET /Journeys/mine`

Additive; no existing field changes meaning. Each row still describes its
current leg, and now also the whole journey:

- `trainLegCount`, `cancelledLegCount`, `unmatchedLegCount` (train legs
  with no train picked), `finishedLegCount` and `startedLegCount`, over
  every leg. A train leg is finished once its train is `completed` or has
  reached the leg's destination (a TRUST arrival there, else the timetable
  plus the live delay, else plus 30 minutes; a cancelled train never); an
  untracked leg once its planned arrival has passed.
- `finalArrivalDelayMinutes` and `finalArrivalDelayProvisional`: the last
  train leg's public delay at its own destination. A journey is on time or
  late by this, not by an earlier leg's delay. `null` when not known, when
  the last train leg has no train or its train is cancelled.
- The list's travel order now treats a journey whose last train is
  cancelled as travelled once that train's timetabled departure has
  passed, as the web app's home page does.
- `travelled` on each `GET /Journeys/mine` row and each `GET /Train/mine`
  row: whether it's over, by the same rule that splits the travel order.
  Rows come still-to-come first, so the first `true` is where past ones
  begin.
- **For ds-mcp.** Use `finalArrivalDelayMinutes` for a journey's
  punctuality and the counts for cancelled or part-cancelled; the existing
  `delayMinutes` stays the current leg's.
## 2026-10-21: `/Journeys/mine` and `/Train/mine` in travel order

Behaviour only; no request or response shape changes.

- **`GET /Journeys/mine`** (cookie or delegated) is now in travel order:
  journeys still to come or under way first, soonest first departure
  first, then travelled journeys, most recent first departure first; a
  newer journey (higher `id`) first on a tie. It used to be newest
  created first (`createdAt`). The first departure is an untracked leg's
  `plannedDeparture`, a train leg's public timetabled departure from the
  leg's origin, else its pinned departure, else the train's own scheduled
  departure, else the start of its service date (London). A journey is
  travelled once its last leg has actually arrived (below), or every leg
  is finished. The 100-row cap
  therefore keeps the upcoming journeys and the most recent past ones,
  not the 100 newest saved.
- **`GET /Train/mine`** is in the same order, by the
  `pinScheduledDeparture` it serves (which falls back to the train's own
  departure, see the entry below; else its service date), a newer `id`
  first on a tie. It used to be newest tracked first (`trackedAt`, which
  is still served). A train is travelled once its `status` is
  `completed` or it has actually arrived at the `pinDestinationCrs` it
  serves. `journeyIds` is unchanged.
- **Actually arrived** (both lists): an untracked leg once its
  `plannedArrival` has passed. A train once TRUST has reported its
  arrival at the stop; else, with a live running delay, once its
  timetabled arrival plus that delay has passed; else once its
  timetabled arrival plus 30 minutes has passed
  (`TRAVEL_ARRIVAL_GRACE_MINUTES`, which the web app matches); else,
  with no timetabled arrival, once its service date (London) is over. A
  delayed train is never over just because its timetabled arrival has
  passed.
- **For ds-mcp.** Don't rely on either list being newest-saved first; to
  show "what's next", take the rows from the top.

## 2026-10-21: tracked trains with no pin take the train's own route

No new fields; existing ones are filled in more often.

- A tracked train with no pin of its own (tracked by UID, or picked for a
  journey leg) used to keep `pinOriginCrs`, `pinDestinationCrs`,
  `pinScheduledDeparture` and their `*Name` fields `null` for good, even
  once its timetable was known, because they were copied from the train
  only when it was tracked. They now fall back to the train's own origin,
  destination and scheduled departure whenever the stored pin is `null`.
  A pin the user chose still wins. This covers **`GET /Train/mine`**,
  **`GET /Train/{trackingId}`**, the trains inside **`GET
  /Journeys/{id}`** (and its shared view), **`GET /groups/{id}/trains`**,
  **`GET /groups/{id}/journeys`**, **`GET /groups/shared-trains`**,
  **`GET /groups/shared-journeys`**, and the tracked-train fields on
  **`GET /Train/tickets/mine`**. They are still `null` for a train with no
  timetable yet.

## 2026-10-21: "Change train" drops the old train

- **`POST /Journeys/{id}/legs/{legId}/train`** on a leg that already had a
  train ("Change train") now deletes the leg's previous tracked train
  unless another leg still uses it or the user tracks it on its own. Its
  tickets and group shares move to the new train. Before, the old train
  stayed in `GET /Train/mine` (empty `journeyIds`) with its pushes
  silently off; its `trackingId` now returns 404.
- A train tracked on its own (`POST /Train/track`, `POST
  /Train/by-uid/{uid}/{date}/track`, including one that is also a leg's
  train) keeps tracking and pushing after that leg's "Change train"; it
  used to have its pushes switched off.
- **`DELETE /Journeys/{id}/legs/{legId}`** now deletes the leg's tracked
  train too, with its tickets and group shares (as `DELETE
  /Train/{trackingId}` does), unless another leg still uses it or the
  user tracks it on its own. It used to stay in `GET /Train/mine` as a
  train tracked on its own. **`DELETE /Journeys/{id}`** (cookie or
  delegated) does the same for each of the journey's legs.
- **`DELETE /Train/{trackingId}`** on a train a journey leg uses now only
  stops tracking it on its own (still `204`): the row, the leg's link to
  it, its tickets and its group shares stay, and `GET /Train/mine` shows
  it under the journey. It used to delete the row and unmatch the leg.
- The account export's `train_subscriptions` rows gain
  `tracked_standalone`.

## 2026-10-21: `line` on `/Trips/plan` transfer legs

Additive; no existing field changes meaning.

- **`GET /Trips/plan`** `kind: "transfer"` legs gain an optional `line`:
  the line ridden, as TfL names it (`"Victoria"`, `"Northern"`, `"DLR"`).
  It comes from the curated link's own line where the link is one of
  `crates/common/reference-data/supplementary-fixed-links.csv`'s (Vauxhall to Victoria,
  `TUBE`, `"Victoria"`), else from the TfL stops at the two ends
  (`originStop`, `destinationStop`) when they share exactly one line
  (Vauxhall to Euston: `"Victoria"`; Euston to King's Cross St. Pancras
  shares two, so none). Absent when unknown, so a walk or a leg without
  both stops has no `line` key.
- **For ds-mcp.** Show it next to the mode where present ("Tube, Victoria
  line"). When saving a transfer as an untracked leg, the web app sends it
  as `lineName` (`"Victoria line"` for a Tube line, else as given).

## 2026-10-20: TfL stop lookup (Tube, DLR, tram)

Additive; no existing request or field changes meaning. Spec:
`docs/superpowers/specs/2026-10-20-tfl-stop-lookup-design.md`. The stop
list is empty until the operator turns on poller-tfl's stops job.

- **`GET /public/tfl/stops?q=&modes=`** (no auth): up to 20 TfL stops,
  best match first (whole name, name prefix, word prefix, substring;
  punctuation and case ignored, `&` matches `and`). Each is `{id, name,
  modes, lines: [{id, name}]}`; `id` is the NaPTAN id (`940GZZLUEUS`).
  `modes` is a comma list of `tube`, `dlr`, `tram` (default all); another
  value is a 400. A blank `q` is `[]`.
- **`GET /public/tfl/stops/by-crs?crs=EUS[,KGX][&modes=]`** (no auth): each
  National Rail station's TfL stops, best first, keyed by CRS: a short
  override list, then TfL's interchange hubs, then the nearest stop within
  300 m. A code with none is absent. Up to 20 codes.
- **Stop ids on untracked legs.** `POST /Journeys` (`leg`), `POST
  /Journeys/{id}/legs` (with or without `?before=`), `PUT
  /Journeys/{id}/legs/{legId}` and `POST /Journeys/itinerary` untracked
  legs take optional `originStopId` and `destinationStopId` (a stop `id`
  from the search). A `PUT` replaces them like the other fields: leave one
  out to clear it. Each must be a known stop, on a `tube`, `dlr`, `tram`
  or `metro` leg
  (400 otherwise; `invalid_itinerary` on the itinerary route, where a
  train leg with one is refused too). A blank `originName`/
  `destinationName` takes the stop's name. Every leg of `GET
  /Journeys/{id}` gains `originStopId`/`destinationStopId` (`null` for free
  text and on train legs); the account export has `origin_stop_id`/
  `destination_stop_id`; a delegated deletion summary has both. An
  itinerary body without them hashes for `Idempotency-Key` as before.
- **`transitMode: "dlr"`** joins the untracked-leg modes.
- **`/Trips/plan` transfers.** A `kind: "transfer"` leg whose `mode` is
  `TUBE` or `METRO` may carry `originStop` and `destinationStop` (`{id,
  name, modes, lines}`), the TfL stop at each National Rail end. Absent
  when unknown.
- **For ds-mcp.** Nothing has to change. To save a planner Tube transfer
  as an untracked leg, send `originName: originStop.name` and
  `originStopId: originStop.id` (and the same for the destination).

## 2026-10-20: `scheduled*` times are now public

A meaning change, no field removed: the second step of the 2026-10-01
deprecation (public times, phase 2, below; design doc §9 decision 1).
Every passenger-facing `scheduled*` time is now the **public** (GBTT)
time, falling back to the working (WTT) time, truncated to the minute,
only where the call has no public time in that direction (the departure
of a set-down-only stop, the arrival of a pick-up-only one, a schedule
stored before public times were). The same rule the trip planner
searches on (`schedule_query::Connection::departure_min`). Read
`working*` for the WTT.

| Where | Now public (else working) | Working (WTT) |
| --- | --- | --- |
| `JourneyStop` (`journeyStops[]` on the train pages, tracked trains, journey legs, groups and share links) | `scheduledArrival`, `scheduledDeparture` | `workingArrival`, `workingDeparture` (exact, `:30` for a half-minute), unchanged |
| Trip-plan train legs (`GET /Trips/plan`) | `scheduledDeparture`, `scheduledArrival`, `departureDayOffset`, `arrivalDayOffset` | new `workingDeparture`, `workingArrival` (`"HH:MM:SS"`), `workingDepartureDayOffset`, `workingArrivalDayOffset` |
| `GET /public/stations/{crs}/schedule-departures` rows | `scheduled`, `dayOffset` | new `workingDeparture` (`"HH:MM"`), `workingDayOffset` |
| `GET /public/trains/search` rows | `scheduled`, `dayOffset`, `destinationArrival`, `destinationArrivalDayOffset` | new `workingDeparture`, `workingDayOffset`, `workingDestinationArrival` |
| `GET /Journeys/{journeyId}/legs/{legId}/candidates` rows | `scheduled`, `destinationArrival`, `destinationArrivalDayOffset`, `legDestinationArrival`, `legDestinationArrivalDayOffset` | new `workingDeparture`, `workingDestinationArrival`, `legWorkingDestinationArrival` |

- **Day offsets follow the served time.** A public time rounded across
  midnight from its working one (a 23:59H working arrival is a 00:00
  public one) is dated on its own day, so a `dayOffset` can differ from
  the matching `working*DayOffset`.
- **`public*` fields are unchanged**: still the public time alone, `null`
  where there is none. Where both are present a `public*` field and its
  `scheduled*` twin now agree.
- **Unchanged**: `estimatedArrival`/`estimatedDeparture` (the working time
  plus TRUST's running delay), every `delayMinutes`, `status`/
  `lateMinutes` (already on the public basis since phase 2), the
  train-level `scheduledDeparture` (the tracked train's departure instant,
  including `liveStatus.scheduledDeparture` on line trains), station
  boards (LDBWS, already public), Manchester Metrolink and Irish Rail
  `scheduled*` (no working timetable), and the opaque
  `GET /public/lines/{id}/schedule` population. TRUST and Darwin matching
  and schedule matching stay on the working timetable (design doc P8).
- **Pins.** A pin made from a `schedule-departures` row should send the
  working time (`workingDeparture` on `serviceDate + workingDayOffset`),
  as the web app does, since schedule matching keys on it. A public time
  is still matched (within `MATCH_TOLERANCE`, as a live-board pick is).
- **For ds-mcp.** If it mapped `scheduled*` as WTT next to `public*`, the
  two now coincide wherever a public time exists; map `working*` where a
  WTT time is wanted. A client that showed `public* ?? scheduled*` sees no
  change.

## 2026-10-20: `/Trips/plan` uses fixed links in both directions

No shape change. The timetable's fixed links (Tube, walk, transfer, bus,
ferry) were used only in the direction the feed happens to list them, so
half of them were missing: Vauxhall to Euston went by train via Waterloo
East and Charing Cross because only Euston to Vauxhall by Tube was listed.
Each link now runs both ways, with the same minutes and hours. Plans can
change: a `transfer` leg (`mode` `TUBE`, `WALK`, and so on) may now appear
where trains were offered before, e.g. Vauxhall to Euston is one 22-minute
`TUBE` leg (27 minutes evenings and Sundays). A small curated set adds
links the feed lacks, so far Vauxhall to Victoria (`TUBE`, 11 minutes;
`crates/common/reference-data/supplementary-fixed-links.csv`). Transfer legs still carry
no line name.

## 2026-10-20: `journeyIds` on tracked trains

Additive; no existing request or field changes meaning.

- **`GET /Train/mine`** rows gain `journeyIds`: the caller's journeys the
  train belongs to, ascending, `[]` for a train tracked on its own. Every
  leg counts, not only the current one `GET /Journeys/mine` describes, and
  so does another of the caller's subscriptions on the same physical train
  (a pin tracked separately that resolved to a leg's train). The site lists
  a train with a non-empty `journeyIds` under its journey only, never again
  as a standalone tracked train.
- **Push notifications.** A user with two live subscriptions on one train
  gets one push per change, on the journey leg's subscription when there
  is one.
- **For ds-mcp.** To list standalone tracked trains next to journeys
  without repeating journey legs, skip rows whose `journeyIds` is not
  empty. Matching on `GET /Journeys/mine`'s `trainSubscriptionId` misses
  every leg but the current one.

## 2026-10-20: `trackingPhase` on group and shared rows

Additive; no existing field changes meaning. The group and shared lists
now carry what the owner's own lists already did, so a shared train reads
the same on every page (it used to say "Pending match" in a group while
its owner saw "Planned").

- **`GET /groups/{id}/trains` and `GET /groups/shared-trains`.** Each row
  gains `serviceMode`, `liveTracking`, `trackingPhase` and
  `firstReportExpectedAt`, exactly as on `GET /Train/mine` rows.
- **`GET /groups/{id}/journeys` and `GET /groups/shared-journeys`.** Each
  row gains `trackingPhase` and `firstReportExpectedAt` for the leg it
  summarises (the journey's first train leg, else its first leg), plus
  `kind` (`train` or `untracked`), `transitMode`, `plannedDeparture`,
  `plannedArrival` and `untrackedStatus` (`planned`, `inProgress`,
  `done`). `kind: "untracked"` means the journey has no train legs; the
  four untracked fields are `null` on a train leg. `serviceMode` and
  `liveTracking` are present only when that leg has a train picked; read
  `kind` and `resolutionStatus: null` (no train picked yet) before
  treating a row as unmatched.
- **Privacy.** Nothing new is exposed: the phase comes from the
  subscription's `resolutionStatus`, live `status`, `trainUid`,
  `serviceDate` and public timetable data, all already on these rows. The
  rows still carry no `trackedAt`, `addedAt`, tickets or notification
  setting.
- **For ds-mcp.** Nothing has to change. The delegated Phase 3 group reads,
  when they ship, get these fields too: read `trackingPhase` and, for a
  journey, `kind`/`untrackedStatus`, the same way as on the owner's lists.

## 2026-10-20: insert a leg, edit an untracked leg, `metro`

Additive. Spec: `docs/superpowers/specs/2026-10-20-untracked-legs-and-tracked-train-states-design.md` §11.

- **Insert before.** `POST /Journeys/{id}/legs?before={legId}` adds the
  leg (any mode) in front of that leg; it and every later leg move one
  place down. Without `before`, the leg is appended as before. An unknown
  `before` (not a leg of this journey) is 404 and adds nothing; any other
  query key is a 400. Leg numbers everywhere (the journey's own list, push
  copy's "leg 2 of 3") follow the new order.
- **Edit an untracked leg.** `PUT /Journeys/{id}/legs/{legId}` with the
  untracked fields (`transitMode`, `plannedDeparture`, `plannedArrival`,
  optional `originName`, `destinationName`, `lineName`; no `mode`)
  replaces them in place: same id, same place. 204; 404 for no such leg or
  not the caller's; 400 for a train leg or invalid fields.
- **`metro`** is a new `transitMode` (Tyne and Wear Metro and similar),
  which the planner's fixed links use.
- **Web planner.** "Track this journey" now sends each Tube, walk, metro,
  bus or ferry transfer as an untracked leg between its train legs.
- **For ds-mcp.** Nothing to change. A planned route's transfers can be
  sent the same way, as `kind: "untracked"` itinerary legs.

## 2026-10-20: hand-entered train legs are checked against the timetable

A train leg typed by hand is refused with `422` when its train can't
serve it. Checked: each `POST /Journeys/itinerary` train leg with `originCrs` or
`destinationCrs`; a `knownTrain` leg's `originCrs`/`destinationCrs` on
`POST /Journeys` and `POST /Journeys/{id}/legs`; and the leg's own origin
and destination on `POST /Journeys/{id}/legs/{legId}/train`.

- **Rules.** The train must stop at the origin and later at the
  destination on `serviceDate`. A passing point is not a stop. Boarding
  must be allowed at the origin and getting off at the destination. A
  request stop allows both. An absent `originCrs` or `destinationCrs`
  means the train's own end, which always passes.
- **Codes** (`error` for a delegated client; the web app gets the
  `message` as plain text): `train_does_not_call_at_origin`,
  `train_does_not_call_at_destination`, `destination_before_origin`,
  `boarding_not_allowed` (set-down-only stop or terminus) and
  `alighting_not_allowed` (pick-up-only stop, such as a sleeper's
  northbound Watford, Crewe and Preston). `message` names the train, the
  station and the date. On an itinerary with more than one leg it starts
  `Leg N: ` (1-based, untracked legs counted). Nothing is saved, and the `Idempotency-Key` stays
  unused.
- **Not in the timetable yet.** A UID with no schedule for that date (a
  late STP or VSTP service, a date not published yet) is accepted
  unchecked, as before. Saved legs are never re-checked.
- **For ds-mcp.** Handle `422` on `POST /Journeys/itinerary`: show
  `message` and don't retry the same legs. Legs taken as-is from
  `/Trips/plan` always pass. Full table:
  [connected-apps.md](connected-apps.md#itinerary-errors).

## 2026-10-20: untracked journey legs, `trackingPhase`

Additive; no existing request or field changes meaning. Spec:
`docs/superpowers/specs/2026-10-20-untracked-legs-and-tracked-train-states-design.md`.

- **Untracked legs.** A journey leg for transport we have no data for
  (Tube, bus, walk, ferry). `POST /Journeys` (`leg`) and `POST
  /Journeys/{id}/legs` take `"mode": "untracked"` with `transitMode`
  (`tube`, `bus`, `tram`, `metro`, `rail`, `walk`, `ferry`, `taxi`,
  `cycle`, `other`), optional `lineName` (60 characters), `originName` and
  `destinationName` (100 each, free text), and required
  `plannedDeparture`/`plannedArrival` (RFC3339; arrival not before
  departure, at most 24 hours later; departure at most 28 days ahead and 7
  days back). `trackingId` is `null`. No tracked-train cap applies.
- **`POST /Journeys/itinerary`.** A leg may be `{"kind": "untracked",
  "transitMode": ..., "plannedDeparture": ..., "plannedArrival": ...}`
  (the same optional fields), with no `trainUid`/`serviceDate`/CRS codes.
  A leg with no `kind` is a train leg, as before. An itinerary still needs
  at least one train leg (400 `invalid_itinerary` otherwise), so the
  top-level `trackingId` stays a number: it is now the first TRAIN leg's.
  Each `legs[]` entry gains `kind`; its `trackingId` is `null` for an
  untracked leg. A train-only body hashes for `Idempotency-Key` exactly as
  before. Delegated clients may send untracked legs; they count toward the
  20-leg cap and the daily save limit like any leg.
- **Reading legs.** Every leg of `GET /Journeys/{id}` (and the share-link
  route) gains `kind` (`train` or `untracked`), `transitMode`, `lineName`,
  `plannedDeparture`, `plannedArrival` and `untrackedStatus` (`planned`,
  `inProgress`, `done`, from the clock alone), all `null` on a train leg.
  An untracked leg's `originName`/`destinationName` are its place names,
  its `originCrs`/`destinationCrs`, `trackedTrainState` and `legSkip`
  always `null`. **Read `kind` before treating `trackedTrainState: null` as
  "needs a train picked".** `GET /Journeys/mine` rows gain the same fields
  for their current leg; a finished untracked leg is never the current
  leg.
- **Refused on an untracked leg.** `GET .../legs/{legId}/candidates` and
  `POST .../legs/{legId}/train`: 400 "This leg isn't a train leg, so it has
  no train to pick."
- **Templates.** Saving a journey as a template copies its train legs only;
  one with no train legs is a 400.
- **`trackingPhase`, `firstReportExpectedAt`.** On `GET /Train/{id}`, `GET
  /Train/mine` rows, `GET /Train/by-uid/{uid}/{date}`, every
  `trackedTrainState` of `GET /Journeys/{id}`, and `GET /Journeys/mine`
  rows (`null` for an open or untracked current leg). Values:
  `timetableOnly` (bus or ferry), `live` (Network Rail reported a
  movement, cancellation or arrival), `noTimetable` (no timetable for the
  train and no report: it can't be tracked), `planned` (timetabled, first
  report not due yet), `awaitingReport` (due; the old waiting states).
  `firstReportExpectedAt` is 45 minutes before the train's timetabled
  departure from its own origin until TRUST activates it, then that
  departure; `null` once live or when unknown. Both are `null` if the
  lookup fails. `resolutionStatus` is unchanged.
- **For ds-mcp.** Nothing has to change. To show a saved train as planned
  rather than waiting, read `trackingPhase`. To save a door-to-door plan,
  send its Tube or walk hops as untracked legs.

## 2026-10-20: whole-journey names in journey lists

Additive; no existing field changes meaning. A journey is named from its
first leg's origin to its LAST leg's destination, on its first leg's date
(`docs/style-guide.md`, "Journey names"). The list payloads only carried
one leg's ends, so a planned multi-leg journey read as ending at its
first change.

- **`GET /Journeys/mine`.** Each row gains `firstOriginCrs`,
  `firstOriginName`, `lastDestinationCrs`, `lastDestinationName` (names
  `null` when no station row resolves), `firstServiceDate`
  (`YYYY-MM-DD`) and `legCount`. `originCrs`, `destinationCrs`,
  `serviceDate` and the rest still describe the current leg, as before.
- **`GET /groups/{id}/journeys` and `GET /groups/shared-journeys`.**
  Each row gains `firstOriginCrs`, `firstOriginName`,
  `lastDestinationCrs` and `lastDestinationName`, from the journey's legs.
  The `pin*` fields are still the first leg's train pin, empty until that
  leg has a train.
- **Push notifications** (no API change): a multi-leg delay or
  cancellation names an unnamed journey "your journey to <last
  destination>", numbers the leg by its position (no gaps after a deleted
  leg), and uses station names instead of codes when both ends resolve.
- **For ds-mcp.** Nothing breaks. To name a journey the way the site does,
  use `customName`, else `firstOriginName` (or `firstOriginCrs`) to
  `lastDestinationName` (or `lastDestinationCrs`) and `firstServiceDate`.

## 2026-10-20: `journeyStops[].passingPoint`

Additive. Every `journeyStops` entry (train detail, tracked trains,
journey legs) now carries `passingPoint: boolean`: `true` where the
schedule books no stop, only a pass (`workingPass`) or no time at all.
It comes from the schedule and never changes with live data.

- **Fix.** A TRUST movement at a passing point used to fill its
  `scheduledArrival`/`scheduledDeparture` from TRUST's planned time, so
  once the train had gone by the location looked like a booked call
  (and could get `stopStatus: Skipped`). Those now stay `null` at a
  passing point and `stopStatus` stays `Unknown`. `actualArrival`,
  `actualDeparture`, `delayMinutes` and `lastEventType: PASS` are still
  set there: they are the train's progress.
- **For ds-mcp.** To list a train's stops, drop entries with
  `passingPoint: true`. Keep them only for a working-timetable or
  position view.

## 2026-10-20: `/Trips/plan` searches both service dates (`acrossMidnight`)

Additive; a request without the new parameter is unchanged.

- **`acrossMidnight=true`**, only with `dayOffset=1`. The route also
  searches `date + 1`'s trains from the same clock time and merges the two
  plans, so a time just after midnight sees the late trains of `date` and
  the first trains of `date + 1`. Example: `date=<Friday>&arriveBy=00:30&
  dayOffset=1&acrossMidnight=true`.
  - The ordering rules are unchanged. `fastest` is the one best journey:
    the latest departure for arrive-by, the earliest arrival for
    depart-after. `options` is one journey per change count, each better
    than the ones with fewer changes.
  - Identical journeys are kept once.
- **Times.** Every time in the body is on `date`'s clock, so `date + 1`'s
  trains show `dayOffset: 1`. Each train leg still names its own
  `serviceDate`, with day offsets relative to it.
- **New top-level `serviceDates`.** The dates searched: `[date]`, or
  `[date, date + 1]`. It is always present.
- **400s.** `acrossMidnight=true` without `dayOffset=1` (`acrossMidnight
  needs dayOffset=1 ...`), and any value other than `true` or `false`.
- **Other fields.** `live` sums both dates' counts and is `applied` when
  either date's live data applied. `provisional` follows the later date.
- **For ds-mcp.** Nothing to change. To plan "arrive by 00:30 on Saturday",
  send `date=<Friday>&arriveBy=00:30&dayOffset=1&acrossMidnight=true`.

## 2026-10-20: incident state from the validity windows

Spec: `docs/superpowers/specs/2026-10-20-incident-validity-state-design.md`.
New fields and a new filter value are additive; `state=active` (and
`cleared=false`) now returns fewer rows.

- **`state` on every incident.** `GET /public/incidents` rows and `GET
  /public/incidents/{id}` gain `state`: `active`, `upcoming`, `ended` or
  `cleared`. First match wins: `cleared` when RDM cleared it; `ended` when
  the feed stopped listing it (`sourceRemovedAt`); then by the incident's
  own `validityPeriods`: `active` while one covers now (or there are none),
  `upcoming` while none has started yet (or now is between two), `ended`
  once every one has finished. Until now "active" only meant "not cleared
  and still listed", so planned work next week read as active.
- **`startsAt`** (RFC3339 or `null`): when the next window starts, for
  `upcoming`. **`validityEndedAt`** (RFC3339 or `null`): when the last
  window finished, once every one has; `sourceRemovedAt` still says when a
  removed one was last listed.
- **`state=upcoming`** is a new filter value. `state=active` and the
  legacy `cleared=false` now exclude upcoming incidents and listed ones
  whose windows have all finished; `state=ended` now includes the latter.
  `total` counts the same rows as the filter.
- **Unchanged.** `isCleared`, `sourceRemovedAt`, `validityPeriods` and
  `isNow` (which means "open-ended", not "covers now"). The line status
  routes were already gated on the same windows.
- **For ds-mcp.** Prefer `state` over deriving one from `isCleared` and
  `sourceRemovedAt`; a client that ignores it keeps working.

## 2026-10-19: `/Trips/plan` overnight times (`dayOffset`)

Additive; no existing request or field changes meaning. Spec:
`docs/superpowers/specs/2026-10-19-trips-plan-arrive-by-design.md`.

- **`dayOffset=0|1`.** `1` puts `departAfter` or `arriveBy` on the
  morning after `date`, still searching `date`'s trains. "Arrive by 00:30
  on Saturday" is `date=<Friday>&arriveBy=00:30&dayOffset=1`, which finds
  Friday's late trains. Absent or empty is `0`. These are 400s: any other
  value (`dayOffset must be 0 or 1, not '2'`), and `dayOffset` without
  `departAfter` or `arriveBy`.
- **Top-level `departAfter`.** A new top-level key, `{time, dayOffset}`:
  the effective start of a depart-after search (`00:00:00` when none was
  sent), `null` for arrive-by. The top-level `arriveBy` already had this
  shape and now carries the offset.
- **Unchanged, for reference.** Arrive-by itself dates from 2026-09-29.
  `fastest` returns the latest departure that arrives in time. `options`
  lists fewest changes first, each departing strictly later.
  `departAfter` with `arriveBy` is a 400.
- **For ds-mcp.** Nothing to change. A `plan_journey` with an arrival time
  after midnight can now be sent as the previous `date` with
  `dayOffset=1` instead of going to the local planner.

## 2026-10-15: delegated access follow-ups

- **`createdVia` is owner-only.** `GET /Journeys/{id}` includes it only
  for the journey's owner; the public `GET /Journeys/shared/{token}` and a
  group member's view no longer carry the field at all. `GET
  /Journeys/mine` (always the caller's own) is unchanged.
- **Leg limit.** `POST /Journeys/itinerary` takes 1 to 20 legs from every
  caller, a delegated client included (it was 8 for a delegated client).
- **Retention.** Revoked delegated grants are kept 365 days after
  revocation (was 90), configurable with
  `DELEGATED_REVOKED_GRANT_RETENTION_DAYS` (`api.delegated.revokedGrantRetentionDays`).
  No API shape changes.

## 2026-10-15: delegated access (connected apps), Phase 1

Off by default: nothing below exists for a delegated client until the chart
lists it in `api.delegated.clients`. Spec:
`docs/superpowers/specs/2026-10-14-ds-mcp-delegated-access-design.md`;
operator doc: `docs/connected-apps.md`.

**For ds-mcp (the delegated client).** Send a `distant-signal-api` token
(`iss=https://sso.example.com/application/o/distant-signal-api/`,
`aud=distant-signal-api`, from RFC 8693 token exchange) as
`Authorization: Bearer` to the **delegated listener**,
`http://<release>-api-delegated.<namespace>.svc:8082`. The same token on the
public port is `401 invalid_token`. Never send a cookie with it (`400
ambiguous_credentials`). Routes, each needing its scope in the token, in the
user's grant and in the client's `maxScopes`:

| Route | Scope | Notes |
|---|---|---|
| `GET /Journeys/mine` | `journeys:read` | Unchanged shape, plus `createdVia` per row |
| `GET /Journeys/{id}` | `journeys:read` | Own journeys only (a group-shared one is `404`); `shareLink` always `null` |
| `POST /Journeys/itinerary` | `journeys:write` | Body below. `Idempotency-Key` header required (1 to 200 visible ASCII characters) |
| `DELETE /Journeys/{id}` | `journeys:delete` | Only journeys this client saved (`createdVia` = client name) and not shared: else `404 not_found` or `409 journey_shared`. `204` on success |

Every other route refuses a delegated token with `403 insufficient_scope`.
Errors are JSON `{error, message}` with stable codes: `400
ambiguous_credentials | idempotency_key_required | invalid_itinerary`, `401
invalid_token` (bad, expired, or issued before the grant or a "log out other
sessions"; exchange again once), `403 delegation_not_granted` (no active
grant, or no DS account: send the user to
`https://<ds>/account/connected-apps/ds-mcp`), `403 insufficient_scope`
(with `WWW-Authenticate: Bearer error="insufficient_scope",
scope="..."`), `404 not_found`, `409 idempotency_conflict | journey_shared`,
`429 rate_limited | daily_limit` (with `Retry-After`), and the existing
`503 service_unavailable`. Limits: per user 60 reads, 10 saves and 5 deletes
a minute (bursts 20, 5, 3), 20 times that per client, and 50 saves and 20
deletes per rolling 24 hours.

`POST /delegated-grants/revoke {"sub": "..."}`, with the client's existing
internal-OAuth token (group `srv-ds-mcp`), revokes that user's grant for
that client only. Always `204` for a recognised service; `401` without a
valid token, `403` for a token in no client's `serviceGroup`. Either port.

**`POST /Journeys/itinerary`** (also for the web app, with the cookie; the
key is optional there and errors are plain text):

```json
{"customName": "optional", "legs": [
  {"trainUid": "C12345", "serviceDate": "2026-10-20", "originCrs": "CRE", "destinationCrs": "PRE"}]}
```

1 to 8 legs for a delegated client (20 with a cookie); `originCrs` and
`destinationCrs` optional; unknown fields refused. One transaction. The
response is `POST /Journeys`' shape plus the legs: `{journeyId, legId,
trackingId, resolutionStatus: null, legs: [{legId, trackingId}], createdVia}`
(`legId`/`trackingId` are the first leg's). A repeat with the same key and
body returns the first response; keys are kept 24 hours per user.

**Additive for everyone.** `GET /Journeys/mine` rows and `GET
/Journeys/{id}` (and the share-link route) gain `createdVia`: `"web"` or the
client's name. `POST /public/admin/users/revoke-sessions` gains
`grantsRevoked`. The account export gains `connectedApps`,
`connectedAppConfirmations`, `connectedAppDeletions` and `journeySaveKeys`.
New cookie routes under `/public/account/`: `connected-apps` (GET),
`connected-apps-notice` (GET), `connected-apps/{client}/consent` (GET) and
`connected-apps/{client}` (POST, DELETE).

## 2026-10-14: `GET /public/chatbot/access` removed

Removal. The embedded chatbot (`/chat`) is open to every logged-in user,
so the access check it answered (`200 {"allowed": true, "access": ...}`,
`401` with no session, `403 {"error": "chatbot_not_available"}` outside
the SSO group) has nothing left to say beyond "is there a session". The
route is gone and now answers `404`; use `GET /public/auth/session`
(`authenticated`) instead. Its only caller was DS's own frontend. The
`CHATBOT_ACCESS` and `CHATBOT_ACCESS_GROUP` settings went with it.

## 2026-10-14: incident search text and total

Additive, on `GET /public/incidents`.

**`q`.** Optional free text, matched against each incident's summary and
description. Every word must match, each as a prefix ("sig fail wok"
finds "Signalling failure at Woking"), with English stemming; case and
punctuation don't matter, and only the first 8 words count. Blank (or
punctuation only, or only stop words such as "the") is no filter. Over
200 characters is a `400`. It combines with every other filter, and the
order stays newest `firstSeenAt` first.

**`total`.** The response gains `total`: how many incidents match the
filters in all, across every page. It is on the first page only and
`null` on a page fetched with `after`.

## 2026-10-14: transit rail links

Additive. New: `GET /public/transit/rail-links?crs=MAN` (3600 s):
`{"links": [{network, networkName, stopId, stopName, kind, note}]}`, the
tram stops of every served network linked to that National Rail station
(`kind` `interchange` or `nearby`), by network then stop name. `crs` is
three letters, either case; anything else is a `400`. Unlike the other
transit routes this is never a `404`: with no network served, or no link,
it is `{"links": []}`.

A stop's `railLinks` entries gain `stationName`, the National Rail
station's name, or `null` when the station list doesn't have the CRS.

## 2026-10-14: transit disruptions and line status

Additive, on the `/public/transit` routes below, and as dark as they are
(nothing is served for a network not listed in `API_TRANSIT_NETWORKS`).
Statuses come from the network's published disruptions (for Metrolink,
TfGM's SIRI-SX situations in the Bus Open Data Service), never from the
timetable.

**`status`.** Each line in `GET /public/transit/{network}`'s `lines`, and
`GET /public/transit/{network}/lines/{line}`, carry `status`: `{state,
asOf, statuses: [{severity, description, reason, situationId}], upcoming:
[{from, to, summary, situationId}]}`. The network also carries `status:
{state, asOf}`. `state` is:

- `current`: the disruptions were read under 30 minutes ago. `statuses`
  is worst first, and the first is the line's headline. A line with
  nothing published reads severity 27, "No Reported Disruption" (not
  "Good Service": nothing is known about the service itself);
  `Information` statuses follow it and never replace it.
- `unavailable`: the disruptions are older than 30 minutes (`asOf` says
  when they were read). `statuses` and `upcoming` are empty.
- `none`: the network has no disruptions feed. Show no status.

`severity` is the same number as `statusSeverity` elsewhere in this API
(Suspended 2, Part Suspended 3, Severe Delays 6, Reduced Service 7, Minor
Delays 9, Information 26, No Reported Disruption 27). A transit line's
status is not served by `/Line/{ids}/Status` or
`/Line/Mode/{modes}/Status`.

**Situations.** New: `GET /public/transit/{network}/situations` (60 s):
`{state, asOf, current: [...], upcoming: [...]}`, each situation `{id,
summary, description, infoUrl, planned, reason, scope, lines, stops,
advice, validity: [{start, end}], starts}`. `scope` is `line`, `stop` or
`network`; `lines` are public line IDs; `stops` station IDs; `starts` is
an upcoming situation's next start (within 7 days). `description` is plain
text as published: render it as text, never as HTML. `current` is ordered
by validity start, `upcoming` by `starts`. Both are empty unless `state`
is `current`.

A line's response adds `situations` (the same shape): the current and
upcoming situations that change its status or name one of its stops. A
stop's response adds `notices`: the current situations naming it (a lift
out of service, the stop closed). The line and stop routes' cache drops
from 300 s to 60 s.

## 2026-10-14: transit networks (Manchester Metrolink), scheduled only

New endpoints, additive only, under `/public/transit`, for transit networks
that are neither National Rail nor TfL (Manchester Metrolink first).
Unauthenticated, read-only, the same body for every caller.

**Dark until enabled.** A network is served only once the operator lists
it (`API_TRANSIT_NETWORKS`). Until then every route for it answers `404`
and `GET /public/transit/networks` returns `{"networks": []}`. Metrolink
is not listed by default.

**Scheduled, never live.** Boards and timetables come from the published
timetable. Their bodies carry `"realtime": false` and `"kind":
"scheduled"`, and no row has an expected time, delay, cancellation or
status. A scheduled tram is not one known to be running.

Path segments: `{network}` and `{line}` are local IDs (`metrolink`,
`blue`); `{stop}` is a station's NaPTAN code (`9400ZZMAPIC`). Bodies give a
line's public ID, `<network>:<line>` (`metrolink:blue`); that form in a
path is a `404`.

| Route | Returns | Cache |
| --- | --- | --- |
| `GET /public/transit/networks` | `{"networks": [{id, name, mode, attribution, feedVersion, horizonFrom, horizonTo, timetableAsOf, situationsAsOf}]}` | 300 s |
| `GET /public/transit/{network}` | the network as above, plus `lines: [{id, lineId, name, colour}]` | 60 s |
| `GET /public/transit/{network}/lines/{line}` | `{id, lineId, name, colour, directions: [{direction, headsign, stations: [{id, name}]}]}`; `direction` is `outbound` or `inbound` | 300 s |
| `GET /public/transit/{network}/lines/{line}/timetable` | `{date, direction, stations: [{id, name}], trips: [{tripId, headsign, times}], outsideHorizon, realtime, kind}`; `times` has one `HH:MM` or `null` per station | 300 s |
| `GET /public/transit/{network}/stops` | `{"stops": [{id, name, lat, lon, lines, railLinks}]}`; `lines` are public line IDs; `railLinks: [{crs, tiploc, kind, note}]`, `kind` `interchange` or `nearby` | 3600 s |
| `GET /public/transit/{network}/stops/{stop}` | a stop as above, plus `platforms: [{id, indicator}]` | 300 s |
| `GET /public/transit/{network}/stops/{stop}/departures` | `{date, departures, nextCursor, outsideHorizon, realtime, kind}` | 60 s |

Timetable parameters: `date` (`YYYY-MM-DD`, default today), `direction`
(default `outbound`), `from` and `to` (`HH:MM`, default the three hours
from the start of the last hour). A bad value is a `400`.

Departures parameters: `date` (default today), `after` (`HH:MM`, default
now today, else midnight), `limit` (default 20, at most 100), `cursor`
(a previous page's `nextCursor`). Each departure: `scheduledDeparture`
(RFC 3339 UK time), `tripId`, `line` (`{id, lineId, name, colour}`, or
`null` for a replacement bus), `destination`, `platformId`, `platform`
(the platform's indicator, such as "To Ashton", or `null`),
`replacementBus`. A departure after midnight from the previous day's
timetable is listed on the day it departs. A date outside the stored
timetable (about 60 days) gives no departures and `"outsideHorizon":
true`, not "no service".

**Attribution.** `attribution` is `{licence, text}`. For Metrolink:
"Contains public sector information licensed under the Open Government
Licence v3.0. Timetables and disruptions: Bus Open Data Service
(Department for Transport). Stops: NaPTAN (Department for Transport)."
Show it wherever the data is shown.

## 2026-10-12: recently cleared incidents

New endpoint, additive only: `GET /public/incidents/recently-cleared`.
Unauthenticated; the same body for every caller.

It lists National Rail incidents that the National Rail Knowledgebase has
cleared but still lists, cleared since 02:00 UK time today, newest clear
first. These are for information only: a cleared incident never affects a
line's status. The feed purges cleared incidents nightly at about 23:00
UTC, so the list is usually empty overnight.

Query parameters (at most one):

| Parameter | Meaning |
| --- | --- |
| `line` | A catalogue line ID. Incidents whose matched lines include it. An unknown, TfL or custom line ID is a `400` (`unknown line`). |
| `station` | A 3-letter station code (any case). Incidents matched to any catalogue line that calls there, as `GET /StopPoint/{crs}/Disruption` places live disruptions. Anything else is a `400`. |
| neither | Every recently cleared incident. |

Both at once is a `400` (`use either line or station, not both`); so is
any other parameter.

Response: `{"results": [item, ...]}`, each item:

| Field | Type | Meaning |
| --- | --- | --- |
| `incidentId` | string | As in `GET /public/incidents/{incidentId}`. |
| `summary` | string | The clearing summary as published, often `CLEARED: ...`. |
| `description` | string | The clearing text as published (HTML, usually "... has now ended"). |
| `operators` | string[] | ATOC codes. |
| `affectedLines` | `{id, name}[]` | The catalogue lines it was matched to. |
| `clearedAt` | RFC 3339 | When DS first saw it cleared (the first history row of its current cleared run; a reopen starts a new one). |
| `lastListedAt` | RFC 3339 | When the feed last listed it. |
| `expectedUntil` | RFC 3339 or `null` | The end time the last uncleared text stated ("Disruption is expected until 22:30"), as an instant. Show it only while it is still in the future: then the incident cleared early. |
| `expectedUntilEndOfDay` | boolean | The last uncleared text, published the same rail day, said "expected until the end of the day" (or "of service"). |

The stated end is read from the text with a pattern over the
Knowledgebase's own wording, not the AI summary. An end on a later day
("until 04:00 on Tuesday 8 September") is not reported.

Example: `{"results": [{"incidentId": "0071A58BD9B04B06B365FFBE1E02CD94",
"summary": "CLEARED: Residual disruption between Brockenhurst and
Bournemouth", "description": "<p>Disruption ... has now ended.</p>",
"operators": ["SW"], "affectedLines": [{"id": "swr-south-west-main",
"name": "South West Main Line"}], "clearedAt": "2026-10-02T21:26:00+00:00",
"lastListedAt": "2026-10-02T22:55:12+00:00", "expectedUntil":
"2026-10-02T21:30:00+00:00", "expectedUntilEndOfDay": false}]}`

## 2026-10-12: the internal `/private/*` routes are removed (ingest release B)

No public route changes. The internal ingest and internal-read routes
under `/private/*` are deleted: every `/private/...` path now answers the
ordinary `404` of an unknown route. They were never part of the public
API: only DS's own producers called them, with an internal service
token, and since release A (2026-10-10) every producer writes Postgres or
a Redis stream directly and reads Postgres directly
(docs/ingest-phase5-runbook.md).

Removed: `/private/station-samples`, `/full-coverage-stats`,
`/full-coverage-window-stats`, `/station-full-coverage-samples`,
`/tfl-line-status`, `/incidents`, `/stations`, `/tocs`,
`/schedule-calling-points-full`, `/schedule-destination-departures`,
`/schedule-network-departures`, `/schedule-line-population`,
`/schedule-services`, `/schedule-reference-publishes`,
`/schedule-feed-ingests`, `/corpus-locations`, `/fixed-links`,
`/tiploc-crs`, `/tiploc-locations`, `/stanox-crs` (the `/private` one;
`/public/stanox-crs` stays), `/trust-event-backlog`, `/train-reasons`,
`/train-events`, `/train-forward-signals`, `/tracked-trains` and
`/sample-stations`.

DS-MCP is unaffected: its `srv-ds-mcp` bearer token still buys its own
rate-limit budget on the public routes.

## 2026-10-12: "station code" and "login" in API error text

No shape changes or status code changes. Error bodies the API writes
use the site's terms (docs/style-guide.md, "Terminology"):

- Station code validation errors say "station code" instead of "CRS
  code": "Station codes are three letters, like WOK or EUS." (pins,
  track-by-UID, tickets, journeys, journey templates); "{field} must be
  a 3-letter station code" (`/public/trains/search`, `callingAt` on
  departures); "'XYZ' is not a valid 3-letter station code" (custom
  lines); "use a three-letter station code" (line timetable `from`/`to`);
  "'XYZ' is not a recognised station code" (trip planning, including
  `via:` errors).
- The plain-text error bodies of `/public/auth/login` and
  `/public/auth/callback` say "login failed", "login was not completed"
  and "login temporarily unavailable" instead of "sign-in ...".

A client matching on the old wording ("CRS code", "sign-in") must
match the new text.

## 2026-10-10: no em dashes in API-written text

No shape changes. Text the API and aggregator write themselves no longer
uses an em dash or a "--":

- Validation errors (400/409 bodies) are two sentences: "That departure
  is too far ahead. Trains can be tracked up to 28 days before they run."
  instead of "... too far ahead — trains can ...". Likewise the station
  code, departure age, custom and group name length, group full, train
  identifier, template leg and track-by-UID messages, and the window
  search error ("... to search a window, or pick a specific known
  departure instead.").
- The Delay Repay `disclaimer` (estimate) and top-level `disclaimer`
  (route) say "Distant Signal never submits a claim on your behalf." as
  their own sentence, in place of "-- this app never submits ...".
- A line-status `reason` with a high-confidence "resolved" extraction
  ends `(reported resolved, showing residual impact)` instead of
  `(reported resolved — showing residual impact)`.

Third-party text (National Rail incident summaries and descriptions,
TfL reasons) is passed through unchanged. Line-status history already
stored keeps the old wording.

## 2026-10-09: plainer line-status `reason` text

No shape changes. The aggregator's free-text `reason` on line statuses
(`/public/status` and the line endpoints) reads differently:

- The `(most cited: X)` suffix on sample-inferred reasons is now a
  sentence, `Main cause: X.`
- The `(shared trunk — also affects other lines)` suffix is now `Also
  affects other lines on this route.`
- An extraction escalation no longer appends `reported more severe than
  automatically classified: …`. The severity still rises; only the text
  is gone.

Line-status history already stored keeps the old wording.

## 2026-10-09: `identity` (the train's headcode) on train search rows

Additive only: one new key on every row. Nothing else changes.

| Field | Type | Meaning |
| --- | --- | --- |
| `identity` | string or `null` | The CIF Train Identity, i.e. the timetabled headcode (`BS` record, columns 33-36), e.g. `"1S00"`. |

- Where: each `results[]` row of `GET /public/trains/search`, and each
  candidate of `GET /Journeys/{journeyId}/legs/{legId}/candidates` (the
  same row renderer).
- Always present. `null` when the schedule's Train Identity is blank, or
  for a row published before DS stored it (filled at that service date's
  next publish). It is never omitted.
- It is the timetabled identity of the schedule that won for the service
  date. A live train can run under a different headcode, so do not use it
  to match TRUST/TD reports; use `uid` and the service date.
- Example: `{"uid": "C40001", "scheduled": "08:22", ..., "operator": "GW",
  "identity": "1A23", ...}`.

A client should treat a missing `identity` (an older DS) as `null`.

## 2026-10-08: the same tracking limits for every leg type

The 28-day horizon and the cap of 100 upcoming tracked trains used to
apply only to pins and track-by-uid. They now apply to every way of
tracking. No request or response shape changes; the new refusals are
`400` (`text/plain`) with the pins' own wording.

- Horizon (a `serviceDate` after today+28, London):
  `That departure is too far ahead — trains can be tracked up to 28 days
  before they run.` Now checked for `knownTrain` and `window` legs on
  `POST /Journeys` and `POST /Journeys/{id}/legs`, the picked train on
  `POST /Journeys/{id}/legs/{legId}/train`, and the date on
  `POST /JourneyTemplates/{id}/materialize`. `POST
  /Train/by-uid/{uid}/{date}/track` now uses this wording too (it said
  "That train is too far ahead").
- Cap (100 or more subscriptions dated today or later):
  `You're already tracking 100 upcoming trains, which is the maximum.
  Remove some to make room.` Now checked on the same routes. A
  `knownTrain` leg or a train pick for a train the user already tracks
  reuses that subscription and is still allowed at the cap. A `window`
  leg (and a template run, whose legs are window legs) is checked even
  though it holds no subscription until its train is picked.
- Only creation is checked. Existing journeys, legs and subscriptions
  past either limit are untouched, and the notifier's scheduled template
  runs and auto-commits are not checked.
- Group shares are unaffected: sharing links an existing subscription or
  journey and creates neither.

## 2026-10-08: `provisional` for far-ahead service dates

Additive only: two new top-level keys on three responses, and one on
`GET /public/trains/search/dates`. Nothing is filtered or changed.

### The rule

A service date is **provisional** when it is more than N days after
today (London): `serviceDate > today + N`, i.e. `serviceDate >=
provisionalFrom` where `provisionalFrom = today + N + 1`. N is the
deployment setting `SCHEDULE_PROVISIONAL_AFTER_DAYS` (0-60, default 7, the
old publish horizon), so by default today..today+7 are firm and
today+8..today+28 are provisional.

Why: late STP overlays and cancellations (engineering works, replacement
buses) reach the CIF only a few weeks before the day, so a far date's
timetable can still change between daily deliveries. No per-row field in
the data says whether a date's short-term plan is complete
(`schedule_services.stp` says which record won, `P`/`O`/`N`, not whether
another is coming), so the rule is distance from today, applied once per
response.

### New keys

| Key | Type | Meaning |
| --- | --- | --- |
| `provisional` | boolean | `true` when the response's service date is `provisionalFrom` or later. |
| `provisionalFrom` | `"YYYY-MM-DD"` | The first provisional service date, so a client can mark dates without its own copy of N. Moves at London midnight. |

Both are top-level, once per response (every row, journey and leg in the
response shares its one service date):

- `GET /public/trains/search`: next to `results` and `nextCursor`, for the
  searched `date` (today when omitted). Rows are unchanged. Every page of
  one search carries the same values.
- `GET /Train/by-uid/{uid}/{date}`: next to the train's own fields, for
  `{date}`. Distinct from `delayProvisional`, which is about a delay
  forecast, not the timetable.
- `GET /Trips/plan`: next to `segments`/`journeys`, for `date`. Applies to
  every journey and leg in the plan; there is no per-journey or per-leg
  copy.
- `GET /public/trains/search/dates`: gains `provisionalFrom` only (it may be
  later than `to` when N is raised).

Example (today 2026-10-08, default N=7),
`GET /public/trains/search?station=PAD&date=2026-10-20`:
`{"results": [...], "nextCursor": null, "provisional": true,
"provisionalFrom": "2026-10-16"}`; the same search for `2026-10-15` has
`"provisional": false`.

A client should treat a missing `provisional` (an older DS) as `false`.
Errors (`400`/`404`, `text/plain`) are unchanged and carry neither key.

## 2026-10-08: `/public/trains/search` dates beyond 7 days, and the arrival at `stops_at`

Additive only: a request that worked before gets the same answer, plus
the new `stopsAt*` fields when it sets `stops_at`.

### `date`: any published date

- `date` is now accepted when it is within 7 days of today (as before) OR
  within the range of service dates DS holds timetable rows for. DS
  publishes today plus 28 days ahead (`SCHEDULE_FORWARD_PUBLISH_DAYS`) and
  keeps 8 days back, so in practice the range is today−8 to today+28. It
  follows the publish window and retention on its own. Querying a far date costs the same as
  querying today.
- A date outside both is a `400` (`text/plain`) naming both ranges:
  `date must be between 2026-09-30 and 2026-10-15: schedule data is
  published for 2026-09-30 to 2026-10-14`. With no rows at all, it is the
  text from before plus a suffix: `date must be within 7 days ago and 7
  days from today: no schedule data is published`.
- Unchanged: a date inside the range with no rows of its own (not yet
  published, or a gap) is still a `404`, `no CIF-derived schedule data has
  been published for YYYY-MM-DD`; a malformed date is still `400 date must
  be YYYY-MM-DD`. `GET /public/trains/resolve` keeps the plain ±7-day
  window.

### New: `GET /public/trains/search/dates`

`200 {"from": "2026-09-30", "to": "2026-10-15", "publishedFrom":
"2026-09-30", "publishedTo": "2026-10-14"}`. `from`/`to` (inclusive) bound
the `date`s the search accepts; `publishedFrom`/`publishedTo` bound the
dates with rows (`null` when there are none). Dates are London service
dates.

### New row fields with `stops_at`

Only when the request sets `stops_at`, each `results[]` row gains the
arrival at that station. Without `stops_at` the keys are absent.

| Field | Type | Meaning |
| --- | --- | --- |
| `stopsAtArrival` | `"HH:MM"` or `null` | Public (GBTT) arrival at `stops_at`. |
| `stopsAtArrivalDayOffset` | integer or `null` | Days after `date` (the service date) that `stopsAtArrival` falls on. |
| `stopsAtWorkingArrival` | `"HH:MM"` or `null` | Working-timetable arrival there: the time `arrival_from`/`arrival_to` compare. |
| `stopsAtWorkingArrivalDayOffset` | integer or `null` | Days after `date` for `stopsAtWorkingArrival`. |

- **Which call.** The call is the same one the `stops_at` filter matched:
  the EARLIEST call at `stops_at` that comes after `station` in the journey,
  allows alighting, and, when given, has its working arrival inside
  `arrival_from`/`arrival_to`. If `stops_at` is the train's terminus and no
  earlier call qualifies, it is the terminus (then the fields equal
  `publicDestinationArrival`/`destinationArrival` and their offset). So a
  train calling at `stops_at` twice reports the first call, unless an
  arrival bound excludes it, in which case it reports the call that
  satisfied the bound.
- **Day offsets** count from the service date, like `dayOffset`. A stop
  reached after midnight has `1`. An arrival before midnight at a stop left
  after midnight has the earlier day. A public time that rounds across
  midnight (23:59H working, 00:00 public) is on the next day.
- **Null.** A time and its offset are `null` together, when that call has
  no such time stored (a public time before the schedule's next publish).
- Example, `?station=PAD&stops_at=RDG&date=2026-10-20`:
  `{"uid": "C12345", "stationCrs": "PAD", "publicDeparture": "23:48",
  "dayOffset": 0, "destinationCrs": "BRI", "publicDestinationArrival":
  "01:32", "destinationArrivalDayOffset": 1, "stopsAtArrival": "00:15",
  "stopsAtArrivalDayOffset": 1, "stopsAtWorkingArrival": "00:14",
  "stopsAtWorkingArrivalDayOffset": 1, ...}`

## 2026-10-08: track trains four weeks ahead

The tracking horizon follows the timetable window below: a train can now
be tracked up to 28 days before it runs (was 7). No request or response
shape changes.

- `POST /Train/by-uid/{uid}/{date}/track`, `POST /Train/track` and a
  `pin`-mode leg on `POST /Journeys` accept a date up to today+28
  (London). Later dates are still `400`, now reading
  `... trains can be tracked up to 28 days before they run.` A pin's
  `scheduled_departure` may be up to 29 days after the request (the extra
  day covers a service running past midnight).
- A far pin is accepted as `resolutionStatus: "pending"` and normally
  schedule-matches the day before it runs, when that date's line
  timetable is published; nothing changes for the client in between.
- Notifications are unchanged: a far tracked train is notified only for
  real movement (delay, cancellation) and the same-day skip check.
- The per-user cap of 100 upcoming tracked trains is unchanged; with the
  longer window it covers more days ahead.
- Unchanged: `GET /public/trains/resolve` keeps its 7-day window (it
  resolves live departure-board rows, which never reach that far), and
  `GET /public/trains/search` keeps its own window (see its entry
  above).
- `SCHEDULE_FORWARD_PUBLISH_DAYS` now accepts 28-60 (was 7-60): it can no
  longer be set below the tracking horizon.

## 2026-10-08: timetable data four weeks ahead

DS now publishes its timetable products for today through today+28 (was
today+7). No request or response shape changes; dates that used to `404`
for lack of data now answer.

- `GET /Trips/plan`: a `date` up to today+28 now plans. Past that it is
  still `404`, `no CIF-derived schedule data has been published for
  YYYY-MM-DD yet`.
- `GET /Train/by-uid/{uid}/{date}`: a train's scheduled stops and its
  bus/ferry mode are available up to today+28.
- `GET /public/trains/search`: the rows exist up to today+28. The route
  itself accepted only dates within 7 days of today until the
  "any published date" change to `date` above; with it, its range
  (and `GET /public/trains/search/dates`'s `publishedTo`) reaches
  today+28 with nothing else to change.
- Tracking a train (`/Train/by-uid/{uid}/{date}/track`, pins) now
  reaches today+28 too: see "track trains four weeks ahead" above.
  `GET /public/trains/resolve` keeps its 7-day forward limit.
- A far date shows the timetable as planned at the latest daily
  delivery. Late changes (engineering-works replacements, cancellations)
  often reach the timetable only a few weeks ahead, so results for a
  date 2-4 weeks away can change between deliveries. (Since the
  `provisional` entry above, responses mark such dates.)
- The window is a deployment setting (`SCHEDULE_FORWARD_PUBLISH_DAYS`,
  28-60 since the tracking change above, default 28). Dates past today+7 appear after the first delivery
  following the deploy (deliveries land around 20:00 UTC).

## 2026-10-08: `GET /public/ready` and graceful shutdown

- New `GET /public/ready`, the readiness probe: `200 {"status":"ready"}`,
  or `503 {"status":"draining"}` while the pod is shutting down. Only with
  `API_READINESS_CHECKS_DB=true` (default false; meant for 2+ replicas) it
  also answers `503 {"status":"database_unreachable"}` when the database
  did not answer `SELECT 1` within 2 s (checked at most every 5 s).
  `Cache-Control: no-store`. `GET /public/health` is unchanged (liveness).
- On shutdown the api finishes in-flight requests (up to
  `API_SHUTDOWN_DRAIN_SECS`, default 20 s) instead of resetting them. A
  keep-alive connection is closed after its current response, so a client
  must reconnect for its next request, as on any closed connection.

## 2026-10-07: live status and origin names on the schedule lists

Additive only: every existing field is unchanged. Applies to each row of
`GET /public/trains/search` (`results[]`) and of
`GET /public/stations/{crs}/schedule-departures`.

### New fields on both

- `live`: the same compact object as `live` on
  `GET /public/lines/{id}/trains?view=summary`:
  `{"status", "delayMinutes", "delayProvisional", "cancelled",
  "lastReportedLocation"}`, for the row's train on its service date.
  `null` when the train has no live state (not activated by TRUST yet, or
  never looked up), which is common for later trains. Example:
  `"live": {"status": "en_route", "delayMinutes": 4, "delayProvisional":
  false, "cancelled": false, "lastReportedLocation": "Reading"}`.
- `originName`: the station name of `originCrs` (the schedule's true first
  calling point), or `null` when the code is `null` or has no station.

### New fields on `GET /public/trains/search` only

- `dayOffset`: days after the searched `date` (the service date) that the
  departure from `station` falls on: `1` for a train that started before
  midnight and calls at `station` after it. The same convention as
  `/schedule-departures`' existing `dayOffset`: it moves the departure's
  calendar day, never the service date, so `GET /Train/by-uid/{uid}/{date}`
  still takes the searched `date`. `0` otherwise.

### New fields on `GET /public/stations/{crs}/schedule-departures` only

- `originCrs`: the schedule's true origin CRS (the same meaning as on
  `/public/trains/search`), or `null` when it does not resolve to a
  station. That route's `dayOffset` already existed.
- With `?date=` (the entry below), `live`, `originCrs` and `originName`
  are looked up for the requested service date, like the rows themselves.

## 2026-10-07: `?date=` on station schedule departures

### New query parameter (`GET /public/stations/{crs}/schedule-departures`)

- `date` (optional, `YYYY-MM-DD`): serve that London service date's
  CIF-derived bucket instead of today's. Only today or yesterday is
  accepted; any other date, or a malformed one, is a `400`. Omitting it is
  unchanged (today).
- Every row in a response has the requested date as its CIF service date;
  `dayOffset` counts from it. So a row's `/Train/by-uid/{uid}/{date}` link
  uses the requested date, and its departure falls on `date + dayOffset`.
- Why: a service that left its origin last evening can call at a station
  after midnight. Its rows are in yesterday's bucket with `dayOffset >= 1`,
  and today's bucket cannot hold them. DS's `/track` picker asks for
  yesterday between London 00:00 and 02:00 and keeps those rows still due.
- An older server ignores the parameter and returns today's bucket.

## 2026-10-07: `/Trips/plan` waypoint groups (`waypoints=group:LON`), `GET /Trips/station-groups`

Design: `docs/superpowers/specs/2026-10-07-trips-plan-or-group-vias-design.md`,
"Waypoint groups". This closes `viaStop` with `LON` for DS-MCP: send it as
`waypoints=group:LON`. The entry below (OR vias) still applies; this one
replaces its "waypoints take single stations" 400.

### Changed parameter: `waypoints` entries may be OR choices

`waypoints=ALT[|ALT...][,ALT[|ALT...]...]`, the same syntax as `via`: commas
separate the waypoints (ordered, each one a stop), `|` the alternatives of
one waypoint, and an alternative is a CRS, a `tiploc:` code or `group:NAME`
(any case). `|` may be raw or `%7C`.

- **Semantics:** the journey must STOP at (call at, alight at, or walk
  into) ANY one station of each waypoint, in order. A train running
  through without calling does not count, as for a single waypoint.
- **Which member:** plain earliest arrival. The member a real train reaches
  first on the best journey wins (the latest-departing one for
  `arriveBy`), with no preference order among members. The member can
  differ per journey.
- **Dwell and changes:** no group-specific rule. Staying aboard the train
  that reached the member is no change (`continuesPreviousTrain: true` on
  the next segment). Otherwise the member's own minimum change time
  applies (5 minutes at a no-interchange sentinel), and `maxChanges`
  counts the whole journey.
- **Ends:** a choice that is the FIRST waypoint and includes the origin is
  satisfied at the origin, and a LAST one including the destination at
  the destination. Such a waypoint gets NO segment (see
  `waypointSatisfiedBy`). One holding both ends is satisfied at the
  origin. A member equal to an end anywhere else is a real stop (the
  journey must return to it). A single-station waypoint equal to an end
  is still a 400.
- **Avoid lists:** a member in `avoid`, `avoidStop` or `avoidChange` is
  dropped from the choice. It is a 400 only if no member is left.
- **Limits:** a choice is ONE waypoint against the cap (20) and in the
  `results=options` guard `(waypoints + 1) * (2 * vias + 1) * (maxChanges
  + 2)`. A choice has at most 24 stations, and the waypoints together at
  most 54, groups expanded and single stations counting 1. That allows 3
  `group:LON`, or 2 and 18 single stations. This budget is separate from
  the vias'.
- Single-station waypoints behave, and are answered, exactly as before.

### New and changed fields

- `segments[s].originCrs`/`destinationCrs`: a choice's label
  (`group:LON`, `KGX|EUS`) where a segment starts or ends at it. Each
  journey's legs show the actual station.
- `journeys[j].waypointSatisfiedBy` (ONLY when at least one waypoint is a
  choice): one entry per requested waypoint, in order:
  - `crs`: the waypoint as requested (its label);
  - `matchedCrs`: the station the journey stopped at (a CRS, or a
    `tiploc:` code);
  - `segment`: the index of the segment that ends there (the next one
    starts there). For `how: "origin"` it is 0; for `"destination"`, the
    last segment;
  - `how`: `call` (a train took the traveller there), `walk` (a transfer
    leg into it), `origin` or `destination` (an end of the trip satisfied
    it).
- `stationGroups` also lists the groups named in `waypoints`.

```json
"segments": [{"originCrs": "CBG", "destinationCrs": "group:LON", "...": "..."},
             {"originCrs": "group:LON", "destinationCrs": "BTN", "...": "..."}],
"journeys": [{"waypointSatisfiedBy": [
  {"crs": "group:LON", "matchedCrs": "KGX", "segment": 0, "how": "call"}
]}]
```

With `origin=KGX&waypoints=group:LON&destination=CBG` there is one segment
(KGX to CBG), and `waypointSatisfiedBy` is
`[{"crs": "group:LON", "matchedCrs": "KGX", "segment": 0, "how": "origin"}]`.

### New 400s

- `waypoints: 'X' stands for 25 stations, at most 24 allowed in one waypoint`
- `waypoints: the waypoints stand for 56 stations together, at most 54 allowed`
- `waypoints: 'group:XYZ' is not a known station group (known: group:LON)`
- `waypoints: 'KGX|' has an empty alternative`
- `waypoints: every station of 'KGX|EUS' is in an avoid list; a trip
  cannot stop at one and avoid them all`
- `waypoints: 'group:LON' and 'KGX' are next to each other and share 'KGX';
  one stop there would satisfy both, so name stations they do not share or
  put another waypoint between them`: two adjacent waypoints, at least one
  a choice, that share a station (after avoided members are dropped).
- An unknown station in a choice: `ORIGIN -> LABEL: 'ZZZ' is not a
  recognised station CRS code` (as for single waypoints).
- Removed: `waypoints: '...' is a choice of stations; waypoints take single
  stations ...`.

### New endpoint: `GET /Trips/station-groups`

Every group `group:NAME` accepts, for a picker. No parameters, no
authentication, `Cache-Control: public, max-age=3600` (the groups change
only with a deploy).

```json
{"groups": [{"group": "LON", "code": "group:LON", "name": "London Terminals",
  "members": [{"crs": "BFR", "name": "London Blackfriars"}, "..."]}]}
```

`code` is the entry to send. `members` are in a fixed order, and a
member's `name` may be `null`.

## 2026-10-07: `/Trips/plan` OR-choice vias and station groups (`group:LON`)

Design: `docs/superpowers/specs/2026-10-07-trips-plan-or-group-vias-design.md`.
This closes the last gap keeping DS-MCP's `plan_journey` on its local engine
for a `LON` group code in `via` or `avoid`/`avoidStop` (`dsTripPlanEligible`).
`viaStop` is closed by the entry above (waypoint groups).

### Changed parameter: `via` entries may be OR choices

`via=ALT[|ALT...][,ALT[|ALT...]...]`. Commas still separate the vias, which
are ordered and at most 3, and must ALL be passed. `|` separates the
alternatives of one via; ANY one of them satisfies it. An alternative is a
CRS, a `tiploc:` code or a named group `group:NAME` (any case). `|` may be
sent raw or as `%7C`.

- `via=group:LON`: through any of the eighteen London Terminals (BFR CST
  CHX CTK EUS FST KGX LST LBG MYB MOG OLD PAD STP VXH VIC WAT WAE).
- `via=KGX|EUS|STP`: through any of the three.
- `via=group:LON|CBG,PBO`: through a London terminal or Cambridge, then
  Peterborough.
- What counts as passing a member is what counts for a single via: a
  call, a timing-point pass, a change or a walk.
- **Limits:** at most 24 stations in one via, and 54 across all vias, with
  groups expanded. A choice counts as ONE via against the cap of 3 and in
  the `results=options` search-size guard.
- **Ends:** a member equal to the origin or the destination satisfies the
  via there. Every journey passes it, so for example `origin=KGX` with
  `via=group:LON` always holds. A single-station via equal to an end is
  still a 400.
- **With `avoid`:** avoided members are never used. The via is a 400 only
  when EVERY station of it is in `avoid`.
- Single-station vias behave exactly as before.

### Changed parameter: avoid lists take groups

`avoid`, `avoidStop` and `avoidChange` accept `group:NAME` entries, which
avoid (or don't stop at, or don't change at) every member. A group counts as
one entry against the cap of 8 per list. An avoid list already means "none
of these", so it needs no `|`: `|` there is a 400. An avoided member that is
the origin, the destination or a waypoint is a 400 naming the group.

### New and changed fields

- `stationGroups` (top level, always present): each group the request
  named, mapped to its members, e.g. `{"LON": ["BFR", "CST", ...]}`.
  It is `{}` when no group was named.
- `via`: each via's label as applied, e.g. `["group:LON", "KGX|EUS", "PBO"]`.
- `avoid`/`avoidStop`/`avoidChange`: as applied, so with groups expanded
  into their member CRS codes.
- `journeys[j].viaSatisfiedBy[k].matchedCrs`: the station that satisfied
  via `k`, which for a choice is the member the journey passed. `crs` stays
  the via as requested (its label).

```json
"via": ["group:LON"],
"stationGroups": {"LON": ["BFR", "CST", "CHX", "...", "WAE"]},
"journeys": [{"viaSatisfiedBy": [
  {"crs": "group:LON", "matchedCrs": "KGX", "segment": 0, "leg": 1, "how": "call"}
]}]
```

- `noResultReason` (`constraint: "via"`) carries the label in `values`
  (`["group:LON"]`). Its message reads "... passes through any of
  group:LON ..." or "any of KGX, EUS".

### New 400s

- `via: 'group:XYZ' is not a known station group (known: group:LON)`
- `via: 'KGX|' has an empty alternative`
- `via: 'Z00|...' stands for 25 stations, at most 24 allowed in one via`
- `via: the vias stand for 60 stations together, at most 54 allowed`
- `via: 'KGX|EUS' is given twice in a row; name it once`: the same station
  set twice in a row, however it is written.
- `via: every station of 'KGX|EUS' is also in avoid; a trip cannot both
  pass through one and avoid them all`
- `via: 'ZZZ' is not a recognised station CRS code`: this now also names
  an unknown alternative.
- `avoid: 'KGX|EUS' uses '|', which only via takes; ...`
- `avoid: 'group:LON' includes 'PAD', which is the destination; a trip
  cannot avoid it`
- (Superseded by the waypoint-groups entry above: waypoints now take
  choices.) `waypoints: 'GROUP:LON' is a choice of stations; ...`

## 2026-10-07: walks between bus stops and their stations in the planner

Design: `docs/superpowers/specs/2026-10-06-tiploc-locations-design.md`
("Walking links to the parent station").

### Changed behaviour (`GET /Trips/plan`, no new fields)

- A journey can now change between a bus stop or ferry terminal and its
  parent station (`parentCrs`): bus, then walk, then train, and the reverse.
  The walk is an ordinary transfer leg: `{"kind": "transfer", "mode":
  "WALK", "originCrs": "tiploc:HTRBUS2", "destinationCrs": "HXX",
  "minutes": 5}`. So a transfer leg's `originCrs`/`destinationCrs` can now
  be a `tiploc:` code, as train legs' already could. Clients that branch
  on `leg.kind` need no change.
- Walking on from a bus or ferry is now a change off it. It owes the same
  5-minute buffer (configurable) as changing at the stop, before the walk
  starts. This applies to every walking or transfer link (e.g. a
  rail-replacement bus, then a walk to the Underground), and arrive-by
  already charged it. `minutes` is the walk alone. The buffer shows only
  in the times.

## 2026-10-07: Delay Repay borderline zone, outcome, ticket-aware bands and schemes

Design: `docs/superpowers/specs/2026-10-01-working-vs-public-times-design.md`,
"Decisions (2026-10-07)". Applies to `GET /Train/{trackingId}/tickets/{ticketId}/delay-repay`
and to every item of `GET /Train/tickets/mine` (the two now serve the same
fields from one function).

### New fields on the response (and each ticket list item)

- `outcome`: `arrived`, `departedOnly` or `notReached`; `null` while not
  known yet (en route, or a destination that reports nothing).
  - `departedOnly`: TRUST reported only a departure at the destination;
    the delay is final, measured on that departure.
  - `notReached`: cancelled before the destination (TRUST `0002` at origin,
    on call, out of plan, or en route from an earlier call), a TRUST pass
    through it, or Darwin's cancelled call once TRUST has reported the
    train beyond it. `delayMinutes`, `delayBasis` and `estimate` are then
    `null` and `provisional` is `false`; `measuredAtCrs` still names the
    destination. Show no percentage: eligibility depends on the
    replacement journey.
- `measuredAtName`: `measuredAtCrs`'s station name, when known.
- `ownScheme`: `true` for an operator running its own compensation scheme
  (Elizabeth line, London Overground, Merseyrail, Grand Central). `estimate`
  is then `null`; show the claim link only.
- `schemeOperator`: the operator the scheme was matched to (`"LNER"`,
  `"Caledonian Sleeper"`, ...), or `null` for the DR15 default.
- `rulesCheckedOn`: `YYYY-MM-DD` the scheme table was last checked
  (`2026-10-07`).

### Changed and new fields on `estimate`

- **`percentage` is now nullable**: `null` exactly when `borderline`.
- `borderline` (bool) and `thresholdMinutes`: while provisional, a
  projection less than 3 minutes above a band threshold (15–17, 30–32,
  60–62, 120–122; Heathrow Express 31–33, 61–63) is borderline. Show
  "could go either way" with the threshold, not a percentage. Final
  estimates are never borderline.
- `scheme` may also be `HX` (Heathrow Express's own scheme: 25% of the
  ticket for more than 30 minutes, 50% for more than 60; `bandMinutes` 30
  or 60 meaning "more than").
- `ticketKind`: `single`, `return` or `unknown`, from the ticket's
  free-text type (whole words `return`/`rtn`, `single`/`sgl`/`sngl`).
- `fareBasis` may also be `ticket` (Heathrow Express). At 120+ minutes it
  is `single` for a single ticket (already refunded in full from 60
  minutes) and `return` otherwise.
- `roomSupplementPercentage`: Caledonian Sleeper only, 50 at 30–59
  minutes and 100 at 60+; else `null`.

### Changed behaviour

- Scheme table: DR30 now also covers Caledonian Sleeper, Hull Trains and
  Lumo (with LNER, CrossCountry, ScotRail); Heathrow Express has its own
  scheme; the four own-scheme operators above get no estimate. Each has its
  own `claimUrl`.
- When the ticket's `operator` text names no known operator, the train's
  CIF ATOC code decides the scheme (before falling back to DR15). A ticket
  without an operator now gets an estimate when the train's code is known.

## 2026-10-07: a line's full-day timetable; `running` follows each train's whole run

Design: `docs/superpowers/specs/2026-10-06-line-page-trains-design.md` §5.

### New: `GET /public/lines/{id}/timetable`

One page of the line's trains for a service date, cursor-paged. Same read
gate, date default (London today) and `404` (no population for the date)
as `/trains`. Parameters (all optional):

| parameter | meaning |
|-----------|---------|
| `date` | `YYYY-MM-DD` |
| `scope` | as `/trains`; **default `line,shared`** |
| `dir` | `up`, `down`, `loop` (comma list); `direction` is accepted too |
| `from` | a station CRS: only trains with a public call there, listed (and paged) by their departure from it |
| `to` | a station CRS: only trains with a public call there -- after `from` when both are given (`to` must differ from `from`) |
| `at` | `HH:MM` (hours `00`–`47`): trains from this time on |
| `after` | the previous page's `nextCursor`, unchanged |
| `limit` | 1–200, default 50 |

```json
{
  "lineId": "swr-south-west-main",
  "date": "2026-10-07",
  "scopeApplied": true,
  "scopes": ["line", "shared"],
  "directions": ["down"],
  "from": "WOK",
  "to": "WEY",
  "at": "09:00",
  "stations": [{"crs": "WAT", "name": "London Waterloo", "role": "terminus"}],
  "counts": {"line": {"down": 41, "up": 40}, "shared": {"down": 12}},
  "trains": [{
    "uid": "L80147", "operator": "SW", "serviceMode": "train", "liveTracking": true,
    "scope": "line", "direction": "down",
    "lineDue": {"time": "08:35", "dayOffset": 0},
    "origin": {"crs": "WAT", "name": "London Waterloo"},
    "destination": {"crs": "WEY", "name": "Weymouth"},
    "onLineStops": [{"crs": "WAT", "time": "08:35", "dayOffset": 0}],
    "live": null,
    "time": {"time": "09:02", "dayOffset": 0},
    "arrival": {"time": "11:10", "dayOffset": 0}
  }],
  "nextCursor": "542.L80151"
}
```

- Each train is a `view=summary` train plus `time` (its departure from
  `from`, else its `lineDue`) and `arrival` (its arrival at `to`, `null`
  without `to`). Trains are ordered by `time`, then `uid`; a train with no
  public call on the line is not listed.
- `nextCursor`: pass it back as `after` with the same other parameters
  for the next page; `null` on the last page. Opaque -- don't build one.
- `counts`: the whole day's trains under `scope`, `from` and `to`, per
  scope and direction (`none` without one) -- before `dir`, `at` and the
  cursor, for direction tabs.
- `live` is looked up for the page's trains only.
- A malformed parameter is a `400`.

### Changed: `view=summary`'s `running`

`running` used to consider only trains that reached the line in the six
hours before `at`, so a long run (Edinburgh to Plymouth) dropped out of
it. It now uses each train's whole on-line run: due on the line at or
before `at`, last on-line call no more than three hours (the late-running
grace, as before) before it. Without a window (`from`/`to`), every listed
train now carries its `onLineStops`, `origin` and `destination` (they
were only filled for trains near `at`).

Both views now read a table derived from the population at publish time
when it has the line and date (`line_train_summaries`), and the
population itself otherwise; the responses are the same either way.

## 2026-10-07: named bus stops and timing points; bus stops in the planner

Design: `docs/superpowers/specs/2026-10-06-tiploc-locations-design.md`.

### New fields on `JourneyStop`

`locationType` (`station`, `bus_stop`, `ferry_terminal`, `junction`,
`siding`, `passing_point`, `other`, or `null` when nothing is known) and
`parentCrs` (a bus stop's or ferry terminal's station, else `null`).

### Changed behaviour

- `JourneyStop.name` is now set for stops with no station name: bus stops
  (`"Heathrow Terminal 3 (bus stop)"`), ferry terminals (`"Brodick (ferry
  terminal)"`), timing points (`"Marylebone 10 Signal"`). `null` only for a
  TIPLOC no source knows.
- A destination with no CRS (station boards, train search `destinationCrs`)
  is now keyed `tiploc:HTRBUS3` instead of `~HTRBUS3`, and its
  `destinationName` is set. Rows published before the change keep the `~`
  key, also named, until the next daily publish.
- `GET /Trips/plan`: `origin`, `destination`, `waypoints`, `via` and the
  avoid lists also take a bus stop's or ferry terminal's `tiploc:` code (any
  case). A `tiploc:` via is satisfied only by a call there (or a walk into
  it): nothing runs through a bus stop.
  `originCrs`/`destinationCrs` on segments and legs carry that code for such
  an end. A change to or from a bus or ferry costs 5 extra minutes per bus or
  ferry side (configurable), never at the start or end.

### New parameter

`GET /public/stations?q=...&stops=true` appends up to 10 matching bus stops
and ferry terminals: `{"code": "tiploc:KESWICK", "name": "Keswick (bus)",
"kind": "bus"}` (`parentCrs` when the stop has a station). Without
`stops=true` the response is
unchanged.

## 2026-10-06: `view=summary` on a line's trains

Design: `docs/superpowers/specs/2026-10-06-line-page-trains-design.md`.

`GET /public/lines/{id}/trains` without `view` (or with `view=full`) is
**unchanged**: a bare array of every train of the day with its calling
points (about 20 MB for a main line). The summary parameters below are
ignored there.

New, opt-in: `GET /public/lines/{id}/trains?view=summary`, the slim
windowed view the line page uses. Parameters (all optional):

| parameter | meaning |
|-----------|---------|
| `date` | `YYYY-MM-DD`, default London today (as before) |
| `scope` | `line`, `shared`, `touch` (comma list) or `all`; **default `line,shared`** in this view |
| `from`, `to` | `HH:MM`, hours `00`–`47` (`24:00`+ is the next morning of the service date). Keeps trains whose `lineDue` (first public call on the line) is in `[from, to)`. `to` at or before `from` (both before `24:00`) wraps past midnight: `23:00`–`01:00` is two hours. A missing bound is open. |
| `direction` | `up`, `down`, `loop` (comma list) |
| `at` | `HH:MM` (as `from`): also return `running`, the trains between their first and last on-line public call at that moment (last call pushed back by a known delay; not cancelled or completed). Looks back at most 6 hours. |
| `limit` | 1–2000, default 500: the most `trains` returned (`truncated` says when more matched) |

An unknown `view` and a malformed summary parameter are a `400`; no
population for the date is the usual `404`.

```json
{
  "lineId": "swr-south-west-main",
  "date": "2026-10-06",
  "scopeApplied": true,
  "scopes": ["line", "shared"],
  "window": {"from": "13:30", "to": "15:30"},
  "at": "14:00",
  "directions": null,
  "stations": [{"crs": "WAT", "name": "London Waterloo", "role": "terminus"}],
  "counts": {"line": {"down": 9, "up": 8}, "shared": {"down": 31, "up": 29}},
  "truncated": false,
  "trains": [{
    "uid": "L80147",
    "operator": "SW",
    "serviceMode": "train",
    "liveTracking": true,
    "scope": "line",
    "direction": "down",
    "lineDue": {"time": "13:35", "dayOffset": 0},
    "origin": {"crs": "WAT", "name": "London Waterloo"},
    "destination": {"crs": "WEY", "name": "Weymouth"},
    "onLineStops": [{"crs": "WAT", "time": "13:35", "dayOffset": 0}],
    "live": {"status": "en_route", "delayMinutes": 3, "delayProvisional": false,
             "cancelled": false, "lastReportedLocation": "WOK"}
  }],
  "running": []
}
```

- Trains are sorted by `lineDue`, then `uid`. Times are public (GBTT),
  `HH:MM`, with the day offset after the service date.
- `onLineStops`: the train's public calls at the line's catalogue
  stations (a line's `crs_aliases` count as their station).
- `origin`/`destination`: the first/last calling point whose TIPLOC
  resolves to a real station (depots, junctions and `X..` pseudo-CRS are
  walked past); when none does, the first/last on-line call. Never null
  for a train that calls on the line.
- `serviceMode` and `liveTracking`: as on the default view's entries (see
  "buses and ferries" below) -- the published `schedule_services` mode,
  else the population's CIF Train Status (`5` `replacementBus`, `B` `bus`,
  `S`/`4` `ferry`, otherwise `train`).
- `live` is looked up only for the trains in `trains` and `running`;
  `null` when TRUST has no record.
- `counts`: trains in the window per scope and direction (`none` without
  one), before the `direction` filter, for tab counts.
- `stations`: the line's catalogue stations, with `role`.
- `running` is present only with `at`.
- `scopeApplied: false` (and header `x-scope-applied: false`) for a
  population published before train membership: nothing is filtered,
  `scope`/`direction` are null, and `lineDue` is worked out from the
  calling points.

Also fixed: `GET /public/lines/{id}/trains` (default view, with or
without `scope`) could time out on a large population (a per-entry
re-read of the whole population in SQL).

## 2026-10-06: buses and ferries (`serviceMode`, `liveTracking`); no writes on train-page reads

The CIF timetable carries buses and ferries alongside trains (about 9% of
weekday schedules, 19% on Saturday, 25% on Sunday), and Network Rail's
live feed never reports any of them. Every surface used to present them as
trains forever waiting for a movement report.

### New fields: `serviceMode`, `liveTracking`

Added (always present from this release) wherever a scheduled service is
described:

- `GET /Train/by-uid/{uid}/{date}`;
- `GET /Train/{trackingId}`, `GET /Train/mine` items and journey legs'
  tracked-train states;
- `GET /public/trains/search` rows and
  `GET /Journeys/{journeyId}/legs/{legId}/candidates` rows;
- `GET /public/stations/{crs}/schedule-departures` rows;
- `GET /public/lines/{id}/trains` entries (top level, beside `liveStatus`
  and the membership fields; a bus or ferry is never a line's own train,
  so it comes back `scope: "shared"` or `"touch"`, never `"line"`);
- `GET /Trips/plan` train legs;
- `GET /Train/{trackingId}/tickets/{ticketId}/delay-repay`.

```json
"serviceMode": "replacementBus",
"liveTracking": false
```

- `serviceMode` is `train`, `replacementBus` (CIF Train Status `5` or
  Train Category `BR`), `bus` (any other bus: status `B` or category
  `BS`) or `ferry` (status `S`/`4`). It is per `(uid, service date)`: an
  STP overlay can make a train a replacement bus on some dates only.
- `liveTracking` is `false` exactly when `serviceMode` is not `train`: no
  live position, delay, platform or arrival will ever arrive for it.
- **`/Trips/plan` legs keep `kind: "train"`** for a bus or ferry leg, so
  a client branching on `kind` keeps working; read `serviceMode` to label
  it.
- A schedule the backend has no mode for (not yet published for that
  date) reads as `train`, which is the old behaviour.

### Delay Repay

`GET /Train/{trackingId}/tickets/{ticketId}/delay-repay` for a bus or
ferry returns `delayMinutes: null`, `estimate: null` and a new
`unmeasurableReason` string saying the delay cannot be measured;
`claimUrl` and `disclaimer` are still populated. `unmeasurableReason` is
`null` for a train.

### Changed behaviour

- **Tracking a bus or ferry.** Allowed, timetable-only: the subscription
  is schedule-matched from CIF at once and stays `schedule_matched` (it
  can never become `resolved`). It gets no live alerts and no station-skip
  alerts.
- **Recurring-journey auto-commit** picks a train whenever one fits the
  leg, and a bus or ferry only when none does.
- **`GET /Train/by-uid/{uid}/{date}` no longer creates a `trains` row.**
  For a published schedule nobody has tracked and TRUST has not reported,
  it returns a read-only schedule view with **`trainsId: 0`** (no shared
  row exists; still a number, as DS-MCP's schema requires) and every live
  field `null`. Once the train is tracked or reported, `trainsId` is the
  real row's id. Clients must not treat `trainsId` as stable across that
  transition (none did: it was never a tracking id).

## 2026-10-06: train membership (`scope`) on a line's trains

Design: `docs/superpowers/specs/2026-10-06-line-membership-design.md`.

A line's population (`GET /public/lines/{id}/trains` and `/schedule`) is
every train touching one of its stations: at a hub, mostly other routes'
trains. Each entry now says how it belongs to the line.

### New optional query parameter: `scope`

`GET /public/lines/{id}/trains?scope=` and `GET /public/lines/{id}/schedule?scope=`
filter the entries (in SQL) by membership:

- `line`: the line's own trains;
- `shared`: runs a stretch of the line but is another route's or another
  operator's train (CrossCountry along the South West Main Line);
- `touch`: only touches the line (a hub call, a crossing);
- comma-separated combinations (`line,shared`), or `all`.

**Without `scope` the response is unchanged**: every entry, no filter. The
line page passes `scope=line,shared`; touch-only trains are reached from
station pages. An unknown value is a `400`.

When `scope` is given, the response carries the header
`x-scope-applied: true`, or `false` when the line's population was
published before membership existed: then it was NOT filtered and every
entry is returned. (A header, because both bodies are bare arrays.)

### New fields on `/trains` entries

Each omitted when absent (on an older population, all of them):

```json
{
  "scope": "line",
  "direction": "down",
  "runFirstCrs": "WAT",
  "runLastCrs": "WEY",
  "lineDue": { "time": "23:35:00", "dayOffset": 0 }
}
```

- `direction`: `down`/`up` by the line's catalogue station order (the
  order of `GET /public/lines/{id}/definition`'s `stations`), `loop` when
  the run starts and ends at the same station.
- `runFirstCrs`/`runLastCrs`: the first and last line station of the
  train's run along the line (absent for `touch`).
- `lineDue`: the train's first public call at one of the line's stations,
  Europe/London local time, `dayOffset` days after the service date.

`/schedule` entries carry the same data under the population's own
snake-case names: `scope`, `direction`, `run_first_crs`, `run_last_crs`,
`line_due` (`{"time", "day_offset"}`).

## 2026-10-06: 503 + `Retry-After` when DS is temporarily unavailable

Every route, public and `/private`, now answers **503 Service Unavailable**
instead of 500 when it could not reach its database (or Redis, or an
upstream HTTP dependency it calls): the pool timed out or is closed, the
connection was refused, reset or cut, or Postgres said it is shutting down,
starting up or out of connections (SQLSTATE class 08, 57P01, 57P02, 57P03,
53300). Every other failure is still a 500. On 2026-10-01 a six-hour
Postgres outage made every route answer 500.

```http
HTTP/1.1 503 Service Unavailable
Content-Type: application/json
Retry-After: 30

{"error":"service_unavailable","retryable":true,"message":"Distant Signal is temporarily unavailable. Please retry shortly."}
```

- Match on `error == "service_unavailable"` (or `retryable == true`), never
  on `message`.
- `Retry-After` is in seconds (30 by default; the operator's
  `api.timeouts.unavailableRetryAfterSecs`, 1-3600). Wait at least that
  long, with backoff and jitter, before retrying.
- Every other 503 now also carries `Retry-After`, with its own plain-text
  body as before: `/Trips/plan` shedding load ("too many trip plans are
  being computed right now"), a ticket parse with every parse slot busy,
  sign-in while the identity provider cannot be reached, and a schedule
  publish rolled back by its statement timeout. All 503s are retryable.
- A 500 still means a bug or a bad request the server could not classify;
  retrying it is unlikely to help.
- For DS-MCP: a 503 from `/Trips/plan` means "DS is temporarily
  unavailable", not "no route found" (still a 200 with no itineraries, or a
  404 when no schedule is published for the date).

## 2026-10-06: `/Trips/plan` pass-through `via`; `maxChanges` up to 6

Design:
`docs/superpowers/specs/2026-10-06-trips-plan-via-and-max-changes-design.md`.
This closes the two gaps for which DS-MCP's `plan_journey` still used its
local engine (`dsTripPlanEligible`).

### New parameter: `via`

`GET /Trips/plan?...&via=CRS[,CRS]`: at most 3 stations every journey
must pass through, in this order.

- **What counts.** Staying aboard a train that runs through without
  stopping or calls there, or changing or walking there. This is
  `plan_journey`'s `via` (pass through, stopping or not).
- **Vias and waypoints.** `waypoints` (must call, in order) and `via` are
  separate ordered lists that may interleave.
- **Bus stops.** A via may be a bus stop's or ferry terminal's `tiploc:`
  code (see the 2026-10-07 entry above); only a call there satisfies it.
- **With the bus and ferry buffer.** A change on a bus or ferry side still
  costs the extra minutes, whether or not it happens at a via.
- **With the avoid lists.** `avoidStop=X` with `via=X` means "pass X
  without stopping". `avoid=X` with `via=X` is a 400.
- **Timing points only.** Running through is seen only where CIF records a
  passing point, at timing points. Elsewhere only a call there counts.
- **400s:**
  - an unknown or group code (`via: 'ZZZ' is not a recognised station CRS
    code`);
  - more than 3 vias;
  - the same via twice in a row;
  - a via equal to the origin or the destination.

### New fields

- Top level: `via`. The vias as applied, uppercased and in order. Always
  present (`[]`).
- `journeys[j].viaSatisfiedBy`: present only when `via` is given.
  `[{crs, segment, leg, how}]`, one entry per via in order.
  `segments[segment].itineraries[j].legs[leg]` is the leg that first
  passed it. `how` is one of:
  - `call`: the train called there;
  - `pass`: it ran through without calling, or past a cancelled call;
  - `walk`: a transfer leg into it.

```json
"via": ["ZVP"],
"journeys": [{"changeCount": 0, "departure": {...}, "arrival": {...},
  "totalDurationMinutes": 60,
  "viaSatisfiedBy": [{"crs": "ZVP", "segment": 0, "leg": 0, "how": "pass"}]}]
```

### New `noResultReason.constraint`: `via`

An itinerary exists without the vias, but none with them. `values` is the
single via whose removal alone is enough, or every via. Every segment
carries it. A `maxChanges` cap, or a time or route that fails even without
the vias, is reported as before instead.

### Changed: `maxChanges` accepts 0 to 6 (was 0 to 4)

Out of range is a 400: `maxChanges must be a whole number from 0 to 6
(default 2), not '7'`.

With `results=options`, a new 400 applies when
`(waypoints + 1) * (2 * vias + 1) * (maxChanges + 2)` is over the
deployment's bound: 252 by default, configurable in the chart as
`api.tripPlanMaxOptionsSearchSize` (8-504). The message is `... is too
large a search (... = N, at most 252); use fewer waypoints or vias, a
lower maxChanges, or results=fastest`. The limits at the default:

- without vias: all 20 waypoints, at any `maxChanges`;
- with 1 via: 20, 13, 11 and 9 waypoints at `maxChanges` 2, 4, 5 and 6;
- with 3 vias: 8, 5, 4 and 3 waypoints at `maxChanges` 2, 4, 5 and 6.

`fastest` is not affected. DS-MCP: on this 400, fall back to the local
engine.

## 2026-10-06: incidents on the lines they name; `upcoming` on line status

Design:
`docs/superpowers/specs/2026-10-06-incident-line-evidence-design.md`.

### New field: `upcoming`

`GET /Line/Mode/{mode}/Status` and `GET /Line/{ids}/Status` reports gain
`upcoming`: disruptions announced for the line that have not started yet,
soonest first, at most 5. Always present; `[]` when there are none (and
always `[]` for a `TfL` line).

```json
"upcoming": [
  {
    "from": "2026-10-10T23:00:00+00:00",
    "to": "2026-10-11T23:00:00+00:00",
    "summary": "Industrial action to affect TransPennine Express services on Sunday 11, 18 and 25 October",
    "incidentId": "1D3D4694..."
  }
]
```

- `from`/`to` are RFC3339; `to` is exclusive and may be `null`. A whole-day
  event runs from one Europe/London midnight to the next.
- An entry is a note, not a status: it never changes `lineStatuses` or a
  severity. When the day comes, the incident appears in `lineStatuses` as
  usual (and drops out of `upcoming`).
- Listed: unplanned incidents with a high-confidence period that has not
  started yet, for industrial action at any distance, otherwise starting
  within 14 days. `incidentId` is the `GET /public/incidents/{incidentId}`
  id.

### Changed behaviour (no shape change)

- **Which lines an incident is on.** An unplanned incident is on the lines
  its text gives evidence for: the stations it names (resolved against the
  station reference data), a line keyword or brand, or a closed section.
  It is on every line of its operator only for a network-wide notice
  (industrial action, a reduced timetable, "across the ... network", ...)
  or when it names no place at all. Before, most incidents were on every
  line of their operator ("(operator-wide report)" in `reason`). This
  changes `lineStatuses`, `affectedLines` on `GET /public/incidents` rows
  (and its `line` filter), and the detail's `currentlyAffectsLines` alike.
  Archived rows keep their stored `affectedLines` until
  `backfill_incident_lines` is re-run. `LN`/`WM` incidents
  now reach the `LM` lines, and `ZN` ("National Rail") incidents reach the
  lines whose stations they name.
- **How long an unplanned incident shows.** Until the 02:00 rail-day
  boundary after it was listed, reopened or last re-worded (it used to be
  after it was first seen, ever). After that, only while a dated period of
  it is in progress (a stated end date or a weekly schedule window), or
  while it says it lasts "until further notice" (then at most Reduced
  Service, with "(long-running notice)" in `reason`).
- **Not in effect today.** A long-running notice whose schedule window
  excludes now (a Sunday under a Monday-Saturday window) still shows, with
  a `validityPeriods[0].fromDate` at its next window start and
  `isNow: false`; live data does not escalate it, and the line can also
  show its own `ldbws-inferred` status.
- **A notice about the future** (every period still to come, e.g. a strike
  next week) is no longer a status at all; see `upcoming`.

## 2026-10-06: incidents can be "Ended (no longer listed)"

Design:
`docs/superpowers/specs/2026-10-06-incident-source-removal-design.md`.

RDM's Knowledgebase feed drops incidents (nightly, and planned work is never
cleared) without ever setting `ClearedIncident`. DS used to show such an
incident as active forever. An incident is now in one of three states:

| State | `isCleared` | `sourceRemovedAt` |
| --- | --- | --- |
| Active | `false` | `null` |
| Cleared (RDM cleared it) | `true` | `null` |
| Ended (the feed stopped listing it without clearing it) | `false` | when the feed last listed it |

### New field

- `sourceRemovedAt` (RFC3339 or `null`) on `GET /public/incidents` rows and
  on `GET /public/incidents/{incidentId}`.

A client that treats `isCleared: false` as "live" should also check that
`sourceRemovedAt` is `null`.

### New filter

- `GET /public/incidents?state=active|cleared|ended`. Any other value is a
  `400`.

### Changed meaning

- `cleared=false` now returns Active incidents only, not Ended ones.
  `cleared=true` is unchanged. `cleared` is kept as the legacy spelling of
  `state=active`/`state=cleared`.
- Passing both `state` and `cleared` is a `400`.

### History

A change of `isCleared` alone now adds an entry to the detail's `history`,
so the history shows when RDM cleared an incident. Becoming Ended adds no
entry.

## 2026-10-01: public times, phase 2

Design: `docs/superpowers/specs/2026-10-01-working-vs-public-times-design.md`
(§9 decisions, §11 what phase 2 shipped).

Every delay DS serves is now measured against the **public** timetable
(the times a passenger is sold, GBTT), at the passenger's own stop. The
trip planner plans on public times. Working-timetable (WTT) times stay
internal, for matching, except where noted.

### Deprecation: `scheduled*` (working timetable)

**Done 2026-10-20:** these are now the public time (else the working one);
see "`scheduled*` times are now public" above.

These fields still carry the **working** (WTT) time, truncated to the
minute, for one more release. After that they are switched to the public
time or removed. Read `public*` instead now, and `working*` where a WTT time
is wanted:

| Where | Deprecated field | Use instead |
| --- | --- | --- |
| `JourneyStop` (train page `journeyStops[]`, journey legs) | `scheduledArrival`, `scheduledDeparture` | `publicArrival`, `publicDeparture`; `workingArrival`, `workingDeparture` |
| Trip-plan train legs (`GET /Trips/plan`) | `scheduledDeparture`, `scheduledArrival` (and their `departureDayOffset`/`arrivalDayOffset`) | `publicDeparture`, `publicArrival` (and `publicDepartureDayOffset`/`publicArrivalDayOffset`) |
| Timetable board rows, `/public/trains/search` rows, leg candidates | `scheduled`, `destinationArrival` | `publicDeparture`, `publicDestinationArrival`; leg candidates also `legPublicDestinationArrival` (below) |

A `public*` field is `null` where the call has no public time in that
direction (the departure of a set-down-only stop, the arrival of a
pick-up-only one), and until the next schedule publish for a schedule
stored before public times were.

### Changed meaning

**Per-stop delay, `JourneyStop.delayMinutes`** (train page, journey detail):
- Now measured against the public time, on the side of the stop's latest
  TRUST report: an arrival against the public arrival, a departure against
  the public departure.
- New `delayBasis` names the baseline (see the table below).
- A train arriving at Euston at 06:21, booked 06:19 working and 06:22
  public, now shows `-1`, where it used to show `2`.

**Per-stop status, `JourneyStop.status` (`Late`/`OnTime`) and `lateMinutes`:**
- The estimate is now compared with the public time (else the working
  time on a side with no public time).
- `estimatedArrival`/`estimatedDeparture` are unchanged: the working time
  plus TRUST's running delay.

**Train-level `delayMinutes`** is the delay at the passenger's own stop,
against the public timetable. It is measured once the train has reported
at that stop, and forecast before then. The forecast is the stop's working
time plus TRUST's running delay, compared with its public time, so a
terminus's recovery margin counts. Where it is served, and what "own stop"
means there:

| Endpoint | Field | Stop |
| --- | --- | --- |
| `GET /Train/{trackingId}` | `delayMinutes` | the pin destination |
| `GET /Train/mine` | `[].delayMinutes` | the pin destination |
| `GET /Journeys/mine` | `[].delayMinutes` | the current leg's destination |
| `GET /Journeys/{id}` (and its share-link twin) | each leg's tracked-train `delayMinutes` | the leg's own destination (2026-12-16; before, the subscription's pin destination) |
| `GET /groups/{id}/trains`, `GET /groups/shared-trains` | `delayMinutes` | the sharer's pin destination |
| `GET /groups/{id}/journeys`, `GET /groups/shared-journeys` | `delayMinutes` | the current leg's own destination (2026-12-25; before, the first train leg's, and before 2026-12-18 the first leg's pin destination) |
| `GET /Train/by-uid/{uid}/{date}` | `delayMinutes` | no stop of the user's own: the latest call the train reported at (an arrival or departure, never a pass); before any, TRUST's running delay with `delayBasis: "working"` |
| `GET /public/lines/{id}/trains` | `liveStatus.delayMinutes` | as `by-uid` |

Each of these rows gains:
- `delayBasis`: see the table below.
- `delayProvisional` (bool): `true` while `delayMinutes` is a forecast.

**Push notifications.** The notifier judges the 15-minute threshold on
the delay at each subscriber's own stop (their journey leg's destination,
else the pin destination), against the public timetable. The push copy
("now running about N minutes late") uses the same figure. A train 16
minutes late on the working timetable into a terminus with 2 minutes of
recovery margin no longer notifies; one late at a junction but recovering
before the subscriber's stop is judged at that stop.

**Delay Repay: `GET /Train/{trackingId}/tickets/{ticketId}/delay-repay`
and `GET /Train/tickets/mine`:**
- `delayMinutes` is the delay against the public arrival at the ticket's
  destination. It was the train's latest working-timetable delay anywhere,
  passes included.
- The destination is the ticket's `destinationCrs`, else the tracked
  train's pin destination, else the train's terminus.
- Final once the train has arrived there. Before that it is a projection,
  `provisional: true`: the current delay carried to the destination's
  working arrival, compared with its public arrival.
- New on the response and on each ticket-list item:
  - `provisional` (bool);
  - `delayBasis`;
  - `measuredAtCrs`: where the delay was measured, `null` when no delay is
    known.
- `estimate` gains:
  - `provisional` (bool), the same as the response's.
  - `fareBasis`: `"single"`, or `"return"` in the 120-minute band.
- `estimate.disclaimer` for a provisional estimate starts with
  "Provisional: the train has not reached your destination yet…", and is
  otherwise the same caveat as before.
- New 120-minute band: `bandMinutes: 120`, `percentage: 100`,
  `fareBasis: "return"`, for both DR15 and DR30.
- The bands are DR15 15/30/60/120, and DR30 30/60/120.

**Trip planning, `GET /Trips/plan`:**
- The search, arrive-by deadlines, waypoint chaining and minimum change
  times now run on public times. A call with no public time in that
  direction falls back to its working time.
- Itineraries can shift by ±1–3 minutes, and a change that only worked
  on WTT can disappear (or the reverse).
- `totalDurationMinutes` is public-to-public.
- Leg `scheduledDeparture`/`scheduledArrival` are still WTT (deprecated,
  above); `publicDeparture`/`publicArrival` are what the search used.
- Live overlay, `legs[].live.delayMinutes`/`arrivalDelayMinutes`: against
  the public time. A TRUST-reported call uses the delay measured from that
  report's own fields; the CIF time is never subtracted from a TRUST
  actual.

**Journey leg candidates, `GET /Journeys/{journeyId}/legs/{legId}/candidates`:**
- A leg can now end at a set-down-only stop. Before, it could not be
  found.
- A leg never ends at a pick-up-only stop, and never boards at a
  set-down-only one.
- New per row: `publicDeparture`, `publicDestinationArrival`, and
  `legPublicDestinationArrival` (the public arrival at the leg's own
  destination, `"HH:MM"`, `null` when unknown).

**`/public/trains/search` with `stops_at`:** a pick-up-only call at
`stops_at` no longer matches (you cannot get off there); a set-down-only
one now does. Boarding rows are unchanged.

### `delayBasis` values

| Value | Baseline |
| --- | --- |
| `public` | TRUST's own public time for the movement (`gbtt_timestamp`) |
| `publicSchedule` | The public time from the CIF schedule at that call. Used when TRUST sent none: movements matched from the TRUST backlog, movements stored before 2026-10-01, and every forecast. Applied as TRUST's working time plus the schedule's `public - working` gap, never as a TRUST instant minus a CIF one. |
| `working` | The working timetable: the call has no public time in that direction (a pass, the departure of a set-down-only stop), or no schedule row is available |

### Unchanged

- Station boards' `delayMinutes` (LDBWS `etd - std`, already public).
- Line status, operator and network statistics (LDBWS departures).
- Full-coverage statistics: TRUST's `timetable_variation`, an operational,
  working-timetable measure.
- TRUST-to-schedule matching and `GET /public/trains/resolve`, which stay on
  WTT.

## 2026-10-01: public times, phase 1

Design: `docs/superpowers/specs/2026-10-01-working-vs-public-times-design.md`
(§10 what phase 1 shipped).

All additive: no existing field changed meaning in phase 1. DS now stores
the public (GBTT) times and the passenger direction of every call from the
CIF schedule, and serves them next to the working-timetable (WTT) times.

**Null until the next publish.** The new schedule columns refill on the
next schedule-reference publish (and `trains.calling_points` for a train
matched after it). Until then a `public*` field is `null` even where the
call has a public time. A client must treat `null` as "not known", not as
"no public call".

### `scheduled*` stays WTT

`scheduledArrival`/`scheduledDeparture` (`JourneyStop`, trip-plan legs) and
`scheduled`/`destinationArrival` (board and search rows) keep their
meaning: the **working** time, truncated to the minute. They are kept for
one release and then switched to the public time or removed; phase 2
(above) deprecates them.

### `JourneyStop`: public times, working times, direction

On every `JourneyStop` (train page `journeyStops[]`, journey legs),
flattened onto the stop, not nested:

| Field | Type | Meaning | `null` when |
| --- | --- | --- | --- |
| `publicArrival` | RFC 3339 UTC instant | The public (GBTT) arrival: what a passenger timetable and the station screens show. | No public arrival here (the origin, a pick-up-only stop, a passing point), or the schedule predates the next publish. |
| `publicDeparture` | RFC 3339 UTC instant | The public departure. | No public departure here (the terminus, a set-down-only stop, a passing point), or the schedule predates the next publish. |
| `workingArrival` | RFC 3339 UTC instant | The exact WTT arrival, with `:30` seconds for a half-minute (`H`). | No booked arrival (the origin, a passing point). |
| `workingDeparture` | RFC 3339 UTC instant | The exact WTT departure, `:30` for a half-minute. | No booked departure (the terminus, a passing point). |
| `workingPass` | RFC 3339 UTC instant | The WTT pass time. Set only on a passing point (the train runs through without stopping), which has no other time. | Any call that is not a pass, and a pass in a schedule stored before the next publish. |
| `canBoard` | bool | A passenger can board here. `false` at a set-down-only (`D`) stop. | Never. |
| `canAlight` | bool | A passenger can alight here. `false` at a pick-up-only (`U`) stop. | Never. |
| `requestStop` | bool | A request stop (`R`): the train calls only if asked. | Never. |

- Every instant is dated on its own day. A stop that dwells across
  midnight has its departure on the next day. A public time that rounds
  across midnight (a 23:59H WTT arrival is a 00:00 public one) is on the
  next day too.
- For a schedule stored before the next publish, `workingArrival`/
  `workingDeparture` are rebuilt from the minute WTT time plus the stored
  half-minute flag. Where neither is stored (the
  `schedule_calling_points_full` fallback), they are the minute WTT time.
- `canBoard`/`canAlight`/`requestStop` are always booleans. Where the
  schedule predates the direction columns, DS fills them in as before
  phase 1: the origin is boardable only, the terminus alightable only, an
  untimed passing point neither, every other call both; `requestStop` is
  `false`.
- A client that may also talk to a server older than phase 1 sees the
  fields absent: read a missing `canBoard`/`canAlight` as `true`, a missing
  `requestStop` as `false`, and a missing `public*`/`working*` as `null`.
- Set-down-only (`D`) stops are now in the stored schedule, with
  `canBoard: false`; before phase 1 they were left out of it. `OP`
  (operational) and `N` (not advertised) stops are still left out.

### Board, search and trip-plan rows

Times here are local (Europe/London) clock times, like the `scheduled*`
fields beside them.

| Where | Field | Format | Meaning |
| --- | --- | --- | --- |
| Schedule-departure board rows, `GET /public/stations/{crs}/schedule-departures` | `publicDeparture` | `"HH:MM"` | Public departure at the board's station. `dayOffset` is the WTT departure's; the public time is minutes from it. |
| `GET /public/trains/search` rows | `publicDeparture` | `"HH:MM"` | Public departure at the searched station (`stationCrs`). |
| `GET /public/trains/search` rows | `publicDestinationArrival` | `"HH:MM"` | Public arrival at the train's destination (`destinationCrs`). |
| Trip-plan train legs, `GET /Trips/plan` (`kind: "train"`) | `publicDeparture` | `"HH:MM:SS"` | Public departure at the leg's boarding call. |
| Trip-plan train legs | `publicArrival` | `"HH:MM:SS"` | Public arrival at the leg's alighting call. |
| Trip-plan train legs | `publicDepartureDayOffset` | integer | Days past `serviceDate` of `publicDeparture`. |
| Trip-plan train legs | `publicArrivalDayOffset` | integer | Days past `serviceDate` of `publicArrival`. |

- Each `public*` time is `null` where the CIF has no public time for that
  call in that direction, and until the next publish for a schedule stored
  before public times were.
- A day offset is `null` exactly when its time is. It is usually the WTT
  time's own offset (`departureDayOffset`/`arrivalDayOffset`), one more
  where rounding crosses midnight.
- In phase 1 the trip planner still searched on WTT and attached the public
  times afterwards; phase 2 (above) moved the search onto them.

### Trip planning and direction

- The planner (`GET /Trips/plan`, including waypoints, arrive-by and the
  live overlay) never boards a train where `canBoard` is false and never
  alights where `canAlight` is false. It still rides through those stops.
- So an itinerary can now end at a set-down-only stop (before, the stop
  was not in the schedule at all), and one that alighted at a pick-up-only
  stop is gone.
