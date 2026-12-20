# 秒传加速右侧面板 / 播放开关 / 多账号文案 QA

- 审查时间：2026-12-21（Asia/Shanghai）
- 审查基线：`3a8975a` + 当前未提交工作树（新增 `crates/wp-gui/src/pages/player/flash_panel.rs`，改动 `player/mod.rs`、`app.rs`、`settings.rs`、`wp-core/config.rs` 等；工作树仍在被其他任务并行修改，行号以本次读取为准）
- 方式：**只读源码审查 + `cargo check` / `cargo test` + 本地无账号 mock 截图**；未改源码、未 commit、未登录/调用任何账号或线上接口、未触发真实秒传。
- 产出：本文件 + 截图/配置证据目录 `出/会员限速研究/logs/flash_panel_qa/`（运行日志 `target/qa13_check.log`、`target/qa13_gui_test.log`）。

## 0. 结论摘要

| 级别 | 数量 | 结论 |
|---|---|---|
| P0（崩溃/数据损坏/误删） | 0 | 未发现 |
| P1（验收项失败/可操作的布局缺陷/文案与回退能力不符） | 3 | 建议合并前修；至少 P1-1、P1-2 是 5 分钟级小修 |
| P2（边界、状态一致性、文案/文档、测试） | 8 | 建议跟进 |

**是否建议发版**：**可以“默认关闭 + 实验”随版本发**，但 P1-1（重开后开关显示与持久化相反）、P1-2（最小 1200 宽下标签/关闭按钮/正文被裁切）建议本版修掉；P1-3 的“光鸭失败回退百度”只覆盖首次取链失败，文案应改准或补 `origin` 兜底。**不建议把 `flash_precheck` 默认打开，也不建议宣传为稳定“秒传加速”**。真机命中/超时/回退均未验证（见 §5）。

---

## 1. P1 问题

### P1-1 持久化为“开”后重开，面板仍显示“关/未启用”（开关镜像只在 `start_remote_resolve` 同步）

**位置**
- `crates/wp-gui/src/pages/player/flash_panel.rs:25-26,43-55`：`FlashUi::default()` 固定 `enabled: false`、状态“未启用…”。
- `crates/wp-gui/src/pages/player/mod.rs:704`：`PlayerUi` 构造直接 `flash: FlashUi::default()`。
- `crates/wp-gui/src/pages/player/mod.rs:1772`：唯一同步点 `self.player.flash.enabled = self.cfg.download.flash_precheck;`，位于 `start_remote_resolve` 内。
- `crates/wp-gui/src/app.rs:2257-2260`：设置页保存只写 `cfg.download.flash_precheck`，不回写 `player.flash`。

**事实**
1. 开关值本身**能持久化**：`SetFlashPrecheck`（`mod.rs:3250-3269`）写 `cfg.download.flash_precheck` → `save_config()`，跨盘引擎（`wp-transfer/src/engine.rs:2129`）与点播（`mod.rs:1759`）读同一个 `download.flash_precheck`，默认值 `false`（`config.rs:160,215`）。这部分正确。
2. 但面板的 `FlashUi.enabled` 是**手工镜像**，只在“开始解析网盘播放源”时同步一次。以下场景均不会同步，面板与真实配置相反：
   - 重启后直接打开播放器页的**演示/本地媒体**（`--page player` / 打开本地文件，不走 `start_remote_resolve`）；
   - **独立播放窗口**里看本地/演示媒体；
   - 播放器打开期间在**设置页**改了 `flash_precheck`（设置页保存不通知 `player.flash`）；
   - 任何时候 `WP_PLAYER_PANEL=flash` 且媒体不是网盘解析。
3. 此时受影响的不只是复选框：标签页仍显示“⚡ 秒传 · 关”（`mod.rs:4946-4948`）、开关下提示写“开关已关闭：播放不做任何秒传预检…”、状态卡写“未启用：…”。用户会以为已关；若此时点复选框（false→true），因为 `cfg` 已是 true，`if cfg != on` 不成立（`mod.rs:3257`），**不弹 toast、不写盘、也无日志**，只是本地镜像被纠正。
4. 反向同理：设置页把开关关掉后，已打开的面板仍显示“开”，标签不显示“· 关”，状态卡保留“已开启/正在预检…”，直到下一次网盘解析。

