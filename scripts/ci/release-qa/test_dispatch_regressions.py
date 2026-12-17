"""Source-build handoff, nested permissions and discovery contracts."""

import contextlib
import hashlib
import json
import os
import subprocess
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

import yaml

os.environ.setdefault("QA_ROOT", "/tmp/release-qa-tests-unused")
import prepare
import run
import test_dispatch
from test_process_and_export import SOURCE
from test_security_followup import evaluate, workflow

ZIP = "dash-evo-tool-linux-x86_64.zip"
NEW_SHA, OLD_SHA = "a" * 40, "b" * 40


def release_workflow():
    return yaml.load(
        (SOURCE / ".github/workflows/release.yml").read_text(), Loader=yaml.BaseLoader
    )


class DispatchRegressionTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.root = self.base / "runtime"
        self.staging = self.base / "download"
        self.staging.mkdir()
        self.make_zip(self.staging / ZIP)
        self.environment = {
            "QA_ROOT": str(self.root),
            "QA_DOWNLOAD": str(self.staging),
            "GITHUB_REPOSITORY": "owner/repo",
            "GITHUB_SHA": NEW_SHA,
            "GITHUB_REF": "refs/heads/topic",
            "GITHUB_RUN_ID": "123",
            "NEW_TAG": "v1.0.0-weekly.20261117",
            "NEW_REF": "",
            "BASELINE": "",
            "BASELINE_SHA": "",
        }
        self.manifest(self.staging, NEW_SHA)

    def make_zip(self, path):
        with zipfile.ZipFile(path, "w") as archive:
            for name in ("det-cli", "dash-evo-tool"):
                archive.writestr("dash-evo-tool/" + name, "test binary")

    def manifest(self, directory, sha):
        value = {
            "source_sha": sha,
            "sha256": hashlib.sha256((directory / ZIP).read_bytes()).hexdigest(),
            "run_id": "123",
        }
        (directory / "qa-source.json").write_text(json.dumps(value))
        return value

    def execute(self, *args):
        if args[:3] == ("gh", "api", "repos/owner/repo/releases"):
            return json.dumps(
                [
                    [
                        dict(
                            tag_name="v1.0.0-weekly.20261117",
                            prerelease=True,
                            draft=False,
                            created_at="2",
                            published_at="2",
                        )
                    ]
                ]
            )
        if args[:2] == ("git", "rev-parse"):
            return NEW_SHA
        if args[:2] == ("git", "show"):
            self.assertEqual(args[2], NEW_SHA + ":Cargo.toml")
            return '[package]\nversion = "1.0.0-dev"\n'
        if args[:3] == ("gh", "attestation", "verify"):
            # OIDC authenticates the triggering run, even for a baseline checkout.
            self.assertEqual(args[args.index("--source-digest") + 1], NEW_SHA)
        return ""

    def prepare(self):
        with (
            patch.dict(os.environ, self.environment, clear=True),
            patch.object(prepare, "run", side_effect=self.execute),
            patch.object(prepare, "select_baseline", return_value=("v0.9.0", OLD_SHA)),
        ):
            prepare.main()
        self.assertEqual(
            {item.name for item in (self.root / "context").iterdir()},
            {"changes.diff", "commits.txt", "pull-requests.json", "inputs.json"},
        )
        return json.loads((self.root / "context/inputs.json").read_text())

    def initialize(self, version):
        with (
            patch.object(run, "ROOT", self.root),
            patch.object(run, "OUT", self.root / "report"),
            patch.object(
                run.subprocess, "check_output", return_value="det-cli " + version
            ),
        ):
            run.init()

    def baseline(self):
        directory = self.staging / "baseline"
        directory.mkdir()
        self.make_zip(directory / ZIP)
        self.manifest(directory, OLD_SHA)
        self.environment.update(BASELINE="older-branch", BASELINE_SHA=OLD_SHA)
        return directory

    def test_dispatch_tests_are_discovered_by_unittest(self):
        self.assertEqual(
            unittest.defaultTestLoader.loadTestsFromModule(
                test_dispatch
            ).countTestCases(),
            8,
        )

    def test_nested_permissions_for_every_existing_caller(self):
        configs = {
            "./" + str(path.relative_to(SOURCE)): yaml.load(
                path.read_text(), Loader=yaml.BaseLoader
            )
            for path in (SOURCE / ".github/workflows").glob("*.yml")
        }
        ranks = {"none": 0, "read": 1, "write": 2}
        edges = 0
        for path, config in configs.items():
            for name, job in config.get("jobs", {}).items():
                target = job.get("uses", "")
                if target not in (
                    "./.github/workflows/release-qa.yml",
                    "./.github/workflows/release.yml",
                ):
                    continue
                edges += 1
                granted = job.get("permissions", config.get("permissions", {}))
                callee = configs[target]
                for child, definition in callee["jobs"].items():
                    requested = definition.get(
                        "permissions", callee.get("permissions", {})
                    )
                    for scope, level in requested.items():
                        with self.subTest(
                            caller=path, job=name, child=child, scope=scope
                        ):
                            self.assertLessEqual(
                                ranks[level], ranks[granted.get(scope, "none")]
                            )
        self.assertEqual(edges, 4)

    def test_qa_executable_jobs_are_read_only_and_cannot_publish(self):
        for name, job in release_workflow()["jobs"].items():
            enabled = evaluate(job.get("if", "True"), **{"inputs.qa_ref": NEW_SHA})
            if enabled:
                self.assertEqual(job["permissions"]["contents"], "read")
                self.assertNotIn("secrets", job)
                for step in job.get("steps", []):
                    self.assertNotIn("action-gh-release", step.get("uses", ""))
            else:
                self.assertTrue(evaluate(job["if"], **{"inputs.qa_ref": ""}))
        for name in ("build_new", "build_baseline"):
            self.assertNotIn("secrets", workflow()["jobs"][name])

    def test_qa_attests_only_source_manifest(self):
        steps = release_workflow()["jobs"]["build-and-release"]["steps"]
        for qa_ref, subjects in (
            (OLD_SHA, ["qa-source.json"]),
            (NEW_SHA, ["qa-source.json"]),
            ("", ["dash-evo-tool-${{ matrix.platform }}.zip"]),
        ):
            with self.subTest(qa_ref=qa_ref):
                self.assertEqual(
                    [
                        step["with"]["subject-path"]
                        for step in steps
                        if step.get("uses", "").startswith(
                            "actions/attest-build-provenance@"
                        )
                        and evaluate(
                            step.get("if", "True"), **{"inputs.qa_ref": qa_ref}
                        )
                    ],
                    subjects,
                )

    def test_prepare_fetches_absent_baseline_commit_and_history(self):
        origin, checkout = self.base / "origin", self.base / "checkout"

        def git(directory, *args):
            return subprocess.check_output(
                ["git", "-C", str(directory), *args], text=True, timeout=30
            ).strip()

        origin.mkdir()
        git(origin, "init", "-b", "main")
        git(origin, "config", "user.name", "QA test")
        git(origin, "config", "user.email", "qa@example.invalid")
        (origin / "Cargo.toml").write_text('[package]\nversion = "1.0.0-dev"\n')
        git(origin, "add", "Cargo.toml")
        git(origin, "commit", "-m", "common ancestor")
        common = git(origin, "rev-parse", "HEAD")
        git(origin, "commit", "--allow-empty", "-m", "new change")
        new_sha = git(origin, "rev-parse", "HEAD")
        git(origin, "checkout", "-b", "baseline", common)
        git(origin, "commit", "--allow-empty", "-m", "baseline parent")
        old_parent = git(origin, "rev-parse", "HEAD")
        (origin / "baseline.txt").write_text("baseline only\n")
        git(origin, "add", "baseline.txt")
        git(origin, "commit", "-m", "baseline change")
        old_sha = git(origin, "rev-parse", "HEAD")
        git(origin, "checkout", "main")
        git(
            self.base,
            "clone",
            "--no-local",
            "--single-branch",
            "--branch",
            "main",
            str(origin),
            str(checkout),
        )
        for sha in (old_sha, old_parent):
            with self.assertRaises(subprocess.CalledProcessError):
                git(checkout, "cat-file", "-e", sha)

        self.manifest(self.baseline(), old_sha)
        self.manifest(self.staging, new_sha)
        self.environment.update(
            NEW_TAG="",
            NEW_REF=new_sha,
            GITHUB_SHA=new_sha,
            BASELINE="baseline",
            BASELINE_SHA=old_sha,
        )

        def execute(*args):
            if args[0] == "git":
                return git(checkout, *args[1:])
            if args[:3] == ("gh", "api", "repos/owner/repo/releases"):
                return "[]"
            if args[:3] == ("gh", "attestation", "verify"):
                return ""
            if args[0] == "gh" and args[-1].endswith("/pulls"):
                return "[]"
            self.fail(f"Unexpected command: {args}")

        with (
            patch.dict(os.environ, self.environment),
            patch.object(prepare, "run", side_effect=execute) as commands,
        ):
            prepare.main()
        commands.assert_any_call("git", "fetch", "origin", "--", old_sha)
        self.assertEqual(git(checkout, "rev-parse", old_sha + "^"), old_parent)
        context = self.root / "context"
        self.assertEqual((context / "commits.txt").read_text(), new_sha + " new change")
        self.assertIn("-baseline only", (context / "changes.diff").read_text())
        self.assertEqual(
            json.loads((context / "inputs.json").read_text())["baseline_sha"], old_sha
        )
        job = workflow()["jobs"]["prepare"]
        step = next(s for s in job["steps"] if s.get("run", "").endswith("/prepare.py"))
        self.assertEqual(
            step["env"]["BASELINE_SHA"],
            "${{ needs.resolve_builds.outputs.baseline_sha }}",
        )
        self.assertNotIn("${{", step["run"])

    def test_empty_tag_preparation_initializes_with_package_version(self):
        self.environment.update(NEW_TAG="", NEW_REF=NEW_SHA)
        inputs = self.prepare()
        self.initialize("1.0.0-dev+build")
        self.assertEqual(inputs["new_sha"], NEW_SHA)
        self.assertEqual(inputs["new_version"], "1.0.0-dev")
        self.assertEqual(inputs["new_ref"], self.environment["GITHUB_REF"])

    def test_source_bundle_passes_current_parser_new_tag_fallback(self):
        self.environment.update(NEW_TAG="", NEW_REF=NEW_SHA)
        inputs = self.prepare()
        # Without new_version, the current parser uses the same field as older controllers.
        del inputs["new_version"]
        (self.root / "context/inputs.json").write_text(json.dumps(inputs))
        self.initialize("1.0.0-dev+build")

    def test_tag_version_validation_is_unchanged(self):
        self.prepare()
        self.initialize("1.0.0-weekly.20261117+build")

    def test_wrong_branch_binary_version_is_rejected(self):
        self.environment.update(NEW_TAG="", NEW_REF=NEW_SHA)
        self.prepare()
        with self.assertRaisesRegex(ValueError, "version mismatch"):
            self.initialize("9.9.9")

    def test_baseline_verifies_checkout_binding_not_trigger_as_checkout(self):
        directory = self.baseline()
        self.prepare()
        self.assertTrue((directory / ZIP).exists())

    def test_baseline_stays_outside_runtime_bundle(self):
        self.baseline()
        # Isolate the runtime contract from the separate provenance regression.
        with patch.object(
            self,
            "execute",
            side_effect=lambda *a: (
                ""
                if a[:3] == ("gh", "attestation", "verify")
                else DispatchRegressionTests.execute(self, *a)
            ),
        ):
            self.prepare()
        self.initialize("1.0.0-weekly.20261117")
        self.assertEqual(
            {p.name for p in self.root.iterdir()} & {"baseline", "qa-source.json"},
            set(),
        )

    def test_branch_new_and_baseline_initialize_together(self):
        self.baseline()
        self.environment.update(NEW_TAG="", NEW_REF=NEW_SHA)
        self.prepare()
        self.initialize("1.0.0-dev")

    def test_workflow_manifest_binds_actual_checkout_and_archive(self):
        steps = release_workflow()["jobs"]["build-and-release"]["steps"]
        step = next(s for s in steps if s.get("name") == "Bind QA archive to checkout")
        script = step["run"].split("\n", 1)[1].rsplit("PYTHON", 1)[0]
        for checkout in (OLD_SHA, NEW_SHA):
            with (
                self.subTest(checkout=checkout),
                contextlib.chdir(self.staging),
                patch.dict(
                    os.environ, self.environment | {"QA_REF": OLD_SHA}, clear=True
                ),
                patch.object(subprocess, "check_output", return_value=checkout) as git,
            ):
                if checkout == OLD_SHA:
                    exec(compile(script, "release.yml manifest", "exec"), {})
                    value = json.loads(Path("qa-source.json").read_text())
                    self.assertEqual(
                        value,
                        {
                            "source_sha": OLD_SHA,
                            "sha256": hashlib.sha256(
                                Path(ZIP).read_bytes()
                            ).hexdigest(),
                            "run_id": "123",
                        },
                    )
                else:
                    with self.assertRaisesRegex(ValueError, "checkout does not match"):
                        exec(compile(script, "release.yml manifest", "exec"), {})
                git.assert_called_once_with(["git", "rev-parse", "HEAD"], text=True)
        attestation = next(
            s for s in steps if s.get("name") == "Attest QA source manifest"
        )
        upload = next(s for s in steps if s.get("name") == "Upload build artifact")
        self.assertTrue(
            attestation["uses"].startswith("actions/attest-build-provenance@")
        )
        self.assertEqual(attestation["with"]["subject-path"], "qa-source.json")
        self.assertIn("qa-source.json", upload["with"]["path"])
        self.assertLess(steps.index(step), steps.index(attestation))
        self.assertLess(steps.index(attestation), steps.index(upload))
        for step in (step, attestation):
            self.assertTrue(evaluate(step["if"], **{"inputs.qa_ref": OLD_SHA}))
            self.assertFalse(evaluate(step["if"], **{"inputs.qa_ref": ""}))

    def test_source_manifest_rejects_wrong_checkout_digest_and_run(self):
        directory = self.baseline()
        original = self.manifest(directory, OLD_SHA)
        for key, value in (
            ("source_sha", NEW_SHA),
            ("sha256", "0" * 64),
            ("run_id", "999"),
        ):
            with self.subTest(field=key):
                (directory / "qa-source.json").write_text(
                    json.dumps(original | {key: value})
                )
                with (
                    patch.dict(os.environ, self.environment, clear=True),
                    patch.object(prepare, "run", side_effect=self.execute),
                ):
                    with self.assertRaisesRegex(
                        ValueError, "QA source manifest mismatch"
                    ):
                        prepare.verify_source_build(
                            directory / ZIP, OLD_SHA, "owner/repo"
                        )

    def test_source_manifest_must_be_attested_before_use(self):
        with (
            patch.dict(os.environ, self.environment, clear=True),
            patch.object(
                prepare,
                "run",
                side_effect=subprocess.CalledProcessError(1, "gh attestation verify"),
            ),
        ):
            with self.assertRaises(subprocess.CalledProcessError):
                prepare.verify_source_build(self.staging / ZIP, NEW_SHA, "owner/repo")

    def test_source_manifest_verifier_pins_signer_and_trigger(self):
        with (
            patch.dict(os.environ, self.environment, clear=True),
            patch.object(prepare, "run") as execute,
        ):
            prepare.verify_source_build(self.staging / ZIP, NEW_SHA, "owner/repo")
        args = execute.call_args.args
        self.assertEqual(args[3], str(self.staging / "qa-source.json"))
        for flag, expected in (
            ("--source-digest", NEW_SHA),
            ("--signer-digest", NEW_SHA),
            ("--source-ref", "refs/heads/topic"),
            ("--signer-workflow", "owner/repo/.github/workflows/release.yml"),
        ):
            self.assertEqual(args[args.index(flag) + 1], expected)
