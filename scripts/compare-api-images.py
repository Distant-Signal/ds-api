#!/usr/bin/env python3
# ruff: noqa: T201  # a CLI: its report is stdout
"""Compare the answers of two api images to the same requests.

  uv run --no-default-groups scripts/compare-api-images.py OLD NEW --seed SEED.sql

For a change that must not alter any answer, such as the move from chrono to
jiff (docs/superpowers/specs/2026-12-24-chrono-to-jiff-design.md, section
5.2, in Distant-Signal/distant-signal). SEED is that repository's
frontend/e2e/fixtures/seed.sql.

When to run it: after the pull request that takes a ds-core release with
converted types has merged, and before the deploy request, which links the
run. OLD is main's image from just before that merge and NEW the one from just
after it, so that a deliberate change merged in between does not show. If the
pull request changes an answer on purpose, the run fails on it: say in the
deploy request which differences are meant.

Each side gets its own Postgres (migrated and seeded), Valkey and api, one
after the other, then the same requests one at a time. The clock is stopped
at the same moment for both, by libfaketime preloaded in the api and Postgres
containers (nowhere else is it used). Each run does this at every moment in
MOMENTS: an ordinary day, and around both clock changes.

What is compared: the status, every header but those in IGNORED, and the
body, with random ids and tokens replaced by the order they first appear in.
The one difference allowed is the parser's own wording in a 400 for a
malformed date or time (Request.malformed). It fails (exit 1) on:

- any other difference;
- a status that is not the one the request expects, on the new side, so a
  list that no longer fits the seed cannot pass by comparing errors;
- an answer without what the request says it has (Request.has), on either
  side, so two empty lists cannot pass;
- a handler that panicked (`api_handler_panics_total`), on the new side.

What only the old image got wrong is printed but not counted: OLD, often the
live image, can be from before a fix that NEW has. That is an unexpected
status where NEW has the expected one (and what the request says it has), or
a panic. Read NEW's answer there: it was compared with nothing.

Compare an image with itself to see that the comparison is quiet. With the
clock stopped, Postgres's own timeouts may not fire: each request has a time
limit here instead. Rows written at one frozen moment tie when sorted by
time, so a difference in order alone may be a tie. NOT_COVERED names what no
request here reaches.

Needs docker or podman (`--engine`), on Linux: the containers use the host's
network, on free loopback ports. An image must be one of ours, by digest: it
is built on and run. `--local-images` allows any, for trying the comparison on
an image made to differ. Stdlib only. Exit 2: the images were refused, or the
stack did not start.
"""

import argparse
import difflib
import hashlib
import http.client
import json
import re
import secrets
import socket
import subprocess
import sys
import threading
import time
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass, field
from datetime import UTC, date, datetime, timedelta
from email.utils import format_datetime
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import override
from zoneinfo import ZoneInfo

POSTGRES = "docker.io/library/postgres:18@sha256:edb0c08dc33befd0262ab3b5cf1c4f3f8cfd8b09e88c05b45adee29d6761ddb6"  # noqa: E501  # one reference
VALKEY = "docker.io/valkey/valkey:8.1.10-trixie@sha256:640c5e62cea04b6d6f2084232651d0cc70362d31f4f805e7be94dbed6855e8f2"  # noqa: E501  # one reference
# At least as new as the ds-core release of both images, or the run is refused.
# The pull request that bumps ds-core moves it (a unit test compares them).
MIGRATE = "ghcr.io/distant-signal/images/ds-migrate:v0.22.10@sha256:69fa208ee1e1471ed5ad5e9cc0a8f7cc78f205ba4e0eac564fb830bd912c91cc"  # noqa: E501  # one reference
API = re.compile(
    r"ghcr\.io/distant-signal/images/api(:\w[\w.-]{0,127})?@sha256:[0-9a-f]{64}",
    re.ASCII,
)
CORE_VERSION = "org.distant-signal.core-version"
FAKETIME = "/usr/lib/x86_64-linux-gnu/faketime/libfaketimeMT.so.1"
ORIGIN = "http://127.0.0.1:3000"
PANICS = "distant_signal_api_handler_panics_total"

# Parts of a second, as a time with none, or with a last digit that is not 0,
# reads the same however trailing zeros are written.
MOMENTS = {
    "an ordinary day": datetime(2026, 11, 18, 10, 0, 0, 120450, tzinfo=UTC),
    "the day before the clocks go back": datetime(
        2026, 10, 24, 12, 0, 0, 500000, tzinfo=UTC
    ),
    # 00:30 on the 25th in London.
    "the night the clocks go back, before midnight UTC": datetime(
        2026, 10, 24, 23, 30, 0, 123456, tzinfo=UTC
    ),
    # 01:30 in London, for the first time that night.
    "the hour that comes twice": datetime(2026, 10, 25, 0, 30, tzinfo=UTC),
    # The same 01:30, an hour later.
    "the second pass of that hour": datetime(2026, 10, 25, 1, 30, tzinfo=UTC),
    "the day before the clocks go forward": datetime(
        2027, 3, 27, 12, 0, 0, 10, tzinfo=UTC
    ),
    # 02:05 in London: 01:00 to 02:00 was skipped.
    "just after the clocks go forward": datetime(2027, 3, 28, 1, 5, tzinfo=UTC),
}

# What the list of requests leaves out, by name, as of 2026-12-25. A route is
# without `/public`. Test a change to the times of one of these in another way.
NOT_COVERED: Mapping[str, Sequence[str]] = {
    "outside the api's own answers": (
        "push payloads, which ds-workers writes",
        "background loops: the plan sweep, making regular journeys, retention",
        "old and new builds reading each other's rows (each has its own database)",
        "the personal token listener: GET /me, GET /status, GET /openapi.json",
        "the delegated listener",
    ),
    "needs another service, or is off in this stack": (
        "GET /auth/login",
        "GET /auth/callback",
        "POST /auth/backchannel-logout",
        "POST /notifications/subscribe",
        "GET /account/webhooks",
        "POST /account/webhooks",
        "PATCH /account/webhooks/{id}",
        "DELETE /account/webhooks/{id}",
        "GET /account/connected-apps/{client}/consent",
        "POST /account/connected-apps/{client}",
        "POST /delegated-grants/revoke",
        "POST /admin/users/revoke-sessions",
        "GET /account/connected-apps-notice (it says there is none)",
    ),
    "the seed has nothing it would answer with": (
        "POST /Journeys/{journey_id}/replan/accept",
        "POST /Journeys/{journey_id}/legs/{leg_id}/ticket/pkpass",
        "wallet passes and their prefill tokens",
        "a reopened break",
        "arrivals and first and last trams of other transit networks",
    ),
    "sends and answers no time": (
        "the other DELETE routes",
        "PUT /Journeys/{journey_id}/operator-filter",
        "PUT /Journeys/{journey_id}/station-buffer",
        "PUT /Journeys/{journey_id}/suggestions-muted",
        "PUT /groups/{id}",
        "PUT /preferences/analytics",
        "PUT /preferences/bank-holiday-division",
        "PUT /preferences/change-time",
        "PUT /preferences/pinned-lines",
        "PUT /preferences/pinned-lines/{line_id}/alerts",
        "PUT /preferences/pinned-operators",
        "PUT /preferences/pinned-stations",
        "PATCH /Train/{tracking_id}",
        "POST /Train/{tracking_id}/name",
        "POST /groups",
        "POST /groups/{id}/members/{member}/demote",
        "POST /groups/{id}/members/{member}/promote",
        "POST /groups/{id}/transfer-ownership",
        "POST /auth/logout",
        "POST /auth/logout-everywhere",
        "GET /auth/session",
        "POST /lines",
        "GET /lines/{id}",
        "PUT /lines/{id}",
        "GET /ready",
        "GET /version",
        "POST /auth/sessions/revoke-others",
        "POST /events",
        "GET /JourneyTemplates/station-buffer",
        "GET /Trips/operator-groups",
        "GET /Trips/operators",
        "GET /health",
        "GET /metrics",
        "GET /island-of-ireland/lines",
        "GET /notifications/vapid-public-key",
        "GET /preferences/analytics",
        "GET /stations/codes",
        "GET /stations/index",
        "GET /stations/nearby",
        "GET /stations/{crs}/accessibility",
        "GET /tfl/stops",
        "GET /tfl/stops/by-crs",
        "GET /tfl/stops/ids",
        "GET /tfl/stops/rail-crs",
        "GET /tocs",
        "GET /tocs/all",
        "GET /trains/search/operators",
        "GET /transit/rail-links",
        "GET /transit/{network}/stops",
    ),
}

# Every other header is compared. `date` is checked against the stopped clock
# instead. `connection` says how the socket ends, which depends on whether the
# request's body had arrived when a handler that ignores it answered.
IGNORED = frozenset({"connection", "date"})
REQUEST_SECONDS = 60
START_SECONDS = 180
MAX_DIFF_LINES = 400