**复现（已执行，证据可复查）**
1. 用应用自身保存的合法完整配置（非手写缺字段 JSON，UTF-8 无 BOM）：`出/会员限速研究/logs/flash_panel_qa/data_on_final/配置.json` 中 `download.flash_precheck = true`。
2. `WP_DATA_DIR=<该目录> WP_PLAYER_ENGINE=mock WP_PLAYER_PANEL=flash target/debug/网盘管理.exe --page player --screenshot ... --frames 40 --wait-ms 1500`。
3. 结果：运行日志无“配置.json 解析失败”、无 `配置.json.bad`，运行后配置仍为 `flash_precheck=true`；但截图 `出/会员限速研究/logs/flash_panel_qa/persisted_on_1280x800.png` 显示：复选框未勾选、“启用视频播放秒传加速（默认关闭）”、“开关已关闭…”、“最近结果/未启用…”，标签为“⚡ 秒传”（`· 关` 被窄面板裁掉，见 P1-2）。即**持久化开 → 面板显示关**。

**建议（任选其一，推荐 1）**
1. 去掉手工镜像：面板复选框/标签“· 关”/状态卡直接以 `cfg.download.flash_precheck` 为准（`PlayerPanel` 渲染时传入 `App` 或把 `bool` 从 `App` 传入），`SetFlashPrecheck` 只改 `cfg` + 保存；这样任何入口都不会漂移。
2. 最小修：`App::new` 构造完 `PlayerUi` 后立即用 `cfg` 初始化 `flash.enabled`（并按 `enabled` 设置默认状态文案）；在 `open_player_local_file`、`open_player_demo`、`close_independent_window`、设置页保存/应用处同步；面板内不要只靠 `start_remote_resolve`。
3. 测试补一条：“cfg=true 初始化 → FlashUi.enabled==true 且标签不带‘· 关’”。

### P1-2 最小主窗口 1200×700 下：秒传标签被裁、关闭按钮完全不可见、正文/复选框/状态卡右侧被裁切

**位置**
- `crates/wp-gui/src/main.rs:204-212`：主窗口最小尺寸 `1200×700`（独立窗口最小 `960×600`，`player/mod.rs:2579`）。
- `crates/wp-gui/src/pages/player/mod.rs:3539-3541`：`side_panel_width = (available_w * 0.30).clamp(280, 390)` → 1200 宽时仅 360，独立窗口 960 宽时 288。
- `crates/wp-gui/src/pages/player/mod.rs:4933-4945`：四个 `selectable_label` 放在**不可换行**的 `ui.horizontal` 中，加上右侧 `right_to_left` 的 ✕ 关闭按钮（`:4950-4962`），总宽约 360–380。
- `crates/wp-gui/src/pages/player/mod.rs:4975-4979`：正文虽在 `ScrollArea::vertical` 内，但长文案 `.wrap()` 在窄面板内把内容最小宽度撑大，形成横向裁切（无横向滚动）。

**复现（已执行）**
- 合法配置 `data_on_1200/配置.json` 设 `ui.window_size=[1200,700]`，其余同 P1-1，运行后得到 `出/会员限速研究/logs/flash_panel_qa/panel_1200x700.png`（1200×700）。
- 截图可见：
  - 标签行只显示到“⚡ 秒传”，**“· 关”和右侧 ✕ 关闭按钮整体在窗口外**，用户无法点 ✕ 关闭面板（P 快捷键仍可用）；
  - 复选框文字被裁成“启用视频播放秒传加速（默认关闭”；
  - 首段说明、状态卡框线/文字、“账号与秒传”说明、底部提示的右端均被窗口右边界截断（如“…询问光鸭库”、“…走原百度链路（”）。
