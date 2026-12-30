# Station board

`GET /public/stations/{crs}/board` is a station's next departures, or with
`board=arrivals` its next arrivals: the published timetable with Darwin's live
times and platforms laid over it. It is the api half of a logged-out station
board; the website's page is a later change. It is off by default
(`STATION_BOARD_ENABLED`, one switch for both boards) and answers `404` while
off.

`GET /public/trains/search`, `/public/stations/{crs}/departures`,
`/public/stations/{crs}/schedule-departures` and `/public/trains/arrivals` are
unchanged.

## Request

| Query | Meaning |
| --- | --- |
| `limit` | Rows, 1 to 30 (default 8). A larger value is clamped; `0` or a non-number is a `400`. |
| `date` | A London service date (`YYYY-MM-DD`), within the range `GET /public/trains/search` accepts (`400` otherwise). Default today. |
| `operator` | Comma-separated ATOC codes, validated as the train search does (`400` for a malformed or unknown code). |
| `board` | `departures` (the default, the board as it always was) or `arrivals` (any case; anything else is a `400`). |

Unknown query keys are ignored, so a cache-buster works.

**Quiet versus unknown stations.** A station with no timetable rows for the
day (for `arrivals`, as a calling point or as a terminus) answers `200` with
an empty `departures` (and `arrivals`) list when it is a *known station*: it
has a `stations` row (primary key) or a `tiploc_crs` row
(`tiploc_crs_crs_idx`), one `EXISTS` probe of each. That is a station closed
for engineering works, or one with nothing running on the date. Any other
code (a typo, a platform pseudo-CRS with no `tiploc_crs` row) has no board and answers
`404`. The timetable alone cannot tell the two apart for a day with no rows,
and no index leads with the CRS across dates, hence the reference tables.

## Response

```json
{
  "crs": "PAD",
  "name": "London Paddington",
  "serviceDate": "2026-11-28",
  "generatedAt": "2026-11-28T10:00:07Z",
  "departures": [
    {
      "uid": "G12345",
      "serviceDate": "2026-11-28",
      "scheduled": "10:06",
      "dayOffset": 0,
      "expected": "10:09",
      "expectedDayOffset": 0,
      "destinationCrs": "BRI",
      "destinationName": "Bristol Temple Meads",
      "via": null,
      "operator": "GW",
      "operatorName": "Great Western Railway",
      "headcode": "1A23",
      "platform": "12",
      "platformStatus": "likely",
      "platformBasis": "inbound",
      "platformConfidence": "strong",
      "status": "delayed",
      "delayMinutes": 3,
      "overdue": false,
      "isCancelled": false,
      "cancelReason": null,
      "serviceMode": "train",
      "liveTracking": true
    }
  ],
  "hasMore": false,
  "attribution": [
    {
      "licence": "LicenseRef-RDM-Data-Sharing-Agreement",
      "text": "powered by NationalRail (Train Information Services Ltd)"
    }
  ]
}
```

- `stationCrs` (every row) is the CRS of the station the call is at: the
  board's own CRS, or on a platform group's board the member the train calls
  at (see "Platform groups" below). `stationLabel` is `string | null`.
- `parentCrs` (absent unless `crs` is a member of a platform group) is the
  group's public CRS.
- `board` echoes which board this is.
- `hasMore` is `true` when more rows are on the board, in the window asked
  for, than the `limit` served: upcoming ones after the last row, or late ones
  left out ("How late and upcoming trains share the rows" below). It is also
  `true` when the timetable read, `limit` + 40 rows, was cut. There is no
  cursor: ask for a larger `limit` (at most 30).
