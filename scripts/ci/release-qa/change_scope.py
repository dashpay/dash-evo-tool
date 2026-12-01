"""Bound the source material and check the reported GUI coverage."""

import json

REVIEWER = "release-change-reviewer"
CHUNK_SIZE = 12_000


def write_chunks(context):
    chunks = context / "chunks"
    chunks.mkdir()
    index = []
    for source, prefix in (("changes.diff", "diff"), ("pull-requests.json", "pr")):
        text = (context / source).read_text()
        for number, start in enumerate(range(0, len(text), CHUNK_SIZE), 1):
            name = f"{prefix}-{number:04}.txt"
            (chunks / name).write_text(text[start : start + CHUNK_SIZE])
            index.append(name)
    (chunks / "index.json").write_text(json.dumps(index))


def checked_coverage(report, chunks):
    """Return True if exercised, False for a documented gap, None if invalid."""
    if not isinstance(chunks, list):
        return None
    scope = report.get("change_scope", {})
    if not isinstance(scope, dict):
        return None
    reviewed = scope.get("reviewed_chunks")
    coverage = scope.get("changes")
    if (
        not isinstance(reviewed, list)
        or not all(isinstance(chunk, str) for chunk in reviewed)
        or not isinstance(coverage, list)
    ):
        return None
    if sorted(reviewed) != sorted(chunks):
        return None
    scenarios = {row["id"]: row["status"] for row in report["scenarios"]}
    if len(scenarios) != len(report["scenarios"]):
        return None
    full = True
    seen = set()
    for change in coverage:
        if not isinstance(change, dict):
            return None
        change_id, title = change.get("id"), change.get("title")
        sources = change.get("chunks")
        tests = change.get("scenarios")
        uncovered = change.get("uncovered", "")
        if (
            not isinstance(change_id, str)
            or not change_id.strip()
            or change_id in seen
            or not isinstance(title, str)
            or not title.strip()
            or not isinstance(sources, list)
            or not sources
            or any(source not in chunks for source in sources)
            or not isinstance(tests, list)
            or any(not isinstance(test, str) or test not in scenarios for test in tests)
            or not isinstance(uncovered, str)
        ):
            return None
        seen.add(change_id)
        if uncovered.strip():
            full = False
        elif not any(scenarios[test] in ("PASS", "FAIL") for test in tests):
            return None
    return full