- 对照：`1280×800` 下四标签 + “· 关” + ✕ 恰好可见（`flash_panel3.png` 与本次 `persisted_on_1280x800.png`），但 ✕ 已贴近右缘（约 x=1269/1280）；再窄 80px 即溢出。
- **推断（未实跑）**：独立窗口最小 960 宽时面板 288，比 1200 的 360 更窄，裁切只会更严重；全屏按屏幕宽 30% 且上限 390，在 1280/1920 屏与 1280 窗口接近，需实机复核。

**建议**
- 标签行改为 `ui.horizontal_wrapped`，或在窄宽时缩短标签（只留图标，`· 关` 用颜色/小圆点表示，或隐藏文字只保留 `tab.icon()`），保证 ✕ 始终在最右且可点；✕ 可移出 `right_to_left` 到独立固定位置/放在标题行。
- 面板内容先 `ui.set_max_width((ui.available_width() - 16.0).max(120.0))`（或 `allocate_ui` 给定宽度并 `set_clip_rect` + 允许换行）；`wtext` 的 `Label::wrap()` 用 `ui.available_width()` 约束；检查 `checkbox` 长文案在窄宽下也能换行/自动缩略，不把整行撑出面板。
- 回归：1200×700 主窗口、960×600 独立窗口、1280×800/1920×1080 全屏各截一张，断言四标签+✕ 可见、最后一行可滚动到。

### P1-3 “光鸭失败回退原百度”只覆盖首次 `resolve_playback` 失败；命中后的播放中失败/重试只认光鸭，文案过度承诺

**位置**
- 面板/标题文案：`flash_panel.rs:5`（“光鸭失败则回退原百度”）、`:95,118`、`:185`（“光鸭失败则回退原百度”）、`:237`（“未命中/失败…自动回退”）。
- 实际回退：`mod.rs:1879-1895` 仅在 `used_flash && result.is_err()`（即光鸭副本**首次取链失败**）时恢复百度并重新 resolve。
- 命中成功后：`mod.rs:1976-1982` 的 `remote_target` 写成光鸭 `drive/path/label`；手动“重试”（`retry_remote_playback`）与可恢复错误自动续播都只按 `remote_target` 重取光鸭，不再回百度（另见 `docs/秒传播放缓存优化.md` F3）。

**影响**：命中后若光鸭副本被清理/直链过期/账号失效，用户点“重试”只会在光鸭上反复失败；面板却写“光鸭失败则回退原百度”。用户需重新从百度列表打开（届时会再次预检）。这是既有已知 P1（优化文档 F3），本轮面板把它写成了已保证能力。

**建议**
- 方案 A（小）：把文案改成“光鸭副本**取链失败**时自动回退原百度；播放中失效后的重试只重取光鸭，可从百度重新打开”。标题/工作方式/提示三处一致。
- 方案 B（更完整）：`RemotePlayTarget` 保存 `origin: Option<{drive, path, label}>`；重试/自动续播在光鸭失败且 `origin` 存在时回退一次百度（不再触发预检），成功则更新 `remote_target` 为百度；面板文案可保留。

---

## 2. P2 问题与边界

### P2-1 账号概览统计的是“已配置槽位”，不是“已登录/可用账号”；光鸭显示与真实目标可能不一致

