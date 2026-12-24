#!/usr/bin/env bash
# Bundle a tested CPU executable without models, tickets or server state.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -sm)" == "Linux x86_64" ]] || { echo 'Linux x86_64 required' >&2; exit 1; }
binary="${1:-${CARGO_TARGET_DIR:-target}/release/burncloud}"
version=$("$binary" --version)
[[ $version =~ ^burncloud[[:space:]]([0-9]+\.[0-9]+\.[0-9]+)$ ]] || exit 1
name="burncloud-node-${BASH_REMATCH[1]}-linux-x86_64"
out="${2:-dist}"
mkdir -p "$out"
temp=$(mktemp -d)
trap 'rm -rf -- "$temp"' EXIT
dir="$temp/$name"
mkdir -p "$dir"/{deploy,docs,examples,scripts}
install -m 755 "$binary" "$dir/burncloud"
install -m 644 README.md THIRD-PARTY-NOTICES.txt "$dir/"
install -m 644 examples/Modelfile{,.local} "$dir/examples/"
install -m 644 docs/{deployment,p2p,verification,verification-0.1.0,verification-0.2.0}.md docs/{p2p-ui.png,measurements.json} "$dir/docs/"
install -m 644 deploy/burncloud-node.service deploy/test-user.py "$dir/deploy/"
install -m 755 deploy/burncloud-node-user.sh "$dir/deploy/"
install -m 644 scripts/check_sdks.py scripts/test-distribution.py "$dir/scripts/"
(cd "$dir" && sha256sum burncloud > SHA256SUMS && sha256sum -c SHA256SUMS)
tar -C "$temp" -czf "$out/$name.tar.gz" "$name"
(cd "$out" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256" && sha256sum -c "$name.tar.gz.sha256")
