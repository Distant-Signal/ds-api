# Trip planner station groups (DS-638)

A station group is one public CRS standing for several physical stations
that each have a CRS of their own: St Pancras International `STP` over
`SPL` (Thameslink, TIPLOC `STPXBOX`) and `SPX` (the international
platforms, `STPANCI`); Paddington `PAD` over `PDX` (Elizabeth line); Reading
`RDG` over `RDZ` (platforms 4A and 4B). ds-core's `station_crs_groups` holds
them. Without this feature the planner knows only changes inside one CRS, so
a Thameslink to main-line change at St Pancras is not offered. The rules of
ds-core's interchange layer are in its docs/trip-planner-station-groups.md;
this is what the api does with them.

## The switch

`TRIP_PLAN_STATION_GROUPS` (chart value `api.tripPlanStationGroups`, to be
added in ds-deploy) is `off`, `shadow` or `on`; it is read once, at startup,
with the other `TRIP_PLAN_*` settings (`trip_planning::station_groups_mode`).
The default is off, and so is anything unrecognised, with a warning (`false`
and `true`, the values before `shadow`, still mean `off` and `on`). Off, the
planner, the saved-journey checks and the leg check behave exactly as
before. With `on` and the groups table empty or unreadable the planner also
behaves as before, and `fetch_interchange_data` warns.

| Setting | Default | Meaning |
|---|---|---|
| `TRIP_PLAN_STATION_GROUPS` | `false` (off) | `off`, `shadow` or `on` |
| `TRIP_PLAN_STATION_GROUPS_SHADOW_SAMPLE` | `0` | fraction (0 to 1) of `/Trips/plan` requests compared in `shadow`; 0 compares none |
| `TRIP_PLAN_STATION_GROUPS_SHADOW_CONCURRENCY` | `1` | comparisons at once (1 or 2) |
| `TRIP_PLAN_STATION_GROUPS_SHADOW_TIMEOUT_MS` | `3000` | one comparison's time limit (100 to 10000) |

## Shadow mode (DS-937)

`shadow` is the way to see what `on` would change before turning it on. The
served plan is the `off` one in every respect. For the sampled fraction of
requests, after the response body is built, a background task plans the same
request twice on the same cached graph, timetable only (no live overlay, no
leg details): once as served, and once on a copy of the graph's interchange
data with the groups applied (`apply_station_groups`, the same call the
graph build makes for `on`). It then compares the two
(`data::trip_plan_shadow::compare`) and records aggregates.

Bounds: no database access (the cached graph and the in-memory groups
only), at most `..._CONCURRENCY` comparisons at once, none unless a planner
slot is free besides the one it takes (real requests come first), a time
limit, and a failed, panicked or timed out comparison only counts. It never
writes. A sampled request with avoid lists, vias, waypoints, a `TfL` or tram
stop end, transit, an operator rule, `count` or `acrossMidnight` is counted
as skipped (`unsupported`): those searches carry state built from the
graph's own interchange data. `on` also changes the operator-running set
(`running`), which an operator filter reads; the shadow does not cover that.

### Reading the metrics

All carry the `distant_signal_` prefix.

- `api_trip_plan_groups_shadow_total{outcome}`: finished comparisons.
  `same`: same best itinerary and itineraries; `better`: with the groups a
  journey is found, or the best arrives earlier (arrive-by: leaves later),
  or the same time with fewer changes; `worse`: the opposite; `different`:
  same best time and changes, other itineraries (an extra option, say);
  `error` and `timeout`: a plan failed or the comparison ran out of time.
- `api_trip_plan_groups_shadow_skipped_total{reason}`: sampled but not
  compared: `unsupported`, `no_groups` (the table is empty or unread),
  `busy`, `load`.
- `api_trip_plan_groups_shadow_seconds{mode="off"|"on"}`: each search's
  time, from the same request on the same graph, so the p50 and p95 of the
  two are comparable; `api_trip_plan_groups_shadow_ratio` is on over off.
  These are the searches only; they are not `/Trips/plan` latency. They do
  not include the graph build, which `on` pays once per cache entry as
  before.
