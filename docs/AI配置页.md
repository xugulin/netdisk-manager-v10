# AI 配置页（左侧导航「传输」与「工具」之间，🤖 AI 机器人图标）— 2026-12-25，未发布

> 用户要求：
> 1. 导航栏「传输」和「工具」之间增加「AI」，点击后进行 AI 相关配置；图标用 **AI 机器人**（🤖）。
> 2. **AI 设置页只进行 AI 模型相关的设置**。
> 3. 顶部第一行：**多选 AI 模式：本地 / API**：
>    - 只选本地 → 只使用本地模型；
>    - 只选 API → 只使用在线 API 模型；
>    - 同时勾选本地 + API → **本地优先，API 补充**（本地候选全部失败后再走 API）。
> 4. 第一行下面：**多 Tab 页**（横向切换按钮）：`💻 本地 AI 配置` / `🌐 API 配置`，点击切换对应配置视图。

## 1. 入口与布局

- 左侧导航：网盘 → 账号 → 播放 → 传输 → **🤖 AI** → 工具 → 敏感词 → 日志 → 设置 → 关于。
- 页面标题：`🤖 AI 配置`。
- **第一行**：`AI 模式` 多选 `☑ 💻 本地` / `☑ 🌐 API` + 当前模式标签 + 右侧 `🔍 重新探测本地模型`、`💾 保存配置`。
  - 至少保留一项：试图取消最后一个选项会自动恢复（不会出现两项都空）。
  - 切换模式时自动跳到对应 Tab：仅 API → API Tab；仅本地 → 本地 Tab；两者都选 → 保持当前 Tab。
- **第一行下面**：横向 Tab 按钮 `💻 本地 AI 配置` / `🌐 API 配置`；旁边显示当前 Tab 的 Provider 数量与是否被当前模式启用。
- 模式说明：
  - `仅本地模型`：只调用本地 Provider，在线 API 即使启用也被排除；
  - `仅在线 API 模型`：只调用远端 Provider，本地 Provider 即使启用也被排除；
  - `本地优先 + API 补充`：候选顺序 **本地组在前（组内按优先级）→ API 组在后（组内按优先级）**；本地全部失败才调用 API；
  - 在本地/API 两 Tab 都可配置；若当前模式未勾选某类，该 Tab 顶部会提示“配置可编辑/保存，但实际不会调用”。

## 2. 两个 Tab 各自内容（仅模型相关）

### 💻 本地 AI 配置
- 本地 AI 概览：已启用的本地 Provider、当前模式、AI 开关状态（只读）、配置保存/载入提示、`AI配置.json` 路径。
- Provider 卡片：
  - **本地 LLM**：Base URL（llama-server / vLLM 的 OpenAI 兼容端点）、模型、超时；
  - **本地 Whisper**：whisper-cli 路径、ggml 模型路径、线程数、超时；
  - 其它（Onnx 占位）：模型字段。
- 底部：`＋ 本地 LLM`、`＋ 本地 Whisper`、`💾 保存 AI 配置`。

### 🌐 API 配置
- API AI 概览：已启用的 API Provider、当前模式、AI 开关状态、`保存 API Key 到本机（明文，AI配置.json）`、配置提示/路径。
- Provider 卡片（**远端 OpenAI 兼容**）：Base URL、模型、API Key（密码态）、超时、重试次数、分批大小。
- 底部：`＋ 远端 OpenAI 兼容`、`💾 保存 AI 配置`。

### 两 Tab 共有
- 每个 Provider 可启用/停用、同组内上/下调整优先级（`#10/#20/...`，数字越小越优先）、删除（全局至少保留一个）。
- 组内优先级调整不会跨本地/API 组；`renumber_priorities` 重排编号，但候选顺序始终本地组优先。
- 页面只做模型/API 模型相关配置；**AI 总开关、字幕与翻译语言、ffmpeg、隐私确认、播放期开关、生成/翻译操作仍在播放器「AI 助手」**。
- 播放器 AI 面板的“离线优先”旧复选框已换成只读的 `模型来源：{mode_label}` 提示（模型来源在 AI 页第一行切换）；`can_translate` 与自动转写判定也按当前模式过滤，避免“模式没选该来源却仍尝试调用”。

