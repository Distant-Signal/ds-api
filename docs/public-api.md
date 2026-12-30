# Public read API

Distant Signal serves a small, anonymous, read-only JSON API on the main
site, `https://ds.cursed.solutions`. Its line status routes use the same
paths and response shape as TfL's Unified API `Line` and `StopPoint`
routes, so a client written for those can read Distant Signal's lines
too. It is Distant Signal's own service: independent and unofficial, and
not an endpoint of TfL, National Rail or anyone else.

No sign-in, cookie or key is used. Every caller gets the same answer: a
signed-in visitor's private custom lines never appear here. Requests are
rate limited per IP address. Only `GET` and `HEAD` are accepted; any
other method is answered `405`, and any path not listed below `404`.

## Routes

| Path | Answer | Cached for |
| --- | --- | --- |
| `/Line/Mode/{modes}/Status` | Current status of every line of the given modes | 30 s |
| `/Line/{ids}/Status` | Current status of the given lines | 30 s |
| `/StopPoint/{crs}/Disruption` | Disrupted lines calling at a station | 30 s |
| `/Line/{id}/Status/{from}/to/{to}` | A line's status history | 60 s |
| `/Line/{id}/Stats/{from}/to/{to}` | Daily sample statistics | 60 s |
| `/Line/{id}/Stats/HalfHourly/{from}/to/{to}` | Half-hourly statistics | 60 s |
| `/Line/{id}/Stats/Hourly/{from}/to/{to}` | Hourly statistics | 60 s |
| `/Line/{id}/Stats/SixHourly/{from}/to/{to}` | Six-hourly statistics | 60 s |
| `/Line/{id}/Stats/Coverage/{from}/to/{to}` | Daily coverage statistics | 60 s |
| `/Line/{id}/Stats/Coverage/HalfHourly/{from}/to/{to}` | Half-hourly coverage statistics | 60 s |

- `{modes}`: comma-separated, from `national-rail`, `tube`, `dlr`,
  `overground`, `elizabeth-line`, `tram`.
- `{ids}`, `{id}`: line ids as the site uses them (`wcml`,
  `tfl-victoria`), lower case; `{ids}` is comma-separated.
- `{crs}`: a three-letter station code (`EUS`).
- `{from}`, `{to}`: a date (`2026-11-01`) for the daily routes, an
  ISO 8601 instant with an offset (`2026-11-01T00:00:00Z`) for the rest.
- `?detail=true` on the two status routes adds each status's
  `disruption`. No other query parameter is read.
- `noTrains` on a line's current status: its published timetable has no
  trains for it today, though `lineStatuses` may still say "Good Service".
  `{"date": "2027-01-06", "nextDate": "2027-01-09", "buses": false}`:
  `nextDate` is the next day with trains, when known, and `buses` whether
  buses run along at least part of the line. Absent doesn't mean that trains
  run: we may not have the timetable. It is about the line, not its
  stations, where other lines' trains may call.

The cache time is the `s-maxage` in `Cache-Control`; a cache may serve a
stale copy while it refreshes for another 30 s (status) or 300 s
(history and statistics). Errors are sent `no-store`. A `503` or `429`
carries `Retry-After`. Any site may read the answers from a browser
(`Access-Control-Allow-Origin: *`).

The api changelog (`docs/api-changelog.md`) records changes to these
shapes.
[actual-vs-estimated-times.md](actual-vs-estimated-times.md) lists which time
fields are actual, estimated or booked.

## Station board (api route, off by default)

