# Trip planner timetable snapshot

`crates/api/src/data/planner_snapshot.rs` builds one structure holding every
published service date's planning inputs (calling points as shared blocks,
services, each transit network's feed) so a date's graph is a filter over it
instead of a per-date Postgres read. The module's doc is the design; this is
the operator's page for the two settings that decide how often it is rebuilt.

A full build runs `schedule_calling_points_full` once per service date (about
72 dates in production, at most 128), about 490k rows each. It is the
expensive part: keep full builds to one per schedule publish.

## Settings

| Env | Default | What |
|---|---|---|
| `TRIP_PLAN_SNAPSHOT_ENABLED` | `false` | Build, store and use the snapshot (unchanged). |
| `TRIP_PLAN_SNAPSHOT_MAX_AGE_SECS` | `86400` | How old the snapshot's inputs may be before it is read again with no new marker. Not the graph cache's `TRIP_PLAN_GRAPH_CACHE_MAX_AGE_SECS` (6 hours): graphs still rebuild on that, from the installed snapshot. |
| `TRIP_PLAN_SNAPSHOT_SPLIT_VERSION` | `false` | Version the snapshot as a rail part and a transit part (below). Off, the version, and so every build, is exactly what it was. |

ds-deploy values that would expose them (a ds-deploy change, after the image
that reads them): `api.tripPlanGraphCache.snapshotMaxAgeSecs` and
`api.tripPlanGraphCache.snapshotSplitVersion`, beside the existing
`api.tripPlanGraphCache.snapshot`. Until then `api.extraEnv` sets either.
The max age needs no value: its default applies as soon as this image runs.

## Why a longer age is safe, and its one risk

The marker the snapshot is keyed by moves on the latest completed
`schedule_reference_publishes.completed_at` (written only once every product
of a delivery has published) and each transit feed's activation. With an
unchanged marker the calling points, services and feeds the snapshot reads
are unchanged, so an age-based rebuild reproduces the same snapshot (builds at
01:00, 04:03, 10:05 and 16:07 on 2026-11 production were identical).

The risk: a publish cycle in which one product failed writes no marker, yet
the calling points may already have landed. The snapshot built under the old
marker can then lag them for up to the max age (24 hours, previously 6), and
graphs built from it are cached for the graph cache's max age on top.
`schedule-reference` retries the failed product on its next cycle; the marker
then moves and the snapshot rebuilds at once. Lower the max age to narrow the
window.

## Split version

Off, a transit feed activation (TfL feeds daily around 04:00, Metrolink about
03:30) moves the marker and rebuilds everything, re-reading every rail date.
On, the version is `rail part x transit part`: a transit-only change keeps
the installed snapshot's `calls`, `blocks`, `trips` and `services` (and so its
`start`/`days` span) and reads only each network's feed over that span. The
max age counts from when the rail half was read, so reuse never carries it
past the limit. A process with no installed snapshot and no stored row for the
new version builds in full. The rail half is tagged in the stored row
(`rail_version`, `rail_built_at`, absent with the split off).

## Metrics

- `distant_signal_planner_snapshot_builds_total{reason}`: `version` (the
  marker moved or nothing was installed), `age` (a stored snapshot for the
  same version aged out), `transit_only` (split version only: rail half
  reused). Registered at 0.
- `distant_signal_planner_snapshot_date_loads_total`: service dates whose
  calling points a build read. A full build adds one per date; a transit-only
  build adds none. `rate()` of this is the IO the snapshot costs.
- `distant_signal_api_trip_plan_snapshot_total{outcome}`, `..._seconds{phase}`,
  `..._bytes`, `..._calls`: as before.
