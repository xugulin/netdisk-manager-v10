# Windows 传输时 Cookie 失效 / 兜底失败 · 排查研究报告

> 日期：2026-12-16
> 范围：`wp-transfer`、`wp-drive-quark`、`wp-drive-baidu`、`wp-net`、`wp-core`、`wp-gui`
> 状态：**仅排查，不修改行为**。用户原始日志/报错文本尚未拿到，以下区分「已证实代码事实」与「候选根因」。

## 1. 先把「兜底」对应到代码

V10 **没有** V8_3/V9 Python 版那种传输级「失败兜底（直链失败后保守本地中转）」开关；
跨盘本来就是「源 → 本地中转 → 目标」，与 V9 的兜底路径等价。
与「Cookie 失效兜底」真正相关的只有下面几条：

| 网盘 | 机制 | 位置 | 能续什么 | 不能续什么 |
|---|---|---|---|---|
| 夸克 | 下载被 CDN 403 后强制 `GET member` 刷新 `__puus` 再重试 1 次 | `crates/wp-drive-quark/src/download.rs:230-260`、`session.rs:322-341` | 派生 Cookie `__puus` | `__kps/__uid` 真正过期 |
| 百度 | `errno:-6` / 缺 bdstoken 时 `gettemplatevariable` → 回退 `loginStatus` 刷新 bdstoken 重放 1 次 | `crates/wp-drive-baidu/src/http.rs:250-300,400-500` | 仅 CSRF 令牌 `bdstoken` | `BDUSS/STOKEN`（注释明确「不能续期」） |
| 光鸭 | 业务 401 时单飞刷新 access_token 重放 | `crates/wp-drive-guangya/src/lib.rs:217-270` | OAuth access_token | refresh_token 失效 |
| 登录 | 百度扫码只读 → 自动打开内置 Chromium 补 pan 域 STOKEN | `crates/wp-gui/src/app.rs:2581-2605` | 重新登录 | 内核缺失 / 登录窗口失败时无兜底 |
| 内置登录 | CDP 读 Cookie，百度要求 **pan 域** STOKEN | `crates/wp-gui/src/browser_login.rs:813-890` | 浏览器会话 | 内核不在包内时不可用 |

**结论 1（已证实）**：三家网盘适配器都能在「派生令牌过期」时自愈，
但 **没有任何一条路径能续期身份 Cookie 本身**（百度 BDUSS/STOKEN、夸克 `__kps/__uid`）。
身份 Cookie 被服务端判定过期/轮换后，V10 唯一正确的动作是重新登录，
不存在真正意义上的「自动兜底」。

**结论 2（已证实）**：传输引擎把认证错误当作**终止性失败**，不重试、不等待重新登录、
不自动重提；GUI 传输页只把错误文案显示在任务行上（`crates/wp-transfer/src/engine.rs:1478-1484`，
`crates/wp-gui/src/pages/transfers.rs:271-288`）。
所以传输中途身份 Cookie 失效时，用户看到的就是任务失败 + 「需要重新登录」，
这与「Cookie 失效兜底失败」的描述一致。

## 2. 已发现的代码缺陷（按可能性排序）

### H1（高）夸克 `__puus` 刷新兜底被本地过期检查挡住，且刷新失败被吞掉

1. `download_to_file` 第一步是 `self.api.ensure_valid()?`（`download.rs:170`），
   它按本地 `expires_at` 判定过期并直接返回 Auth，**根本走不到**后面
   `refresh_puus(true)`（`AllowExpired` 模式本来就是为「本地已过期但服务端还能刷」准备的，
   `session.rs:159-166,310-341`）。长传输跨过 `expires_at` 时，
   刷新兜底不可达。
2. `expires_at` 取关键 Cookie 的最小过期时间，且后续刷新只用
   `old.min(new)`（`session.rs:475-486`），**只会缩短不会延长**；
   服务端滚动下发新 `__puus` 也无法把本地有效期推后。
   旧凭证实测：`saved_at=1792386068`、`expires_at=1792420633`，
   正好是扫码登录时间 + 24h（`出/真机联调数据/账号/quark/凭证.json`），
   后续 01:36–13:01 多次「已写回刷新的 Cookie」期间 `saved_at` 更新、
   `expires_at` 未变，符合该逻辑。
