"""Test pinned HTTPS, two QUIC senders and offline inference with a local GGUF."""
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import signal
import ssl
import subprocess
import sys
import tempfile
import threading
from contextlib import ExitStack, contextmanager

if len(sys.argv) != 2 or "BURNCLOUD_TEST_EMBED" not in os.environ:
    sys.exit("Set BURNCLOUD_TEST_EMBED and pass the path to the built burncloud executable")

BINARY = Path(sys.argv[1]).resolve(strict=True)
WEIGHT = Path(os.environ["BURNCLOUD_TEST_EMBED"]).resolve(strict=True)
SIZE = WEIGHT.stat().st_size
with WEIGHT.open("rb") as f:
    PIN = hashlib.file_digest(f, "sha256").hexdigest()


class Source(http.server.BaseHTTPRequestHandler):
    """A single HTTPS object with exact ranges, no registry or metadata API."""
    ranges = []

    def log_message(self, *args):
        pass

    def do_HEAD(self):
        self.send_response(200)
        self.send_header("Content-Length", str(SIZE))
        self.end_headers()

    def do_GET(self):
        match = re.fullmatch(r"bytes=(\d+)-(\d+)", self.headers.get("Range", ""))
        if not match or self.path != "/weights.gguf" or "Authorization" in self.headers:
            self.send_error(400)
            return
        start, end = map(int, match.groups())
        if not 0 <= start <= end < SIZE:
            self.send_error(416)
            return
        self.ranges.append((start, end))
        self.send_response(206)
        self.send_header("Content-Range", f"bytes {start}-{end}/{SIZE}")
        self.send_header("Content-Length", str(end - start + 1))
        self.end_headers()
        with WEIGHT.open("rb") as f:
            f.seek(start)
            self.wfile.write(f.read(end - start + 1))


@contextmanager
def https(root):
    # Trust the throwaway CA only inside child processes. No system changes.
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    key = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"]
    openssl("req", "-new", "-x509", *key, "-keyout", "ca.key", "-out", "ca.pem",
            "-subj", "/CN=Temporary test root", "-days", "1",
            "-addext", "basicConstraints=critical,CA:TRUE")
    openssl("req", "-new", *key, "-keyout", "host.key",
            "-out", "host.csr", "-subj", "/CN=127.0.0.1")
    (root / "ext").write_text("subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n")
    openssl("x509", "-req", "-in", "host.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-extfile", "ext", "-out", "host.pem", "-days", "1")
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(root / "host.pem", root / "host.key")
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Source) as server:
        server.socket = ctx.wrap_socket(server.socket, server_side=True)
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        try:
            yield f"https://127.0.0.1:{server.server_port}/weights.gguf"
        finally:
            server.shutdown()
            worker.join()


@contextmanager
def node(root, name):
    env = dict(PATH=str(root), HOME=str(root), BURNCLOUD_REGISTRY="off",
               BURNCLOUD_HOST="127.0.0.1:0", BURNCLOUD_MODELS=str(root / name),
               SSL_CERT_FILE=str(root / "ca.pem"), BURNCLOUD_P2P="direct",
               BURNCLOUD_NUM_THREAD="1", TOKIO_WORKER_THREADS="2",
               BURNCLOUD_P2P_UPLOAD_BPS=str(8 * 1024 * 1024))
    with subprocess.Popen([BINARY, "serve"], stderr=subprocess.PIPE,
                          env=env, text=True) as proc:
        try:
            line = proc.stderr.readline()
            assert " · http://127.0.0.1:" in line, line
            env["BURNCLOUD_HOST"] = line.strip().split(" · ")[1].removesuffix("/ui")
            def drain():
                for _ in proc.stderr:
                    pass

            threading.Thread(target=drain, daemon=True).start()

            def cli(*args, tickets=""):
                res = subprocess.run([BINARY, *args], env=env, timeout=120,
                                     input=tickets, capture_output=True, text=True)
                assert res.returncode == 0, res.stderr
                return res.stdout.strip()

            yield cli
        finally:
            if proc.poll() is None:
                proc.send_signal(signal.SIGINT)
                try:
                    proc.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    proc.kill()


def main(root):
    with ExitStack() as nodes:
        with https(root) as url:
            first = nodes.enter_context(node(root, "sender-a"))
            report = json.loads(first("deploy", "a", "--url", url, "--sha256", PIN, "--json"))
            assert report["source"] == "url" and report["status"] == "ready"
            assert report["digest"] == "sha256:" + PIN
            offset = 0
            for start, end in sorted(Source.ranges):
                assert start == offset
                offset = end + 1
            assert offset == SIZE and len(Source.ranges) >= 3
            print(f"HTTPS verified {SIZE} bytes in {len(Source.ranges)} ranges")
        second = nodes.enter_context(node(root, "sender-b"))
        second("deploy", "b", "--file", str(WEIGHT), "--offline", "--verify-only")
        tickets = first("p2p", "share", "a") + "\n" + second("p2p", "share", "b")
        with node(root, "receiver") as receive:
            report = json.loads(receive("deploy", "remote", "--peers-only", "--peer", "-",
                                        "--json", tickets=tickets))
            assert report["status"] == "ready" and report["digest"] == "sha256:" + PIN
            stats = json.loads(receive("p2p", "status", "--json"))["last"]
            assert stats["origin_bytes"] == stats["reused_bytes"] == 0
            assert stats["peers"] == 2 and stats["peer_bytes"] == SIZE
            print("QUIC bytes per sender", sorted(s["bytes"] for s in stats["sources"]))
            nodes.close()
            values = json.loads(receive("embed", "remote", "offline vector"))
            assert len(values) == 384
            print("Local embedding after all sources stopped", len(values))


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Run with assertions enabled")
    with tempfile.TemporaryDirectory(prefix="burncloud-distribution-") as tmp:
        main(Path(tmp))
