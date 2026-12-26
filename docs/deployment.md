# BurnCloud Node 的 Linux 单用户服务

本页说明如何安装客户端程序、升级服务和回退二进制版本。服务管理使用 systemd 用户会话。整个流程无需 sudo，不会创建系统账号，也不会下载模型。已启用的模型分享在服务重启后仍可能恢复。请在个人账号中操作。

## 准备

需要 Bash、systemctl、curl、flock、cmp 和 GNU coreutils。使用普通用户登录 Linux，在仓库根目录执行以下命令。

```sh
systemctl --user list-units --no-pager
bash deploy/burncloud-node-user.sh --help
```

如果无法连接用户管理器，可直接运行 `./target/release/burncloud serve`。不要同时让两个进程占用相同端口或同一模型目录。

## 从 Olama 0.3.0 迁移

首次安装可跳过本节。BurnCloud Node 使用独立的服务名、安装目录和配置文件。安装器不会启停、禁用或删除旧服务。如果 `olama.service` 仍在运行或已启用，安装器会停止操作，避免两个进程争用端口、模型和节点身份。

1. 确认旧服务上没有正在进行的下载或推理任务。记录旧服务的运行和自启动状态。如果使用旧版安装脚本部署，先关闭旧服务及其登录自启动。手动启动的旧进程可在原终端按 Ctrl+C 停止。

   ```sh
   systemctl --user is-active olama.service
   systemctl --user is-enabled olama.service
   systemctl --user disable --now olama.service
   ```

2. 备份旧配置和模型目录。先检查旧配置中的模型路径、网络限制和 P2P 设置。若存在旧配置，安装器要求先准备新配置。下面的命令只复制当前用户拥有的常规配置文件，不覆盖已有目标。请保护配置中的仓库令牌，不要将内容发到公共渠道。

   ```sh
   (
     set -euC
     umask 077
     src="$HOME/.config/olama/service.env"
     dst="$HOME/.config/burncloud-node/service.env"
     test -f "$src" && test -O "$src" && test ! -L "$src" || exit 1
     test ! -e "$dst" && test ! -L "$dst" || exit 1
     mkdir -p "$(dirname "$dst")"
     cat "$src" > "$dst"
   )
   ```

3. 配置文件兼容旧的 `OLAMA_*` 变量，`BURNCLOUD_*` 同名变量优先。迁移私有仓库时需一起更新仓库地址和令牌变量的前缀，防止旧令牌被发给新地址。仓库地址和令牌必须使用相同的前缀，请一并迁移 `BURNCLOUD_REGISTRY` 和 `BURNCLOUD_REGISTRY_TOKEN`。新仓库地址不会继承旧前缀的令牌。

   若未指定模型路径，默认使用 `~/.burncloud/models`。新目录不存在时会沿用已有的 `~/.olama/models`，可继续使用旧权重、断点和节点身份。若两个目录都存在，请将 `BURNCLOUD_MODELS` 设为要沿用的绝对路径。不要同时运行两个服务读取同一个目录。
4. 按下节安装并验证模型列表及 P2P 设置。若需恢复旧版，先执行 `systemctl --user disable --now burncloud-node.service`，核对数据兼容性，然后按先前记录的状态恢复旧服务。旧版原本随登录启动且处于运行状态时，可执行 `systemctl --user enable --now olama.service`。

## 安装

任选一种方式。安装成功后，服务会立即启动并在该用户后续登录时自动启动。注销后的持续运行取决于主机的用户会话策略。升级和回退会短暂中断服务，请避开正在生成或下载的任务。

**本地构建**

```sh
cargo build --locked --release
bash deploy/burncloud-node-user.sh install
```

默认读取 `target/release/burncloud`。如果已设置 `CARGO_TARGET_DIR`，则读取该目录下的 `release/burncloud`。可传入显式路径覆盖默认值。

**已解压的 Linux 预编译程序**

在解压目录执行下面的命令。请先从可信发布渠道独立取得可执行文件的 SHA-256，并设置 `BURNCLOUD_BINARY_SHA256`。摘要对应解压后的程序文件，不能用压缩包的摘要代替。预编译包要求的 CPU 指令和动态库见项目 README。

```sh
bash deploy/burncloud-node-user.sh install ./burncloud \
  --sha256 "${BURNCLOUD_BINARY_SHA256:?请提供程序的 SHA-256}"
```

文件先复制到私有暂存目录，校验完成后才执行版本检查。省略 `--sha256` 时仅在本机记录摘要。它可以发现后续损坏，无法证明来源。请仅安装可信程序。

## 配置和验证