- `mod.rs:1773-1778`：`baidu_accounts` 遍历 `self.drives` 中所有 `DriveKind::Baidu`，不检查 `s.drive.is_some()` / `AccountStatus::LoggedIn`。默认配置之外多配一个未登录的百度小号，就会显示“百度账号 2 个：百度网盘 / 小号”，而实际只有 1 个登录；文档 `秒传式跨盘与在线播放评估.md:71` 写的是“列出**已登录**百度账号数”。
- `mod.rs:1779-1783`：`guangya_account` 取**第一个** `DriveKind::Guangya` 的 `display()`，不检查它是否已初始化；而真正选目标（`:1761-1764`）要求 `s.drive.clone()` 为 `Some`。因此只要进过 `start_remote_resolve`（该同步块在 `if flash_enabled` 之外，`:1771-1783`），即使光鸭未登录，`guangya_account` 也会是 `Some("光鸭云盘")`；若此时开关为开，状态写“已开启，但未检测到已登录的光鸭账号；继续原百度播放。”（`:1788`），账号区却写“光鸭（秒传目标）：光鸭云盘”，自相矛盾。本次 `persisted_on_1280x800.png` 是 demo/本地播放、从未调用 `start_remote_resolve`，所以账号区保持空默认值“未检测到已登录的百度账号 / 光鸭：未登录/不可用”，**没有走到该分支**；需要真机或 mock 走一次百度 `start_remote_resolve` 复测。请以 `s.drive.is_some()` 过滤后复测）。
- 建议：两处都以 `s.drive.is_some()`（必要时加 `AccountStatus::LoggedIn`）过滤；光鸭显示名复用 `guangya_target` 里选中的那个 slot；百度文案写“已登录百度账号 N 个”或“已配置 N 个（已登录 M 个）”。顺带可按 `多百度账号与秒传加速评估.md:35` 给当前活动账号加“（当前）”，但不要显示未知 VIP。

### P2-2 命中记录把 MD5 丢了：`record_hit(..., String::new(), ...)`，面板“最近命中/MD5”永远不展示

- `mod.rs:1951-1958`：`record_hit(orig, path.clone(), String::new(), network.size)`，真实 `md5` 在预检闭包里（`:1815-1821`）没有带出。
- `flash_panel.rs:192-210`：`if !hit.md5.is_empty()` 才显示“MD5 xxxxxxxx…”，历史行 hover 也显示“MD5 …”。因此命中后“最近命中”只有名称/大小/时间/光鸭路径，**从不显示 MD5**；`FlashHit` 里 `md5` 字段永远为空。
- 建议：`RemotePlayResolved` 或 `RemotePlayTarget` 带上 `flash_md5: Option<String>`（由预检命中时写入，只存前 8 位也可），`on_remote_play_resolved` 用它 `record_hit`；不要用 `network.size` 代替源 `ent.size`（一般相等，但校验以 `ent.size` 为准）。

### P2-3 未命中/回退原因被统一成“未命中（或文件<16MiB/光鸭不可用）”，丢失真实原因

- `mod.rs:1959-1962`：只要 `flash_on && src_is_baidu` 且最终不是“光鸭秒传”label，一律记“未命中（或文件<16MiB/光鸭不可用）”。以下情况都被误归类：`stat` 失败、MD5 为加密态/缺失、`<16MiB`、光鸭未登录、12s 超时、预检报错、**命中后光鸭取链失败已回退百度**。
- `mod.rs:2007-2010`：最终 Err 也只写“预检未命中或光鸭副本解析失败”。
- 面板状态卡因此无法解释“为什么开了没用”。建议在预检闭包里汇总 `FlashOutcome { Hit, Miss, Skip(reason), Timeout, Error(String), Fallback }` 随事件回传；至少把 `<16MiB`、无 MD5、光鸭未登录、超时与普通未命中区分开（文案/日志一致，避免把光鸭取链失败说成未命中）。

### P2-4 12s 只包住 `try_flash_import_md5`，前面的百度 `stat` 不在超时内；文档“12s 总超时”不准确

- `mod.rs:1813`：`drive_for_task.stat(&path_for_task).await` 是裸 await，在 `timeout`（`:1816-1825`）之外；`stat` 慢/挂住时播放启动无 12s 上界。原链路 `resolve_playback` 本身也会 stat，因此这不是全新阻塞，但开启开关后**额外多一次**无超时 `stat`，且文档 `docs/秒传式跨盘与在线播放评估.md:70` 写“12s 总超时内 `try_flash_import_md5`”，容易被读成整段 12s。
- 另：12s 超时只是客户端放弃等待；若光鸭侧 156 已成功导入、`wait_task` 仍轮询，客户端丢弃 future 后服务端副本可能继续生成（`/秒传播放缓存` 留存），面板显示“未命中/不可用”。这是既有 F4/旧 QA P1-2 的残余，不在本次修复范围，但应在真机验证/文案中说明“超时=放弃等待，不保证云端未导入”。
- 建议：用 `timeout(12s, async { stat + import })` 包住整段，或至少给 `stat` 一个独立的短超时（如 5s）；文档改为“预检导入调用 12s 超时，前置 stat 另计”。

