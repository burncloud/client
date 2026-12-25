#!/usr/bin/env bash
# Runs only on an explicitly disposable standard GitHub-hosted Linux VM.
# A lingering user manager is real systemd, but not ordinary login/logout proof.
set -euo pipefail
umask 077
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted && ${RUNNER_OS:-} == Linux ]] || { echo 'Disposable GitHub-hosted Linux VM required' >&2; exit 2; }
[[ $(ps -p 1 -o comm=) == systemd && $EUID != 0 && $HOME == /* && $HOME != / ]] || { echo 'PID 1 must be systemd, and runner must be non-root' >&2; exit 2; }
[[ ( $# == 1 || $# == 3 ) && -f $1 ]] || { echo 'Pass current CPU tarball and optionally a previous tarball plus its pinned SHA-256' >&2; exit 2; }
archive=$(realpath "$1")
previous_archive=''
previous_expected=''
if [[ $# == 3 ]]; then
    [[ -f $2 && $3 =~ ^[0-9a-f]{64}$ ]] || { echo 'Invalid previous archive or pin' >&2; exit 2; }
    previous_archive=$(realpath "$2")
    previous_expected=$3
fi
work=$(mktemp -d "${RUNNER_TEMP:?}/burncloud-systemd.XXXXXXXX")
uid=$(id -u)
owner=$(id -un)
unit=burncloud-node.service
config="$HOME/.config/burncloud-node"
install_dir="$HOME/.local/lib/burncloud-node"
unit_file="$HOME/.config/systemd/user/$unit"
[[ ! -e $config && ! -L $config && ! -e $install_dir && ! -L $install_dir && ! -e $unit_file && ! -L $unit_file ]] || { echo 'Refuse to overwrite any existing BurnCloud service files' >&2; exit 2; }
[[ ! -e $HOME/.config/olama/service.env ]] || { echo 'Existing legacy config; refusing' >&2; exit 2; }
export XDG_RUNTIME_DIR="/run/user/$uid" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" XDG_CONFIG_HOME="$HOME/.config"
linger_before=$(loginctl show-user "$owner" --property=Linger --value 2>/dev/null || printf no)
linger_enabled=0
manager_ready=0
managed_by_test=0
cleanup() {
    local result=$?
    trap - EXIT
    if (( managed_by_test )); then
        if (( result != 0 )); then journalctl --user -u "$unit" -n 25 --no-pager || true; fi
        systemctl --user disable --now "$unit" >/dev/null 2>&1 || true
    fi
    if (( linger_enabled )); then sudo loginctl disable-linger "$owner" || true; fi
    rm -rf -- "$work"
    exit "$result"
}
trap cleanup EXIT
if [[ $linger_before != yes ]]; then sudo loginctl enable-linger "$owner"; linger_enabled=1; fi
sudo systemctl start "user@$uid.service"
for _ in $(seq 1 30); do
    if [[ -S $XDG_RUNTIME_DIR/bus ]] && systemctl --user list-units --no-pager --no-legend >/dev/null; then manager_ready=1; break; fi
    sleep 1
done
(( manager_ready )) || { echo 'Real systemd user bus unavailable' >&2; exit 1; }
fragment=$(systemctl --user show --property=FragmentPath --value "$unit") || { [[ $? == 4 && -z $fragment ]] || exit 1; }
if [[ -n $fragment ]] || systemctl --user is-active --quiet "$unit" || systemctl --user is-enabled --quiet "$unit" 2>/dev/null; then echo 'Existing service; refusing' >&2; exit 2; fi
managed_by_test=1
printf 'PID1=%s; UID=%s; user manager=linger smoke (not login/logout)\n' "$(ps -p 1 -o comm=)" "$uid"
(cd "$(dirname "$archive")" && sha256sum -c "$(basename "$archive").sha256")
mkdir "$work/current"
tar -xzf "$archive" -C "$work/current"
pkg=$(find "$work/current" -mindepth 1 -maxdepth 1 -type d -name 'burncloud-node-*-linux-x86_64' -print -quit)
[[ -n $pkg && -x $pkg/burncloud ]] || { echo 'Missing extracted CLI' >&2; exit 1; }
(cd "$pkg" && sha256sum -c SHA256SUMS)
primary_hash=$(sha256sum < "$pkg/burncloud"); primary_hash=${primary_hash%% *}
installer="$pkg/deploy/burncloud-node-user.sh"
previous_pkg=''
previous_hash=''
if [[ -n $previous_archive ]]; then
    previous_actual=$(sha256sum < "$previous_archive"); previous_actual=${previous_actual%% *}
    [[ $previous_actual == "$previous_expected" ]] || { echo 'Previous pinned archive digest mismatch' >&2; exit 1; }
    (cd "$(dirname "$previous_archive")" && sha256sum -c "$(basename "$previous_archive").sha256")
    mkdir "$work/previous"
    tar -xzf "$previous_archive" -C "$work/previous"
    previous_pkg=$(find "$work/previous" -mindepth 1 -maxdepth 1 -type d -name 'burncloud-node-*-linux-x86_64' -print -quit)
    [[ -n $previous_pkg && -x $previous_pkg/burncloud ]]
    (cd "$previous_pkg" && sha256sum -c SHA256SUMS)
    previous_hash=$(sha256sum < "$previous_pkg/burncloud"); previous_hash=${previous_hash%% *}
    [[ $previous_hash != "$primary_hash" && $("$previous_pkg/burncloud" --version) != $("$pkg/burncloud" --version) ]] || { echo 'Cross-version mode requires two genuinely different versions' >&2; exit 1; }
    printf 'Cross-version previous=%s SHA=%s, current=%s SHA=%s\n' "$("$previous_pkg/burncloud" --version)" "$previous_hash" "$("$pkg/burncloud" --version)" "$primary_hash"
fi
port=$(python3 - <<'PY'
import socket
with socket.socket() as sock:
    sock.bind(('127.0.0.1', 0))
    print(sock.getsockname()[1])
PY
)
mkdir -p "$config"
cat > "$config/service.env" <<EOF
BURNCLOUD_HOST=127.0.0.1:$port
BURNCLOUD_MODELS=$work/models
BURNCLOUD_P2P=off
BURNCLOUD_REGISTRY=off
BURNCLOUD_NUM_THREAD=1
EOF
export BURNCLOUD_HOST="127.0.0.1:$port"
printf 'Primary package SHA-256 %s\n' "$primary_hash"
check_service() {
    local expected=$1 pid actual
    bash "$installer" status
    pid=$(systemctl --user show --property=MainPID --value "$unit")
    [[ $pid =~ ^[1-9][0-9]*$ ]] && [[ /proc/$pid/exe -ef $install_dir/burncloud ]]
    actual=$(sha256sum < "/proc/$pid/exe"); actual=${actual%% *}
    [[ $actual == "$expected" ]] || { echo "Unexpected running digest $actual" >&2; exit 1; }
    curl -q --noproxy '*' -fsS --max-time 10 "http://$BURNCLOUD_HOST/api/runtime" | python3 -c 'import json,sys; r=json.load(sys.stdin); assert r["product"]=="BurnCloud Node" and r["inference"] is True; print(r["version"])'
    printf 'MainPID=%s executable SHA-256=%s\n' "$pid" "$actual"
}
verify_model() {
    "$install_dir/burncloud" embed ci-vector 'systemd rollback acceptance' | python3 -c 'import json,sys,math; v=json.load(sys.stdin); assert len(v)==384 and all(math.isfinite(x) for x in v); print("Embedding dimensions",len(v))'
}
if [[ -n $previous_pkg ]]; then
    bash "$previous_pkg/deploy/burncloud-node-user.sh" install "$previous_pkg/burncloud" --sha256 "$previous_hash"
    check_service "$previous_hash"
else
    bash "$installer" install "$pkg/burncloud" --sha256 "$primary_hash"
    check_service "$primary_hash"
fi
# Fixed raw fixture, no model service, never re-share. Registry is disabled.
weight="$work/all-minilm.gguf"
pin=797b70c4edf85907fe0a49eb85811256f65fa0f7bf52166b147fd16be2be4662
curl -fLsS --retry 2 --max-time 180 "https://registry.ollama.ai/v2/library/all-minilm/blobs/sha256:$pin" -o "$weight"
printf '%s  %s\n' "$pin" "$weight" | sha256sum -c
"$install_dir/burncloud" deploy ci-vector --file "$weight" --sha256 "$pin" --offline --json
verify_model
if [[ -n $previous_pkg ]]; then
    curl -q --noproxy '*' -fsS --max-time 10 "http://$BURNCLOUD_HOST/api/tags" > "$work/before-tags.json"
    curl -q --noproxy '*' -fsS --max-time 10 "http://$BURNCLOUD_HOST/v1/models" > "$work/before-openai.json"
    bash "$installer" install "$pkg/burncloud" --sha256 "$primary_hash"
    check_service "$primary_hash"
    verify_model
    curl -q --noproxy '*' -fsS --max-time 10 "http://$BURNCLOUD_HOST/api/tags" > "$work/after-tags.json"
    curl -q --noproxy '*' -fsS --max-time 10 "http://$BURNCLOUD_HOST/v1/models" > "$work/after-openai.json"
    cmp "$work/before-tags.json" "$work/after-tags.json"
    cmp "$work/before-openai.json" "$work/after-openai.json"
    systemctl --user restart "$unit"
    for _ in $(seq 1 30); do if bash "$installer" status >/dev/null 2>&1; then break; fi; sleep 1; done
    check_service "$primary_hash"
    verify_model
    bash "$installer" rollback
    check_service "$previous_hash"
    verify_model
    curl -q --noproxy '*' -fsS --max-time 10 "http://$BURNCLOUD_HOST/api/tags" > "$work/rollback-tags.json"
    curl -q --noproxy '*' -fsS --max-time 10 "http://$BURNCLOUD_HOST/v1/models" > "$work/rollback-openai.json"
    cmp "$work/before-tags.json" "$work/rollback-tags.json"
    cmp "$work/before-openai.json" "$work/rollback-openai.json"
    echo 'PASS actual real systemd cross-version upgrade/restart/rollback, model metadata preserved and real embedding. Linger smoke; ordinary login/logout not tested.'
    exit 0
fi
systemctl --user restart "$unit"
for _ in $(seq 1 30); do if bash "$installer" status >/dev/null 2>&1; then break; fi; sleep 1; done
check_service "$primary_hash"
verify_model
# Add a harmless ELF trailing byte to create a separate digest, same program
# version/behavior. This is a mechanical rollback test, not cross-version upgrade.
cp "$pkg/burncloud" "$work/variant"
printf '\000' >> "$work/variant"
variant_hash=$(sha256sum < "$work/variant"); variant_hash=${variant_hash%% *}
[[ $variant_hash != "$primary_hash" && $("$work/variant" --version) == $("$pkg/burncloud" --version) ]]
bash "$installer" install "$work/variant" --sha256 "$variant_hash"
check_service "$variant_hash"
verify_model
bash "$installer" rollback
check_service "$primary_hash"
verify_model
echo 'PASS actual systemd user-manager install/restart/digest rollback and real embedding. Same version variant; ordinary login/logout and cross-version upgrade not tested.'
