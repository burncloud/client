#!/usr/bin/env python3
"""Fail-closed selection of one exact same-run, nonexpired CPU artifact."""
import argparse
import json
from pathlib import Path
import re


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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--metadata", type=Path, required=True)
    parser.add_argument("--source-run", required=True)
    parser.add_argument("--source-sha", required=True)
    args = parser.parse_args()
    artifact_id, digest = select(json.loads(args.metadata.read_text()), args.source_run, args.source_sha)
    print(f"artifact_id={artifact_id}\nartifact_digest={digest}")


if __name__ == "__main__":
    main()
