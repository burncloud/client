# BurnCloud Node 0.3.2（候选版本）

BurnCloud Node 是独立的 Rust 本地模型运行时。它实现 Ollama 常用命令和部分 HTTP 接口，可以直接从单文件 GGUF 生成文本和向量。无需安装、启动或调用 Ollama。

Rust 负责下载、模型库、校验、模板、推理队列、模型驻留与卸载、命令行和 HTTP 服务。计算层通过 `llama-cpp-2` 在进程内调用 C/C++ 的 llama.cpp。网页使用内嵌的 HTML、CSS 和 JavaScript。程序运行无需 Node.js 或 Python。软件包不含权重。

### 从 0.3.1 升级到 0.3.2 候选版

0.3.2 包含 P2P 路由采样统计、真实用户服务与冷缓存测速回归、直接时间依赖维护修复；保留既有模型目录、凭证和时间字段兼容。先备份模型库及配置，核对已验收软件包和校验值；升级与回退会短暂中断服务。[候选包验收及发布流程](docs/release.md)。候选版不是正式发布。

### 从 0.3.0 升级

- 可执行文件改名为 `burncloud`，Cargo 包名为 `burncloud-node`。请同时更新本地服务、脚本和客户端。只运行独立推理时无需安装后台服务。
- 新配置以 `BURNCLOUD_` 开头。未设置时仍可使用旧版 `OLAMA_` 变量。私有仓库地址与令牌需使用同一前缀。程序不会读取其他产品的 `OLLAMA_` 配置。
- 新安装将数据存入 `~/.burncloud/models`。新目录不存在且已有 `~/.olama/models` 时，程序直接复用旧目录，包括权重、下载断点和节点身份。若两个目录都存在，以新目录为准。可用 `BURNCLOUD_MODELS` 指定其他目录，程序不会自动合并目录。
- 网页沿用同一浏览器、主机名和端口下的旧设置与聊天记录。新节点能读取原有 P2P 凭证。向旧节点分发新凭证前，请升级接收端。
- 已安装 Linux 用户服务时，请先阅读[服务迁移步骤](docs/deployment.md)。

## 1. 开始使用

下列命令在解压后的 Linux x86_64 程序目录执行。从源码构建时可在 `target/release` 目录执行。发行的优化版 Linux x86_64 推理包要求 CPU 和操作系统支持 SSE4.2、AVX、AVX2、FMA、F16C、BMI2。可先运行 `./burncloud check-cpu` 无模型、无网络检查，安装和回退在切换服务前也执行检查；推理入口会在调用原生库之前检查，不满足时明确退出而非崩溃；单纯显示版本号不代表支持推理。只有下载的轻量无推理构建不受这一推理要求限制。使用前还请核对 `ldd ./burncloud` 及目标 CPU。较旧 CPU 的通用推理包尚未发布。

### 直接推理

用可信的 GGUF 路径替换示例文件名。此模式不启动服务，不访问仓库和 P2P，也不把文件复制到模型库。可加 `--sha256` 指定从可信渠道取得的摘要。

```sh
./burncloud infer ./chat.gguf "What is the capital of France?" --num-predict 32
./burncloud infer ./embedding.gguf "hello world" --embed --json
```

### 离线部署和复用

在第一个终端运行自己的 Rust 服务。以下设置禁用模型仓库与 P2P。

```sh
BURNCLOUD_REGISTRY=off BURNCLOUD_P2P=off ./burncloud serve
```

