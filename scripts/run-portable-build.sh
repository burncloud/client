#!/usr/bin/env bash
# Run the pinned, locally built release toolchain in the older ABI userspace.
# The container gets source code and a crate cache, never GitHub credentials.
set -euo pipefail
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cache="${RUNNER_TEMP:?portable CI requires an isolated runner temp directory}/burncloud-crates"
mkdir -p "$cache"
exec docker run --rm --pull never --platform linux/amd64 \
  --user "$(id -u):$(id -g)" \
  --mount "type=bind,source=$root,target=/workspace" \
  --mount "type=bind,source=$cache,target=/cargo-cache" \
  --workdir /workspace -e HOME=/tmp -e CARGO_HOME=/cargo-cache \
  -e CMAKE_BUILD_PARALLEL_LEVEL=3 -e CARGO_BUILD_JOBS=4 \
  -e GGML_NATIVE=OFF -e GGML_SSE42=ON -e GGML_AVX=ON -e GGML_AVX2=ON \
  -e GGML_FMA=ON -e GGML_F16C=ON -e GGML_BMI2=ON \
  -e GGML_AVX_VNNI=OFF -e GGML_AVX512=OFF -e GGML_AVX512_VBMI=OFF \
  -e GGML_AVX512_VNNI=OFF -e GGML_AVX512_BF16=OFF -e GGML_AMX_TILE=OFF \
  -e GGML_AMX_INT8=OFF -e GGML_AMX_BF16=OFF \
  burncloud-node-build:jammy "$@"
