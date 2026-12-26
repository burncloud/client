# 候选包、验收与正式发布

BurnCloud Node 0.3.2 是候选版本，尚不等于正式上线。Linux CPU 的普通 CI 在打包后生成 `release-candidate.json`，记录确切源码、压缩包及程序 SHA-256、构建 run ID、版本。这个记录和 SHA-256 检查不证明二进制来源的独立签名、不证明所有目标硬件/网络通过，也不授权发布。

1. 选择已合并到 main 且对应 main CI 的实际两项作业均全部成功的确切提交。不要使用 PR 合成合并提交、过期制品、dirty 本地包或旧测量报告作为发布素材。
2. 下载该次 CI 的原始 `burncloud-node-linux-x86_64` artifact，记录 GitHub 所报外层摘要和内层 tar 的独立可信 SHA-256。核对 `release-candidate.json`、tar 附带摘要、包内 `BUILD-INFO` 与 `SHA256SUMS`。不必先执行未校验程序；从可信源码运行检查器：

```sh
python3 scripts/verify-release-candidate.py \
  --artifact-zip burncloud-node-linux-x86_64.zip \
  --artifact-sha256 "$GITHUB_ARTIFACT_SHA256" --run-id "$APPROVED_RUN_ID" \
  --source-sha "$APPROVED_MAIN_SHA" --version 0.3.2 \
  --archive-sha256 "$APPROVED_ARCHIVE_SHA256"
```

ZIP 必须恰好包含 tar、tar 的 SHA-256 文件与原 CI 的身份清单三个文件；缺失、重复、额外文件、摘要或运行 ID 不符均拒绝。不要以重新生成的身份清单代替原始清单。

CPU 发行包的构建主机与目标用户空间分开：保留标准 GitHub-hosted Ubuntu 24.04 runner，使用固定 amd64 digest 的 Ubuntu 22.04 构建容器（Rust 1.92.0、独立固定官方工具链镜像）进行 release build/clippy/test/doc，避免旧 runner 镜像退役后影响。宿主检查目标 ELF 符号版本边界（GLIBC ≤ 2.35、GLIBCXX ≤ 3.4.29、CXXABI ≤ 1.3.13、拒绝私有或较新 DT_RELR ABI），并在仅装运行库的独立干净 Ubuntu 22.04 容器中以禁网方式对同一份解压程序实际生成文字与 384 维向量。随后在真实 Ubuntu 24.04 VM 运行 systemd 等验收。旧宿主的 GLIBC_2.38 失败不应以重装系统或本机编译结果掩盖。容器实测不是完整旧版 VM/systemd 或 CPU 指令集覆盖；其他发行版仍须验证实际主机。每次记录 exact binary SHA 与 ABI 结果。 Linux x86_64 优化推理包明确固定 SSE4.2/AVX/AVX2/FMA/F16C/BMI2，禁用 AVX-512、AMX；实际包在 QEMU 模拟旧 CPU 及逐项屏蔽指令集时应正常退出并报告缺失能力，Haswell 级模拟 CPU 实际 384 维向量推理应通过，文字推理仍在原生 CPU 与干净用户空间实测（模拟仅证明受限指令集行为，不代替物理 CPU 验收）。

### CUDA 编译预检（不是 GPU 实测）

独立的 `CUDA compile preflight (no GPU)` 工作流使用标准 Ubuntu 24.04 CPU runner、Rust 1.92 以及 NVIDIA 官方 CUDA 13.0.2 组件归档（固定 release manifest SHA-256 和各组件 SHA-256）。不安装驱动，不启动 GPU 候选程序，不发布 GPU 包；使用 `--features cuda` 实际编译/链接，明确生成并检查 SM89/SM100/SM103 三种原生 cubin，分别对应 RTX 4090 类 Ada、B200/B300 类 Blackwell 设备。检查 ELF 的真实 NVIDIA 驱动依赖且无运行时 stub 搜索路径，并验证 CUDA 可执行文件不能以 CPU 包名发布。此预检只证明编译、链接和所列二进制架构存在，不证明模型推理、性能、显存、驱动兼容或多 GPU 实机。CUDA 驱动/库不随 CPU 压缩包分发。

