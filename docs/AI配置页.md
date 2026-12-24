# AI 配置页（左侧导航「传输」与「工具」之间，🤖 AI 机器人图标）— 2026-12-25，未发布

> 用户要求：
> 1. 在导航栏「传输」和「工具」之间增加「AI」，点击后进行 AI 相关配置；图标使用 **AI 机器人**。
> 2. **AI 设置页只进行 AI 模型相关的设置**（已按此精简：不再放字幕/翻译语言、ffmpeg、隐私、播放期开关、AI 总开关）。
>
> 实现：`Page::Ai` + 左侧 `🤖 AI` + `crates/wp-gui/src/pages/ai.rs`；与播放器「AI 助手」共用 `app.player.ai`；
> 新增 `<数据目录>/AI配置.json` 持久化。

## 1. 入口与定位

- 左侧导航顺序：网盘 → 账号 → 播放 → 传输 → **🤖 AI** → 工具 → 敏感词 → 日志 → 设置 → 关于。
- 页面标题：`🤖 AI 配置`；副标题：`AI 模型设置：Provider · 接口地址 · 模型 · API Key · 本地模型`。
- `--page ai` 可直接打开（截图/调试）。
- **只做 AI 模型相关配置**：
  - 保留：Provider 列表与模型参数、API Key、本地 LLM 端点、本地 Whisper 模型/CLI/线程/超时、超时/重试/分批、Provider 启用/优先级/增删、API Key 保存选项。
  - 已移出本页（仍保留在播放器「AI 助手」面板与原有持久化/内存状态中）：
    AI 总开关、AI 生成字幕语言、自动生成字幕、ffmpeg 路径、字幕翻译源/目标语言、隐私确认、离线优先、播放期开关。
  - 页面顶部仅做**只读状态**显示：`AI 模型 | 启用：local-llm | ○ AI 当前关闭（在播放器「AI 助手」内开启）`，以及配置文件路径/最近保存提示。

## 2. 页面内容

### 顶部
- `🤖 AI 配置` + 副标题；右侧：`🔍 重新探测本地模型`、`💾 保存配置`（底部也有保存）。
- 说明：本页只做 AI 模型设置；AI 总开关、字幕/翻译语言、隐私、播放期开关在播放器「AI 助手」中设置。
- `AI 模型` 卡片：
  - 启用的 Provider 概要（只读）；
  - `保存 API Key 到本机（明文，AI配置.json）` 复选框（默认不勾选）；
  - 最近保存/载入提示、`AI配置.json` 路径。

### Provider 配置
- 卡片列表；每个 Provider 可：启用/停用、上调/下调优先级（`#10/#20/...`，数字越小越优先）、删除（至少保留一个）。
- **远端 OpenAI 兼容**（DeepSeek / OpenAI / Qwen / Ollama / vLLM 等）：
  - Base URL、模型、API Key（密码输入框）；
  - 超时(秒)、重试次数、分批大小。
- **本地 LLM**（llama-server / vLLM 的 OpenAI 兼容端点）：Base URL、模型、超时。
- **本地 Whisper**：whisper-cli 路径、ggml 模型路径、线程数、超时（默认 3600s）；右上“重新探测本地模型”可自动填数据目录/工具/whisper 下的 CLI/模型。
- 其它类型（Onnx 占位）：显示模型字段。
- 底部新增：`＋ 远端 OpenAI 兼容` / `＋ 本地 LLM` / `＋ 本地 Whisper`（自动生成不重复 id，如 `remote-openai-2`，自动重排优先级）。

## 3. 与播放器 AI 助手的关系

- 本页与播放器「AI 助手」共用 `app.player.ai`：Provider/API Key 修改后播放器立即可用。
- 播放器 AI 面板继续负责：AI 总开关、字幕生成/翻译语言、自动生成字幕、ffmpeg、隐私确认、离线优先、播放期开关、实际生成字幕/翻译按钮。
- 本页保存时会原样保留当前内存中的上述非模型设置（不提供本页编辑入口）。

## 4. 持久化与安全

- 文件：`<数据目录>/AI配置.json`（原子写；启动时 `load_saved` 先于 `autodetect_tools` 载入，后者只补空字段；兼容 UTF-8 BOM）。
- 保存内容：`AiConfig`（Provider 列表、启用/优先级/Base URL/模型/超时/重试/分批/线程/路径、`offline_only`、`allow_during_playback`）、AI 总开关、语言/ffmpeg/隐私/自动生成等现有内存值（本页不提供编辑，但会随保存保留）、`remember_api_keys` 与可选 `api_keys`。
- **API Key 安全**：
  - `ProviderConfig.api_key` 有 `#[serde(skip_serializing)]`，不会随 `cfg` 写出；
  - 只有勾选 `保存 API Key 到本机` 才写入 `api_keys` 映射（**明文、仅本机文件**）；提示“仅在个人电脑使用，勿分享该文件”；
  - 未勾选：Key 只在本次运行内存，不写日志/不落盘；日志/错误中仍 `***` 脱敏；取消勾选后再保存会清除文件中的密钥。
- 文件缺失/损坏：`load_saved` 返回 false，保留当前内存值并提示；不阻止启动。

## 5. 测试与截图

- 单元测试 `pages::player::ai_panel::tests::ai_config_save_load_roundtrip_and_api_key_opt_in`：保存→载入；Key 勾选/取消勾选；文件缺失不破坏默认 Provider。
- `cargo test -p wp-gui`：**82 通过 / 1 ignored**。
- 截图（`出/会员限速研究/logs/xunlei_reverse/`）：
  - `ai-model-only.png`（1280×800：**最终精简版**，只保留 AI 模型/Provider 设置；侧栏为 🤖 AI）
  - `ai-config-loaded2.png`（临时 AI配置.json 启动自动载入验证；该截图是精简前的页面，仅用于验证载入逻辑）
  - 旧版/中间版：`ai-config-page-robot.png`、`ai-config-page2.png`、`ai-config-page-tall.png`（包含已移出的字幕/语言/隐私区块，已被本次精简取代）
- 测试数据：`layout_test_data`，未写入真实 API Key；测试密钥仅 `sk-test-secret`。

## 6. 未发布

本地提交（本轮 commit）、本地构建与本地包更新；**未 push GitHub、未创建 Release**。
