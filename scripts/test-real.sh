#!/usr/bin/env bash
# Resolve the two already-downloaded reference weights by content ID.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
models="${OLAMA_MODELS:-$HOME/.olama/models}"
export OLAMA_TEST_CHAT="${OLAMA_TEST_CHAT:-$models/blobs/sha256-f535f83ec568d040f88ddc04a199fa6da90923bbb41d4dcaed02caa924d6ef57}"
export OLAMA_TEST_EMBED="${OLAMA_TEST_EMBED:-$models/blobs/sha256-797b70c4edf85907fe0a49eb85811256f65fa0f7bf52166b147fd16be2be4662}"
if [[ ! -f "$OLAMA_TEST_CHAT" || ! -f "$OLAMA_TEST_EMBED" ]]; then
    echo 'Pull smollm2:135m and all-minilm first. If the registry changed, set OLAMA_TEST_CHAT and OLAMA_TEST_EMBED to the actual GGUF paths.' >&2
    exit 1
fi
cargo test --locked "$@" -- --include-ignored --skip compare_one_and_two_senders --skip compare_http_parallelism --test-threads=1
