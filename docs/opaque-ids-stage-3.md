# Opaque ids, stage 3: refusing numeric ids (DS-534)

`API_REJECT_NUMERIC_IDS=true` makes the api refuse a numeric id in a path,
body or query, for every family with an opaque id. Off by default; the
behaviour is in `docs/api-changelog.md` (2026-11-29). The chart sets it
through `api.extraEnv`.

## Before enabling

1. Check `distant_signal_legacy_id_requests_total` (every `kind`) has been
   flat at zero for 30 days, as the changelog's stage entries require.
2. Message DS-MCP first: from the moment it is on, a numeric id in a request
   is a `400` there.
3. Check the website's pinned build sends opaque ids only.

## Enabling and watching

Set `API_REJECT_NUMERIC_IDS=true` and restart. `distant_signal_api_reject_numeric_ids`
is `1`. Each refused request still increments the legacy-id counter for its
`kind`, so a non-zero `increase()` after enabling names a client still sending
numbers.

## Rollback

Unset the value (or set `false`) and restart. Nothing is stored differently.
