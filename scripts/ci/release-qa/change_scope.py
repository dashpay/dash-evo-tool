"""Bound the source material and check the reported GUI coverage."""

import json
import re

REVIEWER = "release-change-reviewer"
CHUNK_SIZE = 24_000
CHUNK_LINES = 600
LINE_SIZE = 1_200
CHUNK_NAME = re.compile(r"(?:diff|pr)-[0-9]{4,}\.txt")


def read_safe_lines(text):
    for line in text.splitlines(keepends=True):
        while len(line) > LINE_SIZE:
            # Keep long lines readable without discarding any source text.
            end = LINE_SIZE - 2
            yield line[:end] + "↩\n"
            line = line[end:]
        yield line


def split_text(text):
    lines, size = [], 0
    for line in read_safe_lines(text):
        if lines and (len(lines) == CHUNK_LINES or size + len(line) > CHUNK_SIZE):
            yield "".join(lines)
            lines, size = [], 0
        lines.append(line)
        size += len(line)
    if lines:
        yield "".join(lines)


def write_chunks(context):
    chunks = context / "chunks"
    chunks.mkdir()
    index = []
    prs = json.loads((context / "pull-requests.json").read_text())
    pr_text = "\n\n".join(
        json.dumps({key: value for key, value in pr.items() if key != "body"})
        + "\n"
        + (pr.get("body") or "")
        for pr in prs.values()
    )
    for prefix, text in (
        ("diff", (context / "changes.diff").read_text()),
        ("pr", pr_text),
    ):
        for number, chunk in enumerate(split_text(text), 1):
            name = f"{prefix}-{number:04}.txt"
            (chunks / name).write_text(chunk)
            index.append(name)
    (chunks / "index.json").write_text(json.dumps(index))


def validate_chunks(chunks):
    if chunks.is_symlink() or not chunks.is_dir():
        raise ValueError("Unexpected QA input: missing or unsafe source chunks")
    paths = list(chunks.iterdir())
    if any(path.is_symlink() or not path.is_file() for path in paths):
        raise ValueError("Unexpected QA input in source chunks")
    index = json.loads((chunks / "index.json").read_text())
    if (
        not isinstance(index, list)
        or any(
            not isinstance(name, str) or not CHUNK_NAME.fullmatch(name)
            for name in index
        )
        or sorted(path.name for path in paths) != sorted(["index.json", *index])
    ):
        raise ValueError("Unexpected QA input in source chunk index")


def checked_coverage(report, chunks):
    """Return True if exercised, False for a documented gap, None if invalid."""
    if not isinstance(chunks, list):
        return None
    scope = report.get("change_scope", {})
    if not isinstance(scope, dict):
        return None
    reviewed = scope.get("reviewed_chunks")
    coverage = scope.get("changes")
    internal = scope.get("internal_chunks")
    if (
        not isinstance(reviewed, list)
        or not all(isinstance(chunk, str) for chunk in reviewed)
        or not isinstance(coverage, list)
        or not isinstance(internal, dict)
        or any(
            chunk not in chunks or not isinstance(reason, str) or not reason.strip()
            for chunk, reason in internal.items()
        )
    ):
        return None
    if sorted(reviewed) != sorted(chunks):
        return None
    scenarios = {row["id"]: row["status"] for row in report["scenarios"]}
    if len(scenarios) != len(report["scenarios"]):
        return None
    full = True
    seen = set()
    accounted = set(internal)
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
            or any(
                not isinstance(source, str)
                or source not in chunks
                or source in internal
                for source in sources
            )
            or not isinstance(tests, list)
            or any(not isinstance(test, str) or test not in scenarios for test in tests)
            or not isinstance(uncovered, str)
        ):
            return None
        seen.add(change_id)
        accounted.update(sources)
        if uncovered.strip():
            full = False
        elif not any(scenarios[test] in ("PASS", "NOTE", "FAIL") for test in tests):
            return None
    return full if accounted == set(chunks) else None
