#!/usr/bin/env python3
"""Synthetic negative controls; real inference must be tested separately."""
import importlib.util
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

def load(name,file):
    spec=importlib.util.spec_from_file_location(name,Path(__file__).with_name(file))
    mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod);return mod

h=load('resilience','test-runtime-resilience.py')
v=load('verify','verify-continuity-journal.py')
ID='1'*64
COUNTS={'text':1,'embedding':1}
class AuditTests(unittest.TestCase):
    def setUp(self):
        self.tmp=TemporaryDirectory(); self.addCleanup(self.tmp.cleanup); self.p=Path(self.tmp.name)
        self.record={'source_sha':'2'*40}
    def journal(self):
        j=h.ContinuityJournal(self.p/'journal',self.record,3)
        j.sample_observation(ID,10,100,100,{'text':0,'embedding':0},first=True)
        return j
    def positive(self):
        with self.journal() as j:
            j.sample_observation(ID,11,101,102,COUNTS)
            j.sample_observation(ID,13,103,104,COUNTS)
            continuity=j.seal_soak()
            s={'requested_seconds':3,'duration_s':3,'errors':0,'post_soak_weight_verification':True,
               'post_restart_real_inference':True,'requests':{k:{'success':x} for k,x in COUNTS.items()},
               'continuity':continuity}
            raw=json.dumps({'result':'pass','candidate':self.record,'soak':s})+'\n'
            (self.p/'report').write_text(raw);j.finish(raw)
    def test_positive(self):
        self.positive();self.assertEqual(v.verify(self.p/'journal',self.p/'report',3,self.record)['samples'],3)
        self.assertEqual((self.p/'journal').stat().st_mode&0o777,0o600)
    def test_changed_identity(self):
        with self.journal() as j,self.assertRaises(AssertionError):
            j.sample_observation('3'*64,11,101,100,COUNTS)
    def test_gap(self):
        with self.journal() as j,self.assertRaises(AssertionError):
            j.sample_observation(ID,16,106,100,COUNTS)
    def test_suspension(self):
        with self.journal() as j,self.assertRaises(AssertionError):
            j.sample_observation(ID,11,104,100,COUNTS)
    def test_counter_regression(self):
        with self.journal() as j:
            j.sample_observation(ID,11,101,100,COUNTS)
            with self.assertRaises(AssertionError):
                j.sample_observation(ID,12,102,100,{'text':0,'embedding':1})
    def test_one_workload_stalls(self):
        with self.journal() as j:
            for i in range(4,181,4):
                j.sample_observation(ID,10+i,100+i,100,{'text':i,'embedding':0})
            with self.assertRaisesRegex(AssertionError,'embedding'):
                j.sample_observation(ID,191,281,100,{'text':181,'embedding':1})
    def test_auditor_rejects_valid_chain_with_stalled_embedding(self):
        # Make a syntactically correct chain under a deliberately weakened
        # producer, then retain the genuine verifier's published threshold.
        with h.ContinuityJournal(self.p/'journal',self.record,184) as j:
            j.sample_observation(ID,10,100,100,{'text':0,'embedding':0},first=True)
            with patch.object(h.ContinuityJournal,'MAX_PROGRESS_GAP',1000.0):
                for i in range(4,185,4):
                    j.sample_observation(ID,10+i,100+i,100,{'text':i,'embedding':int(i==184)})
            continuity=j.seal_soak()
            s={'requested_seconds':184,'duration_s':184,'errors':0,'post_soak_weight_verification':True,
               'post_restart_real_inference':True,'requests':{'text':{'success':184},'embedding':{'success':1}},
               'continuity':continuity}
            raw=json.dumps({'result':'pass','candidate':self.record,'soak':s})+'\n'
            (self.p/'report').write_text(raw);j.finish(raw)
        with self.assertRaisesRegex(ValueError,'embedding'):
            v.verify(self.p/'journal',self.p/'report',184,self.record)
    def test_incomplete_seal(self):
        with self.journal() as j,self.assertRaises(AssertionError): j.seal_soak()
    def test_existing_path(self):
        with self.journal(): pass
        with self.assertRaises(FileExistsError): self.journal()
    def test_truncated(self):
        self.positive();p=self.p/'journal';p.write_bytes(b'\n'.join(p.read_bytes().splitlines()[:-1])+b'\n')
        with self.assertRaises(ValueError): v.verify(p,self.p/'report',3,self.record)
    def test_unterminated_completion(self):
        self.positive();p=self.p/'journal';p.write_bytes(p.read_bytes()[:-1])
        with self.assertRaisesRegex(ValueError,'unterminated'):
            v.verify(p,self.p/'report',3,self.record)
    def test_wrong_report(self):
        self.positive();p=self.p/'report';p.write_text(p.read_text()+' ')
        with self.assertRaises(ValueError): v.verify(self.p/'journal',p,3,self.record)
    def test_candidate_mismatch(self):
        self.positive()
        with self.assertRaises(ValueError): v.verify(self.p/'journal',self.p/'report',3,{'source_sha':'3'*40})
    def test_tampered_record(self):
        self.positive();p=self.p/'journal';p.write_bytes(p.read_bytes().replace(b'"rss_kib":102',b'"rss_kib":103',1))
        with self.assertRaises(ValueError): v.verify(p,self.p/'report',3,self.record)
    def test_24h_gate(self):
        args=SimpleNamespace(seconds=86400,concurrency=4,authorized_long_run_host=False,report=self.p/'report',continuity_journal=self.p/'journal')
        with self.assertRaises(AssertionError):h.validate_duration(args)
        args.authorized_long_run_host=True
        with patch.dict(os.environ,{'GITHUB_ACTIONS':'true','RUNNER_ENVIRONMENT':'github-hosted'}):
            with self.assertRaises(AssertionError): h.validate_duration(args)
        with patch.dict(os.environ,{'GITHUB_ACTIONS':'true','RUNNER_ENVIRONMENT':'self-hosted'}):
            h.validate_duration(args)
        args.seconds+=1
        with self.assertRaises(AssertionError):h.validate_duration(args)

if __name__=='__main__':unittest.main(verbosity=2)