The api also has `GET /public/stations/{crs}/board`: a station's next
departures with live times and platforms, behind `STATION_BOARD_ENABLED`
(`404` while off). It is the api's own shape (an object, not TfL's array) and
is not one of the routes the site's proxy lists above until the website uses
it. Its credit is the body's `attribution`; it is cached 20 s. A platform
Darwin hides from the public is never served, and at the London termini a
booked platform never is. Platforms from Darwin are treated as permitted for
logged-out display (the owner's decision, 2026-11-28). See
[station-board.md](station-board.md).

## Island of Ireland routes (api routes)

The api's own routes under `/public/island-of-ireland/`, read by the website's
Irish Rail pages and by DS-MCP. They are the api's shapes (camelCase), not
TfL's, and are not among the routes the site's proxy lists above. Rate
limited like the rest; errors are plain text.

| Path | Answer | Cache-Control |
| --- | --- | --- |
| `/public/island-of-ireland/stations` | The station catalogue, or a search of it | `public, max-age=3600` |
| `/public/island-of-ireland/lines` | The line catalogue | `public, max-age=3600` |
| `/public/island-of-ireland/stations/{id}/departures` | A station's live departure board | none |
| `/public/island-of-ireland/stations/{id}/arrivals` | The same live board read by arrival | none |
| `/public/island-of-ireland/trains/{trainCode}/{date}` | One train's board history | `no-store` |

- `network` (`stations`, `lines`): `republic-of-ireland` or
  `northern-ireland`; anything else is `400`.
- `q` (`stations`; `search` is the same parameter): a name or code. Case,
  accents and punctuation are ignored (`dun laoghaire` finds Dún
  Laoghaire). The matches come best first: an exact code (the live
  `StationCode` or the catalogue `id`), an exact name, a name prefix, a
  live code prefix, a name containing the text, then the source's own name
  (`rawName`); within a tier by name. `limit` caps the matches (default 50,
  at most 200). Absent or blank, the whole catalogue in name order, as
  before. `network` still filters.
- `envelope=true` (`stations`, `departures`): answer an object with the
  `attribution` instead of a bare array (below). The default shapes are
  unchanged.
- `{id}`: a catalogue station id (`7020IR2162`, from `stations`), read as
  its `liveCode`, or a live `StationCode` (`CNLLY`).

`stations` rows are `{id, name, network, latitude, longitude, liveCode,
rawName}`; only a station with a `liveCode` has a board. With
`envelope=true`: `{attribution, stations}`.

`departures` is a bare array of `{trainCode, origin, destination,
scheduledArrival, scheduledDeparture, expectedArrival, expectedDeparture,
lateMinutes, status, dueInMinutes, trainDate, originTime, destinationTime,
lastLocation}` plus `scheduledArrivalAt`, `scheduledDepartureAt`,
`expectedArrivalAt` and `expectedDepartureAt`. The `HH:MM` strings are
Irish local time with no date, as the feed sends them; the `...At` fields
are the same times as RFC 3339 instants with the local offset
(`2026-07-01T10:30:00+01:00`; Europe/Dublin, Northern Ireland's
Europe/London, which keep the same offsets), read against the time the
board was polled: a time just after midnight on a board polled before it is
the next day's. A time that is absent, the feed's `00:00` (which it sends
for "no time": a train due at exactly midnight cannot be told from none) or
in the hour the clocks skip has a `null` instant. The `HH:MM` fields are
unchanged. With `envelope=true`: `{polledAt, attribution, departures}`.

`arrivals` is always `{polledAt, attribution, arrivals}`; each arrival is
`{trainCode, origin, destination, scheduledArrival, expectedArrival,
scheduledArrivalAt, expectedArrivalAt, lateMinutes, status, dueInMinutes,
trainDate, originTime, destinationTime, lastLocation}`, with the same
meanings. It lists the trains of the same board sample that have an arrival
time (a train that starts at the station has none, so is not listed), by
expected arrival (else the booked one), then booked arrival, then train
code. `lateMinutes` is the feed's one figure, for the train as a whole.

Both boards carry `X-Polled-At` (when the board was polled, RFC 3339) and
`Last-Modified` (the same instant): the board is a sample, so state its age.
`404`: the station has no `liveCode`, or no board has been collected for the
code yet. `200` with an empty list: the board was collected and shows
nothing right now.

Their data is Iarnród Éireann's realtime feed, which has no published
licence and is provided as is; the station and line catalogues come from
the National Transport Authority's GTFS timetable (CC BY 4.0) and, for
Northern Ireland, Translink's data via OpenDataNI (Open Government Licence
v3.0). Republish the credits with the data.

## Attribution

Each response of the TfL-shaped routes is a bare JSON array, as TfL's is, so
the credits travel on each element: `attribution` is an array of `{licence,
text}`. Republish the `text` with the data. `licence` is an SPDX-style id.
The island of Ireland routes above send theirs on the arrivals body, and on
the stations and departures bodies with `envelope=true` (their default bare
arrays cannot carry it, and keep their shape):

| `licence` | Used for |
| --- | --- |
| `LicenseRef-RDM-Data-Sharing-Agreement` | National Rail lines: "powered by NationalRail (Train Information Services Ltd)", and on a status "Incidents from the Knowledgebase, published by Rail Delivery Group" |
| `LicenseRef-TfL-Transport-Data-Service` | TfL lines, and a National Rail line's `tflStatus`: "Powered by TfL Open Data" |
| `LicenseRef-Irish-Rail-Realtime` | Iarnród Éireann's live boards: "Live Irish Rail data from Iarnród Éireann, provided "as is"." |
| `CC-BY-4.0` | The Irish station and line catalogue (Republic of Ireland): the National Transport Authority's GTFS timetable, "Irish Rail timetable data © National Transport Authority, licensed under CC BY 4.0 (https://creativecommons.org/licenses/by/4.0/). The GTFS data is provided "as is", without warranty of any kind" |
| `OGL-UK-3.0` | The Northern Ireland station and line catalogue: "Contains public sector information licensed under the Open Government Licence v3.0 (https://www.nationalarchives.gov.uk/doc/open-government-licence/version/3/). Translink data from OpenDataNI" |

Every response also carries `Link: </attribution>; rel="license"`,
the site's page of data sources and licences (the island of Ireland routes
send it on every answer, errors included).

## Feeds

Atom feeds of line status changes and incidents, per line, per operator
and for the whole network, are at `/api/feeds/...`, with the same credits
in `<rights>`: see `docs/feeds.md`.

## Example

```sh
curl https://ds.cursed.solutions/Line/Mode/national-rail/Status
```

```json
[
  {
    "$type": "DistantSignal.LineStatusReport",
    "id": "wcml",
    "name": "West Coast Main Line",
    "modeName": "national-rail",
    "operators": ["VT"],
    "computedAt": "2026-11-03T09:00:00+00:00",
    "lineStatuses": [{ "statusSeverity": 10, "statusSeverityDescription": "Good Service", "...": "..." }],
    "upcoming": [],
    "attribution": [
      {
        "licence": "LicenseRef-RDM-Data-Sharing-Agreement",
        "text": "powered by NationalRail (Train Information Services Ltd)"
      },
      {
        "licence": "LicenseRef-RDM-Data-Sharing-Agreement",
        "text": "Incidents from the Knowledgebase, published by Rail Delivery Group"
      }
    ]
  }
]
```

## How it is served

The frontend's route handlers `frontend/app/Line/[...path]/route.ts` and
`frontend/app/StopPoint/[crs]/Disruption/route.ts` (shared code in
`frontend/lib/tflPublicApi.ts`) check the path against the list above,
segment by segment, and fetch the api's route of the same path with no
cookie and no `Authorization`, sending only `X-Real-IP`. The site's own
pages read these routes from the api directly, as before.