#### 可选内部加密测试制品（未启用时仅编译）

仅在当前 main 手动触发 CUDA compile preflight 工作流并传入授权测试接收方的一次性 RSA 3072 位或以上公有 X.509 证书（PEM 的 base64，**永远不要提交或输入私钥**），或 main push 中新增/轮换 `ci/private-cuda-recipient.pem` 的单次授权公有证书，或用全新且从未使用过的 `ci/private-cuda-request.json` 显式绑定已有证书指纹时，编译、native cubin 检查及 CPU 包拒绝均通过后才生成内部加密制品。仅上传一次 CMS AuthEnvelopedData AES-256-GCM、RSA-OAEP SHA-256 密文的有界分片和每片相同的 transport.json，不上传明文 ELF、工具链、驱动、stub 或模型。实测 SM89/100/103 gzip 内包 454,383,674 字节，整体密文上限 480 MiB，每片最多 240 MiB、最多两片，原 CPU ZIP 256 MiB 回读限制不变。每片按原 artifact ID 和 ZIP SHA-256 独立回读逐字节核对；接收方验证分片顺序、长度和摘要、相同 transport.json、整体密文摘要，拼回唯一 candidate.cms 后才允许认证解密。通常 push/PR 检查不开启加密制品；只有上述 main 证书发生变化或新的既有证书授权请求才触发；不变的请求和历史重用请求均不再次上传。未授权接收方不会得到明文 GPU 二进制。保留 3 天，非正式 release。不得公开传递解密文件；仅在已授权隔离测试中依适用许可使用，并核对 SOURCE/TREE/run ID、证书指纹、密文和内包摘要、ELF SHA256 及适用许可。当接收者持有保留在授权环境中的私钥时，可使用 OpenSSL CMS 解密；先检查密文摘要，再在私有临时目录执行 `openssl cms -decrypt -binary -inform DER -in candidate.cms -recip recipient.pem -inkey recipient.key -out candidate.tar.gz`，退出码非零立即停止且不使用输出；核验内包及已列清单后才使用。加密运输成功也仅是编译候选交付，不代表 GPU 运行验收。

### 授权物理 NVIDIA GPU 验收（独立于编译预检）

`python3 scripts/test-gpu-acceptance.py` 只在明确授权的非生产 Linux x86-64 GPU 主机运行：需要实际可执行 CUDA 候选、独立获知的源码 SHA 与 ELF SHA-256、选定的单张物理 GPU UUID、现有 NVIDIA 驱动与 `nvidia-smi`，以及两份按脚本固定 SHA-256 校验的本地 GGUF。CPU 发行包不能通过 CUDA 预检；普通 CI 仅运行证据解析反例与真实 CPU ELF 拒绝，不执行 GPU 测试。不要在生产机、共享客户 GPU 或未经授权主机尝试，也不安装驱动、不自动下载权重、不使用 registry/P2P/外部 API。

```bash
python3 scripts/test-gpu-acceptance.py \
  --binary /path/to/verified-cuda-burncloud \
  --source-sha "$VERIFIED_SOURCE_SHA" --binary-sha256 "$VERIFIED_BINARY_SHA256" \
  --gpu-uuid "$AUTHORIZED_GPU_UUID" --expected-cc 10.0 \
  --chat /path/to/pinned-smollm2.gguf --embed /path/to/pinned-all-minilm.gguf \
  --seconds 8 --authorized-nonproduction --report /path/to/new-gpu-report.json
```

