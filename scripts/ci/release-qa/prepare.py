"""Resolve release provenance and immutable GUI-review context before Claude runs."""

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path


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


def verify_source_build(binary, source_sha, repo):
    # Authenticate the manifest before trusting its checkout-to-archive binding.
    manifest = binary.with_name("qa-source.json")
    run(
        "gh",
        "attestation",
        "verify",
        str(manifest),
        "-R",
        repo,
        "--signer-workflow",
        repo + "/.github/workflows/release.yml",
        "--signer-digest",
        os.environ["GITHUB_SHA"],
        "--source-digest",
        os.environ["GITHUB_SHA"],
        "--source-ref",
        os.environ["GITHUB_REF"],
    )
    expected = {
        "source_sha": source_sha,
        "sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "run_id": os.environ["GITHUB_RUN_ID"],
    }
    if json.loads(manifest.read_text()) != expected:
        raise ValueError("QA source manifest mismatch")


def main():
    root = Path(os.environ["QA_ROOT"])
    root.mkdir(parents=True, exist_ok=False)
    repo = os.environ["GITHUB_REPOSITORY"]
    releases = json.loads(
        run("gh", "api", f"repos/{repo}/releases", "--paginate", "--slurp")
    )
    releases = [r for page in releases for r in page]
    new_ref = os.environ.get("NEW_REF", "")
    new_release = (
        {"tag_name": new_ref, "prerelease": True}
        if new_ref
        else select_new_release(releases, os.environ.get("NEW_TAG", ""))
    )
    new = new_ref or tag(new_release["tag_name"])
    if not new_release["prerelease"]:
        raise ValueError("Release QA requires a pre-release")
    baseline = os.environ.get("BASELINE", "").removeprefix("refs/tags/")
    candidates = [
        r
        for r in releases
        if not r["draft"]
        and r["prerelease"]
        and r["tag_name"] != new
        and (new_ref or r["created_at"] < new_release["created_at"])
    ]
    candidates.sort(key=lambda r: r["published_at"], reverse=True)
    if not new_ref:
        run("git", "fetch", "origin", f"+refs/tags/{new}:refs/tags/{new}")
    new_sha = run("git", "rev-parse", f"{new}^{{commit}}")
    old_sha = os.environ.get("BASELINE_SHA", "")
    if not old_sha:
        baseline, old_sha = select_baseline(candidates, baseline, new_sha)
    else:
        # Full history is needed even when the resolved commit exists only in a PR ref.
        run("git", "fetch", "origin", "--", old_sha)
    staging = Path(os.environ["QA_DOWNLOAD"])
    staging.mkdir(parents=True, exist_ok=True)
    binary = staging / "dash-evo-tool-linux-x86_64.zip"
    if new_ref and not binary.exists():
        raise ValueError("Missing dispatched-ref build artifact")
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
    if new_ref:
        verify_source_build(binary, new_sha, repo)
    else:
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
    if os.environ.get("BASELINE_SHA"):
        # OLD is verified in staging; the runtime bundle contains only NEW.
        verify_source_build(staging / "baseline" / binary.name, old_sha, repo)
    new_version = (
        tomllib.loads(run("git", "show", f"{new_sha}:Cargo.toml"))["package"]["version"]
        if new_ref
        else new.removeprefix("v")
    )
    context = root / "context"
    context.mkdir(exist_ok=True)
    commits = run(
        "git", "log", "--no-merges", "--format=%H %s", f"{old_sha}..{new_sha}"
    )
    (context / "commits.txt").write_text(commits)
    (context / "changes.diff").write_text(
        run("git", "diff", "--no-ext-diff", old_sha, new_sha)
    )
    prs = []
    for sha in (line.split()[0] for line in commits.splitlines()):
        prs.extend(json.loads(run("gh", "api", f"repos/{repo}/commits/{sha}/pulls")))
    (context / "pull-requests.json").write_text(
        json.dumps(
            {
                p["number"]: {
                    k: p.get(k)
                    for k in ("number", "title", "body", "html_url", "merged_at")
                }
                for p in prs
            }
        )
    )
    (context / "inputs.json").write_text(
        json.dumps(
            {
                # Tag-only controllers use this field for the det-cli version check.
                "new_tag": new_version if new_ref else new,
                "new_ref": os.environ["GITHUB_REF"] if new_ref else "",
                "new_version": new_version,
                "new_sha": new_sha,
                "baseline": baseline,
                "baseline_sha": old_sha,
                "repository": repo,
            }
        )
    )


def resolve_builds():
    baseline = os.environ.get("BASELINE", "")
    if not baseline:
        return
    error = "Baseline must be a repository branch or release tag; PR refs and raw SHAs are not allowed"
    if re.fullmatch(r"[0-9a-fA-F]{40}", baseline) or (
        baseline.startswith("refs/")
        and not baseline.startswith(("refs/heads/", "refs/tags/"))
    ):
        raise ValueError(error)
    # Existing tags retain release validation and the ancestor requirement.
    tag_ref = baseline.removeprefix("refs/tags/")
    if tag_ref in run("git", "tag", "--list").splitlines():
        return
    if baseline.startswith("refs/tags/"):
        raise ValueError(error)
    branch_ref = "refs/heads/" + baseline.removeprefix("refs/heads/")
    try:
        run("git", "fetch", "origin", "--", branch_ref)
    except subprocess.CalledProcessError as exc:
        raise ValueError(error) from exc
    sha = run("git", "rev-parse", "--verify", "FETCH_HEAD^{commit}")
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise ValueError("Invalid baseline commit")
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        output.write(f"baseline_sha={sha}\n")


if __name__ == "__main__":
    if sys.argv[1:] == ["resolve"]:
        resolve_builds()
    else:
        main()
