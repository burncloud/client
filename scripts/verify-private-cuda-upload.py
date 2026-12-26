#!/usr/bin/env python3
"""Re-read the immutable encrypted test artifact, no private key or plain ELF on upload."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import stat
import tempfile
import zipfile

ROOT=Path(__file__).resolve().parent
READ=runpy.run_path(str(ROOT/"verify-uploaded-candidate.py"))
NAME="burncloud-node-cuda-private-test"

def require(ok,msg):
    if not ok: raise ValueError(msg)

def verify_original(path,zip_sha,source,run,dist):
    require(READ["digest"](path)==zip_sha,"wrong raw encrypted artifact ZIP digest")
    meta=json.loads((dist/"transport.json").read_text())
    require(meta["source_sha"]==source and meta["ci_run_id"]==run,"wrong source/run")
    encrypted=dist/"candidate.cms"
    require(READ["digest"](encrypted)==meta["encrypted_sha256"] and encrypted.stat().st_size==meta["encrypted_bytes"],"wrong ciphertext digest/size")
    with zipfile.ZipFile(path) as z:
        entries=z.infolist()
        require(len(entries)==2 and {i.filename for i in entries}=={"candidate.cms","transport.json"},"unexpected encrypted ZIP layout")
        for entry in entries:
            mode=entry.external_attr >> 16
            require(not entry.is_dir() and stat.S_IFMT(mode) in (0,stat.S_IFREG),"unexpected ZIP file type")
            original=dist/entry.filename
            require(entry.file_size==original.stat().st_size,"unexpected uploaded file size")
            with z.open(entry) as x, original.open("rb") as y:
                while True:
                    a,b=x.read(1024*1024),y.read(1024*1024)
                    require(a==b,"original ciphertext or metadata differs")
                    if not a:break
    return meta

def main():
    p=argparse.ArgumentParser(description=__doc__);p.add_argument("--dist",type=Path,required=True);a=p.parse_args()
    repo,run,source,artifact=[os.environ[k] for k in ("GITHUB_REPOSITORY","GITHUB_RUN_ID","GITHUB_SHA","ARTIFACT_ID")]
    digest=os.environ["ARTIFACT_DIGEST"].removeprefix("sha256:");token=os.environ["GITHUB_TOKEN"]
    require(re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+",repo) and run.isdecimal() and artifact.isdecimal() and int(artifact)>0 and re.fullmatch(r"[0-9a-f]{40}",source) and re.fullmatch(r"[0-9a-f]{64}",digest) and bool(token),"invalid exact artifact identity")
    endpoint=f"https://api.github.com/repos/{repo}/actions/artifacts/{artifact}"
    with tempfile.TemporaryDirectory() as d:
        path=Path(d)/"raw.zip";READ["fetch_exact"](endpoint,token,artifact,run,digest,path,NAME)
        meta=verify_original(path,digest,source,run,a.dist)
        print(json.dumps({"artifact_id":artifact,"artifact_zip_sha256":digest,"source_sha":source,"ciphertext_sha256":meta["encrypted_sha256"],"original_two_files_byte_identical":True},indent=2))
if __name__=="__main__": main()
