#!/usr/bin/env python3
"""Bounded local source process control and private receiver execution.

Management endpoints remain loopback. Source holds are capped at twelve
minutes. Recorded process ID/start time are verified with a Linux pidfd
before cleanup. Reports contain only redacted actual benchmark data and a
run-salted kernel boot hash, not private tickets, addresses or credentials.
"""
import argparse,hashlib,json,os,re,select,signal,subprocess,tempfile,time
from pathlib import Path
import wan_ticket as w


def sha(path):
    with path.open("rb") as f:return hashlib.file_digest(f,"sha256").hexdigest()


def kernel_hash(ctx):
    boot=Path("/proc/sys/kernel/random/boot_id").read_text().strip()
    w.need(re.fullmatch(r"[0-9a-f-]{36}",boot),"kernel boot identity unavailable")
    return w.digest(w.encode({"run":ctx["run"],"attempt":ctx["attempt"],"candidate_source":ctx["candidate_source"],"boot":boot}))


def process_start(pid):
    # comm may include spaces and ')' so split after the final delimiter.
    raw=Path(f"/proc/{pid}/stat").read_text()
    fields=raw[raw.rfind(")")+2:].split()
    w.need(len(fields)>19,"process start identity unavailable")
    return fields[19]


def safe_source_start(ctx,binary,fixture,sender,source_dir):
    w.need(sha(binary)==ctx["binary_sha256"] and sha(fixture)==ctx["weight_sha256"] and fixture.stat().st_size==ctx["weight_size"],"source binary/fixture mismatch")
    w.mkdir(source_dir)
    command=["python3",str(sender.resolve(strict=True)),"--binary",str(binary.resolve(strict=True)),
             "--binary-sha256",ctx["binary_sha256"],"--fixture",str(fixture.resolve(strict=True)),
             "--sha256",ctx["weight_sha256"],"--mode",ctx["mode"],"--ticket-file",str(source_dir/"ticket"),
             "--report",str(source_dir/"raw-report.json"),"--hold-seconds","720","--upload-bps",str(8*1024**2)]
    with (source_dir/"private.log").open("xb") as log:
        os.chmod(source_dir/"private.log",0o600)
        proc=subprocess.Popen(command,stdin=subprocess.DEVNULL,stdout=log,stderr=log,start_new_session=True)
    try:
        identity={"pid":proc.pid,"start":process_start(proc.pid),"kernel":kernel_hash(ctx),"context":ctx}
        w.write_new(source_dir/"process.json",w.encode(identity))
        deadline=time.monotonic()+45
        while time.monotonic()<deadline:
            w.need(proc.poll() is None,"source exited before readiness")
            if (source_dir/"ticket").is_file():
                w.validate_ticket(w.read_file(source_dir/"ticket",w.MAX_TICKET+1,private=True).removesuffix(b"\n"))
                print("Authorized isolated source is ready; no ticket logged.")
                return
            time.sleep(.1)
        raise ValueError("source preparation timed out")
    except BaseException:
        if proc.poll() is None:
            proc.terminate()
            try:proc.wait(timeout=15)
            except subprocess.TimeoutExpired:proc.kill();proc.wait()
        raise


