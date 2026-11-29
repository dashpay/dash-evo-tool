"""Manual source builds reuse release packaging without publishing."""

import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import prepare
from test_security_followup import workflow, reachable, evaluate


class DispatchTests(unittest.TestCase):
    def test_optional_tag_and_unchanged_call_interface(self):
        config = workflow()
        assert config["on"]["workflow_dispatch"]["inputs"]["tag"]["required"] == "false"
        call = config["on"]["workflow_call"]
        assert call["inputs"]["tag"]["required"] == "true"
        assert set(call["inputs"]) == {"tag", "baseline", "binary_artifact", "run_id"}
        assert set(call["outputs"]) == {"verdict", "artifact_url"}

    def test_empty_tag_build_path_and_nonempty_concurrency(self):
        event = {
            "github.event_name": "workflow_dispatch",
            "github.ref": "refs/heads/topic",
            "inputs.tag": "",
        }
        assert "build_new" in reachable(**event)
        expression = workflow()["concurrency"]["group"].split("release-qa-", 1)[1]
        assert evaluate(expression, **event) == "refs/heads/topic"
        job = workflow()["jobs"]["build_new"]
        assert job["uses"] == "./.github/workflows/release.yml"
        assert job["with"]["qa_ref"] == "${{ github.sha }}"
        assert "secrets" not in job

    def test_branch_baseline_build_path(self):
        event = {
            "github.event_name": "workflow_dispatch",
            "needs.resolve_builds.outputs.baseline_sha": "a" * 40,
        }
        assert "build_baseline" in reachable(**event)
        assert (
            workflow()["jobs"]["build_baseline"]["uses"]
            == "./.github/workflows/release.yml"
        )

    def test_baseline_ref_resolves_to_immutable_sha(self):
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "output"
            with patch.dict(os.environ, BASELINE="topic", GITHUB_OUTPUT=str(output)):
                with patch.object(
                    prepare, "run", side_effect=["", "", "a" * 40]
                ) as run:
                    prepare.resolve_builds()
            assert output.read_text() == "baseline_sha=" + "a" * 40 + "\n"
            assert ("git", "fetch", "origin", "--", "topic") in [
                c.args for c in run.call_args_list
            ]

    def test_tag_baseline_does_not_schedule_build(self):
        with patch.dict(os.environ, BASELINE="v1.0.0-weekly.20261117"):
            with patch.object(
                prepare, "run", return_value="v1.0.0-weekly.20261117"
            ) as run:
                prepare.resolve_builds()
        assert run.call_count == 1

    def test_tag_baseline_still_checks_ancestry(self):
        candidate = {"tag_name": "v1.0.0-weekly.20261117"}
        with patch.object(prepare, "run", side_effect=["", "a" * 40, ""]) as run:
            assert prepare.select_baseline(
                [candidate], candidate["tag_name"], "b" * 40
            ) == (candidate["tag_name"], "a" * 40)
        assert run.call_args.args == (
            "git",
            "merge-base",
            "--is-ancestor",
            "a" * 40,
            "b" * 40,
        )