## 3. 模式语义实现（wp-ai）

`crates/wp-ai/src/lib.rs` `AiConfig` 新增：
```rust
pub use_local: bool; // 本地模型（默认 true）
pub use_api: bool;   // 在线 API（默认 true；旧配置由 offline_only 兼容收敛）
```
- `mode_local()` = `use_local`；`mode_api()` = `use_api && !offline_only`（兼容旧 `offline_only`）。
- `set_mode(local, api)`：至少一项；同步 `offline_only = !api`（旧字段继续被 wp-ai 外部/旧代码识别）。
- `normalize_mode()`：载入旧配置 / 保存前收敛（旧 `offline_only=true` → 仅本地；都未选 → 仅本地；`use_api`/`offline_only` 同步）。
- `provider_allowed(p)`：启用 + 来源模式过滤。
- `candidate_order_key(p)`：`(本地0/API1, priority)`；`sorted_candidates`、`ProviderRegistry::candidates/candidate_configs` 均使用此顺序；`select_provider`/`provider_statuses`/`no_provider_error` 按模式过滤并提示。
- 默认配置：`use_local=true, use_api=false, offline_only=true` → 仅本地（与旧默认一致）。
- 旧 `AI配置.json`（没有 use_* 字段）：`offline_only=true` → 仅本地；`offline_only=false` → 本地优先+API补充；载入时规范化。
- 播放器面板 `can_translate` / 字幕转写 `has_transcriber` 按模式过滤；错误提示带当前模型来源。

## 4. 持久化与安全

- 文件：`<数据目录>/AI配置.json`（原子写；启动时 `load_saved` 先于 `autodetect_tools` 载入，后者只补空字段；兼容 UTF-8 BOM）。
- 保存内容：`AiConfig`（Provider 列表、启用/优先级/Base URL/模型/超时/重试/分批/线程/路径、`offline_only`、`use_local`、`use_api`、`allow_during_playback`）、AI 总开关、语言/ffmpeg/隐私/自动生成等现有内存值、`remember_api_keys` 与可选 `api_keys`。
- **API Key 安全**：`ProviderConfig.api_key` 有 `#[serde(skip_serializing)]`；默认只在运行内存，不写日志/不落盘；只有勾选「保存 API Key 到本机」才写入 `api_keys`（明文，本机文件）；取消勾选后再保存会清除。
- 文件缺失/损坏：`load_saved` 返回 false，保留当前内存值并提示；不阻止启动。

## 5. 测试与截图

- wp-ai 新增模式测试：
  - `mode_local_only_excludes_api_even_if_enabled`
  - `mode_api_only_excludes_local_even_if_enabled`
  - `mode_both_sorts_local_first_then_api`
  - `mode_normalize_migrates_old_offline_only_and_keeps_one_source`
  - `tests_local`: `both_mode_prefers_local_then_api_fallback`（本地失败 → API 补充）、`api_only_mode_does_not_call_local`
- wp-gui：`ai_config_save_load_roundtrip_and_api_key_opt_in` 增加模式 both 往返断言；默认配置断言仅本地。
- 测试结果：`cargo test -p wp-ai --all-features` → **71 通过 + 5 doc-tests**；`cargo test -p wp-gui` → **82 通过 / 1 ignored**。
- 截图（`出/会员限速研究/logs/xunlei_reverse/`）：
  - `ai-tabs-local.png`（1280×800：第一行 AI 模式多选；第二行本地/API Tab；本地 Tab 显示本地 LLM + Whisper）
  - `ai-tabs-api.png`（1280×800：本地+API 都选，切到 API Tab；显示 API Key 保存、远端 Provider、API Key 字段）
  - 旧版：`ai-model-only.png`（本次 Tab/模式前）等。
- 测试数据：`layout_test_data`；未写入真实 API Key（测试密钥仅 `sk-test-secret`）。

## 6. 未发布

本地提交、本地构建与本地包更新；**未 push GitHub、未创建 Release**。
