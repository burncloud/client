#!/usr/bin/env python3
"""Fail-closed selection of one exact same-run, nonexpired CPU artifact."""
import argparse
import json
from pathlib import Path
import re
import subprocess


def select(data, run, source):
    if (not run.isdecimal() or int(run) <= 0 or not re.fullmatch(r"[0-9a-f]{40}", source)
            or type(data.get("total_count")) is not int):
        raise ValueError("invalid source run or artifact listing")
    assets = data.get("artifacts")
    if data["total_count"] != 1 or not isinstance(assets, list) or len(assets) != 1:
        raise ValueError("expected exactly one candidate artifact")
    asset = assets[0]
    if asset.get("name") != "burncloud-node-linux-x86_64" or asset.get("expired") is not False:
        raise ValueError("wrong or expired candidate artifact")
    identity = asset.get("workflow_run")
    if (not isinstance(identity, dict) or str(identity.get("id")) != run
            or identity.get("head_sha") != source or identity.get("head_branch") != "main"
            or type(identity.get("repository_id")) is not int or identity["repository_id"] <= 0
            or identity.get("head_repository_id") != identity["repository_id"]):
        raise ValueError("candidate belongs to another workflow run")
    artifact_id = asset.get("id")
    digest = asset.get("digest")
    if type(artifact_id) is not int or artifact_id <= 0 or not isinstance(digest, str):
        raise ValueError("missing exact artifact ID or digest")
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError("invalid original artifact SHA-256")
    return artifact_id, digest



def verify_run(data, run, source, repository):
    """Require the requested successful Rust push for the exact main checkout."""
    if (not run.isdecimal() or int(run) <= 0
            or not re.fullmatch(r"[0-9a-f]{40}", source)
            or not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository)):
        raise ValueError("invalid workflow identity")
    if (not isinstance(data, dict) or type(data.get("id")) is not int
            or str(data["id"]) != run or data.get("name") != "Rust"
            or data.get("path") != ".github/workflows/check.yml"
            or data.get("event") != "push" or data.get("status") != "completed"
            or data.get("conclusion") != "success" or data.get("head_branch") != "main"
            or data.get("head_sha") != source):
        raise ValueError("not the required successful Rust main push")
    for key in ("repository", "head_repository"):
        obj = data.get(key)
        if (not isinstance(obj, dict) or obj.get("full_name") != repository
                or type(obj.get("id")) is not int or obj["id"] <= 0):
            raise ValueError("wrong workflow repository")
    if data["repository"]["id"] != data["head_repository"]["id"]:
        raise ValueError("fork workflow run")


REQUEST_PATH = "ci/extended-endurance-request.json"


def auto_requested(source, cwd=None):
    """Only a new valid request ID on the exact checked-out main source enables the soak.

    The workflow separately checks same-repository successful main Rust push and first
    attempt. Compare the first parent so normal merge commits do not re-trigger.
    """
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=cwd, text=True,
                                       stderr=subprocess.DEVNULL, timeout=15).strip()

    if not re.fullmatch(r"[0-9a-f]{40}", source) or git("rev-parse", "HEAD") != source:
        raise ValueError("wrong exact checkout for endurance request")
    if git("rev-parse", "--is-shallow-repository") != "false":
        raise ValueError("complete main history required to rule out reused request IDs")
    parent = git("rev-parse", "--verify", "HEAD^")
    if git("diff", "--name-only", "--no-renames", parent, source, "--", REQUEST_PATH) != REQUEST_PATH:
        return False

    def read(commit, required):
        entry = git("ls-tree", commit, "--", REQUEST_PATH)
        if not entry and not required:
            return None
        if not re.fullmatch(r"100644 blob [0-9a-f]{40}\t"+re.escape(REQUEST_PATH), entry):
            raise ValueError("new endurance request must be a regular tracked JSON file")
        raw = git("show", commit+":"+REQUEST_PATH)
        if len(raw) > 1024:
            raise ValueError("oversized endurance request")
        data = json.loads(raw)
        if (not isinstance(data, dict) or set(data) != {"schema", "duration_seconds", "request_id"}
                or type(data.get("schema")) is not int or data["schema"] != 1
                or type(data.get("duration_seconds")) is not int or data["duration_seconds"] != 14400
                or not isinstance(data.get("request_id"), str)
                or not re.fullmatch(r"[a-z0-9][a-z0-9.-]{7,63}", data["request_id"])):
            raise ValueError("invalid four-hour endurance request")
        return data["request_id"]

    current = read(source, True)
    if current == read(parent, False):
        return False
    # Never run an old ID again after a later deletion or reversion.
    for prior in git("log", "--first-parent", "--format=%H", parent, "--", REQUEST_PATH).splitlines():
        if read(prior, False) == current:
            return False
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--metadata", type=Path, required=True)
    parser.add_argument("--source-run", required=True)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--run-metadata", type=Path)
    parser.add_argument("--repository")
    args = parser.parse_args()
    if (args.run_metadata is None) != (args.repository is None):
        parser.error("--run-metadata and --repository must be supplied together")
    if args.run_metadata is not None:
        verify_run(json.loads(args.run_metadata.read_text()), args.source_run,
                   args.source_sha, args.repository)
    artifact_id, digest = select(json.loads(args.metadata.read_text()), args.source_run, args.source_sha)
    print(f"artifact_id={artifact_id}\nartifact_digest={digest}")


if __name__ == "__main__":
    main()
