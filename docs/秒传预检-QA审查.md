# 秒传预检 / 夸克 update-hash finish / 点播秒传 QA 审查

- 审查时间：2026-12-21（Asia/Shanghai）
- 审查基线：`3a8975a` + 当前未提交工作树（`git diff --stat`：11 个变更文件，+320/-9；另有 3 个未跟踪研究文档）
- 方式：**只读代码审查 + 本地测试/检查**；未改源码、未 commit、未调用真实账号或线上接口，未创建/删除任何云任务。
- 产出文件：仅本文件 `docs/秒传预检-QA审查.md`。

## 0. 结论摘要

| 级别 | 数量 | 结论 |
|---|---|---|
| P0（崩溃/误删用户文件/必然数据损坏） | 0 | 未发现预检路径误删文件或错误清理他人任务；清理只使用本次响应里的 `taskId` |
| P1（假成功、不可取消长等待、点播阻塞/过期请求落盘） | 3 | 建议合并前修复，或在默认关的前提下明确接受并补真机验证 |
| P2（边界、回退、重复、文案/文档、测试覆盖） | 9 | 建议跟进 |

**是否建议发版**：**可以“默认关闭”随版本发布，但不建议本版本把 `flash_precheck` 默认打开或宣传为稳定“0 字节必成”**。P1-1 会让传输任务在未拿到可信条目时显示“完成”；P1-2/P1-3 在 156 命中但任务长时间 147 时，会有最长 300s 的不可取消等待或“已取消但云端已导入”。夸克 `update/hash → finish` 修复本身逻辑正确、未见 P0/P1，但无单测、未经真机验证。

## 1. P1 问题（建议合并前处理或明确接受）

### P1-1 引擎命中后不核实条目，可“假成功”（确定性代码缺陷）

**位置**
- `crates/wp-transfer/src/engine.rs:2101-2123`（命中分支）
- `crates/wp-drive-guangya/src/upload.rs:854-856`（`wait_task` 后直接 `entry_from_upload_info`）
- `crates/wp-drive-guangya/src/upload.rs:882-925`（`wait_task` 仅要求 `msg=="success"` 且 `data` 非 null）
- `crates/wp-drive-guangya/src/upload.rs:928-950`（`entry_from_upload_info` 缺字段时**合成**条目）

**事实**
1. `try_flash_import_md5` 不检查 `info` 是否含 `fileName/fileId/fileSize`；`entry_from_value(info)` 返回 `None` 时 `entry_from_upload_info` 直接用 `fallback_name/fallback_size/join_path(dir_path, name)` 造一个 `RemoteEntry`（其单测 `upload.rs:1242` 明确断言空对象也回退成功），`id` 可为空、`raw` 为 `None`。
2. `wait_task` 只要 `msg=="success"` 且 `data` 非 null 就返回；`data` 为空对象 `{}` 也满足。
3. 引擎命中后没有任何对账：不要求 `fe.id` 非空、不比较 `fe.size == total`、不比较名称、不再 `dst.stat(&fe.path)` 或列目录确认；并直接 `let done = fe.size.max(total);` 返回 `ExecOutcome`，`finish` 后任务为 Done、进度 100%。

**复现思路（离线 mock 即可）**
- 让 mock 的 `get_info_by_task_id` 返回 `{"code":0,"msg":"success","data":{}}`：`wait_task` 返回 `{}` → 合成 `/目标目录/文件名` 条目（size 被回填为 total）→ 引擎 Done，但目标盘实际无文件。
- 或返回 `data.fileSize != total`：`done = max(fe.size,total)` 把差异吞掉，仍显示 Done/100%，`remote_name` 取服务端名字。

**影响**：跨盘任务“0 字节导入成功”可能是假阳性；用户以为文件已在光鸭，实际不存在或尺寸不符。点播链路因随后要 `resolve_playback(fe.path)`，假条目的 `fe.path` 解析失败会回退百度，影响相对可控；**跨盘链路无此兜底**。