### P2-5 `raw_entry_md5` 与跨盘 `source_entry_md5` 校验不一致：未拒绝全 0 占位 MD5

- `mod.rs:1666-1676` 只校验 `len==32 && ascii_hexdigit` 后转小写，接受 `0000…0000`；`wp-transfer/src/engine.rs:38-41` 已加 `!s.bytes().all(|b| b == b'0')`。点播路径可能把全 0 占位值发给光鸭（浪费 token/请求；不会伪造命中，因服务端按 MD5 查库存）。
- 建议：抽成共享纯函数（放 `wp-core` 或 `wp-drive`）统一校验（32hex、非全 0、可选拒绝已知占位），点播与跨盘共用并加单测。

### P2-6 测试覆盖：Flash 只有 `label/icon` 断言，循环/菜单/开关/记录都无测试

- `mod.rs:5356-5361`：`panel_labels_and_cyclic_switch` 实际只断言 `PlayerPanel::Flash.label()=="秒传"`、`icon()=="⚡"`，**没有测循环**（`Ai->Flash->Subtitles`）也没有测菜单项。
- 全仓检索：`flash_panel.rs` 无 `#[test]`；`raw_entry_md5`、`FlashUi::{record_hit,record_miss}`、`SetFlashPrecheck` 写回/持久化、`WP_PLAYER_PANEL=flash` 解析、`on_remote_play_resolved` 命中/未命中记录均无单测。现有 79 个测试全过只能证明未回归编译。
- 建议至少补：
  1. 抽出 `next_panel(PlayerPanel)->PlayerPanel` 纯函数并测完四步循环；
  2. `FlashUi::record_hit` 8 条上限、`record_miss` 状态、`enabled` 初始值；
  3. `raw_entry_md5` 的大小写/加密态/全 0/缺字段；
  4. 开关：构造 `App` 或抽 `apply_flash_toggle`，断言 cfg 变化、`save_config` 后重读相等；
  5. `WP_PLAYER_PANEL` 解析函数（flash/ai/danmaku/未知）测试（当前直接读 env，可抽纯函数）。

### P2-7 设置页 hint 仍只提“MD5+size”，未写文件名/自动建目录；与面板披露不一致

- `crates/wp-gui/src/pages/settings.rs:255-258`：“用源文件真实 MD5+size 询问光鸭库存；命中(156) 0 字节导入…”，未提**文件名也会发送**、会在光鸭自动创建 `/秒传播放缓存` 并留存副本。面板 `flash_panel.rs:95` 已充分披露（“会把 文件名/MD5/大小 发给光鸭并在 /秒传播放缓存 留存副本”）。旧 QA（`秒传预检-QA审查.md` P2-6）已提过，设置页仍未补。
- 建议：把面板那句隐私/留存说明同步进设置页 hint（或引用同一常量）。

### P2-8 文档同步：主文档已更新，但两份审查/方案文档仍有旧结论

- 已同步：`docs/秒传式跨盘与在线播放评估.md:70-73`（点播 12s/校验、面板、多账号、QA 链接）、`docs/跨盘传输优化-20261221.md:67`（播放+面板）、`docs/多百度账号与秒传加速评估.md`（不提高命中率/不轮换/手动切合法账号，与面板文案一致）。
- 仍过期（建议加“历史/方案基线”注记或更新）：
  - `docs/秒传播放缓存优化.md`：§1.1 引用约 20 行前的旧行号；F1 仍写“命中等待上限 300s”、F10 仍写“无命中率/耗时统计、点播预检测试”，与实际 12s 超时/本 QA 部分不一致；作为“方案审查”可保留，但应标明哪些已落地。
  - `docs/秒传预检-QA审查.md`：P1-2“不可取消/300s”、P1-3“点播无超时”描述的是更早工作树；当前点播已有 12s timeout + 条目校验（跨盘 30s + 目标 stat），`used_flash` 未读警告也已消失。建议在文首加“复核状态：P1-2 底层等待仍 300s（点播外层 12s）；P1-3 已部分修复”的说明，避免后人误读。

