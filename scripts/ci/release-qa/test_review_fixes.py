"""Offline regressions for artifact trust, final evidence and manual triggering."""

import json
import os
import subprocess
import tempfile
import unittest
import zipfile
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from PIL import Image
import yaml

os.environ.setdefault("QA_ROOT", "/tmp/release-qa-tests-unused")
import run
import prepare
import wallet
import ui
from change_scope import APPROVED_PLAN, PLAN_DRAFT, write_chunks
from test_process_and_export import REPORT, SOURCE
from test_security_followup import evaluate, reachable, workflow


NAVIGATION = {
    "GUI-1": {"title": "Navigate the changed build", "images": ["navigation"]}
}


class ReviewFixTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.out = self.root / "report"
        self.out.mkdir()
        for name, value in (("ROOT", self.root), ("OUT", self.out)):
            p = patch.object(run, name, value)
            p.start()
            self.addCleanup(p.stop)

    def evidence(self):
        (self.root / "context/chunks").mkdir(parents=True)
        (self.root / "context/chunks/index.json").write_text('["diff-0001.txt"]')
        (self.root / "context/chunks/sources.json").write_text(
            '{"diff-0001.txt": [{"source": "changes.diff", "first": 1, "last": 3}]}'
        )
        (self.root / "reviewed-chunks").mkdir()
        (self.root / "reviewed-chunks/diff-0001.txt").touch()
        (self.root / "context/commits.txt").write_text("abcdef0123456 internal")
        for name in (
            "report.md",
            "verified-changelog.md",
            "scenarios.md",
            "story-checklist.md",
            "index.html",
        ):
            (self.out / name).write_text("Final evidence")
        (self.out / "meta.json").write_text(
            json.dumps(
                {
                    "images": [],
                    "coverage": [
                        {
                            "commit": "abcdef0",
                            "subject": "Internal",
                            "images": [],
                            "note": "no user-visible change",
                        }
                    ],
                }
            )
        )
        (self.out / "spec.json").write_text("{}")
        scope = {
            "reviewed_chunks": ["diff-0001.txt"],
            "internal_chunks": {"diff-0001.txt": "Internal maintenance"},
            "changes": [],
        }
        self.write_approved_plan(scope, NAVIGATION)
        (self.out / "report.json").write_text(
            json.dumps(
                REPORT
                | {
                    "change_scope": scope,
                    "scenarios": [
                        {"id": "GUI-1", "status": "PASS", **NAVIGATION["GUI-1"]}
                    ],
                }
            )
        )
        (self.out / "new").mkdir()
        Image.new("RGB", (20, 20)).save(self.out / "new/navigation.png")
        meta = run.read(self.out / "meta.json")
        meta["images"] = [{"name": "navigation", "title": "Navigation"}]
        (self.out / "meta.json").write_text(json.dumps(meta))
        (self.out / "spec.json").write_text('{"navigation":[]}')
        run.render_gallery()
        (self.root / "wallet.json").write_text('{"funding":"sent","refund":"sent"}')
        run.receipt(smoke=True, agent_ok=True, gui_stopped=True)

    def write_approved_plan(self, scope, scenarios):
        (self.root / APPROVED_PLAN).write_text(
            json.dumps({"change_scope": scope, "scenarios": scenarios})
        )

    def test_display_allowlist_and_init_reject_planted_files(self):
        (self.root / "display.json").write_text(
            json.dumps(
                {"LD_PRELOAD": "/evil.so", "DBUS_SESSION_BUS_ADDRESS": "unix:path=/bus"}
            )
        )
        self.assertNotIn("LD_PRELOAD", run.env())
        self.assertEqual(run.env()["DBUS_SESSION_BUS_ADDRESS"], "unix:path=/bus")
        with patch.object(run.subprocess, "check_output") as execute:
            with self.assertRaisesRegex(ValueError, "Unexpected QA input"):
                run.init()
        execute.assert_not_called()
        (self.root / "display.json").unlink()
        (self.root / "extra.so").touch()
        with self.assertRaisesRegex(ValueError, "Unexpected QA input"):
            run.init()

    def test_init_builds_coverage_from_the_public_bundle(self):
        self.out.rmdir()
        context = self.root / "context"
        context.mkdir()
        (context / "inputs.json").write_text('{"new_tag":"v1.0.0"}')
        (context / "changes.diff").write_text("A change")
        (context / "commits.txt").write_text("")
        (context / "pull-requests.json").write_text("{}")
        with zipfile.ZipFile(
            self.root / "dash-evo-tool-linux-x86_64.zip", "w"
        ) as archive:
            for name in ("dash-evo-tool", "det-cli"):
                archive.writestr(f"dash-evo-tool/{name}", "test binary")
        with patch.object(run.subprocess, "check_output", return_value="det-cli 1.0.0"):
            run.init()
        self.assertEqual((context / "chunks/diff-0001.txt").read_text(), "A change")
        self.assertEqual(
            json.loads((context / "chunks/index.json").read_text()), ["diff-0001.txt"]
        )

    def test_init_accepts_prepared_chunks_and_rejects_unindexed_files(self):
        self.out.rmdir()
        context = self.root / "context"
        context.mkdir()
        (context / "inputs.json").write_text('{"new_tag":"v1.0.0"}')
        (context / "changes.diff").write_text("A change")
        (context / "pull-requests.json").write_text("{}")
        write_chunks(context)
        with zipfile.ZipFile(
            self.root / "dash-evo-tool-linux-x86_64.zip", "w"
        ) as archive:
            for name in ("dash-evo-tool", "det-cli"):
                archive.writestr(f"dash-evo-tool/{name}", "test binary")
        extra = context / "chunks/diff-9999.txt"
        extra.touch()
        with self.assertRaisesRegex(ValueError, "Unexpected QA input"):
            run.init()
        extra.unlink()
        with patch.object(run.subprocess, "check_output", return_value="det-cli 1.0.0"):
            run.init()
        self.assertTrue((self.root / "app/dash-evo-tool/det-cli").is_file())

    def test_init_rejects_context_with_source_omitted_from_chunks(self):
        self.out.rmdir()
        context = self.root / "context"
        context.mkdir()
        (context / "inputs.json").write_text('{"new_tag":"v1.0.0"}')
        (context / "changes.diff").write_text("A change\n")
        (context / "pull-requests.json").write_text("{}")
        write_chunks(context)
        (context / "chunks/diff-0001.txt").unlink()
        (context / "chunks/index.json").write_text("[]")
        with self.assertRaisesRegex(ValueError, "Unexpected QA input"):
            run.init()

    def test_notes_only_coverage_requires_a_list_and_all_commits(self):
        self.evidence()
        self.assertTrue(run.evidence_complete())
        (self.root / "context/commits.txt").write_text("123456789 uncovered")
        self.assertFalse(run.evidence_complete())
        for images in (None, {}, ""):
            (self.out / "meta.json").write_text(
                json.dumps({"images": images, "coverage": []})
            )
            self.assertFalse(run.evidence_complete())

    def test_finish_regenerates_final_gallery_and_omits_unlisted_captures(self):
        self.evidence()
        for directory in ("new", "annotated", "annotated/clean"):
            (self.out / directory).mkdir(parents=True, exist_ok=True)
            Image.new("RGB", (20, 20)).save(self.out / directory / "unlisted.png")
        Image.new("RGB", (20, 20)).save(self.out / "new/00-smoke.png")
        (self.out / "index.html").write_text("Stale gallery")
        self.assertTrue(run.finish())
        self.assertEqual(run.read(self.root / "export/result.json")["verdict"], "PASS")
        page = (self.root / "export/index.html").read_text()
        self.assertFalse((self.root / "export/visual-changelog.html").exists())
        self.assertIn("no user-visible change", page)
        self.assertNotIn("Stale gallery", page)
        self.assertFalse((self.out / "annotated/unlisted.png").exists())
        self.assertTrue((self.root / "export/new/00-smoke.png").exists())
        self.assertFalse(list((self.root / "export").rglob("unlisted.png")))

    def test_pass_export_carries_the_validated_chunk_source_map(self):
        self.evidence()
        sources = self.root / "context/chunks/sources.json"
        (self.out / "chunks").mkdir()
        (self.out / "chunks/sources.json").write_text('{"forged.txt": []}')
        self.assertTrue(run.finish())
        export = self.root / "export"
        self.assertEqual(run.read(export / "result.json")["verdict"], "PASS")
        self.assertEqual(
            (export / "chunks/sources.json").read_bytes(), sources.read_bytes()
        )
        files = run.read(export / "export-manifest.json")["files"]
        self.assertIn("chunks/sources.json", files)

        sources.unlink()
        self.assertFalse(run.finish())
        self.assertEqual(run.read(export / "result.json")["verdict"], "INCOMPLETE")
        self.assertFalse((export / "chunks/sources.json").exists())

    def test_finish_requires_delegated_reads_and_reports_uncovered_changes(self):
        self.evidence()
        path = self.out / "report.json"
        report = json.loads(path.read_text())
        marker = self.root / "reviewed-chunks/diff-0001.txt"
        marker.unlink()
        self.assertTrue(run.finish())
        self.assertEqual(
            run.read(self.root / "export/result.json")["verdict"], "INCOMPLETE"
        )

        marker.touch()
        report["change_scope"]["internal_chunks"] = {}
        report["change_scope"]["changes"] = [
            {
                "id": "C1",
                "title": "Changed screen",
                "chunks": ["diff-0001.txt"],
                "scenarios": [],
                "uncovered": "Testnet connection unavailable",
            }
        ]
        scope = json.loads(json.dumps(report["change_scope"]))
        del scope["changes"][0]["uncovered"]
        self.write_approved_plan(scope, NAVIGATION)
        path.write_text(json.dumps(report))
        self.assertTrue(run.finish())
        self.assertEqual(run.read(self.root / "export/result.json")["verdict"], "NOTE")

    def test_finish_rejects_a_change_and_scenario_removed_after_approval(self):
        self.evidence()
        path = self.out / "report.json"
        report = json.loads(path.read_text())
        change = {
            "id": "C1",
            "title": "Changed screen",
            "chunks": ["diff-0001.txt"],
            "scenarios": ["GUI-2"],
        }
        self.write_approved_plan(
            report["change_scope"] | {"changes": [change], "internal_chunks": {}},
            NAVIGATION | {"GUI-2": {"title": "Changed screen", "images": ["changed"]}},
        )
        # The final report silently relabels the chunk and omits the second scenario.
        for claimed in ("PASS", "FAIL"):
            with self.subTest(claimed=claimed):
                report["summary"] = {"complete": True, "verdict": claimed}
                path.write_text(json.dumps(report))
                self.assertTrue(run.finish())
                self.assertEqual(
                    run.read(self.root / "export/result.json")["verdict"], "INCOMPLETE"
                )

    def test_finish_rejects_a_gap_for_a_passing_scenario(self):
        self.evidence()
        path = self.out / "report.json"
        report = json.loads(path.read_text())
        gap = {
            "id": "GUI-1",
            "category": "ci_fixed_viewport",
            "reason": "The scenario requires a different window size.",
        }
        report["not_reached"] = [gap]
        path.write_text(json.dumps(report))
        self.assertTrue(run.finish())
        self.assertEqual(
            run.read(self.root / "export/result.json")["verdict"], "INCOMPLETE"
        )

        gap["id"] = "SEPARATE-LIMIT"
        path.write_text(json.dumps(report))
        self.assertTrue(run.finish())
        self.assertEqual(run.read(self.root / "export/result.json")["verdict"], "PASS")

    def test_approval_is_required_before_gui_actions_and_cannot_be_replaced(self):
        self.evidence()
        snapshot = self.root / APPROVED_PLAN
        snapshot.rename(self.out / PLAN_DRAFT)
        marker = self.root / "reviewed-chunks/diff-0001.txt"
        marker.unlink()
        (self.root / "window").write_text("1")
        with (
            patch.object(ui, "ROOT", self.root),
            patch.object(ui, "OUT", self.out),
            patch.object(ui, "run") as command,
        ):
            with patch.object(ui.sys, "argv", ["qa-ui", "click", "0", "0"]):
                with self.assertRaisesRegex(ValueError, "Approve the change plan"):
                    ui.main()
            command.assert_not_called()
            with patch.object(ui.sys, "argv", ["qa-ui", "approve-plan"]):
                with self.assertRaisesRegex(ValueError, "delegated full read"):
                    ui.main()
                self.assertFalse(snapshot.exists())
                marker.touch()
                ui.main()
                approved = snapshot.read_bytes()
                draft = self.out / PLAN_DRAFT
                plan = json.loads(draft.read_text())
                plan["scenarios"]["GUI-1"]["title"] = "Replacement"
                draft.write_text(json.dumps(plan))
                with self.assertRaises(FileExistsError):
                    ui.main()
                self.assertEqual(snapshot.read_bytes(), approved)

    def test_capture_does_not_replace_an_existing_state(self):
        (self.root / "window").write_text("1")
        (self.out / "new").mkdir()
        (self.root / "approved-plan.json").write_text("{}")
        path = self.out / "new/changed.png"
        path.write_bytes(b"first state")

        def scrot(*args):
            Path(args[-1]).write_bytes(b"later state")

        with (
            patch.object(ui, "ROOT", self.root),
            patch.object(ui, "OUT", self.out),
            patch.object(ui, "run", side_effect=scrot),
            patch.object(ui.sys, "argv", ["qa-ui", "capture", "changed"]),
        ):
            with self.assertRaises(FileExistsError):
                ui.main()
        self.assertEqual(path.read_bytes(), b"first state")

    def test_ui_gallery_rerun_drops_removed_image_defects(self):
        (self.root / APPROVED_PLAN).write_text("{}")
        (self.root / "window").write_text("1")
        (self.out / "new").mkdir()
        spec = {
            name: [
                {
                    "kind": "defect",
                    "rect": [40, 40, 120, 100],
                    "pill": [150, 40],
                    "label": "Defect: example",
                }
            ]
            for name in ("01-keep", "02-remove")
        }
        for name in spec:
            Image.new("RGB", (480, 240)).save(self.out / "new" / f"{name}.png")

        def execute(python, script, *args):
            local = SOURCE / ".claude/skills/visual-diff/scripts" / Path(script).name
            result = subprocess.run(
                [python, str(local), *args], capture_output=True, text=True, timeout=60
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        with (
            patch.object(ui, "ROOT", self.root),
            patch.object(ui, "OUT", self.out),
            patch.object(ui, "run", side_effect=execute),
            patch("sys.argv", ["qa-ui", "gallery"]),
        ):
            for names in (list(spec), ["01-keep"]):
                (self.out / "spec.json").write_text(
                    json.dumps({name: spec[name] for name in names})
                )
                (self.out / "meta.json").write_text(
                    json.dumps(
                        {
                            "images": [{"name": name, "title": name} for name in names],
                            "coverage": [],
                        }
                    )
                )
                ui.main()
                manifest = json.loads((self.out / "annotated/defects.json").read_text())
                self.assertEqual(set(manifest), set(names))
            self.assertNotIn("02-remove", (self.out / "index.html").read_text())

    def test_render_failure_cannot_export_stale_gallery_or_pass(self):
        self.evidence()
        with patch.object(
            run.subprocess,
            "run",
            side_effect=subprocess.CalledProcessError(1, "render"),
        ):
            run.finish()
        self.assertEqual(
            run.read(self.root / "export/result.json")["verdict"], "INCOMPLETE"
        )
        self.assertFalse((self.root / "export/index.html").exists())

    def test_oversized_log_keeps_report_and_head_tail(self):
        self.evidence()
        (self.root / "launch.log").write_text("HEAD" + "x" * 30_000_000 + "TAIL")
        self.assertTrue(run.finish())
        exported = self.root / "export"
        self.assertEqual(run.read(exported / "result.json")["verdict"], "INCOMPLETE")
        text = (exported / "app-launch.log").read_text()
        self.assertTrue(text.startswith("HEAD") and text.endswith("TAIL"))
        self.assertIn("[TRUNCATED]", text)
        self.assertLessEqual(len(text.encode()), 30_000_000)
        self.assertTrue((exported / "report.md").exists())

    def test_resume_reports_missing_pid_timeout(self):
        with (
            patch.object(wallet, "det", return_value={"active": "testnet"}),
            patch.object(
                run, "launch", return_value=SimpleNamespace(poll=lambda: None)
            ),
            patch.object(run.time, "sleep"),
        ):
            with self.assertRaisesRegex(RuntimeError, "monitor.*PID"):
                run.resume()

    def test_same_repo_label_only_and_report_only(self):
        workflow = yaml.load(
            (SOURCE / ".github/workflows/release-qa.yml").read_text(),
            Loader=yaml.BaseLoader,
        )
        self.assertEqual(workflow["on"]["pull_request"]["types"], ["labeled"])
        jobs = workflow["jobs"]
        self.assertEqual(
            set(jobs),
            {
                "resolve_builds",
                "build_new",
                "build_baseline",
                "prepare_pr",
                "prepare",
                "prepare_source",
                "review",
                "report",
            },
        )
        self.assertIn("needs.prepare_pr.result != 'skipped'", jobs["report"]["if"])
        for name, job in jobs.items():
            if name not in {"prepare", "build_new", "build_baseline"}:
                self.assertNotEqual(job.get("permissions", {}).get("contents"), "write")
            for step in job.get("steps", []):
                self.assertNotRegex(
                    step.get("run", ""), r"gh release (edit|create|delete|upload)"
                )
                if "actions/checkout@" in step.get("uses", "") and name in {
                    "prepare_pr",
                    "prepare",
                    "prepare_source",
                }:
                    self.assertIn(
                        "github.event.pull_request.head.sha", step["with"]["ref"]
                    )
                if "CLAUDE_CODE_OAUTH_TOKEN" in step.get("env", {}):
                    self.assertEqual(step.get("id"), "agent")

    def test_controller_checkout_for_each_review_entry(self):
        steps = workflow()["jobs"]["review"]["steps"]
        repository = "dashpay/dash-evo-tool"
        dev = "refs/heads/v1.0-dev"
        dispatch = "workflow_dispatch"
        for caller, trigger, ref, tag, preparation in (
            ("release-qa", "pull_request", "refs/pull/1/merge", "", ["prepare_pr"]),
            ("release-qa", dispatch, dev, "v1.0.0", ["resolve_builds", "prepare"]),
            (
                "release-qa",
                dispatch,
                "refs/heads/topic",
                "",
                ["resolve_builds", "build_new", "prepare_source"],
            ),
            ("weekly-build", "schedule", dev, "v1.0.0", ["prepare"]),
            ("weekly-build", dispatch, dev, "v1.0.0", ["prepare"]),
        ):
            with self.subTest(caller=caller, trigger=trigger, ref=ref, tag=tag):
                event = {
                    "github.event_name": trigger,
                    "github.repository": repository,
                    "github.ref": ref,
                    "github.workflow_ref": f"{repository}/.github/workflows/{caller}.yml@{ref}",
                    "inputs.tag": tag,
                }
                self.assertEqual(reachable(**event), [*preparation, "review", "report"])
                checkouts = [
                    step["with"]
                    for step in steps
                    if step.get("uses", "").startswith("actions/checkout@")
                    and evaluate(step.get("if", "True"), **event)
                ]
                self.assertEqual(len(checkouts), 1)
                checkout = checkouts[0]
                self.assertEqual(checkout["ref"], dev)
                self.assertEqual(checkout.get("repository"), repository)
                self.assertEqual(checkout.get("path", "."), ".")
                self.assertEqual(checkout["persist-credentials"], "false")
                setup_commands = [
                    step["run"]
                    for step in steps
                    if "setup.sh" in step.get("run", "")
                    and evaluate(step.get("if", "True"), **event)
                ]
                self.assertEqual(
                    setup_commands, ["bash scripts/ci/release-qa/setup.sh"]
                )

    def test_review_uses_checkout_for_setup_and_prompt(self):
        config = workflow()
        review = config["jobs"]["review"]
        steps = review["steps"]
        setup = next(step for step in steps if "setup.sh" in step.get("run", ""))
        for scope in (config, review):
            self.assertNotIn(
                "working-directory", scope.get("defaults", {}).get("run", {})
            )
        self.assertNotIn("working-directory", setup)
        agent = next(step for step in steps if step.get("id") == "agent")
        self.assertEqual(agent["run"], "python3 /opt/release-qa/run.py agent")
        env = config.get("env", {}) | review.get("env", {}) | agent.get("env", {})
        self.assertEqual(env["QA_SOURCE"], "${{ github.workspace }}")
        (download,) = [
            step["with"]
            for step in steps
            if step.get("uses", "").startswith("actions/download-artifact@")
        ]
        self.assertEqual(
            download, {"name": "release-qa-input", "path": "${{ env.QA_ROOT }}"}
        )

    def test_latest_weekly_ignores_drafts_stable_and_non_weekly(self):
        releases = [
            dict(tag_name=tag, prerelease=pre, draft=draft, published_at=date)
            for tag, pre, draft, date in (
                ("v1.0.0-weekly.20261117", True, False, "2026-11-17"),
                ("v1.0.0-weekly.20261124", True, False, "2026-11-24"),
                ("v1.0.0-weekly.20261201", True, True, None),
                ("v2.0.0", False, False, "2026-12-02"),
                ("v2.0.1-rc.1", True, False, "2026-12-03"),
            )
        ]
        self.assertEqual(
            prepare.select_new_release(releases, "")["tag_name"],
            "v1.0.0-weekly.20261124",
        )
        self.assertEqual(
            prepare.select_new_release(releases, releases[0]["tag_name"]), releases[0]
        )

    def test_prepare_copies_only_verified_zip(self):
        staging, inputs = self.root / "download", self.root / "inputs"
        staging.mkdir()
        binary = staging / "dash-evo-tool-linux-x86_64.zip"
        binary.write_bytes(b"attested zip")
        (staging / "display.json").write_text('{"LD_PRELOAD":"/evil.so"}')
        (staging / "extra.so").touch()
        releases = [
            dict(
                tag_name=name,
                prerelease=True,
                draft=False,
                created_at=date,
                published_at=date,
            )
            for name, date in (("v1.0.1", "2"), ("v1.0.0", "1"))
        ]

        def execute(*args):
            if args[:2] == ("gh", "api"):
                return json.dumps([releases])
            if args[:3] == ("gh", "attestation", "verify"):
                self.assertFalse((inputs / binary.name).exists())
            return ""

        with (
            patch.dict(
                os.environ,
                QA_ROOT=str(inputs),
                QA_DOWNLOAD=str(staging),
                NEW_TAG="v1.0.1",
                BASELINE="",
                GITHUB_REPOSITORY="owner/repo",
            ),
            patch.object(prepare, "run", side_effect=execute),
        ):
            prepare.main()
        self.assertEqual({p.name for p in inputs.iterdir()}, {binary.name, "context"})
        self.assertEqual((inputs / binary.name).read_bytes(), binary.read_bytes())

    def test_atomic_state_preserves_old_file_on_replace_failure(self):
        import atomic

        path = self.root / "state.json"
        path.write_text("old")
        with patch.object(atomic.os, "replace", side_effect=OSError):
            with self.assertRaises(OSError):
                atomic.atomic_write(path, "new")
        self.assertEqual(path.read_text(), "old")
        self.assertEqual(
            {p.name for p in self.root.iterdir()}, {"state.json", "report"}
        )
