# Personal data: retention, deletion and export

UK legal audit LEG-4 and LEG-5 (2026-09-27). This page records what happens to each table of personal data when:

- a user deletes their account;
- a user downloads their data;
- data ages out.

Keep it in step with `crates/api/src/data/account.rs` and `crates/api/src/data/retention.rs`, and with the privacy notice.

## Self-service routes

| Route | What it does |
|---|---|
| `GET /public/account/export` (frontend: `/api/account/export`, the "Download my data" link on `/account`) | Returns every row of personal data held about the caller as one JSON file (UK GDPR Arts. 15 and 20). |
| `DELETE /public/account` (frontend: `/account` → "Delete my account") | Deletes the account and all personal data in one transaction (Art. 17). |

The export is `data::account::export_account`. It is sent with `Content-Disposition: attachment` and `Cache-Control: private, no-store`.

- Each row is the table's own columns (snake_case).
- Credentials are left out and listed in the file's `omitted` field:
  - hashed session ids;
  - push encryption keys;
  - hashed link tokens.
- Other group members' names are not included.

The delete route has three guards:

- It needs a logged-in session.
- It needs the JSON body `{"confirm": "delete my account"}` (case-insensitive).
- It needs a same-origin `Origin` or `Referer`. The check is strict, as for `logout`: if both headers are absent, the request is refused. This is on top of the router-wide L4 `reject_cross_origin_cookie_mutation` layer.

The response clears the session cookie. The frontend then clears the chat's browser-only data: the MCP OAuth tokens and the Anthropic key in `localStorage`.

Neither route touches the user's account on the login service (the Authentik that issues their OIDC `sub`: `ds-sso` after the 2026-11 cut-over, [connected-apps.md](connected-apps.md), "Account continuity (removed)") or their Discord account. The UI tells the user to close those separately; the privacy notice tells them to email the operator to have the login service account deleted.

## How deletion works

Every foreign key to `users(id)` has an explicit `ON DELETE` action (migrations `20260927060000` and `20260927060100`). `data::account::delete_account` then does four things:

1. Locks the user row.
2. Leaves every group the user belongs to. This uses the code path of "Leave group" (`groups::remove_member_in_tx`), except that "Leave group" refuses a sole owner (`409` `owner_must_delete`: they delete the group instead) while account deletion deletes the group:
   - For an owned group with other members, ownership passes to the longest-standing admin, or if there is none, the longest-standing member.
   - An owned group with no other members is deleted.
   - The user's shared trains and journeys in that group are removed.
   - The user's follows of journeys shared into that group are removed, and so are other members' follows of the user's journeys there.
3. Deletes share links that point at the user's journeys. `unlisted_links` is polymorphic and has no foreign key to `journeys`. Anyone following those journeys through the link stops following them (`journey_follows` cascades from the link and from the journey).
4. Runs `DELETE FROM users`. Everything else cascades.

The inactive-account sweep (below) uses the same function.

## Per-table behaviour

"Cascade" means the row is deleted with the account. "Export" is the key in the export JSON.

