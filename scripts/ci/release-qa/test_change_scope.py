"""Release coverage uses all source chunks and actual GUI scenarios."""

import copy
import json
import tempfile
import unittest
from pathlib import Path

from change_scope import (
    CHUNK_LINES,
    CHUNK_SIZE,
    LINE_SIZE,
    checked_coverage,
    split_text,
    validate_chunks,
    write_chunks,
)


class ChangeScopeTests(unittest.TestCase):
    def test_chunks_preserve_large_and_split_source_text(self):
        diff = "é\n" * CHUNK_SIZE
        body = "x" * (CHUNK_SIZE + 1)
        with tempfile.TemporaryDirectory() as temp:
            context = Path(temp)
            (context / "changes.diff").write_text(diff)
            (context / "pull-requests.json").write_text(
                json.dumps({"42": {"number": 42, "body": body}})
            )
            write_chunks(context)
            index = json.loads((context / "chunks/index.json").read_text())
            for expected, prefix in (
                (diff, "diff-"),
                ('{"number": 42}\n' + body, "pr-"),
            ):
                chunks = [
                    (context / "chunks" / part).read_text()
                    for part in index
                    if part.startswith(prefix)
                ]
                self.assertGreater(len(chunks), 1)
                self.assertTrue(
                    all(len(chunk.encode("utf-8")) <= CHUNK_SIZE for chunk in chunks)
                )
                self.assertTrue(
                    all(len(chunk.splitlines()) <= CHUNK_LINES for chunk in chunks)
                )
                self.assertTrue(
                    all(
                        len(line) <= LINE_SIZE
                        for chunk in chunks
                        for line in chunk.splitlines()
                    )
                )
                self.assertEqual("".join(chunks).replace("↩\n", ""), expected)

    def test_pr_bodies_can_use_windows_line_endings(self):
        with tempfile.TemporaryDirectory() as temp:
            context = Path(temp)
            (context / "changes.diff").write_text("")
            (context / "pull-requests.json").write_text(
                json.dumps({"42": {"number": 42, "body": "One\r\nTwo\rThree"}})
            )
            write_chunks(context)
            validate_chunks(context / "chunks")
            self.assertEqual(
                (context / "chunks/pr-0001.txt").read_bytes(),
                b'{"number": 42}\nOne\nTwo\nThree',
            )

    def test_unicode_separators_stay_inside_a_read_line(self):
        source = ("a" * 800 + "\u2028") * 3
        parts = list(split_text(source))
        lines = "".join(parts).split("\n")
        self.assertTrue(all(len(line) <= LINE_SIZE for line in lines))
        self.assertEqual("".join(parts).replace("↩\n", ""), source)

    def test_coverage_requires_each_planned_result_and_its_pinned_state(self):
        chunks = ["diff-0001.txt", "pr-0001.txt"]
        change = {
            "id": "C1",
            "title": "Changed screen",
            "chunks": chunks,
            "scenarios": ["GUI-1", "GUI-2"],
        }
        plan = {
            "change_scope": {
                "reviewed_chunks": chunks,
                "internal_chunks": {},
                "changes": [change],
            },
            "scenarios": {
                "GUI-1": {"title": "First check", "images": ["changed"]},
                "GUI-2": {
                    "title": "Second check of the same state",
                    "images": ["changed"],
                },
            },
        }
        report = {
            "change_scope": copy.deepcopy(plan["change_scope"]),
            "scenarios": [
                {"id": key, "status": "PASS", **copy.deepcopy(expected)}
                for key, expected in plan["scenarios"].items()
            ],
        }

        def checked():
            return checked_coverage(
                report, plan, chunks, {"changed", "different-state"}
            )

        self.assertIs(checked(), True)
        second = report["scenarios"][1]
        for pictures in ([], ["00-smoke"], ["not-in-gallery"], ["different-state"]):
            second["images"] = pictures
            self.assertIsNone(checked())
        second["images"] = ["changed"]
        second["title"] = "Replaced check"
        self.assertIsNone(checked())
        second["title"] = plan["scenarios"]["GUI-2"]["title"]
        second["status"] = "NOT_REACHED"
        del second["images"]
        self.assertIsNone(checked())
        report["change_scope"]["changes"][0]["uncovered"] = "The test could not run"
        self.assertIs(checked(), False)
        report["change_scope"]["changes"][0]["scenarios"].pop()
        report["scenarios"].pop()
        self.assertIsNone(checked())