**建议**
- 命中后至少校验：`fe.id` 非空、`fe.name` 与目标名一致（允许服务端改名时记录）、`fe.size == total`；否则按未命中/失败回退。更稳的是 `dst.stat(&fe.path)`（或列父目录）二次确认存在且大小正确。
- 将 `done` 改为严格使用 `total` 或确认后的 `fe.size`，不要 `max()` 掩盖不一致。
- `wait_task` 可要求 `data` 至少含 file 标识字段；对缺字段返回可诊断错误，而不是回退合成成功条目（普通上传路径也建议同样加固）。
- 在 note/日志/文档明示：该路径以“源 MD5 + 服务端 156 + 返回条目”为准，**不读取内容、不做 SHA-256/内容一致校验、不写内容索引**（见 P2-4）。

### P1-2 预检不可取消/暂停，最长 300s；取消或暂停后仍会真实导入

**位置**
- `crates/wp-drive-guangya/src/upload.rs:854`：`let mut noop: ProgressFn = Box::new(|_, _| true);` 传给 `wait_task`
- `crates/wp-drive-guangya/src/upload.rs:882-925`：仅当 `code==147` 时循环；`POLL_INTERVAL_SECS=1`、`POLL_TIMEOUT_SECS=300`（`upload.rs:39-40`）；除超时外唯一退出方式是 progress 返回 `false`，noop 永远为 true
- `crates/wp-transfer/src/engine.rs:2090-2135`：预检前/后都不查 `ctx.control`；`run_task` 在 `1503-1511` 事后用 `stop_state` 把 Done 覆盖为 Canceled/Paused

**事实/复现**
- 开启开关，源为百度 ≥16MiB 且 156 命中，`get_info_by_task_id` 持续返回 147：预检占用并发许可最多 300s，任务进度停在开始阶段（无任何进度上报），点取消不生效，直到 `wait_task` 返回或超时。
- 若预检在用户取消后成功返回：`is_current` 仍为 true（`cancel` 只 `request_cancel` 不增 generation，`engine.rs:635-637`），`stop_state` 为 Canceled → `finish` 将 Done 改为 **Canceled**；但远端 `try_flash_import_md5` 已完成导入，**文件留在目标盘**，未清理。
- 暂停同理：`finish` 记为 Paused，文件已落目标盘；再点继续会重新走 `cross_copy_once`（本地无中转文件、`already=false`）→ 再次 156 → 再导入一份同名文件（若服务端允许同名，产生重复；见 P2-1）。
- 若 300s 后超时返回 Err：引擎 catch 后走普通下载+上传；若服务端其实已导入成功（仅轮询慢/异常），普通上传可能再产生一份。

**建议**
- 给 `try_flash_import_md5` 传入 control-aware 的 `ProgressFn`（检查 `ctx.control.is_stopped()` 返回 false），使轮询可被取消；并加独立于普通上传的**短预检超时**（例如 10–30s，命中等待超时即当作未命中回退，不拖 300s）。
- 命中返回后、写 note/返回 Done 前检查 `ctx.control`；若此时已取消/暂停，至少记录明确日志/note（“已取消但远端可能已导入”），并考虑调用目标盘删除该条目或禁止在 Paused 状态重复预检。
- 等待期间上报“正在秒传预检”的进度/阶段（或 UI 状态），避免 0% 卡死观感。

### P1-3 点播预检串行阻塞播放、无超时/不可取消，过期请求仍继续导入

**位置**
- `crates/wp-gui/src/pages/player/mod.rs:1738-1749`（开关/选光鸭实例）
- `crates/wp-gui/src/pages/player/mod.rs:1769-1808`（`resolve_playback` 之前串行 `stat` + `try_flash_import_md5`）
- `crates/wp-gui/src/pages/player/mod.rs:1834-1846`（原有 13s 转码重试）
- `crates/wp-gui/src/pages/player/mod.rs:1854-1871`（`seq` 只在事件回到 UI 时才比较）
- 同 P1-2 的 `wait_task` 300s 上限

