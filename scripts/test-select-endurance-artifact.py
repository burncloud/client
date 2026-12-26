#!/usr/bin/env python3
"""Exact artifact selection counterexamples. No network or credentials."""
import copy
from pathlib import Path
import runpy
import unittest
import subprocess
import tempfile
import json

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


class ExactWorkflowRun(unittest.TestCase):
    def test_exact_rust_main_and_reject_untrusted_alternatives(self):
        verify = runpy.run_path(str(Path(__file__).with_name("select-endurance-artifact.py")))["verify_run"]
        repo = "burncloud/node"
        identity = {"full_name": repo, "id": 10}
        original = {"id": 123, "name": "Rust", "path": ".github/workflows/check.yml",
                    "event": "push", "status": "completed", "conclusion": "success",
                    "head_branch": "main", "head_sha": SOURCE,
                    "repository": identity.copy(), "head_repository": identity.copy()}
        verify(original, RUN, SOURCE, repo)
        wrong = {"id": 124, "name": "unrelated", "path": ".github/workflows/other.yml",
                 "event": "pull_request", "status": "in_progress", "conclusion": "failure",
                 "head_branch": "dev", "head_sha": "b"*40,
                 "repository": {"full_name": "other/node", "id": 10},
                 "head_repository": {"full_name": repo, "id": 11}}
        for key, value in wrong.items():
            with self.subTest(key=key), self.assertRaises(ValueError):
                verify(dict(original, **{key: value}), RUN, SOURCE, repo)
        with self.assertRaises(ValueError):
            verify(original, "1/../../", SOURCE, repo)


class OneTimeRequest(unittest.TestCase):
    def setUp(self):
        self.temp=tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root=Path(self.temp.name)
        self.git("init","-q","-b","main")
        self.git("config","user.name","Test")
        self.git("config","user.email","test@example.invalid")
        self.file=self.root/"ci/extended-endurance-request.json"
        self.file.parent.mkdir()
        self.commit("baseline")
        self.request=runpy.run_path(str(Path(__file__).with_name("select-endurance-artifact.py")))["auto_requested"]

    def git(self,*args):
        return subprocess.check_output(["git",*args],cwd=self.root,text=True,stderr=subprocess.DEVNULL).strip()

    def commit(self,msg):
        self.git("add","-A")
        self.git("commit","-q","--allow-empty","-m",msg)
        return self.git("rev-parse","HEAD")

    def write(self,request_id="first-request",**kw):
        data={"schema":1,"duration_seconds":14400,"request_id":request_id}
        data.update(kw)
        self.file.write_text(json.dumps(data)+"\n")

    def test_new_request_once_then_rotation(self):
        self.assertFalse(self.request(self.commit("unrelated"),self.root))
        self.write()
        first=self.commit("request")
        self.assertTrue(self.request(first,self.root))
        self.assertFalse(self.request(self.commit("no change"),self.root))
        self.file.write_text(self.file.read_text()+"\n")
        self.assertFalse(self.request(self.commit("whitespace not a new ID"),self.root))
        self.write("second-request")
        self.assertTrue(self.request(self.commit("rotation"),self.root))
        self.write("first-request")
        self.assertFalse(self.request(self.commit("reused historical ID"),self.root))
        with self.assertRaises(ValueError):self.request(first,self.root)

    def test_merge_first_parent(self):
        self.git("checkout","-q","-b","candidate")
        self.write()
        self.commit("new request on branch")
        self.git("checkout","-q","main")
        self.commit("other main")
        self.git("merge","--no-ff","candidate","-m","merge request")
        self.assertTrue(self.request(self.git("rev-parse","HEAD"),self.root))
        self.assertFalse(self.request(self.commit("unchanged later"),self.root))

    def test_delete_or_malformed_fails_closed(self):
        self.write()
        self.commit("request")
        self.file.unlink()
        with self.assertRaises(ValueError):self.request(self.commit("delete"),self.root)
        self.write(duration_seconds=3600)
        with self.assertRaises(ValueError):self.request(self.commit("not exact four hours"),self.root)

    def test_symlink_not_authorized(self):
        target=self.root/"target.json"
        target.write_text('{"schema":1,"duration_seconds":14400,"request_id":"first-request"}')
        self.file.symlink_to(target)
        with self.assertRaises(ValueError):self.request(self.commit("symlink"),self.root)


if __name__ == "__main__":
    unittest.main(verbosity=2)
