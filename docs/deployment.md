# Linux 单用户服务部署

本页说明如何安装客户端程序、升级服务和回退二进制版本。服务管理使用 systemd 用户会话。整个流程无需 sudo，不会创建系统账号，也不会下载模型。已启用的模型分享在服务重启后仍可能恢复。请在个人账号中操作。

## 准备

需要 Bash、systemctl、curl、flock 和 GNU coreutils。使用普通用户登录 Linux，在仓库根目录执行以下命令。

```sh
systemctl --user list-units --no-pager
bash deploy/olama-user.sh --help
```

如果无法连接用户管理器，可直接运行 `./target/release/olama serve`。不要同时让两个进程占用相同端口或同一模型目录。

## 安装

任选一种方式。安装成功后，服务会立即启动并在该用户后续登录时自动启动。注销后的持续运行取决于主机的用户会话策略。升级和回退会短暂中断服务，请避开正在生成或下载的任务。

**本地构建**

```sh
cargo build --locked --release
bash deploy/olama-user.sh install
```

默认读取 `target/release/olama`。如果已设置 `CARGO_TARGET_DIR`，则读取该目录下的 `release/olama`。可传入显式路径覆盖默认值。

**已解压的 Linux 预编译程序**

请先从可信发布渠道独立取得可执行文件的 SHA-256，设置下列两个环境变量。摘要对应解压后的程序文件，不能用压缩包的摘要代替。预编译包要求的 CPU 指令和动态库见项目 README。

```sh
bash deploy/olama-user.sh install "${OLAMA_BINARY:?请指定程序路径}" \
  --sha256 "${OLAMA_BINARY_SHA256:?请提供程序的 SHA-256}"
```

文件先复制到私有暂存目录，校验完成后才执行版本检查。省略 `--sha256` 时仅在本机记录摘要。它可以发现后续损坏，无法证明来源。请仅安装可信程序。

## 配置和验证

默认监听 127.0.0.1:11434，浏览器可打开 [本机界面](http://127.0.0.1:11434/ui)。脚本核对服务主进程实际执行的文件、版本接口响应和进程存活状态。该检查不能证明某个模型可用。

```sh
bash deploy/olama-user.sh status
"$HOME/.local/lib/olama/olama" list
"$HOME/.local/lib/olama/olama" p2p status
```

用户配置保存在 `~/.config/olama/service.env`，权限应为 600。可以在首次安装前手动创建，也可在安装后编辑。保留且仅保留一行格式为 `OLAMA_HOST=127.0.0.1:端口` 的监听配置。以下为更换端口并禁用模型仓库和 P2P 的示例。

```ini
OLAMA_HOST=127.0.0.1:11435
OLAMA_P2P=off
OLAMA_REGISTRY=off
```

修改后执行以下命令。环境文件由 systemd 读取，终端需要另行设置同一地址。文件内的模型目录如需定制，请给出绝对路径。

```sh
systemctl --user restart olama.service
export OLAMA_HOST=127.0.0.1:11435
bash deploy/olama-user.sh status
"$HOME/.local/lib/olama/olama" list
```

使用自己的 Rust 程序直接部署本地 GGUF。若只需执行一次推理，可使用 `infer`，无需安装本节的用户服务。

```sh
client="$HOME/.local/lib/olama/olama"
"$client" deploy local --file ./model.gguf --offline --keep-alive 30m --json
"$client" run local "Hello"
"$client" stop local
"$client" infer ./model.gguf "Hello"
```

管理接口没有多用户鉴权，仅应通过本机回环访问。节点传输由独立协议处理，详见 [P2P 配置](p2p.md)。

## 升级和恢复

再次执行安装命令即可升级。相同二进制文件且服务健康时，脚本保留当前进程。升级时会将新文件保存在 `~/.local/lib/olama/releases/`，以 SHA-256 命名。切换程序链接后，服务在约 25 秒内没有通过检查时，脚本尝试恢复原程序。原服务此前在运行时，也会尝试启动并验证原版本。

```sh
bash deploy/olama-user.sh rollback
bash deploy/olama-user.sh status
```

回退会交换当前版本和上个成功版本，第一次安装后没有回退目标。脚本在使用备份前重新验证摘要。历史程序保留在本地，可按需检查磁盘占用。安装器不会删除模型、配置、授权、凭证或断点文件。回退只切换程序，不能撤销配置变更或数据格式迁移。跨版本升级前请在服务停止后自行备份需要保留的配置和数据。

如果启动失败，检查端口冲突、模型目录占用、配置权限及动态库。手动停止或再次启用时使用下列命令。

```sh
journalctl --user -u olama.service -n 40
systemctl --user disable --now olama.service
systemctl --user enable --now olama.service
```

## 隔离测试

```sh
python3 deploy/test-user.py target/release/olama
```

测试需要 Python 3、可运行的 Linux 程序以及临时磁盘空间。它使用临时主目录、模拟的 systemctl 和真实的 Olama 进程，通过随机回环端口探测版本。测试覆盖首次失败、正常安装、摘要不符、同版本重复安装、升级、回退、升级失败恢复、备份损坏和模型目录保留。它不更改实际账号的用户服务。真实的 systemd 登录启动和注销行为仍需在部署主机上验证。