- `scheduled` is the public (booked) departure shown to passengers, `HH:MM`,
  on day `dayOffset` (1 after the service date's midnight) of `serviceDate`.
  `expected` is Darwin's actual or forecast departure with its own
  `expectedDayOffset`; both are `null` with no live data.
- `uid` and `serviceDate` name the train for `GET /Train/by-uid/{uid}/{serviceDate}`.
  Just after London midnight a row can be the previous service date's
  (its `serviceDate` is then yesterday and its `dayOffset` is 1).
- `serviceMode` (`train`, `replacementBus`, `bus` or `ferry`) and
  `liveTracking` (`false` for anything but a train) are the train search's
  fields, from `schedule_services`, except that both are left out when what the
  service is is unknown. Every service in a published timetable has a row, so
  that is a date whose rows are not published yet, a failed read or a mode the
  api does not know. The stored mode always wins; only without one does the
  headcode decide: `0B00` is then a `bus` (a replacement one too) and `0S00` a
  `ferry`.
  A bus or ferry has no platform from any source and no prediction: its
  `platformStatus` is always `none`. A row of unknown mode is treated as a train
  there: it is almost certainly one, and hiding its platform would cost more.
- `attribution` is the credit the data needs; republish it with the data.
- `Cache-Control: public, s-maxage=20, stale-while-revalidate=30`.

### The arrivals board (`board=arrivals`)

The same response, with the rows in `arrivals` (and `departures` an empty
array; on the departures board `arrivals` is absent, so a departures response
gains only `board`):

```json
{
  "crs": "PAD",
  "name": "London Paddington",
  "serviceDate": "2026-11-28",
  "generatedAt": "2026-11-28T10:00:07Z",
  "board": "arrivals",
  "departures": [],
  "arrivals": [
    {
      "uid": "G12345",
      "serviceDate": "2026-11-28",
      "scheduled": "10:06",
      "dayOffset": 0,
      "expected": "10:09",
      "expectedDayOffset": 0,
      "originCrs": "BRI",
      "originName": "Bristol Temple Meads",
      "destinationCrs": "PAD",
      "destinationName": "London Paddington",
      "via": null,
      "terminates": true,
      "operator": "GW",
      "operatorName": "Great Western Railway",
      "headcode": "1A23",
      "platform": null,
      "platformStatus": "toBeAnnounced",
      "platformBasis": null,
      "platformConfidence": null,
      "status": "delayed",
      "delayMinutes": 3,
      "overdue": false,
      "isCancelled": false,
      "cancelReason": null,
      "serviceMode": "train",
      "liveTracking": true
    }
  ],
  "hasMore": false,
  "attribution": [ ... ]
}
```

- `scheduled` and `expected` are the public (booked) and Darwin's actual or
  forecast **arrival** (`dayOffset` and `expectedDayOffset` as above).
- `originCrs` / `originName` are where the train started; `destinationCrs` /
  `destinationName` where it ends, and `terminates` says that is this
  station (`destinationCrs` is then the station's own code). A station that
  only some of a train's journey passes has the train as an arrival at its
  call, with `terminates: false`.
- A platform-level CRS the timetable emits with no `stations` row (`RDZ`,
  Reading's platforms 4A/4B; `ALE`, Liverpool South Parkway's high level) still
  gets a name: the catalogue's `crs_aliases` station, else the CORPUS name from
  `tiploc_crs` with platform and level suffixes (`HL`, `LL`, `HIGH LEVEL`,
  `(PLATS 3-4)`, `PLATFORM 2`, `ELL`, `CROSSRAIL`, `LT`/`LUL`) stripped, `JN`/`PW`/`INT`
  expanded, and the spelling of the `stations` row of that name when there is
  one (`data/crs_names.rs`). It is part of the one batched name lookup, at most
  two extra queries for all codes together. A code with no name anywhere has a
  `null` name.
- Rows are services that arrive here: a call a passenger can get off at
  (pick-up-only calls are not) and every train that ends here. A service that
  only starts here has no arrival and is not on the board.
- What stays on the board mirrors the departures board ("How long a train
  stays" below): a late train is there until Darwin reports it arrived (an
  actual arrival).
  Just after London midnight the previous service date's trains still arriving
  appear with `serviceDate` yesterday and `dayOffset` 1.
- `status`, `delayMinutes`, `platform` and `platformStatus` use the values
  below, read from Darwin's arrival (`arrival_at`, `arrival_et`,
  "delayed, time unknown" for the arrival) and the booked arrival.

### `via`: loop (circular) workings

Every row has a `via` (`string | null`), `null` for almost every row. A loop
working's destination is the station it left, so "London Waterloo" on
London Waterloo's own board reads oddly; `via` names the apex of the loop
for the client to show as "London Waterloo via Hounslow":

- **Departures**: set when `destinationCrs` is the board's own station.
- **Arrivals**: set when `originCrs` equals `destinationCrs`.

It is derived from the timetable's calling pattern, not a published "via
text" (see below): the public stop (a call a passenger can board or alight
at; passes and the origin and end do not count, nor a stop at the loop's own
station or with no CRS) whose booked time is nearest the middle of the
journey between the origin's departure and the end's arrival, the earlier
stop on a tie. `via` is the stop's station name, as `destinationName` is.
It is `null` when the train has no such stop. Show it as the plain
"via {name}" after the destination, and tolerate `null`.

Why not Darwin's or LDBWS's via: the Push Port schedule carries no `via` on
its locations (`darwin_calls` has none); LDBWS's `destination[].via` is
returned by the board, but the LDBWS poller keeps only its `crs` and it
exists only for the sampled stations (and `station_samples` keeps just the
latest board). A published via would need ingest and schema changes
(poller-ldbws, ds-core) and would not cover other stations, so it is not
used. The derived apex is a stand-in that can differ from a railway-curated
via (for example when two loops are near-equal).

### `status`

| Value | Means |
| --- | --- |
| `cancelled` | Darwin has cancelled the call, or, on the departures board, the service has a later call and every later call is cancelled (it ends here, so nothing leaves). `cancelReason` is the reason's text when Darwin gave a known code. |
| `delayed` | A Darwin forecast or actual at least a minute after the booked time (`delayMinutes`), or late by an unknown time (`delayMinutes` and `expected` are `null`): Darwin's "delayed, time unknown", or a late train whose forecast time has passed with no report. |
| `onTime` | A Darwin forecast or actual within the booked minute or earlier (`delayMinutes` 0). |
| `booked` | No live data, or an on-time forecast whose time has passed with no report. The board never says `onTime` without Darwin's word. A `booked` row stays on the board until 15 minutes after its booked time, so one in the past is a train with no word that it left: label it so. `overdue` tells the two apart. |

`overdue` is `true` when the last time Darwin gave has passed with no report
since: `status` is then `booked` (it was running to time) or `delayed`, with no
`expected`. It is `false` on every other row, one with no live data included.

`delayMinutes` is time passed, not the difference between the two clock times,
so it is right across a clock change. A time in the hour that comes twice in
autumn is taken as the first, so a delay over that hour can still be an hour
out.

### How late and upcoming trains share the rows

Rows are in booked order, so late trains (booked before now) come first. They
take at most half of `limit`, rounded up, and upcoming trains take the rest, so
a bad day still leaves room for the trains to come (`share_rows`). When there
are too few of one kind, the other fills the space. With `limit=1` the row is a
late train only when one has an expected time, or when nothing is upcoming.