RTX 4090 类设备 `--expected-cc 8.9`，B200 类 `10.0`，B300 类 `10.3`；每个实际设备单独验收，不能以其中一个证明另一种架构或多卡。脚本运行独立进程和临时模型目录，分别对两份 GGUF 进行 `num_gpu=0` 对照与明确正向层请求（`num_gpu=10000`），固定输入、60 秒保活并实际重复推理，验证源码/ELF、运行中的 `/proc/PID/exe` SHA、实际映射驱动而非 stub、模型摘要、真实文本/384 维向量、后端层数及真正 CUDA device model buffer、同 PID/选定 GPU 的 `nvidia-smi` 显存和 SM 利用率正向样本。`size_vram` 只是策略状态，不作为遥测；CPU 对照可以有 driver context 显存，不能以零显存为前提。设备遥测来源：[NVIDIA NVSMI](https://docs.nvidia.com/deploy/nvidia-smi/)。模型层数摘要本身不足以证明设备放置，必须结合 device buffer 和 PID/device 遥测。Blackwell 必须明确报告 MIG Disabled；Ada 可报告 MIG 不支持，仍必须提供同 PID 正向 SM 遥测。若驱动/MIG/短负载无法提供可归因遥测，报告 `inconclusive` 且非零退出，不冒充通过。报告不含原始驱动日志、其他进程标识或原始 GPU UUID，保留独立的测试 ELF 字节及完整已知源码/构建记录才可复用此证据。若只有编译预检或 CPU 拒绝证据，仍未达到此门槛。

CPU 打包前使用 `readelf` 检查 ELF64 x86-64 及基础系统动态库白名单（`verify-cpu-abi.py --dependencies-only`）；拒绝 GPU 驱动和未知动态库、RPATH/RUNPATH。该步骤不执行待打包二进制，也不等同于便携 ABI 或运行验收，后续 CPU CI 仍单独验证 Jammy ABI 及真实推理。

CPU 发行包上传后，CI 按当前上传动作返回的不可变 artifact ID 和原 ZIP SHA-256 直接回读，而不是按同名制品搜索；有限重试仅用于短时 API/传输不可用。核验原 ZIP SHA、source/run/version、内部 tar 与二进制摘要，并逐字节比对本轮原始三文件；错误身份、权限拒绝、过期、摘要不符和超出重试上限仍严格失败。只下载该 ID 的 bytes，重试不替换先前制品或跳过检查。

普通 Linux CPU CI 固定 Python 3.12 Linux x86_64 测试 wheel 的版本与 SHA-256（`scripts/requirements-sdk-linux-x86_64-py312.txt`），使用原包中的 `scripts/test-sdk-acceptance.py` 启动独立回环服务，真实导入固定两份 GGUF 并试跑 Ollama、OpenAI 和 Anthropic SDK。涵盖文字/流式、向量、强制函数请求及流式调用形状、JSON Schema、明确不支持功能的拒绝；不执行函数、无需外部 API 密钥，不等于全版本全功能兼容。测试用 Python 依赖不属于 Rust 运行时。

普通 Linux CPU CI 还使用 Python Playwright 1.62.0 与宿主机 Chromium/Chrome，对解压后的同一份候选程序在隔离浏览器和模型目录运行 `scripts/test-ui.py`。它验证真实固定 GGUF 的导入、错误摘要拒绝、预加载、文字/384 维向量、主题语言与历史、本机离线状态和窄屏布局；390px 模拟窗口不是 iOS Safari 真机。源码开发可传入已校验的两份测试权重与 Chromium 可执行路径重跑脚本，运行程序本身不需要 Python 或浏览器开发依赖。 CI 同时保存独立的 `burncloud-node-ui-evidence` 短期制品（真实聊天、384 维向量、390px 模拟窗口截图与 `ui-evidence.json`），仅在完整浏览器断言通过后输出。报告绑定原候选 SHA、版本、CI run、模型、浏览器版本及截图摘要，不改变 CPU 发布包原有三文件布局；截图仅使用固定合成测试数据，不代表 GPU 或 WAN 实测。 同一候选还通过 `scripts/test-ui-peer.py` 从两台隔离的同机 direct-only 来源在 Chromium 图形界面实际接收固定 GGUF，确认冷接收完整摘要、两来源各自实际贡献与字节守恒、非仓库/非复用字节、使用接收的模型真实生成 384 维向量，并撤销两份临时私密凭证。`burncloud-node-ui-peer-evidence` 独立短期制品仅包含完成后截图与无凭证的身份/验收报告，不保留私密票据、原始日志或网络标识；路径是完成时采样而非链路流量，且同机直连不代表公网/NAT/跨运营商/迅雷性能。

普通 Linux CPU CI 同时在解压候选上执行 `scripts/test-runtime-resilience.py`：等待队列设为 1，并发 16 轮流请求原生、OpenAI 与 Anthropic 本机 API，要求真实成功和正确 503 拒绝并存，元数据可读，真实流式客户端提前断开后恢复。然后实际 4 并发 30 秒文字/向量推理，零意外错误、每秒采样 RSS（不是精确峰值）、权重摘要复验、重启后真实文字/向量推理。每轮结果直接绑定候选清单和二进制 SHA。脚本也随包提供，在授权 Linux CPU 主机上先验证原 ZIP 后可以运行：

```sh
python3 scripts/test-runtime-resilience.py \
  --binary ./burncloud --manifest ../release-candidate.json \
  --chat /path/to/smollm2.gguf --embed /path/to/all-minilm.gguf \
  --seconds 1200 --concurrency 4 --report ./resilience-new.json
```

需要固定摘要的两份权重和 Python 3.11+ 标准库，不读取用户模型库或外部服务，报告不覆盖已有文件。30 秒 CI 与 20 分钟实测分别记录；都不是生产 SLA 或独占性能基准，也不是 GPU/WAN 证据。

3. 在授权的实际目标环境使用**同一份**制品执行验收：CPU/GPU（GPU需独立后端包和实际卸载/显存证据）、真实模型部署/推理、安装/跨版本升级回退、真实登录启动与注销策略、跨公网多源/续传/故障/校验/权限撤销及对标。直接与中继采样不能当链路流量。记录每项准确版本、硬件、网络、测试和制品摘要；不将跳过/模拟/同机回环视为对应实机通过。历史 0.2.0 测量数据明确独立。
跨版本验证使用独立的 GitHub Actions “Exact candidate transition” 工作流（`.github/workflows/accept-candidate.yml`），只下载两份已确定的 CI 制品，不重新构建。先用上面的 ZIP 检查器独立核对当前候选/旧版本原始 ZIP 和内层 tar 摘要，再在 workflow_dispatch 中输入两者的 run ID、源码 SHA、内 tar SHA 和版本。当前默认值固定在已验证的 0.3.2 main df59b05（run 51744858652，GLIBC 2.34 portable CPU 制品，含 CPU 预检）与旧 0.3.1 fcae089（run 51706781717）；默认值不是“最新版本”。新增或修改工作流时，push/PR 路径触发验证这些固定制品。在明确的 GitHub-hosted Ubuntu 实机中，检查两份压缩包、实际安装旧版、升级新版、重启、回滚旧版，核对实际进程可执行 SHA、原模型元数据与真实向量推理。此为真实 systemd user manager linger 测试，不是普通用户登录/注销或目标生产机验收；新候选的二进制 SHA 若变化，就重新填入已核准的新制品。冻包过期或缺失须明确失败并提供对应的已存档制品，不可忽略。该工作流不会创建标签、Release 或部署生产。

4. 只有实际验收通过且批准正式发布后，才从已验证的 main 版本创建不可变版本标签及正式 GitHub Release，并附**完全相同**的包、SHA-256 和 `release-candidate.json`。不要重新构建一个只同名不同哈希的包替换已测试的字节；回滚保留旧版完整制品和配置兼容说明。当前流程从不自动创建标签或发布 Release。