**事实/复现**
- 开启开关后，每次点播 ≥16MiB 的百度文件都会先 `stat`，再发光鸭预检；若 156 后轮询 147，最坏 300s 后才继续 `resolve_playback`。期间 UI 仅提示“正在解析网盘播放源”，无 `seq` 变化检测、无超时、无取消入口。
- 用户点第二个视频（`remote_seq` 自增）后，第一个任务仍会继续预检并**真实导入**到 `/秒传播放缓存`，随后继续 `resolve_playback`（可能创建新的代理会话/上游预读）；等它 emit `RemotePlayResolved` 时因 `seq != self.remote_seq` 直接 return，新会话无人 `close`，存在代理会话/资源泄漏（原代码快速切源就有此风险，但预检把窗口从毫秒级拉长到分钟级）。离开播放器页同理。
- `stat` 在 `resolve_playback` 里通常还会再做一次，开启开关后每次点播多一次百度 stat + 光鸭 token/清理请求；未命中时也会多出这些延迟（通常秒级，但不显示阶段）。

**建议**
- 用 `tokio::time::timeout`（建议 8–15s，覆盖 stat+预检；与 P1-2 的短超时一致）包住点播预检；超时/错误只记日志并按未命中继续原百度播放。
- 在预检 `await` 前后检查请求是否已过期（可传 `Arc<AtomicU64>`/当前 `seq` 快照或每次检查 `remote_seq` 的通道），过期立即返回，不继续导入/解析。
- `on_remote_play_resolved` 的 `seq` 不匹配分支也应释放/关闭 `playback` 已创建的代理会话（若能拿到 token）；或让过期任务在 resolve 前就退出。
- 可选：相同（百度文件 MD5）短时间内的并发点播做单飞/去重；UI 预检期间显示“正在尝试光鸭秒传预检…”，失败静默回退。

## 2. P2 问题与边界

### P2-1 重复导入：点播每次播放/重试都重新 156；重试后 `remote_target` 指向光鸭副本，丢失回百度兜底

- `player/mod.rs:1776` 固定目录 `/秒传播放缓存`，每次 `start_remote_resolve`（首次、重试、重新打开）都重新预检；没有先查目标是否已有该文件、没有复用既有条目、没有清理/过期策略。若光鸭允许同名文件，反复播放/“重试”会在该目录累积多份副本（若服务端自动去重/覆盖，则仅为多余 API 调用）。
- `player/mod.rs:1894-1900` 命中后把 `remote_target` 写成光鸭 `drive/path/label`；此后 `retry_remote_playback`（`1943-1965`）和可恢复错误自动重取链（`2829-2843`）都只重取光鸭副本，**不会再回退原百度**。若光鸭副本后来被删/失效/无权限，用户点“重试”只会一直失败，需重新从百度文件入口打开（会重新预检，可能又建一份）。
- 标签为 `"{原名} · 光鸭秒传"`（`1784`）；仅用于展示/日志/重试传参，当前未发现被当作文件名使用，安全。
- 建议：预检前先查 `/秒传播放缓存` 是否已有同名/同大小条目并复用或 `stat` 确认；或由 `try_flash_import_md5`/点播层做短期去重缓存；为“光鸭副本失效”保留原百度来源作为兜底（`RemotePlayTarget` 可记录 fallback）。

### P2-2 源 MD5 可信度边界：形状校验挡住了加密态，但未挡占位值；命中未对账

