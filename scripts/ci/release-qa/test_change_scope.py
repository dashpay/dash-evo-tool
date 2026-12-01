"""Release coverage uses all source chunks and actual GUI scenarios."""

import json
import tempfile
import unittest
from pathlib import Path

from change_scope import CHUNK_SIZE, checked_coverage, write_chunks


class ChangeScopeTests(unittest.TestCase):
    def test_chunks_preserve_large_and_split_source_text(self):
        sources = {
            "changes.diff": "é\n" * CHUNK_SIZE,
            "pull-requests.json": "x" * (CHUNK_SIZE + 1),
        }
        with tempfile.TemporaryDirectory() as temp:
            context = Path(temp)
            for name, value in sources.items():
                (context / name).write_text(value)
            write_chunks(context)
            index = json.loads((context / "chunks/index.json").read_text())
            for name, prefix in (
                ("changes.diff", "diff-"),
                ("pull-requests.json", "pr-"),
            ):
                chunks = [
                    (context / "chunks" / part).read_text()
                    for part in index
                    if part.startswith(prefix)
                ]
                self.assertGreater(len(chunks), 1)
                self.assertTrue(all(len(chunk) <= CHUNK_SIZE for chunk in chunks))
                self.assertEqual("".join(chunks), sources[name])

    def test_coverage_requires_real_scenario_and_reviewed_sources(self):
        chunks = ["diff-0001.txt", "pr-0001.txt"]
        change = {
            "id": "C1",
            "title": "Changed screen",
            "chunks": chunks,
            "scenarios": ["GUI-1"],
        }
        report = {
            "change_scope": {"reviewed_chunks": chunks, "changes": [change]},
            "scenarios": [{"id": "GUI-1", "status": "PASS"}],
        }
        self.assertIs(checked_coverage(report, chunks), True)
        report["scenarios"][0]["status"] = "NOT_REACHED"
        self.assertIsNone(checked_coverage(report, chunks))
        change["uncovered"] = "Network connection unavailable"
        self.assertIs(checked_coverage(report, chunks), False)
        report["change_scope"]["reviewed_chunks"] = chunks[:1]
        self.assertIsNone(checked_coverage(report, chunks))
