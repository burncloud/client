import hashlib,json,stat,tempfile,unittest,zipfile
from pathlib import Path
import wan_artifact as a
import wan_ticket as w

class RendezvousTests(unittest.TestCase):
    def setUp(self):
        self.ctx={"repo":"burncloud/node","repository_id":1509643078,"run":123,"attempt":2,"candidate_source":"a"*40,"candidate_run":456,"candidate_artifact":789,
                  "candidate_zip_sha256":"b"*64,"candidate_archive_sha256":"c"*64,"binary_sha256":"d"*64,"weight_sha256":"e"*64,"weight_size":45949216,"mode":"relay"}
        self.record={"id":777,"name":"wan-ticket-1-attempt-2","expired":False,"size_in_bytes":1500,"digest":"sha256:"+"f"*64,
                     "workflow_run":{"id":123,"repository_id":1509643078,"head_repository_id":1509643078,"head_branch":"main","head_sha":"a"*40}}
    def meta(self,*r):return {"total_count":len(r),"artifacts":list(r)}
    def test_exact_attempt_and_run(self):
        self.assertEqual(a.select_small(self.meta(self.record),self.ctx,"ticket",1)["id"],777)
        self.assertIsNone(a.select_small(self.meta({**self.record,"name":"wan-ticket-1-attempt-1"}),self.ctx,"ticket",1))
        self.assertIsNone(a.select_small(self.meta(self.record),self.ctx,"ticket",2))
        with self.assertRaises(ValueError):a.select_small(self.meta(self.record,self.record),self.ctx,"ticket",1)
    def test_fork_wrong_head_wrong_run_and_oversize(self):
        for field,value in (("id",999),("head_repository_id",3),("repository_id",3),("head_sha","e"*40),("head_branch","feature")):
            r={**self.record,"workflow_run":{**self.record["workflow_run"],field:value}}
            with self.subTest(field=field),self.assertRaises(ValueError):a.select_small(self.meta(r),self.ctx,"ticket",1)
        for k,value in (("size_in_bytes",a.MAX_SMALL+1),("expired",True),("digest","md5:bad")):
            with self.subTest(k=k),self.assertRaises(ValueError):a.select_small(self.meta({**self.record,k:value}),self.ctx,"ticket",1)
    def test_pending_not_completion(self):
        self.assertIsNone(a.select_small(self.meta({**self.record,"digest":None,"size_in_bytes":0}),self.ctx,"ticket",1))
        with self.assertRaises(ValueError):a.select_small({"total_count":2,"artifacts":[self.record]},self.ctx,"ticket",1)
    def test_raw_zip_exact_names_and_tamper(self):
        with tempfile.TemporaryDirectory() as t:
            root=Path(t);path=root/"raw.zip";out=root/"out"
            def build(members):
                with zipfile.ZipFile(path,"w") as z:
                    for k,v in members:z.writestr(k,v)
                raw=path.read_bytes();return {"size":len(raw),"sha256":hashlib.sha256(raw).hexdigest()}
            rec=build([("ticket.cms",b"ciphertext only"),("transport.json",b"{}")])
            a.extract_small(path,rec,"ticket",out)
            self.assertEqual({f.name for f in out.iterdir()},{"ticket.cms","transport.json"})
            with self.assertRaises(ValueError):a.extract_small(path,{**rec,"sha256":"0"*64},"ticket",root/"bad-digest")
            rec=build([("ticket.cms",b"cipher"),("../secret",b"bad")])
            with self.assertRaises(ValueError):a.extract_small(path,rec,"ticket",root/"bad-path")
            i=zipfile.ZipInfo("ticket.cms");i.create_system=3;i.external_attr=(stat.S_IFLNK|0o777)<<16
            rec=build([(i,b"secret"),("transport.json",b"{}")])
            with self.assertRaises(ValueError):a.extract_small(path,rec,"ticket",root/"bad-link")
            rec=build([("ticket.cms",b"x"*(w.MAX_CIPHER+1)),("transport.json",b"{}")])
            with self.assertRaises(ValueError):a.extract_small(path,rec,"ticket",root/"bad-large")

if __name__=="__main__":unittest.main(verbosity=2)
