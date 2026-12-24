# Olama 0.1.0 本地验证

验证日期为 2026 年 12 月 24 日。运行环境为 Debian 13 x86_64，使用 CPU 推理，Rust 1.92.0、CMake 3.31.6、GCC 14 和 libclang 18。没有安装或调用 Ollama 服务。未在用户设备部署，也未执行远程 CI。

## 运行记录

| 检查 | 实测结果 |
| --- | --- |
| 格式、Clippy、Rustdoc | cargo fmt --all -- --check、cargo clippy --locked --all-targets -- -D warnings 和 cargo doc --locked --no-deps 均通过 |
| Debug 与 Release | 28 项单元测试、2 项集成测试全部通过。常规 cargo test 跳过需真实权重的 1 项测试 |
| 公共仓库 | 两个模型完成下载与 SHA-256 校验。断点续传和私有推送使用本机临时 Registry V2 服务验证 |
| 实际推理 | 对 SmolLM2 135M 提问 “What is the capital of France?”。得到 “The capital of France is Paris.”。温度 0 下拼接流式片段与单次结果一致 |
| 结构化输出 | JSON Schema 限制 answer 为 Paris 或 Tokyo，实测返回 Paris。强制函数请求返回 ping 与空对象参数，未执行函数 |
| 向量 | all-minilm 生成 384 维归一化向量。“the dog” 与 “a dog” 的点积为 0.9030，与 “galaxy” 为 0.2445。关闭截断时超长输入被拒绝 |
| 生命周期 | 通过 CLI 导入 GGUF、复制、删除原标签、导出 Modelfile、重建派生模型。两个不同权重同时驻留，卸载其中一个后另一个仍在，100 ms 空闲计时到期后卸载 |
| 网页 | Chromium 通过真实接口下载模型、查看信息、生成向量、进行两轮对话、复制、重新生成、卸载和删除测试别名。移动宽度下刷新并恢复历史。取消和断开流的界面处理使用模拟接口检查 |
| 模板 | Qwen2.5、Qwen3、Llama 3.2、Gemma 3、DeepSeek R1 的选定模板均完成一次渲染。测试复用了 SmolLM2 权重，未验证上述五个模型的推理效果 |

## 客户端兼容性

- ollama-python 0.6.5 验证了模型列表、详情、生成、对话、流式对话和向量。
- OpenAI Python 3.76.1 验证了 Chat Completions、Completions、无状态 Responses 和向量。非流式与流式文本均通过。默认向量调用与显式 float 返回的逐元素差异小于 0.00001。该版本的私有严格校验选项会在解码 Base64 前要求数组，使用此选项时应明确指定 encoding_format="float"。
- Anthropic Python 2.25.0 验证了 Messages 文本请求、SSE 和结束原因。流式开始事件的输入计数为 0，最终事件提供实际使用量。未覆盖工具调用、图片及托管会话。

测试脚本仅验证接口与运行流程。没有评估模型知识、中文质量、多用户隔离、长时间负载或 GPU 性能。

## 可复现输入

权重不随压缩包分发。使用 README 中的下载命令获取。标签可能更新，复测时可检查摘要。

| 权重 | 字节数 | SHA-256 |
| --- | ---: | --- |
| smollm2:135m | 270885952 | f535f83ec568d040f88ddc04a199fa6da90923bbb41d4dcaed02caa924d6ef57 |
| all-minilm:latest | 45949216 | 797b70c4edf85907fe0a49eb85811256f65fa0f7bf52166b147fd16be2be4662 |

Linux x86_64 CPU 可执行文件 SHA-256 为 `3a06ccd06c2150e6b6402f520a5ffbb653c16bcbf81e3ced41409971817346d1`。
