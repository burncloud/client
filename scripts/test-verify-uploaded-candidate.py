#!/usr/bin/env python3
"""Unit tests for exact-ID readback retry and hard privacy/integrity boundary."""
import hashlib
import io
import json
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch
import urllib.error
from email.message import Message


MODULE = runpy.run_path(str(Path(__file__).with_name('verify-uploaded-candidate.py')))
FETCH = MODULE['fetch_exact']
GET = FETCH.__globals__
UNAVAILABLE = MODULE['ReadbackUnavailable']
ENDPOINT = 'https://api.github.com/repos/example/test/actions/artifacts/123'
PAYLOAD = b'local harmless test bytes'
SHA = hashlib.sha256(PAYLOAD).hexdigest()


class ExactReadback(unittest.TestCase):
    def test_retry_same_id_only(self):
        calls = []
        def metadata(opener, endpoint, headers, artifact_id, run_id, zip_sha):
            self.assertEqual((endpoint, artifact_id, run_id, zip_sha), (ENDPOINT, '123', '456', SHA))
            calls.append('metadata')
            if len(calls) == 1:
                raise UNAVAILABLE('HTTP 404')
            return len(PAYLOAD)
        def download(opener, endpoint, headers, target, expected_size):
            self.assertEqual(endpoint, ENDPOINT)
            self.assertEqual(expected_size, len(PAYLOAD))
            calls.append('download')
            target.write_bytes(PAYLOAD)
        with tempfile.TemporaryDirectory() as d, patch.dict(GET, {'metadata':metadata,'stream_zip':download}), patch.object(GET['time'], 'sleep') as sleep:
            path = Path(d) / 'artifact.zip'
            FETCH(ENDPOINT, 'synthetic-token-for-unit-test', '123', '456', SHA, path)
            self.assertEqual(path.read_bytes(), PAYLOAD)
            self.assertEqual(calls, ['metadata','metadata','download'])
            sleep.assert_called_once_with(1)

    def test_wrong_identity_and_permissions_hard_fail(self):
        for reason in ('artifact run mismatch','artifact endpoint refused HTTP 403','artifact expired'):
            with self.subTest(reason=reason), tempfile.TemporaryDirectory() as d, patch.dict(GET, {'metadata':lambda *a: (_ for _ in ()).throw(ValueError(reason))}), patch.object(GET['time'], 'sleep') as sleep:
                with self.assertRaisesRegex(ValueError, reason):
                    FETCH(ENDPOINT, 'synthetic-token-for-unit-test', '123', '456', SHA, Path(d)/'artifact.zip')
                sleep.assert_not_called()

    def test_digest_mismatch_hard_fail(self):
        def download(opener, endpoint, headers, target, expected_size):
            target.write_bytes(PAYLOAD)
        with tempfile.TemporaryDirectory() as d, patch.dict(GET, {'metadata':lambda *a:len(PAYLOAD),'stream_zip':download}), patch.object(GET['time'], 'sleep') as sleep:
            with self.assertRaisesRegex(ValueError, 'raw downloaded artifact ZIP digest mismatch'):
                FETCH(ENDPOINT, 'synthetic-token-for-unit-test', '123','456','0'*64,Path(d)/'bad.zip')
            sleep.assert_not_called()

    def test_no_token_forwarded_on_signed_redirect(self):
        class Redirect:
            def open(self, req, timeout):
                self_request = req
                self_outer.assertEqual(req.get_header('Authorization'), 'Bearer synthetic-token-for-unit-test')
                headers=Message()
                headers['Location']='https://example.invalid/private-signed-readback'
                raise urllib.error.HTTPError(req.full_url,302,'Found',headers,io.BytesIO())
        class Blob:
            def open(self, req, timeout):
                self_outer.assertEqual(req.full_url, 'https://example.invalid/private-signed-readback')
                self_outer.assertIsNone(req.get_header('Authorization'))
                return io.BytesIO(PAYLOAD)
        self_outer=self
        with tempfile.TemporaryDirectory() as d, patch.object(GET['urllib'].request,'build_opener',return_value=Blob()):
            path=Path(d)/'zip'
            MODULE['stream_zip'](Redirect(), ENDPOINT, MODULE['api_headers']('synthetic-token-for-unit-test'),path,len(PAYLOAD))
            self.assertEqual(path.read_bytes(),PAYLOAD)

    def test_metadata_requires_exact_identity_and_digest(self):
        good = {'id':123, 'name':'burncloud-node-linux-x86_64', 'expired':False,
                'workflow_run':{'id':456}, 'digest':'sha256:'+SHA, 'size_in_bytes':len(PAYLOAD)}
        def call(data):
            with patch.dict(GET, {'open_response':lambda *a:io.BytesIO(json.dumps(data).encode())}):
                return MODULE['metadata'](None, ENDPOINT, {}, '123', '456', SHA)
        self.assertEqual(call(good),len(PAYLOAD))
        for field, value in [('id',124),('name','other'),('expired',True),
                             ('workflow_run',{'id':999}),('digest','sha256:'+'0'*64)]:
            with self.subTest(field=field), self.assertRaises(ValueError):
                call({**good,field:value})
        with self.assertRaises(UNAVAILABLE):
            call({**good,'digest':None})

    def test_insecure_redirect_is_rejected_without_fetching(self):
        class Redirect:
            def open(self, req, timeout):
                headers=Message();headers['Location']='http://example.invalid/signed'
                raise urllib.error.HTTPError(req.full_url,302,'Found',headers,io.BytesIO())
        with tempfile.TemporaryDirectory() as d, patch.object(GET['urllib'].request,'build_opener') as build:
            with self.assertRaisesRegex(ValueError,'insecure artifact download redirect'):
                MODULE['stream_zip'](Redirect(),ENDPOINT,MODULE['api_headers']('synthetic-token-for-unit-test'),Path(d)/'zip',len(PAYLOAD))
            build.assert_not_called()

    def test_bounded_failure_does_not_publish_success(self):
        with tempfile.TemporaryDirectory() as d, patch.dict(GET, {'metadata':lambda *a: (_ for _ in ()).throw(UNAVAILABLE('HTTP 404'))}), patch.object(GET['time'], 'sleep') as sleep:
            path=Path(d)/'artifact.zip'
            with self.assertRaisesRegex(ValueError,'unavailable after bounded retries'):
                FETCH(ENDPOINT,'synthetic-token-for-unit-test','123','456',SHA,path)
            self.assertEqual(sleep.call_count,len(MODULE['DELAYS']))
            self.assertFalse(path.exists())


if __name__ == '__main__':
    unittest.main()
