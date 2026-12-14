"""Bound the source material and check the reported GUI coverage."""

import io
import json
import re

from logic import CAPTURE_NAME

PLAN_DRAFT = "change-plan.json"
APPROVED_PLAN = "approved-plan.json"
REVIEWER = "release-change-reviewer"
CHUNK_SIZE = 24_000
CHUNK_LINES = 600
LINE_SIZE = 1_200
CHUNK_NAME = re.compile(r"(?:diff|pr)-[0-9]{4,}\.txt")


def bounded_chunks(source_lines):
    lines, ranges, size = [], [], 0
    for source, number, original in source_lines:
        while original:
            if len(original) > LINE_SIZE:
                part = original[: LINE_SIZE - 2] + "↩\n"
                original = original[LINE_SIZE - 2 :]
            else:
                part, original = original, ""
            length = len(part.encode("utf-8"))
            if lines and (len(lines) == CHUNK_LINES or size + length > CHUNK_SIZE):
                yield "".join(lines), ranges
                lines, ranges, size = [], [], 0
            if ranges and ranges[-1]["source"] == source:
                ranges[-1]["last"] = number
            else:
                ranges.append({"source": source, "first": number, "last": number})
            lines.append(part)
            size += length
    if lines:
        yield "".join(lines), ranges


def diff_lines(context):
    source = "changes.diff"
    with (context / "changes.diff").open() as stream:
        for number, line in enumerate(stream, 1):
            if line.startswith("diff --git "):
                source = line.rstrip("\n")
            yield source, number, line


def pr_lines(context):
    prs = json.loads((context / "pull-requests.json").read_text())
    for index, (pr_number, pr) in enumerate(prs.items()):
        source = f"PR #{pr_number}"
        body = (pr.get("body") or "").replace("\r\n", "\n").replace("\r", "\n")
        text = json.dumps({key: value for key, value in pr.items() if key != "body"})
        text += "\n" + body
        if index < len(prs) - 1:
            text += "\n\n"
        for number, line in enumerate(io.StringIO(text), 1):
            yield source, number, line


def source_chunks(context):
    for prefix, lines in (("diff", diff_lines(context)), ("pr", pr_lines(context))):
        for number, (text, ranges) in enumerate(bounded_chunks(lines), 1):
            yield f"{prefix}-{number:04}.txt", text, ranges


def write_chunks(context):
    chunks = context / "chunks"
    chunks.mkdir()
    sources = {}
    for name, chunk, ranges in source_chunks(context):
        (chunks / name).write_text(chunk)
        sources[name] = ranges
    (chunks / "sources.json").write_text(json.dumps(sources))
    (chunks / "index.json").write_text(json.dumps(list(sources)))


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
        or sorted(path.name for path in paths)
        != sorted(["index.json", "sources.json", *index])
    ):
        raise ValueError("Unexpected QA input in source chunk index")
    expected = {}
    for name, text, ranges in source_chunks(chunks.parent):
        path = chunks / name
        if not path.is_file() or path.read_text() != text:
            raise ValueError(f"Unexpected QA input in source chunk {name}")
        expected[name] = ranges
    if expected != json.loads((chunks / "sources.json").read_text()):
        raise ValueError("Unexpected QA input in source chunk provenance")
    if list(expected) != index:
        raise ValueError("Unexpected QA input in source chunk order")


def label(value):
    return isinstance(value, str) and bool(value.strip())


