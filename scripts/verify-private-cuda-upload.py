#!/usr/bin/env python3
"""Exact-ID raw encrypted part readback; no private key or plain ELF on upload."""
import argparse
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
PARTS=runpy.run_path(str(ROOT/"private-cuda-parts.py"))
NAME="burncloud-node-cuda-private-test"


def require(ok,msg):
    if not ok:raise ValueError(msg)


def verify_original(path,zip_sha,source,run,dist,slot):
    require(0 < path.stat().st_size <= READ["MAX_ZIP"] and READ["digest"](path)==zip_sha,"wrong raw encrypted artifact ZIP size/digest")
    meta=PARTS["verify_local"](dist,source,run)
    require(type(slot) is int and 1<=slot<=len(meta["parts"]),"invalid upload part slot")
    part=meta["parts"][slot-1]
    root=dist/PARTS["part_dir"](slot)
    with zipfile.ZipFile(path) as z:
        entries=z.infolist()
        require(len(entries)==2 and {i.filename for i in entries}=={part["file"],"transport.json"},"unexpected encrypted ZIP layout")
        for entry in entries:
            mode=entry.external_attr >> 16
            require(not entry.is_dir() and not entry.flag_bits & 1 and stat.S_IFMT(mode) in (0,stat.S_IFREG),"unexpected ZIP file type")
            original=root/entry.filename
            require(entry.file_size==original.stat().st_size,"unexpected uploaded file size")
            with z.open(entry) as x, original.open("rb") as y:
                while True:
                    a,b=x.read(1024*1024),y.read(1024*1024)
                    require(a==b,"original ciphertext part or metadata differs")
                    if not a:break
    return meta


def main():
    p=argparse.ArgumentParser(description=__doc__);p.add_argument("--dist",type=Path,required=True);p.add_argument("--slot",type=int,required=True);a=p.parse_args()
    repo,run,source,artifact=[os.environ[k] for k in ("GITHUB_REPOSITORY","GITHUB_RUN_ID","GITHUB_SHA","ARTIFACT_ID")]
    digest=os.environ["ARTIFACT_DIGEST"].removeprefix("sha256:");token=os.environ["GITHUB_TOKEN"]
    require(re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+",repo) and run.isdecimal() and artifact.isdecimal() and int(artifact)>0 and re.fullmatch(r"[0-9a-f]{40}",source) and re.fullmatch(r"[0-9a-f]{64}",digest) and bool(token),"invalid exact artifact identity")
    meta=PARTS["verify_local"](a.dist,source,run)
    require(1<=a.slot<=len(meta["parts"]),"invalid part slot")
    endpoint=f"https://api.github.com/repos/{repo}/actions/artifacts/{artifact}"
    with tempfile.TemporaryDirectory() as d:
        path=Path(d)/"raw.zip"
        READ["fetch_exact"](endpoint,token,artifact,run,digest,path,f"{NAME}-part-{a.slot:02d}")
        meta=verify_original(path,digest,source,run,a.dist,a.slot)
        print(json.dumps({"artifact_id":artifact,"artifact_zip_sha256":digest,"source_sha":source,
                          "slot":a.slot,"part":meta["parts"][a.slot-1],"whole_ciphertext_sha256":meta["encrypted_sha256"],"original_two_files_byte_identical":True},indent=2))
if __name__=="__main__":main()