| Table | Personal data | On account deletion | Retention while the account exists | Export |
|---|---|---|---|---|
| `users` | OIDC subject id, name and username (refreshed from the ID token at each login; a login without them keeps the stored ones), IdP groups (no email: the legacy column is dropped by `20261026090000_drop_users_email.sql`), created and last-login times, the usage-analytics choice (`analytics_opt_in`, off by default), the bank holiday division regular journeys skip (`bank_holiday_division`, England and Wales when unset), the extra minutes allowed to change trains (`change_extra_minutes`, 0 when unset; never in logs or metrics) | Deleted | Kept while the account exists. Optional inactive-account deletion is **off by default** (`INACTIVE_ACCOUNT_RETENTION_DAYS`). | `account` |
| `sessions` | Hashed session token, sign-in time, expiry | Cascade | Deleted when expired, hourly: 14 days without use (`session_ttl_days`), and at most 90 days after sign-in (`session_max_age_days`) | `sessions` (without id or token) |
| `oidc_login_state` | PKCE verifier, nonce, CSRF state, return path. Not linked to a user, except for the login before an account deletion: its state has a salted hash of the user id. | n/a | Deleted after 15 minutes | n/a |
| `push_subscriptions` | Push endpoint URL, encryption keys, timestamps (including the last push delivered), a device label worked out from the browser's User-Agent ("Chrome on Android"; the header itself is not kept) | Cascade | Deleted when the push service reports it gone, beyond 20 per user, or when the user has not logged in **and** the subscription has not been renewed for `STALE_PUSH_SUBSCRIPTION_DAYS` (365) | `pushSubscriptions` (without keys) |
| `pinned_lines`, `pinned_stations`, `pinned_operators` | Pins | Cascade | Life of the account | `pinnedLines`, `pinnedStations`, `pinnedOperators` |
| `custom_lines` | User-defined lines | Cascade, which also removes its group grants, so group members lose access | Life of the account | `customLines` |
| `custom_line_group_grants` | Grants of the user's custom line to a group (`granted_by`) | Cascade | Life of the line or group | `customLineGroupGrants` |
| `train_subscriptions` | Tracked trains: date, origin, destination, operator, platform, custom name | Cascade | Deleted `PAST_TRAVEL_RETENTION_DAYS` (548, about 18 months) after `service_date`. A tracked train only journey legs use is also deleted when the last of those legs (or its journey) is removed, unless the user also tracks it on its own. | `trackedTrains` |
| `tracked_train_tickets` | A journey leg's ticket details: the ticket type (single, return, advance, off-peak, season or unknown), the one train company it is valid on (if it is only valid on one), an optional name, whether it came from an Apple Wallet pass and that pass's departure. No price, file or barcode. Rows from before 2026-11 can also hold the free-text operator, ticket type and stations then entered. | Cascade | Kept on the leg's train: deleted with it, or when the owner removes them. A leftover row with no train (only ever left by an older release) is deleted 548 days after its departure date (or the creation date if there is no departure date). | `tickets` |
| `train_notification_state` | Last push sent per tracked train | Cascade | Deleted with its tracked train | `notificationState.trains` |
| `line_notification_state` | Last push sent per pinned line | Cascade | Life of the account | `notificationState.lines` |
| `journeys`, `journey_legs` | Journeys and their legs: stations, dates, time windows, the minutes to get to the station, the timetabled times of the calls picked on a train that calls twice at a station (`booked_departure`, `booked_arrival`, DS-987: not live times; cleared when the leg's train is changed or goes), and each train leg's final arrival delay at its destination and whether the train was cancelled (recorded once the train is over, DS-379), and a copy of the train's timetable (`final_train_uid`, `final_snapshot`, `final_snapshot_at`, DS-643: its stops, platform and that outcome, written once the leg has its train so the leg still shows them after the train's live data is pruned; cleared when the leg's train is untracked or changed) | Cascade | A journey with no leg dated in the last 548 days is deleted, with its share link. A journey made from a regular journey goes sooner: `REGULAR_JOURNEY_RETENTION_DAYS` (off at 0 by default) after its last leg, unless one of its legs has ticket details, one of its trains was cancelled or arrived at least 15 minutes late (the lowest Delay Repay band), or a recorded plan has a leg whose ticket details are still kept or a cancelled or missed leg. Its trains go with it. A train's live state is kept about 30 days, so each retention pass first records the outcome of every leg whose train is over on the leg itself (`data::leg_outcomes`); a leg whose train was pruned before that existed has only the last push sent for it. | `journeys` (legs nested) |
| `journey_revisions`, `journey_revision_legs` | Each journey's booked plan and every change since: trains, stations, booked times, time windows, ticket ids, what happened to each leg | Cascade (via the journey) | Deleted with the journey | `journeys[].revisions` (legs nested) |
| `journey_train_records` | What each train did in a journey with an earlier plan, in its current plan or any before it: the train, its date, and per stop its booked, forecast and actual times, platforms and cancellation (`data::journey_train_records`, [journey-history.md](journey-history.md)). Nothing from a station board. Written only while `JOURNEY_TRAIN_RECORDS_SINCE` is set | Cascade (via the journey) | Deleted with the journey, however old | `journeys[].train_records` (without the journey's id) |
| `journey_breaks` | Times a journey stopped working (cancellation, missed connection, a train marked missed), the alternatives suggested and what was done | Cascade | Deleted with the journey | `journeyBreaks` (each row carries its `public_id`, `b_...`, as well as its numeric `id`) |
| `notification_preferences` | Which kinds of push to send, the delay threshold, the quiet hours (time zone included) and the leave-by settings (on or off, how early, through quiet hours, the morning summary) | Cascade | Life of the account | `notificationPreferences` |
| `notification_holds` | Line and train pushes held for the user's quiet hours: the push text, the line or tracked train, its status and when it was decided | Cascade | Deleted once sent, or dropped when no longer news; at most a day | `notificationState.held` |
| `journey_leg_notification_state` | Last push sent per journey leg | Cascade | Deleted with its leg | `notificationState.journeyLegs` |
| `regular_journey_push_state` | Per journey: the leg and the leave-by time the last leave-by push named, when it was sent, and how many regular-journey pushes it has had | Cascade | Deleted with the journey | `notificationState.leaveBy` |
| `regular_journey_summaries` | The days a morning summary was sent | Cascade | Deleted after 7 days | `notificationState.morningSummaries` |
| `journey_templates`, `journey_template_legs` | Regular journey definitions: stations, target time, plan options, the usual train, the paired return journey, the minutes to get to the station, whether bank holidays are skipped, the date a pause ends, how often it repeats (every few weeks, from which week, or only on chosen dates) | Cascade | Life of the account (never pruned by age) | `journeyTemplates` (legs nested; each row carries its `public_id`, `r_...`, as well as its numeric `id`) |
| `journey_template_skipped_dates` | "Not this date" markers | Cascade (via the template) | Markers dated more than 548 days ago are deleted | `journeyTemplates[].skipped_dates` |
| `journey_template_extra_dates` | Dates a regular journey also runs on (or, for a list of dates, its only ones) | Cascade (via the template) | Life of the template | `journeyTemplates[].extra_dates` |
| `journey_template_day_overrides` | A regular journey's different time on some weekdays: that day's target and usual train | Cascade (via the template) | Life of the template | `journeyTemplates[].day_overrides` |
| `user_away_periods` | Time away: the first and last date, and an optional name for it ("Holiday"). None of the user's regular journeys runs on those dates. | Cascade | Deleted the day after it ends, by the hourly sweep (not switchable); at most 50 kept | `timeAway` (each row carries its `public_id`, `a_...`, as well as its numeric `id`) |
| `groups` | Group name. `created_by` is the creator. | The group survives for other members, and `created_by` becomes NULL. A group the user owned alone is deleted. | Life of the group | `groupMemberships` (name, role, `group_created_by_you`) |
| `group_members` | The user's membership and role | Cascade, after ownership hand-over | Life of the membership | `groupMemberships` |
| `group_trains`, `group_journeys` | Trains and journeys the user shared into a group (`added_by`) | Cascade | Deleted when the user leaves, or with the train or journey | `groupSharedTrains`, `groupSharedJourneys` |
| `journey_follows` | Journeys shared with the user (through a group or a share link) that they follow: which journey, when, and through which group or link (hashed token) | Cascade | Deleted when the user unfollows or leaves the group, when the journey is unshared from the group or deleted, when the link is revoked or regenerated, and by the hourly sweep once the link has expired | `journeyFollows` (journey id, time, group or `link`; no token) |
| `group_invite_links` | Invite links the user created (hashed token) | Cascade | Expire after 7 days. Revoked or expired rows are deleted 30 days later. | `groupInviteLinks` (without token) |
| `unlisted_links` | Share links the user created, and their journey calendar feed link (type `calendar_feed`, hashed token, no expiry; docs/calendar-feed.md) | Cascade, plus any link naming the user's journeys | Revoked or expired rows are deleted after 30 days, and with their journey | `shareLinks` (without token) |
| `delegated_grants` | Apps the user connected on the Connected apps page: client, scopes, created, last-used and revoked times ([connected-apps.md](connected-apps.md)) | Cascade | Revoked after 90 days unused; revoked rows are deleted 365 days after revocation (`DELEGATED_REVOKED_GRANT_RETENTION_DAYS`) | `connectedApps` |
| `delegated_grant_confirmations` | One-time consent tokens (hashed), bound to a session | Cascade, and with the session | Deleted when used, replaced, or 10 minutes after issue (hourly sweep) | `connectedAppConfirmations` (without token or session) |
| `delegated_deletions` | What a connected app deleted: journey id, custom name, dates, stations, train UIDs | Cascade | Deleted after 30 days | `connectedAppDeletions` and `recentlyDeletedJourneys` (the same table; each row carries its `public_id`, `x_...`, as well as its numeric `id`) |
| `journey_idempotency_keys` | `Idempotency-Key`s of requests that save or change a journey or a regular journey, with the saved response | Cascade | Deleted after 24 hours | `journeySaveKeys` |
| `personal_api_tokens` | Personal API tokens the user created: name, scopes, a hint (the token's last 4 characters), the hashed token, and created, expiry, last-used, push-notified and revoked times ([personal-api-tokens.md](personal-api-tokens.md)) | Cascade | Revoked after 90 days unused (`PERSONAL_TOKENS_IDLE_DAYS`) and at expiry (at most 365 days); ended rows are deleted 365 days later (`PERSONAL_TOKENS_REVOKED_RETENTION_DAYS`). The sweep runs only while the feature is on | `personalApiTokens` (without the hash; each row carries its `public_id`, `k_...`, as well as its numeric `id`) |
| `webhook_destinations` | Outbound webhook destinations the user set up: kind, name, address, whether a signing secret or access token is held (encrypted; AES-256-GCM, key ring `WEBHOOK_SECRET_KEYS`), enabled flag, consecutive failures, last success, failure and error, created time | Cascade | Kept until the user deletes the destination or their account | `webhookDestinations` (without the encrypted secret; each row carries its `public_id`, `w_...`, as well as its numeric `id`) |

Apple Wallet passes (`.pkpass`) uploaded to prefill a leg's ticket details are parsed in memory and never stored. (PDF tickets are no longer read, since 2026-11.)

## Settings

All four are on the api (`crates/api/src/data/config.rs`), and are set in the chart as `api.*` in `values.yaml`. The sweep runs hourly, in `session_cleanup_sweep_loop`, every `SESSION_CLEANUP_INTERVAL_SECS`. Setting a value to 0 disables that limit.

| Env var | Chart value | Default | Effect |
|---|---|---|---|
| `PAST_TRAVEL_RETENTION_DAYS` | `api.pastTravelRetentionDays` | 548 | Deletes these after the given number of days: tracked trains (with their ticket details), leftover ticket rows with no train, journeys and template skip markers. |
| `STALE_PUSH_SUBSCRIPTION_DAYS` | `api.stalePushSubscriptionDays` | 365 | Deletes push subscriptions of users who have been absent this long. |
| `INACTIVE_ACCOUNT_RETENTION_DAYS` | `api.inactiveAccountRetentionDays` | **0 (off)** | Deletes whole accounts with no activity for this long (the latest of the last login and the last connected-app grant or personal token activity), no live session, no live connected-app grant and no live personal token, at most 100 per run. |
| `REGULAR_JOURNEY_RETENTION_DAYS` | `api.regularJourneyRetentionDays` | **0 (off)** | Deletes journeys made from a regular journey this many days after their last leg, unless they matter for Delay Repay (see `journeys` above), at most 500 per run. The chart sets 90 once the privacy page says so. |

Using Distant Signal through a connected app (DS-MCP) or a personal token never records a login, so the sweep counts that use as activity: the window runs from the latest of `users.last_login_at`, each grant's `created_at`, `last_used_at` and `revoked_at`, and each token's `created_at`, `last_used_at`, `revoked_at` and `expires_at` (once it has passed, and only if the token was not revoked earlier; a future expiry is not activity). A grant or token that can still be used (not revoked, not expired, not past its idle limit: the same tests the request checks make) protects the account outright. So someone who only uses a connected app gets the full window after the grant's last use, idle revocation or revocation. The stale push subscription rule above still goes by login time alone.

`INACTIVE_ACCOUNT_RETENTION_DAYS` is off by default because the app holds no email addresses, so a user cannot be warned first. Before enabling it (the audit suggests 730), state it in the privacy notice.

The `/account` page says "18 months" and "up to 14 days" (backups). If `PAST_TRAVEL_RETENTION_DAYS` or the backup retention changes, update that copy too: the account, account-deleted and privacy pages, and the delete-account dialog.

## Usage analytics

Not personal data, recorded here because the privacy page describes it.
Design and queries: [usage-analytics.md](usage-analytics.md).

| What | Where | Retention |
|---|---|---|
| Opt-in event counts (`POST /public/events`): one row per London day, event, dimension (route template and enumerated properties) and signed-in or not. No user id, IP address, user agent or session id. | `usage_daily` | Days older than 13 months are deleted by the hourly sweep (`data::usage::prune`, from `retention::prune_personal_data`; not switchable) |
| The same counts, and the always-on feature counters (`distant_signal_api_feature_events_total`), with fixed labels only | Prometheus | Prometheus' own retention (30 days or 25 GB on the cluster) |
| A signed-in user's choice | `users.analytics_opt_in` | With the account; in the export's `account` |
| A logged-out browser's choice, and the offline page's pending count | `localStorage` `ds-analytics-opt-in`, `ds-analytics-offline-pending` (the browser only) | Until cleared |

Turning analytics off stops future counts. Past counts are aggregates with
nothing that links them to a person, so there is nothing to export or delete
for one user; account deletion leaves them.

## Application logs

The api's and the frontend's container logs (requests, errors) can hold an
IP address or a user id. Loki keeps DS application logs for **up to 31 days**
(Ranma-Config's `{namespace="distant-signal"}` retention rule; previously
they fell under Loki's global default of a year). DS-MCP's own logs (the
`ds-mcp` namespace) have the same 31-day rule.
The privacy page says so; keep it in step if that changes.

## The login service

Public login moves from the primary Authentik (`sso.example.com`,
which also runs the operator's own infrastructure) to `ds-sso`, an
Authentik used only for DS (Ranma-Config `docs/specs/ds-public-auth-idp.md`;
the cut-over is in [connected-apps.md](connected-apps.md), "Account
continuity (removed)"). It is run by Ranma-Config, not by the DS chart, and DS reads
only what its ID token carries. For a Discord login it holds a user with
the Discord account id (the source connection), username and display
name, and its event logs (login IP addresses among them), kept for the
privacy notice's `SSO_LOG_RETENTION` (`frontend/lib/legal.ts` in
Distant-Signal/distant-signal). DS no longer stores a Discord account id
(`users.discord_id` is not read or written, and ds-core clears and then
drops it). Deleting a DS account leaves the `ds-sso` user: the operator
deletes it on request (the privacy notice says to email).

## Schedule feed SFTP server logs

The schedulefeed pod's SFTP server (SFTPGo, [schedule-feed-sftp.md](https://github.com/Distant-Signal/ds-deploy/blob/main/docs/schedule-feed-sftp.md))
is open to the internet. Its log holds the source IP of every connection, any
username tried, and what was transferred; IPs are personal data when the
client is a person. Lawful basis: legitimate interests (securing the one
public-facing service, and evidencing what the timetable supplier delivered).
Loki keeps these lines in three tiers (Ranma-Config `logging.yaml`, Alloy's
`audit` stream label and Loki's `retention_stream`, per Ranma's
`docs/specs/sftp-audit-observability.md`):

| Lines | Retention | Why |
|---|---|---|
| Connections that never authenticate (scanners), and everything else in the container's log without an audit label | 31 days (the distant-signal namespace rule) | No reason to keep strangers' addresses |
| Failed logins with a username, and defender bans (`audit="sftp-security"`) | 90 days | Long enough to see slow brute force and investigate an incident reported weeks later |
| Successful logins, uploads and file commands, and schedule-ingest's `schedule_ingest::audit` decision lines (`audit="sftp-delivery"`) | 400 days | A year of deliveries plus a month for an annual supplier review or a dispute; in practice only the supplier's own addresses |

Not stored at all: Alloy drops the kubelet's liveness-probe connections and
"failed to accept" lines from the pod network (10.42.0.0/16), and SFTPGo's
event-manager debug reloads, before they reach Loki.

The schedule-ingest decision line and the `schedule_feed_ingests` /
`corpus_deliveries` rows hold file names, sizes and hashes only, no personal
data. The privacy page's "Connections to our file-transfer server" entry
states the three periods; keep it in step if they change.

## Backups

Deleted or pruned data can stay in backups for **up to 14 days**. The account, account-deleted and privacy pages and the delete-account dialog say so (decided 2026-09-30).

- The daily `pg_dump` is age-encrypted and kept for 7 days (Ranma-Config `distant-signal.yaml`).
- The chart's point-in-time recovery (`postgresql.pgbackrest.enabled`; [postgres-pitr.md](https://github.com/Distant-Signal/ds-deploy/blob/main/docs/postgres-pitr.md)) keeps WAL and backups in an encrypted pgBackRest repository: a weekly full backup, daily differentials, and `repo.retentionFullType: time` with `retentionFull: 7`. That keeps whatever is needed to restore to any moment in the last 7 days, which includes the weekly full backup taken before that window. So a row deleted just after a full backup stays in the repository until the next-but-one full backup expires it: up to about 14 days.

If either retention changes, keep the 14-day figure (or a shorter one) true, and update the pages above.
