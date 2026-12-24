# AI 配置页（左侧导航「传输」与「工具」之间，🤖 AI）— 2026-12-25，未发布

> 本页只做 AI 模型相关配置。
> 顶部第一行：AI 模式多选（💻 本地 / 🌐 API）——仅本地 / 仅 API / 本地优先 + API 补充。
> 第一行下面：两个横向切换 Tab：**💻 本地 AI 配置**（在线模型商店） / **🌐 API 配置**（DSH 风格模型供应商配置）。

## 1. 模式（顶部第一行）

- `☑ 💻 本地` / `☑ 🌐 API`，至少保留一项（取消最后一个会自动恢复）；旁边显示当前模式。
- 语义：
  - 仅本地 → 只调用本地模型（本地 Whisper 等）；
  - 仅 API → 只调用在线 API 模型；
  - 本地 + API → **本地优先、API 补充**（候选顺序本地组全部 → API 组全部；组内按 priority）。
- 切换模式自动跳到对应 Tab（仅 API → API Tab；仅本地 → 本地 Tab；两者都选 → 保持当前 Tab），并自动保存。
- wp-ai 实现：`AiConfig.use_local/use_api`（旧 `offline_only` 兼容并通过 `normalize_mode` 收敛）；`candidate_order_key` 本地组(0)/API组(1) + priority；`sorted_candidates`、`ProviderRegistry::candidates`、`select_provider`、`provider_statuses`、`no_provider_error` 均按模式过滤/排序。播放器 AI 面板的翻译/转写可用性也按模式过滤。

## 2. 🌐 API 配置 Tab（DSH 风格模型供应商）

**不再显示旧版内联字段表单（图2）。** 现在是精简供应商列表 + 添加/编辑弹窗：

- 列表每行只显示：启用勾选、显示名称、启用/停用标记、id、`模型：xxx`、`API Key 已填写/未填写`；操作：`↑` `↓`（API 组内优先级）、`编辑`、`删除`。
  - 列表顺序即 API 组内 priority；删除至少保留一个 Provider（全局）。
  - 启用与 Key 状态一眼可见；不再把 Base URL / 模型 / Key / 超时 / 重试 / 分批全部摊在列表里。
- **`＋ 添加模型供应商`** 按钮打开弹窗：
  - 选择**默认供应商**：DeepSeek、OpenAI、通义千问、智谱 GLM、Kimi / Moonshot、硅基流动（一键带出 Base URL/默认模型，可改）；
  - 或选择**自定义模型 API**：填写显示名称、API Base URL、模型、API Key（OpenAI 兼容 `/v1`）；
  - `添加供应商` / `保存修改`、`取消`；校验名称/URL(http/https)/模型；同一预设 id 已存在则更新而非重复添加；自定义 id 自动为 `custom-api`、`custom-api-2`…
  - 编辑弹窗可修改显示名称、Base URL、模型、API Key；id 不变。
  - 添加/更新后：自动启用 API 模式（保留本地勾选）、切到 API Tab、自动保存配置。
- API 概览卡片：已启用的 API 供应商、当前模型来源、`保存 API Key 到本机（明文，AI配置.json）` 选项、最近保存提示、配置路径。若当前模式未勾选 API，会提示“可编辑/保存但实际不会调用”。
- 旧默认 Provider `remote-openai`（显示名 OpenAI / gpt-4o-mini）仍保留在列表里，可直接编辑或删除。
- `ProviderConfig` 新增 `display_name`（`#[serde(default)]`，旧配置为空时按 base_url/id 推导），用于列表显示；`ai_key` 安全规则不变。

## 3. 💻 本地 AI 配置 Tab（在线模型商店）

**不再显示图1 的本地 LLM/Whisper 内联配置。** 改为按本机配置和软件功能（本地 AI 字幕 / Whisper 语音识别）在线拉取的模型商店列表。

- 在线来源：Hugging Face `ggerganov/whisper.cpp` 文件树 API（`https://huggingface.co/api/models/ggerganov/whisper.cpp/tree/main?recursive=false`）；只上架适合本软件本地 AI 字幕的 multilingual GGML Whisper 模型（6 个：Tiny/Base/Small/Medium/Large v3 Turbo/Large v3），文件名/大小以在线文件树为准。
  - 拉取成功写入缓存 `AI模型商店.json`；下次在线失败自动回退缓存/内置大小并显示错误提示；顶部「🔄 刷新模型列表」可重新拉取。
  - 来源/拉取时间显示在卡片上。
- 本机配置探测：CPU 逻辑核数 + 内存（Windows `Get-CimInstance Win32_ComputerSystem`；Linux `/proc/meminfo`；macOS `sysctl`）+ OS/架构；显示 `本机：N 逻辑核 · X GB 内存 · windows x86_64` 与 `为你的配置推荐：...`。
  - 推荐档：低配 → Tiny/Base；4–8 核/8–16GB → Base/Small；8 核+/16GB+ → Small；12 核+/32GB → Large v3 Turbo。
  - 推荐分 = 质量基础分 + 推荐档加成 0.2（上限 5.0）；第三行推荐理由带“★ 最适合你的电脑配置 / 轻量档 / 可运行稍慢 / 高于本机推荐”等适配说明。
