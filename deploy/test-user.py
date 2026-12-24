#!/usr/bin/env python3
"""用临时用户目录、模拟的服务管理器和真实 Olama 进程验证安装与回退。"""
import fcntl
import hashlib
import os
from pathlib import Path
import shutil
import secrets
import signal
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading


def manager_client():
    with socket.create_connection(("127.0.0.1", int(os.environ["TEST_PORT"]))) as sock:
        sock.sendall(os.environ["TEST_KEY"].encode() + b"\n")
        sock.sendall(" ".join(sys.argv[1:]).encode() + b"\n")
        code, _, body = sock.makefile("rb").read().partition(b" ")
        sys.stdout.buffer.write(body)
        sys.exit(int(code))


class Controller(socketserver.StreamRequestHandler):
    """只模拟此脚本使用的 systemctl 子命令，不调用主机的服务管理器。"""

    def handle(self):
        self.request.settimeout(3)
        if self.rfile.readline(100).strip() != self.server.key.encode():
            return
        command = self.rfile.readline(512).decode().strip()
        assert command.startswith("--user ")
        result = self.control(command.split()[1:], self.server)
        self.wfile.write(f"{int(result[0])} {result[1]}".encode())

    def control(self, args, manager):
        action = args[0]
        active = manager.node is not None and manager.node.poll() is None
        if action == "show":
            if "--property=MainPID" in args:
                return 0, manager.node.pid if active else 0
            assert "--property=FragmentPath" in args
            return (0, manager.unit) if manager.unit.exists() else (4, "")
        if action in ("list-units", "daemon-reload", "reset-failed"):
            return 0, ""
        if action in ("enable", "disable"):
            manager.enabled = action == "enable"
            return 0, ""
        if action == "is-active":
            return not active, ""
        if action == "is-failed":
            return active, ""
        if action in ("start", "restart", "stop"):
            if active:
                manager.node.send_signal(signal.SIGINT)
                manager.node.wait(timeout=10)
            if action != "stop":
                manager.node = subprocess.Popen(
                    [manager.binary, "serve"], env=manager.env,
                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                if manager.fail:
                    manager.fail = False
                    manager.node.kill()
                    manager.node.wait(timeout=5)
            return 0, ""
        raise AssertionError(action)


def exercise(root, source, manager):
    config = root / ".config/olama/service.env"
    config.parent.mkdir(parents=True)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    settings = f"OLAMA_HOST=127.0.0.1:{port}\nOLAMA_P2P=off\n"
    config.write_text(settings)
    config.chmod(0o600)
    manager.unit = root / ".config/systemd/user/olama.service"
    manager.unit.parent.mkdir(parents=True)
    manager.binary = root / ".local/lib/olama/olama"
    manager.enabled = False
    manager.fail = False
    marker = root / ".olama/models/sentinel"
    marker.parent.mkdir(parents=True)
    marker.write_text("keep")
    # 不在 PATH 中保留真实 systemctl 的入口作为后备。
    commands = root / "bin"
    commands.mkdir()
    for cmd in ("bash", "cat", "cmp", "curl", "dirname", "flock", "install", "ln",
                "mkdir", "mktemp", "mv", "python3", "readlink", "rm", "sha256sum",
                "sleep", "stat", "timeout", "uname"):
        (commands / cmd).symlink_to(shutil.which(cmd))
    mock = commands / "systemctl"
    shutil.copyfile(__file__, mock)
    mock.chmod(0o700)
    manager.env = {
        "PATH": str(commands), "HOME": str(root), "TEST_PORT": str(manager.server_address[1]),
        "TEST_KEY": manager.key,
        "OLAMA_HOST": f"127.0.0.1:{port}", "OLAMA_P2P": "off",
        "TOKIO_WORKER_THREADS": "2", "LC_ALL": "C", "CARGO_TARGET_DIR": str(root / "build"),
    }
    installer = Path(__file__).resolve().with_name("olama-user.sh")

    def run(*args, expect=True):
        p = subprocess.run(
            ["bash", installer, *args], env=manager.env, capture_output=True,
            text=True, timeout=50, cwd=root,
        )
        assert (p.returncode == 0) == expect, (args, p.stdout, p.stderr)
        assert marker.read_text() == "keep" and config.read_text() == settings
        return p.stdout

    def digest(path):
        with path.open("rb") as f:
            h = hashlib.sha256()
            for part in iter(lambda: f.read(1 << 20), b""):
                h.update(part)
            return h.hexdigest()

    checksum = digest(source)
    manager.unit.write_text("foreign")
    run("install", source, expect=False)
    assert manager.unit.read_text() == "foreign"
    manager.unit.unlink()
    run("install", source, "--sha256", "0" * 64, expect=False)
    assert not manager.binary.exists() and not manager.unit.exists()
    manager.fail = True
    run("install", source, expect=False)
    assert not manager.enabled and not manager.binary.exists() and not manager.unit.exists()
    run("install", source, "--sha256", checksum)
    assert manager.enabled and digest(manager.binary) == checksum
    assert f":{port}/ui" in run("status")
    run("rollback", expect=False)
    process = manager.node
    run("install", source)
    assert process is manager.node
    fd = os.open(manager.binary.parent, os.O_RDONLY)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        run("status", expect=False)
    finally:
        os.close(fd)
    foreign = manager.binary.with_name("previous")
    foreign.write_text("do not touch")
    run("install", source, expect=False)
    assert foreign.read_text() == "do not touch"
    foreign.unlink()
    config.chmod(0o644)
    run("status", expect=False)
    config.chmod(0o600)
    # 在 ELF 末尾附加标识，使两个同版本构建有不同摘要，不改动原文件。
    other = root / "build/release/olama"
    other.parent.mkdir(parents=True)
    shutil.copyfile(source, other)
    with other.open("ab") as f:
        f.write(b"second-build")
    alternate = digest(other)
    run("install")
    assert alternate != checksum and digest(manager.binary) == alternate
    run("rollback")
    assert digest(manager.binary) == checksum
    manager.fail = True
    run("install", other, expect=False)
    assert digest(manager.binary) == checksum and manager.enabled
    run("status")
    run("rollback")
    assert digest(manager.binary) == alternate
    manager.binary.with_name("previous").write_bytes(b"broken backup")
    run("rollback", expect=False)
    run("status")
    print("通过：独立服务保护、摘要、首次失败、安装、幂等、升级、回退、失败恢复、损坏备份、数据保留")


def main():
    if len(sys.argv) != 2:
        sys.exit("python3 deploy/test-user.py target/release/olama")
    source = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="olama-user-") as directory:
        root = Path(directory)
        with socketserver.TCPServer(("127.0.0.1", 0), Controller) as server:
            server.key = secrets.token_hex(20)
            server.node = None
            worker = threading.Thread(target=server.serve_forever)
            worker.start()
            try:
                exercise(root, source, server)
            finally:
                server.shutdown()
                worker.join()
                if server.node and server.node.poll() is None:
                    server.node.terminate()
                    server.node.wait(timeout=10)


if __name__ == "__main__":
    if Path(sys.argv[0]).name == "systemctl":
        manager_client()
    main()
