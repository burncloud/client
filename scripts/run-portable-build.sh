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
  burncloud-node-build:jammy "$@"
