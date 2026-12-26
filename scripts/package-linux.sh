#!/usr/bin/env bash
# Bundle a tested CPU executable without models, tickets or server state.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -sm)" == "Linux x86_64" ]] || { echo 'Linux x86_64 required' >&2; exit 1; }
binary="${1:-${CARGO_TARGET_DIR:-target}/release/burncloud}"
# Inspect ELF dependencies before executing a supplied binary or creating dist.
python3 scripts/verify-cpu-abi.py --binary "$binary" --dependencies-only
version=$("$binary" --version)
[[ $version =~ ^burncloud[[:space:]]([0-9]+\.[0-9]+\.[0-9]+)$ ]] || exit 1
package_version="${BASH_REMATCH[1]}"
name="burncloud-node-${package_version}-linux-x86_64"
# Record the packaging checkout, not an unverified claim about the binary's build provenance.
source_checkout=$(git rev-parse HEAD)
if [[ -z "$(git status --porcelain --untracked-files=normal)" ]]; then
    source_tree=clean
else
    source_tree=dirty
fi
out="${2:-dist}"
mkdir -p "$out"
temp=$(mktemp -d)
trap 'rm -rf -- "$temp"' EXIT
dir="$temp/$name"
mkdir -p "$dir"/{deploy,docs,examples,scripts}
install -m 755 "$binary" "$dir/burncloud"
install -m 644 README.md THIRD-PARTY-NOTICES.txt "$dir/"
install -m 644 examples/Modelfile{,.local} "$dir/examples/"
install -m 644 docs/{deployment,p2p,release,verification,verification-0.1.0,verification-0.2.0}.md docs/{p2p-ui.png,measurements-0.2.0.json} "$dir/docs/"
install -m 644 deploy/burncloud-node.service deploy/test-user.py "$dir/deploy/"
install -m 755 deploy/burncloud-node-user.sh "$dir/deploy/"
install -m 644 scripts/check_sdks.py scripts/test-distribution.py scripts/benchmark-peer-receiver.py scripts/benchmark-peer-sender.py scripts/verify-release-candidate.py scripts/verify-cpu-abi.py scripts/test-runtime-resilience.py scripts/verify-continuity-journal.py scripts/test-cpu-isa.py scripts/test-sdk-acceptance.py scripts/requirements-sdk-linux-x86_64-py312.txt "$dir/scripts/"
(cd "$dir"
    binary_checksum=$(sha256sum burncloud)
    printf '%s\n' "$binary_checksum" > SHA256SUMS
    printf 'package_version=%s\npackaging_checkout_sha=%s\npackaging_tree=%s\nbinary_sha256=%s\n' \
        "$package_version" "$source_checkout" "$source_tree" "${binary_checksum%% *}" > BUILD-INFO
    sha256sum -c SHA256SUMS
)
tar -C "$temp" -czf "$out/$name.tar.gz" "$name"
(cd "$out" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256" && sha256sum -c "$name.tar.gz.sha256")