# The session tokens the seed stores the hashes of.
SESSIONS = {
    "owner": "qhE59Tg8RipXqulYsgOav1p46-YsflwgjQxMa1K5lKY",
    "miss": "fixture-miss-session-token-0123456789abcdef",
    "friend": "fixture-friend-session-token-0123456789abcdef",
    "pruned": "fixture-pruned-session-token-0123456789abcdef",
}

RANDOM = re.compile(
    r"\b[a-z]+_[0-9a-f]{32}\b"  # an opaque id
    r"|\bdsp_[0-9A-Za-z]{38}\b"  # a personal token
    r"|\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b"
)

# What chrono and ds-time say of text they cannot read.
WORDING = re.compile(
    "input contains invalid characters"
    "|premature end of input"
    "|input is out of range"
    "|input is not enough for unique date and time"
    "|trailing input"
    "|no possible date and time matching input"
    r"|expected a date such as 2026-12-24(?!T)"
    "|expected a date and time with an offset, such as 2026-12-24T10:00:00Z"
    "|expected a date and time such as 2026-12-24T10:00:00"
    "|expected a time such as 10:00:00"
)


# What the seed has no rows of: ten days of history for two lines, across
# London's midnights, and a line's trains for a day, one of them overnight.
MORE_ROWS = """
INSERT INTO line_status_daily_stats
  (line_id, day, sample_cycles, total, delayed, cancelled, skipped, running_count,
   delay_minutes_sum)
SELECT line, (now() AT TIME ZONE 'Europe/London')::date - n, 10, 100 + n, 5, 1, 2, 97,
       120.5
FROM unnest(ARRAY['lner-ecml', 'c2c']) AS line, generate_series(0, 10) AS n;
INSERT INTO line_status_daily_coverage_stats
  (line_id, day, resolved_windows, total, delayed, cancelled, skipped, running_count,
   delay_minutes_sum)
SELECT line_id, day, sample_cycles, total, delayed, cancelled, skipped, running_count,
       delay_minutes_sum
FROM line_status_daily_stats;
INSERT INTO line_status_half_hourly_stats
  (line_id, half_hour_start, sample_cycles, total, delayed, cancelled, skipped,
   running_count, delay_minutes_sum)
SELECT line, date_trunc('hour', now()) - n * interval '30 minutes', 2, 10 + n % 7, 1, 0,
       0, 9, 4.5
FROM unnest(ARRAY['lner-ecml', 'c2c']) AS line, generate_series(0, 480) AS n;
INSERT INTO line_status_half_hourly_coverage_stats
  (line_id, half_hour_start, resolved_windows, total, delayed, cancelled, skipped,
   running_count, delay_minutes_sum)
SELECT line_id, half_hour_start, sample_cycles, total, delayed, cancelled, skipped,
       running_count, delay_minutes_sum
FROM line_status_half_hourly_stats;
INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence)
VALUES ('CMPFST', 'FST', 'London Fenchurch Street', '00000', 0),
       ('CMPBKG', 'BKG', 'Barking', '00000', 0);
INSERT INTO schedule_line_population (line_id, service_date, population)
SELECT 'c2c', (now() AT TIME ZONE 'Europe/London')::date + n, (
  SELECT jsonb_agg(jsonb_build_object(
    'uid', uid, 'operator_atoc', 'CC', 'train_status', 'P', 'scope', 'line',
    'direction', 'down', 'run_first_crs', 'FST', 'run_last_crs', 'BKG',
    'line_due', jsonb_build_object('time', dep, 'day_offset', 0),
    'calling_points', jsonb_build_array(
      jsonb_build_object('tiploc', 'CMPFST', 'kind', 'Origin', 'booked_arrival', NULL,
        'booked_departure', dep, 'public_arrival', NULL, 'public_departure', dep,
        'is_half_minute_arrival', false, 'is_half_minute_departure', false,
        'day_offset', 0),
      jsonb_build_object('tiploc', 'CMPBKG', 'kind', 'Terminate', 'booked_arrival', arr,
        'booked_departure', NULL, 'public_arrival', arr, 'public_departure', NULL,
        'is_half_minute_arrival', false, 'is_half_minute_departure', false,
        'day_offset', day))))
  FROM (VALUES ('CMP003', '00:50:00', '01:10:00', 0),
               ('CMP004', '01:30:00', '02:10:00', 0),
               ('CMP001', '10:05:00', '10:20:00', 0),
               ('CMP002', '23:55:00', '00:10:00', 1)) AS t (uid, dep, arr, day))
FROM generate_series(0, 1) AS n
ON CONFLICT (line_id, service_date) DO UPDATE SET population = EXCLUDED.population;
INSERT INTO station_samples (crs, polled_at, departures)
SELECT 'KGX', now() - interval '90 seconds', jsonb_agg(jsonb_build_object(
  'service_id', id, 'operator', 'GR', 'destination_crs', 'EDB', 'scheduled', at,
  'estimated', 'On time', 'is_cancelled', false, 'delay_minutes', 0,
  'cancel_reason', NULL, 'delay_reason', NULL, 'headcode', NULL, 'platform', '4',
  'skipped_stations', '[]'::jsonb, 'calling_points', '[]'::jsonb))
FROM (VALUES ('cmp1', '23:58'), ('cmp2', '01:15'), ('cmp3', '01:45')) AS t (id, at);
INSERT INTO station_sample_failures
  (crs, first_failed_at, last_failed_at, consecutive_failures, last_reason)
VALUES ('KGX', now() - interval '80 seconds', now() - interval '20 seconds', 2,
        'timeout');
INSERT INTO island_of_ireland_station_samples
  (station_id, network, polled_at, departures)
SELECT 'DGHDA', 'republic-of-ireland', now() - interval '30 seconds',
  jsonb_agg(jsonb_build_object(
    'train_code', code, 'origin', 'Dublin Connolly', 'destination', 'Belfast',
    'scheduled_arrival', arr, 'expected_arrival', exp, 'scheduled_departure', dep,
    'expected_departure', dep, 'late_minutes', 2, 'status', 'En Route',
    'due_in_minutes', 9))
FROM (VALUES ('A901', '23:56', '23:58', '23:59'), ('A902', '00:20', '00:22', '00:23'),
             ('A903', '01:30', '01:32', '01:33')) AS t (code, arr, exp, dep);
INSERT INTO transit_trips
  (network, feed_version, trip_id, line_id, pattern_id, service_id, start_s, headsign,
   replacement_bus)
SELECT 'metrolink', 'e2e-v1', 'CMP-' || at, 'blue', 'p1', 's1',
       extract(epoch FROM at::interval)::integer, NULL, false
FROM unnest(ARRAY['00:50', '01:30', '23:55', '24:20', '25:30']) AS at;
INSERT INTO incidents
  (incident_id, summary, description, operators, affected_stations, affected_lines,
   priority, is_cleared, first_seen_at, fetched_at)
VALUES ('CMP-CLEARED', 'Compare cleared', 'Compare', '{GR}', '{KGX}', '{lner-ecml}', 2,
        true, now() - interval '5 hours', now());
INSERT INTO incident_history
  (incident_id, summary, description, operators, affected_stations, is_planned,
   priority, recorded_at, is_cleared)
SELECT 'CMP-CLEARED', 'Compare cleared', 'Compare', '{GR}', '{KGX}', false, 2, at,
       cleared
FROM (VALUES (now() - interval '5 hours', false), (now() - interval '1 minute', true))
  AS t (at, cleared);
INSERT INTO ingest_freshness (source, fetched_at)
VALUES ('incidents', now() - interval '12345678 microseconds'), ('stations', now());
INSERT INTO push_subscriptions (user_id, endpoint, p256dh, auth, created_at,
                                last_seen_at, last_pushed_at, device_label)
VALUES ('fixture-owner', 'https://push.invalid/compare', 'key', 'auth',
        now() - interval '40 days', now() - interval '1 day', now(), 'Compare');
INSERT INTO delegated_grants (user_id, client, client_display_name, scopes, created_at,
                              last_used_at)
VALUES ('fixture-owner', 'compare', 'Compare', '{journeys:read}',
        now() - interval '40 days', now() - interval '1 hour');
-- The booked plan the api records when it makes a journey, which the seed's lacks.
INSERT INTO journey_revisions (journey_id, revision_no, reason, actor)
VALUES (900203, 1, 'booked', 'owner');
-- A board of its own: trains that should have left (`at` is in minutes from now
-- and `late` in minutes from `at`), and what is not a train. Around midnight
-- some are the day before's.
INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence)
VALUES ('CMPLATE', 'ZLB', 'Lateborough', '00000', 0);
CREATE TEMP TABLE late_board AS
SELECT *, date_trunc('minute', (now() + at * interval '1 minute')
                               AT TIME ZONE 'Europe/London') AS booked,
       to_char((now() + (at + late) * interval '1 minute') AT TIME ZONE 'Europe/London',
               'HH24:MI') AS forecast
FROM (VALUES
  ('CMPL01', -40, '1L01', 'train', 45, false, false),            -- late, still to go
  ('CMPL02', -20, '1L02', 'train', 18, false, false),            -- late, overdue
  ('CMPL03', -3, '1L03', 'train', 0, false, false),              -- on time, overdue
  ('CMPL04', -50, '1L04', 'train', NULL, true, false),           -- late, time unknown
  ('CMPL05', -30, '1L05', 'train', 35, false, true),             -- late, cancelled
  ('CMPL06', 5, '0B00', 'replacement_bus', NULL, false, false),
  ('CMPL07', 10, '0S00', 'ferry', NULL, false, false),
  ('CMPL08', 15, '1L08', NULL, NULL, false, false),              -- mode not known
  ('CMPL09', 20, '0B00', NULL, NULL, false, false)               -- a bus by headcode
) AS t (uid, at, headcode, mode, late, unknown, cancelled);
INSERT INTO schedule_destination_departures
  (service_date, destination_crs, scheduled, train_uid, origin_crs, true_origin_crs,
   day_offset, public_departure, operator_atoc, headcode)
SELECT booked::date, 'ZBE', booked::time, uid, 'ZLB', 'ZLB', 0, booked::time, 'SW',
       headcode
FROM late_board;
INSERT INTO schedule_calling_points_full
  (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, day_offset,
   can_board, can_alight, platform)
SELECT booked::date, uid, 1, 'CMPLATE', 'origin', booked::time, booked::time, 0, true,
       false, '1'
FROM late_board;
INSERT INTO schedule_services (service_date, uid, mode, operator_atoc, stp)
SELECT booked::date, uid, mode, 'SW', 'P' FROM late_board WHERE mode IS NOT NULL;
INSERT INTO darwin_services (rid, uid, ssd, message_ts)
SELECT booked::date || '-' || uid, uid, booked::date, now()
FROM late_board WHERE at < 0;
INSERT INTO darwin_calls
  (rid, tiploc, wtd, ptd, ssd, is_cancelled, departure_et, departure_delayed)
SELECT booked::date || '-' || uid, 'CMPLATE', to_char(booked, 'HH24:MI'),
       to_char(booked, 'HH24:MI'), booked::date, cancelled, forecast, unknown
FROM late_board WHERE at < 0;
"""


