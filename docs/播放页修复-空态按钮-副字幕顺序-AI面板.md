# 播放页修复：空态按钮行 / 副字幕位置 / AI 面板 Provider 列表（2026-12-25，未发布）

> 用户反馈：
> 1. 去掉播放页空态（图1）中的图2那行组件（`打开本地文件 / 播放网盘选中文件 / 播放演示视频`）。
> 2. 播放视频时，副字幕应显示在主字幕**之下**。
> 3. 播放页右侧面板的 AI Tab 不再显示图3的 Provider 配置清单。

## 1. 空态按钮行已移除（`crates/wp-gui/src/pages/player/mod.rs`）

- `show_empty_state` 中原来的三按钮行：
  `📂 打开本地文件` / `▶ 播放网盘选中文件` / `🎬 播放演示视频` —— **已删除**。
- 播放器顶栏仍保留：`播放网盘选中文件`、`打开本地文件`、`演示媒体`、`界面` 等入口；空态只保留提示文案、真实引擎状态/错误、引擎说明与快捷键提示。
- 备注：`--page player` 会自动打开演示媒体（有字幕/视频），截图空态时新增联调环境变量 `WP_PLAYER_EMPTY=1` 跳过自动演示；该变量仅用于截图/验收，不影响正常使用。

## 2. 副字幕显示在主字幕下方（`crates/wp-gui/src/pages/player/overlay.rs`）

- 旧实现：主字幕基线贴近底部 margin，副字幕画在主字幕**上方**（`pos - (primary_base*1.12+1)`）。
- 新实现：
  - 有副字幕时，主字幕基线上移一行（`pos - (secondary_base*1.12 + 2)`），画在**上方**；
  - 副字幕基线仍贴近底部 margin，画在**下方**（使用独立字体、字号 0.68x、描边、强调色）；
  - 无副字幕时主字幕位置不变。
- 与 `wp-subtitle` 的默认 `BilingualLayout::TranslatedBelow`（原文在上、译文在下）保持一致。
- 截图验证：`player-subtitle-fixed.png` —— 上方白色主字幕「Mock 演示字幕…」，下方紫色副字幕「AI translated subtitle preview · 演示副字幕…」。

## 3. 播放页 AI Tab 不再显示 Provider 配置（`crates/wp-gui/src/pages/player/ai_panel.rs`）

- 删除 `show()` 中的整个 Provider 列表区块：不再显示 `remote-openai / local-llm / local-whisper / deepseek` 卡片、启用复选框、Base URL、模型、API Key、whisper-cli、ggml 模型、线程、超时、↑↓ 优先级等。
- 保留播放器 AI 面板内的使用功能：AI 总开关、AI 生成字幕（随播放/不播放直接生成）、生成语言、自动生成、ffmpeg、翻译语言/隐私确认/翻译按钮、离线/播放期开关提示、任务状态。
- 面板中部改为提示：`Provider / API Key / 本地模型 / 模型商店 的配置已移至左侧「🤖 AI」配置页；本面板只负责使用（启用 AI、生成字幕、翻译）。`
- 左侧 AI 页仍是 Provider/模型/Key/模型商店的唯一配置入口；两处共用 `app.player.ai`。

## 4. 验证

- 截图（`出/会员限速研究/logs/xunlei_reverse/`）：
  - `player-empty-fixed.png`：空态已无三按钮行（顶栏操作仍在）。
  - `player-subtitle-fixed.png`：主字幕在上、副字幕在下（`WP_PLAYER_SECONDARY=1` 联调环境变量启用副字幕占位）。
  - `player-ai-tab-fixed.png`：AI 面板开启 AI 后显示生成/翻译控件，但**不再出现 Provider 列表/字段**（`WP_PLAYER_AI_ENABLED=1` 联调环境变量）。
- 测试：`cargo test -p wp-gui -- --test-threads=1` 全量通过（详见最终回复/提交；并行时既有 CDP mock 偶发端口竞态）。
- 联调环境变量（仅截图/验收）：`WP_PLAYER_EMPTY=1`、`WP_PLAYER_SECONDARY=1`、`WP_PLAYER_AI_ENABLED=1`。

## 5. 未发布

本地提交、本地 release 构建与本地包更新；**未 push GitHub、未创建 Release**。
