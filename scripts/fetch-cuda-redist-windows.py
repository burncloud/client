#!/usr/bin/env python3
"""Verify and unpack NVIDIA CUDA 13.0.2 Windows build-only ZIPs, without installers.

No driver installation, executable execution, runtime or DLL redistribution.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
import zipfile

ROOT = "https://developer.download.nvidia.com/compute/cuda/redist/"
MANIFEST = "redistrib_13.0.2.json"
MANIFEST_SHA256 = "fce66717a81c510ffeb89ecc3e79849ab34af3b80139f750876d9033e31d71c2"
COMPONENTS = (
    "cuda_cccl", "cuda_crt", "cuda_cudart", "cuda_nvcc", "libnvvm",
    "libcublas", "cuda_nvrtc", "libnvjitlink", "cuda_cuobjdump",
    "cuda_nvprune", "cuda_nvml_dev", "cuda_profiler_api",
)
TOOLCHAIN_DIRS = {"bin", "include", "lib", "nvvm", "targets"}
MAX_EXPANDED = 8 * 1024**3
MAX_FILES = 100_000
DEVICE = re.compile(r"(?i)^(?:con|prn|aux|nul|com[1-9¹²³]|lpt[1-9¹²³])(?:\.|$)")

def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()

def fetch(relative, destination):
    subprocess.run([
        "curl.exe" if __import__("os").name == "nt" else "curl",
        "--fail", "--location", "--silent", "--show-error", "--proto", "=https",
        "--proto-redir", "=https", "--retry", "2", "--max-time", "900",
        ROOT + relative, "-o", str(destination),
    ], check=True)

def valid_entry(component, record):
    relative = record["relative_path"]
    if component not in COMPONENTS or not re.fullmatch(
        rf"{re.escape(component)}/windows-x86_64/[A-Za-z0-9_.+-]+-archive\.zip", relative
    ):
        raise ValueError(f"unexpected archive path for {component}")
    if not re.fullmatch(r"[a-f0-9]{64}", record["sha256"]):
        raise ValueError(f"invalid SHA256 for {component}")
    size = int(record["size"])
    if size <= 0 or size > MAX_EXPANDED:
        raise ValueError(f"invalid size for {component}")
    return relative, size

def safe_parts(name):
    parts = name.removesuffix("/").split("/")
    if any(not part or part in (".", "..") or part.endswith((".", " "))
           or any(ch in part for ch in '\\:<>|"*?') or DEVICE.match(part)
           or any(ord(ch) < 32 for ch in part) for part in parts):
        raise ValueError(f"unsafe ZIP path: {name!r}")
    return parts

def extract(component, archive, expected_root, toolkit, budget, layout):
    """Validate all member names/types before copying only relevant toolkit files."""
    with zipfile.ZipFile(archive) as package:
        entries = package.infolist()
        budget[0] -= len(entries)
        budget[1] -= sum(entry.file_size for entry in entries)
        if min(budget) < 0:
            raise ValueError("expanded ZIP limits exceeded")
        names = {}
        implied = {}
        planned = []
        for entry in entries:
            if entry.orig_filename != entry.filename:
                raise ValueError("ZIP filename was truncated or normalized")
            parts = safe_parts(entry.filename)
            if parts[0] != expected_root:
                raise ValueError("unexpected ZIP root")
            mode = (entry.external_attr >> 16) & 0o170000
            # Unix file types and DOS reparse attributes; never extract links.
            if (mode not in (0, stat.S_IFREG, stat.S_IFDIR)
                    or entry.external_attr & 0x400
                    or (entry.is_dir() and (mode == stat.S_IFREG or entry.file_size))
                    or (not entry.is_dir() and (mode == stat.S_IFDIR or len(parts) < 2))):
                raise ValueError("ZIP contains a special file or inconsistent directory")
            key = "/".join(parts).casefold()
            if key in names:
                raise ValueError("duplicate ZIP member")
            names[key] = entry.is_dir()
            for i in range(1, len(parts) + 1):
                prefix = "/".join(parts[:i])
                prev = implied.setdefault(prefix.casefold(), prefix)
                if prev != prefix:
                    raise ValueError("case-insensitive ZIP collision")
            if entry.is_dir():
                continue
            relative = parts[1:]
            if len(relative) == 1 and "LICENSE" in relative[0].upper():
                target = ("licenses", component, relative[0])
            elif relative[0] in TOOLCHAIN_DIRS and len(relative) > 1:
                target = tuple(relative)
            else:
                continue
            planned.append((entry, target))
        for name in names:
            for i in range(1, len(name.split("/"))):
                if names.get("/".join(name.split("/")[:i])) is False:
                    raise ValueError("ZIP file used as directory")
        for entry, target in planned:
            for i in range(1, len(target) + 1):
                prefix = "/".join(target[:i])
                key = prefix.casefold()
                record = (prefix, i == len(target))
                if layout.setdefault(key, record) != record:
                    raise ValueError("conflicting component path")
            destination = toolkit.joinpath(*target)
            destination.parent.mkdir(parents=True, exist_ok=True)
            if destination.exists():
                with package.open(entry) as stream:
                    incoming = hashlib.file_digest(stream, "sha256").hexdigest()
                if not destination.is_file() or digest(destination) != incoming:
                    raise ValueError("conflicting component file")
                continue
            with package.open(entry) as source, destination.open("xb") as output:
                shutil.copyfileobj(source, output)
            if destination.stat().st_size != entry.file_size:
                raise ValueError("extracted ZIP length mismatch")
        if not (toolkit / "licenses" / component).is_dir():
            raise ValueError(f"missing component license: {component}")

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dest", type=Path, required=True)
    args = parser.parse_args()
    dest = args.dest.absolute()
    if dest.exists() or dest.is_symlink():
        parser.error("destination must not exist")
    dest.parent.mkdir(parents=True, exist_ok=True)
    if shutil.disk_usage(dest.parent).free < 14 * 1024**3:
        parser.error("need 14 GiB available for toolkit and CUDA build")
    with tempfile.TemporaryDirectory(prefix=".burncloud-cuda-", dir=dest.parent) as temp:
        staging = Path(temp)
        manifest = staging / MANIFEST
        fetch(MANIFEST, manifest)
        if digest(manifest) != MANIFEST_SHA256:
            raise ValueError("official release manifest SHA-256 mismatch")
        records = json.loads(manifest.read_text(encoding="utf-8"))
        if records["release_label"] != "13.0.2":
            raise ValueError("unexpected release label")
        toolkit = staging / "toolkit"
        toolkit.mkdir()
        budget, layout = [MAX_FILES, MAX_EXPANDED], {}
        for component in COMPONENTS:
            record = records[component]["windows-x86_64"]
            relative, size = valid_entry(component, record)
            archive = staging / Path(relative).name
            fetch(relative, archive)
            if archive.stat().st_size != size or digest(archive) != record["sha256"]:
                raise ValueError(f"archive integrity failure: {component}")
            print(f"Verified {component} {records[component]['version']} sha256={record['sha256']}", flush=True)
            extract(component, archive, archive.stem, toolkit, budget, layout)
            archive.unlink()
        for relative in ("bin/nvcc.exe", "bin/cuobjdump.exe", "include/cuda.h",
                         "lib/x64/cuda.lib", "lib/x64/cudart.lib",
                         "lib/x64/cublas.lib", "lib/x64/cublasLt.lib",
                         "bin/x64/cudart64_13.dll"):
            if not (toolkit / relative).is_file():
                raise ValueError(f"missing toolkit component: {relative}")
        shutil.copy2(manifest, toolkit / MANIFEST)
        toolkit.rename(dest)
    print(f"Native CUDA 13.0.2 build-only toolkit verified at {dest}; no driver installed")

if __name__ == "__main__":
    main()
