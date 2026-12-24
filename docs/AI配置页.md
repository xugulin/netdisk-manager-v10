# AI 配置页（左侧导航「传输」与「工具」之间）— 2026-12-25，未发布

> 用户要求：在导航栏「传输」和「工具」之间增加「AI」，点击后进行 AI 相关配置。
>
> 实现：`Page::Ai` + 左侧 `🤖 AI`（AI 机器人图标）入口 + `crates/wp-gui/src/pages/ai.rs` 配置页；
> 与播放器「AI 助手」共用 `app.player.ai` 状态；新增 `AI配置.json` 持久化。

## 1. 入口

- 左侧导航顺序：网盘 → 账号 → 播放 → 传输 → **🤖 AI** → 工具 → 敏感词 → 日志 → 设置 → 关于。
- `--page ai` 可直接打开（用于截图/调试）。
- 页面标题：`🤖 AI 配置`；右上角按钮：`🔍 重新探测本地工具`、`💾 保存配置`；底部也有 `💾 保存 AI 配置`。

## 2. 页面内容

### 总开关 / 状态
- `启用 AI 功能`（默认关闭；关闭时清空进行中的占位任务、取消生成；不调用 Provider / 不上传字幕 / 不运行本地模型）。
- 显示启用的 Provider 概要、配置保存/载入提示、当前 `AI配置.json` 路径。
- 关闭状态下仍可编辑配置（提示“开启后生效”）。

### 字幕、语言与本地工具
- AI 生成字幕语言：简体中文（默认）/ 繁體中文 / 原语言 / English / 日本語 / 한국어。
- `打开无字幕视频时自动后台生成字幕`。
- ffmpeg 路径（抽取音轨用）。
- 字幕翻译：源语言 → 目标语言。
- 离线优先（只用本地 Provider；不外发字幕文本）。
- 播放期间允许 AI 重任务（默认关）。
- 隐私确认：我已了解使用远端 Provider 时字幕文本会发送到所配置的服务。
- **记住 API Key**：默认不勾选；勾选后保存时把 Key 明文写入本机 `AI配置.json`。

### Provider 配置
- 卡片列表，每个 Provider 可：启用/停用、上调/下调优先级（`#10/#20/...`，数字越小越优先）、删除（至少保留一个）。
- 远端 OpenAI 兼容（DeepSeek / OpenAI / Qwen / Ollama / vLLM 等）：
  - Base URL、模型、API Key（密码输入框，密码态）；
  - 超时(秒)、重试次数、分批大小。
- 本地 LLM（llama-server / vLLM 的 OpenAI 兼容端点）：
  - Base URL、模型、超时。
- 本地 Whisper（whisper.cpp）：
  - whisper-cli 路径（或 PATH/`WP_WHISPER_CLI`）、ggml 模型路径、线程数、超时（默认 3600s）。
- 其它类型（Onnx 占位）显示模型字段。
- 底部可新增：`＋ 远端 OpenAI 兼容` / `＋ 本地 LLM` / `＋ 本地 Whisper`（自动生成不重复 id，如 `remote-openai-2`；自动重排优先级）。
- 提示：字幕翻译/摘要使用 LLM，语音转写使用 Whisper 或支持的远端；Provider 按启用状态与优先级回退。

### 与播放器 AI 助手的关系
- 两处操作同一份 `app.player.ai` 内存状态：在本页修改后，播放器「AI 助手」立即使用新配置（反之亦然）。
- 配置页负责“配置”；AI 生成字幕/翻译操作仍在播放器内进行（打开视频 → AI 助手）。
- 播放器原「AI 助手」面板保留；其 API Key 提示已改为“默认仅内存；可在左侧 AI 配置页保存（勾选记住才落盘）”。

## 3. 持久化

- 文件：`<数据目录>/AI配置.json`（如 `出/无数据手动测试-20261221/AI配置.json`；布局测试副本为 `出/会员限速研究/layout_test_data/AI配置.json`）。
- 写入方式：`wp_core::paths::atomic_write`（原子写）。
- 启动时：`App::new` 在自动探测本地工具之前调用 `app.player.ai.load_saved(&root)`，再用 `autodetect_tools` 补全空字段（不覆盖已保存的值）。
- 保存内容：AI 总开关、`AiConfig`（Provider 的启用/优先级/Base URL/模型/超时/重试/分批/线程/路径、`offline_only`、`allow_during_playback`）、生成字幕语言、翻译源/目标语言、自动生成开关、ffmpeg 路径、隐私确认、`remember_api_keys`；**默认不包含任何 API Key**。
- **API Key 安全**：
  - `wp_ai::ProviderConfig.api_key` 本身 `#[serde(skip_serializing)]`，不会随 `cfg` 序列化；
  - 只有用户勾选 `记住 API Key` 时，才把密钥写入 `AI配置.json` 的独立 `api_keys` 映射（**明文、仅本机文件**）；UI 已明确提示“仅在个人电脑使用，勿分享该文件”；
  - 未勾选时：Key 只存在本次运行内存，不写日志/不落盘；`Debug`/错误信息仍是 `***` 脱敏；
  - 取消勾选后再保存会清除文件中的 `api_keys` 映射。
- 文件损坏/缺失：`load_saved` 返回 false，保留当前内存值并在页面提示；不会阻止启动。
- 兼容记事本等编辑器写入的 UTF-8 BOM（载入时自动去掉 BOM 再解析）。
- `autodetect_tools` 仍会按 数据目录/工具/whisper（或环境变量）自动填本地 whisper-cli/模型；可在页面点“重新探测本地工具”，再点保存。

## 4. 测试与截图

- 新增单元测试 `pages::player::ai_panel::tests::ai_config_save_load_roundtrip_and_api_key_opt_in`：
  保存→载入（开关/语言/模型/Base URL/Provider 启用与优先级/Key）；勾选时 Key 出现于文件、取消勾选后不再出现；文件缺失不破坏默认三个 Provider。
- `cargo test -p wp-gui`：82 通过 / 1 ignored（原 81 + 新 1）。
- 截图（`出/会员限速研究/logs/xunlei_reverse/`）：
  - `ai-config-page2.png`（1280×800：侧栏旧版 ✨ AI；见 `ai-config-page-robot.png` 为机器人图标版）
  - `ai-config-page-tall.png`（1280×1000：可看到远端 Provider 完整字段与本地 LLM 卡片）
  - `ai-config-loaded2.png`（1280×800：临时写入 `AI配置.json` 后重启，验证自动载入：AI 已启用、remote-openai / deepseek-chat / ja / en→zh 等）
  - `ai-config-page-robot.png`（1280×800：🤖 AI 机器人图标最终版）
  - 截图数据：`layout_test_data`（测试后已恢复 `ui.window_size=[1280,800]`；未写入真实 API Key）。
- 未在截图/测试副本中写入真实 API Key；所有测试密钥均为 `sk-test-secret` 临时值。

## 5. 未发布

本地提交（见本轮 commit）、本地构建与本地包更新；**未 push GitHub、未创建 Release**。