在第二个终端执行以下命令。也可以在 [网页](http://127.0.0.1:11434/ui) 选择「导入本地 GGUF」，勾选「导入后预加载」。

```sh
./burncloud deploy demo --file ./chat.gguf --offline --keep-alive 30m --json
./burncloud run demo "What is the capital of France?"
./burncloud ps
./burncloud stop demo
./burncloud deploy demo --offline --verify-only --json
```

`deploy` 首先校验已安装的权重。指定本地文件时，只有同名同摘要才会复用，保留原模型的模板和参数。预加载后核对驻留名称及摘要，成功返回 `ready`。仅校验返回 `verified`。文件损坏会报错，需检查并修复权重。只有确实没有模型清单，且允许下载时才拉取。也可用 `./burncloud run demo --file ./chat.gguf "Hello"` 或 `./burncloud embed vector --file ./embedding.gguf "hello"` 一次完成导入和推理。

若 11434 已占用，在两个终端都先设置 `export BURNCLOUD_HOST=127.0.0.1:11435`，网页同步切换端口。客户端忽略 `OLLAMA_HOST`，发送管理、文件和推理请求之前会检查 `/api/runtime`。旧版服务需同步升级。这项检查用于识别误连，不能替代身份认证。

### 智能入门部署（候选）

在本机运行 `burncloud hardware`（别名 `burncloud recommend`，可加 `--json`），无需打开模型、启动服务或连接网络，观察 CPU、Linux 内存/可见 cgroup 限额、NVIDIA 显存及已知架构，显示保守资源估算。运行服务后 `GET /api/recommendations` 额外使用该服务的后端能力。缺失遥测或多卡/可见设备映射不确定时，不自动推荐 GPU。观测不等于内存预留、模型必然适配或 GPU 实际运行。

网页的「管理模型 → 智能部署」同时显示本机观测与保守推荐；用户确认后从固定摘要来源下载或复用，校验、预加载及真实测试推理通过后自动选中可用模型。下载过程可取消，错误摘要或同名不同权重不覆盖。

首批仅提供两份已真实烟测的固定 F16 GGUF：SmolLM2 135M（文本）与 all-MiniLM-L6-v2（向量）。明确执行 quick-deploy 才会安装或使用固定 SHA-256 权重；已安装同名不同摘要时拒绝覆盖。选择 `--file` 使用准确匹配的本地文件，不联系仓库或 P2P。

```sh
burncloud hardware --json
burncloud serve
# 在第二个终端：明确授权下载固定权重并完成校验、预热及真实测试推理
burncloud quick-deploy chat-small --compute auto --json
# 或本地固定 GGUF，明确使用 CPU
burncloud quick-deploy embedding-small --file ./all-minilm.gguf --compute cpu --json
```

`auto` 只在实际启动的后端报告支持 GPU、单张可识别目标架构且估算内存充足时请求显式 GPU 层；否则保守使用 CPU。资源条件在下载后重新检查，变化时停止而非静默改变选择。输出 `ready` 需要真实固定文本/384维向量烟测及驻留摘要确认，`compute_requested` 只是请求后端；`actual_gpu_placement_verified` 为 false，真实 GPU 验收仍需单独物理遥测。这个小型目录不是完整模型市场，也不保证更大模型/业务负载的显存、磁盘、速度或 SLA。

### 本机所有者控制推理接入（候选）

仅在已启用推理的本地服务上：

```sh
curl -fsS http://127.0.0.1:11434/api/admission
curl -fsS -H 'Content-Type: application/json' -d '{"accepting_new_work":false}' \
  http://127.0.0.1:11434/api/admission
curl -fsS -H 'Content-Type: application/json' -d '{"accepting_new_work":true}' \
  http://127.0.0.1:11434/api/admission
```

关闭接入后，新推理/预加载一律 503，已进入队列及执行中的任务不因此取消。状态区分接入许可、排队、实际运行、已完成、失败、入队后取消和拒绝。仅统计真实推理 worker 的任务，不是显存或物理设备利用率；`drained` 表示接入关闭且没有待执行或活跃推理/预加载，仍可手动卸载已驻留模型，不代表 GPU 已释放，也不保证 HTTP 客户端已收到响应。重启默认恢复本地接入；不增加远程管理能力。

网页的「管理模型 → 节点接单控制」显示真实 worker 排队与执行计数，可明确暂停/恢复接单。状态未知时禁用接单控制，待同源本机 API 再次确认。已接纳任务继续完成；排空不代表物理 GPU 显存释放。

### 本地共享试点（非生产，固定合成任务）

先使用两个独立模型目录与不同 loopback 端口启动 CPU Node，各自以相同权重完成 `quick-deploy chat-small --compute cpu --file ./chat.gguf`。随后使用：

```sh
burncloud pilot serve --authorized-nonproduction \
  --node http://127.0.0.1:11434 --node http://127.0.0.1:11435 \
  --sha256 f535f83ec568d040f88ddc04a199fa6da90923bbb41d4dcaed02caa924d6ef57 \
  --ledger ./synthetic-test.ndjson --listen 127.0.0.1:11436
curl -fsS -H 'Content-Type: application/json' -H 'Idempotency-Key: test-1' \
  -d '{"model":"burncloud-smollm2:135m","prompt":"What is the capital of France?","stream":false}' \
  http://127.0.0.1:11436/api/generate
curl -fsS http://127.0.0.1:11436/api/pilot/status
# 将返回的 ledger.root 保存到独立位置后：
burncloud pilot verify --ledger ./synthetic-test.ndjson --expected-root <已独立保留的root>
```

它只允许显式授权的 2–8 个 loopback CPU 节点及固定测试请求；每次请求前确认所有者接入许可并校验真实权重（此版本要求节点提供接入状态），轮询选择健康节点，只有推理前不可用才切换。推理结果不明时不重试、不记额度；每次进程内 ID 仅执行一次，账本同步写入，原文件不覆盖、不恢复。单并发、100 次尝试和 10,000 非货币测试额度有硬限制。额度由协调器观察的输入/输出 token 计量，只有成功的固定任务才记账；账本不保存原提示词或输出文本。验证必须使用独立保留的哈希根，重算整条历史仍无法匹配旧根。它不是正式 Router、跨主机共享网络、节点签名或公证、可兑换积分、支付产品，也不提供对同机恶意进程的认证；不要公开端口或用于真实客户数据。


### 从网络安装

服务可在 `BURNCLOUD_REGISTRY=off` 下直接下载指定文件。HTTPS 下载必须提供可信 SHA-256。不要将敏感的签名 URL 写入命令历史或公开日志。直接 URL 和节点凭证两种方式只安装单文件权重。使用 P2P 时须在启动服务时启用节点功能，默认值为 `direct`。

```sh
./burncloud deploy demo-url --url "$GGUF_URL" --sha256 "$GGUF_SHA256" --json
./burncloud deploy demo-peer --peers-only --peer - < model.ticket
```

如果需要按名称自动下载，请用默认设置运行 `./burncloud serve`，然后执行 `./burncloud run smollm2:135m "Hello"`。按名称拉取默认使用 `registry.ollama.ai` 的 Registry V2 文件接口，也可以指定自有仓库。只有权重和模型设置从仓库获取，推理由本机完成。参见 [多源下载和断点续传](docs/p2p.md) 及 [可选的 Linux 服务安装和回滚](docs/deployment.md)。

## 2. 从源码构建

需要 Rust 1.92 或更新版本、CMake、C/C++ 编译器和 libclang。首次构建会编译原生推理引擎。以下示例适用于已安装 rustup 的 Debian 或 Ubuntu 系统。

```sh
sudo apt-get update
sudo apt-get install -y build-essential cmake clang libclang-dev
rustup toolchain install 1.92.0 --profile minimal --component rustfmt,clippy
rustup override set 1.92.0
cargo build --locked --release
./target/release/burncloud serve
```

第二个终端在项目根目录执行 `export PATH="$PWD/target/release:$PATH"`，即可使用下面的 `burncloud` 命令。也可通过 `cargo install --locked --path .` 安装到 Cargo 的二进制目录。

默认构建适用于 Linux CPU。发行候选的 x86_64 CPU 构建在固定的 Ubuntu 22.04 用户空间容器中进行，CI 检查准确 ELF 所需的 GLIBC ≤ 2.35、GLIBCXX ≤ 3.4.29 和 CXXABI ≤ 1.3.13，并直接运行解压后的同一二进制在仅有运行库的干净 Ubuntu 22.04 容器（禁网）执行真实文字与向量，再在 Ubuntu 24.04 GitHub-hosted VM 做真实 systemd、浏览器及运行恢复验收。这些检查不等于 Ubuntu 22.04 自身的实机 systemd、其他发行版、老 CPU 指令集或 GPU 认证；请核对目标机的 ABI、CPU 和部署环境。/api/runtime 中 gpu_offload_supported 表示启动时引擎报告的后端能力，不等于 GPU 实测通过或实际显存占用。显式 options.num_gpu > 0 而引擎不支持 GPU offload 时，推理或预加载必须返回明确错误，不会静默降为 CPU。num_gpu=0 明确使用 CPU，默认 -1 自动选择可用后端。可按环境选择 `--features cuda`、`--features metal`、`--features vulkan` 或 `--features rocm`。需要匹配的编译工具链和驱动。这些后端未实测。构建时内存不足可设置 `CMAKE_BUILD_PARALLEL_LEVEL=2` 和 `CARGO_BUILD_JOBS=2`。

只部署存储和传输节点时，可用 `cargo build --release --locked --no-default-features` 跳过 llama.cpp。该程序支持导入、拉取、分享和接收，无法生成文本或向量。两个构建方式输出同名可执行文件，需并存时请指定不同的 `--target-dir`。

## 3. 操作示例

以下按名称下载的示例假设启动服务时启用了仓库。

```sh
burncloud pull smollm2:135m
burncloud show smollm2:135m --modelfile
burncloud run smollm2:135m
echo 'What is Rust?' | burncloud run smollm2:135m --verbose --num-predict 64
burncloud create assistant -f examples/Modelfile
burncloud run assistant 'Hello'
burncloud cp assistant assistant-backup
burncloud rm assistant-backup
burncloud embed all-minilm 'hello world'
```

交互模式下可用 `/help`、`/show`、`/set system 文本`、`/set parameter temperature 0.2`、`/clear`、`/save 名称`、`/load 名称`、`/bye`。三引号可输入多行。保存会把对话写入派生模型，随后推送该模型会包含这些消息。网页历史存储在当前浏览器的本地存储中，清理站点数据会清空历史。

### P2P 下载

两台机器分别启动 `burncloud serve`。在已安装模型的分享机上生成访问凭证。

```sh
umask 077
burncloud p2p share smollm2:135m > model.ticket
```

把凭证安全传到接收机。凭证持有人可以下载对应权重。接收机运行以下命令。可在文件中每行放一个节点的凭证，以便同时从多个节点下载相同的权重。

```sh
burncloud p2p fetch local-smollm - < model.ticket
burncloud p2p status
burncloud run local-smollm 'Hello'
```

如果需要保留仓库的模板、系统提示和参数，改用 `burncloud pull smollm2:135m --peer - < model.ticket`。用 `burncloud p2p add - < model.ticket` 可保存来源，以后普通 pull 自动匹配。分享机用 `burncloud p2p unshare smollm2:135m` 撤销权限。凭证内含网络地址和访问密钥，避免公开。仅分发允许共享的模型。

### 导入本机 GGUF

将可信的 GGUF 文件放入 `examples/model.gguf`，或修改 `examples/Modelfile.local` 的 FROM 路径。

```sh
burncloud create local-chat -f examples/Modelfile.local
burncloud run local-chat
```

客户端根据 Modelfile 所在目录解析相对路径，计算 SHA-256 后把文件传给本地服务。服务端只按已上传的摘要或已存在的模型名创建模型。可用指令包括 FROM、SYSTEM、TEMPLATE、MESSAGE、PARAMETER、LICENSE。模板使用 Go text/template 兼容语法。未提供模板时优先使用权重内置模板。特殊模板函数和模型专用格式可能不兼容。

## 4. HTTP 接口

```sh
curl -N http://127.0.0.1:11434/api/chat -d '{
  "model":"smollm2:135m",
  "messages":[{"role":"user","content":"What is the capital of France?"}],
  "options":{"temperature":0,"num_predict":32}
}'
curl http://127.0.0.1:11434/v1/chat/completions -H 'Content-Type: application/json' -d '{
  "model":"smollm2:135m","messages":[{"role":"user","content":"Hello"}],
  "max_tokens":32
}'
```

原生对话和生成默认返回逐行 JSON。设置 `"stream":false` 可获得单个 JSON。OpenAI 和 Anthropic 文本接口默认不流式，设置 `"stream":true` 可获得 SSE。HTTP 推理需要先安装模型，命令行的 run 和 embed 可自动拉取。

| 用途 | 路由 | 当前范围 |
| --- | --- | --- |
| 服务状态 | GET /、/api/runtime、/api/version、/api/tags、/api/ps、/api/recommendations | 运行时标识、版本、已安装和驻留模型、只读硬件观测及保守入门模型估算 |
| 文本 | POST /api/chat、/api/generate | 多轮消息、流式输出、raw、停止词、JSON 和部分 JSON Schema、计时、预热与卸载 |
| 向量 | POST /api/embed、/api/embeddings | 单条或批量文本、截断、归一化、可选维度 |
| 本地部署 | POST /api/import?model=名称&sha256=摘要、/api/verify | 前者上传 GGUF 原始字节，摘要可选，拒绝重名。后者传入 JSON 的 model 字段，返回 SHA-256 和大小 |
| 模型管理 | POST /api/show、/api/create、/api/copy、/api/pull、/api/push，DELETE /api/delete | 单权重模型、别名、断点续传、文件校验、私有仓库推送 |
| P2P | GET /api/p2p 及 POST /api/p2p/{share,unshare,add,remove,fetch} | 授权分享、节点管理、权重传输与进度。详见 [接口说明](docs/p2p.md) |
| 二进制文件 | HEAD 或 POST /api/blobs/{digest} | 查询、上传并校验 SHA-256 |
| OpenAI | GET /v1/models、/v1/models/{name}，POST /v1/chat/completions、/v1/completions、/v1/embeddings、/v1/responses | 常用文本参数、无状态 Responses、浮点及 Base64 向量 |
| Anthropic | POST /v1/messages | 文本输入、系统提示、流式与非流式消息 |

`/api/chat` 和 `/v1/chat/completions` 支持每轮至多一个函数请求。BurnCloud Node 先用 JSON 语法约束输出，读完后返回参数，调用方负责验证和执行。工具模式不逐 token 返回参数。模型选择函数和参数的准确率需单独测试。Responses 和 Messages 暂不支持工具。Schema 输出受模型、上下文长度和 token 上限影响，客户端仍需检查结束原因和 JSON。

## 5. 设置与限制

| 环境变量 | 默认值 | 用途 |
| --- | --- | --- |
| BURNCLOUD_HOST | 127.0.0.1:11434 | 服务仅监听本机回环地址 |
| BURNCLOUD_MODELS | ~/.burncloud/models | 独立的 manifests 和 blobs 存储目录。不要指向现有 Ollama 模型目录 |
| BURNCLOUD_REGISTRY | https://registry.ollama.ai | 设为 off 关闭仓库。仅显式配置仓库后才允许推送，目标须支持 Registry V2 单次上传 |
| BURNCLOUD_REGISTRY_PARALLELISM | 4 | 1–8 路 HTTP 分片下载。适用于直接 URL 和常规仓库拉取 |
| BURNCLOUD_REGISTRY_TOKEN | 未设置 | 仅对显式配置的同源仓库发送 Bearer 令牌。远程仓库请使用 HTTPS |
| BURNCLOUD_MAX_LOADED_MODELS | 1 | 可设 1–32。按最近使用顺序淘汰，权重相同的别名共享同一个槽 |
| BURNCLOUD_MAX_QUEUE | 16 | 可设 1–256。推理串行执行，队列满时返回 503 |
| BURNCLOUD_NUM_THREAD | 自动 | 小于 512 MiB 的权重默认 1 线程，其他最多 8。请求和模型的 num_thread 优先 |
| BURNCLOUD_P2P | direct | 按需使用 QUIC 直连。off 禁用，relay 允许外部中继。[端口、并发、读写限速与节点清单](docs/p2p.md) |
| BURNCLOUD_DEBUG | 未设置 | 设置后输出原生引擎日志 |

默认驻留 5 分钟。请求中 `keep_alive` 可用秒数、`"30s"`、`"5m"` 等时间值。0 表示完成即卸载，负值表示不按时间卸载。模型仍可能因槽位不足而被淘汰。上下文范围为 32–32768，默认 4096，实际以模型能力和可用内存为限。请根据内存设置驻留数量。每次请求新建上下文，不跨请求复用 KV 缓存。

服务没有多用户鉴权。能访问同一主机回环端口的本地进程可以管理模型。不要将此服务直接暴露到公网。仅加载可信的权重和模板。文件摘要可校验传输完整性，无法证明发布者身份。模型 ID 使用权重摘要，模板或参数不同的派生模型可能显示相同 ID。

本版本未实现官方账号和云模型、官方仓库签名推送、视觉与音频、Safetensors 转换、量化、LoRA、分片权重、并行批量生成、单独的思考内容输出、原生桌面安装器和外部应用启动器。未知推理参数可能被忽略。没有完成全版本或全模型兼容认证。

## 6. 验证

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --no-default-features --locked
cargo doc --locked --no-deps
```

真实权重测试使用独立进程和临时目录。设置 `BURNCLOUD_TEST_CHAT` 和 `BURNCLOUD_TEST_EMBED` 指向 SmolLM2 135M 及 all-minilm GGUF，运行 `bash scripts/test-real.sh --release`。如果本机已有参考权重，也可直接使用脚本按摘要查找。

测试无仓库分发时，只需要设置 `BURNCLOUD_TEST_EMBED`，并安装 Python 3.11+ 和 OpenSSL。下面的脚本启动临时 HTTPS 源和三个独立进程。下载端必须从两个 QUIC 节点收到完整权重，再在源站和发送端都停止后生成向量。临时证书只供子进程使用。

```sh
python3 scripts/test-distribution.py target/release/burncloud
```

性能对照单独执行。测试启动隔离进程，依次比较单个和两个限速节点，各测三次，并核对摘要与字节数。

```sh
cargo test --release --locked compare_http_parallelism -- --ignored --nocapture
cargo test --release --locked --test peer_transfer compare_one_and_two_senders -- --ignored --nocapture
```

可选 Python SDK 回归脚本需要运行中的服务和上述两个模型。脚本仅连接本机。安装依赖后执行以下命令。

```sh
python3 -m pip install ollama==0.6.5 openai==3.76.1 anthropic==2.25.0
python3 scripts/check_sdks.py
```

三台独立标准 Linux CI runner 的 P2P 烟测仅在主分支正常合并新增或轮换 `ci/wan-smoke-request.json` 中此前未使用的 request_id 后触发一次；普通提交和重跑不触发。该测试以确切 CPU 候选包和公开固定权重运行、临时凭证加密交付、冷缓存双源实际下载、三者内核标识独立以及权限撤销和接收/发送应用字节核对共同作为通过条件。路由采样不是线路总流量，三台 runner 不等于跨运营商、跨地区、NAT 或与迅雷同条件的正式验收。默认不启用，候选版仍不代表上线批准。

主分支每个成功的 Rust 构建均启动一次独立 45 分钟 CPU 耐久验收：读取该次构建的原始制品并验证摘要，再从同一解压二进制执行四路并发真实文本和向量推理、过载保护、重启恢复及权重复核。需更长测试时，在主分支正常合并新增或轮换 `ci/extended-endurance-request.json` 的唯一 request_id 后，该精确主分支 SHA 的首次成功 Rust 构建会触发一次 4 小时连续推理；未变更或曾用过的 request_id、普通提交及 Rust 重跑不会触发长测。也可以在 GitHub Actions 的 `Extended main candidate endurance (4 hours CPU)` 中指定当前 main 精确 SHA 的成功 Rust run ID，明确手动触发一次。不同版本或中断的测试记录不可拼接成一次连续测试；4 小时通过不等于 24 小时、物理 GPU、公网 P2P 或生产 SLA 验收。

参见 [本地验证记录](docs/verification.md)。兼容性参照 [Ollama CLI](https://docs.ollama.com/cli)、[HTTP API](https://docs.ollama.com/api/introduction)、[Modelfile](https://docs.ollama.com/modelfile)。推理依赖 [llama-cpp-rs](https://github.com/utilityai/llama-cpp-rs) 和 [llama.cpp](https://github.com/ggml-org/llama.cpp)。

### 实验性 Router 本机 Worker 合同（非公网共享网络）

普通本机 UI/API 行为不变；仅当显式设置 `BURNCLOUD_WORKER_PORT`（数字 IPv4 回环端口，0 用于隔离测试）、`BURNCLOUD_WORKER_MODEL`（精确规范模型名，如 `chat:latest`）、`BURNCLOUD_WORKER_SHA256`（`sha256:` 加完整权重摘要）、`BURNCLOUD_WORKER_KEY_FILE`（Unix 仅所有者可读的普通文件，随机长 Bearer 密钥）时，另开认证 Worker 回环接口。可选 `BURNCLOUD_WORKER_MAX_TOKENS`（默认 512，最多 4096）。没有公开监听、自动下载、外部注册或管理接口；未配置时无 Worker。

每次进程启动共享接单默认关闭。由所有者使用原本机接口 `GET /api/worker/consent` 查询，`POST /api/worker/consent` 发送 `{"accepting_shared_work":true}` 明确启用才校验固定权重与模型清单并实际短推理预热；暂停共享使用 false。普通本机暂停或显式卸载同时撤销共享接单，普通本机恢复或重新预加载不自动重新共享。重启后本机接单默认行为不变，共享仍须明确启用。已经接纳的任务正常完成；不承诺排空即释放显存。

Worker 仅提供认证 `GET /v1/models`（单一模型，真实授权、摘要、驻留和容量检查）及 `POST /v1/chat/completions`（有界纯文本，真实 JSON/SSE 用量；接受 Router 的默认 service_tier，不接受其它等级；共享响应含实际 token 数与明确的用量明细，当前每次创建新推理上下文，因此缓存命中为零；不支持分离的推理、音频或预测计量）。模型配置/文件元数据变化、卸载、排空、未授权或队列满时拒绝；不得用此回环接口对公网开放。假设本机文件由设备所有者信任和维护，不是对恶意本机管理员的硬件证明；模型驻留、文件一致性和实际显卡验收是不同证据。与真实 Router 双节点并发/故障和 WAN 的完整验收仍待完成。
