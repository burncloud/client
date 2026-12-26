#!/usr/bin/env python3
"""Independently verify sender/receiver reports and distinct hosted kernels."""
import argparse,json,math
from pathlib import Path
import wan_ticket as w


def verify(ctx,first,second,receiver,hosted=True):
    w.context(ctx)
    w.need(all(type(r.get("schema")) is int and r["schema"]==1 and r.get("context")==ctx for r in (first,second,receiver)),"report context mismatch")
    w.need(set(first)==set(second)=={"schema","context","slot","kernel","source"} and set(receiver)=={"schema","context","kernel","receiver"} and type(first.get("slot")) is int and type(second.get("slot")) is int and first["slot"]==1 and second["slot"]==2,"source slot or envelope mismatch")
    kernels=[r.get("kernel") for r in (first,second,receiver)]
    w.need(all(isinstance(k,str) and w.HEX64.fullmatch(k) for k in kernels),"missing kernel evidence")
    if hosted:w.need(ctx["run"]>0 and len(set(kernels))==3,"distinct hosted kernels not proved")
    else:w.need(ctx["run"]==0 and ctx["mode"]=="direct","local scope cannot report WAN")
    senders=[first["source"],second["source"]];r=receiver["receiver"]
    w.need(all(s.get("share_revoked") is True and s["binary_sha256"]==ctx["binary_sha256"] and
               s["version"]=="0.3.2" and s["weight_sha256"]==ctx["weight_sha256"] and s["mode"]==ctx["mode"] and type(s["size"]) is int and s["size"]==ctx["weight_size"] and isinstance(s["local_node_id"],str) and w.HEX64.fullmatch(s["local_node_id"]) and s["upload_limit_bps"]==8*1024**2 and type(s["hold_seconds"]) in (int,float) and math.isfinite(s["hold_seconds"]) and 0<=s["hold_seconds"]<=721 and type(s.get("uploaded_application_bytes")) is int and s["uploaded_application_bytes"]>=0 for s in senders),"source proof inconsistent")
    w.need(r["binary_pin_verified"] is True and r["binary_sha256"]==ctx["binary_sha256"] and r["weight_sha256"]==ctx["weight_sha256"]
           and r["version"]=="0.3.2" and r["mode"]==ctx["mode"] and type(r["min_sources"]) is int and r["min_sources"]==2 and
           all(type(r[k]) is int for k in ("size","peer_bytes","origin_bytes","reused_bytes")) and r["size"]==r["peer_bytes"]==ctx["weight_size"] and
           r["origin_bytes"]==r["reused_bytes"]==0 and r["verified"] is True,"receiver proof inconsistent")
    contrib=r["sources"];ids={s["local_node_id"] for s in senders}
    w.need(len(ids)==len(contrib)==2 and {s["node_id"] for s in contrib}==ids,"source identities do not match")
    sent={s["local_node_id"]:s["uploaded_application_bytes"] for s in senders}
    for s in contrib:
        q=s["sampled_route_bytes"]
        w.need(type(s["bytes"]) is int and 0<s["bytes"]<=sent[s["node_id"]] and set(q)=={"direct","relay","unknown"} and
               all(type(v) is int and v>=0 for v in q.values()) and sum(q.values())==s["bytes"],"source bytes not conserved")
        observed="mixed" if q["direct"] and q["relay"] else "unknown" if q["unknown"] else "direct" if q["direct"] else "relay"
        w.need(s.get("route")==observed and s.get("last_route") in q and q[s["last_route"]]>0,"sampled route label mismatch")
        if ctx["mode"]=="direct":w.need(q["relay"]==0,"relay disallowed")
    w.need(sum(s["bytes"] for s in contrib)==ctx["weight_size"],"receiver transfer bytes not conserved")
    elapsed=r["elapsed_seconds"];goodput=r["application_goodput_mib_s"]
    w.need(type(elapsed) in (int,float) and math.isfinite(elapsed) and elapsed>0 and
           type(goodput) in (int,float) and math.isfinite(goodput) and goodput>0 and
           abs(ctx["weight_size"]/1024**2/elapsed-goodput)<=max(.02, goodput*.01),"timing/goodput inconsistent")
    return {"result":"pass","context":ctx,"hosted_three_distinct_kernels":hosted,"kernel_count":len(set(kernels)),
            "source_grants_revoked":True,"verified_peer_bytes":ctx["weight_size"],"origin_bytes":0,"reused_bytes":0,
            "receiver_application_goodput_mib_s":r["application_goodput_mib_s"],"sampled_sources":contrib,
            "scope":("three distinct hosted Linux runner kernels, verified cold two-source traffic; route samples are not wire accounting, "
                     "geography/operators/NAT/Xunlei, physical GPU and production SLA unproved." if hosted else
                     "same-host Linux CPU local transport smoke only, no WAN or hosted-runner claim.")}


def main():
    p=argparse.ArgumentParser();p.add_argument("--context",type=Path,required=True)
    p.add_argument("--source1",type=Path,required=True);p.add_argument("--source2",type=Path,required=True);p.add_argument("--receiver",type=Path,required=True)
    p.add_argument("--report",type=Path,required=True);p.add_argument("--local-only",action="store_true");a=p.parse_args()
    ctx=w.context(w.parse(w.read_file(a.context,w.MAX_JSON)));reports=[w.parse(w.read_file(x,96*1024)) for x in (a.source1,a.source2,a.receiver)]
    result=verify(ctx,*reports,hosted=not a.local_only);w.write_new(a.report,w.encode(result));print(json.dumps(result,indent=2))

if __name__=="__main__":
    try:main()
    except (ValueError,OSError,KeyError,TypeError):raise SystemExit("WAN result incomplete; do not claim hosted transfer.") from None