@dataclass(frozen=True)
class Request:
    """One request, and what it is expected to get."""

    path: str
    status: int = 200
    method: str = "GET"
    user: str | None = None
    body: object = None
    # What the answer must have, or comparing it shows nothing: a path of
    # dotted keys to something that is not empty, or in an answer that is not
    # JSON, some text.
    has: str = ""
    # The answer may quote the parser, whose wording is not compared.
    malformed: bool = False
    # Names of fields in the answer whose value is random and cannot be told
    # from other text.
    random: Sequence[str] = ()
    # Names for parts of the answer, as `{name}` in later requests.
    save: Mapping[str, Sequence[str]] = field(default_factory=dict)


FAR = "9999-12-31"
EARLY = "-9999-01-01"
FAR_TIME = "9999-12-31T23:59:59Z"
EARLY_TIME = "-9999-01-01T00:00:00Z"
# Text that is no date, and dates no calendar has.
BAD_DATES = ("nonsense", "2026-13-01", "2026-02-30", "2026-11", "2026-11-18T10:00:00Z")
BAD_TIMES = ("nonsense", "2026-11-18", "2026-11-18T25:00:00Z", "2026-11-18T10:00:00")

LINE = "/Line/lner-ecml"
STATS = f"{LINE}/Stats"
BY_DAY = (
    STATS,
    f"{STATS}/Coverage",
    "/public/operators/CC/stats",
    "/public/network/stats",
)
BY_TIME = (
    f"{LINE}/Status",
    f"{STATS}/HalfHourly",
    f"{STATS}/Hourly",
    f"{STATS}/SixHourly",
    f"{STATS}/Coverage/HalfHourly",
    "/public/operators/CC/stats/half-hourly",
    "/public/operators/CC/stats/hourly",
    "/public/operators/CC/stats/six-hourly",
    "/public/network/stats/half-hourly",
    "/public/network/stats/hourly",
    "/public/network/stats/six-hourly",
)

# A route with a date the caller chooses: the path, the statuses for the
# latest and the earliest date that both date libraries hold, and what a 200
# has.
DATED: tuple[tuple[str, int, int, str], ...] = (
    ("/public/lines/c2c/schedule?date={date}", 404, 400, ""),
    ("/public/lines/c2c/trains?date={date}", 404, 400, ""),
    ("/public/lines/c2c/trains?view=summary&date={date}", 404, 400, ""),
    ("/public/lines/c2c/timetable?date={date}", 404, 400, ""),
    ("/public/transit/metrolink/lines/blue?date={date}", 200, 200, "directions"),
    (
        "/public/transit/metrolink/lines/blue/timetable?date={date}",
        200,
        200,
        "stations",
    ),
    ("/public/transit/metrolink/stops/9400ZZMAPIC?date={date}", 200, 200, "platforms"),
    (
        "/public/transit/metrolink/stops/9400ZZMAPIC/departures?date={date}",
        200,
        200,
        "date",
    ),
    ("/Trips/plan?origin=KGX&destination=EDB&date={date}", 404, 400, ""),
    ("/Train/by-uid/W12345/{date}", 404, 400, ""),
    ("/public/island-of-ireland/trains/A101/{date}", 404, 400, ""),
    ("/public/stations/KGX/schedule-departures?date={date}", 400, 400, ""),
    ("/public/stations/KGX/board?date={date}", 400, 400, ""),
    ("/public/trains/search?station=KGX&date={date}", 400, 400, ""),
    ("/public/trains/resolve?station=KGX&time=09:00&date={date}", 400, 400, ""),
)
OWNED_DATED: tuple[tuple[str, int, int, str], ...] = (
    ("/Journeys/900001/repeat?date={date}", 200, 400, "date"),
    (
        "/Journeys/900001/legs/{leg}/candidates?origin=KGX&destination=EUS&departAfter=08:00&serviceDate={date}",
        404,
        400,
        "",
    ),
)