- 表格 6 列（严格按需求）：
  1. **序号**
  2. **模型**：第 1 行加粗模型名；第 2 行小字简介；第 3 行小字推荐理由
  3. **状态**：已安装显示 `已安装`；未安装留空；下载中显示 `下载中 N%` + 进度条 + 网速/已下载/总大小
  4. **评分**：`★ 4.8`
  5. **模型大小**：如 `465.0 MB` / `1.01 GB`
  6. **操作**：未安装 `安装`；下载中禁用 `下载中…`；已安装 `卸载`
- 排序：**已安装在前**，已安装组内按推荐分从高到低；**未安装在后**，未安装组内按推荐分从高到低（同分按文件名稳定排序）。
- 安装：
  - 后台线程从 HF `resolve/main/<file>` 流式下载到 `<数据目录>/工具/whisper/models/<file>.part`，完成后原子重命名；失败清理 `.part`、显示错误、按钮回到 `安装`。
  - 进度/网速：每 ~250ms 更新 `downloaded / total / speed`；网速做指数平滑；UI 每 400ms 重绘。
  - 安装完成事件 → 自动启用本地 Whisper Provider（若不存在则补建）、`model` 指向已安装文件、`enabled=true`、至少勾选本地模式（保留 API 勾选），自动保存 `AI配置.json`；并弹出“安装完成”toast。
  - 下载地址可用环境变量 `WP_AI_STORE_BASE_URL` 指向镜像/测试服务器（默认 HF）。
- 卸载：`卸载` 删除模型文件；若本地 Whisper 正指向它，则自动切到下一个已安装模型（无则清空并停用），自动保存；toast 提示。
- 测试/联调钩子：`WP_AI_STORE_INSTALL=ggml-tiny.bin`（打开页面自动点一次安装）、`WP_AI_STORE_BASE_URL`；`WP_AI_MODE=local|api|both`、`WP_AI_TAB=local|api`、`WP_AI_OPEN_ADD=1`。
- 已知网络情况：本机实测 HF 下载约 0.1–0.7 MB/s（Tiny 74MB 约需数分钟）；完整安装/卸载流程已用**本地镜像的小文件**验证（见 §5），真实 74MB 模型只截到了下载中进度/网速；在较快网络下应可正常下完。

## 4. 持久化 / 安全

- `<数据目录>/AI配置.json`（原子写；启动 `load_saved` 先于 `autodetect_tools`；兼容 UTF-8 BOM）。
- 保存：`AiConfig`（`use_local/use_api/offline_only`、Provider 列表含 `display_name`、base/model/priority/enabled/超时/重试/分批/线程/路径）、AI 总开关、语言/ffmpeg/隐私/自动生成等现有内存值、`remember_api_keys` 与可选 `api_keys`。
- **API Key**：`ProviderConfig.api_key` 仍 `#[serde(skip_serializing)]`；默认只保存在本次运行内存、不写日志/不落盘；只有勾选「保存 API Key 到本机」才明文写入 `api_keys`（本机文件）；取消勾选再保存会清空。添加/编辑弹窗的 Key 为密码框。
- 模型文件不写入配置；只保存本地 Whisper 的模型路径。`AI模型商店.json` 只缓存文件大小/拉取时间，无敏感信息。

## 5. 测试与截图

- `cargo test -p wp-gui`：**89 通过 / 1 ignored**。新增：
  - `pages::ai_store` 4 项：硬件推荐档位；目录合法性；已安装优先+推荐分排序+卸载事件；本地 HTTP 镜像的完整 `start_install → 进度/临时文件 → 事件 → 文件内容 → uninstall → 删除`。
  - `pages::ai` 3 项：默认预设添加（保留本地并启用 API、自动切 Tab、重复预设更新不重复）；自定义 API 唯一 id + 编辑；表单校验。
- `cargo test -p wp-ai --all-features`：**71 通过 + 5 doc-tests**（模式过滤/排序/旧配置归一化等）。
- 截图（`出/会员限速研究/logs/xunlei_reverse/`）：
  - `ai-store-local.png`：本地模型商店（在线 HF 拉取，本机 8 核/16GB，推荐 Whisper Small；排序 Small 5.0 → Turbo 4.7 → Base 4.6 → Medium 4.5 → Large 4.4 → Tiny 4.2）
  - `ai-store-downloading.png`：真实 HF 下载中（Tiny：下载中 1%、进度条、692KB/s · 0.9MB/74.1MB、按钮禁用“下载中…”）
  - `ai-store-installed.png`：经本地镜像完成安装后的列表——Tiny 已安装排首位、状态“已安装”、按钮变“卸载”，其余未安装按推荐分排序；toast“安装完成，已启用本地 Whisper / AI 配置已保存”
  - `ai-api-list.png`：API Tab 精简供应商列表（OpenAI 行、启用/Key 状态、↑↓/编辑/删除、添加按钮）
  - `ai-api-add-dialog.png`：添加模型供应商弹窗（默认供应商按钮 + 自定义模型 API；DeepSeek 预填）
  - 历史截图：`ai-tabs-local.png` / `ai-tabs-api.png` / `ai-model-only.png`（本次重构前）
- 测试数据：`layout_test_data`。本次安装测试用本地镜像 3MB 占位 `ggml-tiny.bin` 验证完整流程，测试后已清理该文件与测试 `AI配置.json`（避免把占位模型留在数据里）；`ai-store-installed.png` 为测试过程截图。

## 6. 未发布

本地提交、本地 release 构建与本地包更新；**未 push GitHub、未创建 Release**。
