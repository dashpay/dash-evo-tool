"""Release coverage uses all source chunks and actual GUI scenarios."""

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

    def test_coverage_requires_real_scenario_and_reviewed_sources(self):
        chunks = ["diff-0001.txt", "pr-0001.txt"]
        change = {
            "id": "C1",
            "title": "Changed screen",
            "chunks": chunks,
            "scenarios": ["GUI-1"],
        }
        report = {
            "change_scope": {
                "reviewed_chunks": chunks,
                "internal_chunks": {},
                "changes": [change],
            },
            "scenarios": [{"id": "GUI-1", "status": "PASS", "images": ["changed"]}],
        }

        def checked():
            return checked_coverage(report, chunks, {"changed"})

        self.assertIs(checked(), True)
        report["scenarios"][0]["status"] = "NOTE"
        self.assertIs(checked(), True)
        change["scenarios"].append("GUI-2")
        report["scenarios"].append({"id": "GUI-2", "status": "NOT_REACHED"})
        self.assertIsNone(checked())
        change["uncovered"] = "The error-path scenario could not run"
        self.assertIs(checked(), False)
        del change["uncovered"]
        report["scenarios"].pop()
        change["scenarios"].pop()
        for pictures in ([], ["00-smoke"], ["not-in-gallery"]):
            report["scenarios"][0]["images"] = pictures
            self.assertIsNone(checked())
        report["scenarios"][0]["images"] = ["changed"]
        change["chunks"] = chunks[:1]
        self.assertIsNone(checked())
        report["change_scope"]["internal_chunks"] = {chunks[1]: "Internal work"}
        self.assertIs(checked(), True)
        report["scenarios"][0]["status"] = "NOT_REACHED"
        self.assertIsNone(checked())
        change["uncovered"] = "Network connection unavailable"
        self.assertIs(checked(), False)
        report["change_scope"]["reviewed_chunks"] = chunks[:1]
        self.assertIsNone(checked())
