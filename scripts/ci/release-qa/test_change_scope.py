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
                self.assertTrue(all(len(chunk) <= CHUNK_SIZE for chunk in chunks))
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
            "scenarios": [{"id": "GUI-1", "status": "PASS"}],
        }
        self.assertIs(checked_coverage(report, chunks), True)
        report["scenarios"][0]["status"] = "NOTE"
        self.assertIs(checked_coverage(report, chunks), True)
        change["chunks"] = chunks[:1]
        self.assertIsNone(checked_coverage(report, chunks))
        report["change_scope"]["internal_chunks"] = {chunks[1]: "Internal work"}
        self.assertIs(checked_coverage(report, chunks), True)
        report["scenarios"][0]["status"] = "NOT_REACHED"
        self.assertIsNone(checked_coverage(report, chunks))
        change["uncovered"] = "Network connection unavailable"
        self.assertIs(checked_coverage(report, chunks), False)
        report["change_scope"]["reviewed_chunks"] = chunks[:1]
        self.assertIsNone(checked_coverage(report, chunks))
