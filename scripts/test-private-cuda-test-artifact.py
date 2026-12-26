#!/usr/bin/env python3
"""Synthetic encryption, exact readback and CPU rejection; no GPU or external access."""
import base64
import json
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import zipfile

ROOT=Path(__file__).parent
STAGE=runpy.run_path(str(ROOT/"private-cuda-test-artifact.py"))
READ=runpy.run_path(str(ROOT/"verify-private-cuda-upload.py"))
class TestPrivate(unittest.TestCase):
    def test_synthetic_encryption_and_tampering(self):
        with tempfile.TemporaryDirectory() as t:
            p=Path(t)
            for name in ("one","two"):
                subprocess.run(["openssl","req","-x509","-newkey","rsa:3072","-nodes","-days","1","-subj","/CN=disposable test", "-keyout",str(p/(name+".key")),"-out",str(p/(name+".pem"))],check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            fingerprint=STAGE["certificate"](base64.b64encode((p/"one.pem").read_bytes()).decode(),p/"checked.pem")
            self.assertEqual(len(fingerprint),64)
            for invalid in ("%%%","",base64.b64encode((p/"one.pem").read_bytes()*2).decode(),base64.b64encode((p/"one.key").read_bytes()).decode()):
                with self.subTest(cert=invalid[:4]), self.assertRaises(ValueError):STAGE["certificate"](invalid,p/"bad.pem")
            (p/"plain").write_bytes(b"synthetic internal test data")
            dest=p/"candidate.cms"
            STAGE["encrypt"](p/"plain",p/"checked.pem",dest)
            def decrypt(path,who):
                return subprocess.run(["openssl","cms","-decrypt","-binary","-inform","DER","-in",str(path),"-recip",str(p/(who+".pem")),"-inkey",str(p/(who+".key")),"-out",str(p/"result")],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL).returncode
            self.assertEqual(decrypt(dest,"one"),0)
            self.assertEqual((p/"plain").read_bytes(),(p/"result").read_bytes())
            self.assertNotEqual(decrypt(dest,"two"),0)
            altered=bytearray(dest.read_bytes());altered[-3]^=1;(p/"tampered").write_bytes(altered)
            self.assertNotEqual(decrypt(p/"tampered","one"),0)
            with self.assertRaises(ValueError):STAGE["encrypt"](p/"plain",p/"checked.pem",dest)
    def test_cpu_executable_is_rejected(self):
        with self.assertRaises(ValueError):STAGE["validate_elf"](Path("/usr/bin/true"))
    def test_compile_evidence_identity_and_native_arches(self):
        with tempfile.TemporaryDirectory() as t:
            p=Path(t); log=p/"compile.log"; source="a"*40; digest="b"*64
            lines=[f"COMPILE/LINK ONLY source={source} architecture targets=89-real;100-real;103-real",
                   "GGML_CUDA=ON","GGML_NATIVE=OFF","CMAKE_CUDA_ARCHITECTURES=89-real;100-real;103-real",
                   f"{digest}  /synthetic/burncloud",
                   "PASS actual CUDA compile/link, all three native cubins, CPU-package refusal; GPU runtime NOT TESTED, no GPU artifact published."]
            log.write_text("\n".join(lines)+"\n")
            evidence={"elf_sha256":digest}
            names="x.sm_89.cubin\nx.sm_100.cubin\nx.sm_103.cubin"
            with patch.object(STAGE["subprocess"],"check_output",return_value=names):
                result=STAGE["validate_compile"](log,p,p/"synthetic",source,evidence)
                self.assertEqual(result["native_cubin_counts"],{"sm_89":1,"sm_100":1,"sm_103":1})
                for missing in (0,1,2,3,4,5):
                    log.write_text("\n".join(x for n,x in enumerate(lines) if n!=missing)+"\n")
                    with self.subTest(missing=missing),self.assertRaises(ValueError):
                        STAGE["validate_compile"](log,p,p/"synthetic",source,evidence)
            log.write_text("\n".join(lines)+"\n")
            with patch.object(STAGE["subprocess"],"check_output",return_value="x.sm_89.cubin"):
                with self.assertRaises(ValueError):STAGE["validate_compile"](log,p,p/"synthetic",source,evidence)
    def test_one_time_main_push_recipient_selection(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d)
            def git(*args):
                return subprocess.check_output(["git","-C",str(root),*args],stderr=subprocess.DEVNULL,text=True).strip()
            git("init");git("config","user.name","Local Test");git("config","user.email","test@example.invalid")
            (root/"readme").write_text("base")
            git("add","readme");git("commit","-m","base");before=git("rev-parse","HEAD")
            (root/"ci").mkdir();cert=root/"ci/private-cuda-recipient.pem";cert.write_bytes(b"synthetic certificate selection only")
            git("add","ci");git("commit","-m","add cert");source=git("rev-parse","HEAD")
            choose=STAGE["authorized_recipient"]
            self.assertEqual(choose(root,"push","refs/heads/main",before,source,""),base64.b64encode(cert.read_bytes()).decode())
            self.assertIsNone(choose(root,"pull_request","refs/heads/main",before,source,""))
            self.assertIsNone(choose(root,"push","refs/heads/dev",before,source,""))
            self.assertEqual(choose(root,"workflow_dispatch","refs/heads/main","",source,"explicit-public-cert"),"explicit-public-cert")
            self.assertIsNone(choose(root,"workflow_dispatch","refs/heads/main","",source,""))
            with self.assertRaises(ValueError):choose(root,"push","refs/heads/main","0"*40,source,"")
            (root/"readme").write_text("unrelated next commit")
            git("add","readme");git("commit","-m","unrelated")
            self.assertIsNone(choose(root,"push","refs/heads/main",source,git("rev-parse","HEAD"),""))
            cert.write_bytes(b"rotate authorized cert");prev=git("rev-parse","HEAD")
            git("add","ci");git("commit","-m","rotate")
            self.assertEqual(choose(root,"push","refs/heads/main",prev,git("rev-parse","HEAD"),""),base64.b64encode(cert.read_bytes()).decode())
    def test_exact_ciphertext_readback(self):
        with tempfile.TemporaryDirectory() as t:
            p=Path(t); dist=p/"original";dist.mkdir()
            (dist/"candidate.cms").write_bytes(b"synthetic ciphertext")
            hash_=STAGE["sha"](dist/"candidate.cms")
            (dist/"transport.json").write_text(json.dumps({"source_sha":"a"*40,"ci_run_id":"123","encrypted_sha256":hash_,"encrypted_bytes":20}))
            z=p/"raw.zip"
            def create(extra=False,mutate=False):
                with zipfile.ZipFile(z,"w") as f:
                    f.writestr("candidate.cms",b"synthetic ciphertext" if not mutate else b"synthetic ciphertexx")
                    f.write(dist/"transport.json","transport.json")
                    if extra:f.writestr("plain.tar","must reject")
            create()
            self.assertEqual(READ["verify_original"](z,STAGE["sha"](z),"a"*40,"123",dist)["encrypted_sha256"],hash_)
            for invalid in ("bad-digest","wrong-source","wrong-run","extra","mutation"):
                create(extra=invalid=="extra",mutate=invalid=="mutation")
                with self.subTest(kind=invalid), self.assertRaises(ValueError):
                    READ["verify_original"](z,"a"*64 if invalid=="bad-digest" else STAGE["sha"](z),"b"*40 if invalid=="wrong-source" else "a"*40,"124" if invalid=="wrong-run" else "123",dist)
if __name__=="__main__":unittest.main(verbosity=2)