# Answers with dates and times in them, and what each must have.
READS: Mapping[str, str] = {
    "/Line/Mode/national-rail/Status": "0.lineStatuses",
    f"{LINE}/Status": "0.lineStatuses",
    "/StopPoint/KGX/Disruption": "0",
    "/Train/by-uid/W12345/2026-09-17": "callingPoints",
    "/Train/by-uid/W81181/2099-01-06": "callingPoints",
    "/Trips/station-groups": "groups",
    "/public/lines": "0",
    "/public/lines/c2c/schedule": "0",
    "/public/lines/c2c/trains": "0",
    "/public/lines/c2c/trains?view=summary": "trains",
    "/public/lines/c2c/timetable": "trains",
    "/public/lines/c2c/timetable?date={tomorrow}": "trains",
    "/Trips/plan?origin=ZRA&destination=ZRC&date={tomorrow}": "journeys",
    "/Trips/plan?origin=ZRA&destination=ZRC&date={tomorrow}&arriveBy=02:30": "journeys",
    "/Trips/plan?origin=ZRA&destination=ZRC&date={tomorrow}&departAfter=01:00": (
        "journeys"
    ),
    "/public/trains/search?station=ZRA&date={tomorrow}": "results",
    "/public/trains/resolve?station=ZRA&date={tomorrow}&time=01:05": "trainUid",
    "/public/trains/search?station=ZFX&date=2099-01-05": "results",
    "/public/trains/arrivals?station=ZFC&date=2099-01-05": "results",
    "/public/trains/by-headcode?headcode=2Z42&date=2099-01-05": "results",
    "/public/lines/lner-ecml/definition": "stations",
    "/public/operators": "0",
    "/public/operators/CC": "computedAt",
    "/public/incidents": "results",
    "/public/incidents?from=2026-09-01T00:00:00Z&to=2027-12-31T00:00:00Z": "results",
    "/public/incidents/FIXTURE-INCIDENT-1": "validityPeriods",
    "/public/incidents/FIXTURE-INCIDENT-UPCOMING": "validityPeriods",
    "/public/incidents/recently-cleared": "results",
    "/public/feeds/network": "<entry>",
    "/public/feeds/lines/lner-ecml": "<entry>",
    "/public/freshness": "incidents",
    "/public/history-retention": "historyRetentionDays",
    "/public/stanox-crs": "0",
    "/public/stations?q=lon": "0",
    "/public/stations/ZBD/board": "departures",
    "/public/stations/ZBD/board?board=arrivals": "arrivals",
    # Over midnight.
    "/public/stations/ZBM/board": "departures",
    # All nine of `late_board`: a board has eight rows unless asked for more.
    "/public/stations/ZLB/board?limit=30": "departures.8",
    "/public/stations/KGX/sample-stats": "0",
    "/public/feeds/operators/CC": "<updated>",
    "/public/stations/ZRA/board?date={tomorrow}": "departures",
    "/public/stations/ZBD/schedule-departures": "0",
    # X-Generated-At, and the X-Fetch-Fail headers.
    "/public/stations/KGX/departures": "0",
    "/public/stations/KGX/departures?envelope=true": "fetchFailure",
    "/public/trains/search?station=ZBD": "results",
    "/public/trains/search/dates": "from",
    "/public/island-of-ireland/stations": "0",
    # X-Polled-At and Last-Modified.
    "/public/island-of-ireland/stations/8220IR0007/departures": "0",
    "/public/island-of-ireland/stations/8300IR0074/departures?envelope=true": (
        "departures"
    ),
    "/public/island-of-ireland/stations/8300IR0074/arrivals": "arrivals",
    "/public/island-of-ireland/trains/A101/2026-09-17": "calls",
    "/public/transit/networks": "networks",
    "/public/transit/metrolink": "lines",
    "/public/transit/metrolink/lines/blue": "directions",
    "/public/transit/metrolink/lines/blue/timetable?date={today}&from=00:00&to=23:59": (
        "trips"
    ),
    (
        "/public/transit/metrolink/lines/blue/timetable?date={tomorrow}"
        "&from=00:00&to=23:59"
    ): "trips",
    "/public/transit/metrolink/situations": "upcoming",
    "/public/transit/metrolink/situations/E2E-S3": "validity",
    "/public/transit/metrolink/stops/9400ZZMAPIC": "firstLast",
    "/public/transit/metrolink/stops/9400ZZMAPIC/departures": "departures",
    "/public/transit/metrolink/stops/9400ZZMAPIC/departures?after=23:50": "departures",
    "/public/transit/metrolink/stops/9400ZZMAPIC/departures?date={tomorrow}": (
        "departures"
    ),
    "/public/tfl/stops/940GZZLUKSX": "lines",
    "/public/tfl/stops/940GZZLUKSX/arrivals": "groups",
    # Links the seed made: a shared journey, and an invitation.
    "/Journeys/shared/fixture-leg-progress-token-12345": "legs",
    "/public/groups/join/fixture-invite-token-123456789": "groupName",
}
OWNER_READS: Mapping[str, str] = {
    "/Journeys/mine": "0",
    "/Journeys/900001": "legs",
    "/Journeys/900001/calendar.ics": "BEGIN:VEVENT",
    "/Journeys/900001/repeat": "date",
    "/Journeys/900301": "legs",
    "/Journeys/900301/revisions": "revisions",
    "/Journeys/reliability": "trains",
    "/JourneyTemplates/mine": "0",
    "/JourneyTemplates/900201": "legs",
    "/Train/mine": "0",
    "/Train/1": "serviceDate",
    "/public/account/connected-apps": "grants",
    "/public/notifications/devices": "0",
    "/public/groups": "0",
    "/public/groups/fixture-group-1/members": "0",
    "/public/groups/fixture-group-1/trains": "0",
    "/public/groups/fixture-group-1/journeys": "0",
    "/public/groups/shared-journeys": "0",
    "/public/groups/shared-trains": "0",
    "/public/preferences": "bankHolidayDivision",
    "/public/preferences/notifications": "lineStatus",
    "/public/account/export": "journeys",
}


def reads() -> Iterator[Request]:
    """Answers with dates and times in them."""
    for path, has in READS.items():
        yield Request(path, has=has)
    for path in BY_DAY:
        yield Request(f"{path}/{{week_ago}}/to/{{today}}", has="0")
    for path in BY_TIME:
        yield Request(f"{path}/{{week_ago}}T00:00:00Z/to/{{today}}T00:00:00Z", has="0")
        # An offset, and part of a second.
        yield Request(
            f"{path}/{{week_ago}}T01:30:00%2B01:00/to/{{today}}T00:00:00.123456Z",
            has="0",
        )
    for path, has in OWNER_READS.items():
        yield Request(path, user="owner", has=has)
    # Only the cancelled train's journey has a break.
    for journey, status in ((900401, 404), (900402, 404), (900403, 200)):
        yield Request(f"/Journeys/{journey}", user="miss", has="legs")
        yield Request(
            f"/Journeys/{journey}/breaks/current",
            status,
            user="miss",
            has="detectedAt" if status == HTTPStatus.OK else "",
        )
    # Trains long gone, kept as copies.
    yield Request("/Journeys/mine", user="pruned", has="0")
    for journey in (900501, 900502, 900503):
        yield Request(f"/Journeys/{journey}", user="pruned", has="legs")


def pages() -> Iterator[Request]:
    """Read lists a page at a time: a cursor holds a time, and is sent back."""
    for name, path, rows in (
        ("incidents", "/public/incidents?limit=1", "results"),
        ("trains", "/public/trains/search?station=ZBD&limit=2", "results"),
        ("overnight", "/public/trains/search?station=ZBM&limit=1", "results"),
        ("timetable", "/public/lines/c2c/timetable?date={tomorrow}&limit=1", "trains"),
        (
            "trams",
            "/public/transit/metrolink/stops/9400ZZMAPIC/departures?date={tomorrow}&limit=1",
            "departures",
        ),
    ):
        cursor = f"{name}_cursor"
        yield Request(path, has="nextCursor", save={cursor: ("nextCursor",)})
        after = "cursor" if name == "trams" else "after"
        yield Request(f"{path}&{after}={{{cursor}}}", has=rows)


def ranges() -> Iterator[Request]:
    """History ranges: the ends are cut to what is kept, malformed ones refused."""
    for path in BY_DAY:
        yield Request(f"{path}/{EARLY}/to/{FAR}", has="0")
        yield Request(f"{path}/{{week_ago}}/to/%2B12000-01-01", has="0")
        yield Request(f"{path}/%2B12001-01-01/to/%2B12000-01-01", 400)
        yield Request(f"{path}/{{today}}/to/{{week_ago}}", 400)
        for bad in BAD_DATES:
            yield Request(f"{path}/{{week_ago}}/to/{bad}", 400, malformed=True)
    for path in BY_TIME:
        yield Request(f"{path}/{EARLY_TIME}/to/{FAR_TIME}", has="0")
        yield Request(
            f"{path}/{{week_ago}}T00:00:00Z/to/%2B12000-01-01T00:00:00Z", has="0"
        )
        yield Request(
            f"{path}/%2B12001-01-01T00:00:00Z/to/%2B12000-01-01T00:00:00Z", 400
        )
        for bad in BAD_TIMES:
            yield Request(
                f"{path}/{{week_ago}}T00:00:00Z/to/{bad}", 400, malformed=True
            )


def dates() -> Iterator[Request]:
    """Send the dates a caller chooses: the far ends, and malformed ones."""
    yield Request(
        "/Journeys/900001",
        user="owner",
        has="legs",
        save={"leg": ("legs", "0", "publicId")},
    )
    for user, routes in ((None, DATED), ("owner", OWNED_DATED)):
        for path, far, early, has in routes:
            for day, status in ((FAR, far), (EARLY, early)):
                yield Request(
                    path.replace("{date}", day),
                    status,
                    user=user,
                    has=has if status == HTTPStatus.OK else "",
                )
            for bad in BAD_DATES:
                yield Request(
                    path.replace("{date}", bad), 400, user=user, malformed=True
                )
    for bad in ("nonsense", "25:00", "8", "08:60"):
        yield Request(
            f"/Trips/plan?origin=KGX&destination=EDB&date={{today}}&departAfter={bad}",
            400,
            malformed=True,
        )
        yield Request(
            f"/Journeys/900001/repeat?time={bad}", 400, user="owner", malformed=True
        )


def post(  # noqa: PLR0913  # what one request can have
    path: str,
    body: object,
    status: int = 200,
    *,
    has: str = "",
    malformed: bool = False,
    save: Mapping[str, Sequence[str]] | None = None,
    random: Sequence[str] = (),
    user: str = "owner",
) -> Request:
    """Return a request of a signed-in user that sends `body`."""
    return Request(
        path,
        status,
        "POST",
        user,
        body,
        has=has,
        malformed=malformed,
        random=random,
        save=save or {},
    )