def stop_source(ctx,source_dir,slot,report):
    w.check_slot(slot);w.private_dir(source_dir)
    identity=w.parse(w.read_file(source_dir/"process.json",w.MAX_JSON,private=True))
    w.need(set(identity)=={"pid","start","kernel","context"} and identity["context"]==ctx and
           identity["kernel"]==kernel_hash(ctx) and type(identity["pid"]) is int and identity["pid"]>1,"source process identity mismatch")
    pid=identity["pid"]
    try:fd=os.pidfd_open(pid)
    except ProcessLookupError:fd=None
    if fd is not None:
        try:
            # A reused PID must never be terminated.
            try:actual=process_start(pid)
            except FileNotFoundError:actual=None
            if actual is not None and actual==identity["start"]:
                try:signal.pidfd_send_signal(fd,signal.SIGTERM)
                except ProcessLookupError:pass
                poll=select.poll();poll.register(fd,select.POLLIN)
                w.need(bool(poll.poll(20000)),"source graceful stop did not finish before bound")
            elif actual is not None:
                w.need((source_dir/"raw-report.json").exists(),"source PID was reused without previous report")
        finally:os.close(fd)
    raw=w.parse(w.read_file(source_dir/"raw-report.json",96*1024))
    w.need(raw.get("share_revoked") is True and not (source_dir/"ticket").exists() and raw.get("binary_sha256")==ctx["binary_sha256"] and raw.get("weight_sha256")==ctx["weight_sha256"],"source grant not confirmed revoked or wrong candidate")
    w.need(isinstance(raw.get("local_node_id"),str) and w.HEX64.fullmatch(raw["local_node_id"]),"source identity absent")
    w.write_new(report,w.encode({"schema":1,"context":ctx,"slot":slot,"kernel":identity["kernel"],"source":raw}))
    print("Exact source stopped; private grant revoked.")


def receive(ctx,binary,receiver,public,private,bundle1,bundle2,report):
    w.need(sha(binary)==ctx["binary_sha256"],"receiver candidate mismatch")
    t1=w.open_ticket(ctx,public,private,bundle1,1);t2=w.open_ticket(ctx,public,private,bundle2,2)
    w.need(t1!=t2,"duplicate capability")
    with tempfile.TemporaryDirectory(prefix="burncloud-wan-receive-") as t:
        result=Path(t)/"result.json"
        cmd=["python3",str(receiver.resolve(strict=True)),"--binary",str(binary.resolve(strict=True)),
             "--binary-sha256",ctx["binary_sha256"],"--sha256",ctx["weight_sha256"],"--size",str(ctx["weight_size"]),
             "--mode",ctx["mode"],"--min-sources","2","--deadline","120","--report",str(result)]
        p=subprocess.run(cmd,input=(t1+"\n"+t2+"\n").encode(),stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,timeout=145)
        w.need(p.returncode==0,"receiver benchmark failed")
        raw=w.parse(w.read_file(result,96*1024))
    w.need(raw.get("binary_pin_verified") is True and raw.get("binary_sha256")==ctx["binary_sha256"] and
           raw.get("weight_sha256")==ctx["weight_sha256"] and raw.get("peer_bytes")==ctx["weight_size"] and
           raw.get("origin_bytes")==raw.get("reused_bytes")==0 and raw.get("verified") is True and
           len(raw.get("sources",[]))==2,"receiver cold peer-only proof incomplete")
    w.write_new(report,w.encode({"schema":1,"context":ctx,"kernel":kernel_hash(ctx),"receiver":raw}))
    print("Actual cold two-source receipt verified; no decrypted capability logged.")


def main():
    p=argparse.ArgumentParser(description=__doc__);s=p.add_subparsers(dest="action",required=True)
    for action in ("start","stop","receive"):
        q=s.add_parser(action);q.add_argument("--context",type=Path,required=True)
        if action!="receive":q.add_argument("--source-dir",type=Path,required=True)
        if action!="stop":q.add_argument("--binary",type=Path,required=True)
        if action=="start":q.add_argument("--fixture",type=Path,required=True);q.add_argument("--sender",type=Path,required=True)
        if action=="stop":q.add_argument("--slot",type=int,required=True);q.add_argument("--report",type=Path,required=True)
        if action=="receive":
            for name in ("receiver","public","private","bundle1","bundle2","report"):q.add_argument("--"+name,type=Path,required=True)
    a=p.parse_args();ctx=w.context(w.parse(w.read_file(a.context,w.MAX_JSON)))
    if a.action=="start":safe_source_start(ctx,a.binary,a.fixture,a.sender,a.source_dir)
    elif a.action=="stop":stop_source(ctx,a.source_dir,a.slot,a.report)
    else:receive(ctx,a.binary,a.receiver,a.public,a.private,a.bundle1,a.bundle2,a.report)

if __name__=="__main__":
    try:main()
    except (ValueError,OSError,subprocess.SubprocessError):
        raise SystemExit("Bounded WAN host operation rejected; no capability or credential logged.") from None