When not all the late trains fit, they are kept in this order (`LateRank`):

1. The ones with an expected time, the soonest first. A board after midnight can
   have trains of two service dates, so the times are compared on the board's
   own clock.
2. "Delayed, time unknown", also with a forecast since passed: Darwin is saying
   that the train has not gone.
3. Past the forecast with no report (`overdue`).
4. Cancelled, or no live data.

Within 2, 3 and 4 the latest booked is kept first. The rows kept are then shown
in booked order.

### How long a train stays

A row is on the board until (`data::station_board::on_board`):

| Darwin says | The row stays |
| --- | --- |
| An actual time here, or at a later location of the same run | Not at all: it has left (arrived), whatever the forecast here says. |
| The service is closed, and it had given a time here | Not at all, unless it is cancelled. |
| A forecast | Until the forecast minute, however late, then 5 minutes more (`OVERDUE_HOLD_MINUTES`) with no `expected` and never `onTime`. |
| "Delayed, time unknown" | Until 2 hours after its booked time (`DELAYED_HOLD_MINUTES`), and at least as long as a forecast it also has. |
| Cancelled (or it ends here, on the departures board) | Until its booked minute. If it was running late, shown as cancelled until 5 minutes past its last forecast. If that was "delayed, time unknown", until then or 30 minutes after its booked time (`CANCELLED_DELAYED_HOLD_MINUTES`), whichever is later. |
| Nothing | Until 15 minutes after its booked time (`BOOKED_ONLY_HOLD_MINUTES`). |

The 5 minutes are there because the report of a departure comes after the
departure. Darwin sometimes never sends one, so they are few. An arrival is also
over once Darwin has the train leaving this station. "Later" is by working time
within 12 hours, and further from the run's origin, so neither an earlier visit
nor the start of a very long service counts. Closing a cancelled service does
not end its hold: Darwin does that early. The 5 minutes, the 30 minutes and
the 2 hours are judgements, not measurements.

Darwin's times are clock times with no date, so a train 12 hours late or more
cannot be told from an early one and is not found. All of this is on London's
clock: on the two nights it changes, a hold can be an hour out. When the clocks
go back, 01:00 to 01:59 comes twice and Darwin's time does not say which, so a
train due in it with no report can go after its hold and then read as still to
come for up to an hour more.

### `platformStatus`

| Value | `platform` | `platformBasis` | Means |
| --- | --- | --- | --- |
| `confirmed` | the platform | `null` | Darwin's platform, confirmed by the operator, not hidden from the public. |
| `expected` | the platform | `null` | A live platform not yet confirmed: Darwin's, else the station's own LDBWS board's. |
| `likely` | the platform | `inbound` or `booked` | A prediction, not an announcement: show it labelled as such (see below). |
| `booked` | the platform | `null` | The timetable's platform, with no live word, where Darwin hides nothing. |
| `toBeAnnounced` | `null` | `null` | Not announced and nothing independent predicts one. Show "Platform to be announced". |
| `none` | `null` | `null` | No platform known (or the train is cancelled). |

`platformBasis` for `likely`: `inbound` is the platform the working that forms
this service (`schedule_turnarounds`: a timetable association, or inferred
from the platform sequence) arrives at at this station, from Darwin's arrival
call or, when Darwin has none for it, TRUST's report that the unit arrived
there and has not moved on (as the train view's `platformBasis` rule 2 reads
it); stock normally leaves from where it arrived. `booked` is the CIF
platform.

`platformConfidence` grades a `likely` platform (`strong`, `standard` or
`weak`, below) and is `null` for every other status. It never changes the
platform, the status or the precedence.

A client must tolerate a `platformStatus` (or `platformConfidence`) it does
not know. `booked` stays for
rows where Darwin hides nothing and the station is not listed (below); it was
shipped before `likely` and keeps its meaning.

## Platform groups (`station_crs_groups`)

Some stations have platform sets with their own CRS, TIPLOCs and timetable
rows: St Pancras `STP` over Thameslink's `SPL` and the international
platforms' `SPX`; Paddington `PAD` over the Elizabeth line's `PDX`; Reading
`RDG` over `RDZ`; and so on. ds-core's `station_crs_groups` table (v0.19.0)
lists each group's public CRS and members. The api reads it at startup and
every five minutes (`data::crs_groups`).

- **A group's board** (`STP`, `PAD`...) is the calls at every member,
  merged on one clock and cut to `limit` together, with no call twice. Each
  member is read on its own (an ordered range of
  `schedule_destination_departures_calling_point_idx`, as ever, then merged
  in memory: one `origin_crs = ANY` read would have to sort the whole day's
  rows to order them); the Darwin, booked-platform and turnaround reads take
  all the members' TIPLOCs together (`tiploc_crs_crs_idx`) and, for `STP`,
  `SFA` and `EBD`, still add the Darwin-side TIPLOC (`STPANCI`...) the CIF
  and Darwin disagree on (`data::station_tiploc_aliases`, a different
  concept from the groups). Eurostar's calls at `SPX` are on the `STP` board
  too: with no Darwin data they are `booked`, as any call Darwin does not
  carry.