- `api_trip_plan_groups_shadow_delta_minutes{outcome="better"|"worse"}`:
  how many minutes.
- `api_trip_plan_groups_shadow_member_legs_total{scope="best"|"any"}`:
  comparisons where the groups' best (or any) itinerary has a leg that
  calls at a member CRS (`SPL`, not `STP`): the legs the frontend then
  shows by their member CRS.

Logs: at most one line a minute per outcome other than `same`, with the
origin and destination as asked, `departAfter` or `arriveBy`, the time
rounded down to 30 minutes on the service day's clock, the two best times
and changes. No user, token or address is in reach of the task.

### Rollout

1. Set `TRIP_PLAN_STATION_GROUPS=shadow` and
   `TRIP_PLAN_STATION_GROUPS_SHADOW_SAMPLE=0.02` (a restart; the pod's
   other behaviour does not change).
2. Leave it a few days. Check `skipped_total{reason="no_groups"}` stays 0
   (else the groups table is unread), then the outcomes, the delta
   histograms, the two search-time histograms and the log lines.
3. Decide. A reasonable rule for `on`: no `worse` or `error` outcomes (or
   each `worse` explained from its log line), `timeout` near 0, the `on`
   search p95 within 1.5 times `off`'s, and `better` seen at the group
   stations the groups exist for. Then set `on`.
4. Rollback at any step: unset the value (or set `off`) and restart; nothing
   persists.

## What the flag does

1. **Which groups.** `data::crs_groups` holds the process-wide snapshot,
   read at startup and every five minutes. A graph build waits (at most 15
   seconds) for the first read, so a build right after startup has them. The
   groups change only with a ds-core release (and so a deploy and restart),
   so the snapshot is baked into the graph-cache entry and the 10 minute
   interchange cache; the cache key is unchanged.
2. **`InterchangeData::station_of_crs`** is filled
   (`trip_planning::apply_station_groups`). A change between two members
   costs the boarded TIPLOC's own change time (the MSN): 15 at `STPX` and
   `STPXBOX`, 35 at `STPANCI`, 15 at `PADTON` and `PADTLL`, 7 at Reading 4A
   and 4B; the traveller's `extraChangeMinutes` is added as at any change.
3. **The public CRS widens.** `crs_to_tiplocs["STP"]` also holds `SPL`'s and
   `SPX`'s TIPLOCs, so `from`, `to`, `via`, `avoid`, `avoidStop` and
   `avoidChange` of `STP` cover all three. A member CRS (`SPL`) stays narrow:
   `from=SPL` is the Thameslink platforms only, `avoid=SPX` avoids only the
   international platforms. The same goes for a link that ends at `STP`: it
   lands on every member's TIPLOCs.
4. **Fixed links.** A group's links are one set: a link left from `SPL` can
   be taken from a train that arrived at `STPX`. A link between two members
   of one group (`SPX` to `STP`, walk 1) is dropped: the change time already
   covers the walk.
5. **Arrive-by** (`trip-planner`'s `reverse.rs`) indexes the links by what
   they reach through `station_links_from` of each group and resolves the
   stops a link leaves from through every member, so it finds the same
   plans as the forward searches.
6. **Saved journeys.** `journey_feasibility::required_change` judges a
   change between two members of one group by the boarded TIPLOC's change
   time instead of "no link"; `leg_validation` accepts a call at a member for
   a leg whose origin or destination is the group's public CRS.

## Not changed

- The CSA, RAPTOR and staged searches call the group-aware ds-core functions
  (`sibling_tiplocs`, `links_in_lookup_order`, `fixed_links_from_where`).
- Journeys already planned keep reporting the member CRS they used (`SPL`).
- `shadow` changes nothing served, and adds no route, field or migration.
- No migration, grant or response field changes.

## Tests

`trip_planning::station_group_tests` plans a St Pancras, Paddington and
Reading network with and without the groups (CSA, RAPTOR and arrive-by agree,
the empty-groups data equals the flag-off data);
`station_groups_sqlx_tests` reads the migrated schema;
`crates/trip-planner/tests/differential.rs` keeps covering the flag-off
searches.
