"""Tests of compare-api-images.py: what counts as a difference."""

import contextlib
import importlib.util
import io
import sys
import unittest
from datetime import UTC, datetime
from pathlib import Path
from types import ModuleType
from unittest import mock

SCRIPTS = Path(__file__).resolve().parents[1]


def load(name: str) -> ModuleType:
    """Import the script `name`, which is no module name."""
    spec = importlib.util.spec_from_file_location(
        name.replace("-", "_"), SCRIPTS / f"{name}.py"
    )
    if spec is None or spec.loader is None:
        raise ImportError(name)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


compare = load("compare-api-images")
core_pin = load("check-core-pin")

ID = "j_0123456789abcdef0123456789abcdef"
OTHER = "j_fedcba9876543210fedcba9876543210"


def problems(old: str, new: str, *, status: int = 200, malformed: bool = False) -> int:
    """Count the lines reported for two bodies with the expected status."""
    request = compare.Request("/x", status, malformed=malformed)
    answers = [compare.Answer(status, [], body) for body in (old, new)]
    return len(compare.problems(request, *answers))


def report(old: int, new: int, *, panics: tuple[int, int] = (0, 0)) -> tuple[int, str]:
    """Report one request that should be a 400, by the status of each answer."""
    request = compare.Request("/x", 400)
    sides = [
        ([compare.Answer(status, [], f"answer {status}")], count)
        for status, count in zip((old, new), panics, strict=True)
    ]
    printed = io.StringIO()
    with (
        mock.patch.object(compare, "requests", return_value=[request]),
        contextlib.redirect_stdout(printed),
    ):
        return compare.report(*sides), printed.getvalue()


class Differences(unittest.TestCase):
    """`problems` and the names of random values."""

    def test_the_same_answer_is_no_problem(self) -> None:
        """Two equal answers are fine."""
        self.assertEqual(problems('{"at":"10:00"}', '{"at":"10:00"}'), 0)

    def test_the_text_of_a_time_is_compared_not_its_meaning(self) -> None:
        """`Z` for `+00:00` is a difference, and so is a space."""
        old, new = '{"at":"2026-01-01T00:00:00Z"}', '{"at":"2026-01-01T00:00:00+00:00"}'
        self.assertGreater(problems(old, new), 0)
        self.assertGreater(problems('{"a":1}', '{"a": 1}'), 0)

    def test_an_unexpected_status_fails_even_when_both_agree(self) -> None:
        """Two equal server errors are not a pass."""
        request = compare.Request("/x", 200)
        answer = compare.Answer(500, [], "query failed")
        self.assertEqual(len(compare.problems(request, answer, answer)), 2)

    def test_what_only_the_old_image_gets_wrong_is_shown_not_counted(self) -> None:
        """A fix in the new image does not fail the run; its own errors do."""
        wrong, printed = report(500, 400)
        self.assertEqual(wrong, 0)
        self.assertIn("the old image answered 500, not 400", printed)
        self.assertIn("1 wrong in the old image only", printed)
        for old, new in ((400, 500), (500, 500), (500, 200)):
            self.assertEqual(report(old, new)[0], 1, (old, new))

    def test_only_the_new_images_panics_count(self) -> None:
        """A panic in the old image is shown."""
        wrong, printed = report(400, 400, panics=(1, 0))
        self.assertEqual(wrong, 0)
        self.assertIn("the old image had 1 handlers panic", printed)
        self.assertEqual(report(400, 400, panics=(0, 1))[0], 1)

    def test_a_fixed_status_with_no_rows_still_counts(self) -> None:
        """The new answer must have what the request says it has."""
        request = compare.Request("/x", has="trains")
        old = compare.Answer(500, [], "query failed")
        for body, fixed in (('{"trains":[1]}', True), ('{"trains":[]}', False)):
            new = compare.Answer(200, [], body)
            self.assertEqual(compare.is_fixed(request, old, new), fixed, body)

    def test_only_the_wording_may_differ_and_only_if_malformed(self) -> None:
        """The parser's wording is the one difference allowed."""
        old = "Invalid URL: date: input contains invalid characters"
        new = "Invalid URL: date: expected a date such as 2026-12-24"
        self.assertEqual(problems(old, new, status=400, malformed=True), 0)
        self.assertGreater(problems(old, new, status=400), 0)
        self.assertGreater(
            problems(old, new.replace("URL", "path"), status=400, malformed=True), 0
        )

    def test_random_ids_are_named_by_first_appearance(self) -> None:
        """Ids are named in order, so a swap still shows."""
        old, new = compare.Names(), compare.Names()
        self.assertEqual(old.replace(f"{ID} {ID}"), new.replace(f"{OTHER} {OTHER}"))
        self.assertNotEqual(old.replace(ID), new.replace(ID))

    def test_a_short_token_is_not_hidden_unless_named(self) -> None:
        """A cursor of 43 characters is compared; a named field is not."""
        cursor = "A" * 43
        self.assertEqual(compare.Names().replace(cursor), cursor)

    def test_every_header_is_compared(self) -> None:
        """A time in a header shows, whatever the header is called."""
        request = compare.Request("/x")
        for name in ("last-modified", "x-polled-at", "x-anything"):
            answers = [
                compare.Answer(200, [(name, f"Wed, 18 Nov 2026 10:00:00 {zone}")], "x")
                for zone in ("GMT", "UTC")
            ]
            self.assertGreater(len(compare.problems(request, *answers)), 0, name)

    def test_an_answer_without_its_rows_fails_on_either_side(self) -> None:
        """An empty list inside an object is empty, and so is a missing name."""
        request = compare.Request("/x", has="trains")
        full = compare.Answer(200, [], '{"trains":[{"uid":"A"}]}')
        self.assertEqual(compare.problems(request, full, full), [])
        for body in ('{"trains":[]}', "{}", "[]", "", "null"):
            empty = compare.Answer(200, [], body)
            self.assertEqual(len(compare.problems(request, empty, empty)), 2, body)

    def test_a_path_goes_through_lists_and_text_is_searched(self) -> None:
        """`0` is the first item; an answer that is not JSON holds the text."""
        self.assertTrue(compare.Answer(200, [], '[{"a":{"b":0}}]').has("0.a.b"))
        self.assertFalse(compare.Answer(200, [], "[]").has("0"))
        self.assertTrue(compare.Answer(200, [], "BEGIN:VEVENT").has("VEVENT"))


