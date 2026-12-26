#!/usr/bin/env python3
"""Select a deliberately new main WAN-smoke request and verify exact CPU package.

Hosted jobs independently fetch the same immutable original artifact ID and
digest from a successful Rust main run. No local secrets, model store,
production endpoint, or external compute account is used.
"""
import argparse,hashlib,json,os,re,runpy,subprocess,tarfile,tempfile,zipfile
from pathlib import Path
import wan_ticket as w

MARKER="ci/wan-smoke-request.json"
MARKER_KEYS={"schema","request_id","mode","scope"}
FIXTURE_SHA="797b70c4edf85907fe0a49eb85811256f65fa0f7bf52166b147fd16be2be4662"
FIXTURE_SIZE=45949216


def authorize_request(source,cwd=None):
    def git(*args):
        return subprocess.check_output(["git",*args],cwd=cwd,text=True,stderr=subprocess.DEVNULL,timeout=15).strip()
    w.need(w.HEX40.fullmatch(source) and git("rev-parse","HEAD")==source,"wrong exact checkout")
    w.need(git("rev-parse","--is-shallow-repository")=="false","complete source history required")
    parent=git("rev-parse","--verify","HEAD^")
    if git("diff","--name-only","--no-renames",parent,source,"--",MARKER)!=MARKER:return None
    def read(commit,required):
        entry=git("ls-tree",commit,"--",MARKER)
        if not entry and not required:return None
        w.need(re.fullmatch(r"100644 blob [0-9a-f]{40}\t"+re.escape(MARKER),entry) is not None,"request must be a regular tracked JSON file")
        raw=git("show",commit+":"+MARKER);w.need(len(raw)<=1024,"oversized request")
        j=w.parse(raw)
        w.need(isinstance(j,dict) and set(j)==MARKER_KEYS and type(j["schema"]) is int and j["schema"]==1 and
               isinstance(j["request_id"],str) and re.fullmatch(r"[a-z0-9][a-z0-9.-]{7,63}",j["request_id"]) and
               j["scope"]=="synthetic-three-host-ci" and j["mode"] in ("direct","relay"),"invalid WAN smoke request")
        return j
    current=read(source,True)
    previous=read(parent,False)
    if previous and previous["request_id"]==current["request_id"]:return None
    for commit in git("log","--first-parent","--format=%H",parent,"--",MARKER).splitlines():
        old=read(commit,False)
        if old and old["request_id"]==current["request_id"]:return None
    return current


def sha(path):
    with path.open("rb") as f:return hashlib.file_digest(f,"sha256").hexdigest()


def verify_candidate_zip(raw,zip_sha,source,run,artifact,out,script_root,repository_id,workflow_run,attempt,mode):
    w.need(sha(raw)==zip_sha,"original candidate ZIP mismatch")
    verifier=runpy.run_path(str(script_root/"verify-release-candidate.py"))
    archive_name="burncloud-node-0.3.2-linux-x86_64.tar.gz"
    with zipfile.ZipFile(raw) as z:
        members=z.infolist()
        w.need(len(members)==3 and {i.filename for i in members}=={archive_name,archive_name+".sha256","release-candidate.json"},"wrong original candidate layout")
        info=z.getinfo("release-candidate.json");w.need(0<info.file_size<=8192,"invalid manifest size")
        manifest=w.parse(z.read(info));archive_sha=manifest["archive_sha256"]
        w.need(w.HEX64.fullmatch(archive_sha) is not None,"invalid archive digest")
        verified=verifier["verify_artifact"](raw,zip_sha,source,"0.3.2",archive_sha,str(run))
        w.need(verified["binary_sha256"]==manifest["binary_sha256"],"ELF identity mismatch")
        w.mkdir(out)
        for item in members:
            with z.open(item) as f,(out/item.filename).open("xb") as dst:
                while block:=f.read(1024**2):dst.write(block)
    with tarfile.open(out/archive_name,"r:gz") as t:
        t.extractall(out,filter="data")
    extracted=out/"burncloud-node-0.3.2-linux-x86_64";binary=extracted/"burncloud"
    w.need(sha(binary)==verified["binary_sha256"],"extracted ELF hash mismatch")
    for name in ("benchmark-peer-sender.py","benchmark-peer-receiver.py"):
        w.need(sha(extracted/"scripts"/name)==sha(script_root/name),"extracted benchmark script differs from exact checkout")
    ctx=w.context({"repo":"burncloud/node","repository_id":repository_id,"run":workflow_run,"attempt":attempt,
        "candidate_source":source,"candidate_run":run,"candidate_artifact":artifact,"candidate_zip_sha256":zip_sha,"candidate_archive_sha256":archive_sha,
        "binary_sha256":verified["binary_sha256"],"weight_sha256":FIXTURE_SHA,"weight_size":FIXTURE_SIZE,"mode":mode})
    return ctx


def retrieve(a):
    root=a.script_root.resolve(strict=True)
    token=os.environ["GITHUB_TOKEN"];repo=os.environ["GITHUB_REPOSITORY"];repo_id=int(os.environ["GITHUB_REPOSITORY_ID"])
    workflow_run=int(os.environ["GITHUB_RUN_ID"]);attempt=int(os.environ["GITHUB_RUN_ATTEMPT"])
    w.need(repo=="burncloud/node" and bool(token) and workflow_run>0 and attempt>=1 and
           os.environ["GITHUB_SHA"]==a.source,"only exact same-repository main hosted candidate")
    w.need(w.HEX40.fullmatch(a.source) and w.HEX64.fullmatch(a.zip_sha) and a.source_run>0 and a.artifact_id>0,"invalid candidate identity")
    rb=runpy.run_path(str(root/"verify-uploaded-candidate.py"))
    endpoint=f"https://api.github.com/repos/{repo}/actions/artifacts/{a.artifact_id}"
    with tempfile.TemporaryDirectory(prefix="burncloud-wan-candidate-") as t:
        raw=Path(t)/"raw.zip"
        rb["fetch_exact"](endpoint,token,str(a.artifact_id),str(a.source_run),a.zip_sha,raw)
        ctx=verify_candidate_zip(raw,a.zip_sha,a.source,a.source_run,a.artifact_id,a.out,root,repo_id,workflow_run,attempt,a.mode)
    w.write_new(a.context,w.encode(ctx))
    print("Exact original CPU candidate and matching source scripts verified.")


def main():
    p=argparse.ArgumentParser(description=__doc__);sub=p.add_subparsers(dest="action",required=True)
    s=sub.add_parser("authorize");s.add_argument("--source",required=True);s.add_argument("--cwd",type=Path,default=Path("."))
    s=sub.add_parser("retrieve");s.add_argument("--source",required=True);s.add_argument("--source-run",type=int,required=True)
    s.add_argument("--artifact-id",type=int,required=True);s.add_argument("--zip-sha",required=True);s.add_argument("--out",type=Path,required=True)
    s.add_argument("--context",type=Path,required=True);s.add_argument("--script-root",type=Path,required=True);s.add_argument("--mode",choices=("direct","relay"),required=True)
    a=p.parse_args()
    if a.action=="authorize":
        j=authorize_request(a.source,a.cwd)
        print("enabled="+str(j is not None).lower())
        if j:print("mode="+j["mode"])
    else:retrieve(a)

if __name__=="__main__":
    try:main()
    except (OSError,ValueError,subprocess.SubprocessError,zipfile.BadZipFile,tarfile.TarError):
        raise SystemExit("WAN candidate authorization or integrity rejected.") from None