def far_dates(*legs: Mapping[str, object]) -> Iterator[Request]:
    """Send the far ends of the calendar to the routes that change something."""
    template = "/JourneyTemplates/900201"
    for day in (FAR, EARLY):
        for leg in legs:
            # A walk has no train to look up, and takes any date.
            free = leg["mode"] == "untracked"
            yield post(
                "/Journeys",
                {"leg": {**leg, "serviceDate": day}},
                200 if free else 400,
                has="journeyId" if free else "",
            )
        train = {"trainUid": "W12345", "serviceDate": day}
        yield post("/Journeys", {"leg": {"mode": "knownTrain", **train}}, 400)
        yield post("/Journeys/{window}/legs", {"mode": "knownTrain", **train}, 400)
        yield post("/Journeys/itinerary", {"legs": [train]}, 400)
        yield post(
            "/Journeys/irish-train", {"trainCode": "A101", "serviceDate": day}, 400
        )
        yield post(f"/Train/by-uid/W12345/{day}/track", {}, 400)
        yield post(
            "/public/preferences/time-away", {"startsOn": day, "endsOn": day}, 400
        )
        yield post(
            "/JourneyTemplates/preview-dates",
            {"daysOfWeek": 31, "startsOn": day},
            # There is no date after the last.
            has="nextDate" if day == EARLY else "",
        )
        for change in ("skip", "materialize", "extra-dates"):
            yield post(f"{template}/{change}", {"serviceDate": day}, 400)
        yield Request(
            f"{template}/paused-until", 400, "PUT", "owner", {"pausedUntil": day}
        )
        status = 204 if day == FAR else 400
        for change in ("skip", "extra-dates"):
            yield Request(f"{template}/{change}/{day}", status, "DELETE", "owner")


def writes() -> Iterator[Request]:
    """Dates and times sent, stored and read back."""
    window = {
        "mode": "window",
        "originCrs": "KGX",
        "destinationCrs": "EUS",
        "serviceDate": "{tomorrow}",
        "departWindow": {"after": "08:00:00", "before": "09:30"},
    }
    pin = {
        "mode": "pin",
        "originCrs": "KGX",
        "destinationCrs": "EDB",
        "scheduledDeparture": "{tomorrow}T09:00:00.500+00:00",
        "serviceDate": "{tomorrow}",
    }
    walk = {
        "mode": "untracked",
        "serviceDate": "{tomorrow}",
        "transitMode": "walk",
        "originName": "Islington",
        "destinationName": "Angel",
        "plannedDeparture": "{tomorrow}T08:00:00+01:00",
        "plannedArrival": "{tomorrow}T07:20:00Z",
    }
    for name, leg in (("window", window), ("pin", pin), ("walk", walk)):
        yield post(
            "/Journeys",
            {"customName": f"Compare {name}", "leg": leg},
            has="journeyId",
            save={name: ("journeyId",), f"{name}_leg": ("legPublicId",)},
        )
        yield Request(f"/Journeys/{{{name}}}", user="owner", has="legs")
        yield Request(
            f"/Journeys/{{{name}}}/calendar.ics", user="owner", has="BEGIN:VEVENT"
        )
    yield Request("/Journeys/mine", user="owner", has="0")
    for bad in BAD_DATES:
        yield post(
            "/Journeys", {"leg": {**window, "serviceDate": bad}}, 422, malformed=True
        )
        yield post(
            "/Journeys/irish-train",
            {"trainCode": "A101", "serviceDate": bad},
            400,
            malformed=True,
        )
        yield post(
            "/Journeys/itinerary",
            {"legs": [{"trainUid": "W12345", "serviceDate": bad}]},
            400,
            malformed=True,
        )
        yield post(
            "/public/preferences/time-away",
            {"startsOn": bad, "endsOn": "{tomorrow}"},
            422,
            malformed=True,
        )
    yield from far_dates(window, pin, walk)
    for bad in BAD_TIMES:
        yield post(
            "/Journeys",
            {"leg": {**pin, "scheduledDeparture": bad}},
            422,
            malformed=True,
        )
    yield post(
        "/public/preferences/time-away",
        {"startsOn": "{today}", "endsOn": "{tomorrow}", "label": "Compare"},
        has="period",
        save={"away": ("period", "id")},
    )
    yield Request("/public/preferences/time-away", user="owner", has="0")
    yield Request(
        "/public/preferences/time-away/{away}",
        200,
        "PUT",
        "owner",
        {"startsOn": "{tomorrow}", "endsOn": "{day_after}"},
        has="period",
    )
    yield post(
        "/JourneyTemplates/preview-dates",
        {"daysOfWeek": 31, "startsOn": "{today}", "count": 10},
        has="upcomingDates",
    )
    yield post(
        "/JourneyTemplates/900201/skip",
        {"serviceDate": "{next_monday}"},
        has="serviceDate",
    )
    yield Request("/JourneyTemplates/900201", user="owner", has="skippedDates")
    yield post(
        "/JourneyTemplates/900201/extra-dates", {"serviceDate": "{day_after}"}, 204
    )
    yield Request("/JourneyTemplates/900201", user="owner", has="extraDates")
    yield Request(
        "/JourneyTemplates/900201/paused-until",
        200,
        "PUT",
        "owner",
        {"pausedUntil": "{next_monday}"},
        has="templateIds",
    )
    yield Request("/JourneyTemplates/900201", user="owner", has="pausedUntil")
    yield post(
        "/JourneyTemplates",
        {
            "mode": "plan",
            "customName": "Compare",
            "originCrs": "ZRA",
            "destinationCrs": "ZRB",
            "target": {"kind": "depart_after", "time": "01:00"},
            "usualItinerary": {
                "legs": [
                    {
                        "kind": "train",
                        "trainUid": "E2ERP3",
                        "originCrs": "ZRA",
                        "destinationCrs": "ZRB",
                        "departs": "01:05:00",
                        "departsDayOffset": 0,
                        "arrives": "01:35:00",
                        "arrivesDayOffset": 0,
                    }
                ]
            },
            "daysOfWeek": 127,
            "startsOn": "{tomorrow}",
            "endsOn": "{later_monday}",
        },
        has="templateId",
        save={"template": ("templateId",)},
    )
    yield Request("/JourneyTemplates/{template}", user="owner", has="startsOn")
    yield Request("/JourneyTemplates/mine", user="owner", has="0")
    yield post(
        "/public/account/personal-tokens",
        {"name": "Compare", "scopes": ["journeys:read"], "lifetimeDays": 30},
        201,
        has="token",
        random=("hint",),
    )
    yield Request(
        "/public/account/personal-tokens", user="owner", has="tokens", random=("hint",)
    )


def saves() -> Iterator[Request]:
    """Trains saved in each way there is, and what a saved journey can do."""
    known = {
        "mode": "knownTrain",
        "trainUid": "E2EMJ1",
        "serviceDate": "{tomorrow}",
        "originCrs": "ZMA",
        "destinationCrs": "ZMB",
    }
    ride = {"trainUid": "E2ERP3", "originCrs": "ZRA", "destinationCrs": "ZRB"}
    change = {"trainUid": "E2ERP4", "originCrs": "ZRB", "destinationCrs": "ZRC"}
    for name, path, body, status in (
        ("known", "/Journeys", {"customName": "Compare known", "leg": known}, 200),
        (
            "itinerary",
            "/Journeys/itinerary",
            {
                "customName": "Compare itinerary",
                "legs": [
                    {**leg, "serviceDate": "{tomorrow}"} for leg in (ride, change)
                ],
            },
            200,
        ),
        ("tracked", "/Train/by-uid/E2EMJ2/{tomorrow}/track", {}, 200),
        (
            "irish",
            "/Journeys/irish-train",
            {"trainCode": "A102", "serviceDate": "{today}"},
            201,
        ),
        (
            "regular",
            "/JourneyTemplates/900201/materialize",
            {"serviceDate": "{later_monday}"},
            200,
        ),
    ):
        yield post(path, body, status, has="journeyId", save={name: ("journeyId",)})
        yield Request(
            f"/Journeys/{{{name}}}",
            user="owner",
            has="legs",
            save={f"{name}_leg": ("legs", "0", "publicId")},
        )
        yield Request(
            f"/Journeys/{{{name}}}/calendar.ics", user="owner", has="BEGIN:VEVENT"
        )
    # A time window's trains, a page at a time.
    trains = (
        "/Journeys/{window}/legs/{window_leg}/candidates"
        "?origin=ZRA&destination=ZRB&departAfter=00:00&serviceDate={tomorrow}&limit=1"
    )
    yield Request(
        trains,
        user="owner",
        has="nextCursor",
        save={"candidates_cursor": ("nextCursor",)},
    )
    yield Request(f"{trains}&after={{candidates_cursor}}", user="owner", has="results")
    yield Request(
        "/Journeys/{itinerary}/legs/{itinerary_leg}/ticket",
        200,
        "PUT",
        "owner",
        {"ticketType": "offPeak", "name": "Compare", "operatorOnly": True},
        has="ticketType",
    )
    yield Request("/Journeys/{itinerary}", user="owner", has="legs.0.ticket")
    # The same trains, and another, a day later.
    # In spring the itinerary's 01:05 train reads as 02:05, and none is found.
    for name, has in (("known", "choice"), ("itinerary", "date")):
        yield Request(
            f"/Journeys/{{{name}}}/repeat?date={{day_after}}", user="owner", has=has
        )
    later = {**known, "trainUid": "E2EMJ3", "serviceDate": "{day_after}"}
    del later["mode"]
    yield post("/Journeys/{known}/move", {"legs": [later]}, has="revisionNo")
    yield Request("/Journeys/{known}", user="owner", has="legs")
    yield Request(
        "/public/preferences/notifications",
        200,
        "PUT",
        "owner",
        {
            "quietHours": {
                "start": "22:30",
                "end": "06:45",
                "timezone": "Europe/London",
            },
            "snoozedUntil": "{tomorrow}T09:00:00.120Z",
        },
        has="snoozedUntil",
    )
    yield post(
        "/Journeys/{known}/share-link",
        {},
        has="expiresAt",
        random=("token",),
        save={"share": ("token",)},
    )
    yield Request("/Journeys/shared/{share}", has="legs")
    yield post("/Journeys/{known}/share-link/extend", {}, has="expiresAt")
    yield post(
        "/public/account/calendar-feed",
        {},
        has="token",
        random=("token",),
        save={"feed": ("token",)},
    )
    yield Request("/public/calendar/{feed}", has="BEGIN:VEVENT")
    yield Request("/public/account/calendar-feed", user="owner", has="active")
    yield from edits(known)
    yield from shares()
    yield from missed()
    # Deleted, listed and saved again.
    yield Request("/Journeys/{itinerary}", 204, "DELETE", "owner")
    yield Request(
        "/Journeys/recently-deleted",
        user="owner",
        has="items",
        save={"deleted": ("items", "0", "publicId")},
    )
    yield post(
        "/Journeys/recently-deleted/{deleted}/restore",
        {},
        201,
        has="journeyId",
        save={"restored": ("journeyId",)},
    )
    yield Request("/Journeys/{restored}", user="owner", has="legs")
    yield Request("/Journeys/mine", user="owner", has="0")
    yield Request("/Train/mine", user="owner", has="0")
    yield Request(
        "/public/account/export", user="owner", has="journeys", random=("hint",)
    )