3. 403 后刷新调用 `let _ = self.api.refresh_puus(true).await;`（`download.rs:240`）
   **丢弃了刷新结果和失败原因**；刷新没成功也会继续拿旧 Cookie 重试，
   最终统一报「Cookie 缺少或已失效的 __puus，刷新后仍失败：…」，
   把「刷新请求失败（网络/接口错误）」误报成「Cookie 失效」。
4. 兜底触发条件只看下载错误文本是否含
   `RequestDeniedByCallback / auth miss / auth not found / require login`（`download.rs:33-41`），
   且 `http_status_error` 只取响应体前 240 字符（`wp-net/src/client.rs`）；
   若 CDN 404/412 或无该文案，刷新兜底完全不触发。
   另外若 `file/download` 接口本身因 Cookie 失效返回 401/403，只有 `refresh_puus(false)`
   （已有 `__puus` 时直接返回），不会强制刷新，也不会进入 403 兜底。

### H2（高/Windows 相关）凭证持久化在并发刷新下存在竞态，Windows 上尤其危险

- 夸克每次响应捕获到 `Set-Cookie` 变化都会写回 `凭证.json`
  （`session.rs:454-505`），传输默认多任务并发（夸克 4 并发），多个任务同时写同一个文件。
- 夸克 `write_private` 使用**固定临时文件名** `凭证.json.tmp`；
  Windows 分支先 `remove_file(path)` 再 `rename`（`session.rs:620-648`），并发的两个写者会互相
  覆盖/删除临时文件与目标文件，导致：
  - `rename` 失败，凭证未落盘（日志只有一行「写回凭证失败」）；
  - 最后一次落盘的是**旧快照**（后完成的旧请求覆盖新 `__puus`）；
  - 极端情况下目标文件在 remove 后短暂不存在（若此时另有读/重建实例会读到空凭证）。
- 同一模式也存在于 `wp_core::paths::atomic_write`（`crates/wp-core/src/paths.rs:135-150`），
  百度 `Session::save`（`session.rs:110-121`）也走它；百度 `mutate_session`（刷新 bdstoken/uk）
  同样会在并发传输时触发。
- 影响：内存里的会话刷新仍生效，所以**当次传输未必立刻挂**；但一旦重启主程序、
  或 GUI 重建了网盘实例（见 H4），就会读回旧/损坏凭证，表现为「Cookie 又失效了」，
  于是用户觉得刷新兜底失败。Windows 上 `remove + rename` 非原子且文件可能被占用/扫描，
  比 Linux 更容易触发。

### H3（高）传输任务持有旧网盘实例，重新登录后旧任务仍用旧会话

- `TransferEngine` 入队时把当时的 `Arc<dyn Drive>` 存进任务项（`engine.rs:62,277-411`）。
- GUI 的 `rebuild_drives()`（`app.rs:4417`）会清空并重新构造所有 `DriveSlot`
  （新增/移除账号、设置页保存都会触发：`app.rs:2064,2119,3263`、`pages/settings.rs:369,397`）。
  **引擎里的任务不会被重新绑定**，仍持有旧实例的 `Arc`；
  旧实例的会话对象与新建槽位的会话对象互不相同（各自从磁盘加载一次，之后只在内存刷新）。
- 结果：Cookie 失效 → 用户在**重建后的新实例**上重新登录 → 回到传输页点「重试」，
  任务用的还是旧 `Arc`，仍报需要重新登录。这完全符合「Cookie 失效兜底（重登）失败」。
- 另：应用重启后 `engine.load()` 恢复的所有任务 `src/dst` 都是 `None`
  （`engine.rs:859-875`），GUI 也没有任何重新绑定调用，
  这些任务点继续/重试只会报「缺少网盘实例」（`engine.rs:555,577,648`）。
  这是独立但相邻的缺陷，会放大「兜底失败」的观感。