def valid_plan(plan, chunks):
    if not isinstance(plan, dict) or not isinstance(chunks, list):
        return False
    scope = plan.get("change_scope")
    scenarios = plan.get("scenarios")
    if not isinstance(scope, dict) or not isinstance(scenarios, dict) or not scenarios:
        return False
    image_states = {}
    for scenario_id, scenario in scenarios.items():
        if not label(scenario_id) or not isinstance(scenario, dict):
            return False
        images = scenario.get("images")
        if (
            not label(scenario.get("title"))
            or not isinstance(images, list)
            or not images
            or any(
                not isinstance(image, str)
                or not re.fullmatch(CAPTURE_NAME, image)
                or image == "00-smoke"
                for image in images
            )
            or len(images) != len(set(images))
        ):
            return False
        states = scenario.get("capture_states", {})
        if not isinstance(states, dict) or states.keys() - set(images):
            return False
        for image in images:
            state = states.get(image)
            if image in states and not label(state):
                return False
            if image in image_states and (
                state is None or image_states[image] != state
            ):
                return False
            image_states[image] = state
    reviewed = scope.get("reviewed_chunks")
    changes = scope.get("changes")
    internal = scope.get("internal_chunks")
    if (
        not isinstance(reviewed, list)
        or not all(isinstance(chunk, str) for chunk in reviewed)
        or sorted(reviewed) != sorted(chunks)
        or not isinstance(changes, list)
        or not isinstance(internal, dict)
        or any(
            chunk not in chunks or not label(reason)
            for chunk, reason in internal.items()
        )
    ):
        return False
    seen = set()
    accounted = set(internal)
    for change in changes:
        if not isinstance(change, dict) or set(change) != {
            "id",
            "title",
            "chunks",
            "scenarios",
        }:
            return False
        change_id, title = change["id"], change["title"]
        sources, tests = change["chunks"], change["scenarios"]
        if (
            not label(change_id)
            or change_id in seen
            or not label(title)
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
        ):
            return False
        seen.add(change_id)
        accounted.update(sources)
    return accounted == set(chunks)


def checked_coverage(report, plan, chunks, captures):
    """Return True if exercised, False for a documented gap, None if invalid."""
    if not valid_plan(plan, chunks):
        return None
    scope = report.get("change_scope")
    if not isinstance(scope, dict) or not isinstance(scope.get("changes"), list):
        return None
    changes = scope["changes"]
    if any(
        not isinstance(change, dict) or not isinstance(change.get("uncovered", ""), str)
        for change in changes
    ):
        return None
    inventory = [
        {key: value for key, value in change.items() if key != "uncovered"}
        for change in changes
    ]
    if (scope | {"changes": inventory}) != plan["change_scope"]:
        return None
    scenarios = {row["id"]: row for row in report["scenarios"]}
    if (
        len(scenarios) != len(report["scenarios"])
        or scenarios.keys() != plan["scenarios"].keys()
    ):
        return None
    planned_images = {
        image for scenario in plan["scenarios"].values() for image in scenario["images"]
    }
    failure_images = set()
    for scenario_id, scenario in scenarios.items():
        expected = plan["scenarios"][scenario_id]
        if scenario.get("title") != expected["title"]:
            return None
        if "failure_image" in scenario or "unreached_images" in scenario:
            reached = scenario.get("images", [])
            missed = scenario.get("unreached_images")
            failure = scenario.get("failure_image")
            if (
                scenario["status"] != "FAIL"
                or not isinstance(reached, list)
                or not isinstance(missed, list)
                or not missed
                or reached + missed != expected["images"]
                or not captures.issuperset(reached)
                or not isinstance(failure, str)
                or failure not in captures
                or failure in planned_images
                or failure in failure_images
            ):
                return None
            failure_images.add(failure)
            continue
        if scenario["status"] == "NOT_REACHED":
            if scenario.get("images", []) != []:
                return None
            continue
        if scenario.get("images") != expected["images"] or not captures.issuperset(
            expected["images"]
        ):
            return None
    full = all(row["status"] != "NOT_REACHED" for row in scenarios.values())
    for change in changes:
        exercised = bool(change["scenarios"]) and all(
            scenarios[test]["status"] != "NOT_REACHED" for test in change["scenarios"]
        )
        if change.get("uncovered", "").strip():
            full = False
        elif not exercised:
            return None
    return full
