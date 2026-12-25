#!/usr/bin/env bash
# Build/link only. Never run the CUDA executable with stub driver libraries.
set -euo pipefail
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
: "${BURNCLOUD_CUDA_ROOT:?point to the verified CUDA 13.0.2 build-only toolkit}"
cuda_root=$(realpath -- "$BURNCLOUD_CUDA_ROOT")
manifest="$cuda_root/redistrib_13.0.2.json"
printf '%s  %s\n' fce66717a81c510ffeb89ecc3e79849ab34af3b80139f750876d9033e31d71c2 "$manifest" | sha256sum -c -
if [[ ${LD_LIBRARY_PATH:-} == *stubs* ]]; then
    echo 'Refuse a runtime library path containing CUDA stubs' >&2
    exit 1
fi
export CUDA_PATH="$cuda_root"
export CUDA_ROOT="$cuda_root"
# find_cuda_helper 0.2.0 on Linux does not use CUDA_PATH or CUDA_ROOT
# for linker search. CUDA_LIBRARY_PATH is a list of toolkit roots, not
# library directories. Keep it deterministic and build-only (not LD_LIBRARY_PATH).
export CUDA_LIBRARY_PATH="$cuda_root"
for library in libcudart_static.a libcublas_static.a libcublasLt_static.a libculibos.a stubs/libcuda.so; do
    [[ -f "$cuda_root/lib64/$library" ]] || {
        echo "Missing verified CUDA link library: $library" >&2
        exit 1
    }
done
printf 'Build-only CUDA_LIBRARY_PATH=%s\n' "$CUDA_LIBRARY_PATH"
export CUDAToolkit_ROOT="$cuda_root"
export PATH="$cuda_root/bin:$PATH"
export CMAKE_CUDA_COMPILER="$cuda_root/bin/nvcc"
export CMAKE_CUDA_HOST_COMPILER="$(command -v g++)"
# Emit real native cubins for Ada (RTX 4090) and both data-center Blackwell
# targets, not GPU auto-detection or generic PTX-only compilation.
export CMAKE_CUDA_ARCHITECTURES='89-real;100-real;103-real'
export CMAKE_BUILD_PARALLEL_LEVEL="${CMAKE_BUILD_PARALLEL_LEVEL:-2}"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target/cuda-compile}"
export GGML_NATIVE=OFF
# Do not allow a stale target dir or an accidentally CPU-only cached binary.
[[ ! -e "$CARGO_TARGET_DIR/release/burncloud" ]] || {
    echo 'Use a new CUDA target directory for exact build evidence' >&2
    exit 1
}
printf 'COMPILE/LINK ONLY source=%s architecture targets=%s\n' "$(git rev-parse HEAD)" "$CMAKE_CUDA_ARCHITECTURES"
nvcc --version
gpu_codes=$(nvcc --list-gpu-code)
for arch in sm_89 sm_100 sm_103; do
    grep -Fx "$arch" <<<"$gpu_codes"
done
df -h "$cuda_root" "$root"
cargo build --locked --release --features cuda
binary="$CARGO_TARGET_DIR/release/burncloud"
python3 - "$CARGO_TARGET_DIR" "$CMAKE_CUDA_COMPILER" "$CUDA_LIBRARY_PATH" <<'PY'
from pathlib import Path
import sys
caches = list(Path(sys.argv[1]).glob("release/build/llama-cpp-sys-*/out/build/CMakeCache.txt"))
assert len(caches) == 1, caches
outputs = list(Path(sys.argv[1]).glob("release/build/llama-cpp-sys-*/output"))
assert len(outputs) == 1, outputs
link_search = outputs[0].read_text().splitlines()
for path in (Path(sys.argv[3]) / "lib64", Path(sys.argv[3]) / "lib64/stubs"):
    entry = f"cargo:rustc-link-search=native={path}"
    assert entry in link_search, f"missing actual CUDA build-script linker search: {entry}"
    print(entry)
actual = {}
for line in caches[0].read_text().splitlines():
    if not line or line.startswith(("#", "//")) or ":" not in line or "=" not in line:
        continue
    key, rest = line.split(":", 1)
    actual[key] = rest.split("=", 1)[1]
assert actual.get("GGML_CUDA") == "ON", actual.get("GGML_CUDA")
assert actual.get("GGML_NATIVE") == "OFF", actual.get("GGML_NATIVE")
assert actual.get("CMAKE_CUDA_ARCHITECTURES") == "89-real;100-real;103-real", actual.get("CMAKE_CUDA_ARCHITECTURES")
assert Path(actual["CMAKE_CUDA_COMPILER"]).resolve() == Path(sys.argv[2]).resolve()
for key in ("GGML_CUDA", "GGML_NATIVE", "CMAKE_CUDA_ARCHITECTURES", "CMAKE_CUDA_COMPILER"):
    print(f"{key}={actual[key]}")
PY
sha256sum "$binary"
dynamic=$(LC_ALL=C readelf -Wd "$binary")
printf '%s\n' "$dynamic" | grep -E 'NEEDED|RPATH|RUNPATH'
grep -Fq 'Shared library: [libcuda.so.1]' <<<"$dynamic"
if grep -Eq '\((RPATH|RUNPATH)\)' <<<"$dynamic"; then
    echo 'Unexpected binary runtime search path' >&2
    exit 1
fi
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
"$cuda_root/bin/cuobjdump" --list-elf "$binary" > "$tmp/cubins"
for arch in sm_89 sm_100 sm_103; do
    count=$(grep -c "$arch.cubin" "$tmp/cubins")
    printf '%s native cubin count: %s\n' "$arch" "$count"
    (( count > 0 ))
done
sha256sum "$tmp/cubins"
# GPU-linked build must not be published under the CPU package name. This
# invokes the packaging guard, which inspects ELF before any binary execution.
if bash scripts/package-linux.sh "$binary" "$tmp/cpu-package" > "$tmp/package.log" 2>&1; then
    echo 'CUDA executable was incorrectly accepted as a CPU package' >&2
    exit 1
fi
grep -F 'not a standalone CPU dependency set' "$tmp/package.log"
[[ ! -e "$tmp/cpu-package" ]]
echo 'PASS actual CUDA compile/link, all three native cubins, CPU-package refusal; GPU runtime NOT TESTED, no GPU artifact published.'