- `crates/wp-transfer/src/engine.rs:33-46`、`crates/wp-gui/src/pages/player/mod.rs:1645-1659`：只接受 `trim` 后 32 位纯 hex 并转小写。百度标准“展示态”加密 MD5 第 9 位是 `g` 之后字母（如 `e13dabb7dn1df...`，见 `wp-drive-baidu/src/upload.rs:752-755`），会被正确拒绝，**不会把加密串当真实 MD5 发出去**；但也不会尝试 `decrypt_md5`（部分条目若返回可还原的展示态，只表现为“跳过预检/未命中”，不是错误命中）。
- 未拒绝 `0000…`、`0123456789abcdef…` 等明显占位 32hex（研究文档提到需去掉 `0{32}` 占位），也未校验源返回的 `fileSize` 与 MD5 自洽；若接口返回占位值，会发出无意义 token 并在未命中后清理。
- 未校验目标条目与源名称/大小（P1-1）；`wait_task` 只信 `msg=="success"`；研究已提示百度 `md5` 有“展示态/不可信”反馈，当前 `raw.md5` 实测样本有限。建议：拒绝全 0/已知占位/空文件 MD5；加命中日志（源名、源 size、请求 md5 前 8 位、返回 id/size/name），并在连续异常时自动降级关闭预检；真机抽检大文件、加密条目、刚改名/转存条目。

### P2-3 目标盘未显式限定为光鸭；改名守卫 note 被覆盖；`156`/清理细节

- `engine.rs:2090-2098` 条件只限 `src_kind == Baidu`，未限 `dst.kind() == Guangya`；目前只有光鸭实现 trait（其它盘默认 `Ok(None)`，见 `wp-drive/src/lib.rs:363-376`），所以**当前实际安全**，但未来其它适配器实现后会被自动触发，且每次非光鸭目标会白调一次默认方法。建议显式 `dst.kind() == DriveKind::Guangya` 或 capability 常量，和文案“百度→光鸭”保持一致。
- `engine.rs:2109-2117` 的 `set_note` 会覆盖 `run_task:1360-1364/1381-1385` 已写入的敏感词警告/改名 note；建议在现有 note 后 `append`，保留审计信息。
- `wp-drive-guangya/src/upload.rs:839-841`：`api_post(..., &[156])` 的 `156` 已在 `DEFAULT_ALLOW_CODES`（`lib.rs:79`），属冗余但无害。未命中时若服务端返回非白名单 code（如 112），`parse_api_body`（`lib.rs:587-604`）会直接 `Err`，函数来不及解析 `data.taskId` 清理；不过正常上传 miss 也必须返回白名单 code 才能继续，实际 miss 大概率是 0/200，风险低。建议至少把 `code/msg` 摘要写日志（目前未命中只记文件/大小）。
- 清理（`upload.rs:866-877`）：只删本次响应里的 `token.task_id`，payload `{taskIds:[...]}` 与文档一致，**未发现删错任务/删用户文件的路径**；失败只 debug 日志、继续回退。但 `/userres/v1/file/delete_upload_task` 对 `/userres/v2` 令牌是否有效**从未真机验证**（研究文档亦标注）；若失效会遗留上传任务。建议真机 A/B：未命中文件 → 任务列表/回收站确认无残留、随后普通上传成功；并在清理失败时提高日志级别/计数以便观测。

### P2-4 “内容一致优先”被旁路

- `engine.rs:1924-1975` 的 `record_content_first` 只在 `download_once`（及 BT）调用，`cross_copy_once` 普通路径本身未调用；命中预检后更不读取本地文件，因此既不计算 SHA-256/写入 `.wpmeta.json`，也不追加 `内容索引.jsonl`。若用户开启 `content_first`，本路径实际只依赖源 MD5 + 光鸭 156，**没有本地内容校验**。建议：在 note/设置文案/文档明确说明；若要保留“内容一致优先”，至少对命中条目做服务端元数据对账（size/name/hash 若可取）并记录“未做本地内容校验”，或对该路径禁用“内容一致”承诺。

### P2-5 夸克 `update/hash` 命中分支：无 OSS 回退；`finish` 成功但缺 `fid` 时直接报错