### H4（中）百度侧的 Cookie 失效没有真正兜底，且部分传输路径绕过自愈

- `refresh_template()` 只刷新 bdstoken/uk，源码注释明确「不能续期 BDUSS/STOKEN」
  （`http.rs:400-402`）。
- `loginStatus` 回退只在本地 bdstoken 为空时才采用其值（`http.rs:466-477`）；
  已有旧 bdstoken 时不会被替换，且该通道本就可能只读（日志「只读风险」）。
- 上传分片 `post_chunk`（`upload.rs:530-590`）和下载 `download`（`download.rs:150-176`）
  直接发请求，不经过 `api_with_heal` 的 `-6` 刷新重放；
  普通 API 响应也**没有捕获 `Set-Cookie`**（只有登录/种植阶段捕获）。
  因此长时间上传/下载中途 STOKEN 被轮换时，没有刷新与重放。
- 真实日志已多次出现：
  `gettemplatevariable 刷新失败（需要登录：未登录或登录已过期（errno:-6）），回退 /api/loginStatus`
  （`出/真机联调数据/日志/运行-20261018.log:44,158,161`），
  说明该回退通道在真实环境经常走到。

### H5（中/Windows 相关）Windows 发行包可能缺「登录内核」，重登兜底不可用

- 仓库内现有 Windows 包 `出/网盘管理-win64.zip`（10-19 构建）**不含 `登录内核/`**
  （`unzip -l` 仅 80 个文件，无 `chrome.exe`）。
- 没有内核时 `browser_login::find_browser()` 返回 `None`，
  百度扫码只读后的自动回落只能提示改用手动粘贴 Cookie（`app.rs:2601-2605`）；
  传输中途 Cookie 失效后用户想重新登录也没有内置浏览器可用。
- 最新 `.github/workflows/release.yml` 已把内核打进包，但 `build-windows.ps1` 在缺内核时
  只打印黄色警告继续打包；且文档明确「Windows 实机未跑过」
  （`docs/内置登录-交付说明.md`）。需要确认报障用户拿到的包是否为含内核的新包。

## 3. 需要向用户确认的信息（关键分叉）

1. 具体是哪家网盘（夸克 / 百度 / 光鸭）？错误原文或截图？是否出现：
   - 「Cookie 缺少或已失效的 __puus，刷新后仍失败」→ 指向 H1
   - 「会话只读或已失效（errno:-6）」→ 指向 H4
   - 「夸克凭证已过期或无效，请重新扫码/粘贴 Cookie 登录」→ 指向 H1 的本地过期门禁
   - 「缺少网盘实例，无法恢复/重试」→ 指向 H3
2. 是否在报错后重新登录过？重新登录后是「重试任务」还是「重新新建任务」？是否在期间
   新增/移除过网盘实例或改过设置？→ 区分 H3。
3. 用户包内是否有 `登录内核\chrome.exe`？是否使用最新 release 而非 10-19 旧包？→ H5。
4. 日志：`数据/日志/运行-*.log` 中检索关键词
   `CDN`、`__puus`、`已写回刷新的 Cookie`、`刷新 Cookie 后写回凭证失败`、
   `-6`、`loginStatus`、`需要重新登录`、`缺少网盘实例`。
5. 传输是否跨过了登录后约 24 小时（夸克本地 `expires_at`）或持续数小时？→ H1/H2。

## 4. 建议的修复顺序（待确认后实施）

1. **夸克兜底可观测、可达**：
   - `refresh_puus` 返回 `Result`/明确结果，调用方区分「刷新失败」与「刷新成功仍被拒」；
   - `download_to_file` 先尝试 `AllowExpired` 刷新再判定本地过期，或把 `ensure_valid`
     移到刷新失败之后；
   - 刷新成功后正确延长 `expires_at`（按关键 Cookie 逐项记录过期时间，而不是只取 min）；
   - 强制刷新也覆盖 API 401/403（不止 CDN 403）。
