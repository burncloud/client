#!/usr/bin/env python3
"""Draft acceptance contract for the opt-in Node loopback Router worker.

Uses a separately verified candidate manifest and fixed real chat GGUF; no
Router/Postgres instance, no remote nodes, no credentials outside the temporary
directory, no Internet or customer data. The old candidate is expected to fail
at the explicit opt-in listener check, not to fake readiness.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import http.client
import os
from pathlib import Path
import re
import runpy
import secrets
import tempfile
import time
import urllib.error
import urllib.request

ALIAS = "worker-chat:latest"
CHAT_SHA = "f535f83ec568d040f88ddc04a199fa6da90923bbb41d4dcaed02caa924d6ef57"
PATH = "/v1/chat/completions"
HELPER = Path(__file__).resolve().with_name("test-runtime-resilience.py")
if not HELPER.exists():
    HELPER = Path(__file__).resolve().parent.parent / "burncloud-node/scripts/test-runtime-resilience.py"
BASE = runpy.run_path(str(HELPER))
require = BASE["require"]


def send(base, path, body=None, key=None, headers=None, stream=False):
    hdr = {"Content-Type": "application/json", **(headers or {})}
    if key is not None:
        hdr["Authorization"] = "Bearer " + key
    req = urllib.request.Request(base + path, data=json.dumps(body).encode()
                                 if body is not None else None, headers=hdr)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=120) as response:
            return response.status, response.read().decode() if stream else json.load(response)
    except urllib.error.HTTPError as exc:
        with exc:
            raw = exc.read()
        try:
            return exc.code, json.loads(raw)
        except (ValueError, UnicodeError):
            return exc.code, None


def wait_state(server, check, seconds=20):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        state = server.checked("/api/admission")
        if check(state):
            return state
        time.sleep(.02)
    raise RuntimeError("actual admission state not observed")


def locate_worker(server):
    deadline = time.monotonic() + 5
    log = server.root / f"server-{server.generation}.log"
    while time.monotonic() < deadline:
        require(server.proc.poll() is None, "opt-in daemon exited")
        match = re.search(r"BurnCloud Worker [^\n]*http://127\.0\.0\.1:[0-9]+", log.read_text(errors="replace"))
        if match:
            found = re.search(r"http://127\.0\.0\.1:[0-9]+", match.group()).group()
            require(found != server.base, "Worker and owner API share the same unauthenticated listener")
            return found
        time.sleep(.1)
    raise AssertionError("opt-in authenticated Worker listener not present")


def duplicate_auth(worker,key):
    host,port=worker.removeprefix("http://").split(":")
    conn=http.client.HTTPConnection(host,int(port),timeout=10)
    try:
        conn.putrequest("GET","/v1/models")
        conn.putheader("Authorization","Bearer "+key)
        conn.putheader("Authorization","Bearer "+key)
        conn.endheaders()
        response=conn.getresponse()
        response.read()
        return response.status
    finally:
        conn.close()


def rejected_start(server):
    try:
        server.start()
    except AssertionError:
        require(server.proc.poll() is not None and server.proc.returncode != 0,
                "invalid configuration did not fail closed")
    else:
        raise AssertionError("invalid Worker configuration silently opened daemon")
    finally:
        server.stop()


def ready(worker, key, expected=True):
    code, data = send(worker, "/v1/models", key=key)
    require(code == 200 and data.get("ready") is expected, "unexpected authenticated readiness")
    if expected:
        require(isinstance(data.get("data"), list) and len(data["data"]) == 1
                and data["data"][0]["id"] == ALIAS, "Router exact alias predicate failed")
        # Same predicate as e41477268d relay-http/src/lib.rs; not live Router execution.
    return data


def payload(tokens=16, stream=False):
    return {"model": ALIAS, "messages": [{"role":"user","content":"What is the capital of France?"}],
            "max_tokens":tokens,"stream":stream}


def assert_meter(usage):
    require(usage["prompt_tokens_details"] == {"cached_tokens":0,"audio_tokens":0},
            "missing or unsupported shared prompt accounting")
    require(usage["completion_tokens_details"] == {
                "reasoning_tokens":0,"audio_tokens":0,
                "accepted_prediction_tokens":0,"rejected_prediction_tokens":0},
            "missing or unsupported shared completion accounting")


def assert_real(response):
    code, data = response
    require(code == 200 and data["model"] == ALIAS, "inference or alias mismatch")
    usage = data["usage"]
    assert_meter(usage)
    require(usage["prompt_tokens"] > 0 and usage["completion_tokens"] > 0
            and usage["total_tokens"] == usage["prompt_tokens"] + usage["completion_tokens"],
            "missing real usage")
    require(isinstance(data["choices"][0]["message"]["content"], str), "missing chat choice")
    return usage["total_tokens"]


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    for name in ("binary","manifest","chat"):
        cli.add_argument("--"+name, type=Path, required=True)
    cli.add_argument("--report", type=Path, required=True)
    args = cli.parse_args()
    for name in ("binary","manifest","chat"):
        setattr(args, name, getattr(args,name).resolve(strict=True))
    identity = json.loads(args.manifest.read_text())
    require(identity["packaging_tree"] == "clean"
            and re.fullmatch("[0-9a-f]{40}",identity["source_sha"])
            and re.fullmatch("[0-9a-f]{64}",identity["archive_sha256"])
            and re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+",identity["version"])
            and isinstance(identity["ci_run_id"],str) and identity["ci_run_id"].isdecimal(),
            "invalid candidate identity")
    require(BASE["file_sha"](args.binary) == identity["binary_sha256"]
            and BASE["file_sha"](args.chat) == CHAT_SHA, "candidate or weights mismatch")
    report = {"source_sha":identity["source_sha"],"binary_sha256":identity["binary_sha256"],
              "ci_run_id":identity["ci_run_id"],"version":identity["version"],
              "archive_sha256":identity["archive_sha256"],"weight_sha256":CHAT_SHA,"passed":False,
              "scope":"same-host real CPU Worker contract; not actual Router, WAN, GPU or production"}
    require(not args.report.exists(), "report already exists")
    try:
        with tempfile.TemporaryDirectory(prefix="burncloud-worker-contract-") as tmp:
            root=Path(tmp)
            server=BASE["Server"](args.binary,root,2)
            key=secrets.token_hex(32)
            key_file=root/"worker.key"
            fd=os.open(key_file,os.O_WRONLY|os.O_CREAT|os.O_EXCL,0o600)
            with os.fdopen(fd,"w") as out:
                out.write(key+"\n")
            try:
                runtime=server.start()
                require(runtime["gpu_offload_supported"] is False,"CPU-only contract")
                server.install(ALIAS,args.chat,CHAT_SHA)
                require("ready" not in server.checked("/v1/models"),"ordinary catalog changed")
                server.stop()
                server.env.update(BURNCLOUD_WORKER_PORT="0",BURNCLOUD_WORKER_MODEL=ALIAS,
                                  BURNCLOUD_WORKER_SHA256="sha256:"+CHAT_SHA,
                                  BURNCLOUD_WORKER_KEY_FILE=str(key_file),
                                  BURNCLOUD_WORKER_MAX_TOKENS="512")
                saved=server.env.pop("BURNCLOUD_WORKER_KEY_FILE")
                rejected_start(server)
                server.env["BURNCLOUD_WORKER_KEY_FILE"]=saved
                if os.name=="posix":
                    key_file.chmod(0o644)
                    rejected_start(server)
                    key_file.chmod(0o600)
                server.env["BURNCLOUD_WORKER_SHA256"]="sha256:"+"0"*64
                server.start()
                worker=locate_worker(server)
                ready(worker,key,False)
                status,_=server.request("/api/worker/consent",{"accepting_shared_work":True})
                require(status==503,"wrong weight pin accepted")
                ready(worker,key,False)
                server.stop()
                server.env["BURNCLOUD_WORKER_SHA256"]="sha256:"+CHAT_SHA
                server.start()
                worker=locate_worker(server)
                ready(worker,key,False)
                require(send(worker,PATH,payload(),key=key)[0] == 503,
                        "shared jobs admitted before explicit owner consent")
                require(server.checked("/api/worker/consent")["accepting_shared_work"] is False,
                        "shared enrollment must default closed")
                server.checked("/api/worker/consent",{"accepting_shared_work":True})
                ready(worker,key)
                require(send(worker,"/v1/models")[0] == 401,"missing authentication accepted")
                require(send(worker,"/v1/models",key="missing-"+key)[0] == 401,"wrong authentication accepted")
                require(duplicate_auth(worker,key)==401,"duplicate authentication accepted")
                require(send(worker,"/v1/models",key=key,headers={"Host":"invalid.example"})[0] == 403,
                        "non-local Host accepted")
                require(send(worker,"/v1/models",key=key,headers={"Origin":"https://invalid.example"})[0] == 403,
                        "foreign Origin accepted")
                require(send(worker,"/api/admission",{"accepting_new_work":False},key=key)[0] == 404,
                        "owner control exposed on Worker")
                require(send(worker,"/api/tags",key=key)[0] == 404,"model catalog exposed")
                require(send(worker,PATH,{**payload(),"model":"other:latest"},key=key)[0] == 400,
                        "unconfigured model accepted")
                for field,value in (("keep_alive",0),("options",{"num_gpu":10000}),
                                    ("system","override"),("max_tokens",513)):
                    require(send(worker,PATH,{**payload(),field:value},key=key)[0] == 400,
                            "disallowed field or cap accepted: "+field)
                for tier in ("priority", "flex", "auto", None, False):
                    require(send(worker,PATH,{**payload(),"service_tier":tier},key=key)[0]==400,
                            "unsupported service tier accepted")
                tokens=assert_real(send(worker,PATH,{**payload(),"service_tier":"default"},key=key))
                sse=payload(16,True)
                sse["service_tier"]="default"
                sse["stream_options"]={"include_usage":True}
                status,raw=send(worker,PATH,sse,key=key,stream=True)
                require(status==200 and "data: [DONE]" in raw,"invalid real SSE")
                frames=[json.loads(line[6:]) for line in raw.splitlines()
                        if line.startswith("data: ") and line!="data: [DONE]"]
                usage_frames=[frame["usage"] for frame in frames if isinstance(frame.get("usage"),dict)]
                require(len(usage_frames)==1 and usage_frames[0].get("total_tokens",0)>0,
                        "missing or duplicate SSE usage")
                assert_meter(usage_frames[0])
                initial=wait_state(server,lambda s:s["state"]["active"]==0 and s["state"]["queued"]==0)
                long=payload(512)
                long["messages"][0]["content"]="List the integers from 1 to 500, separated by commas. Start with 1, 2, 3,"
                with ThreadPoolExecutor(max_workers=2) as pool:
                    first=pool.submit(send,worker,PATH,long,key)
                    wait_state(server,lambda s:s["state"]["active"]==1)
                    second=pool.submit(send,worker,PATH,payload(32),key)
                    wait_state(server,lambda s:s["state"]["queued"]==1)
                    server.checked("/api/admission",{"accepting_new_work":False})
                    ready(worker,key,False)
                    require(send(worker,PATH,payload(),key=key)[0]==503,
                            "new remote work admitted during owner pause")
                    tokens+=assert_real(first.result(timeout=120))+assert_real(second.result(timeout=120))
                drained=wait_state(server,lambda s:s["drained"])
                require(drained["state"]["accepted"]==initial["state"]["accepted"]+2
                        and drained["state"]["completed"]==initial["state"]["completed"]+2,
                        "owner pause canceled or charged a rejected inference")
                server.checked("/api/admission",{"accepting_new_work":True})
                ready(worker,key,False)
                require(send(worker,PATH,payload(),key=key)[0] == 503,
                        "local resume silently re-enabled shared work")
                server.checked("/api/worker/consent",{"accepting_shared_work":True})
                ready(worker,key)
                tokens+=assert_real(send(worker,PATH,payload(),key=key))
                # Reboot while explicitly paused. Existing local API reopens as
                # documented, but separate shared eligibility must fail closed.
                server.checked("/api/worker/consent",{"accepting_shared_work":False})
                ready(worker,key,False)
                server.stop()
                server.start()
                worker=locate_worker(server)
                require(server.checked("/api/admission")["state"]["accepting_new_work"],
                        "existing local restart semantics changed")
                ready(worker,key,False)
                require(send(worker,PATH,payload(),key=key)[0] == 503,
                        "restarted paused Worker silently accepted shared work")
                require(server.checked("/api/worker/consent")["accepting_shared_work"] is False,
                        "shared consent did not fail closed on reboot")
                server.checked("/api/worker/consent",{"accepting_shared_work":True})
                ready(worker,key)
                tokens+=assert_real(send(worker,PATH,payload(),key=key))
                server.checked("/api/generate",{"model":ALIAS,"keep_alive":0,"stream":False})
                ready(worker,key,False)
                require(server.checked("/api/worker/consent")["accepting_shared_work"] is False,
                        "explicit local unload failed to revoke shared consent")
                require(send(worker,PATH,payload(),key=key)[0]==503,"evicted shared model accepted")
                server.checked("/api/generate",{"model":ALIAS,"keep_alive":"5m","stream":False})
                ready(worker,key,False)
                require(send(worker,PATH,payload(),key=key)[0]==503,"local preload re-enabled shared work")
                server.checked("/api/worker/consent",{"accepting_shared_work":True})
                ready(worker,key)
                # Change the configured manifest with same weight; old verified setup
                # must not silently continue under altered template/parameters.
                server.checked("/api/create",{"model":ALIAS,"from":ALIAS,
                                              "system":"changed owner configuration","stream":False})
                ready(worker,key,False)
                require(send(worker,PATH,payload(),key=key)[0]==503,"changed manifest accepted")
                require("ready" not in server.checked("/v1/models"),"normal local catalog altered")
                report.update(passed=True,actual_completed_tokens_subset=tokens,
                              checks=["partial/non-private key config and wrong weight pin refused","separate opt-in listener","exact alias","auth incl duplicate","local-only",
                                      "no management routes","bounded input","Router default tier real JSON/SSE with exact meter details; non-default rejected",
                                      "actual active+queued owner pause/drain/resume","explicit shared consent",
                                      "paused restart stays unavailable","explicit unload revokes, local preload cannot reopen","manifest drift"])
            finally:
                server.stop()
                # Never record the key or raw environment/config in evidence.
                for log in root.glob("server-*.log"):
                    require(key not in log.read_text(errors="replace"),"key leaked to runtime log")
    except Exception as exc:
        # Error classes and controlled assertion texts only; no secret or raw payload.
        report["failure"] = type(exc).__name__ + ": " + (str(exc) if isinstance(exc,AssertionError) else "test error")
        raise
    finally:
        args.report.write_text(json.dumps(report,indent=2)+"\n")


if __name__=="__main__":
    main()