def edits(train: Mapping[str, object]) -> Iterator[Request]:
    """Change a saved journey's legs, and track a train from a station's list."""
    # The offset a browser sends, and part of a second.
    yield post(
        "/Train/track",
        {
            "service_date": "{tomorrow}",
            "origin_crs": "ZMA",
            "destination_crs": "ZMB",
            "scheduled_departure": "{tomorrow}T09:00:00.500+01:00",
        },
        has="journeyId",
        save={"pinned": ("journeyId",)},
    )
    yield Request("/Journeys/{pinned}", user="owner", has="legs")
    legs = "/Journeys/{walk}/legs"
    yield post(legs, train, has="legId")
    walk = {
        "mode": "untracked",
        "transitMode": "walk",
        "plannedDeparture": "{tomorrow}T10:30:00.120Z",
        "plannedArrival": "{tomorrow}T12:00:00+01:00",
    }
    yield post(legs, walk, has="legId", save={"added": ("legPublicId",)})
    yield Request("/Journeys/{walk}", user="owner", has="legs.2.plannedArrival")
    yield Request(
        f"{legs}/{{added}}",
        204,
        "PUT",
        "owner",
        {
            "transitMode": "walk",
            "plannedDeparture": "{tomorrow}T10:30:00.123456Z",
            "plannedArrival": "{tomorrow}T11:00:00Z",
        },
    )
    yield Request("/Journeys/{walk}", user="owner", has="legs.2.plannedDeparture")
    yield Request("/Journeys/{walk}/revisions", user="owner", has="revisions")
    # One of the trains a time window found.
    search = {
        "mode": "window",
        "originCrs": "ZRA",
        "destinationCrs": "ZRB",
        "serviceDate": "{tomorrow}",
        "departWindow": {"after": "00:30", "before": "02:30"},
    }
    yield post(
        "/Journeys",
        {"leg": search},
        has="journeyId",
        save={"found": ("journeyId",), "found_leg": ("legPublicId",)},
    )
    yield post(
        "/Journeys/{found}/legs/{found_leg}/train",
        {"trainUid": "E2ERP3", "serviceDate": "{tomorrow}"},
        has="trackingId",
    )
    yield Request("/Journeys/{found}", user="owner", has="legs.0.trackedTrainState")
    # Another of the trains found for a regular journey's day.
    yield post(
        "/Journeys/900203/regular-plan/accept",
        {"index": 1, "plannedAt": "2026-09-01T18:00:00Z"},
        has="revisionNo",
    )
    yield Request("/Journeys/900203", user="owner", has="legs.0.trackedTrainState")
    # The regular journey's return.
    template = "/JourneyTemplates/900202"
    window = {"after": "17:20", "before": "17:45:00"}
    yield Request(
        template,
        204,
        "PUT",
        "owner",
        {
            "legs": [
                {"originCrs": "EUS", "destinationCrs": "KGX", "departWindow": window}
            ],
            "daysOfWeek": 31,
            "active": True,
            "startsOn": "{tomorrow}",
            "endsOn": "{later_monday}",
            "defaultMatchMode": "manual",
            "autoCommitRule": None,
        },
    )
    yield Request(template, user="owner", has="endsOn")
    yield Request(
        f"{template}/active", 200, "PUT", "owner", {"active": False}, has="templateIds"
    )
    yield Request(template, user="owner", has="updatedAt")


def shares() -> Iterator[Request]:
    """Make a link into a group, take it, and read what the new member sees."""
    group = "/public/groups/fixture-group-1"
    yield post(
        f"{group}/invite-link",
        {},
        has="expiresAt",
        random=("token",),
        save={"invite": ("token",)},
    )
    yield Request(group, user="owner", has="inviteLink.expiresAt")
    yield Request("/public/groups/join/{invite}", has="groupName")
    yield post("/public/groups/join/{invite}", {}, user="friend", has="groupId")
    yield post(f"{group}/journeys", {"journeyId": "{known}"}, 204)
    yield Request(f"{group}/members", user="friend", has="0")
    yield Request(f"{group}/journeys", user="friend", has="0")
    yield Request("/public/groups/shared-journeys", user="friend", has="0")
    yield post(f"{group}/trains", {"trainSubscriptionId": 1}, 204)
    yield Request(f"{group}/trains", user="friend", has="0")
    yield post(f"{group}/lines/custom", {"lineId": "custom-fixture-commute"}, 204)
    yield Request(f"{group}/lines/custom", user="friend", has="0")
    yield Request("/public/groups/shared-custom-lines", user="friend", has="0")
    yield post("/Journeys/{known}/follow", {}, user="friend", has="via")
    yield Request("/Journeys/mine?include=followed,shared", user="friend", has="0")


def missed() -> Iterator[Request]:
    """Find another way for a train that was missed, take it, and undo it."""
    broken = "/Journeys/900403"
    yield Request(
        f"{broken}/breaks/current",
        user="miss",
        has="detectedAt",
        save={"break": ("publicId",)},
    )
    yield post(
        f"{broken}/breaks/{{break}}/dismiss",
        {"reason": "notTravelling"},
        204,
        user="miss",
    )
    yield Request(broken, user="miss", has="legs")
    journey = "/Journeys/900401"
    yield Request(
        journey, user="miss", has="legs", save={"missed_leg": ("legs", "0", "publicId")}
    )
    first = ("suggestions", "0", "legs", "0")
    yield Request(
        f"{journey}/legs/{{missed_leg}}/alternatives?cause=missed",
        user="miss",
        has="suggestions",
        save={"next_uid": (*first, "trainUid"), "next_date": (*first, "serviceDate")},
    )
    yield post(
        f"{journey}/replan/preview",
        {"fromLegId": "{missed_leg}"},
        has="suggestions",
        user="miss",
    )
    yield post(
        f"{journey}/legs/{{missed_leg}}/replace",
        {
            "cause": "missed",
            "legs": [
                {
                    "trainUid": "{next_uid}",
                    "serviceDate": "{next_date}",
                    "originCrs": "ZXA",
                    "destinationCrs": "ZXB",
                }
            ],
        },
        has="revisionNo",
        user="miss",
    )
    yield Request(journey, user="miss", has="legs")
    yield Request(f"{journey}/revisions", user="miss", has="revisions")
    yield post(f"{journey}/revisions/1/revert", {}, has="revisionNo", user="miss")
    yield Request(journey, user="miss", has="legs")


def requests() -> Iterator[Request]:
    """Every request, in the order they are sent."""
    yield from reads()
    yield from pages()
    yield from ranges()
    yield from dates()
    yield from writes()
    yield from saves()


def days(moment: datetime) -> dict[str, str]:
    """Return the dates requests name, by London's calendar."""
    today = moment.astimezone(ZoneInfo("Europe/London")).date()

    def after(count: int) -> str:
        found: date = today + timedelta(days=count)
        return found.isoformat()

    return {
        "today": after(0),
        "tomorrow": after(1),
        "day_after": after(2),
        "week_ago": after(-7),
        "next_monday": after(7 - today.weekday()),
        "later_monday": after(14 - today.weekday()),
    }


class StackError(Exception):
    """The stack did not start."""


