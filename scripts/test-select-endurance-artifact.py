#!/usr/bin/env python3
"""Exact artifact selection counterexamples. No network or credentials."""
import copy
from pathlib import Path
import runpy
import unittest

SELECT = runpy.run_path(str(Path(__file__).with_name("select-endurance-artifact.py")))["select"]
SOURCE = "a" * 40
RUN = "123"
DIGEST = "sha256:" + "9" * 64


def candidate():
    return {
        "total_count": 1,
        "artifacts": [
            {
                "name": "burncloud-node-linux-x86_64",
                "expired": False,
                "workflow_run": {
                    "id": 123,
                    "head_sha": SOURCE,
                    "head_branch": "main",
                    "repository_id": 10,
                    "head_repository_id": 10,
                },
                "id": 456,
                "digest": DIGEST,
            }
        ],
    }


class ExactCandidate(unittest.TestCase):
    def test_only_exact_candidate(self):
        self.assertEqual(SELECT(candidate(), RUN, SOURCE), (456, DIGEST))

    def test_reject_duplicate(self):
        c = candidate()
        c["total_count"] = 2
        c["artifacts"].append(copy.deepcopy(c["artifacts"][0]))
        with self.assertRaises(ValueError):
            SELECT(c, RUN, SOURCE)

    def test_reject_wrong_source_run(self):
        c = candidate()
        c["artifacts"][0]["workflow_run"]["id"] = 124
        with self.assertRaises(ValueError):
            SELECT(c, RUN, SOURCE)

    def test_reject_wrong_head_sha(self):
        c = candidate()
        c["artifacts"][0]["workflow_run"]["head_sha"] = "b" * 40
        with self.assertRaises(ValueError):
            SELECT(c, RUN, SOURCE)

    def test_reject_fork(self):
        c = candidate()
        c["artifacts"][0]["workflow_run"]["head_repository_id"] = 11
        with self.assertRaises(ValueError):
            SELECT(c, RUN, SOURCE)

    def test_reject_nonmain_branch(self):
        c = candidate()
        c["artifacts"][0]["workflow_run"]["head_branch"] = "feature"
        with self.assertRaises(ValueError):
            SELECT(c, RUN, SOURCE)

    def test_reject_expired(self):
        c = candidate()
        c["artifacts"][0]["expired"] = True
        with self.assertRaises(ValueError):
            SELECT(c, RUN, SOURCE)

    def test_reject_wrong_name(self):
        c = candidate()
        c["artifacts"][0]["name"] = "different"
        with self.assertRaises(ValueError):
            SELECT(c, RUN, SOURCE)

    def test_reject_invalid_digest(self):
        c = candidate()
        c["artifacts"][0]["digest"] = "sha256:bad"
        with self.assertRaises(ValueError):
            SELECT(c, RUN, SOURCE)

    def test_reject_missing_id(self):
        c = candidate()
        del c["artifacts"][0]["id"]
        with self.assertRaises(ValueError):
            SELECT(c, RUN, SOURCE)


if __name__ == "__main__":
    unittest.main(verbosity=2)
