#!/usr/bin/env python3
"""Synthetic encryption, exact readback and CPU rejection; no GPU or external access."""
import base64
import hashlib
import json
from pathlib import Path
import runpy
import os
import sys
import contextlib
import io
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
    def test_measurement_and_hard_limit(self):
        with tempfile.TemporaryDirectory() as t:
            p=Path(t); binary=p/"elf"; archive=p/"archive"; cipher=p/"cipher"
            binary.write_bytes(b"x"*33); archive.write_bytes(b"z"*22)
            self.assertEqual(STAGE["measure_package"](binary,archive),
                {"elf_bytes":33,"gzip_archive_bytes":22,"ciphertext_limit_bytes":480*1024*1024})
            # Sparse files exercise the actual boundary without allocating a large payload.
            with cipher.open("wb") as f: f.truncate(480*1024*1024)
            STAGE["enforce_cipher_limit"](cipher)
            self.assertEqual(STAGE["measure_package"](binary,archive,cipher)["ciphertext_bytes"],480*1024*1024)
            with cipher.open("r+b") as f: f.truncate(480*1024*1024+1)
            with self.assertRaisesRegex(ValueError,"503316481 bytes"):
                STAGE["enforce_cipher_limit"](cipher)
            cipher.write_bytes(b"")
            with self.assertRaises(ValueError): STAGE["enforce_cipher_limit"](cipher)
    def test_measure_only_discards_local_archive(self):
        with tempfile.TemporaryDirectory() as t:
            p=Path(t); root=p/"root"; root.mkdir()
            (root/"THIRD-PARTY-NOTICES.txt").write_text("synthetic notices")
            toolkit=p/"toolkit"; (toolkit/"licenses"/"test").mkdir(parents=True)
            (toolkit/"licenses"/"test"/"LICENSE").write_text("synthetic license")
            (toolkit/"redistrib_13.0.2.json").write_text("synthetic toolkit")
            binary=p/"elf"; binary.write_bytes(b"x"*33)
            out=p/"output"; logs=p/"build.log"; logs.touch()
            source="a"*40; tree="b"*40
            def command(*args):
                if args[-1]=="HEAD":return source
                if args[-1]=="HEAD^{tree}":return tree
                if args[-1]=="--untracked-files=normal":return ""
                return "synthetic version"
            globals_=STAGE["main"].__globals__
            with patch.dict(globals_,{"ROOT":root,"MANIFEST_SHA":STAGE["sha"](toolkit/"redistrib_13.0.2.json"),
                    "command":command,"validate_elf":lambda _:{"elf_sha256": "c"*64},
                    "validate_compile":lambda *_:{},"certificate":unittest.mock.Mock(side_effect=AssertionError("no cert")),
                    "encrypt":unittest.mock.Mock(side_effect=AssertionError("no encryption"))}), \
                 patch.dict(os.environ,{"GITHUB_SHA":source,"GITHUB_RUN_ID":"123","GITHUB_REF":"refs/pull/1/merge"},clear=True), \
                 patch.object(sys,"argv",["stage","--measure-only","--binary",str(binary),"--toolkit",str(toolkit),
                    "--build-log",str(logs),"--out",str(out)]), contextlib.redirect_stdout(io.StringIO()) as printed:
                STAGE["main"]()
                self.assertIn('"elf_bytes": 33',printed.getvalue())
                self.assertIn("no ciphertext or artifact created",printed.getvalue())
            self.assertFalse(out.exists())
            self.assertFalse(list(p.glob("cuda-private-stage-*")))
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
            p=Path(t); dist=p/"original"; cipher=p/"cipher"
            cipher.write_bytes(b"synthetic ciphertext")
            meta=STAGE["PARTS"]["stage"](cipher,{"source_sha":"a"*40,"ci_run_id":"123"},dist)
            hash_=STAGE["sha"](cipher)
            z=p/"raw.zip";part=dist/"part-01";name="candidate.cms.part-01"
            def create(extra=False,mutate=False):
                with zipfile.ZipFile(z,"w") as f:
                    f.writestr(name,b"synthetic ciphertext" if not mutate else b"synthetic ciphertexx")
                    f.write(part/"transport.json","transport.json")
                    if extra:f.writestr("plain.tar","must reject")
            create()
            self.assertEqual(READ["verify_original"](z,STAGE["sha"](z),"a"*40,"123",dist,1)["encrypted_sha256"],hash_)
            for invalid in ("bad-digest","wrong-source","wrong-run","extra","mutation"):
                create(extra=invalid=="extra",mutate=invalid=="mutation")
                with self.subTest(kind=invalid), self.assertRaises(ValueError):
                    READ["verify_original"](z,"a"*64 if invalid=="bad-digest" else STAGE["sha"](z),"b"*40 if invalid=="wrong-source" else "a"*40,"124" if invalid=="wrong-run" else "123",dist,1)
            with self.assertRaises(ValueError):
                READ["verify_original"](z,STAGE["sha"](z),"a"*40,"123",dist,2)

    def test_two_part_order_hash_exact_readback_and_bounds(self):
        parts=STAGE["PARTS"];reader=READ["PARTS"]
        with tempfile.TemporaryDirectory() as t, patch.dict(parts["stage"].__globals__,{"MAX_PART":16,"MAX_CIPHER":32}), patch.dict(reader["verify_local"].__globals__,{"MAX_PART":16,"MAX_CIPHER":32}):
            p=Path(t); cipher=p/"cipher";cipher.write_bytes(bytes(range(25)));dist=p/"parts"
            meta=parts["stage"](cipher,{"source_sha":"a"*40,"ci_run_id":"123"},dist)
            self.assertEqual([x["encrypted_bytes"] for x in meta["parts"]],[16,9])
            self.assertEqual(parts["verify_local"](dist,"a"*40,"123"),meta)
            for slot in (1,2):
                z=p/f"raw{slot}.zip";folder=dist/f"part-{slot:02d}";name=parts["part_file"](slot)
                with zipfile.ZipFile(z,"w") as f:
                    f.write(folder/name,name);f.write(folder/"transport.json","transport.json")
                self.assertEqual(READ["verify_original"](z,STAGE["sha"](z),"a"*40,"123",dist,slot),meta)
                with self.assertRaises(ValueError):READ["verify_original"](z,STAGE["sha"](z),"a"*40,"123",dist,3-slot)
            bad={**meta,"parts":list(reversed(meta["parts"]))}
            with self.assertRaises(ValueError):parts["validate"](bad,"a"*40,"123")
            duplicate=(dist/"part-02"/"transport.json");original=duplicate.read_bytes();duplicate.write_bytes(original+b" ")
            with self.assertRaises(ValueError):parts["verify_local"](dist,"a"*40,"123")
            duplicate.write_bytes(original)
            second=dist/"part-02"/parts["part_file"](2);second.write_bytes(b"x"*9)
            with self.assertRaises(ValueError):parts["verify_local"](dist,"a"*40,"123")
            over=p/"over";over.write_bytes(b"x"*33)
            with self.assertRaises(ValueError):parts["stage"](over,{"source_sha":"a"*40,"ci_run_id":"123"},p/"bad")
            self.assertFalse((p/"bad").exists())

    def test_one_time_existing_recipient_marker_and_reuse(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d)
            def git(*args):
                return subprocess.check_output(["git","-C",str(root),*args],stderr=subprocess.DEVNULL,text=True).strip()
            def commit(msg):
                git("add","-A");git("commit","-m",msg);return git("rev-parse","HEAD")
            git("init");git("config","user.name","Test");git("config","user.email","test@example.invalid")
            (root/"ci").mkdir()
            cert=root/"ci/private-cuda-recipient.pem";key=root/"key"
            subprocess.run(["openssl","req","-x509","-newkey","rsa:3072","-nodes","-days","1","-subj","/CN=disposable test","-keyout",str(key),"-out",str(cert)],check=True,stderr=subprocess.DEVNULL,stdout=subprocess.DEVNULL)
            key.unlink()
            initial=commit("recipient")
            fingerprint=hashlib.sha256(subprocess.check_output(["openssl","x509","-in",str(cert),"-outform","DER"])).hexdigest()
            marker=root/"ci/private-cuda-request.json"
            def write_marker(i,h=fingerprint):
                marker.write_text(json.dumps({"schema":1,"request_id":i,"recipient_certificate_sha256":h}))
                return commit("request")
            source=write_marker("first-request")
            choose=STAGE["authorized_recipient"]
            self.assertEqual(choose(root,"push","refs/heads/main",initial,source,""),base64.b64encode(cert.read_bytes()).decode())
            self.assertIsNone(choose(root,"pull_request","refs/heads/main",initial,source,""))
            (root/"readme").write_text("later");later=commit("unrelated")
            self.assertIsNone(choose(root,"push","refs/heads/main",source,later,""))
            marker.unlink();delete=commit("delete")
            with self.assertRaises(ValueError):choose(root,"push","refs/heads/main",later,delete,"")
            old=write_marker("first-request")
            self.assertIsNone(choose(root,"push","refs/heads/main",delete,old,""))
            wrong=write_marker("wrong-request","0"*64)
            with self.assertRaises(ValueError):choose(root,"push","refs/heads/main",old,wrong,"")
            new=write_marker("second-request")
            self.assertIsNotNone(choose(root,"push","refs/heads/main",wrong,new,""))
if __name__=="__main__":unittest.main(verbosity=2)