@dataclass(frozen=True)
class Engine:
    """Docker or podman."""

    name: str

    def run(self, *args: str, stdin: str | None = None) -> str:
        """Run one command of it and return its output."""
        done = subprocess.run(  # noqa: S603  # the arguments are this script's
            [self.name, *args], input=stdin, capture_output=True, text=True, check=False
        )
        if done.returncode != 0:
            message = f"{self.name} {args[0]}: {done.stderr.strip() or done.stdout}"
            raise StackError(message)
        return done.stdout.strip()

    def logs(self, container: str, lines: int = 30) -> str:
        """Return the last lines a container wrote."""
        done = subprocess.run(  # noqa: S603  # as in `run`
            [self.name, "logs", "--tail", str(lines), container],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            check=False,
        )
        return done.stdout

    def with_faketime(self, image: str) -> str:
        """Build `image` with libfaketime in it."""
        recipe = (
            f"FROM {image}\nUSER root\n"
            # apt's own user switch fails in some rootless containers.
            "RUN echo 'APT::Sandbox::User \"root\";' > /etc/apt/apt.conf.d/sandbox"
            " && apt-get update && apt-get install -y --no-install-recommends"
            f" libfaketime && test -f {FAKETIME}\n"
        )
        return self.run("build", "-q", "-", stdin=recipe).splitlines()[-1]

    def core_version(self, image: str) -> str:
        """Return the ds-core release the image was built with."""
        if API.fullmatch(image):
            self.run("pull", "-q", image)
        form = f'{{{{ index .Config.Labels "{CORE_VERSION}" }}}}'
        found = self.run("image", "inspect", "--format", form, image)
        if not re.fullmatch(r"v\d+\.\d+\.\d+", found):
            message = f"{image} has no {CORE_VERSION} label"
            raise StackError(message)
        return found


@dataclass(frozen=True)
class Answer:
    """What one request got, with random parts replaced."""

    status: int
    headers: Sequence[tuple[str, str]]
    body: str

    def has(self, path: str) -> bool:
        """Whether something is at `path` (Request.has)."""
        try:
            found = json.loads(self.body)
        except ValueError:
            return path in self.body
        try:
            for key in path.split("."):
                found = found[int(key)] if isinstance(found, list) else found[key]
        except (ValueError, LookupError, TypeError):
            return False
        return found not in (None, "", [], {})

    def text(self, *, malformed: bool) -> str:
        """Lay it out for comparing, without the parser's wording if asked."""
        try:
            body = json.dumps(json.loads(self.body), indent=1, ensure_ascii=False)
            # Bytes that only parse to the same JSON are still a difference.
            body += f"\n{self.body}"
        except ValueError:
            body = self.body
        if malformed:
            body = WORDING.sub("<wording>", body)
        head = "".join(
            f"{name}: {value}\n"
            for name, value in self.headers
            # The wording's length.
            if not (malformed and name == "content-length")
        )
        return f"{self.status}\n{head}\n{body}"


class Names:
    """Random ids and tokens, by the order they first appear in."""

    def __init__(self) -> None:
        """Start with none."""
        self.seen: dict[str, str] = {}

    def replace(self, text: str) -> str:
        """Replace each one in `text`."""
        return RANDOM.sub(
            lambda found: self.seen.setdefault(
                found[0], f"<random {len(self.seen) + 1}>"
            ),
            text,
        )


def free_ports(count: int) -> list[int]:
    """Return ports nothing listens on."""
    sockets = [socket.create_server(("127.0.0.1", 0)) for _ in range(count)]
    ports: list[int] = [found.getsockname()[1] for found in sockets]
    for found in sockets:
        found.close()
    return ports


def send(  # noqa: PLR0913, PLR0917  # one HTTP request
    port: int,
    path: str,
    method: str = "GET",
    headers: Mapping[str, str] | None = None,
    body: str | None = None,
    timeout: float = REQUEST_SECONDS,
) -> tuple[int, list[tuple[str, str]], str]:
    """Send one request on a connection of its own, and sort the headers."""
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        connection.request(method, path, body, dict(headers or {}))
        response = connection.getresponse()
        text = response.read().decode()
        found = [(name.lower(), value) for name, value in response.getheaders()]
        # By name only: two of one name keep their order.
        return response.status, sorted(found, key=lambda pair: pair[0]), text
    finally:
        connection.close()


def wait_for(what: str, ready: Callable[[], bool]) -> None:
    """Wait until `ready`, for at most START_SECONDS."""
    end = time.monotonic() + START_SECONDS
    while time.monotonic() < end:
        try:
            if ready():
                return
        except (OSError, http.client.HTTPException, StackError):
            pass
        time.sleep(0.5)
    message = f"{what} did not start"
    raise StackError(message)


@contextmanager
def tfl(moment: datetime) -> Iterator[int]:
    """Answer the api's requests for TfL arrivals, as at `moment`."""

    def at(seconds: int) -> str:
        return (moment + timedelta(seconds=seconds)).strftime("%Y-%m-%dT%H:%M:%SZ")

    board = json.dumps(
        [
            {
                "id": str(seconds),
                "vehicleId": str(seconds),
                "naptanId": "940GZZLUKSX",
                "stationName": "King's Cross St. Pancras Underground Station",
                "lineId": "victoria",
                "lineName": "Victoria",
                "platformName": "Southbound - Platform 5",
                "direction": "inbound",
                "destinationName": "Brixton Underground Station",
                "timestamp": at(0),
                "timeToStation": seconds,
                "currentLocation": "At Euston",
                "towards": "Brixton",
                "expectedArrival": at(seconds),
                "timeToLive": at(seconds),
                "modeName": "tube",
            }
            for seconds in (45, 405)
        ]
    ).encode()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(board)))
            self.end_headers()
            self.wfile.write(board)

        @override
        def log_message(self, format: str, *args: object) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield server.server_port
    finally:
        server.shutdown()
        server.server_close()


