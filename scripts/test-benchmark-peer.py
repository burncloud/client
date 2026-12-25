"""Loopback acceptance of the receiver tool using a verified public GGUF."""
import argparse
import contextlib
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading


@contextlib.contextmanager
def seed(root, name, binary, fixture, pin):
    home = root / name
    home.mkdir()
    env = {"HOME": str(home), "PATH": str(home), "BURNCLOUD_MODELS": str(home / "models"),
           "BURNCLOUD_REGISTRY": "off", "BURNCLOUD_P2P": "direct",
           "BURNCLOUD_P2P_UPLOAD_BPS": str(2 * 1024 * 1024), "BURNCLOUD_HOST": "127.0.0.1:0"}
    with subprocess.Popen([str(binary), "serve"], env=env, stderr=subprocess.PIPE,
                          text=True, stdout=subprocess.DEVNULL) as proc:
        try:
            line = proc.stderr.readline()
            assert " · http://127.0.0.1:" in line, "seed startup failed"
            env["BURNCLOUD_HOST"] = line.strip().split(" · ")[1].removesuffix("/ui")
            def drain():
                for _ in proc.stderr:
                    pass
            threading.Thread(target=drain, daemon=True).start()
            def cli(*args):
                return subprocess.check_output([str(binary), *args], env=env, text=True,
                                               stderr=subprocess.DEVNULL, timeout=120).strip()
            result = json.loads(cli("deploy", "test", "--file", str(fixture), "--offline",
                                    "--verify-only", "--sha256", pin, "--json"))
            assert result["verified"]
            yield cli("p2p", "share", "test")
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary", type=Path, required=True)
    p.add_argument("--fixture", type=Path, required=True)
    p.add_argument("--sha256", required=True)
    args = p.parse_args()
    binary, fixture = args.binary.resolve(strict=True), args.fixture.resolve(strict=True)
    with fixture.open("rb") as f:
        assert hashlib.file_digest(f, "sha256").hexdigest() == args.sha256
    with tempfile.TemporaryDirectory(prefix="node-benchmark-loopback-") as temp:
        root = Path(temp)
        receiver = Path(__file__).resolve().with_name("benchmark-peer-receiver.py")
        with seed(root, "a", binary, fixture, args.sha256) as a, seed(root, "b", binary, fixture, args.sha256) as b:
            report = root / "report.json"
            cmd = [sys.executable, str(receiver), "--binary", str(binary), "--sha256", args.sha256,
                   "--size", str(fixture.stat().st_size), "--deadline", "120", "--report", str(report)]
            subprocess.run(cmd, input=a+"\n"+b+"\n", text=True, check=True, timeout=180)
            data = json.loads(report.read_text())
            assert data["verified"] and data["mode"] == "direct" and data["first_verified_piece_observed_ms"] is not None
            assert data["peer_bytes"] == fixture.stat().st_size and data["origin_bytes"] == data["reused_bytes"] == 0
            assert len(data["sources"]) == 2 and sum(x["bytes"] for x in data["sources"]) == data["peer_bytes"]
            for source in data["sources"]:
                assert sum(source["sampled_route_bytes"].values()) == source["bytes"]
                assert source["sampled_route_bytes"]["relay"] == 0
            # A prior report must never be overwritten or interpreted as a fresh run.
            before = report.read_bytes()
            rejected = subprocess.run(cmd, input="", text=True, capture_output=True, timeout=10)
            assert rejected.returncode != 0 and report.read_bytes() == before
            print(json.dumps(data, sort_keys=True))
            print("PASS cold two-source peer-only benchmark harness (single-host loopback only)")


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Run with assertions enabled")
    main()