---

## 3. 审查通过/未见问题的部分

- **默认关闭 & 持久化字段**：`config.rs:158-160` `#[serde(default)] flash_precheck: bool`，`Default=false`（`:215`）；`SettingsDraft`/`settings_from_config`/`apply_settings` 三处接线完整（`app.rs:776,2260,3022`）；设置页复选框存在（`settings.rs:255-256`）。旧配置缺字段按 false 反序列化。
- **开关写回**：`SetFlashPrecheck`（`mod.rs:3250-3269`）同步本地镜像、状态文案，仅值变化时写 cfg + `save_config()` + 日志 + toast；不会无谓写盘。跨盘与点播读同一 `download.flash_precheck`（`engine.rs:2129`、`mod.rs:1759`），帮助文案“同时影响跨盘预检与视频播放预检”（`flash_panel.rs:102`）属实。
- **`PlayerPanel::Flash` 接入完整**：枚举/`label()`“秒传”/`icon()`“⚡”（`:73-85`）；`WP_PLAYER_PANEL=flash` 大小写不敏感映射（`:647-656`，本次截图即用此入口成功）；四标签渲染（`:4934-4939`）；标签“· 关”状态（`:4946-4948`）；底部“切换右侧面板”按钮循环 `Subtitles→Danmaku→Ai→Flash→Subtitles`（`:4674-4680`）；独立窗口“字幕”菜单含“⚡ 秒传加速面板”（`:4108-4111`）且 `SwitchPanel` 会在独立窗口展开侧栏（`:2843-2850`）。**无遗漏的枚举分支**。
- **快捷键 P**：`mod.rs:1618-1620` 的 P 只做 `ToggleSidePanel`（不负责选哪个标签，全项目也没有 1–4 标签快捷键），当前标签为 Flash 时 P 可正常显隐该面板；帮助 `:3734,4125` 的说明一致。无需为 Flash 单独加快捷键（若要，可考虑 `Ctrl+1..4`，非必须）。
- **文字换行/滚动**：`flash_panel.rs:81-83` 的 `wtext` 用 `Label::wrap()`，长文案在 1280 宽下确实换行未溢出；侧栏外层有纵向 `ScrollArea`（`mod.rs:4975-4979`），理论上内容多（最近命中 + 5 条历史）时可滚动。1280×800 初始态截图末尾提示完整可见（y≈770，状态栏在其下），说明初始态刚好不溢出；有命中/历史后的高度与滚动未实跑（见 §5）。
- **点播预检主流程（代码层）**：仅 `flash_precheck && Baidu`（`:1759`）；仅 `ent.size >= 16MiB`（`:1814`）且 `raw_entry_md5` 为 32hex（`:1815`）；传入 `/秒传播放缓存`；`try_flash_import_md5` 的 `md5 trim+lowercase`、`size==0`/长度校验、`156` 或精确 `msg=="上传已完成"` 才轮询、miss 清理 `taskId` 等沿用光鸭实现（`upload.rs:810-880`，未改）。
- **12s 超时/校验/回退**：`timeout(12s, try_flash_import_md5)` 返回 `Err(_)` 只 warn 并继续百度（`:1862-1866`）；`Ok(None)`/`Ok(Err)` 均保持百度（`:1853-1861`）；命中后校验 `fe.id` 非空、`fe.path` 非空、`fe.size == ent.size`（`:1827-1831`），不通过仅 warn 不切源；切源后 `used_flash` 为真，首次 `resolve_playback` 失败会恢复原百度 drive/id/path/label 再解析（`:1879-1895`），fallback 后 label 无秒传后缀，不会被误记命中；`stat` 失败静默跳过预检（`:1813`）。
- **`on_remote_play_resolved` 记录**：在 `seq` 校验之后（`:1933-1935`）；`flash_hit` 由 label 后缀 `" · 光鸭秒传"` 判定（`:1936`），`flash_on` 取当前 cfg，`src_is_baidu` 取 `slot_by_id(&drive)`（`:1937-1941`）；命中时用 `strip_suffix` 还原原名并 `record_hit`（`:1951-1958`，MD5 丢失见 P2-2）；未命中且源为百度时 `record_miss`（`:1959-1962`）；解析最终 Err 且源为百度时 `record_miss`（`:2007-2010`）；过期 seq 直接 return，不会误写命中/未命中。命中后 `remote_target` 指向光鸭（`:1976-1982`），后续手动重试/自动续播不再重复预检（代码事实，风险见 P1-3）。
- **多百度账号文案诚实**：面板 `flash_panel.rs:8-9,95,173-177,237` 明确“光鸭库存是全局内容库存、命中只取决内容 MD5、账号多不提高命中率、不轮换/并发绕限速、不做多账号拉速；有会员/券权益可在顶部手动切自有账号”；与 `docs/多百度账号与秒传加速评估.md:6-9,60-65` 的结论一致。没有出现“多号加速/并发拉速/换号规避”类宣传；设置 hint 也写“仅自有/授权内容，接口可能失效”。
- **构建**：`cargo check -p wp-gui` 通过（exit 0，`Finished dev profile`），仅 2 条既有告警：`browser_login.rs:425` `last_snap` 赋值未读、`player/mod.rs:118` `hls_bandwidth_hint_due` 未使用；旧 QA 提到的 `used_flash` 未读告警已消失，**本轮无新增编译告警**。

