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

`TRIP_PLAN_STATION_GROUPS` (default `false`; chart value
`api.tripPlanStationGroups`, to be added in ds-deploy) turns it on. It is read
once, at startup, with the other `TRIP_PLAN_*` settings
(`trip_planning::station_groups_enabled`). Anything but `true` is off, and
off the planner, the saved-journey checks and the leg check behave exactly as
before. With the flag on and the groups table empty or unreadable the planner
also behaves as before, and `fetch_interchange_data` warns.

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
- No migration, grant or response field changes.

## Tests

`trip_planning::station_group_tests` plans a St Pancras, Paddington and
Reading network with and without the groups (CSA, RAPTOR and arrive-by agree,
the empty-groups data equals the flag-off data);
`station_groups_sqlx_tests` reads the migrated schema;
`crates/trip-planner/tests/differential.rs` keeps covering the flag-off
searches.
