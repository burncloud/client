#!/usr/bin/env python3
"""Exercise pinned third-party SDKs against the exact local candidate; no remote API keys."""
import argparse
import os
from pathlib import Path
import runpy
import subprocess
import sys

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "manifest", "chat", "embed"):
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    for name in ("binary", "manifest", "chat", "embed"):
        setattr(args, name, getattr(args, name).resolve(strict=True))

    scripts = Path(__file__).resolve().parent
    # Reuse the same verified-weights and loopback-only runtime harness used
    # by actual candidate overload/endurance acceptance.
    resilience = runpy.run_path(str(scripts / "test-runtime-resilience.py"))
    record = resilience["candidate"](args)
    with resilience["isolated"](args.binary, 16) as (server, _runtime):
        server.install("smollm2:135m", args.chat, resilience["CHAT_SHA"])
        server.install("all-minilm", args.embed, resilience["EMBED_SHA"])
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(server.root),
            "BURNCLOUD_HOST": server.base,
            "SDK_MODEL": "smollm2:135m",
            "SDK_EMBED_MODEL": "all-minilm",
            "NO_PROXY": "*",
            "PYTHONUNBUFFERED": "1",
        }
        # sys.executable preserves the caller's venv; resolving its symlink
        # would lose the locked SDK dependencies.
        subprocess.run(
            [sys.executable, str(scripts / "check_sdks.py")],
            env=env, stdin=subprocess.DEVNULL, cwd=server.root,
            check=True, timeout=180,
        )
        server.verify("smollm2:135m", resilience["CHAT_SHA"])
        server.verify("all-minilm", resilience["EMBED_SHA"])
    print(f"Actual SDK acceptance binary_sha256={record['binary_sha256']} "
          f"source={record['source_sha']} run={record['ci_run_id']}")

if __name__ == "__main__":
    main()
