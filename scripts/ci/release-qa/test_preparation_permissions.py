"""Preparation privileges and historical checkout compatibility."""

import unittest

from test_dispatch_regressions import release_workflow, workflow
from test_security_followup import evaluate, reachable


class PreparationPermissionsTests(unittest.TestCase):
    def test_dispatched_builds_can_only_restore_caches(self):
        jobs = workflow()["jobs"]
        for name in ("build_new", "build_baseline"):
            with self.subTest(job=name):
                self.assertEqual(jobs[name].get("cache-mode"), "read")

    def test_source_and_tag_preparation_have_separate_permissions(self):
        jobs = workflow()["jobs"]
        source = jobs["prepare_source"]
        tag = jobs["prepare"]
        self.assertEqual(source["permissions"]["contents"], "read")
        self.assertEqual(tag["permissions"]["contents"], "write")
        self.assertEqual(source["steps"], tag["steps"])
        for value in ("", "v1.0.0-weekly.test"):
            event = {
                "github.event_name": "workflow_dispatch",
                "inputs.tag": value,
                "github.ref": "refs/heads/v1.0-dev",
            }
            self.assertEqual(bool(evaluate(source["if"], **event)), value == "")
            self.assertEqual(bool(evaluate(tag["if"], **event)), value != "")
        self.assertEqual(
            reachable(**{"github.event_name": "workflow_dispatch", "inputs.tag": ""}),
            ["resolve_builds", "build_new", "prepare_source", "review", "report"],
        )
        self.assertIn("prepare_source", jobs["review"]["needs"])
        self.assertIn("prepare_source", jobs["report"]["needs"])

    def test_tag_dispatch_rejects_untrusted_ref_before_checkout(self):
        steps = workflow()["jobs"]["resolve_builds"]["steps"]
        guard = steps[0]
        for ref, tag, rejected in (
            ("refs/heads/v1.0-dev", "v1.0.0", False),
            ("refs/heads/feature", "v1.0.0", True),
            ("refs/heads/feature", "", False),
        ):
            with self.subTest(ref=ref, tag=tag):
                self.assertEqual(
                    bool(
                        evaluate(
                            guard.get("if", "False"),
                            **{"github.ref": ref, "inputs.tag": tag},
                        )
                    ),
                    rejected,
                )
        self.assertIn("::error::", guard["run"])
        self.assertIn("exit 1", guard["run"])
        self.assertNotIn("${{", guard["run"])

    def test_feature_source_dispatch_reaches_review_and_report(self):
        self.assertEqual(
            reachable(
                **{
                    "github.event_name": "workflow_dispatch",
                    "github.ref": "refs/heads/feature",
                    "inputs.tag": "",
                }
            ),
            ["resolve_builds", "build_new", "prepare_source", "review", "report"],
        )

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