- `crates/wp-drive-quark/src/upload.rs:609-634`：`update/hash` 返回 `data.finish=true` 后调 `file/upload/finish {task_id,obj_key}`；若该请求失败或返回空 `fid`（`618-626`）直接 `Err`，不会回退 OSS 分片（此时服务端已判定秒传，回退 OSS 是否可行未知，但至少可尝试 `resolve_retry(target_path)` 按路径找回条目，避免“文件其实已建好却任务失败→重试/重复”）。普通 OSS 路径 `823-847` 有同样“finish 成功但缺 fid → 失败”的旧行为，非新增回归，但新分支同样暴露。
- 无重复 finish：`upload/pre` 的 `quick_hit`（`563-574`）提前 return；`update/hash` 的 finish 分支（`609-634`）也提前 return；两者互斥，单次 `upload()` 只会在一条路径里调用一次 `file/upload/finish`。`as_bool` 支持 bool/0-1/`"true"` 等（`wp-drive-quark/src/lib.rs:219-231`），`data_of` 安全克隆 `data`，字段解析与普通路径一致。
- 进 `update/hash` 前的字段校验 `589-594` 要求 `upload_id/obj_key/auth_info` 非空；若某个 rapid token 变体在 `upload/pre` 省略 `auth_info`（秒传本不需要 OSS），会在到达新分支前就报“预上传返回字段不完整”。建议：`task_id`/`obj_key` 先只要求 update/hash 所需字段，`auth_info`/`upload_id` 仅在确认 `finish!=true` 进入 OSS 路径前校验。
- 进度顺序：`619-621` 先 `report(total,total)?` 再 `invalidate_cache`/判 `fid`；若用户在最后一次进度回调恰好取消，会返回取消/错误，但 `finish` 已成功、缓存未失效。正常分支 `833-835` 同构。建议把最终 `report` 移到 `fid` 校验/`invalidate_cache` 之后，或忽略 finish 成功后的 report 失败并记录日志。
- 真机待验证：该分支从未在测试中走过；需确认 `update/hash` 响应的 `data.finish` 字段/类型、`upload/finish` 返回的 `fid` 位置、`file/upload/finish` 后文件名/路径解析与普通路径一致，以及 `finish:true` 时的 `obj_key` 就是可用值。

### P2-6 文档自相矛盾 + 文案透明度

- `docs/秒传式跨盘与在线播放评估.md:70` 仍写“播放器自动……联动（当前……仍需用户选择光鸭副本）”，但 `player/mod.rs:1736-1855` 已实现自动改播；`docs/……评估.md:16` 仍写上传没有 `delete_upload_task` 清理，与本轮新增预检清理不一致（该行描述的是普通上传，容易被误读）；`docs/跨盘传输优化-20261221.md:63-66` 与 `docs/秒传式……评估.md:65-69` 基本同步，但应加一句“播放器已实现、点播预检同样受 300s 等待/重复导入边界影响”。
- 设置页 hint（`settings.rs:255-258`）写“仅自有/授权内容，接口可能失效”，已覆盖合规；但预检会把**文件名与 MD5** 发给光鸭并在点播时自动创建 `/秒传播放缓存`、导入文件，hint 未写明“会发送文件名/自动建目录/可能留存光鸭副本”，建议补充，避免隐私/预期落差。

### P2-7 测试覆盖与编译告警

- 新增的 `try_flash_import_md5`、`source_entry_md5`、`raw_entry_md5`、引擎命中分支、点播预检/回退、夸克 `finish=true` 分支**均无单元测试**；现有测试全过只说明无编译回归，不覆盖新逻辑。建议至少补纯函数测试（MD5 筛选/占位值、`as_bool` finish 解析、命中条目 size 校验）和 mock 级“未命中清理/命中超时回退/空 data 不得成功”测试。
- `cargo check` 新告警：`crates/wp-gui/src/pages/player/mod.rs:1821` `used_flash = false;` 赋值后未再读取（`value assigned to used_flash is never read`）；可删该赋值或在回退后显式使用。其余警告（`last_snap`、`hls_bandwidth_hint_due`、`DOWNLOAD_SIZE_LIMIT_BYTES`、workspace 未用依赖）非本轮引入。