2. **凭证写入串行化 + Windows 原子替换**：
   - 夸克/百度/配置/任务库统一使用带唯一临时名（pid+线程/随机）的写入；
   - 进程内用互斥锁合并同一凭证的并发写，写前取最新快照；
   - Windows 使用 `ReplaceFileW`/`MoveFileExW(MOVEFILE_REPLACE_EXISTING)` 语义或失败重试，
     避免 remove + rename 窗口。
3. **传输引擎支持重新绑定与认证恢复**：
   - 增加 `rebind_drives`（或让任务按 drive id 动态取实例），`rebuild_drives` 后调用；
   - 启动恢复任务时把 `src/dst` 绑定到当前网盘实例；
   - 认证失败时把账号标记为需登录、给出「重新登录并重试」入口，登录成功后自动重提可恢复任务。
4. **百度**：上传分片/下载遇到 -6/401/403 给出明确「需重新登录」并禁止无意义重试；
   普通响应补充 `Set-Cookie` 捕获；只读会话在入队前拦截（目前仅设置页/入队预检部分已做，
   需覆盖任务运行中失效）。
5. **Windows 打包**：确认 release 包内含 `登录内核/chrome.exe`；缺内核时构建失败或显著提示，
   并补 Windows 实机验收（登录 Cookie 导入、传输中断重登、重启恢复）。

## 5. 现有可直接复用的验证手段

- 夸克 403 刷新兜底：`crates/wp-drive-quark/src/download.rs` 现有单测 + 本地 mock 服务器
  模拟 403 `RequestDeniedByCallback/auth miss`，验证刷新只发生一次、提示正确。
- 并发凭证写入：对 `write_private`/`atomic_write` 写压力测试，验证 Windows 下不丢文件、
  不落旧快照（可在 Windows VM 或 wine 下跑）。
- 重新登录绑定：在 `wp-transfer` 加单测「重建网盘实例后旧任务能否拿到新会话」。
- 真实环境：三种网盘各做一次「传输中使登录态失效（另一处重新登录/清 Cookie）→ 观察错误 →
  重新登录 → 重试」，记录日志与结果。

---

## 6. 定向补充：用户场景为「百度 → 夸克」跨盘传输（Windows）

方向已由用户确认：**源 = 百度，目标 = 夸克**。下面只列这条链路与 Cookie 失效相关的路径。
注意跨盘单文件是 `src.stat` → `dst.ensure_dir` → `src.download`（百度直链下载到本地中转）
→ `dst.upload`（夸克 OSS 分片上传），见 `crates/wp-transfer/src/engine.rs:1805-1894`。

### 6.1 该链路里真正的「Cookie 兜底」只有一条：百度的 bdstoken 双通道刷新

- **百度**：`api_with_heal` 在 `errno:-6` 时调用 `refresh_template()`
  （`http.rs:250-300`），先 `gettemplatevariable`，失败回退 `loginStatus`
  （`http.rs:400-500`，日志会打印「回退 /api/loginStatus」「兜底（只读风险）」）。
  它只能刷新 `bdstoken/uk`，**不能续期 BDUSS/STOKEN**（源码注释明确）。
  一旦身份 Cookie 真正过期，两条通道都会失败，最终返回原始 `-6` 的 Auth 错误。
- **夸克（作为目标）**：上传链路 **完全没有** Cookie 刷新兜底。`upload_file`/`ensure_dir`
  只做本地 `ensure_valid()`，随后 API 401/403 直接成为 Auth 错误；
  夸克的 `refresh_puus` 只被下载路径使用（CDN 403），上传根本不会走到。
- 传输引擎的 `on_transfer_error` 对 Auth 直接判失败、不重试
  （`engine.rs:1478-1484`），所以这条链路上「Cookie 失效」后**没有自动恢复动作**。

### 6.2 这条链路里已确认的具体缺陷