- **`stationCrs` and `stationLabel`** say which member a row is at. The label
  is the data's first: ds-core's `station_crs_groups.label` (v0.20.1,
  `StationGroups::label_of`: `SPL` "Thameslink platforms", `SPX`, `SDI` and
  `EBF` "International platforms", `HII` "Overground platforms"). A member
  the data does not label (`RDZ`, and every member until the migrate image
  that adds the column is deployed) falls back to its name, never a list of
  stations: a marker word in its CORPUS name (`HL` or `HIGH LEVEL`: "High
  level"; `LL` or `LOW LEVEL`: "Low level"; `CROSSRAIL`: "Crossrail
  platforms"), else a bracketed word of its station name (`London St Pancras
  (Eurostar)`: "Eurostar"). A group's own calls have `stationLabel` `null`,
  and so does a member with neither: show `stationCrs`, or nothing. The
  api reads a table without the `label` column too (the groups, no data
  labels; it warns), so the migrate pin may follow the api's.
- **A member's board** (`SPL`, `PDX`...) is as it always was, that member's
  calls alone, and carries `parentCrs`: the group's public CRS, for a link to
  the group's board. A member must still be a known station for its board to
  answer (it has `tiploc_crs` rows).
- Per-row decisions (the no-booked-platform and weak-prediction lists)
  use the member the call is at, so a row reads the same on either board.
- **Empty table or unreadable table**: no groups; every board is as it was
  before the table and carries no `parentCrs`. The api logs a warning.
- Arrivals board: the members' arrivals, the same way (calls and termini,
  per member).
- The station search finds a member's code (`SPL`, `PDX`) as the group's
  station, first; stop filters (`calls_at`, `via`, `avoid`...) of a group's
  code cover every member's TIPLOCs (docs/api-changelog.md).

### Bus and ferry rows on the live departures (DS-638)

The polled LDBWS board lists bus and ferry services beside the trains;
ds-core v0.20.0 stores them with `StationDeparture.mode`. They are not hidden:
`GET /public/stations/{crs}/departures` serves them, with `mode` (`bus`,
`ferry` or `other`, a mode newer than the api) and no `mode` key for a train,
and the live data the sample carries and no more (a bus row's `estimated` is
the board's word, never a train's). They are never a train: a row with a mode
is skipped by every reader that matches or counts rows by headcode, RSID,
time or destination (the board's platform match, the journey stops' board
data and platform, the tracked train's ETA and skipped-stop checks, and the
station sample statistics), so a bus at the same time as a train cannot give
the train its platform, delay or skipped stops
(`data::board_mode`). The `/board` rows are the timetable's: they carry no
`mode`, and say what they are with `serviceMode` (above).

### Labelled gaps on the live departures (DS-638)

The polled board used to hide two gaps: a station whose fetch failed was
skipped, so its last board aged silently, and a board fetched after a 503 with
a smaller `numRows` (10, 5, 2, 1) was stored as if complete. ds-core v0.22.0
stores both (`station_samples.truncated_to`, the `station_sample_failures`
table) and `GET /public/stations/{crs}/departures` labels them. The last good
board is always served as it was; nothing is withheld.

- **`truncatedTo`** (`X-Truncated-To`): present only when the sample was
  fetched with a reduced `numRows`, so later services may be missing. Absent
  for a full board, and for every sample an older poller wrote.
- **`fetchFailure`** (`X-Fetch-Failing-Since`, `X-Fetch-Failure-Last-At`,
  `X-Fetch-Failure-Count`, `X-Fetch-Failure-Reason`): present only while the
  latest failed fetch is newer than the sample's `polledAt`; the board is the
  last good one and is going stale. `firstFailedAt` is when the run began,
  `lastFailedAt` the latest failure, `consecutiveFailures` the run's length,
  and `reason` one of `network`, `timeout`, `rate_limited`, `upstream_error`
  or `other` (a client tolerates a word it does not know). A good sample
  after the last failure supersedes it with nothing else written.
- **Shape.** The body stays a bare array, so the labels are headers (as the
  board's age is, `X-Generated-At`); `?envelope=true` answers `{polledAt,
  truncatedTo?, fetchFailure?, departures}` with the same data in the body,
  as the Irish board's `?envelope=true` does.
- **A platform group's board** (above) carries the smallest `truncatedTo`
  of its members and the failure that began first.
- **Not yet migrated.** The table and the column arrive with the next
  `ds-migrate` pin. One query reads both (`data::station_gaps`); when it
  fails, undefined table or column or anything else, the board is served with
  no labels and the api warns at most once a minute. A board request never
  fails for want of them. Staleness of the board itself stays
  `now - polledAt`.
- The train rows, the `/board` and every other route are unchanged.

### The timetable searches (DS-638)

The routes that read the same timetable by calling point treat a group's
public CRS the same way (`queries::search_schedule_calling_point_departures_in`;
the exact-code entry point is the same search with no groups):

- **`/public/trains/search`** and **`/public/stations/{crs}/schedule-departures`**:
  each member is read on its own (the same ordered range of
  `schedule_destination_departures_calling_point_idx` as one station, per
  member and per service date), and the streams merge in train-day order;
  the page is cut from the merge, so the keyset cursor is unchanged. A call
  read at two members with one `(day offset, working time, uid)` key is one
  row (the cursor is that key). Rows carry `stationCrs` (the member) and
  `stationLabel`, as the board's.
- **`origin`, `terminates_at` and `stops_at`** of a group's CRS are
  `= ANY(members)` on the train's own columns or inside the correlated
  `EXISTS`, never on the ordered scan, so the plan is the single station's;
  `data::queries::group_search_sqlx_tests` runs `EXPLAIN` with sequential
  scans off over every shape and expects the calling-point index and no
  `Seq Scan`.
- **The stop filters' anchors**: the searched station's place on a train
  (`routes::trains::stop_filters::station_tiplocs`) is every member's
  TIPLOCs for a group's CRS and the member's own for a member, matching what
  the search read.
- **`/public/trains/arrivals`**: the calls and termini at every member
  (`origin_crs = ANY` and `destination_crs = ANY`, merged and sorted in
  memory as it always was), each arrival at the member it was read at.
- **The live `/public/stations/{crs}/departures`** reads `station_samples`
  by CRS, not the timetable: a group's CRS merges the samples of the group
  and of every member that has one.
- Not groups-aware on purpose: `/Trips/plan` (its graph and interchange
  data), and the journey leg candidates, which look for the trains of a leg
  between the two stations it names.

## Platform precedence

For each row, first match wins:

0. A bus or ferry (`serviceMode`): `none`.
1. A call Darwin has cancelled: `none`.
2. **Darwin's platform** for the call, unless Darwin hides it from the
   public. Hidden is the platform flags `pushport_platform` already refuses
   (`platsup`, `cisPlatsup`: `DarwinCall::platform_hidden`) or a suppressed
   location (`suppr`). `confirmed` when Darwin says confirmed, else `expected`.
3. **The station's own LDBWS board** (`station_samples`; **departures board
   only**: it holds the station's departures, and its arrivals board is kept
   for tracked trains alone, so the arrivals board skips this step), for rows
   Darwin does not hide, when the board is no more than 10 minutes old and exactly one
   board row and exactly one timetable row share the headcode, the shown time
   and the destination: `expected`. LDBWS's `serviceID` is a board-relative
   token and its `rsid` is not unique per day, and the board carries no train
   UID, so a weaker join is not safe. A row with no headcode, or an ambiguous
   match on either side, skips this step. The board is read only when some row
   can use it, and only for rows whose calendar day is today.
4. **The inbound working's platform** (departures board only: an arrival's
   platform is where it arrives): `likely`, basis `inbound` (above).
5. **The CIF booked platform** (`schedule_calling_points_full.platform`):
   `likely`, basis `booked`, where Darwin hides this call or the station is in
   `STATION_BOARD_NO_BOOKED_PLATFORM_CRS`; else `booked`.
6. `toBeAnnounced` where Darwin hides the call or the station is listed; else
   `none`.

`darwin_calls.planned_platform` is not used (it is empty in production).

### The owner decision and the suppression rule

The first release never showed a timetable platform at the six London
termini, where Darwin flags 92 to 99 per cent of public departures'
platforms as suppressed until they are announced. The owner has overridden
that (2026-11-28): show a likely platform wherever one can be derived,
always labelled as a prediction, and say "to be announced" only when nothing
can be derived.

The suppression is still honoured in full:

- A platform Darwin flags suppressed (`platsup`, `cisPlatsup`) or a
  suppressed location is never served for that service's own call, and its
  string is never read past the check, so it cannot reach the JSON (the DB
  tests search the whole body for it).
- A hidden **inbound arrival** is never a source of a prediction, and
  neither is TRUST for that working: a prediction comes only from the
  timetable, or from an inbound working Darwin itself shows publicly (or has
  no word on).
- A cancelled call has no platform, and a cancelled inbound working
  predicts nothing.

When the real platform is announced Darwin takes precedence at once, so a
wrong prediction flips to the announced platform on the next board (the row's
`platformStatus` changes from `likely`; clients should label, not pin).

### Platform confidence

`platformConfidence` (on departures and arrivals) says how far to trust a
`likely` platform, from data the row already has: the inbound working's
platform, the CIF booked platform, the operator and the station. No query is
added. First match wins:

| `platformBasis` | Condition | `platformConfidence` | Measured hit rate |
| --- | --- | --- | --- |
| `inbound` | The CIF booked platform exists and equals the inbound platform | `strong` | 97.6% (n = 6,568) |
| `inbound` | Booked differs from the inbound (the inbound is shown) | `standard` | inbound 84.2%, booked 6.5% (n = 1,103) |
| `inbound` | No booked platform to compare | `standard` | |
| `booked` | The station is in `STATION_BOARD_WEAK_PREDICTION_CRS` or the operator in `STATION_BOARD_WEAK_PREDICTION_OPERATORS` | `weak` | 81% or lower (below) |
| `booked` | Anything else | `standard` | |
| any other `platformStatus` | | `null` | |

Platforms are compared after trimming, ignoring ASCII case and otherwise
exactly (`4` and `4A` differ), as the study below compared them.

**The evidence.** A read-only re-derivation of every public departure at ten
London termini and three controls (MAN, BHM, LDS) over 2026-11-26 to
2026-11-28, with the api's own rules, scored against Darwin's final platform
(12,815 evaluable departures at the termini):

- `inbound` agreeing with `booked`: 97.6% right; disagreeing: the inbound is
  right 84.2%, booked 6.5%, so the precedence (inbound first) stands.
- `booked` with no inbound, at the six termini that hide their platforms:
  EUS 65.9%, STP 66.7%, PAD 71.6%, KGX 74.7%, VIC 80.0%, MYB 80.7%. These
  are the default `STATION_BOARD_WEAK_PREDICTION_CRS`.
- `booked` by operator at the termini: Avanti West Coast (`VT`) 61.0%, GWR
  (`GW`) 64.4%, South Western Railway (`SW`) 73.7%, West Midlands Trains
  (`LM`) 74.9%, LNER (`GR`) 75.9%, Chiltern (`CH`) 80.7%, Grand Central
  (`GC`) 33.3% (n = 21). These are the default
  `STATION_BOARD_WEAK_PREDICTION_OPERATORS`. The next lowest, Gatwick
  Express 81.5%, East Midlands Railway 83.0% and Heathrow Express 84.0%, are
  not listed.

**The threshold**: `weak` where the measured hit rate for that basis and
station or operator was 81% or lower, about one wrong in five or worse. The
arrivals board has only `booked` predictions (an arrival's platform is not
predicted from an inbound working) and uses the same lists; the study
measured departures only.

**Caveats.** The `inbound` rates use the inbound's final arrival platform, a
best case: a live check of the board as served (one Saturday night, 32 to 45
rows) scored `likely`/`inbound` at 72% when first shown and 84% just before
the platform was announced, because before the stock arrives the inbound's
Darwin platform is a forecast. So `strong` is a relative grade, not a promise:
keep it labelled as a prediction. The window is three service dates and some
operator samples are small.

### The unit that forms a service: Darwin's live links (DS-914)

The `inbound` basis reads the working that forms a service from
`schedule_turnarounds`, whose links are all timetable inferences (platform
sequence); nothing in it comes from Darwin's own `darwin_associations`. With
`STATION_BOARD_DARWIN_TURNAROUND=on`, a live Darwin next-working (NP) link
(not cancelled, not deleted, newest message when there are several) replaces
the timetable's link for that service and adds one where the timetable has
none. Nothing else changes: the unit's arrival platform is read, vetted and
labelled exactly as above (`likely`, basis `inbound`, never `confirmed`; a
hidden or cancelled arrival is never a source; the service's own public
platform beats it, so a different announced platform overrides the
prediction at once). A unit that terminates and forms the next service
leaves from the platform it arrived at ("stays in platform"); a move to
another platform shows once Darwin announces it. Join (JJ) and divide (VV)
links are not read (over 2026-12-11 they were 2 of 6,428 links).

Read-only measurement on 2026-12-11 (`darwin_calls` and the associations are
kept for the current day and the day before; yesterday's rows were already
pruned, so one day is all there is). Of 6,428 NP links with both calls, the
arriving unit's platform equalled the departure's final platform 96.7% of
the time (3,989 of 4,124 where both are public), at the London termini 98.6%
(821 of 833) against the booked platform's 86.3% (689 of 798), elsewhere
96.3% (3,175 of 3,298) against 92.3% (2,397 of 2,597). Where Darwin's link
and the timetable's inference name different units (153 links) Darwin's was
right 51 of 57 times. 1,854 links (29%) had no timetable link at all and
so no inbound prediction on the board. The final platforms are a best case:
see the caveat above (before the stock arrives its Darwin platform is a
forecast; for arrivals neither confirmed nor arrived it was right 95.6%,
926 of 969).

### What is not predicted: the usual platform

A third basis, the platform a service most often uses here, was considered and
not shipped. The only history of real platforms is `train_movement_events.platform`
(TRUST, since 2026-10-26), and DS writes movement events only for trains it
tracks (`trains`/`tracked_trains`), so for most services there is nothing to
count; Darwin's own calls are kept only some days. A query would be cheap
(`trains` by `(train_uid, service_date)`, then `train_movement_events_trains_id`)
but would answer for almost no row, and a 3-observation majority from
tracked trains only is not reliable. A real platform history table would be
a ds-core change (a pre-aggregated per station and service key table fed by
the full-coverage consumer).

### Licence assumption

Platforms from Darwin are treated as permitted for logged-out display. This is
the owner's decision (2026-11-28), not something verified against the Rail Data
Marketplace terms here. Darwin's own suppression flags are honoured in full:
a platform Darwin says is not for the public is never served.

## How the board is read

Reads, whatever the size, none per row (the departures board; the
arrivals board's differences follow):

1. **Timetable rows**: `search_schedule_calling_point_departures`, the read
   behind the train search and `schedule-departures`: a bounded range scan of
   `schedule_destination_departures_calling_point_idx` (`service_date`,
   `origin_crs`, `scheduled`, `train_uid`) from 15 minutes before now,
   `limit + 40` rows, plus the previous service date's trains still running
   after its midnight when the date is today. Then the trains booked before
   that, for the late ones ("How late trains are found" below).
2. **Darwin**: `darwin_services` by `(uid, ssd)` pairs (index
   `darwin_services_uid_ssd`), then `darwin_calls` by `rid` and the station's
   TIPLOCs (the primary key `(rid, tiploc, wta, wtd, wtp)`), keeping only the
   locations of the newest schedule, as `ds_store::darwin::calls_for_trains`
   does. Only the late trains are looked for by station (below).
   A visit is picked by its working departure minute, else the only call at
   the station.
3. **CIF booked platforms**: `schedule_calling_points_full` by
   `(service_date, uid)` and TIPLOC (its primary key), picked the same way.
4. The station's TIPLOCs (`tiploc_crs_crs_idx`), the names and, if needed, the
   LDBWS board (`station_samples` by primary key). What each service is:
   `schedule_services` by `(service_date, uid)`, its primary key, one read; if
   it fails, only a headcode can tell a bus or ferry.
5. **Inbound workings**, only for the rows on the board (after the cut to
   `limit`) with no public platform of their own, and only when there are
   any: `schedule_turnarounds` by `(service_date, uid)` (its primary key,
   restricted to this station's TIPLOCs as the turnaround location); then the
   inbound trains' Darwin calls with the same statement as step 2 (the inbound
   `(uid, ssd)`, `darwin_services_uid_ssd`, then `darwin_calls`' primary key; never
   a scan by station); with `STATION_BOARD_DARWIN_TURNAROUND` on or shadow, one
   more statement first, `darwin_associations` by `assoc_rid` (its index) for
   those trains' live NP links; then, only for inbound workings Darwin has no platform
   for, the train view's `previous_working_arrivals` (`trains`' unique
   `(train_uid, service_date)`, then `train_movement_events_trains_id`, one
   latest arrival per working). At most three statements, each a key lookup
   over at most `limit` keys.

6. **Loop workings' `via`**, only for the rows kept (after the cut to `limit`)
   that are loops, and only when there are any: one statement,
   `schedule_calling_points_full` by `(service_date, uid)` (its primary key,
   all of each loop's calling points, ordered by `seq`) with `tiploc_crs` by its
   primary key for each point's CRS; the names join the one names read. At most
   `limit` keys, no per-row query.

A DB test runs `EXPLAIN` on the Darwin, booked-platform, turnaround, loop-calls and TIPLOC reads with
sequential scans disabled and asserts the indexes above (`schedule_turnarounds_pkey` for the turnaround read, and no sequential
scan of `darwin_calls` or `darwin_services`).

Rows that have left or are past their hold ("How long a train stays") are
dropped before the cut to `limit`, which late and upcoming trains share. Rows
are ordered by their shown booked time.

### How late trains are found

The timetable read starts 15 minutes back; just after midnight that is on the
date before, read as well. A train booked before that is on the board only if
Darwin still expects it, so Darwin is asked first (`late_rows`):

1. Darwin's public calls at the station's TIPLOCs, booked in the 12 hours
   before the window on the board's date and, for today, the date before, with
   no actual time and a forecast (or "delayed, time unknown"):
   `LATE_DEPARTURES_SQL`, over `darwin_calls_tiploc_ssd_ptd`. For arrivals
   (`LATE_ARRIVALS_SQL`) the calls a train leaves again are found by their
   departure over the same index, up to two hours later for a long stop, and
   the ones it does not leave by their arrival, over
   `darwin_calls_tiploc_ssd_pta_terminating`. Forecasts already past are
   dropped.
2. Those trains' timetable rows at the station, by
   `(train_uid, service_date, scheduled)`, cut to the window by booked time
   (a train can call twice).

They join the rows above before the Darwin and booked reads.

Both indexes are partial ones of ds-core v0.22.8. The live columns are in
neither, so a status update does not rewrite them. **`ds-migrate` v0.22.8 must
have run before this is deployed**: every ds-api service waits at the schema
gate until it has. Then check that both indexes are valid. A build that failed
leaves an invalid one, which is not used: the answer is the same but very slow,
as the read goes through the whole primary key:

```sql
SELECT indexrelid::regclass, indisvalid FROM pg_index
WHERE indrelid = 'darwin_calls'::regclass;
```

Cost on a test database, not production: `EXPLAIN (ANALYZE, BUFFERS)`, warm,
Postgres 16, made-up rows:
900,000 `darwin_calls`, 50,000 `darwin_services` and 500,000 timetable rows over
two dates, at a station with 2,272 trains a day, half of them ending there, at
18:00:

| Read | With the indexes | Without |
| --- | --- | --- |
| Late departures | 1 ms, 1,500 buffers | 51 ms, 10,600 buffers |
| Late arrivals | 5 ms, 4,200 buffers | 97 ms, 21,900 buffers |
| Their timetable rows | under 1 ms, 100 buffers | the same |

On production (Postgres 16.15, 1.63 million `darwin_calls`) without the
indexes: 157 ms for Leeds departures (mostly cached), 818 ms for Clapham
Junction departures and 4.5 s for Leeds arrivals (mostly from disk).

## How the arrivals board is read

The Darwin, booked-platform and TIPLOC reads are the same (a visit is picked
by its working **arrival** minute, `darwin_calls.wta` and
`schedule_calling_points_full.booked_arrival`, else the only call at the
station); there is no LDBWS read. The timetable read is its own, over the same
table, `schedule_destination_departures`, which has one row per
departure-bearing calling point of each train (so a train's last stop, where it
ends, has no row of its own):

- **Calls**: `service_date`, `origin_crs` (the calling point), with an arrival
  (`calling_point_arrival` or its public time) and `can_alight`. A `UNION ALL`
  of two bands, as the departures search reads them: day-0 rows, a range scan
  of `schedule_destination_departures_calling_point_idx` (`service_date`,
  `origin_crs`, `scheduled`) from the first working time that can hold a row on
  the board (a call's arrival is never after its own departure, and a public
  time sits within an hour of the working one, so `scheduled >= from - 1h`
  loses none), and the rows past the date's midnight. For today the previous
  service date's after-midnight rows are read too. The cost is the rest of the
  station's day, not `limit + 40`: up to roughly a thousand index entries at
  the busiest stations. A train's own origin row has no arrival, so a service
  that starts here is never an arrival.
- **Termini**: the trains that end at the station (`destination_crs`),
  `DISTINCT ON (train_uid)`, over the primary key's `(service_date,
  destination_crs)` prefix. **This is the expensive half**: no index leads
  with the arrival time, so it reads every departure-bearing call of every
  train that ends here that day (about 10,000 rows for the busiest
  destination in the sizing of the table's migration) and filters on the
  arrival in the heap. It is the shape `GET /public/trains/arrivals` already
  uses (there with no time bound at all), and it runs once per distinct board
  URL per 20 s behind the cache. If that proves too heavy, the smallest fix
  is a ds-core index on `(service_date, destination_crs,
  destination_arrival_day_offset, destination_arrival)` (a partial index
  `WHERE destination_arrival IS NOT NULL` is enough), after which this read
  becomes a bounded range scan; it is not needed to ship the board, and this
  change adds none.

The rows are then sorted by the arrival shown, cut to `limit + 40` and given
Darwin's and the booked data in the same batched reads as the departures
board. A DB test runs `EXPLAIN` on the two timetable reads with sequential
scans disabled and asserts the indexes above.

## Abuse and load

GET reads are unclassified by the rate limiter, and this route adds no tier.
What caps abuse is the cache (`s-maxage=20`, so a shared cache serves each
distinct URL once per 20 s), `limit` at 30 and the cheap queries above.

## Live data note

When the Darwin Push Port feed stalls, every row falls back to `booked` and a
stalled feed looks like quiet trains. With `STATION_BOARD_LIVE_STALE_NOTE` on,
the response says so:

- `liveDataAvailable` (boolean, always present): `false` when the Darwin
  freshness marker (`ingest_freshness`, source `darwin-pushport`, `fetched_at`:
  the newest Darwin message time, clamped by the writer to its clock plus two
  minutes) is older than `STATION_BOARD_LIVE_STALE_SECS` (900). While the
  clock is inside the quiet window (`STATION_BOARD_LIVE_QUIET_WINDOW`, default
  02:00-03:00 UTC, the feed's normal nightly gap of about 02:08 to 02:48) the
  limit is `STATION_BOARD_LIVE_QUIET_STALE_SECS` (5400) instead.
- `liveDataAsOf` (RFC 3339 UTC, optional): the marker time, so a client can
  say "last live update at HH:MM". Absent with the note off and when there is
  no marker.
- A missing marker (Darwin never reported) is unavailable, but only with the
  note on.
- With the note off, `liveDataAvailable` is always `true` and `liveDataAsOf`
  absent, and the marker is not read.

No row's status, times or platform changes. The marker is one primary-key read
of `ingest_freshness` per board built (not cached: the board itself is cached
at the edge for 20 s and the read is a single-row index lookup). The
`api` role already has `SELECT` on `ingest_freshness`.

## Operating it

| Setting | Default | |
| --- | --- | --- |
| `STATION_BOARD_ENABLED` | `false` | `404` while off. |
| `STATION_BOARD_DARWIN_TURNAROUND` | `off` | `off`, `shadow` or `on` (DS-914). Where the `inbound` working comes from (see "The unit that forms a service"). `off`: only the timetable's `schedule_turnarounds`. `shadow`: serve `off`'s answer, and count how `on` would differ in `station_board_darwin_turnaround_shadow_total{outcome=agree\|differ\|gained\|lost}` (one info log line per board where it would change anything). `on`: Darwin's live next-working link wins. Anything else stops the api at startup. |
| `STATION_BOARD_WEAK_PREDICTION_OPERATORS` | `CH,GC,GR,GW,LM,SW,VT` | Comma-separated 2-character ATOC codes whose `booked` predictions are `platformConfidence` `weak` (above). Unset is the default; set and blank means none; a malformed code stops the api at startup. |
| `STATION_BOARD_WEAK_PREDICTION_CRS` | `EUS,KGX,MYB,PAD,STP,VIC` | Comma-separated 3-letter CRS codes where `booked` predictions are `weak`, with the same rules. |
| `STATION_BOARD_LIVE_STALE_NOTE` | `false` | Turns on `liveDataAvailable` / `liveDataAsOf` (see "Live data note"). Off: always `true`, no `liveDataAsOf`, and the marker is not read. |
| `STATION_BOARD_LIVE_STALE_SECS` | `900` | Seconds of Darwin silence after which live times are unavailable. A positive whole number; anything else stops the api at startup. |
| `STATION_BOARD_LIVE_QUIET_WINDOW` | `02:00-03:00` | The nightly quiet window, `HH:MM-HH:MM` UTC (start inclusive, end exclusive, may wrap midnight). |
| `STATION_BOARD_LIVE_QUIET_STALE_SECS` | `5400` | The longer silence tolerated while inside the quiet window. |
| `STATION_BOARD_NO_BOOKED_PLATFORM_CRS` | empty | Comma-separated 3-letter CRS codes whose booked platform is shown only as `likely` (basis `booked`), never as `booked`; set and blank means none; a bad code stops the api at startup. It defaulted to `VIC,EUS,PAD,KGX,MYB,STP` (booked platform withheld) until the owner decision above; kept for emergency use. |

All of them are in `--print-config-defaults`. The chart values (ds-deploy) are a later
change, after the image that reads them.

**Rollback**: set `STATION_BOARD_ENABLED=false` (or unset it) and restart the
api: the route is `404` again. No migration, no grant and no stored state
change with the switch.

**Grants** (the `api` role, `db-grants.yaml`): `SELECT` on `darwin_services`,
`darwin_calls`, `schedule_destination_departures`,
`schedule_calling_points_full`, `schedule_turnarounds`, `trains`,
`train_movement_events`, `tiploc_crs`, `station_samples`, `stations`, `tocs` and `schedule_services`.
Nothing new is needed (the api already reads them).
