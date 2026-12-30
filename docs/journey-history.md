# Every version of a journey, and what its trains did

A changed journey can be the basis of a Delay Repay claim, so its earlier versions are
kept with what really happened to their trains.

## What is kept

- **The versions** are `journey_revisions` and `journey_revision_legs`
  (`crates/api/src/data/journey_revisions.rs`). A change made in advance rewrites the
  booked plan. Once a train of the plan has live data, or the journey has started or
  broken, a change keeps the plan before it.
- **What the trains did** is `journey_train_records`
  (`crates/api/src/data/journey_train_records.rs`): one row per train per journey, for
  every train in any version of a journey that has an earlier version. A journey with one
  version has none. Its train's rows are held for as long as the journey is.
- **The shared rows** the records are made from (movements, Darwin, timetable) are held by
  ds-workers' prunes for the trains in ds-core's view `journey_version_trains`.

Both tables go with the journey, whichever way it is deleted, and are in the account
export. Only the owner can read them (`GET /Journeys/{id}/revisions`), not a group or a
share link.

## How a record is made

1. When a change keeps a version, each of the journey's trains gets a `following` row with
   nothing in it, in the same transaction. That is what keeps an earlier version's stations
   polled. If it fails, the change still goes through and the next pass writes it.
2. The hourly retention pass (the api's loop, or the `api-maintenance` job) fills in every
   `following` row whose train runs today or has run.
3. It closes a row the day after the train ran, once the train has finished or was
   cancelled and three hours have passed since its last booked stop. Two days after the
   train's date it closes it whatever is known. A closed row is never written again.
4. A train whose shared row has gone before anything was recorded is `not_kept`.

The page reads the live rows for a train still being followed, so it isn't an hour behind.

The same pass gives a version saved before its leg was matched to a train that train, and
corrects one that was matched to the wrong night's run. It does so with records off too.

**A row is found by the leg's `trains_id`, never by train number and date.** A night
train's leg can be dated the day after its train, when the same number runs again.

**Nothing from a station board goes in a record.** Their licence allows 300 days, and a
journey can be kept for longer. `trains.platform`, `planned_platform` and
`skipped_stations` can come from a board, so they are not used. Platforms are Darwin's.

## Switching it on

`JOURNEY_TRAIN_RECORDS_SINCE` is the time from which changes are recorded, such as
`2027-01-08T12:00:00Z`. Unset, nothing is recorded. Set it to when it goes live, on the
api and on the `api-maintenance` job, and then leave it: a change made before it is marked
`rebuilt`, one made after it `recorded`. A value that isn't a time stops both from
starting.

Before it is set:

- ds-core v0.26.0's migrations and grants are applied. The api image needs both anyway:
  the account export reads the table;
- ds-pollers' poller-ldbws that polls the stops of current journeys first is live. An older
  one gives an earlier version's stations the same place in its limit of stops per cycle;
- the api and the `api-maintenance` job run an image that has this.

The first pass also makes records for journeys changed before then, as far as the shared
rows are still there. Unsetting it stops the writing. What is there is still served,
exported and deleted.

## Watching it

`api_journey_train_records_overdue` counts the records still open more than three days
after their train's date. It should be 0. The pass logs a warning when it isn't, which is
the only sign with the `api-maintenance` job, as that has no metrics.
