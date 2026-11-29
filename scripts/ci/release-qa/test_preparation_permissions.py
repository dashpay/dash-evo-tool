"""Preparation privileges and historical checkout compatibility."""

import unittest

from test_dispatch_regressions import release_workflow, workflow
from test_security_followup import evaluate, reachable


class PreparationPermissionsTests(unittest.TestCase):
    def test_source_and_tag_preparation_have_separate_permissions(self):
        jobs = workflow()["jobs"]
        source = jobs["prepare_source"]
        tag = jobs["prepare"]
        self.assertEqual(source["permissions"]["contents"], "read")
        self.assertEqual(tag["permissions"]["contents"], "write")
        self.assertEqual(source["steps"], tag["steps"])
        for value in ("", "v1.0.0-weekly.test"):
            event = {"github.event_name": "workflow_dispatch", "inputs.tag": value}
            self.assertEqual(bool(evaluate(source["if"], **event)), value == "")
            self.assertEqual(bool(evaluate(tag["if"], **event)), value != "")
        self.assertEqual(
            reachable(**{"github.event_name": "workflow_dispatch", "inputs.tag": ""}),
            ["resolve_builds", "build_new", "prepare_source", "review", "report"],
        )
        self.assertIn("prepare_source", jobs["review"]["needs"])
        self.assertIn("prepare_source", jobs["report"]["needs"])

    def test_empty_version_override_skips_checkout_local_action(self):
        steps = release_workflow()["jobs"]["build-and-release"]["steps"]
        step = next(
            s
            for s in steps
            if s.get("uses") == "./.github/actions/apply-version-override"
        )
        for value in ("", "1.0.0"):
            self.assertEqual(
                bool(
                    evaluate(
                        step.get("if", "True"), **{"inputs.version_override": value}
                    )
                ),
                bool(value),
            )
        self.assertEqual(step["with"]["version"], "${{ inputs.version_override }}")
