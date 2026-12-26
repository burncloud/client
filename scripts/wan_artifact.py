#!/usr/bin/env python3
"""Bounded exact-ID rendezvous artifacts for a same-repository hosted P2P test.

No credential is sent to an artifact redirect. Only known filenames and tiny
public/ciphertext/result artifacts are accepted. Selection is from this exact
run, attempt-specific name, expected main SHA and same repo IDs. Public
certificate, ciphertext, or redacted result are the only allowed contents.
"""
import argparse,io,json,os
from pathlib import Path
import re
import runpy
import stat
import tempfile
import time
import urllib.parse
import urllib.request
import zipfile
import wan_ticket as w

MAX_SMALL=160*1024
LIMITS={
    "recipient":{"recipient.pem":16*1024,"recipient.json":w.MAX_JSON},
    "ticket":{"ticket.cms":w.MAX_CIPHER,"transport.json":w.MAX_JSON},
    "result":{"receiver-report.json":96*1024},
    "source-report":{"sender-report.json":96*1024},
}


def artifact_name(kind,attempt,slot=None):
    w.need(type(attempt) is int and attempt>=1,"invalid attempt")
    if kind in ("ticket","source-report"):
        w.check_slot(slot);return f"wan-{kind}-{slot}-attempt-{attempt}"
    w.need(kind in ("recipient","result") and slot is None,"invalid artifact kind")
    return f"wan-{kind}-attempt-{attempt}"


def select_small(meta,ctx,kind,slot=None):
    ctx=w.context(ctx);w.need(ctx["run"]>0,"hosted rendezvous requires non-local run")
    name=artifact_name(kind,ctx["attempt"],slot)
    w.need(isinstance(meta,dict) and type(meta.get("total_count")) is int and 0<=meta["total_count"]<=100 and
           isinstance(meta.get("artifacts"),list) and len(meta["artifacts"])==meta["total_count"],"incomplete artifact listing")
    fields=[a for a in meta["artifacts"] if isinstance(a,dict) and a.get("name")==name]
    w.need(len(fields)<=1,"ambiguous immutable artifact name")
    if not fields:return None
    f=fields[0];run=f.get("workflow_run")
    w.need(type(f.get("id")) is int and f["id"]>0 and f.get("expired") is False and isinstance(run,dict),"invalid artifact record")
    w.need(type(run.get("id")) is int and run["id"]==ctx["run"] and
           type(run.get("repository_id")) is int and run["repository_id"]==ctx["repository_id"] and
           type(run.get("head_repository_id")) is int and run["head_repository_id"]==ctx["repository_id"] and
           run.get("head_branch")=="main" and run.get("head_sha")==ctx["candidate_source"],"artifact from wrong run/repo/main tree")
    size=f.get("size_in_bytes");digest=f.get("digest")
    w.need(type(size) is int and 0<=size<=MAX_SMALL,"invalid small artifact size")
    if size==0 or digest is None:return None
    w.need(isinstance(digest,str) and re.fullmatch(r"sha256:[0-9a-f]{64}",digest),"invalid artifact digest")
    return {"id":f["id"],"name":name,"sha256":digest.removeprefix("sha256:"),"size":size,"run":ctx["run"]}


def extract_small(zip_path,receipt,kind,out):
    raw=w.read_file(zip_path,MAX_SMALL)
    w.need(len(raw)==receipt["size"] and w.digest(raw)==receipt["sha256"],"original small ZIP digest/size mismatch")
    limits=LIMITS[kind]
    with zipfile.ZipFile(io.BytesIO(raw)) as z:
        entries=z.infolist()
        w.need(len(entries)==len(limits) and {i.filename for i in entries}==set(limits),"unexpected artifact member")
        data={}
        for item in entries:
            mode=(item.external_attr>>16)&0xffff
            w.need(not item.is_dir() and stat.S_IFMT(mode) in (0,stat.S_IFREG) and
                   type(item.file_size) is int and 0<item.file_size<=limits[item.filename],"oversized/nonregular artifact member")
            with z.open(item) as src:file=src.read(item.file_size+1)
            w.need(len(file)==item.file_size,"artifact member length mismatch")
            data[item.filename]=file
    w.mkdir(out)
    for name,value in data.items():w.write_new(out/name,value)


def wait_artifact(ctx,kind,slot,out,receipt_path,timeout,readback_path):
    w.need(type(timeout) is int and 1<=timeout<=600,"invalid bounded wait")
    w.need(not out.exists() and not out.is_symlink() and not receipt_path.exists() and receipt_path.resolve().parent!=out.resolve(),"refuse overwrite/receipt inside bundle")
    token=os.environ.get("GITHUB_TOKEN")
    w.need(bool(token),"actions read token is required")
    rb=runpy.run_path(str(readback_path.resolve(strict=True)))
    opener=urllib.request.build_opener(rb["NoRedirect"]())
    headers=rb["api_headers"](token)
    name=artifact_name(kind,ctx["attempt"],slot)
    query=urllib.parse.urlencode({"name":name,"per_page":100})
    endpoint=f"https://api.github.com/repos/{ctx['repo']}/actions/runs/{ctx['run']}/artifacts?{query}"
    deadline=time.monotonic()+timeout;delay=2
    while time.monotonic()<deadline:
        try:
            with rb["open_response"](opener,urllib.request.Request(endpoint,headers=headers)) as response:
                selected=select_small(w.parse(rb["read_bounded"](response,128*1024)),ctx,kind,slot)
        except rb["ReadbackUnavailable"]:selected=None
        if selected:
            artifact_endpoint=f"https://api.github.com/repos/{ctx['repo']}/actions/artifacts/{selected['id']}"
            with tempfile.TemporaryDirectory(prefix="burncloud-wan-original-") as t:
                original=Path(t)/"raw.zip"
                rb["fetch_exact"](artifact_endpoint,token,str(selected["id"]),str(ctx["run"]),selected["sha256"],original,selected["name"])
                extract_small(original,selected,kind,out)
            w.write_new(receipt_path,w.encode(selected))
            print(f"Exact rendezvous artifact {selected['id']} verified; no capability logged.")
            return
        time.sleep(min(delay,max(0,deadline-time.monotonic())));delay=min(delay*2,15)
    raise ValueError("authorized rendezvous artifact not available before deadline")


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--context",type=Path,required=True);p.add_argument("--kind",choices=LIMITS,required=True)
    p.add_argument("--slot",type=int);p.add_argument("--out",type=Path,required=True)
    p.add_argument("--receipt",type=Path,required=True);p.add_argument("--timeout",type=int,default=480)
    p.add_argument("--readback",type=Path,required=True)
    a=p.parse_args();ctx=w.context(w.parse(w.read_file(a.context,w.MAX_JSON)))
    wait_artifact(ctx,a.kind,a.slot,a.out,a.receipt,a.timeout,a.readback)

if __name__=="__main__":
    try:main()
    except (ValueError,OSError,zipfile.BadZipFile):raise SystemExit("WAN rendezvous rejected; no token or capability logged.") from None
