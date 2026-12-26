import argparse
import json
from pathlib import Path
import shutil
import tempfile
import time
import unittest
import wan_ticket as w

class TicketTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        self.root=Path(self.tmp.name);self.pub=self.root/"public";self.priv=self.root/"private";self.seed=self.root/"seed";w.mkdir(self.seed)
        self.c={"repo":"burncloud/node","repository_id":1509643078,"run":123,"attempt":1,"candidate_source":"a"*40,"candidate_run":456,
                "candidate_artifact":789,"candidate_zip_sha256":"0"*64,"candidate_archive_sha256":"1"*64,"binary_sha256":"b"*64,"weight_sha256":"c"*64,"weight_size":45949216,"mode":"relay"}
        self.now=int(time.time())
        w.create_recipient(self.c,self.pub,self.priv,ttl=900,now=self.now)
        self.ticket=self.seed/"ticket";w.write_new(self.ticket,b"burncloud1_testONLY-abc123\n")
        self.out=self.root/"bundle"

    def sealed(self,slot=1):
        w.seal(self.c,self.pub,self.ticket,slot,self.out,now=self.now)
        return self.out

    def test_real_authenticated_encryption_and_private_layout(self):
        self.sealed()
        self.assertEqual({p.name for p in self.pub.iterdir()},{"recipient.pem","recipient.json"})
        self.assertEqual({p.name for p in self.priv.iterdir()},{"key.pem"})
        self.assertEqual({p.name for p in self.out.iterdir()},{"ticket.cms","transport.json"})
        self.assertNotIn(b"testONLY",b"".join(p.read_bytes() for p in list(self.pub.iterdir())+list(self.out.iterdir())))
        self.assertEqual(w.open_ticket(self.c,self.pub,self.priv,self.out,1,now=self.now),"burncloud1_testONLY-abc123")

    def test_wrong_run_source_and_slot_rejected(self):
        self.sealed()
        for k,value in (("run",999),("attempt",2),("candidate_source","d"*40),("candidate_artifact",999),("repository_id",999),("candidate_zip_sha256","d"*64),("weight_sha256","d"*64)):
            with self.subTest(k=k),self.assertRaises(ValueError):
                w.open_ticket({**self.c,k:value},self.pub,self.priv,self.out,1,now=self.now)
        with self.assertRaises(ValueError):w.open_ticket(self.c,self.pub,self.priv,self.out,2,now=self.now)

    def test_authenticated_tamper_even_with_recomputed_outer_digest(self):
        self.sealed()
        path=self.out/"ticket.cms";data=bytearray(path.read_bytes());data[len(data)//2]^=1;path.write_bytes(data)
        m=self.out/"transport.json";j=w.parse(m.read_bytes());j["encrypted_sha256"]=w.digest(data);m.write_bytes(w.encode(j))
        with self.assertRaises(ValueError):w.open_ticket(self.c,self.pub,self.priv,self.out,1,now=self.now)

    def test_wrong_private_key_rejected(self):
        self.sealed()
        p2=self.root/"public2";k2=self.root/"private2";w.create_recipient(self.c,p2,k2,ttl=900,now=self.now)
        with self.assertRaises(ValueError):w.open_ticket(self.c,self.pub,k2,self.out,1,now=self.now)

    def test_recipient_expiry_rejected(self):
        self.sealed()
        for now in (self.now+901,self.now-60):
            with self.assertRaises(ValueError):w.open_ticket(self.c,self.pub,self.priv,self.out,1,now=now)

    def test_duplicate_data_and_nonprivate_ticket_rejected(self):
        self.ticket.chmod(0o644)
        with self.assertRaises(ValueError):w.seal(self.c,self.pub,self.ticket,1,self.out,now=self.now)
        self.assertFalse(self.out.exists())
        self.ticket.chmod(0o600)
        self.sealed()
        m=self.out/"transport.json";s=m.read_bytes();m.write_bytes(b'{"schema":1,'+s[1:])
        with self.assertRaises(ValueError):w.open_ticket(self.c,self.pub,self.priv,self.out,1,now=self.now)

    def test_local_cannot_authorize_relay_and_no_public_private_overlap(self):
        with self.assertRaises(ValueError):w.context({**self.c,"run":0})
        p=self.root/"new";k=p/"private"
        with self.assertRaises(ValueError):w.create_recipient(self.c,p,k,now=self.now)
        self.assertFalse(p.exists())

    def test_ciphertext_symlink_refused(self):
        self.sealed()
        path=self.out/"ticket.cms";separate=self.root/"separate";path.rename(separate);path.symlink_to(separate)
        with self.assertRaises(OSError):w.open_ticket(self.c,self.pub,self.priv,self.out,1,now=self.now)

if __name__=="__main__":unittest.main(verbosity=2)
