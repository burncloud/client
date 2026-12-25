#!/usr/bin/env python3
"""Fetch a pinned CUDA build-only toolkit into a private, empty directory.

NVIDIA's official redistributable tarballs are not installers.  No driver,
system package changes, runtime stub injection, or redistribution is performed.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile

ROOT = "https://developer.download.nvidia.com/compute/cuda/redist/"
MANIFEST = "redistrib_13.0.2.json"
MANIFEST_SHA256 = "fce66717a81c510ffeb89ecc3e79849ab34af3b80139f750876d9033e31d71c2"
COMPONENTS = (
    "cuda_cccl", "cuda_crt", "cuda_cudart", "cuda_culibos", "cuda_nvcc",
    "libnvvm", "libcublas", "cuda_nvrtc", "libnvjitlink", "cuda_cuobjdump",
    "cuda_nvprune", "cuda_nvml_dev", "cuda_profiler_api",
)
TOOLCHAIN_DIRS = ("bin", "include", "lib", "lib64", "nvvm", "targets")

def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()

def fetch(relative, destination):
    subprocess.run([
        "curl", "--fail", "--location", "--silent", "--show-error",
        "--proto", "=https", "--proto-redir", "=https", "--retry", "2",
        "--max-time", "900", ROOT + relative, "-o", str(destination),
    ], check=True)

def valid_entry(name, record):
    if not re.fullmatch(r"[a-z0-9_]+", name):
        raise ValueError("invalid component")
    relative = record["relative_path"]
    if not re.fullmatch(rf"{re.escape(name)}/linux-x86_64/[A-Za-z0-9_.+-]+-archive\.tar\.xz", relative):
        raise ValueError(f"unexpected archive path for {name}")
    if not re.fullmatch(r"[a-f0-9]{64}", record["sha256"]):
        raise ValueError(f"invalid SHA256 for {name}")
    size = int(record["size"])
    if size <= 0:
        raise ValueError(f"invalid size for {name}")
    return relative, size

def merge(source, destination):
    """Merge verified component trees, rejecting incompatible collisions."""
    if source.is_symlink():
        target = source.readlink()
        if destination.is_symlink() and destination.readlink() == target:
            return
        if destination.exists() or destination.is_symlink():
            raise ValueError(f"conflicting symlink {destination}")
        destination.symlink_to(target)
    elif source.is_dir():
        if destination.is_symlink() or destination.exists() and not destination.is_dir():
            raise ValueError(f"conflicting directory {destination}")
        destination.mkdir(exist_ok=True)
        for entry in sorted(source.iterdir()):
            merge(entry, destination / entry.name)
    elif source.is_file():
        if destination.exists() and not destination.is_symlink() and destination.is_file():
            if digest(source) != digest(destination):
                raise ValueError(f"conflicting component file {destination}")
            return
        if destination.exists() or destination.is_symlink():
            raise ValueError(f"conflicting file {destination}")
        shutil.copy2(source, destination)
    else:
        raise ValueError(f"unexpected archive entry {source}")

def extract(component, archive, staging, toolkit):
    # Python's data filter rejects absolute names, external links, special
    # files and other dangerous tar entries. Isolate each component.
    unpacked = staging / component
    unpacked.mkdir()
    with tarfile.open(archive, "r:xz") as tar:
        tar.extractall(unpacked, filter="data")
    roots = list(unpacked.iterdir())
    if len(roots) != 1 or roots[0].is_symlink() or not roots[0].is_dir():
        raise ValueError(f"unexpected archive root {component}")
    root = roots[0]
    for name in TOOLCHAIN_DIRS:
        entry = root / name
        if entry.exists() or entry.is_symlink():
            merge(entry, toolkit / name)
    licenses = toolkit / "licenses" / component
    licenses.mkdir(parents=True)
    for license_file in root.glob("*LICENSE*"):
        if license_file.is_file() and not license_file.is_symlink():
            shutil.copy2(license_file, licenses / license_file.name)
    shutil.rmtree(unpacked)

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dest", type=Path, required=True)
    args = parser.parse_args()
    dest = args.dest.absolute()
    if dest.exists() or dest.is_symlink():
        parser.error("destination must not exist")
    dest.parent.mkdir(parents=True, exist_ok=True)
    if shutil.disk_usage(dest.parent).free < 10 * 1024**3:
        parser.error("need 10 GiB available for toolkit and CUDA link build")
    with tempfile.TemporaryDirectory(prefix=".burncloud-cuda-", dir=dest.parent) as temp:
        staging = Path(temp)
        manifest = staging / MANIFEST
        fetch(MANIFEST, manifest)
        if digest(manifest) != MANIFEST_SHA256:
            raise ValueError("official release manifest SHA-256 mismatch")
        records = json.loads(manifest.read_text())
        if records["release_label"] != "13.0.2":
            raise ValueError("unexpected release label")
        toolkit = staging / "toolkit"
        toolkit.mkdir()
        for component in COMPONENTS:
            record = records[component]["linux-x86_64"]
            relative, size = valid_entry(component, record)
            archive = staging / Path(relative).name
            fetch(relative, archive)
            if archive.stat().st_size != size or digest(archive) != record["sha256"]:
                raise ValueError(f"archive integrity failure: {component}")
            print(f"Verified {component} {records[component]['version']} sha256={record['sha256']}", flush=True)
            extract(component, archive, staging, toolkit)
            archive.unlink()
        # find_cuda_helper's Linux search accepts lib64 (and lib64/stubs).
        if not (toolkit / "lib64").exists():
            (toolkit / "lib64").symlink_to("lib")
        for relative in ("bin/nvcc", "bin/cuobjdump", "include/cuda.h",
                         "lib64/stubs/libcuda.so", "lib64/libcudart_static.a",
                         "lib64/libcublas_static.a", "lib64/libcublasLt_static.a",
                         "lib64/libculibos.a"):
            if not (toolkit / relative).is_file():
                raise ValueError(f"missing toolkit component: {relative}")
        shutil.copy2(manifest, toolkit / MANIFEST)
        toolkit.rename(dest)
    print(f"CUDA 13.0.2 build-only toolkit verified at {dest}; no driver installed")

if __name__ == "__main__":
    main()