## 3. 审查通过的项（无 P0/P1 的部分）

- **默认关闭与配置**：`wp-core/src/config.rs:156-160` `#[serde(default)] pub flash_precheck: bool`，`Default` 为 `false`（`214-215`）；`app.rs:776` `SettingsDraft` 字段、`2260` 保存写回、`3022` 读取，`settings.rs:255-258` 复选框——加载/保存链路完整。旧配置无该字段时不会打开，未知新字段也不会破坏旧版本反序列化（`serde` 默认忽略未知字段，依赖现有 `DownloadConfig` 未设 `deny_unknown_fields`）。
- **开关作用点**：引擎 `engine.rs:2090-2093` 检查 `ctx.download.flash_precheck` + 源 Baidu + `total >= 16MiB`；点播 `player/mod.rs:1738` 检查开关 + Baidu + `s.drive` 存在（仅取第一个已初始化的光鸭实例；多光鸭账号时会选第一个，非用户目标盘——P2，建议与跨盘目标盘一致）。`raw.md5` 缺失/非 32hex 时跳过，不阻塞普通链路。
- **光鸭实现**：`upload.rs:810-880` 仅发 `name/fileSize/md5/parentId/capacity:30`，不读本地字节、不伪造哈希；`156` 或精确 `msg=="上传已完成"` 才走 `wait_task`；`taskId` 缺失/响应异常分别回退 `Ok(None)`/`Err`；命中日志不泄露完整 MD5（只前 8 位）；`lib.rs:516-523` trait 转发正确。
- **引擎回退**：未命中 `Ok(None)` 继续原下载+上传；`Err` 仅 warn 后回退；`already` 有完整中转文件时跳预检；命中不经过 aria2/内置下载/OSS 上传；`ExecOutcome` 的 `remote_name/total/done` 形状与普通上传一致；`finish` 对 Done 无残留中转文件清理问题。`ctx.src_kind == Baidu` 已挡住非百度源；`try_flash_import_md5` 默认 trait 返回 `Ok(None)` 不破坏其它盘。
- **点播回退**：光鸭副本 `resolve_playback` 失败时（`1815-1832`）重置 `used_flash=false`、恢复原百度 `drive/drive_id/path/label` 并重新解析；`resume_at` 全程保留；`seq` 过期在 `1870` 丢弃；`remote_target` 用光鸭副本的 `drive/path/label` 和 `network.size`，与代理 token 使用的 `drive/path` 一致；光鸭副本 play 失败后不会误走 13s 转码重试（已回退为百度，再按百度结果判断）。注意：回退只覆盖“首次解析失败”，后续播放中失效走 `remote_target` 光鸭重试（P2-1）。
- **夸克**：见 P2-5；`finish` 字段解析、单次 finish、`invalidate_cache` 时机（fid 判空之前，无害）、错误传播（`?` 与旧路径一致）、无 OSS 上传副作用。

## 4. 已运行的测试与检查（本地，2026-12-21）

| 命令 | 结果 |
|---|---|
| `cargo test -p wp-drive-quark --lib` | **60 passed, 0 failed, 0 ignored**（0.78s）；含 hash/sha1/upload helper 等 |
| `cargo test -p wp-drive-guangya --lib` | **84 passed, 0 failed, 0 ignored**（0.03s）；含 `upload_info_maps_entry`、`upload_token_parsing` 等（无预检新测） |
| `cargo test -p wp-transfer --lib` | **31 passed, 0 failed, 1 ignored**（4.05s） |
| `cargo test -p wp-gui` | **79 passed, 0 failed, 1 ignored**（2.79s） |
| `cargo check -p wp-gui -p wp-cli` | **成功**（Finished dev profile）；gui 3 warnings（含新增 `used_flash` 未读），quark 1 warning，workspace manifest 3 warnings |

原始日志：`target/qa_quark_test.log`、`target/qa_guangya_test.log`、`target/qa_transfer_test.log`、`target/qa_gui_test.log`、`target/qa_check.log`（构建产物，未入库）。

