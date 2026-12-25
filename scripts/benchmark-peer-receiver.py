#!/usr/bin/env python3
"""Measure authorized GGUF P2P delivery on a fresh local receiver (no registry).

The source tickets are read from stdin. Only SHA-256, timing, verified-byte
counts and sampled route categories appear in the report. The caller owns the
source authorization and network access. Direct is default; relay is opt-in.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import queue
import subprocess
import tempfile
import threading
import time
import urllib.request


def request(host, path, data=None, timeout=5):
    encoded = None if data is None else json.dumps(data).encode()
    req = urllib.request.Request(host + path, data=encoded,
                                 headers={"Content-Type": "application/json"})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=timeout) as response:
        return json.load(response)


def validate_sources(stats, size, minimum, maximum, mode):
    # A successful local import does not by itself establish
    # multi-source delivery. Require observed byte conservation and
    # the caller's requested minimum number of positive contributors.
    sources = stats.get("sources")
    if (stats.get("status") != "success" or stats.get("total") != size
            or stats.get("completed") != size
            or any(type(stats.get(k)) is not int for k in ("total", "completed", "peers"))
            or not isinstance(sources, list)
            or not minimum <= len(sources) <= maximum
            or stats.get("peers") != len(sources)):
        raise RuntimeError("not enough verified sources or invalid final transfer state")
    node_ids = set()
    contributed = 0
    for source in sources:
        if not isinstance(source, dict):
            raise RuntimeError("invalid contributor record")
        node = source.get("node_id")
        amount = source.get("bytes")
        sampled = source.get("sampled_route_bytes")
        if (not isinstance(node, str) or not re.fullmatch(r"[0-9a-f]{64}", node) or node in node_ids
                or type(amount) is not int or amount <= 0
                or not isinstance(sampled, dict) or set(sampled) != {"direct", "relay", "unknown"}
                or any(type(n) is not int or n < 0 for n in sampled.values())
                or sum(sampled.values()) != amount
                or (mode == "direct" and sampled["relay"] != 0)):
            raise RuntimeError("invalid contributor or sampled byte accounting")
        if sampled["direct"] and sampled["relay"]:
            observed = "mixed"
        elif sampled["unknown"]:
            observed = "unknown"
        elif sampled["direct"]:
            observed = "direct"
        else:
            observed = "relay"
        last = source.get("last_route")
        if (source.get("route") != observed or not isinstance(last, str)
                or last not in sampled or not sampled[last]):
            raise RuntimeError("route label differs from observed byte samples")
        node_ids.add(node)
        contributed += amount
    if contributed != size:
        raise RuntimeError("verified contributor bytes do not conserve total")
    return sources


def main():
    import sys
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary", required=True, type=Path)
    p.add_argument("--binary-sha256", help="independently verified receiver binary SHA-256")
    p.add_argument("--sha256", required=True)
    p.add_argument("--size", required=True, type=int)
    p.add_argument("--mode", choices=("direct", "relay"), default="direct")
    p.add_argument("--min-sources", type=int, default=1, help="minimum distinct peers contributing verified bytes")
    p.add_argument("--deadline", type=int, default=1800)
    p.add_argument("--poll-ms", type=int, default=100)
    p.add_argument("--report", required=True, type=Path)
    args = p.parse_args()
    if not re.fullmatch(r"[0-9a-f]{64}", args.sha256) or args.size <= 0 or not 1 <= args.deadline <= 86400 or not 50 <= args.poll_ms <= 10000 or not 1 <= args.min_sources <= 32:
        p.error("invalid digest, size, deadline or poll interval")
    binary = args.binary.resolve(strict=True)
    if args.report.exists():
        p.error("refusing to overwrite report")
    with binary.open("rb") as f:
        build_hash = hashlib.file_digest(f, "sha256").hexdigest()
    if args.binary_sha256 is not None and (
            not re.fullmatch(r"[0-9a-f]{64}", args.binary_sha256)
            or build_hash != args.binary_sha256):
        p.error("receiver binary SHA-256 mismatch")
    # Avoid command-line exposure. Do not print exception details carrying tickets.
    raw = sys.stdin.read(1024 * 1024 + 1)
    if len(raw) > 1024 * 1024:
        p.error("ticket input is too large")
    tickets = [line.strip() for line in raw.splitlines() if line.strip() and not line.lstrip().startswith("#")]
    del raw
    if not args.min_sources <= len(tickets) <= 32 or any(not t.startswith(("burncloud1_", "olama1_")) for t in tickets):
        p.error("expected enough authorized peer tickets on stdin")
    with tempfile.TemporaryDirectory(prefix="burncloud-wan-receiver-") as temp:
        root = Path(temp)
        env = {"HOME": str(root), "PATH": str(root), "BURNCLOUD_MODELS": str(root / "models"),
               "BURNCLOUD_REGISTRY": "off", "BURNCLOUD_HOST": "127.0.0.1:0", "BURNCLOUD_P2P": args.mode}
        with subprocess.Popen([str(binary), "serve"], stderr=subprocess.PIPE,
                              stdout=subprocess.DEVNULL, env=env, text=True) as proc:
            try:
                # Startup prints the randomized loopback URL. Never expose the management API.
                ready = queue.Queue(maxsize=1)
                def drain():
                    found = False
                    for line in proc.stderr:
                        match = re.search(r"http://127\.0\.0\.1:[0-9]+", line)
                        if not found and match:
                            found = True
                            ready.put(match.group(0))
                    if not found:
                        ready.put(None)
                threading.Thread(target=drain, daemon=True).start()
                try:
                    host = ready.get(timeout=15)
                except queue.Empty:
                    raise RuntimeError("receiver startup timed out") from None
                if not host:
                    raise RuntimeError("receiver did not start on a loopback address")
                runtime = request(host, "/api/runtime")
                if runtime.get("product") != "BurnCloud Node":
                    raise RuntimeError("unexpected runtime")
                result = {}
                done = threading.Event()
                start = time.monotonic()
                first_verified = None
                def transfer():
                    try:
                        result["response"] = request(host, "/api/p2p/fetch", {"model":"wan-benchmark", "tickets":tickets,"stream":False}, timeout=args.deadline)
                    except Exception:
                        result["error"] = "peer fetch failed; no benchmark report written"
                    finally:
                        done.set()
                worker = threading.Thread(target=transfer, daemon=True)
                worker.start()
                while not done.wait(args.poll_ms / 1000):
                    stats = request(host, "/api/p2p")
                    tasks = stats.get("active") or []
                    if isinstance(tasks, dict):
                        tasks = [tasks]
                    if any(t.get("peer_bytes", 0) > 0 for t in tasks) and first_verified is None:
                        first_verified = round((time.monotonic() - start) * 1000)
                    if time.monotonic() - start > args.deadline:
                        raise RuntimeError("deadline exceeded")
                worker.join()
                elapsed = time.monotonic() - start
                if result.get("error") or result.get("response", {}).get("status") != "success":
                    raise RuntimeError("transfer did not report success")
                stats = request(host, "/api/p2p")["last"]
                env["BURNCLOUD_HOST"] = host
                verify = json.loads(subprocess.check_output([str(binary), "deploy", "wan-benchmark", "--offline", "--verify-only", "--json"], env=env, text=True, timeout=120, stderr=subprocess.DEVNULL))
                if verify.get("digest") != "sha256:" + args.sha256 or verify.get("size") != args.size or not verify.get("verified"):
                    raise RuntimeError("final weight pin mismatch")
                if stats.get("peer_bytes") != args.size or stats.get("origin_bytes") != 0 or stats.get("reused_bytes") != 0:
                    raise RuntimeError("not a cold peer-only transfer")
                if stats.get("digest") != "sha256:" + args.sha256:
                    raise RuntimeError("transfer stats weight digest mismatch")
                validate_sources(stats, args.size, args.min_sources, len(tickets), args.mode)
                data = {"version":runtime.get("version"),"binary_sha256":build_hash,
                        "binary_pin_verified":args.binary_sha256 is not None,"mode":args.mode,"weight_sha256":args.sha256,"size":args.size,
                        "elapsed_seconds":round(elapsed,3),"application_goodput_mib_s":round(args.size / (1024**2) / elapsed,3),
                        "first_verified_piece_observed_ms":first_verified,"poll_ms":args.poll_ms,
                        "peer_bytes":stats["peer_bytes"],"origin_bytes":stats["origin_bytes"],"reused_bytes":stats["reused_bytes"],"min_sources":args.min_sources,
                        "sources":stats.get("sources"),"retries":stats.get("retries"),"hedges":stats.get("hedges"),
                        "route_note":"completion-time route samples are not path-level wire byte accounting; first verified observation is not TTFB", "verified":True}
                with args.report.open("x", encoding="utf-8") as f:
                    json.dump(data,f,indent=2);f.write("\n")
                print(f"Verified cold peer-only transfer: {args.size} bytes, {elapsed:.2f}s; report {args.report}")
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try: proc.wait(timeout=10)
                    except subprocess.TimeoutExpired: proc.kill();proc.wait()


if __name__ == "__main__":
    main()