---

## 4. 已运行的测试与检查

| 命令/动作 | 结果 |
|---|---|
| `cargo check -p wp-gui`（日志 `target/qa13_check.log`） | **成功**，exit 0；2 条既有 warning（见上）；无本轮新增告警 |
| `cargo test -p wp-gui` 第 1 次 | **79 passed, 0 failed, 1 ignored**（约 12.8s） |
| `cargo test -p wp-gui` 第 2 次（日志 `target/qa13_gui_test.log`） | **78 passed, 1 failed, 1 ignored**；失败为 `browser_login::tests::real_kernel_cdp_reads_cookies`（`browser_login.rs:1499`，拉起 `登录内核/chrome.exe` 的真实内核测试，报 sandbox/DevTools 环境错误），与 Flash 改动无关，属环境抖动 |
| `cargo test -p wp-gui -- --skip browser_login::tests::real_kernel_cdp_reads_cookies` | **78 passed, 0 failed, 1 ignored**（0.03s，均为已有缓存/快测） |
| Mock 截图：持久化为开、1280×800、`--page player`（demo） | `persisted_on_1280x800.png`：完整 1280×800；面板显示关/未启用 → **P1-1 证据** |
| Mock 截图：持久化为开、1200×700、`--page player`（demo） | `panel_1200x700.png`：完整 1200×700；标签/✕/正文右侧裁切 → **P1-2 证据** |

说明：未新增任何单测；测试数为 79（1 ignored）与旧 QA 的 79 一致，说明 Flash 测试仅新增了 2 条 label/icon 断言，无新行为测试。两次 `cargo test` 结果不同的原因已定位为 `real_kernel_cdp_reads_cookies` 环境 flaky（首次通过、二次失败），不归因于本轮代码。

**截图/证据文件（均在 `出/会员限速研究/logs/flash_panel_qa/`）**
- `persisted_on_1280x800.png`：`data_on_final`（`flash_precheck=true`，无 `.bad`）下 demo 播放的 Flash 面板。
- `panel_1200x700.png`：`data_on_1200`（`flash_precheck=true`，`window_size=[1200,700]`）下同一面板。
- `data_on_final/配置.json`、`data_on_final/日志/运行-20261221.log`：配置真值、运行记录（证明配置被正常加载且未被改写为 false）。
- 参考旧图：`出/会员限速研究/logs/flash_panel3.png`（1280×800，面板初始态，与本次 1280 结果一致）。

## 5. 未验证项（本次没有账号/线上调用，以下均未真机验证）