@dataclass(frozen=True)
class Side:
    """One api and its own database, at one frozen moment."""

    engine: Engine
    api: str
    postgres: str
    migrate: str
    seed: str
    moment: datetime

    def answers(self) -> tuple[list[Answer], float]:
        """Start the stack, send every request, and count the panics."""
        names: list[str] = []
        prefix = f"compare-api-{secrets.token_hex(4)}"
        clock = self.moment.strftime("%Y-%m-%d %H:%M:%S.%f")
        frozen = {
            "TZ": "UTC",
            "LD_PRELOAD": FAKETIME,
            "FAKETIME": clock,
            "FAKETIME_DONT_FAKE_MONOTONIC": "1",
            "NO_FAKE_STAT": "1",
        }

        def start(
            name: str,
            image: str,
            env: Mapping[str, str],
            *args: str,
            user: str,
            data: str = "/tmp",  # noqa: S108  # in the container
        ) -> str:
            full = f"{prefix}-{name}"
            names.append(full)
            flags = [part for key in env for part in ("-e", f"{key}={env[key]}")]
            self.engine.run(
                "run",
                "-d",
                "--name",
                full,
                "--network",
                "host",
                # Docker's default, and readable afterwards in either engine.
                "--log-driver",
                "json-file",
                "--user",
                user,
                "--tmpfs",
                f"{data}:mode=1777",
                *flags,
                image,
                *args,
            )
            return full

        database, cache, api, metrics, tokens = free_ports(5)
        password = secrets.token_hex(16)
        url = f"postgres://postgres:{password}@127.0.0.1:{database}/postgres"
        try:
            with tfl(self.moment) as arrivals:
                postgres = start(
                    "postgres",
                    self.postgres,
                    {**frozen, "POSTGRES_PASSWORD": password},
                    "-c",
                    f"port={database}",
                    "-c",
                    "listen_addresses=127.0.0.1",
                    user="postgres",
                    data="/var/lib/postgresql",
                )

                def psql(sql: str) -> str:
                    # Over TCP: the image's setup server has no TCP listener.
                    return self.engine.run(
                        "exec", "-i", postgres, "psql", "-qAt",
                        "-v", "ON_ERROR_STOP=1", url,
                        stdin=sql,
                    )  # fmt: skip

                wait_for("Postgres", lambda: psql("SELECT 1") == "1")
                if psql("SELECT to_char(now(), 'YYYY-MM-DD HH24:MI:SS.US')") != clock:
                    message = "Postgres's clock is not stopped"
                    raise StackError(message)
                self.engine.run(
                    "run", "--rm", "--network", "host",
                    "-e", f"MIGRATION_DATABASE_URL={url}", self.migrate, "run",
                )  # fmt: skip
                psql(self.seed)
                psql(MORE_ROWS)
                start(
                    "valkey",
                    VALKEY,
                    {},
                    *("valkey-server", "--bind", "127.0.0.1", "--port", str(cache)),
                    user="1000:1000",
                    data="/data",
                )
                container = start(
                    "api",
                    self.api,
                    {
                        **frozen,
                        "DATABASE_URL": url,
                        "REDIS_URL": f"redis://127.0.0.1:{cache}",
                        "BIND_URL": f"127.0.0.1:{api}",
                        "METRICS_PORT": str(metrics),
                        "RUST_LOG": "warn",
                        "INTERNAL_OAUTH_ISSUER_URL": "http://oauth.example.invalid",
                        "INTERNAL_OAUTH_CLIENT_ID": "compare-internal",
                        "SSO_ISSUER_URL": "http://sso.example.invalid",
                        "SSO_CLIENT_ID": "compare",
                        "SSO_CLIENT_SECRET": "compare",
                        "SSO_REDIRECT_URL": f"{ORIGIN}/api/auth/callback",
                        "SSO_POST_LOGIN_REDIRECT_URL": f"{ORIGIN}/",
                        "VAPID_PUBLIC_KEY": "compare",
                        "API_TRANSIT_NETWORKS": "metrolink,tfl",
                        "API_TRIP_PLAN_TRANSIT_NETWORKS": "metrolink",
                        "TFL_BASE_URL": f"http://127.0.0.1:{arrivals}",
                        "API_RATE_LIMIT_ENABLED": "false",
                        "REGULAR_JOURNEY_RECURRENCE_ENABLED": "true",
                        "REGULAR_JOURNEY_DAY_OVERRIDES_ENABLED": "true",
                        "CALENDAR_FEED_ENABLED": "true",
                        "RECENTLY_DELETED_ENABLED": "true",
                        "STATION_BOARD_ENABLED": "true",
                        "PERSONAL_TOKENS_ENABLED": "true",
                        "PERSONAL_TOKENS_LISTEN_ADDR": f"127.0.0.1:{tokens}",
                    },
                    user="1000:1000",
                )
                try:
                    wait_for(
                        "the api",
                        lambda: send(api, "/public/health")[0] == HTTPStatus.OK,
                    )
                except StackError as err:
                    message = f"{err}\n{self.engine.logs(container)}"
                    raise StackError(message) from err
                return self.send_all(api), self.panics(metrics)
        finally:
            for name in reversed(names):
                subprocess.run(  # noqa: S603  # as in Engine.run
                    [self.engine.name, "rm", "-f", "-v", name],
                    capture_output=True,
                    check=False,
                )

    def send_all(self, port: int) -> list[Answer]:
        """Send every request, one at a time."""
        values = days(self.moment)
        names = Names()
        return [
            self.send_one(port, request, values, names, self.moment)
            for request in requests()
        ]

    @staticmethod
    def send_one(
        port: int,
        request: Request,
        values: dict[str, str],
        names: Names,
        moment: datetime,
    ) -> Answer:
        """Send one request, and keep what later ones need."""
        headers = {"Origin": ORIGIN}
        if request.user is not None:
            headers["Cookie"] = f"distant_signal_session={SESSIONS[request.user]}"
        body = None
        if request.body is not None:
            headers["Content-Type"] = "application/json"
            body = fill(json.dumps(request.body), values)
        status, found, text = send(
            port, fill(request.path, values), request.method, headers, body
        )
        dated = [value for name, value in found if name == "date"]
        if dated != [format_datetime(moment, usegmt=True)]:
            message = f"the api's clock is not stopped at {moment}: {dated}"
            raise StackError(message)
        for name, keys in request.save.items():
            values[name] = pick(text, keys)
        return Answer(
            status,
            [
                (name, names.replace(value))
                for name, value in found
                if name not in IGNORED
            ],
            names.replace(hide(text, request.random)),
        )

    @staticmethod
    def panics(port: int) -> float:
        """Return how many handlers have panicked."""
        text = send(port, "/metrics")[2]
        found = re.findall(rf"^{PANICS}(?:{{.*}})? (\S+)$", text, re.MULTILINE)
        if not found:
            message = f"no {PANICS} in the api's metrics"
            raise StackError(message)
        return sum(map(float, found))


def fill(text: str, values: Mapping[str, str]) -> str:
    """Put the `{name}`s of `values` into `text`, and leave other braces."""
    return re.sub(r"\{(\w+)\}", lambda name: values.get(name[1], name[0]), text)


def hide(text: str, fields: Sequence[str]) -> str:
    """Replace the string values of `fields` in a JSON answer."""
    for name in fields:
        text = re.sub(rf'("{name}":)"[^"]*"', r'\1"<random>"', text)
    return text


def pick(text: str, keys: Sequence[str]) -> str:
    """Return the value at `keys` in a JSON answer, or "missing"."""
    try:
        found = json.loads(text)
        for key in keys:
            found = found[int(key)] if isinstance(found, list) else found[key]
    except (ValueError, LookupError, TypeError):
        return "missing"
    return str(found)


def problems(request: Request, old: Answer, new: Answer) -> list[str]:
    """Return what is wrong with one pair of answers, if anything."""
    found = [
        f"the {side} image answered {answer.status}, not {request.status}:"
        f" {answer.body[:300]}"
        for side, answer in (("old", old), ("new", new))
        if answer.status != request.status
    ]
    if request.has:
        found += [
            f"the {side} image's answer has no {request.has!r}: {answer.body[:300]}"
            for side, answer in (("old", old), ("new", new))
            if not answer.has(request.has)
        ]
    before = old.text(malformed=request.malformed)
    after = new.text(malformed=request.malformed)
    if before != after:
        lines = list(
            difflib.unified_diff(
                before.splitlines(), after.splitlines(), "old", "new", "", "", 1, ""
            )
        )
        found += [line[:300] for line in lines[:MAX_DIFF_LINES]]
        if len(lines) > MAX_DIFF_LINES:
            found.append(f"({len(lines) - MAX_DIFF_LINES} more lines)")
    return found


def is_fixed(request: Request, old: Answer, new: Answer) -> bool:
    """Whether only the old image answered with a status not expected."""
    return (
        old.status != request.status
        and new.status == request.status
        and (not request.has or new.has(request.has))
    )


def report(old: tuple[list[Answer], float], new: tuple[list[Answer], float]) -> int:
    """Print what is wrong at one moment, and return how many requests are.

    What only the old image got wrong is printed, not counted.
    """
    wrong = fixed = 0
    for request, before, after in zip(requests(), old[0], new[0], strict=True):
        found = problems(request, before, after)
        if found:
            only_old = is_fixed(request, before, after)
            fixed += only_old
            wrong += not only_old
            note = " (not counted: only the old image is wrong)" if only_old else ""
            print(f"\n{request.method} {request.path}{note}")
            print("\n".join(f"  {line}" for line in found))
    for side, (_, panics) in (("old", old), ("new", new)):
        if panics:
            wrong += side == "new"
            print(f"\nthe {side} image had {panics:g} handlers panic")
    print(f"\n{len(old[0])} requests, {wrong} problems", end="")
    print(f", {fixed} wrong in the old image only" if fixed else "")
    return wrong


def check_schema(core: str, migrate: str) -> None:
    """Refuse a migration image older than the ds-core release `core`."""
    ours = migrate.partition("@")[0].rpartition(":")[2]
    if release(core) > release(ours):
        message = f"an image has ds-core {core}: move MIGRATE from {ours} to it"
        raise StackError(message)


def release(version: str) -> tuple[int, ...]:
    """Return the numbers of a version such as v0.22.9."""
    return tuple(map(int, version.removeprefix("v").split(".")))


def main(argv: Sequence[str] | None = None) -> int:
    """Compare two images at every moment."""
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("old", help="the api image to compare with")
    parser.add_argument("new", help="the api image to check")
    parser.add_argument("--seed", type=Path, required=True)
    parser.add_argument("--engine", choices=("docker", "podman"), default="docker")
    parser.add_argument(
        "--local-images",
        action="store_true",
        help="allow images that are not ours by digest",
    )
    args = parser.parse_args(argv)
    for image in (args.old, args.new):
        # Before anything is built on it.
        if not (args.local_images or API.fullmatch(image)):
            print(
                f"error: {image!r} is not ghcr.io/distant-signal/images/api"
                " with a tag and a sha256 digest",
                file=sys.stderr,
            )
            return 2
    engine = Engine(args.engine)
    seed = args.seed.read_text(encoding="utf-8")
    print(f"old:  {args.old}\nnew:  {args.new}")
    print(f"seed: sha256:{hashlib.sha256(seed.encode()).hexdigest()}")
    if args.old == args.new:
        print("Both are the same image: this only tests the comparison.")
    wrong = 0
    try:
        for image in (args.old, args.new):
            check_schema(engine.core_version(image), MIGRATE)
        postgres = engine.with_faketime(POSTGRES)
        old, new = engine.with_faketime(args.old), engine.with_faketime(args.new)
        for name, moment in MOMENTS.items():
            print(f"\n== {name}: {moment:%Y-%m-%d %H:%M} UTC", flush=True)
            sides = [
                Side(engine, api, postgres, MIGRATE, seed, moment).answers()
                for api in (old, new)
            ]
            wrong += report(sides[0], sides[1])
    except StackError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2
    return 1 if wrong else 0


if __name__ == "__main__":
    sys.exit(main())