1. **目标端规划阶段吞掉 Cookie 错误**（百度→夸克时夸克是目标）：
   `plan_cross_copy` 对目标目录列表 `dst.list(&dst_dir).await.unwrap_or_default()`
   （`crates/wp-transfer/src/plan.rs:242`）。夸克 Cookie 过期时 `list` 返回 Auth 错误，
   却被当作「目标目录为空」，于是：
   - 规划不报错、不提示重新登录；
   - 所有文件都不会按大小跳过（幂等判定失效）；
   - 任务照常入队，随后在 `cross_copy_once` 的 `dst.ensure_dir` 才失败，
     用户看到的是任务失败而不是明确的「目标账号需重新登录」。
2. **百度身份 Cookie 过期时兜底必然失败**：`refresh_template` 只能补 bdstoken；
   若 BDUSS/STOKEN 失效，`gettemplatevariable` 与 `loginStatus` 都失败，
   源码逻辑返回的原 `-6` 被 `map_errno` 归为 Auth（`lib.rs:209-220`），任务终止。
3. **百度下载 CDN 403 的 Cookie 失效可能不被判为 Auth**：
   百度下载直链后由 `wp_net::download` 请求 CDN；若响应是 403 且响应体为
   `31045 user not exists` 之类（不含 `登录/login/auth` 字样），
   `wp-net` 的 `http_status_error` 会判成 `Server{403}` 而不是 Auth
   （`crates/wp-net/src/client.rs:110-120`）。引擎会按普通错误重试 3 次（默认 `retry=3`），
   带着同一份失效 Cookie 反复失败，最后报「已重试 3 次」，
   看起来就像「兜底重试失败」。只有 `filemetas` API 返回 `-6` 时才会走 Auth。
4. **夸克上传分片对 Auth 错误也会重试**：分片授权接口
   `file/upload/auth` 的错误不区分类型，统一走 `PART_RETRIES` 次退避重试
   （`crates/wp-drive-quark/src/upload.rs:380-415`），Cookie 过期时也是无效重试；
   最终错误仍是 Auth，引擎不会再重试。
5. **重新登录后的恢复链有断点（与方向无关但直接影响本场景）**：
   - 如果用户在期间增删过实例 / 保存过设置触发 `rebuild_drives()`，
     已有任务仍持有旧 `Arc<dyn Drive>`，在新实例上重新登录后旧任务重试仍用旧会话；
   - 如果用户关闭程序重开，`engine.load()` 恢复的任务 `src/dst` 为 `None`
     且 GUI 没有重绑定逻辑，点继续/重试只会报「缺少网盘实例」。
   这两条都会表现为「Cookies 失效后兜底（重新登录/重启恢复）失败」。
6. **Windows 相关**：
   - 夸克上传/列表接口每次响应都会经 `capture_set_cookies` 写 `凭证.json`
     （滚动 `__puus`），百度刷新 bdstoken 也会写 `凭证.json`；
     多任务并发下固定临时文件 + Windows `remove_file` 后再 `rename`
     （`session.rs:620-648`、`paths.rs:135-150`）可能落旧快照或写失败，
     重启/重建实例后读回旧 Cookie。
   - 仓库内旧 Windows 包缺 `登录内核/`，重新登录时无法使用内置浏览器兜底。

### 6.3 按用户可见错误定位（百度→夸克）

| 用户看到/日志出现 | 最可能的落点 |
|---|---|
| 「夸克凭证已过期或无效，请重新扫码/粘贴 Cookie 登录」 | 目标夸克本地 `expires_at` 到期，`ensure_valid` 拦截（`session.rs:128-138,220-230`）；上传无刷新兜底 |
| 「登录已过期或 Cookie 无效（HTTP 401/403）」且任务是夸克上传 | 夸克 API 401/403，`classify_http_error` 判 Auth；引擎终止 |
| 「会话只读或已失效（errno:-6）」/「会话通过 /api/loginStatus 兜底（只读风险）」 | 源百度：`refresh_template` 只能补 bdstoken，身份 Cookie 过期时兜底失败 |
| 百度下载 HTTP 403 / `31045 user not exists` / 「已重试 3 次」 | 百度 CDN 403 未被归为 Auth，反复重试同一失效 Cookie |
| 重新登录后重试仍「需要重新登录」 | 引擎任务持有旧 `Arc`（`rebuild_drives` 后）或新会话未生效 |
| 重启后继续/重试报「缺少网盘实例」 | 恢复任务未绑定 `src/dst`（`engine.rs:859-875`） |
| 日志「gettemplatevariable 刷新失败…回退 /api/loginStatus」随后失败 | 百度身份 Cookie 已过期，bdstoken 兜底无法续期 Cookie |