## 5. 未验证项 / 建议真机清单

本次**没有**调用任何用户账号或线上接口；以下均未验证：
1. `get_res_center_token` 对 MD5 真实命中返回结构（`code=156/msg=上传已完成`、`data.taskId` 位置）、未命中返回的 `code/msg/taskId`、占位/加密 MD5 实际表现。
2. `/userres/v1/file/delete_upload_task {taskIds:[...]}` 能否清理 `/userres/v2` 未命中令牌；清理后上传任务列表/回收站是否无残留；并发/重试时是否可能误删同 MD5 的正常上传任务。
3. 156 命中后 `get_info_by_task_id` 的就绪时序：是否只返回 147 再 success；是否可能先返回 `msg=success` 但 `data` 不全；返回 `fileSize/fileName/fileId` 字段名与 `entry_from_value` 是否匹配；实际耗时（用于定 P1-2/P1-3 超时）。
4. 光鸭是否允许 `/秒传播放缓存` 下同名重复导入、是否自动重命名/覆盖；配额占用与清理方式；点播每次命中是否会累积副本。
5. 夸克 `update/hash` 命中真机：`data.finish` 类型、`upload/finish` 返回 `fid`、列表 1–3s 可见性、与旧 OSS 路径并存无回归、失败/取消后的重试是否重复 finish。
6. 大文件（≥16MiB、跨盘≥阈值边界、刚好 16MiB-1 字节不触发）、非百度源、无 Guangya 已初始化实例、多 Guangya 实例、命名冲突/敏感词改名（note 保留）、aria2 开启时回退、`content_first` 开启时指纹/索引行为。
7. GUI 手工回归：设置保存/重启保持开关；点播预检期间切歌/离开页面/重复点击/点“重试”/断网；任务暂停→恢复→取消；上传任务与点播并发预检。

## 6. 发版建议（明确）

- **不建议默认开启 `flash_precheck`**，也不建议在未真机验证前把它作为主推卖点；默认关 + 设置页实验标注 + 失败回退的设计可接受。
- 合并/发版前优先处理：**P1-1**（命中校验，防假成功）、**P1-2**（取消/暂停/短超时）、**P1-3**（点播超时与过期请求）。若暂不改，请在发布说明中写明“实验、可能等待较久/取消不保证阻止云端导入、命中以服务端返回为准”，并由 lead 决定是否接受。
- 夸克 `update/hash finish` 修复**可独立保留**：逻辑与现有 finish 路径一致、未发现 P0/P1；但请先真机验证命中分支，并补 `finish:true` 的单测/回退策略后再默认依赖其“省流量”收益。
- 文档：修正 `docs/秒传式跨盘与在线播放评估.md:70`（播放联动已落地）、`:16`（普通上传 vs 预检清理）、并在设置 hint 补充“会向光鸭发送文件名/MD5、自动建 `/秒传播放缓存` 并可能留存副本”。

---

## 附：root 合并前修复记录（2026-12-21 06:3x）

- P1-1（命中不核实可假成功）：`engine.rs` 新增 `flash_cross_attempt`：30s 超时、要求 `id/path/size==total`、并 `dst.stat(fe.path)` 复核（10s 超时）；任一不过回退普通传输；`done=fe.size` 不再 `max`。点播预检 12s 超时并校验 id/path/size，失败回退百度。
- P1-2（预检不可取消/最长 300s）：跨盘 30s、点播 12s 总超时；跨盘命中后 `control.is_stopped()` 返回 Canceled；`source_entry_md5` 拒全 0；源仅 Baidu。
- P1-3（点播阻塞/过期请求）：12s 预检超时 + 前置 stat 5s 超时 + 条目校验；`seq` 在回调判断过期；仍无 single-flight/切视频时取消后端 future（已记入后续）。
- 夸克 `update/hash finish=true` 分支保留（要真机验证）；无 OSS 回退属可接受（未命中仍走原流程）。
