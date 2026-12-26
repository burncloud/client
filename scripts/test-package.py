"""Check the generated package against the binary and the packaging checkout."""
import hashlib
import json
import runpy
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def run(*args):
    return subprocess.check_output(args, text=True).strip()


def test_cpu_dependency_boundary():
    check = runpy.run_path(str(Path(__file__).with_name("verify-cpu-abi.py")))["cpu_dependencies"]
    base = " (NEEDED) Shared library: [libc.so.6]"
    assert check(base) == ["libc.so.6"]
    negatives = [
        base + "\n (NEEDED) Shared library: [libcuda.so.1]",
        base + "\n (NEEDED) Shared library: [libvulkan.so.1]",
        base + "\n (NEEDED) Shared library: [libamdhip64.so.6]",
        base + "\n (NEEDED) Shared library: [unexpected.so]",
        base + "\n (RPATH) Library rpath: [/cuda/stubs]",
        base + "\n (RUNPATH) Library runpath: [/cuda/stubs]",
        "",
    ]
    for text in negatives:
        try:
            check(text)
        except ValueError:
            pass
        else:
            raise AssertionError("accepted synthetic invalid CPU dependency metadata")
    print("synthetic CPU dependency allowlist negatives: PASS")


def main():
    test_cpu_dependency_boundary()
    binary, archive = (Path(value).resolve() for value in sys.argv[1:])
    checksum_file = archive.with_name(archive.name + ".sha256")
    assert checksum_file.read_text().split() == [digest(archive), archive.name]
    version = run(str(binary), "--version")
    assert version.startswith("burncloud ")
    version = version.removeprefix("burncloud ")
    with tempfile.TemporaryDirectory() as temp:
        with tarfile.open(archive) as tar:
            tar.extractall(temp, filter="data")
        root = Path(temp) / f"burncloud-node-{version}-linux-x86_64"
        packaged = root / "burncloud"
        binary_sha = digest(binary)
        assert digest(packaged) == binary_sha
        subprocess.run([sys.executable, "scripts/verify-cpu-abi.py", "--binary", str(packaged),
                        "--dependencies-only"], check=True)
        assert run(str(packaged), "--version") == f"burncloud {version}"
        assert (root / "SHA256SUMS").read_text().split() == [binary_sha, "burncloud"]
        build_info = dict(line.split("=", 1) for line in (root / "BUILD-INFO").read_text().splitlines())
        assert build_info == {
            "package_version": version,
            "packaging_checkout_sha": run("git", "rev-parse", "HEAD"),
            "packaging_tree": "dirty" if run("git", "status", "--porcelain", "--untracked-files=normal") else "clean",
            "binary_sha256": binary_sha,
        }
        historical = root / "docs/measurements-0.2.0.json"
        assert json.loads(historical.read_text())["version"] == "0.2.0"
        assert not (root / "docs/measurements.json").exists()
        assert (root / "scripts/benchmark-peer-receiver.py").read_bytes() == Path("scripts/benchmark-peer-receiver.py").read_bytes()
        assert (root / "scripts/benchmark-peer-sender.py").read_bytes() == Path("scripts/benchmark-peer-sender.py").read_bytes()
        assert (root / "scripts/verify-release-candidate.py").read_bytes() == Path("scripts/verify-release-candidate.py").read_bytes()
        assert (root / "scripts/verify-cpu-abi.py").read_bytes() == Path("scripts/verify-cpu-abi.py").read_bytes()
        assert (root / "scripts/test-runtime-resilience.py").read_bytes() == Path("scripts/test-runtime-resilience.py").read_bytes()
        assert (root / "scripts/verify-continuity-journal.py").read_bytes() == Path("scripts/verify-continuity-journal.py").read_bytes()
        assert (root / "scripts/test-cpu-isa.py").read_bytes() == Path("scripts/test-cpu-isa.py").read_bytes()
        assert (root / "scripts/check_sdks.py").read_bytes() == Path("scripts/check_sdks.py").read_bytes()
        assert (root / "scripts/test-sdk-acceptance.py").read_bytes() == Path("scripts/test-sdk-acceptance.py").read_bytes()
        assert (root / "scripts/requirements-sdk-linux-x86_64-py312.txt").read_bytes() == Path("scripts/requirements-sdk-linux-x86_64-py312.txt").read_bytes()
        print(f"Package {version} verified: {binary_sha}")


if __name__ == "__main__":
    main()