### 6.4 这条链路最值得先确认的两件事

1. 失败时**具体是百度报 -6 / 403，还是夸克报 401/403 / 本地过期**？可从任务错误文本或
   `数据/日志/运行-*.log` 区分。
2. 用户是否在重新登录前**增删过实例/保存过设置**，或**重启过程序**再重试？
   （用于区分「身份 Cookie 确实过期」与「重新绑定/恢复断点导致兜底失败」。）

---

## 7. 首轮修复记录（2026-12-16，针对百度→夸克场景）

用户无法提供日志，按「百度→夸克跨盘 + Windows」最可能出问题的链路做了防御性修复：

| 修复 | 文件 | 说明 |
|---|---|---|
| 目标端规划不再吞 Cookie 错误 | `crates/wp-transfer/src/plan.rs` | `plan_cross_copy` 只把 `NotFound` 当空目录，`Auth`/网络/服务端错误上抛；GUI 会显示「目标端检查失败：需要登录…」，不再静默入队后失败。新增单测。 |
| 任务重新绑定网盘实例 | `crates/wp-transfer/src/engine.rs`、`lib.rs`、`crates/wp-gui/src/app.rs` | 新增 `TransferEngine::rebind_drives`；启动恢复任务与 `rebuild_drives()` 后都会重新绑定当前实例。重启恢复的 `Queued` 任务首次绑定时自动调度；`Paused/Failed` 保持原状态，继续/重试即可用新会话。新增集成测试。 |
| 凭证并发写入 Windows 安全化 | `crates/wp-core/src/paths.rs`、`crates/wp-drive-quark/src/session.rs` | `atomic_write` 改为进程内互斥 + 唯一隐藏临时文件（pid+序号）+ flush/sync + Windows 删除/替换重试；夸克 `write_private` 统一走它。夸克刷新 Cookie 落盘时持锁重新取最新快照，避免旧快照覆盖新 `__puus`。新增并发写单测。 |
| 夸克本地过期不再硬拦截刷新兜底 | `crates/wp-drive-quark/src/session.rs`、`download.rs` | `ensure_valid` 只校验必需 Cookie 字段齐全，有效期交给服务端判定；本地过期时主动强制刷新一次 `__puus` 再请求。`refresh_puus` 失败返回 false（不再谎报已刷新），403 重试错误区分「刷新失败」与「刷新成功仍被拒」。新增单测。 |
| 夸克上传遇到 Auth 不再空转重试 | `crates/wp-drive-quark/src/upload.rs` | `file/upload/auth` 返回 Auth 时立即上抛，不再用同一失效 Cookie 重试 3 次。 |
| 百度下载 Cookie 失效正确归类 | `crates/wp-drive-baidu/src/download.rs` | CDN 403 `31045 / user not exists` 归类为 Auth 并提示重新登录，不再被引擎当普通错误重试 3 次。新增单测。 |

仍保留的产品限制：
* 百度 `BDUSS/STOKEN`、夸克 `__kps/__uid` 真正过期只能重新登录（协议没有续期接口）；
  现在错误会明确提示，且重新登录后旧任务（含重启恢复/重建实例后的任务）可以继续/重试。
* 旧 Windows 包缺 `登录内核/` 的问题属于打包产物；最新 `.github/workflows/release.yml`
  已包含内核，建议向用户重新分发最新包，并在 Windows 实机验证重新登录链路。