class Images(unittest.TestCase):
    """What may be built on."""

    def test_only_our_api_image_by_digest(self) -> None:
        """Anything else is refused before it reaches a build."""
        name, digest = "ghcr.io/distant-signal/images/api", f"@sha256:{'0' * 64}"
        for good in (f"{name}{digest}", f"{name}:build.1-abc{digest}"):
            self.assertIsNotNone(compare.API.fullmatch(good), good)
        for bad in (
            "",
            name,
            f"{name}:build.1-abc",
            f"{name}-other{digest}",
            f"docker.io/x/api{digest}",
            f"{name}{digest}\nRUN id",
            f"{name}{digest} AS x",
        ):
            self.assertIsNone(compare.API.fullmatch(bad), bad)

    def test_a_schema_older_than_an_image_is_refused(self) -> None:
        """The pinned migrations must be as new as both images."""
        pin = "x/ds-migrate:v0.22.9@sha256:0"
        compare.check_schema("v0.22.9", pin)
        with self.assertRaises(compare.StackError):
            compare.check_schema("v0.22.10", pin)

    def test_the_migrations_are_as_new_as_the_pinned_ds_core(self) -> None:
        """A ds-core bump moves MIGRATE too, or no image with it can be compared."""
        _, tag = core_pin.check(SCRIPTS.parent)
        self.assertIsNotNone(tag)
        compare.check_schema(tag, compare.MIGRATE)


class Requests(unittest.TestCase):
    """The list of requests."""

    def test_dates_follow_london(self) -> None:
        """Today is London's, not UTC's."""
        found = compare.days(datetime(2026, 7, 1, 23, 30, tzinfo=UTC))
        self.assertEqual(found["today"], "2026-07-02")
        self.assertEqual(found["next_monday"], "2026-07-06")

    def test_every_answer_says_what_it_must_have(self) -> None:
        """No answer may be compared while empty."""
        # There is no date after the last one to preview.
        allowed = {("/JourneyTemplates/preview-dates", compare.FAR)}
        for request in compare.requests():
            if request.status in {200, 201} and not request.has:
                day = (request.body or {}).get("startsOn")
                self.assertIn((request.path, day), allowed)

    def test_the_moments_reach_both_clock_changes(self) -> None:
        """Each change is a moment's today or tomorrow in London."""
        reached = {
            compare.days(moment)[name]
            for moment in compare.MOMENTS.values()
            for name in ("today", "tomorrow")
        }
        self.assertLessEqual({"2026-10-25", "2027-03-28"}, reached)

    def test_what_is_listed_as_left_out_is_not_requested(self) -> None:
        """A route comes off the list when a request for it is added."""
        sent = {
            f"{request.method} {request.path.partition('?')[0].removeprefix('/public')}"
            for request in compare.requests()
        }
        for name in (name for names in compare.NOT_COVERED.values() for name in names):
            if compare.re.fullmatch(r"[A-Z]+ /\S+", name):
                parts = compare.re.split(r"\{\w+\}", name)
                route = r"[^/]+".join(map(compare.re.escape, parts))
                found = [path for path in sent if compare.re.fullmatch(route, path)]
                self.assertEqual(found, [], name)

    def test_every_name_a_request_uses_is_known_by_then(self) -> None:
        """No request is sent with a name left in it."""
        known = set(compare.days(datetime(2026, 11, 18, tzinfo=UTC)))
        for request in compare.requests():
            text = f"{request.path} {compare.json.dumps(request.body)}"
            used = set(compare.re.findall(r"\{(\w+)\}", text))
            self.assertLessEqual(used, known, request.path)
            known |= set(request.save)


if __name__ == "__main__":
    unittest.main()
