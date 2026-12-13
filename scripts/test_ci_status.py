"""Offline regressions for the default-branch CI summary."""

import json
import unittest

from ci_status import rows, suite_state


def suite(result=None, status="COMPLETED", workflow="CI"):
    return {"workflowRun": {"workflow": {"name": workflow}},
            "conclusion": result, "status": status}


class StatusTest(unittest.TestCase):
    def test_unfinished_wins_over_success_in_either_order(self):
        for status in ("QUEUED", "IN_PROGRESS", "PENDING", "WAITING"):
            pair = [suite("SUCCESS"), suite(status=status)]
            for order in (pair, pair[::-1]):
                self.assertEqual(suite_state({"nodes": order}), "PENDING")

    def test_incomplete_suite_list_is_never_green(self):
        self.assertEqual(suite_state({"nodes": [suite("SUCCESS")],
                                      "pageInfo": {"hasNextPage": True}}), "PENDING")

    def test_failure_wins_over_pending_and_success(self):
        for result in ("FAILURE", "CANCELLED", "TIMED_OUT", "ACTION_REQUIRED", None):
            items = [suite("SUCCESS"), suite(result), suite(status="QUEUED")]
            self.assertEqual(suite_state({"nodes": items}), "FAILURE")

    def test_ignored_checks_do_not_supply_a_pass(self):
        items = [suite("FAILURE", workflow="Release-plz"), suite("SKIPPED"), suite("NEUTRAL")]
        self.assertEqual(suite_state({"nodes": items}), "NONE")
        self.assertEqual(suite_state({"nodes": items + [suite("SUCCESS")]}), "SUCCESS")

    def test_pages_with_braces_and_empty_branches(self):
        target = {"oid": "123456789", "committedDate": "2026-01-02T00:00:00Z",
                  "checkSuites": {"nodes": [suite("SUCCESS", workflow="Build {")]}}

        def page(name, ref):
            repo = {"name": name, "defaultBranchRef": ref}
            return json.dumps({"data": {"organization": {"repositories": {"nodes": [repo]}}}})

        data = page("oxideav-a", {"target": target}) + "\n" + page("oxideav-b", None)
        data += page("oxideav.github.io", None)
        self.assertEqual(list(rows(data)), [("oxideav-a", "SUCCESS", "1234567", "2026-01-02"),
                                            ("oxideav-b", "NONE", "", "")])
        for truncated in ("{", '{"errors": ["partial"]}'):
            with self.assertRaises(ValueError):
                list(rows(data + truncated))
