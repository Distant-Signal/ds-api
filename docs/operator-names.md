# Operator display names

Every `operatorName` the api serves (station boards, train detail, line
trains, journey alternatives, regular-journey options, and the `name`s of
`GET /public/trains/search/operators` and `GET /Trips/operators`) comes
from `operator_groups::operator_display_name`:

1. the `tocs` name. `tocs` is filled only from the RDM Knowledgebase feed
   (poller-tocs), which lacks some codes the timetable carries (`LF`, `TW`,
   `QC`, `SJ` on 2026-12-01). A `tocs` name is never overridden.
2. else `crates/api/reference-data/operator-names.csv`, DS's own fallback
   (compiled in; also served as `names` by `GET /Trips/operator-groups`).
3. else `null`; the operator code is still served and a client shows it.

ds-core's `reference-data/extra-toc-codes.csv` is validator-only (it lets
ds-core's own checks accept a code); the api does not read it, so a code
added there still needs a row in `operator-names.csv`.

## Guard

`distant_signal_operator_codes_unnamed{code}` is a gauge of the
`schedule_services` rows, from today on, of each operator code the chain
cannot name (at most 50 codes, refreshed every 30 minutes by every api
process; a code that gains a name goes to 0). Alert when any series is above
0, then add the code to `operator-names.csv`. The same codes are logged as a
warning when the gauge refreshes.
