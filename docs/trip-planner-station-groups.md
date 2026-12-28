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

Bounds:

- On the request's path a sampled request costs a sampling decision, a few
  reads and a spawn. The copy of the interchange data and both searches run
  in the task, on the blocking pool.
- No database access (the cached graph and the in-memory groups only), and
  it never writes.
- Its own gate admits `..._CONCURRENCY` comparisons at once (default 1). The
  gate permit is held by each search's blocking closure, so it is released
  only when the search ends.
- It takes no permit from the planner's slots (`TRIP_PLAN_SLOTS`, which real
  requests and re-plans need and answer 503 without). It only reads their
  free count, without a lock, as a load heuristic: more than one
  in use skips as `load`. The read is approximate by design.
- The time limit is reporting only: a blocking search cannot be cancelled,
  so a search past the limit runs to completion, the comparison counts as
  `timeout`, and the gate stays taken until the search returns (a request
  sampled meanwhile is skipped `busy`).
- A failed, panicked or timed out comparison only counts.

A sampled request with avoid lists, vias, waypoints, a `TfL` or tram stop
end, transit, an operator rule, `count` or `acrossMidnight` is counted as
skipped (`unsupported`): those searches carry state built from the graph's
own interchange data. `on` also changes the operator-running set
(`running`), which an operator filter reads; the shadow does not cover that.

### Reading the metrics

All carry the `distant_signal_` prefix.

- `api_trip_plan_groups_shadow_total{outcome}`: finished comparisons.
  `same`: same best itinerary and itineraries; `better`: with the groups a
  journey is found, or the best arrives earlier (arrive-by: leaves later),
  or the same time with fewer changes; `worse`: the opposite; `different`:
  same best time, changes and departure, other itineraries (an extra
  option, say). With the same arrival and changes, a later departure
  (arrive-by: an earlier arrival) is `better` and the opposite `worse`;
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
  calls at a member CRS (`SPL`, not `STP`) and is not an itinerary the `off`
  plan also has: new exposure to the legs the frontend then shows by their
  member CRS.

Logs: at most one line a minute per outcome other than `same`, and only
when the origin or the destination is in a station group. A line has the
origin and destination as asked, `departAfter` or `arriveBy`, the two best
times (`HH:MM`, `+1d` past midnight) and changes. No time bucket, user,
token or address.

### Rollout

1. Set `TRIP_PLAN_STATION_GROUPS=shadow` and
   `TRIP_PLAN_STATION_GROUPS_SHADOW_SAMPLE=0.02` (a restart; the pod's
   other behaviour does not change).
2. Leave it a few days. Check `skipped_total{reason="no_groups"}` stays 0
   (else the groups table is unread), then the outcomes, the delta
   histograms, the two search-time histograms and the log lines.
3. Decide. A rule for `on`:
   - At least 200 compared requests (`total` summed over `better`, `worse`,
     `same` and `different`), with some `better` at each group station the
     groups exist for (the log lines and `member_legs_total` show which).
   - `skipped_total{reason="no_groups"}` 0, `error` 0, `timeout` near 0.
   - The on-search p95 within 1.5 times off's (and the `ratio` p95 below
     about 2).
   - `worse` is not a blocker by itself: some is correct by design, such as
     the 1 minute walk from the international platforms to `STP` replaced by
     `STPANCI`'s 35 minute change time. Logs are capped at one a minute per
     outcome, so not every `worse` can be read: review the `worse` lines that
     are logged and the `delta_minutes{outcome="worse"}` distribution, and
     look for a large or common delta, or `worse` where no group change time
     explains it.
   Then set `on`.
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

## Deploying the settings (ds-deploy order)

`config_defaults()` lists three env vars the image now reads:
`TRIP_PLAN_STATION_GROUPS_SHADOW_SAMPLE`, `..._CONCURRENCY` and
`..._TIMEOUT_MS`. ds-deploy's `check-config-defaults-chart.py` (`unwired`:
every variable a service reads must be set on its container in at least one
render, or listed in `UNWIRED`) fails the bump to an image that lists them
unless ds-deploy knows them first. Order: a ds-deploy PR first, then the api
bump.

Recommended: wire all three as optional values
(`api.tripPlanStationGroupsShadowSample`, `...ShadowConcurrency`,
`...ShadowTimeoutMs`, set only when given), listed in `UNWIRED` with
`ahead_of_image(value, "ds-api#177")` until the pinned image reads them
(then the entry is removed). The sample value is needed anyway to use the
shadow. Fallback if only the switch is wired for now: list the three with
`no_value("api")` in `UNWIRED`. `api.tripPlanStationGroups` itself takes
`off`, `shadow` or `on`.
