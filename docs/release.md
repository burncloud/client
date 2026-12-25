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

普通 Linux CPU CI 还使用 Python Playwright 1.62.0 与宿主机 Chromium/Chrome，对解压后的同一份候选程序在隔离浏览器和模型目录运行 `scripts/test-ui.py`。它验证真实固定 GGUF 的导入、错误摘要拒绝、预加载、文字/384 维向量、主题语言与历史、本机离线状态和窄屏布局；390px 模拟窗口不是 iOS Safari 真机。源码开发可传入已校验的两份测试权重与 Chromium 可执行路径重跑脚本，运行程序本身不需要 Python 或浏览器开发依赖。

3. 在授权的实际目标环境使用**同一份**制品执行验收：CPU/GPU（GPU需独立后端包和实际卸载/显存证据）、真实模型部署/推理、安装/跨版本升级回退、真实登录启动与注销策略、跨公网多源/续传/故障/校验/权限撤销及对标。直接与中继采样不能当链路流量。记录每项准确版本、硬件、网络、测试和制品摘要；不将跳过/模拟/同机回环视为对应实机通过。历史 0.2.0 测量数据明确独立。
4. 只有实际验收通过且批准正式发布后，才从已验证的 main 版本创建不可变版本标签及正式 GitHub Release，并附**完全相同**的包、SHA-256 和 `release-candidate.json`。不要重新构建一个只同名不同哈希的包替换已测试的字节；回滚保留旧版完整制品和配置兼容说明。当前流程从不自动创建标签或发布 Release。
