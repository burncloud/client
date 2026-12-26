import json,subprocess,tempfile,unittest
from pathlib import Path
import wan_candidate as c

class RequestTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup);self.root=Path(self.tmp.name)
        self.git("init");self.git("config","user.name","local test");self.git("config","user.email","test@example.invalid")
        (self.root/"README").write_text("base");self.commit("base")
    def git(self,*a):return subprocess.check_output(["git","-C",str(self.root),*a],text=True,stderr=subprocess.DEVNULL).strip()
    def commit(self,msg):self.git("add","-A");self.git("commit","-m",msg);return self.git("rev-parse","HEAD")
    def marker(self,request_id="wan-smoke-once",mode="relay"):
        p=self.root/c.MARKER;p.parent.mkdir(exist_ok=True);p.write_text(json.dumps({"schema":1,"request_id":request_id,"scope":"synthetic-three-host-ci","mode":mode}));return self.commit("request")
    def test_one_time_and_reused_id(self):
        sha=self.marker();self.assertEqual(c.authorize_request(sha,self.root)["mode"],"relay")
        (self.root/"README").write_text("unrelated");sha=self.commit("unrelated");self.assertIsNone(c.authorize_request(sha,self.root))
        (self.root/c.MARKER).unlink();sha=self.commit("delete")
        with self.assertRaises(ValueError):c.authorize_request(sha,self.root)
        sha=self.marker();self.assertIsNone(c.authorize_request(sha,self.root))
        sha=self.marker("wan-smoke-new","direct");self.assertEqual(c.authorize_request(sha,self.root)["mode"],"direct")
    def test_invalid_mode_and_wrong_checkout(self):
        sha=self.marker(mode="unrestricted")
        with self.assertRaises(ValueError):c.authorize_request(sha,self.root)
        with self.assertRaises(ValueError):c.authorize_request("0"*40,self.root)
    def test_same_id_mode_change_does_not_repeat(self):
        sha=self.marker();self.assertTrue(c.authorize_request(sha,self.root))
        sha=self.marker(mode="direct");self.assertIsNone(c.authorize_request(sha,self.root))

    def test_normal_merge_and_symlink_rejected(self):
        self.git("branch","baseline")
        self.git("checkout","-b","candidate")
        self.marker("wan-merge-once","relay")
        self.git("checkout","baseline")
        self.git("merge","--no-ff","candidate","-m","normal merge")
        sha=self.git("rev-parse","HEAD");self.assertEqual(c.authorize_request(sha,self.root)["request_id"],"wan-merge-once")
        p=self.root/c.MARKER; p.unlink(); p.symlink_to(self.root/"README")
        sha=self.commit("symlink marker")
        with self.assertRaises(ValueError):c.authorize_request(sha,self.root)

if __name__=="__main__":unittest.main(verbosity=2)
