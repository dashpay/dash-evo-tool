"""Resolve release provenance and immutable GUI-review context before Claude runs."""

import json
import os
import re
import shutil
import subprocess
from pathlib import Path

from change_scope import write_chunks


def run(*args):
    return subprocess.check_output(args, text=True, timeout=180).strip()


def tag(value):
    if not re.fullmatch(
        r"v[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?", value
    ):
        raise ValueError("Invalid release tag")
    return value


def select_baseline(candidates, explicit, new_sha):
    for release in candidates:
        name = release["tag_name"]
        if explicit and name != explicit:
            continue
        try:
            name = tag(name)
        except ValueError:
            if explicit:
                raise
            continue
        run("git", "fetch", "origin", f"+refs/tags/{name}:refs/tags/{name}")
        sha = run("git", "rev-parse", f"{name}^{{commit}}")
        try:
            run("git", "merge-base", "--is-ancestor", sha, new_sha)
        except subprocess.CalledProcessError as error:
            if explicit or error.returncode != 1:
                raise
            continue
        return name, sha
    raise ValueError("No older published pre-release ancestor of NEW")


def select_new_release(releases, explicit):
    if explicit:
        return next(r for r in releases if r["tag_name"] == tag(explicit))
    candidates = [
        r
        for r in releases
        if r["prerelease"]
        and not r["draft"]
        and re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+-weekly\.[0-9]{8}", r["tag_name"])
    ]
    if not candidates:
        raise ValueError("No published weekly pre-release available")
    return max(candidates, key=lambda r: r["published_at"])


def main():
    root = Path(os.environ["QA_ROOT"])
    root.mkdir(parents=True, exist_ok=False)
    repo = os.environ["GITHUB_REPOSITORY"]
    releases = json.loads(
        run("gh", "api", f"repos/{repo}/releases", "--paginate", "--slurp")
    )
    releases = [r for page in releases for r in page]
    new_release = select_new_release(releases, os.environ.get("NEW_TAG", ""))
    new = tag(new_release["tag_name"])
    if not new_release["prerelease"]:
        raise ValueError("Release QA requires a pre-release")
    baseline = os.environ.get("BASELINE", "")
    candidates = [
        r
        for r in releases
        if not r["draft"]
        and r["prerelease"]
        and r["tag_name"] != new
        and r["created_at"] < new_release["created_at"]
    ]
    candidates.sort(key=lambda r: r["published_at"], reverse=True)
    run("git", "fetch", "origin", f"+refs/tags/{new}:refs/tags/{new}")
    new_sha = run("git", "rev-parse", f"{new}^{{commit}}")
    baseline, old_sha = select_baseline(candidates, baseline, new_sha)
    staging = Path(os.environ["QA_DOWNLOAD"])
    staging.mkdir(parents=True, exist_ok=True)
    binary = staging / "dash-evo-tool-linux-x86_64.zip"
    if not binary.exists():
        run(
            "gh",
            "release",
            "download",
            new,
            "-R",
            repo,
            "-p",
            binary.name,
            "-D",
            str(staging),
        )
    run(
        "gh",
        "attestation",
        "verify",
        str(binary),
        "-R",
        repo,
        "--signer-workflow",
        repo + "/.github/workflows/release.yml",
        "--source-digest",
        new_sha,
    )
    shutil.copyfile(binary, root / binary.name)
    context = root / "context"
    context.mkdir(exist_ok=True)
    commits = run(
        "git", "log", "--no-merges", "--format=%H %s", f"{old_sha}..{new_sha}"
    )
    (context / "commits.txt").write_text(commits)
    (context / "changes.diff").write_text(
        run("git", "diff", "--no-ext-diff", old_sha, new_sha)
    )
    prs = {}
    for sha in (line.split()[0] for line in commits.splitlines()):
        for pr in json.loads(run("gh", "api", f"repos/{repo}/commits/{sha}/pulls")):
            fields = ("number", "title", "body", "html_url", "merged_at")
            entry = prs.setdefault(pr["number"], {k: pr.get(k) for k in fields})
            entry.setdefault("commits", []).append(sha)
    (context / "pull-requests.json").write_text(json.dumps(prs, indent=2))
    (context / "inputs.json").write_text(
        json.dumps(
            {
                "new_tag": new,
                "new_sha": new_sha,
                "baseline": baseline,
                "baseline_sha": old_sha,
                "repository": repo,
            }
        )
    )
    write_chunks(context)


if __name__ == "__main__":
    main()