默认监听 127.0.0.1:11434，浏览器可打开 [本机界面](http://127.0.0.1:11434/ui)。脚本核对服务主进程实际执行的文件、版本接口响应和进程存活状态。该检查不能证明某个模型可用。

```sh
bash deploy/burncloud-node-user.sh status
"$HOME/.local/lib/burncloud-node/burncloud" list
"$HOME/.local/lib/burncloud-node/burncloud" p2p status
```

用户配置保存在 `~/.config/burncloud-node/service.env`，权限应为 600。可以在首次安装前手动创建，也可在安装后编辑。保留且仅保留一行格式为 `BURNCLOUD_HOST=127.0.0.1:端口` 的监听配置。以下为更换端口并禁用模型仓库和 P2P 的示例。

```ini
BURNCLOUD_HOST=127.0.0.1:11435
BURNCLOUD_P2P=off
BURNCLOUD_REGISTRY=off
```

修改后执行以下命令。环境文件由 systemd 读取，终端需要另行设置同一地址。文件内的模型目录如需定制，请给出绝对路径。

```sh
systemctl --user restart burncloud-node.service
export BURNCLOUD_HOST=127.0.0.1:11435
bash deploy/burncloud-node-user.sh status
"$HOME/.local/lib/burncloud-node/burncloud" list
```

使用自己的 Rust 程序直接部署本地 GGUF。若只需执行一次推理，可使用 `infer`，无需安装本节的用户服务。

```sh
client="$HOME/.local/lib/burncloud-node/burncloud"
"$client" deploy local --file ./model.gguf --offline --keep-alive 30m --json
"$client" run local "Hello"
"$client" stop local
"$client" infer ./model.gguf "Hello"
```

管理接口没有多用户鉴权，仅应通过本机回环访问。节点传输由独立协议处理，详见 [P2P 配置](p2p.md)。

## 升级和恢复

再次执行安装命令即可升级。相同二进制文件且服务健康时，脚本保留当前进程。升级时会将新文件保存在 `~/.local/lib/burncloud-node/releases/`，以 SHA-256 命名。切换程序链接后，服务在约 25 秒内没有通过检查时，脚本尝试恢复原程序。原服务此前在运行时，也会尝试启动并验证原版本。

```sh
bash deploy/burncloud-node-user.sh rollback
bash deploy/burncloud-node-user.sh status
```

回退会交换当前版本和上个成功版本，第一次安装后没有回退目标。脚本在使用备份前重新验证摘要。历史程序保留在本地，可按需检查磁盘占用。安装器不会删除模型、配置、授权、凭证或断点文件。回退只切换程序，不能撤销配置变更或数据格式迁移。跨版本升级前请在服务停止后自行备份需要保留的配置和数据。

如果启动失败，检查端口冲突、模型目录占用、配置权限及动态库。手动停止或再次启用时使用下列命令。

```sh
journalctl --user -u burncloud-node.service -n 40
systemctl --user disable --now burncloud-node.service
systemctl --user enable --now burncloud-node.service
```

## 隔离测试

```sh
python3 deploy/test-user.py target/release/burncloud
```

测试需要 Python 3、可运行的 Linux 程序以及临时磁盘空间。它使用临时主目录、模拟的 systemctl 和真实的 BurnCloud Node 进程，通过随机回环端口探测版本。测试覆盖旧版服务冲突、旧配置迁移、新旧变量优先级、首次失败、正常安装、摘要不符、同版本重复安装、升级、回退、升级失败恢复、备份损坏和模型目录保留。它不更改实际账号的用户服务。真实的 systemd 登录启动和注销行为仍需在部署主机上验证。

## 标准 Ubuntu CI 中的真实用户服务测试

`deploy/test-user-systemd.sh` 只允许在 GitHub-hosted Linux VM（PID 1 为 systemd、非 root runner）执行；若发现已有服务或配置将拒绝。使用真实 systemd 用户总线和临时启用的 linger，校验 CI 解包二进制及运行中 MainPID 的实际摘要，执行安装、重启、真实 384 维 all-minilm 模型请求、同版本不同摘要的受控切换及回退。固定模型文件仅作公开测试样本，服务本身关闭仓库和 P2P。该默认检查不证明普通登录/注销启动行为、不等同真实跨版本升级，也不覆盖其他目标发行版。0.3.2 候选分支额外下载先前冻结、独立固定摘要的 0.3.1 CPU包（CI 51706781717），测试真实用户服务安装旧版本、升级/重启新版本、回退旧版本，核对旧模型清单、OpenAI时间字段和实际运行二进制摘要，确认真实模型仍可用。旧制品过期时该分支验收应改用另一个已验证且授权的原始制品，不能以同版本假装跨版本。

## 推理 CPU 预检

新版可用 `burncloud check-cpu` 在不加载模型、不启动服务、不联网的情况下检查 CPU/OS 推理要求。安装器在校验摘要后、切换程序链接和重启之前检查目标程序；不支持时原服务保持不变。旧版推理包没有该命令时，Linux x86_64 使用内核报告的 CPU 特征进行保守检查。轻量下载构建无需推理指令集。
# Native Windows CPU pilot (experimental, not a production installer)

The `Native Windows CPU pilot (no GPU)` workflow builds and tests a native x64 Windows executable on an isolated standard hosted runner. The Windows product path is native EXE + local GGUF + native CPU/CUDA; WSL is not a supported runtime or acceptance substitute, and Docker is not a prerequisite. This pilot is intentionally not a CUDA, installer/service, Windows desktop, cross-ISP, or 24-hour acceptance claim. No persistent self-hosted runner is required on a household computer. The artifact contains the native executable, its SHA-256, the source-bound real CPU pilot report and the base plus additional Windows Cargo notices; the workflow rejects an unverified notice inventory before upload. Only use the matching verified artifact in a dedicated local test directory.

The Windows hardware probe uses a fixed system PowerShell executable and a fixed local read-only CIM memory query (no profiles, user module paths, arbitrary shell arguments or remote queries) and checks only fixed system/driver locations for `nvidia-smi.exe`. Missing or invalid output is unknown. For now, Windows P2P defaults off and explicit P2P/Worker sharing is rejected until the private identity/key ACL and lifecycle contracts are independently verified. The smart recommendation does not certify physical GPU execution; RTX 3060 SM86 still needs a distinct CUDA compile and physical test. Do not install WSL or change existing applications, services, drivers, or firewall rules merely to use this pilot.
