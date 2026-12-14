#!/usr/bin/python3
"""Narrow GUI command surface; fixed read-only Insight queries, no arbitrary execution."""

import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import insight
from change_scope import APPROVED_PLAN, PLAN_DRAFT, valid_plan
from logic import CAPTURE_NAME, has_secret

ROOT = Path(os.environ["QA_ROOT"])
OUT = ROOT / "report"


def run(*args):
    subprocess.run(args, check=True, timeout=60)


def name(value):
    if not re.fullmatch(CAPTURE_NAME, value):
        raise ValueError("Expected a capture name, without an extension")
    return value


def tree():
    import pyatspi

    lines = []

    def walk(node, depth=0):
        if depth > 30:
            return
        rect = ""
        try:
            rect = str(node.queryComponent().getExtents(pyatspi.DESKTOP_COORDS))
        except NotImplementedError:
            pass
        lines.append("  " * depth + f"{node.getRoleName()}: {node.name} {rect}")
        for child in node:
            if child is not None:
                walk(child, depth + 1)

    for app in pyatspi.Registry.getDesktop(0):
        if app.name == "dash-evo-tool":
            walk(app)
    text = "\n".join(lines)
    if has_secret(text):
        raise ValueError("Accessibility output withheld: suspected credential text")
    print(text)


def approve_plan():
    plan = json.loads((OUT / PLAN_DRAFT).read_text())
    chunks = json.loads((ROOT / "context/chunks/index.json").read_text())
    if not valid_plan(plan, chunks):
        raise ValueError(
            "The change plan must account for every chunk and pin named scenario captures"
        )
    observed = sorted(path.name for path in (ROOT / "reviewed-chunks").glob("*.txt"))
    if observed != sorted(chunks):
        raise ValueError(
            "The change plan requires a delegated full read of every chunk"
        )
    with tempfile.TemporaryDirectory(dir=ROOT) as temp:
        approved = Path(temp) / APPROVED_PLAN
        approved.write_text(json.dumps(plan, indent=2))
        os.link(approved, ROOT / APPROVED_PLAN)
    print("Approved the release QA change plan")


def main():
    command, *args = sys.argv[1:]
    if command == "insight":
        if len(args) != 2:
            raise ValueError("Expected insight addr ADDRESS or insight tx TXID")
        print(json.dumps(insight.query(*args)))
        return
    if command == "approve-plan" and not args:
        approve_plan()
        return
    if command == "tree" and not args:
        tree()
        return
    if not (ROOT / APPROVED_PLAN).is_file():
        raise ValueError("Approve the change plan before running GUI tests")
    if command == "click" and len(args) == 2:
        x, y = map(int, args)
        if not (0 <= x < 1280 and 0 <= y < 800):
            raise ValueError("Coordinates outside the QA display")
        run(
            "xdotool",
            "windowactivate",
            "--sync",
            (ROOT / "window").read_text().strip(),
            "mousemove",
            str(x),
            str(y),
            "click",
            "1",
        )
    elif (
        command == "key"
        and len(args) == 1
        and args[0]
        in (
            "Tab",
            "shift+Tab",
            "Return",
            "Escape",
            "space",
            "ctrl+a",
            "BackSpace",
            "Delete",
            "Home",
            "End",
            "Left",
            "Right",
            "Up",
            "Down",
            "Page_Up",
            "Page_Down",
        )
    ):
        run(
            "xdotool",
            "windowactivate",
            "--sync",
            (ROOT / "window").read_text().strip(),
            "key",
            "--clearmodifiers",
            args[0],
        )
    elif command == "type" and len(args) == 1 and len(args[0]) <= 256:
        run(
            "xdotool",
            "windowactivate",
            "--sync",
            (ROOT / "window").read_text().strip(),
            "type",
            "--clearmodifiers",
            "--",
            args[0],
        )
    elif command == "scroll" and args in (["up"], ["down"]):
        run("xdotool", "click", "4" if args[0] == "up" else "5")
    elif command == "wait" and len(args) == 1 and 0 <= int(args[0]) <= 30:
        time.sleep(int(args[0]))
    elif command == "capture" and len(args) == 1:
        if args[0] == "00-smoke":
            raise ValueError("The smoke screenshot is reserved")
        path = OUT / "new" / (name(args[0]) + ".png")
        with tempfile.TemporaryDirectory(dir=ROOT) as temp:
            capture = Path(temp) / "capture.png"
            run("scrot", str(capture))
            # Link publishes the completed image and refuses to replace an earlier state.
            os.link(capture, path)
        print(path)
    elif command == "gallery" and not args:
        spec = json.loads((OUT / "spec.json").read_text())
        for item in spec:
            name(item)
        meta = json.loads((OUT / "meta.json").read_text())
        for item in meta["images"]:
            name(item["name"])
        scripts = Path("/opt/release-qa/visual")
        run(
            "/usr/bin/python3",
            str(scripts / "render.py"),
            str(OUT / "spec.json"),
            "--new-dir",
            str(OUT / "new"),
            "--out-dir",
            str(OUT / "annotated"),
            "--full-refresh",
        )
        run(
            "/usr/bin/python3",
            str(scripts / "gallery.py"),
            "--root",
            str(OUT),
            "--meta",
            str(OUT / "meta.json"),
            "--title",
            "Release GUI review (NEW only)",
        )
    else:
        raise ValueError("Unsupported GUI command")


if __name__ == "__main__":
    main()