1. 真实 156 命中、`get_info_by_task_id` 返回字段、`fe.id/path/size` 校验通过后的改播；`label="· 光鸭秒传"` 在真实源上确实触发 `record_hit`。
2. 12s 超时（光鸭慢/挂）、`try_flash_import_md5` 报错、未命中清理、`stat` 失败、加密态/缺失 MD5、`<16MiB` 跳过各自的面板状态文案；超时后云端是否已生成副本（P2-4）。
3. 光鸭 `resolve_playback` 失败→回退百度成功时，`record_miss` 文案实际表现（P2-3）；命中后播放中失效→重试/续播只走光鸭（P1-3）。
4. `record_hit` 后“最近命中/本会话命中（最多 5 条展示，最多存 8 条）”布局：多一条命中后 1280×800 是否出现纵向滚动、滚动条是否可用、长路径/长文件名换行；`MD5` 行为空（P2-2 逻辑已确定）。
5. 真实多百度账号 + 多光鸭账号下的账号列表/目标选择（P2-1）；`guangya_account` 在光鸭未登录但槽位存在时是否真的显示名字（代码推断，本次截图未出现该分支，需过滤后复测）。
6. 独立播放窗口（最小 960×600）与全屏（1280/1920 屏）下 Flash 面板的标签/✕/正文布局；本次只实跑主窗口 1280×800 与 1200×700，按 `side_panel_width` 计算独立窗口更窄、风险更高。
7. 打开播放器时“设置页改了开关”的实时同步、重启后直接播放**百度网盘**文件的场景（该场景 `start_remote_resolve` 会同步，预计显示正确，但需真机确认）。
8. `cargo check` 仅检查 wp-gui；未全 workspace check / 未发版构建。

## 6. 发版建议（明确）

- **可发版前提**：默认关闭（`flash_precheck=false`）保持不变，设置页/面板标注“实验、可能失效/触发风控、仅自有授权内容”；本版不要默认开启或主推“稳定秒传加速”。
- **合并前优先修（小改）**：**P1-1** 开关镜像（重开/本地/demo/设置页实时一致）；**P1-2** 1200 宽（及独立窗口 960）下标签/✕/正文裁切——这两项是验收项且复现稳定。
- **文案/能力对齐**：**P1-3** 要么把“光鸭失败回退百度”限定为“首次取链失败”，要么补 `origin` 兜底；同时补 P2-3 的原因区分，避免“命中后回退”被写成“未命中”。
- **可随后跟进**：P2-1 账号过滤、P2-2 MD5 回传、P2-4 stat 超时/文档措辞、P2-5 全 0 校验、P2-6 单测、P2-7 设置 hint、P2-8 文档注记。
- 真机验证清单（§5）完成前，发布说明请保留“命中率/耗时/回退行为以服务端为准，未命中自动回退原百度”等免责声明。

---

## 附：root 合并前修复记录（2026-12-21 06:3x）

- P1-1（重启/本地/演示下持久化开关与面板显示相反）：已在 `App::new` 启动时与设置应用处把 `cfg.download.flash_precheck` 同步到 `player.flash.enabled`；设置热改同时更新面板状态文案。
- P1-2（1200×700 窄面板四标签/✕/正文裁切）：`show_side_panel` 改为 `horizontal_wrapped` 自动折行；标签移除“ · 关”后缀；✕ 始终可点；`flash_panel` 全部长文案显式 `.wrap()`；1184×661 实测截图 `出/会员限速研究/logs/flash_panel_1200x700.png`（四标签+✕ 可见、正文无右裁）。
- P1-3（“光鸭失败回退原百度”过度承诺）：面板文案已收紧为“未命中/首次解析失败自动回退原百度；光鸭副本播放中失效时，重试仍优先光鸭”。
- 额外：账号概览仅统计 `drive.is_some()`；点播 `raw_entry_md5` 拒绝全 0；前置 `stat` 5s 超时；`record_miss` 文案改为“未命中/不可用”。
- 仍保留：无 hit 的 MD5 展示（record_hit 传空）、single-flight/内容→光鸭索引、真机 156/清理/命中率验证（未做）。
