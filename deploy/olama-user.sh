#!/usr/bin/env bash
# Linux 用户服务。仅对显式指定或本地构建的可信二进制文件执行操作。
set -euo pipefail
umask 077
die() { printf 'Olama 部署失败。%s\n' "$*" >&2; exit 1; }
usage() {
    cat <<'HELP'
bash deploy/olama-user.sh install [可执行文件] [--sha256 64位十六进制摘要]
bash deploy/olama-user.sh status
bash deploy/olama-user.sh rollback
HELP
}
action=${1:-help}
case "$action" in
    help|-h|--help) usage; exit 0 ;;
    install|status|rollback) shift ;;
    *) usage >&2; exit 2 ;;
esac
[[ $(uname -s) == Linux && $HOME == /* && $HOME != / ]] || die '需要 Linux 和非根绝对主目录。'
(( EUID != 0 )) || die '请在普通用户的登录会话中运行，不要使用 sudo。'
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
base="$HOME/.local/lib/olama"
current="$base/olama"
previous="$base/previous"
config="$HOME/.config/olama/service.env"
unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/olama.service"
[[ $unit == /* ]] || die 'XDG_CONFIG_HOME 必须为绝对路径。'
ctl() { systemctl --user "$@"; }
hash() { local line; line=$(sha256sum < "$1") || return 1; printf '%s' "${line%% *}"; }
version() {
    local v
    v=$(timeout 10 "$1" --version) || return 1
    [[ $v =~ ^olama[[:space:]]([0-9]+\.[0-9]+\.[0-9]+[a-zA-Z0-9.+-]*)$ ]] || return 1
    printf '%s' "${BASH_REMATCH[1]}"
}
path=""
expected=""
if [[ $action == install ]]; then
    path="${CARGO_TARGET_DIR:-$here/../target}/release/olama"
    if [[ $# -gt 0 && $1 != --sha256 ]]; then path=$1; shift; fi
    if [[ $# -eq 2 && $1 == --sha256 ]]; then
        expected=${2,,}
        [[ $expected =~ ^[a-f0-9]{64}$ ]] || die 'SHA-256 格式错误。'
        shift 2
    fi
    [[ -f $path && -r $path ]] || die "找不到可执行文件 $path。请先构建或提供文件路径。"
fi
[[ $# == 0 ]] || { usage >&2; exit 2; }
for dep in systemctl flock curl sha256sum timeout cmp; do
    command -v "$dep" >/dev/null || die "请安装 $dep。"
done
ctl list-units --no-pager --no-legend olama.service >/dev/null ||
    die '无法连接 systemd 用户管理器。请登录该用户会话，或手动运行 olama serve。'
for dir in "$base" "$base/releases"; do
    [[ ! -L $dir ]] || die "拒绝使用符号链接目录 $dir。"
    if [[ $action == install ]]; then mkdir -p "$dir"; fi
    [[ -d $dir && -O $dir ]] || die "找不到当前用户拥有的安装目录 $dir。"
    mode=$(stat -c %a "$dir")
    (( (8#$mode & 022) == 0 )) || die "请取消其他用户对 $dir 的写权限。"
done
exec 9<"$base"
flock -n 9 || die '另一项部署正在进行。'
# 仅接管本工具创建的文件，拒绝覆盖已有的独立服务和可执行文件。
managed() {
    local target
    target=$(readlink -- "$1") || return 1
    [[ $target =~ ^releases/([0-9a-f]{64})$ && -f $1 && -x $1 && ! -L $base/$target ]] &&
        [[ $(hash "$1") == "${target#releases/}" ]]
}
old=''
if [[ -e $current || -L $current ]]; then
    managed "$current" || die '当前版本的链接或摘要异常，请检查安装目录。'
    old=$(readlink "$current")
elif [[ $action != install ]]; then
    die '尚未安装服务。'
fi
if [[ -e $previous || -L $previous ]]; then
    [[ -L $previous && $(readlink "$previous") =~ ^releases/[0-9a-f]{64}$ ]] ||
        die "拒绝覆盖非受管备份 $previous。"
fi
# 不同 systemd 版本对未创建的单元可能返回空值或状态码 4。
fragment=$(ctl show --property=FragmentPath --value olama.service) ||
    { [[ $? == 4 && -z $fragment ]] || die '无法读取现有服务。'; }
[[ -z $fragment || $fragment == "$unit" ]] || die "已有其他同名服务 $fragment。"
if [[ -e $unit || -L $unit ]]; then
    [[ ! -L $unit && -f $unit ]] && cmp -s "$here/olama.service" "$unit" ||
        die "拒绝覆盖已有的非受管服务 $unit。"
elif [[ $action != install || -n $old ]]; then
    die "缺少已安装的服务文件 $unit。"
fi
if [[ $action == install && ! -e $config && ! -L $config ]]; then
    mkdir -p "$(dirname "$config")"
    (set -C; printf 'OLAMA_HOST=127.0.0.1:11434\n' > "$config")
fi
[[ -f $config && -O $config && ! -L $config ]] || die "缺少受保护的配置文件 $config。"
mode=$(stat -c %a "$config")
(( (8#$mode & 077) == 0 )) || die "请将配置文件权限改为 600，文件路径为 $config。"
# 不执行配置文件中的任何命令。只识别明确的 IPv4 回环地址。
host=''
while IFS= read -r line || [[ -n $line ]]; do
    if [[ $line =~ ^[[:space:]]*OLAMA_HOST[[:space:]]*= ]]; then
        [[ -z $host && $line =~ ^OLAMA_HOST=127\.0\.0\.1:([1-9][0-9]{0,4})$ ]] &&
            (( BASH_REMATCH[1] <= 65535 )) ||
            die "请在 $config 中保留一行 OLAMA_HOST=127.0.0.1:端口。"
        host=${line#*=}
    fi
done < "$config"
[[ -n $host ]] || die "请在 $config 中设置 OLAMA_HOST=127.0.0.1:11434。"
probe() {
    local pid response
    pid=$(ctl show --property=MainPID --value olama.service) || return 1
    [[ $pid =~ ^[1-9][0-9]*$ && /proc/$pid/exe -ef $current ]] || return 1
    response=$(curl -q --noproxy '*' -fs --max-time 2 --max-filesize 2048 "http://$host/api/version") || return 1
    [[ $response == "{\"version\":\"$1\"}" ]] && ctl is-active --quiet olama.service &&
        [[ $(ctl show --property=MainPID --value olama.service) == "$pid" ]]
}
ready() {
    local deadline=$((SECONDS+25))
    while (( SECONDS < deadline )); do
        if probe "$1"; then return 0; fi
        if ctl is-failed --quiet olama.service; then break; fi
        sleep 0.5
    done
    return 1
}
diagnose() {
    printf '检查 %s 的端口和模型目录占用情况。查看日志请运行 journalctl --user -u olama.service -n 40。\n' "$host" >&2
}
if [[ $action == status ]]; then
    v=$(version "$current") || die '当前可执行文件无法启动。'
    probe "$v" || { diagnose; die '服务未就绪，或监听进程与当前版本不一致。'; }
    printf 'Olama %s 运行正常  http://%s/ui\n' "$v" "$host"
    exit 0
fi

work=$(mktemp -d "$base/.stage.XXXXXXXX")
switched=0
installed_unit=0
staged_unit=''
was_running=0
switch_to() {
    ln -s -- "$1" "$work/next" && mv -Tf -- "$work/next" "$2"
}
finish() {
    local result=$?
    trap - EXIT INT TERM
    set +e
    if (( switched )); then
        diagnose
        ctl stop olama.service
        if [[ -n $old ]]; then
            rm -f -- "$work/next"
            if switch_to "$old" "$current"; then
                echo '已恢复原可执行文件。' >&2
                if (( was_running )); then
                    ctl reset-failed olama.service >/dev/null 2>&1
                    ctl start olama.service && ready "$(version "$current")" ||
                        echo '原服务未恢复健康，请检查日志。' >&2
                fi
            else
                printf '请手动恢复原版本 %s/%s。\n' "$base" "$old" >&2
            fi
        else
            rm -f -- "$current"
        fi
    fi
    if (( installed_unit )); then
        ctl disable olama.service >/dev/null 2>&1
        rm -f -- "$unit"
        ctl daemon-reload
    fi
    if [[ -n ${staged_unit:-} ]]; then rm -f -- "$staged_unit"; fi
    rm -rf -- "$work"
    exit "$result"
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [[ $action == install ]]; then
    install -m 700 -- "$path" "$work/candidate"
    digest=$(hash "$work/candidate")
    [[ -z $expected || $digest == "$expected" ]] || die '二进制文件 SHA-256 不匹配。'
    target="releases/$digest"
    if [[ -e $base/$target || -L $base/$target ]]; then
        [[ -f $base/$target && ! -L $base/$target && -x $base/$target && $(hash "$base/$target") == "$digest" ]] ||
            die '历史版本损坏，拒绝覆盖。'
    else
        mv -T -- "$work/candidate" "$base/$target"
    fi
else
    managed "$previous" || die '没有可用且校验通过的回退版本。'
    target=$(readlink "$previous")
fi
v=$(version "$base/$target") || die '二进制文件无法运行。请检查架构、动态库和 CPU 兼容性。'
if [[ ! -e $unit ]]; then
    mkdir -p "$(dirname "$unit")"
    # 先完整写入临时文件，再以不可覆盖的方式发布服务单元。
    staged_unit=$(mktemp "$unit.XXXXXXXX")
    cat "$here/olama.service" > "$staged_unit"
    ln -T -- "$staged_unit" "$unit"
    installed_unit=1
fi
ctl daemon-reload
if ctl is-active --quiet olama.service; then was_running=1; fi
if [[ $old != "$target" ]] || ! probe "$v"; then
    switch_to "$target" "$current"
    switched=1
    ctl reset-failed olama.service >/dev/null 2>&1 || :
    ctl restart olama.service
    ready "$v" || die '新服务未通过健康检查。'
fi
if (( installed_unit )); then ctl enable olama.service; fi
if [[ -n $old && $old != "$target" ]]; then switch_to "$old" "$previous"; fi
switched=0
installed_unit=0
printf 'Olama %s 已就绪  http://%s/ui\n' "$v" "$host"
printf '命令行可执行文件  %s\n' "$current"
