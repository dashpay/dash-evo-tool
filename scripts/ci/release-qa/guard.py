#!/usr/bin/python3
"""Claude PreToolUse boundary: files in public inputs/output; one GUI helper."""

import json
import os
import shlex
import sys
from pathlib import Path

from insight import query_path
from change_scope import APPROVED_PLAN, CHUNK_NAME, REVIEWER


def allowed(payload, root, checkout):
    tool, args = payload.get("tool_name"), payload.get("tool_input", {})
    if payload.get("agent_id"):
        if payload.get("agent_type") != REVIEWER or tool != "Read":
            return False
        path = Path(args.get("file_path", "")).resolve()
        return path in (root / "context/inputs.json", root / "context/commits.txt") or (
            path.parent == root / "context/chunks"
            and CHUNK_NAME.fullmatch(path.name) is not None
            and args.get("offset") in (None, 1)
            and args.get("limit") is None
        )
    if tool == "Agent":
        return args.get("subagent_type") == REVIEWER and not any(
            args.get(key) for key in ("isolation", "run_in_background", "resume")
        )
    if tool == "Bash":
        command = args.get("command", "")
        words = shlex.split(command)
        if len(words) > 1 and words[1] == "insight":
            if len(words) != 4:
                return False
            try:
                query_path(words[2], words[3])
            except (ValueError, TypeError):
                return False
        return (
            not args.get("run_in_background")
            and bool(words)
            and words[0] == "/usr/local/bin/qa-ui"
            and not any(c in command for c in "\n\r;|&><`$()")
        )
    if tool not in ("Read", "Write", "Edit"):
        return False
    path = Path(args.get("file_path", "")).resolve()
    if tool == "Read":
        return any(
            path.is_relative_to(p)
            for p in (root / "report", root / "context", checkout)
        ) and not any(
            p.startswith(".env") or p in (".git", ".claude.json") for p in path.parts
        )
    return (
        path.is_relative_to(root / "report")
        and path.name
        not in ("result.json", "wallet-status.json", "00-smoke.png", APPROVED_PLAN)
        and not path.name.startswith("app-")
        and path.suffix in (".md", ".json")
    )


def record_review(payload, root):
    path = Path(payload["tool_input"]["file_path"]).resolve()
    if path.parent != root / "context/chunks":
        return
    response = payload.get("tool_response")
    if not isinstance(response, dict) or response.get("type") != "text":
        return
    file = response.get("file")
    if (
        isinstance(file, dict)
        and file.get("filePath") == str(path)
        and not file.get("truncatedByTokenCap")
        and file.get("startLine") == 1
        and file.get("numLines") == file.get("totalLines")
        and file.get("content") == path.read_text()
    ):
        (root / "reviewed-chunks" / path.name).touch()


if __name__ == "__main__":
    try:
        payload = json.load(sys.stdin)
        root = Path(os.environ["QA_ROOT"]).resolve()
        ok = allowed(payload, root, Path(os.environ["QA_SOURCE"]).resolve())
        if payload.get("hook_event_name") == "PostToolUse":
            if ok and payload.get("agent_id") and payload.get("agent_type") == REVIEWER:
                record_review(payload, root)
            sys.exit(0)
    except Exception:
        ok = False
    print(
        json.dumps(
            {
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow" if ok else "deny",
                    "permissionDecisionReason": "Release QA allows public files and the fixed GUI driver only.",
                }
            }
        )
    )
