# 百度非 VIP 在线播放优化（诊断与方案）

> 任务：**task-6**（只读代码 + 日志，仅写本文件；不改源码、不提交、不运行构建/测试）。
> 对象：百度网盘非会员账号下的《速记八荣八耻.mp4》，**548,120,115 字节（522.73 MiB）/ 427.36 s**。
> 证据：日志 `出/无数据手动测试-20261221/日志/运行-20261221.log`（04:45–04:49 段，及 04:49–04:52 后续）；代码为 **2026-12-21 05:32 工作区快照**（含 task-29 未提交改动；审查期间 stream-core / player-ux 在 05:25–05:32 又修了多处，本文 §5 明确区分“审查时发现→已修/残留”；之后若继续改，行号会漂移，请以函数名为准）；历史研究见 `docs/PLAYER_PERF.md`、`docs/排查报告-网盘视频只播演示画面.md`、`出/会员限速研究/RESULTS_优惠券实验.md`。
> **重要口径**：日志由 v1.0.6 旧二进制产生（`出/网盘管理-v1.0.6-win64/网盘管理.exe`，03:54 构建；`git HEAD` 142f624 为 03:55），**不含** task-29 的 `prefetch_all` / `cache_wait` / 自动切本地。因此日志是**根因证据**，不是新方案的验证结果；新方案（root 实现 + stream-core/player-ux 在改）目前只有静态审查与部分 wp-stream 单测/端到端测试，**尚无真实 GUI 端到端日志**。

---

## 0. 结论摘要（TL;DR）

1. **在这条百度非 VIP 直链上，“在线实时流畅播放”物理上不可能。** 内容码率 **10.26 Mbps**（9.78 Mib/s）；日志实测下载 **0.34–0.88 Mbps**（前 1–2 分钟 0.34–0.39，04:48:33 累计均值 0.88），缺口 **12–30 倍**；即使按历史独立实测（官方客户端 0.97–1.31 Mbps、本项目代理 0.86–0.94 Mbps）也差 **7.8–10.6 倍**。原因在百度账号/CDN 侧的非会员限速，不在播放器/解码/代理（下载后离线流畅；历史测试见 §1.2）。
2. **旧 64 MiB 预读窗口只够 52.3 s 内容，却要 10–26 分钟才能填满**（0.34 Mbps→26.3 min，0.6→14.9 min，0.88→10.2 min）；播放消耗速度是回填速度的 12–30 倍，永远追不上。128 MiB 正常窗口也只覆盖 104.6 s。
3. **0.44 s 就 0% 的直接原因**：首字节引导（bootstrap）只先直发 **1 MiB≈0.818 s 内容**；播放器随即起播，约 0.44 s 后 mpv 的 `cache-buffering-state` 见底（`paused-for-cache`）。随后代理还要把**整块 4 MiB 从块头重新下载**（1 MiB 引导数据不进缓存，被重复下载）；0.34–0.6 Mbps 下 4 MiB 要 **56–99 s**，与日志“04:45:56 缓冲 → 04:47:39 才恢复 Playing（0.52 s），间隔 103 s”量级吻合；到 12.8 s（150 s 后）后再未恢复。
4. **“先缓存若干秒再播”也救不了。** 要从头连续播完整片，预付的缓冲须满足 `W ≥ T·(1 − r/C)`（T=427.36 s，C=10.26 Mbps，r=实测带宽）：r=0.34→需 413 s/505 MiB（96.7% 整片）；r=0.88→391 s/478 MiB（91.4%）；r=1.31→373 s/456 MiB（87.2%）。**在这个带宽档位，唯一有意义的是“整片缓存完成后本地播放”**，即 root 的 `cache_wait` 方向。
5. **root 的 `prefetch_all` + 弱网自动 Pause + complete 后切本地 `.data`，方向正确且是当前唯一诚实的可行路径**；但它是“**先整片下载、再播**”，不是“在线流畅”，等待成本 **2–3.6 小时**（0.34→3 h 35 m，0.6→2 h 02 m，0.88→1 h 23 m，1.31→56 min），必须配套：**ETA、明确的“缓存整片”而不是“缓冲”文案、可取消/可续传、缓存保护（pin）、完成后恢复原播放位置、正确的标题**。
   **审查后状态（05:32 快照；stream-core 已回消息确认其修复与测试）**：初稿（05:2x）指出的 B1–B7 及 05:31 新发现的 B13/B14，已由 stream-core / player-ux 在 05:25–05:32 修复或缓解——LRU 仅超限清理 + 最近完成自动 pin + pin/unpin API；close 时 abort 预读并改持 `Weak<Session>`（防“关闭后 100 ms 内仍被判使用中”）；切本地保留 position/原名；“重新登录”误导文案已删；mock 假缓冲回退已限定；播放键拦截；ETA 改为“等待期新增落盘字节/时长”并加 120 s 最近窗口 + `min(近期,累计)` 防块粒度尖峰；切前同步 `ai.gen_target`；`.data` 长度校验。`cargo test -p wp-stream` 由 stream-core 报告全过（lib 34 / e2e 45 / doc 2；我未复跑）。**仍未决**：L3/B15（停滞/磁盘满/fatal 无 watchdog 与可读提示）；L4（`prefetch_all` 全局默认 true 对正常盘的影响）；L5/B16（自动整片缓存无用户确认、缺“转下载/换源”入口）；B17（bootstrap 1 MiB 重复/首块前 4 路预读/弱网并发，stream-core 明确留后续）；`stream_bench` 开关；L8（**尚无真实 GUI 端到端验收**，日志仍是旧二进制）。细节与证据见 §4–§5、§8。
6. **没有合法软件捷径**：百度适配器只有原文件直链（`is_hls:false`），无 HLS/低码率转码 API；网页端“高速加载”属 SVIP 服务端权益；多连接/多 host/多链接/改 UA / 改 `vip` 参数均已实测无收益；会员/加速券是账号权益（券窗口官方客户端 56–63 MB/s），**本项目不绕过、不注入 P2P、不搜盗版**。可选的合法替代只有：换用户自己的更低码率文件/其他网盘/本地同内容、或下载（已有可续传/可校验/内容索引的传输链路）后播放。

**只做三件事的优先级（05:32 更新）**：① 补 L3/B15（停滞/磁盘满/fatal 的 watchdog 与可读提示——2–3.6 h 等待最怕白等）与 L5/B16（首次确认/“转下载”按钮）；② 做 §8 的真实 GUI 弱网端到端验收（LRU/pin 保留、位置续播、`.data` 本地播放、ETA 误差、AI 字幕不被取消），并决定 L4 的 `prefetch_all` 适用范围；③ 收尾 B17（bootstrap 复用/首块前预读/弱网并发，可列后续专项）与 `stream_bench` 开关。B1–B7/B13/B14 已修项以 §5 “已修/残留”清单为准，不再重复投入。

---

## 1. 口径、事实与独立证据

### 1.1 内容与指标定义

| 项 | 数值 | 来源/公式 |
|---|---|---|
| 文件大小 | 548,120,115 B = **522.73 MiB** = 548.12 MB | 日志 `:51`、`:54`；`打开后：522.7 MB` `:55` |
| 时长 | **427.36 s**（7:07） | 日志 `:61` |
| 内容码率 C | **10.26 Mbps**（SI：548.12 MB×8/427.36 s）；按 MiB 计 **9.785 Mib/s** | `size×8/duration/1e6`；与播放器提示 `:109` 的 10.26 一致 |
| 每秒内容量 | 1.2826 MB/s（1.2232 MiB/s） | C/8 |
| 4 MiB 块对应内容 | **3.27 s** | 4×1048576×8/C |
| 64 MiB 对应内容 | **52.3 s**（纯消耗；边下边算 0.34–0.88 Mbps 时约 54–57 s 见底） | 64×1048576×8/C |
| 1 MiB 对应内容 | **0.818 s** | 1048576×8/C |
| 0.44 s 对应内容 | **0.56 MB** | 0.44×C/8 |

**“实测 Mbps”的口径**（重要，避免误读）：日志里的“实测约 X Mbps”来自 `PlayerUi.proxy_diag.bitrate_bps`（`player/mod.rs:1007-1031`），源头是 `Session::stats()`（`crates/wp-stream/src/proxy.rs:713-739`）：

```
bitrate_bps = downloaded_bytes × 8 / elapsed_since_session_start
```

其中 `downloaded_bytes` **只在整块 4 MiB 下载完成时**（`download_chunk` 末尾 `downloaded.fetch_add`）或 bootstrap 发送后累加，**不含在途字节**。所以：
- 它是**会话累计均值**，不是瞬时网速；起播阶段会被 1 MiB bootstrap 和整块完成节奏“台阶式”拉高（日志 0.34→0.39→0.88→0.81 即此）。
- 它是低估/平滑后的下界；真实线路速率可能略高，但被 04:48:33 的 0.88 Mbps（累计约 18–19 MB，恰为 bootstrap 1 MB + 4 个块）与独立历史测速交叉验证，量级可靠。
- 04:49:31 的 `0.00 Mbps` 是**新会话刚建立、尚无完成字节**，不是链路真的为 0（04:49:21 才重取链）。
- `0.34`（04:46:06，25 s）→ 25 s×0.34/8 ≈ **1.06 MB**：正好只有 1 MiB bootstrap，说明此时**第一个 4 MiB 块还没完成**——这是“整块粒度 + 0.34 Mbps”的直接证据。

**“缓冲 X%”的口径**：日志里的 `缓冲 0%/100%/20%` 是 mpv 属性 **`cache-buffering-state`**（`crates/wp-media-mpv/src/engine.rs:954-957` 取值并 emit `PlayerEvent::Buffering`，`player/mod.rs:2535` 打日志），**不是** UI 状态行里那个 `buffered_percent`。它反映 mpv 自身缓存填充状态：起播瞬间可为 100%，一旦 underrun（`paused-for-cache`）就掉到 0%，随块到达又跳 100%/20% 等（日志 04:48:23 可见 `100%→0%→20%→Playing`）。因此“0.44 s 就 0%”**不是显示 bug**，是 mpv 缓存真被抽干；而“开场 100%”也不代表有 522 MB 数据，预热启动期它的含义是“当前缓存判满/可起播”。

### 1.2 历史独立证据（非本日志）

| 证据 | 结论 | 出处 |
|---|---|---|
| 官方客户端下载同账号视频 | 非券时 121–153 KB/s（**0.97–1.23 Mbps**，峰值 1.36）；券窗口 56–63 MB/s，结束即回 ~1 Mbps | `docs/排查报告-网盘视频只播演示画面.md:581-590`；`出/会员限速研究/RESULTS_优惠券实验.md:18, 35, 56-58, 85-90` |
| 券实验直链 | 券后 1 连接 0.91–0.97 Mbps、4 连接 1.06–1.31 Mbps；券窗口内 1/4/8/16 路 5.36/108/162/206 Mbps（但大文件券时 HTTP 直链不一定跟涨） | `出/会员限速研究/RESULTS_优惠券实验.md:18, 37-48, 59-61, 73-74, 85-90` |
| 多连接收益 | 1 路与 4 路同档（~1 Mbps）；IDM 8 线程 50.8–54.5 KB/s；BitComet 16 线程 ~118 KB/s、200 线程反降至 ~47 KB/s；均不优于代理 0.86–0.94 Mbps | `docs/排查报告-网盘视频只播演示画面.md:490-504, 513-525` |
| 多 host/多链接/换 UA | 6 次取链得 bd-cm20/bd-cm23/bdbl-cm00 等，各取 2 MB：3 路 206（320–384 KB/16 s）、3 路错误，聚合仅 ~0.03 MB/s；改 UA/vip 参数无加速（`is_vip=0/1` host 相同） | 同上 `:553-560` |
| 百度直链 0.3–0.6 Mbps（1 MB 27.6 s、4 MB 101.7 s） | 与本次 0.34–0.6 同一档；非本地网络问题（本机镜像 80–130 Mbps） | `docs/PLAYER_PERF.md:50-60`；`排查报告:354-356` |
| 无低码率/HLS | `wp-drive-baidu` 仅原文件 dlink，`is_hls:false`；网页主包未见转码/P2P 加速；“高速加载”是 SVIP 埋点/权益 | `crates/wp-drive-baidu/src/download.rs:103-156`；`排查报告:539-560` |

结论：**0.34–0.88 Mbps 不是异常孤儿样本，而是该账号非会员的常态档位**（历史区间 0.86–1.31 Mbps）；本次更慢（0.34–0.6 为主），可能受时段/CDN 负载/多次重连影响，但数量级不变。

---

## 2. 日志时间线（04:45:41–04:51:55，旧二进制）

| 时间 | 距打开 | 事件（日志行） | 解读 |
|---|---:|---|---|
| 04:45:41 | 0 s | 取直链 548,120,115 B（`:51-52`）；代理 49781、token 037e…（`:53-55`）；`已打开`、Opening/Idle/Opening（`:56-59`） | 开始冷启动；mpv GET 到达 → bootstrap |
| 04:45:56 | **15 s** | `观测到弱网（首字节带宽 0.6Mbps < 20.0Mbps），预读窗口降级为 64MB`（`:60`）；`媒体已打开：427.36s`（`:61`）；Playing/Seeking/缓冲 100%×3/首帧/Playing（`:62-68`） | **1 MiB bootstrap 用了约 14 s**；首帧、时长、内容码率此时才可得 |
| 04:45:56 | 15 s | `状态：Buffering（position=0.44s）`（`:69`）；随后 `缓冲 0%` 每 ~0.25 s 一条 | 起播 0.44 s 后 mpv 缓存见底；`paused-for-cache` |
| 04:46:06 | 25 s | `网盘带宽不足提示出现：实测约 0.34 Mbps，视频码率约 10.26 Mbps`（`:109`） | 10 s 无进展触发 `timeout_hold`；**也是新 `check_proxy_cache_wait` 的触发点** |
| 04:47:25 | 104 s | `代理连接结束 … os error 10053`（`:430`） | 首个 GET 连接被本机中止（原因未记；mpv 可能重开 Range） |
| 04:47:39 | **118 s** | `Playing（position=0.52s）`（`:489`） | 第一次恢复：距 Buffering 开始 **103 s**；≈ 4 MiB@0.34–0.4 Mbps（99–118 s） |
| 04:47:40 | 119 s | `Buffering（position=1.64s）`（`:497`） | 又耗尽（约 1.1 s 内容） |
| 04:48:15 | 154 s | `Playing（position=1.72s）`（`:659`） | 35 s 后恢复，只前进 0.08 s 即再卡 |
| 04:48:23 | 162 s | `Buffering（position=9.76s）`（`:695`）→ `Playing（9.84s）`（`:699`）→ `Buffering（12.80s）`（`:714`，04:48:26） | 短暂“放 8 s”；随后 12.80 s 处彻底停下 |
| 04:48:33 | 172 s | `实测约 0.88 Mbps`（`:743`） | 累计 ~18.9 MB≈bootstrap 1 MB+4 块；对应播放位置 12.8 s（内容 ~16.4 MB） |
| 04:48:48 | 187 s | `Idle→Opening（12.80s）`、`实测 0.81 Mbps`（`:803-806`） | 播放器重置/重试态 |
| 04:49:19 | 218 s | `seek 0.000 absolute+exact 失败（-12）`（`:807`）→ 自动重取链续播（`:808-810`） | 可恢复错误触发一次自动重取链 |
| 04:49:21 | 220 s | 新 token 638a…（`:813-822`），`首帧就绪，seek 到 12.8s`（`:823`），Playing（`:824` 附近） | 续播 12.8 s；新会话 |
| 04:49:31 | 230 s | `实测约 0.00 Mbps`（`:869`） | 新会话尚无完成字节；仍触发“打开慢”提示 |
| 04:49:51 | 250 s | `代理连接结束 10053`（`:949`）→ `Paused（position=12.80s）`（`:950`） | 之后不再前进；连接中止 |
| 04:49:53 / 04:50:25 / 04:50:56 | — | `链接热换成功` 第 1/2/3 次（`:958-960`，`:??`）；host bdbl-cm00→bddwd-cm00 | **约每 31–32 s 一次**；预读请求超时/失败后换链；换了 host 也没提速 |
| 04:51:55 | — | 打开另一个视频 → `关闭流会话 638a…`（`:1457-1466`） | 548 MB 视频的“在线播放”实验结束：**总耗时约 4 分钟，只到 12.8 s（3.0%），从未流畅**；此时 `.data` 缓存未保留下（内容目录最终只剩 2 个较小的测试视频缓存） |

> 备注：04:47:25/04:49:51 的 10053 是本地 socket 被中止，日志没有记录谁先关；不应据此断言 mpv 行为。重点是：**在这 4 分钟里，平均有效吞吐始终在 0.34–0.88 Mbps**，与码率差一个数量级以上。日志中 04:45–04:52 后可读的缓存目录 `出/无数据手动测试-20261221/播放器/缓存/stream/` 只剩 `57717015` 与 `81688526` 两个小视频的 `.data`，**没有 548 MB 的 `.data`**——与“开别的文件/超限即清 dead 缓存”的 B1 现象一致（见 §5）。

---

## 3. 定量根因

### 3.1 带宽—码率缺口与整片等待成本

| 实测 r (Mbps) | 缺口 C/r | 整片 522.73 MiB 下载时间 | 64 MiB 填满时间 | 64 MiB 能播 | 说明 |
|---:|---:|---:|---:|---:|---|
| 0.34 | **30.2×** | 12,897 s = **3 h 35 m** | 1,579 s = 26.3 min | 52.3 s | 04:46:06 的实测；主档 |
| 0.39 | 26.3× | 11,243 s = **3 h 07 m** | 1,377 s = 22.9 min | 52.3 s | 04:47:50 的实测 |
| 0.50 | 20.5× | 8,770 s = **2 h 26 m** | 1,074 s = 17.9 min | 52.3 s | 中间参考 |
| 0.60 | 17.1× | 7,308 s = **2 h 02 m** | 895 s = 14.9 min | 52.3 s | 首字节 0.6；任务背景“0.34–0.6”上沿 |
| 0.81 | 12.7× | 5,414 s = **1 h 30 m** | 663 s = 11.1 min | 52.3 s | 04:48:48 的实测 |
| 0.88 | 11.7× | 4,983 s = **1 h 23 m** | 610 s = 10.2 min | 52.3 s | 04:48:33 的实测（累计均值） |
| 1.00 | 10.3× | 4,385 s = 1 h 13 m | 537 s = 9.0 min | 52.3 s | 历史常见档 |
| 1.31 | 7.8× | 3,347 s = **56 min** | 410 s = 6.8 min | 52.3 s | 历史最好（4 连接） |
| 10.26 | 1.0× | 427 s = 7.1 min | 52 s | 52.3 s | 刚好实时（无余量） |
| 11.8 | 0.87× | 372 s | 45 s | 52.3 s | 代码侧“稳定播放约需 ≥1.15× 码率” |

- 稳定阈值：代理流提示用 **1.15×C≈11.8 Mbps**（`player/mod.rs:1012, 4164`），HLS 用 1.5×；这还没计波动/重连/seek。
- 券窗口 56–63 MB/s 时整片仅 **8.7–9.8 s**——但那是官方客户端的短时权益，非用户当前状态，且本项目不绕过（§7）。
- 当前 `cache_wait` 触发后已下载约 1–2 MB，剩余仍≈522 MB，所以上表“整片下载时间”就是用户的真实等待下限（+触发前 25 s + 本地切换/首帧几秒）。

### 3.2 为什么 0.44 s 就 0%——四步链条

1. **bootstrap 1 MiB 只够 0.818 s 内容**（§1.1）。04:45:41→04:45:56 的 14 s 就是在下载这 1 MiB（`bootstrap_stream`，`proxy.rs:916-950`）；`bootstrap_mbps` 实测 0.6 Mbps 与其吻合。
2. **首帧/Playing 后立即起播**：04:45:56 `首帧已渲染`、`Playing(0.00s)`，同一秒进入 `Buffering(0.44s)`。mpv 需要的前置解码/探测也吃掉了这 1 MiB 里的部分数据，0.44 s 后 `cache-buffering-state` 到 0 → `paused-for-cache`（`compute_state` 把它映成 `Buffering`，`engine.rs:1159-1161`）→ 日志 `缓冲 0%`。**0.44 s×1.283 MB/s≈0.56 MB 的消耗 + 探测开销 ≈ 1 MiB，量级完全对上**。
3. **1 MiB 不进缓存，随后整 4 MiB 重下**：`bootstrap_stream` 直接 `fetch_range_bytes` 后写 socket（`proxy.rs:916-950`，不计入 cache）；`stream_range` 从 `pos=start+sent` 继续，但 `ensure_chunk(idx)` 要求整块 4 MiB（`cache.rs:218-241`、`proxy.rs:971-1002`）→ 从块头再下一次。于是首块实际下载 **1 MiB（bootstrap）+4 MiB（整块）=5 MiB**，多花约 1 MiB（0.5 Mbps 下 ~16 s；0.34 下 ~24 s）。
4. **下一块要 56–99 s**：4 MiB@0.34=98.7 s、@0.6=55.9 s、@0.88=38.1 s。日志 04:45:56 卡住→04:47:39 恢复 = **103 s**；04:46:06 的累计字节（1.06 MB）只有 bootstrap，证明块 0 尚未完成。之后每次“4 MiB 到货≈3.27 s 内容”，在 0.34–0.88 Mbps 下必然演成“播几秒、卡几十秒到一分多钟”（日志 0.52→1.64→1.72→9.76→9.84→12.80 的锯齿）。

**排除“解码/播放器问题”**：首帧已渲染、能播放到 12.8 s；同样的文件下载后本地播放流畅（用户实测）；历史同账号 BitComet/IDM/官方客户端和本项目代理都停在 0.86–1.31 Mbps 档；host 热换无改善。瓶颈在链路，不在 mpv/解码/本地代理。

**顺带解释“为什么开场显示 100%”**：`cache-buffering-state` 由 mpv 按自身阈值计算，启动期把“刚够起播”判为满；随后消耗到 underrun 判为 0。04:48:23 的 `100%→0%→20%→Playing` 也是同一属性随块到达波动。它不是“已经缓冲了整部视频”。

### 3.3 旧 64 MiB 预读能撑多少 / 为什么填不满

- **能撑**：64 MiB=67,108,864 B=536.87 Mb；按 10.26 Mbps 纯消耗 **52.3 s**；边下边算（0.34–0.88 Mbps 回填）约 **54–57 s** 见底。只占整片 **12.2%**；整片要 8 个这样的窗口。
- **填满要多久**：0.34→1579 s（26.3 min）、0.6→895 s（14.9 min）、0.88→610 s（10.2 min）。**填满时间 / 可播时长 ≈ 17–30 倍**；也就是说，你等 10–26 分钟换来 52 s，然后立刻再次耗尽。
- **旧预读（prefetch_all=false）** 只维护 `effective_readahead` 窗口（app 配置 `weak_readahead_bytes=64 MiB`，`app.rs:934-941`；默认 readahead 128 MiB），从当前 `position` 起并行 4 路预取 `chunk_bytes=4 MiB`。带宽不变时它只是“把同样的慢速下载提前”，无法改变 `r<C` 的净消耗；窗口越大，等待越久。
- **新 `prefetch_all=true`** 不再受窗口上限（`lib.rs:83-96`；`proxy.rs:1295-1342`），会一直补到 `is_complete`。它不提高速度，只是允许最终等到整片。

### 3.4 “先缓存若干秒/整片再播”的数学门槛

设内容 T=427.36 s、码率 C=10.26 Mbps、链路 r，开始播放前先缓存 W 秒的内容；要**从头连续播完**，需：

```
W·r + T·r ≥ T·C   ⇒   W ≥ T·(1 − r/C)
```

| 实测 r (Mbps) | 起播前至少需缓存 W（秒） | 折合字节 | 占整片 |
|---:|---:|---:|---:|
| 0.34 | 413.2 s | **505.4 MiB** | 96.7% |
| 0.39 | 411.1 s | 502.9 MiB | 96.2% |
| 0.50 | 406.5 s | 497.3 MiB | 95.1% |
| 0.60 | 402.4 s | 492.2 MiB | 94.2% |
| 0.81 | 393.6 s | 481.5 MiB | 92.1% |
| 0.88 | 390.7 s | 477.9 MiB | 91.4% |
| 1.00 | 385.7 s | 471.8 MiB | 90.3% |
| 1.31 | 372.8 s | 456.0 MiB | 87.2% |
| 8.00 | 94.0 s | 115.0 MiB | 22.0% |
| 9.00 | 53.0 s | 64.8 MiB | 12.4% |
| 10.00 | 11.0 s | 13.5 MiB | 2.6% |
| ≥10.26 | 0 s | 0 | 0% |

**结论**：
- 在本链路档位（r≤1.31 Mbps），任何“先缓冲 10 s/30 s/1 分钟再播”的门槛都远小于所需（W 要 6–7 分钟以上才刚够，且是按“整片不中断”算；实际还要加抖动/重连余量）——**没有实用价值**。只有缓存到 **≥87–97% 整片**（即近似整片）才能从头到尾不卡；root 的“完整后本地播放”就是从这条公式导出的合理策略。
- 只有 r 接近 C（≥8–10 Mbps）时，30–95 s 的“首缓冲门槛”才有意义；对这类“轻度不足”场景，现有 mpv 预读 + `readahead` 窗口已能吸收，不需要强制整片。
- 因此**不需要新增“启动前码率准入/首缓冲门槛”作为阻塞**：在 r<0.55C 时直接走整片缓存；在 0.55C–1.15C 的轻度缺口，可让用户选“缓存整片/继续在线/换源”，但别用一个必卡的首缓冲阈值骗人。

**“启动前准入”是否可行**：内容码率需要时长；时长只有在 mpv 打开媒体（bootstrap+解析）后才知道（本日志 15 s 才 `Opened 427.36s`）。远端黑盒文件提前拿时长只能额外探测（ffprobe/moov 解析），在 0.5 Mbps 下探测本身就要数秒到数十秒，不划算。所以当前的“打开后、时长已知即判定”是合理的；可优化的是**判定时延**（现在要等 `timeout_hold` 10 s）。

### 3.5 “不开会员/不绕过”的诚实结论

- 要让这条 0.34–0.88 Mbps 的链路实时播 10.26 Mbps 内容，唯一物理条件是带宽 ≥C（建议 ≥1.15C=11.8 Mbps）；软件层面的缓存/预读/并发/分块只能改变等待方式，不能创造带宽。
- 不需要会员/不绕过的诚实产品结论：**“在线流畅”做不到；“先完整缓存/下载，再本地流畅播放”可以做到**，代价是 2–3.6 小时等待（并需保持程序运行/可续传）。另外合法可选：换用户自己的低码率文件、换用户自己的更快网盘/本地副本（§6.2）。
- 任何“重新登录/换 UA/换 host/多连接/改 vip 参数/P2P 注入”都不改变这个结论（§1.2、§7）。会员/加速券是账号权益，用户可自行选择，但不应由软件伪装/绕过。

---

## 4. root 方案评估（`prefetch_all` + `cache_wait` + 自动切本地）

### 4.1 当前实现做了什么（05:32 工作区；含审查期间修复）

- **`StreamConfig.prefetch_all` 默认 `true`**（`lib.rs:86-96, 127`）：预读不再受 `readahead_bytes` 窗口限制，从 `position` 起环形覆盖所有缺失块直到 `cache.is_complete()`（`proxy.rs:1323-1435`）；`Failed` 块指数退避重试（200 ms→3 s，`:1388-1441`）；`PriorityGuard` 在请求结束（含出错/断开）时清除自己设置的优先块；`PRIORITY_HOLD_MS` 现为 **180 s**（`:53, 1365-1367`：正常等待中该块 Loading 不会重复下；超时后允许预读兜底，避免永久跳过）；`ensure_chunk` 已把“读状态+抢占 Loading”放同一把锁（`cache.rs:166-236` + 新测试）。
- **缓存生命周期（05:28 修复 B1）**：`CacheManager::enforce_limit` 仅在 `total > max_bytes` 时清理（`cache.rs:408-453`）；`close()` 对 `is_complete()` 会话调用 `pin_latest_completed()` 自动固定“最近完成的整片缓存”（`proxy.rs:306-326`、`cache.rs:530-542`）；另有 `pin_path/unpin_path/is_pinned/pinned_paths`（`cache.rs:458-523`；`StreamProxy` 暴露 `pin_cache/unpin_cache/is_cache_pinned`）。这意味着：≤20 GiB 时缓存**不再因“开别的文件”被清**；完成→切本地后 `.data` 受自动 pin 保护；超过上限时只淘汰无人持有且未固定的旧缓存。
- **触发**（`player/mod.rs:2844-2891` 当前行号；以函数为准）：`!is_hls && size>0 && duration>1`；`cache_wait_due(content, measured, has_downloaded, proxy_bandwidth_hint)`（`:162-174`）：必须同时 `proxy_bandwidth_hint`、曾下载到字节、`measured < content×0.55`。`measured` 由 `effective_rate_bps(avg, recent)=min(近期,累计)` 给出（`:176-187`）：近期为**最近 120 s 窗口**（`recent_download_bps`，`:212-230`；`update_recent_rate_sample` `:1222-1249`；跨度不足 10 s 回退累计均值），防止整 4 MiB 块完成瞬间的尖峰高估。`proxy_bandwidth_hint` 仍由 `update_hls_bandwidth_hint`（`:1118-1176`）判定：`measured<1.15C` 且（连续部分缓冲 ≥8 s 或 ≥10 s 无进展且仍 Opening/Seeking/Buffering），或 measured=0 且超时。满足即 `cache_wait=true`、记总量/当前 position/起始字节与时刻、`send(Pause)`、日志写明实测/码率/阈值/当前进度（`:2875-2890`）。
- **暂停**：`PlayerCommand::Pause` → mpv `pause=true`（`engine.rs:748-753`）；mpv 的 demuxer 仍可按自身 `demuxer-max-bytes=200 MiB` 预读，但不再消费播放位置。`cache_wait` 期间 `PlayerAction::TogglePlay` 被拦截为 toast（`:2906-2922`）；**seek 仍允许**（tooltip 明说“可继续拖动进度选续播点”，`:4472`），`seek_absolute` 的 `seek_gen++`/暂停预读 400/800 ms 不变。
- **进度/ETA**（`:1178-1215, 1255-1290, 2898-2902`）：`cache_wait_buffered_bytes(total, chunk, ready_chunks)` 按 Ready 块数×块大小（上限 total）；ETA=`剩余字节×8 / cache_wait_avg_bps`——**进入 cache_wait 后新增的落盘字节 / 等待时长**（`<10 s` 或尚无新块落盘时返回 None，不显示 ETA）；文案 `⚠ 在线带宽远低于码率（实测约 X / 视频约 Y Mbps）：已暂停在线播放，后台整片缓存 A/B MB（P%），预计还需 H 小时 M 分；完成后自动从当前进度切本地播放（点「停止」可取消）`，cache_wait 时“实测”也改用等待期均速。暂停后仍会请求重绘（`:1401` 附近，配合 `app.rs:3252-3254` 兜底）。
- **完成/切换**（`:2903-2958`）：要求全部块 Ready **且** `.data` 长度==total（`:2906-2919`，否则仅 warn 不切）；保存 `resume_at=position`、`was_fullscreen`、原 `source_label`；label=`原名 · 本地缓存`；**若 `ai.gen_deferred` 先同步 `ai.gen_target=label`**（`:2945-2949`，防 AI 排队被 cancel）；`cache_wait=false` → `close_stream_session()`（`cache.rs` 自动 pin；`close` 同时 abort 预读循环并 `seek_gen+1`）→ `remote_target=None` → `open_player(MediaSource::Local(data_path), label)`；成功后 `pending_seek=Some(resume_at)`（>0.5 s 时）并在首帧消费（搜 `pending_seek.take()`），恢复全屏；出错则清 `pending_seek`。
- **Stop**（`:2924-2930`）：`Stop` + `stop_clear()` + `close_stream_session()` + 清 `remote_target`/`remote_retried`；`stop_clear` 清 `cache_wait`（`:872-911` 附近）。已缓存块保留（受“仅超限清理 + 最近完成 pin”保护；重开同文件可续传）。
- **UI/文案**：`proxy_bandwidth_text` 的 `cache_wait` 分支（`:1222-1234`）含实测/码率/进度/ETA；`show_status_line` hover（`:4440-4492`）已改为整片缓存说明+ETA+“与重新登录无关”，不再建议“重新登录/换会员”；非 cache_wait 的 tooltip 也改为“非会员账号/CDN 限速；重新登录不保证解除；可选缓存整片/下载/换源”。`buffered_percent` 的 Mock 回退已按 `self.backend == EngineBackend::Mock` 限定（`:1335, 1559-1575`），真实引擎无 ahead 时返回 0。
- `app.rs:3038` 每帧在 `player.tick` 之后调 `check_proxy_cache_wait()`；`proxy_diag` 在本函数之后才刷新（一帧滞后，对 120 s/10 s 窗口判定可忽略）。

### 4.2 评价：方向正确，但定位必须诚实

**做对的事**
1. 承认物理不可能，不再让用户盯着 0% 空等；把有限带宽从“无意义的边下边播”转为“整片缓存”，完成后本地播放——这正是 §3.4 推出的唯一可行路线。
2. `prefetch_all` 是 `cache_wait` 的必要条件：旧窗口最多 64 MiB，`is_complete` 永远不会真，自动切换不可能发生。
3. 未碰会员/券/限速绕过逻辑，纯本地缓存与播放，合法合规。
4. 审查期间 stream-core 已修掉三个会直接破坏 `prefetch_all` 目标的隐患：**失败块永久跳过**、**priority 残留永久跳过**、**并发抢占重复计数**；并补了 e2e（`tests/e2e.rs:1612+`：tiny readahead 全缓存、readahead=0 显式关闭、失败重试、seek 后补位置之前块、仅 bootstrap 范围也能完成、持续失败退避、关闭后不再 spawn 等）。文档按“已修复”状态评估，不再作为未决 bug。

**必须说清的限制 / 未决问题**

| # | 问题 | 影响 | 建议 |
|---|---|---|---|
| L1 | **本质是“先整片下载再播”，不是在线流畅**：等待 2–3.6 h（§3.1），时间与“下载整片”基本相同，只省了手动操作 | 用户可能以为“自动优化=马上能看”；实际要挂着几小时 | 触发时用弹窗/主提示明确“此链路仅 0.3–0.9 Mbps，在线必卡；将改为整片缓存，预计还需 X 小时 Y 分”；给“缓存整片 / 改下载 / 换源 / 取消”选择；`cache_wait` 从“自动”改为“自动检测+首次确认（可记住）”更稳妥 |
| L2 | ~~ETA/最近速率口径不稳（B13）~~ **已修（05:32）**：ETA 改用“进入 cache_wait 后新增落盘字节/等待时长”（`cache_wait_avg_bps`），最近窗口扩到 120 s、最小跨度 10 s，判定速率取 `min(近期, 累计)`（`effective_rate_bps`）防块粒度尖峰；新增 4 MiB 阶跃节奏单测 | 旧问题（8 s 窗口 → 0/4–16 Mbps 交替、ETA 缺失/4–16 分钟）已消除；进入等待 <10 s 或首个新块未落盘时 ETA=None（不显示，合理）；长时间无进展/磁盘满仍见 B15 | 真机验 ETA 误差（0.5 Mbps 档 ±30% 内、不出现分钟级低估）；可再显示“约/范围”；失败/停滞提示归 B15 |
| L3 | **无“失败/停滞”可见性**：`fatal`（连续 2 块权限 4xx）会停预读；`ChunkState::Failed` 虽会退避重试，但若是磁盘满/无权限写失败，会无限重试；进度可能永久停在 99% | 用户白等数小时，或缓存失败后无指引 | 检测“N 分钟进度/下载字节不增长”→ 显示“缓存停滞：原因/重试/取消”；检查可用磁盘（≥ 文件大小+余量）；把 `write_chunk` 错误/ENOSPC 作为可读错误上报；`fatal` 时复用现有“重试取链”按钮（会话关闭重开可续传已缓存块） |
| L4 | **`prefetch_all` 全局默认 `true`**（所有盘、所有播放）：夸克/光鸭/迅雷正常看片时也会无上限预取整片 | 正常盘的带宽/缓存占用、20 GiB LRU 被整片缓存挤出；用户只想看 1 分钟却下 2.9 GB；与下载/其他任务抢速 | 至少做成设置项/按盘策略；或“正常播放仅缓存到窗口，弱网/`cache_wait` 才启用全文件”；若按用户要求保持默认 true，需在设置/提示说明“播放即后台缓存整片”并给关闭项 |
| L5 | **自动 Pause + 整片缓存未经确认**：25 s 后自动开始下载 522 MB–数 GB | 流量/电量/磁盘/其他网络任务受影响；用户可能只想试看 | 首次确认弹窗或 10 s 撤销窗；至少 toast+明确“已开始缓存整片（可停止）” |
| L6 | **触发时延约 25 s**：`bootstrap` 15 s + `timeout_hold` 10 s；`severe` 判定本可在时长已知（首帧）时立即下结论 | 多等 ~10 s；对小文件/轻度场景不必要 | 当 `measured<0.55C` 且 `weak_network` 且状态为 Opening/Seeking/Buffering 时可立即触发（保留 `buffered_hold` 的轻度路径）；避免对非百度短暂慢启动误判（可用 `weak_network` + 连续 2 帧 + 已下载 ≥1 块才触发） |
| L7 | **阈值/口径**：`cache_wait_due` 用 `min(最近 120 s 速率, 会话累计均值)`（跨度不足 10 s 回退累计均值）；`severe=0.55C`，`hint=1.15C`；仍需 hint（10 s 无进展）；`has_downloaded`（全 0 且无累计下载不算） | 阈值合理（0.34–1.31 vs 10.26 全满足）；块粒度尖峰已由 120 s 窗口 + 取 min + 等待期均速 ETA 压制；窗口内 0 会被取 0 → 由 `timeout + measured==0` 兜底 hint（首触发 25 s 时首个块未完成，正是此路径） | 保留 0.55C/1.15C；真机确认 hint 不闪断/不延迟触发；对 0.55C–1.15C 只显示提示 + “缓存整片”按钮；更精确可加 wire 字节（§6.2.5） |
| L8 | **无 GUI 端到端验证**：日志是旧二进制；root 改动未附实跑；我只读未跑 | 自动切换/本地 `.data` 播放/位置/标签等均未真实验证 | 按 §8 做一轮弱网模拟 + GUI 录屏/日志验收；至少 `cargo test -p wp-stream` 与 `cargo check -p wp-gui`（由有写权限的 owner 做） |
| L9 | **`stream_bench` 未跟 `prefetch_all`**：examples 全部 `..Default::default()`→`prefetch_all=true`，`--mode prefetch/matrix/seek/weak` 的旧“窗口填满/冷 seek”口径不再可比；且未暴露开关 | 验收数据不可与 `PLAYER_PERF.md` 直接比；弱网下会一直下整片 | 给 `stream_bench` 加 `--prefetch-all/--no-prefetch-all`（默认按要测的语义显式设）；README 注明新旧口径 |
| L10 | ~~B14：切本地改 label 导致 AI 排队目标失配~~ **已修（05:32）**：`check_proxy_cache_wait` 在 `open_player` 前若 `ai.gen_deferred` 则 `ai.gen_target = 新 label`（`:2945-2949`） | 已消除取消风险；注意若 `gen_running && !gen_deferred`（正在生成且不在排队）仍按原逻辑 cancel（重链/切媒体语义，未变） | 补 GUI 单测覆盖 `gen_deferred` 场景；真机可抽测一次排队字幕；见 §5 B14 |

### 4.3 `cache_wait` 状态机审查（正常/边界路径）

| 场景 | 现状（05:32） | 结论/风险 |
|---|---|---|
| 触发 | `cache_wait_due`: `proxy_bandwidth_hint && has_downloaded && measured<0.55C && !cache_wait` → Pause；`measured=min(最近 120 s, 累计)`（跨度不足 10 s 回退累计） | 本日志数值必然触发（阈值 5.64；实测 0.34–0.88 或近期窗口 0）；首次约 25 s；hint 依赖 10 s 无进展 |
| 暂停后 hint 变化 | Pause 后 mpv 往往仍是 `paused-for-cache`(Buffering) 后转 Paused；`proxy_bandwidth_hint` 可能变 false，但 `cache_wait` 保持 true；UI 凭 `cache_wait`（或带宽提示）进入 | 正常，不丢横幅；但 8 s 窗口尖峰让 hint 可能闪断（B13） |
| 进度/ETA | `cache_wait_buffered_bytes`（Ready 块×chunk，≤total）；ETA=`剩余×8/cache_wait_avg_bps`（等待期新增落盘/时长；<10 s 或无新块→None），`format_wait_duration`；200 ms 级重绘在 `cache_wait` 时开启（`:1401` 附近） | 进度正确；ETA 已按 B13 修复（随等待期均速收敛；早期首批并行块可能略乐观，宜“约”）；停滞时无 watchdog（B15） |
| 完成/切换 | 全 Ready **且** `.data` 长度==total → 保存 `resume_at`/全屏/原 label → `cache_wait=false`、`close_stream_session()`（自动 pin）、`remote_target=None` → `open_player(Local, "原名 · 本地缓存")` → `pending_seek=resume_at`（>0.5 s） | 位置/标签已修（B2/B3）；`remote_target=None` 后本地播放报错无法“重试取链”（可接受）；**AI 排队目标失配 B14**；`.data` 可播待真机验收 |
| 反复触发 | `open_source_with`/`stop_clear` 清 `cache_wait`；`open_player` 重置 network；重开同一完整缓存 → 服务命中、不触发；部分缓存重开 → 可再次触发（正确，从已有进度继续） | 未见“同一会话反复触发”；meta 持久化 + 仅超限清理使复用成立 |
| Stop | 清 `cache_wait`/token/remote_target，停预读；已缓存块与 meta 保留（受自动 pin / 20 GiB 上限保护） | 正确；但**等于取消整片缓存**；重开同文件可续（若未被超限淘汰）；tooltip 已说明 |
| 播/空格 | 已拦截：`cache_wait` 时不再发 TogglePause，改为 toast“正在后台整片缓存（P%）…”（`:2906-2922`） | 语义一致；不会与预读抢带宽 |
| seek | 仍允许（tooltip：“缓存期间可继续拖动进度选续播点”）；`seek_absolute` 置 `position=target`、清 hints 但不清 `cache_wait`；`note_request`→`seek_gen++`、暂停预读 400/800 ms；自动切换用当前 `position` 续播 | 功能成立；代价：取消在途预读块（退避重试）、目标块可能经 player 路径重复下、环起点移到目标块；弱网下建议提示“seek 会略拖慢缓存”或限制跳转粒度；无逻辑死锁 |
| 链接过期/401/403 | `fetch_range_bytes` 最多换链 3 次；权限类连续 2 块 ⇒ `fatal` 停预读；旧日志暂停期约每 31 s 热换一次（3 次），host 变化无效 | 长时缓存可撑过链接过期；`fatal` 时需用户点“重试”（重开可续传）；**无自动 watchdog/提示**（L3） |
| 关闭/退出 | `close_stream_session`→session closed→prefetch_loop 退出；在途任务最多 ~40 s 后结束并可能写盘 | 关闭后不会再 spawn；已写块+meta 保留；`close()` 若 is_complete 自动 pin 最近完成 |
| 磁盘满/写失败 | `write_chunk` 错→`Failed`→prefetch 退避重试（无上限）；无 UI 错误；`.data` 可能一堆零洞 | 需可读错误/重试/取消，见 §5.2 B15 |
| 文件已完整缓存后重开 | `load_or_create` 据 meta 恢复全部 Ready；`prefetch_loop` 立即返回；bootstrap 因首块 Ready 跳过；代理从磁盘秒读 → 流畅，不触发 `cache_wait`；≤20 GiB 时缓存不再被清；最近完成自动 pin | 设计成立；仍走代理（非直接本地打开，但磁盘读够快）；`>20 GiB` 时旧的非 pin 完整缓存会被 LRU 淘汰（合理） |
| 自动切本地后的 `.data` | `set_len(size)` 预分配，全 Ready 后无空洞；大小==total 校验；mpv `loadfile <path> replace`（`props.rs:248-266`）按内容探测，MP4 一般不依赖扩展名；显示名“原名 · 本地缓存” | 理论上可播；**需真机验收**（`.data` 扩展名、MP4/MKV 探测、音轨/字幕、seek、位置续播、AI 目标）；B14 |

---

## 5. 审查发现（05:2x 初稿 → 05:32 最新状态；行号 + 建议）

> 审查方式：只读静态代码 + 旧日志；**未运行 build/test/GUI**（详见 §8、§10）。正文数值/逻辑以 2026-12-21 05:32 工作区快照为准；player-ux 于 05:39 收尾 task-5（mod.rs 末次编辑，逻辑与 §5.1 一致、行号再有 ~+7 漂移；部分 05:2x 行号累计可能 +40–60），**请以函数名/搜索为准**（如 `check_proxy_cache_wait`、`cache_wait_avg_bps`、`effective_rate_bps`、`PriorityGuard`、`pin_latest_completed`）。
> 我（baidu-stream）在 05:1x–05:2x 初稿中列出的 B1–B7 及 3 个 stream 侧 P0，多数已由 **stream-core / player-ux 在 05:25–05:32 修复**（我已复核最新代码并在此标注“已修/残留”）；**B13/B14 为 05:31 复核新发现、player-ux 已在 05:32 修复**（见 §5.1）；未决项见 §5.2、§10。

### 5.1 已在审查期间修复（复核：代码已落盘；未跑测试/真机）

| 初稿编号 | 问题（05:2x） | 05:32 状态（代码位置） | 残留注意 |
|---|---|---|---|
| 预修 P0-a | `prefetch_all` 下 `ChunkState::Failed` 被 `match` 永久跳过 → 一次瞬时失败就永远差几块、`cache_wait` 停在 99% | **已修**：`prefetch_all` 下 Failed 可重试 + 指数退避 200 ms→3 s（`proxy.rs:1388-1441`）；e2e `prefetch_all_retries_failed_chunks_until_complete`、`...backs_off...` | 磁盘满/无权限写失败的 Failed 也会无限退避重试（见 B15/B10） |
| 预修 P0-b | `priority_chunk` 被跳过且只在 `stream_range` 成功服务该块时才清 → 出错/短 Range/断开后该块永久跳过 | **已修**：`PriorityGuard` 在 `serve` 结束（正常/出错/断开）用 compare_exchange 只清自己设置的块（`proxy.rs:736-750, 930-954`）；`PRIORITY_HOLD_MS` 180 s 后预读兜底（`:53, 1365-1367`） | 120 s 让路避免 seek 后与 bootstrap 抢同一块；若 >120 s 仍无进展则兜底（正确） |
| 预修 P0-c | `ensure_chunk` “读 Missing + 置 Loading”非原子 → 并发重复下载；`ready_chunks` 多加 → `is_complete` 提前为真，自动切到未完整 `.data` | **已修**：状态机 lock 内原子 claim（`cache.rs:166-236`）+ 32 并发测试 `concurrent_claim_fetches_and_counts_once` | 完成路径另加 `.data` 长度==total 校验（`player/mod.rs:2850-2861`），双保险 |
| **B1（P1）** | `enforce_limit` 无条件删 dead 缓存（`open()` 每次调用）→ 完成切本地后 `.data` 无 pin，开任何别的文件即被删/可能打断播放；跨会话复用只在“下次仍开同文件”成立 | **已修（05:28）**：仅 `total>max_bytes` 才清（`cache.rs:408-453`）；`close()` 对 `is_complete()` 会话 `pin_latest_completed`（`proxy.rs:306-326`、`cache.rs:530-542`）；`close()` 同时 abort 预读循环 + `seek_gen+1` + 预读改持 `Weak<Session>`（避免关闭后 100 ms 内 LRU 误判仍在使用）；`pin_path/unpin_path/is_pinned/pinned_paths`（`cache.rs:458-523`；`StreamProxy::pin_cache/unpin_cache/is_cache_pinned` `lib.rs:300-322`）；测试 `pinned_dead_entry_survives_lru_until_unpinned`、e2e `completed_cache_survives_close_and_new_session_until_unpinned` 等 | ① GUI 未显式 pin/记录本地播放路径，依赖“最近完成自动 pin”；② 只自动保护**最近 1 个**完整缓存（>20 GiB 时更旧的完整缓存会被 LRU 淘汰，合理但用户应知）；③ 无缓存管理/清理 UI；④ 通过本地文件选择器直接播 `.data` 不会自动 pin（极小众） |
| **B2** | 自动切本地后 position 归 0 | **已修**：切前 `resume_at=position`、`open_player(Local, ...)` 后 `pending_seek=Some(resume_at)`（>0.5 s），首帧消费（`player/mod.rs:2865-2895`；消费在 `:2702` 附近）；全屏状态恢复 | 需真机验证“暂停/seek 后 position 与 mpv 一致”；若先 seek 到未缓存区再完成，`resume_at` 为 seek 目标（符合“选续播点”） |
| **B3** | 标题/独立窗/toast 显示 `<fnv>-<size>-名.mp4.data` | **已修**：label=`原名 · 本地缓存`（`:2867-2872`），不直接走按文件名取 label 的 `open_player_local_file` | 磁盘文件名仍为 hash.data（可接受；做缓存管理时需映射原名）；mpv 对 `.data` 内容探测需真机确认 |
| **B4** | tooltip 建议“重新登录百度（完整会话）或使用会员账号” | **已修**：`cache_wait` 与非 `cache_wait` 两套文案均改为“非会员账号/CDN 限速，与重新登录/完整会话无关”；含 ETA/取消/操作建议（`:4440-4492`）；单测断言不含“重新登录”（`:5392`） | 非 cache_wait 的 tooltip 仍是长文，UI 上可再精简（非阻塞） |
| **B5** | `buffered_percent` 的 Mock“假 120 s”回退未限定 Mock → 真实流可能显示假 28% | **已修**：`buffered_percent(snap, mock_fallback)`，`tick` 传 `backend==Mock`（`:1335, 1559-1575`）；测试 `buffered_percent_mock_and_ranges` 覆盖 | 事件 `cache-buffering-state` 与计算值仍会互相覆盖（`tick` 后写）；本片不构成大问题，可在状态行统一口径 |
| **B6** | cache_wait 中按播放/空格恢复边下边播，横幅仍写“已暂停” | **已修（播放键）**：`TogglePlay` 在 `cache_wait` 时改为 toast（`:2906-2922`）；`Stop` 仍为取消；**seek 保留**（tooltip 明说可拖动选续播点） | seek 的代价仍在（取消在途预读块、目标块可能重复下、环起点移动）；建议提示“seek 会略拖慢缓存”或把 seek 限制为粗粒度；不是逻辑 bug |
| **B7** | 无 ETA、无独立取消/重试、错误不可读 | **部分修**：ETA/进度/120 s 速率已加（B13 已修）；`Stop` 取消+保留进度已在 tooltip；200 ms 重绘（`:1401`）；`fatal` 有现有“重试”按钮 | **仍缺**：停滞/磁盘满 watchdog 与可读提示；“取消缓存（保留进度）”独立按钮；“转为下载任务”入口；自动整片缓存确认（见 B15/B16/L3–L5） |
| **B8（部分）** | 冷启动/seek：bootstrap 1 MiB 不写缓存→整块重下；session 创建即 4 路预读抢带宽；`PRIORITY_HOLD=2 s` 时 seek 仍与 bootstrap 并发 | **部分修**：`PRIORITY_HOLD_MS` 2 s→**180 s**（`:53`），seek 后预读不再 2 s 就抢同一块 | **残留**：bootstrap 数据仍不入缓存（每次冷起/冷 seek 重复 1 MiB，0.34–0.6 Mbps 下 14–25 s）；prefetch 仍在 session 创建时、player GET 前即起 4 路（百度多连接受益≈0）；弱网并发未降 → 见 §5.2 B17 |
| **B13（05:31 新发现）** | 最近 8 s 速率/ETA 用“整 4 MiB 块完成才 `downloaded +=`”的计数 → 0 与 4–16 Mbps 尖峰交替；ETA 缺失或乐观 10–30 倍 | **已修（05:32，player-ux）**：ETA 用 `cache_wait_avg_bps`（进入等待后的新增 `cache_wait_buffered`/等待时长，`:1184-1215`）；最近窗口 120 s、最小跨度 10 s，`effective_rate_bps=min(近期,累计)`（`:176-187, 1222-1249`）；文案“实测”在 cache_wait 时改用等待期均速（`:1268-1276`）；新单测 `recent_window_rate_recovers_after_initial_burst_with_chunk_staircase`（`:5359`） | 进入等待 <10 s 或首个新块未落盘（可能 60–100 s）→ ETA 不显示（可接受，不瞎猜）；早期速率仍含首批并行块突发，宜显示“约”；真机验误差；见 §5.2 B13（已改为说明） |
| **B14（05:31 新发现）** | label 改成“原名 · 本地缓存”→ `open_player` 的 `ai.gen_target == label` 失配 → 排队中 AI 字幕被 cancel（`:1636-1645` 附近） | **已修（05:32，player-ux）**：切本地前若 `ai.gen_deferred` 则 `ai.gen_target = 新 label`（`:2945-2949`） | 仅覆盖 `gen_deferred` 排队态；`gen_running && !gen_deferred` 仍按原语义 cancel；建议真机抽测排队字幕；`media_name` 仍显示“· 本地缓存”（可接受） |

### 5.2 仍未解决 / 新发现（按严重度）

> **B13、B14 已在 05:32 修复（详见 §5.1 表）**：B13 的 ETA 已改用“等待期新增落盘字节/等待时长”，最近窗口 120 s 并取 `min(近期,累计)` 防块粒度尖峰，新增 4 MiB 阶跃节奏单测；B14 已在切本地前同步 `ai.gen_target`。两处**仍建议真机验证**：ETA 在 0.5 Mbps 档的误差/是否出现“约 4–16 分钟”式乐观；`gen_deferred` 排队 AI 字幕是否真的续跑。（若后续改动又回退到 8 s 窗口或未同步 target，则按上述 B13/B14 原分析回归处理。）

#### B15【P2，健壮性/UX】停滞、磁盘满、fatal 缺 watchdog 与可读提示（初稿 L3/B7/B10 合并）

- **现状**：`Failed` 会无限退避重试；`fatal`（连续 2 块权限 4xx）停预读但只在状态行/一次 toast 提示，`cache_wait` 文案仍显示“预计还需…”直到用户自行发现；`write_chunk` 的 ENOSPC/权限错误只进 `ChunkState::Failed` 状态，UI 不可见；无“N 分钟无进度 → 停滞/重试/取消”；无磁盘空间预检；无 `sync_all`（B10，见下）。
- **影响**：2–3.6 h 等待中最怕“白等”；99% 永久停滞、磁盘满永远重试、fatal 后仍显示 ETA。
- **建议**：① `cache_wait` 每帧/每 5 s 检查 `downloaded`/`buffered` 是否在 2×块耗时+余量（如 5 min）内增长；不增长则显示“缓存停滞（已 X 分钟无进展）：重试/取消”并附 `fatal_reason`/最近错误；② `StreamStats` 暴露 `last_error`/`write_error`（或 `Failed` 原因汇总）；`fatal` 时横幅改为“上游拒绝，缓存停止；点重试从已缓存块续”；③ 启动整片缓存前检查可用磁盘 ≥ total×1.1（或至少 total+256 MiB）；④ 若 `prefetch_failures` 连续高且 `write_chunk` 失败 → 停止重试；⑤ 可选：完成时 `sync_all` data + meta；重开时校验 meta 与数据（读尾/抽样）。

#### B16【P2，产品决策】自动整片缓存无用户确认 + `prefetch_all` 全局默认 `true`（初稿 L4/L5）

- **自动**：命中条件后 25 s 即自动暂停并开始数小时/数百 MB–数 GB 的后台下载，用户只看到横幅；对流量/磁盘/其他网络任务有副作用。建议：首次弹窗/可记住选择；或至少 10 s 撤销窗口 + 明显“取消”；文案给出“预计还需 X 小时 / 约 Y GB”。
- **全局默认**：`prefetch_all=true` 对所有盘、所有播放生效（`lib.rs:86-96,127`）；夸克/光鸭/迅雷正常看片也会无上限预取整片（用户只看 1 分钟也可能下整部；20 GiB LRU 被整片缓存挤出；与下载/其他任务抢速）。建议设为设置项，或按盘/按“弱网/`cache_wait`”启用；若按用户要求保持默认 true，设置页明确说明并给关闭项；`stream_bench`/文档同步（B11/B12）。
- **转下载**：对 2–3.6 h 等待，现有传输/下载链路（可续传、暂停、aria2/16 连接、SHA-256/内容索引、正规文件名、无 LRU 删除）比隐藏 `.data` 更透明、更稳。建议在 `cache_wait` 横幅加“转为下载任务”（下载完成后本地播放），或至少让两者共享进度/ETA；`cache_wait` 保留为“一键、自动切本地”的轻量路径。
- **合规**：以上不涉及会员/券绕过；见 §7。

#### B17【P2，性能】冷启动/seek 的 1 MiB 重复下载 + 首块前 4 路预读竞争 + 弱网并发未降（B8 残留）

- **位置**：`bootstrap_stream`（`proxy.rs:955-987`）仍直接 `fetch_range_bytes` 写 socket、不写 cache；`stream_range`（`:988-1055`）随后 `ensure_chunk(idx)` 从块头下整 4 MiB；`spawn_prefetch` 在 `open_with_link`、player GET 之前启动（`:1294-1300` 附近），`parallel_fetches=4`（`lib.rs:114-115`）；`weak` 检测后未降低并行度。
- **量化**：每次冷起/冷 seek 重复 1 MiB（0.34→24.7 s、0.5→16.8 s、0.6→14.0 s）；4 MiB 整块 56–99 s。日志 04:45:56→04:47:39（103 s）与之吻合。首块前的 4 路预读在百度（多连接受益≈0–1.3×）只是把 0.5 Mbps 分给 5 条连接。
- **建议**：① bootstrap 的 1 MiB 写入 `.data` 对应偏移（部分块/前缀状态），后续只补块尾；或弱网首块用 1–2 MiB（注意 chunk 改动会使旧缓存不兼容：`meta.chunk` 必须一致，`cache.rs:606-620` 附近；建议按盘固定或新缓存目录）；② prefetch 延后到首个 GET/首帧后，或 `priority` 活跃时最多 1 路/先不启；③ `weak` 时 `parallel_fetches` 降 1–2；④ 保留 `PRIORITY_HOLD_MS=180 s` 的兜底，但注意 >180 s 才兜底可能让极慢链路（4 MiB 需 >120 s）在 player 请求失败时多等 120 s；可结合“活跃 GET 计数”而非固定时长。
- **非阻塞**：相对 2–3.6 h 总时长，冷启动优化只省几十秒；优先 B15/B16。

#### B18【P3/注意】`cache_wait` 中 seek 的代价与 `remote_target=None` 的取舍

- seek 现被允许（tooltip 明说选续播点）：`seek_absolute` 置 `position=target`、清 `hint` 但不清 `cache_wait`；`note_request` 触发 `seek_gen++`（旧预读任务取消，已下到一半的 4 MiB 丢弃重下）并暂停预读 400/800 ms；目标块可能由 player 路径/预读重复；`prefetch_all` 环起点改为目标块（随后仍环形覆盖全文件，最终 complete）。**功能正确**，但弱网下任意拖动会让缓存变慢/浪费；建议提示“跳到未缓存处会拖慢整片缓存”，或把 seek 限定为已缓存区间/粗粒度；保留的是“选续播点”价值。
- 自动切换设 `remote_target=None`：避免本地文件错误触发“远端重试”，合理；代价是本地 `.data` 若被删/损坏无法一键重试取链（B1 已降低此风险），可保留 `remote_target` 仅用于显示/兜底但重试逻辑只看 `MediaSource::Network`。
- 链接热换/长时稳定性见 §4.3、§7；`fatal` 提示见 B15。

#### B19【P3】弱网日志/状态仍写“预读窗口降级为 64MB”“自适应预读已降窗”（`prefetch_all=true` 下不再限制全缓存）

- **位置**：`proxy.rs:980-986`（日志）；`player/mod.rs` 状态行“弱网 自适应预读已降窗”（约 `:4230` 附近，搜“自适应预读已降窗”）；`lib.rs:83-96` 已澄清“仅 prefetch_all=false 生效”，但日志/状态未同步。
- **建议**：改为“弱网判定：首字节 X Mbps（prefetch_all 下继续整片缓存；窗口仅旧模式/诊断用）”，或 `prefetch_all` 时只打印“弱网，启用整片缓存模式”。避免用户/后续排查误以为 64 MiB 后停止。

#### B20【P3】`stream_bench` 未适配 `prefetch_all`（初稿 B11）；`docs/PLAYER_PERF.md` 等仍写旧预读语义（初稿 B12）

- `crates/wp-stream/examples/stream_bench.rs` 所有 `StreamConfig` 都 `..Default::default()`→`prefetch_all=true`，`--mode prefetch/matrix/seek/weak` 的“窗口填满/冷 seek”口径全变（会一直下整片），且无 `--prefetch-all/--no-prefetch-all`。建议加开关并在 README/命令示例显式指定；否则旧基准不可比、弱网模拟也会下载整片。`docs/PLAYER_PERF.md`/`PLAYER_ARCHITECTURE.md` 仍把预读描述为窗口/默认 2 连接，建议 root 提交时同步（不在本任务写范围）。

### 5.3 审查确认“正常/不需要改”的点（避免重复工）

- `cache_wait` 不会同一会话反复触发：`open_source_with`/`stop_clear` 清 `cache_wait`；`open_player` 重置 network/proxy_diag；自动切换后 `MediaSource::Local`，`check_proxy_cache_wait` 无 token 直接返回；重开完整缓存时服务命中、不触发；部分缓存重开可正常再次触发。
- Stop 清 `cache_wait`/token/remote_target 并停预读；已缓存块+meta 保留，重开同文件可续（受 20 GiB/最近完成 pin 约束）；`stop_clear` 保留引擎/音量/倍速（task-5 另验）。
- `.data` 完整性：`set_len` 预分配 + 每块定位写；全 Ready 才切；切前再校验 `len==total`；`write_chunk` 要求块长度严格相等；`ensure_chunk` 原子抢占避免重复计数（已修）。`.data` 即原文件字节布局，无额外封装。
- 缓存 key：FNV(drive_key, path, size)+文件名提示（`cache.rs:672-708` 附近）；同一文件（同盘/同路径/同大小）跨会话恢复；大小写/改名/移动/不同盘不会复用（合理）。
- 自动切换路径的 `open_player` 会先 `close_stream_session`（已不存在）；`remote_retried`/`proxy_hint_shown` 已重置；本地播放不会命中 `cache_wait`。
- `prefetch_all=true` 仍受 `readahead_bytes==0` 总开关（`spawn_prefetch` `:1294-1300`）、seek 暂停/取消、`fatal`、`closed` 约束（e2e 覆盖）。
- [`tests/e2e.rs:1612+`](crates/wp-stream/tests/e2e.rs) 已覆盖：tiny readahead 全缓存、readahead=0 显式关、prefetch_all=false 旧窗口、失败重试、seek 后补前块、仅 bootstrap 范围完成、持续失败退避、关闭后停 spawn；`cache.rs` 并发 claim/固定/仅超限清理等测试。**但 GUI 层 `cache_wait` 仍无真实端到端**（只有纯函数/状态单测），见 §8、§10。

---

---

## 6. 可合法做的优化（立即 / 中期 / 不可行）

### 6.1 立即（低风险、1 天内；多数是 UI/小补丁）

| 项 | 做什么 | 状态（05:32） | 对应 |
|---|---|---|---|
| I1 | dead 清理仅超限 + 本地播放 pin | **已修**（stream-core）：仅超限清理 + 最近完成自动 pin + API/测试；残留：GUI 路径记录/缓存管理 UI | B1（§5.1） |
| I2 | 切本地保留位置 + 正确标题 | **已修**（player-ux）：`pending_seek` + “原名 · 本地缓存”；需真机验 | B2/B3（§5.1） |
| I3 | 文案诚实化 + ETA + 按钮 | **部分修**：tooltip/“重新登录”已改，ETA 已有并已修口径（B13）；缺“转为下载/换源”按钮、触发弹窗/确认；ETA 需真机验 | B4/B7/B13/B16 |
| I4 | Mock 回退限定 Mock；统一缓冲口径 | **已修**（player-ux）：`mock_fallback` 参数；事件/计算值仍互覆盖（小） | B5（§5.1） |
| I5 | cache_wait 中处理播放/seek；停止=取消保留进度；fatal/停滞提示 | **部分修**：播放键已拦截+toast；seek 保留（有意，选续播点）；fatal/停滞提示仍缺（B15）；seek 代价提示可加（B18） | B6/B15/B18 |
| I6 | 写错误/磁盘空间可读化 + 停滞 watchdog | **未做**：`Failed` 无限退避、ENOSPC 不可见、无“无进度 N 分钟”提示；建议优先（2–3.6 h 等待最怕白等） | B15 |
| I7 | 冷启动预读协调：首 GET 前不抢跑 4 路；弱网并发降 1–2；活跃 GET 协调 | **部分修**：`PRIORITY_HOLD_MS` 已 180 s；bootstrap 复用/预读延后/弱网并发未做 | B17 |
| I8 | 触发提前（不等 10 s） | **未做/可选**：保留 10 s 去抖更稳（避免慢启动误判）；相对数小时收益小 | L6 |
| I9 | 验收支撑：`stream_bench --prefetch-all`；缓存保留/pin e2e；GUI 真机日志 | **部分**：wp-stream e2e/单测已补；`stream_bench` 开关未加；GUI 端到端未跑 | B20/L8 |
| **I10** | **修 B13**：ETA 改用等待期落盘增量/长窗口；近期速率取 `min(近期,累计)` | **已修（05:32，player-ux）**：`cache_wait_avg_bps` + 120 s 窗口/10 s 最小跨度 + `effective_rate_bps` + 4 MiB 阶跃单测；真机验 ETA 误差 | B13（§5.1） |
| **I11** | **修 B14**：切本地同步 `ai.gen_target` | **已修（05:32，player-ux）**：`gen_deferred` 时同步新 label；建议真机抽测排队字幕 | B14（§5.1） |

### 6.2 中期（需设计/验证；1 周内）

1. **bootstrap 数据复用 / 部分块**：把 1 MiB 引导写入 `.data` 对应偏移，后续只补块尾；或弱网首块用 1–2 MiB 小 chunk（cache meta 版本兼容：chunk 大小变了就不能复用旧缓存，建议按盘固定/新版本目录）。收益：每次冷起/冷 seek 省 1 MiB（14–25 s@0.5），首块等待从 4 MiB 降到 1–2 MiB。
2. **缓存治理 UI**：显示 `播放器/缓存/stream` 用量、已完成/未完成列表、按文件删除、总上限设置（20 GiB 可调）、自动清理按“最近使用+是否完整”；**已完成缓存**在打开同文件时直接命中（可跳过代理直接本地打开，或代理秒读）并显示“已缓存”徽标；保留（pin）最近完成 1–2 个。
3. **“同一内容更快来源”显式换源**（合法、用户自有）：打开/停在弱网时，调用 `Drive::search` 在**用户自己的**夸克/光鸭/迅雷等已登录盘按“同名+同大小”找候选，或按 `内容索引.jsonl` 的 size/hash 查本地已有文件；列给用户确认（标明来源、大小、是否校验过 hash），点击后切源续播；**不自动公网搜索、不自动下载盗版**。现状：`内容索引.jsonl` 只是记录（`docs/合法替代与BT集成.md:10-14, 57-60`），`legal_other_drives` 是策略开关，自动跨盘 hash 匹配尚未实现；本机无数据目录的索引仅有 1 条 178 MB 微信视频，无本片。本日志只列了百度 `/视频/记忆法`，无证据表明其他盘有同片；需用户自行确认。
4. **与传输/下载管线统一**：对 r<0.55C 的大文件（数小时级），提供“**转为下载任务**”（现有传输页有进度/暂停/续传/aria2/16 连接/内容校验/SHA-256+内容索引/正规文件名），完成后从下载目录播放；`cache_wait` 保留为“轻量、一键、自动切本地”的体验但复用同一进度/ETA 组件；两者共用缓存/断点存储最好。注意：下载在百度同样受限（0.86–1.31 Mbps，BitComet/IDM/aria2 都不更快），但**可见、可恢复、可校验、不被 LRU 删**，更适合 2–3.6 h 等待。
5. **滑动窗口速率 + 更准 ETA（对应 B13）**：`StreamStats` 增 `wire_bytes`（或 `recent_bitrate_bps`），在 `upstream.rs` 每次 `resp.chunk()` 累计真实在途字节；recent 窗口至少 ≥2 个块耗时（弱网 60–120 s）；ETA 用 `(total-buffered)/recent`，显示范围（±20%）或“约”；bootstrap/重复下载不计入或单列；窗口不足显示“计算中”；缓存完成后校验 `.data` 大小/（可选）Content-MD5/SHA-256。若不想改 stream：至少把 ETA 改成 `cache_wait_buffered` 的 60–120 s 增量，不要用 8 s 的 `downloaded`。
6. **本地转码/降码率**：只在**已下载/完整缓存后**把文件转小（项目自带 FFmpeg 可用于抽音轨/HLS；转码不解决当前在线问题，除非先下载）。若用户只是“想流畅看”，也可建议**源文件更低码率**（如手机上已有 480p 版本）或音频模式（不符合“看视频”）。
7. **按盘策略**：百度：`prefetch_all` 仅在 `weak`/`cache_wait` 时开启（避免平时无上限）、弱网并发 1–2、4 MiB 块；夸克/光鸭/迅雷：默认正常窗口预读（多连接受益明显，如迅雷 4×1MB 分片），`prefetch_all` 可设为可选“看片即缓存整片”；`stream_bench` 分盘回归。

### 6.3 不可行 / 不做（明确写死，避免反复）

| 想法 | 结论 | 依据 |
|---|---|---|
| 在线实时流畅播 10.26 Mbps @0.34–0.88 Mbps | **物理不可能**（r<C；缺口 12–30×）；软件无法创造带宽 | §3.1、§3.4；§1.2 |
| 靠“多连接/多 host/多链接/换 CDN/换 UA/改 vip 参数”提速 | **无效**：多连接 ~1.0–1.3× 上限；6 host 聚合 0.03 MB/s；UA/vip 参数无效；换 host 不改变账号级限速 | §1.2；`排查报告:553-560, 490-504, 513-525` |
| HLS/低码率转码 | **不可得**：百度直链 `is_hls:false`；仅原文件；web 端无转码接口；“视频高速加载”是 SVIP 权益/埋点 | `wp-drive-baidu/src/download.rs:103-156`；`排查报告:539-560` |
| 注入/开启百度 P2P、模拟客户端、借用他人 VIP/券 | **不做（绕过权益/违规）**；券窗口 56–63 MB/s 是账号权益；官方客户端非券也只有 ~1 Mbps | `RESULTS_优惠券实验.md:50-61, 84-90`；§7 |
| 自动搜索公网/盗版镜像/BT 搜索站 | **不做**；`mirror_urls`/IPFS 仅限用户自有/有权分发；不自动搜 CID/infohash | `docs/合法替代与BT集成.md:10-14, 60`；§7 |
| 打开前用“码率准入”拦截 | **不建议**：时长需先探测（本身耗时）；本档位直接走整片缓存更简单；用“检测后选择”替代“事前拦截” | §3.4 |
| “先缓冲 30 s / 1 分钟再播” | **无效**：需要 W=373–413 s（456–505 MiB，87–97% 整片）才够从头不中断 | §3.4 表 |
| 重新登录完整会话 | **不是根因**：本日志 `写会话校验通过` 后仍 0.34–0.88 Mbps；历史完整会话同样 | 日志 `:40`；§1.2 |
| 调大 mpv `demuxer-max-bytes`/预读窗口 | **无效**：只会更晚耗尽；窗口需按 §3.4 整片 | §3.3；`props.rs:225-245` |
| 改 `readahead_bytes`/`chunk_bytes` 调参 | 只影响启动粒度/浪费，不改 r<C；且 chunk 改动会使旧缓存不可复用（meta `chunk` 必须一致，`cache.rs:606-620`） | §3.1-3.3 |

---

## 7. 风险边界与合规

1. **不绕过权益**：不注入/修改百度客户端、不伪造 VIP/券、不调用私有 P2P 接口、不共享账号、不做 VIP 参数/UA 欺骗；本项目对百度只走 `direct_link` + Cookie/UA 的普通 HTTP 直链（`wp-drive-baidu/src/download.rs`）。会员/加速券是用户可自行选择的账号权益，软件只如实说明现状。
2. **不侵犯版权/不自动盗版搜索**：换源只限**用户自己已登录的盘/本地内容索引/用户明确填写的合法镜像**，需用户确认，不做公网同内容搜索、不自动抓取 BT/tracker 结果、不绕过分享/下载权限。`内容索引` 只记录用户自己下载/校验过的内容。
3. **隐私与数据**：缓存 `.data` 是完整视频明文，位于 `数据目录/播放器/缓存/stream/`（`app.rs:932`）；当前无独立查看/清理入口。应在设置/缓存管理里显示占用、支持清理；退出/切换时若不再需要整片缓存，可提示删除（多 GB 文件会长期占盘）。不要上传/外传缓存内容。
4. **资源副作用**：自动整片缓存会占用 0.3–0.9 Mbps 数小时、写 0.5–数 GB 磁盘（20 GiB 上限、无空闲空间预检），并可能影响同机其他网络任务；需要用户知情/可取消/可设置。
5. **长时稳定性**：2–3.6 h 内可能遇到：百度直链过期（日志中约每 31 s 热换 3 次；adapter `expire_at=None`，靠 403 被动换链 → `fetch_range_bytes` 最多 3 次重试）、Cookie 失效、电脑休眠/断网、App 退出、`failure_breaker_threshold=2` 熔断。已做：链接热换、指数退避、`fatal` 提示+重试（可续传已缓存块）、meta 断点（同一文件重开可恢复）、`close` 停止 spawn。未做/需验证：长时间下的会话存活、自动重取链一次后的状态一致性、fatal 后是否自动提示重试。
6. **缓存正确性**：全部块 Ready 且 `data_path.is_file()` 才切换；`set_len` 预分配 + 逐块写入，完成时无空洞；meta 记录 done。未 fsync（见 §5.2 B15）——进程内即时播放安全，异常断电后重开可能损坏；可在完成时 `sync_all`/校验。
7. **不夸大交付**：`cache_wait` 的价值是“等待可接受 + 完成后真流畅 + 用户可预期”，不是“把在线播放变流畅”。文档与 UI 都应写“整片缓存/先下后播”，不要写“加速/优化在线播放/即将流畅”。验收以真机日志/录屏为准，不以静态代码推断代替。
8. **未验证声明**：本任务只读，未运行 build/test/GUI；`.data` 自动打开、位置恢复、缓存保留等需按 §8 真机验收后才可对用户宣称“已完成”。

---

## 8. 验证建议（可复跑，按优先级）

> 说明：`stream_bench` 目前缺 `--prefetch-all` 开关（B20）；弱网模拟可用本地限速中继（`--mode weak --limit-bps …`）或 `tokio` 测试内 mock 慢上游。**不要**用真实用户正在运行的数据目录做破坏性测试（可复制到临时目录/WP_DATA_DIR）。以下条目 05:32 前多有 e2e/单测，**标注“已有”的可直接跑**；GUI 端到端**尚未见实跑记录**。

### 8.1 wp-stream 层（单测/端到端，owner: stream-core）

| 项 | 方法 | 期望 |
|---|---|---|
| prefetch_all 全缓存 | `readahead=1B/极小`、chunk=1 MB、mock 多块 | 最终 `cache.is_complete()`，含非窗口块；`prefetch_all=false` 不越窗（已有 e2e `:1612+`） |
| readahead=0 | `prefetch_all=true, readahead_bytes=0` | 不启动后台预读（显式总开关；已有测试 `:1677`） |
| 失败重试/退避 | mock 对某块前 N 次 500/超时、之后成功 | 不永久跳过；成功 complete；请求不过度刷（已有 `:1759, :1944`） |
| seek 后补前块 | 先 seek 到后段再缓存 | 位置前缺失块最终补齐（已有 `:1804`） |
| priority 守卫 | 请求中途断开/bootstrap/短 Range 后不恢复 GET | 优先块不被永久跳过，可 finalize（新增测试/Review `PriorityGuard`） |
| 并发抢占 | 32 并发同一块 | 只 fetch 一次、`ready_chunks` +1（已有 `cache.rs` 新测试） |
| **B1 缓存保留/pin** | 完整缓存 → close session → `open` 另一个文件 → 检查 `.data/.meta`；本地“播放中”再 open；超 20 GiB 的 LRU | 未超限不删；pin 的 `.data` 不删；超限按 LRU 且不删正在用/最近完成；开别的文件后重开同文件仍秒恢复 |
| 写入失败/磁盘满 | 只读目录/模拟 ENOSPC/`set_len` 失败 | 可读错误、停止无意义重试、UI 可见（配合 GUI） |
| 完成一致性 | 完成后比较 `.data` 大小/哈希与源（若源 MD5 可得） | 字节一致；`is_complete` 只在全 Ready 后为真 |
| 弱网整片 | 本地限速中继 0.4–0.6 Mbps，chunk 4 MiB，文件名/大小接近本片 | 记录触发/进度/完成耗时；验证 0.5 Mbps 下 ETA 估算与真实差 <20–30%（B13 已修，真机验） |
| **B13 速率/ETA（已修，真机待验）** | mock 上游按真实块节奏：每 67 s 才完成 4 MiB（`downloaded` 阶跃）；或 8 s 窗口内 0 与 +4 MiB 交替 | 单测 `recent_window_rate_recovers_after_initial_burst_with_chunk_staircase`（`:5359`）覆盖；真机验：0.5 Mbps 档 ETA 误差 ±30% 内、不出现“4–16 分钟”式乐观；`low_rate`/hint 不因整块尖峰误判；进入等待 <10 s 或首块未落盘时 ETA 暂缺属预期 |
| **B14 AI 目标（已修，真机待验）** | `gen_deferred=true` 且 `gen_target=原名` 时触发自动切本地 | `check_proxy_cache_wait` 已同步 `ai.gen_target`（`:2945-2949`）；真机抽测排队 AI 字幕不被 cancel、本地首帧后继续/重启；补 GUI 单测 |
| 停滞/磁盘满 | 断网/403×2/只读缓存目录/ENOSPC | 见 B15：当前无 watchdog/可读写错误（预计不通过）；补后：N 分钟无进度提示、重试/取消、从已缓存块续 |

### 8.2 GUI 层（owner: player-ux / root；必须真机/录屏）

| 场景 | 步骤 | 通过标准 |
|---|---|---|
| 触发 | 百度非 VIP 打开 10 Mbps 级视频（或本地限速中继模拟），首帧后 | ~15–25 s 内 `cache_wait` 出现；日志记“弱网码率差过大…”；online 播放已 Pause；横幅文案含整片/预计时间/取消 |
| 进度与 ETA | 观察 1–2 min | MB/百分比/速度/ETA 单调合理；不出现假 28%/“缓冲 100%”矛盾；600 ms→200 ms 刷新 |
| 取消 | cache_wait 中点“停止”/尝试空格/seek | 停止=取消并提示已缓存进度；空格被拦截+toast（已有）；seek=选续播点（保留），记录耗时/浪费并验“完成后从 seek 点续播”；预读停止（`closed`） |
| 完成切换 | 小文件（如 10–50 MB、低码率，或临时调小阈值/用短 mock）强制触发 | 日志“后台缓存完成…自动切换到本地缓存播放”；标题显示原名/“本地缓存”；`.data` 可播、有画面声音；**位置保持**（先 seek 到 30 s 再等）；`cache_wait` 清除、网络字段清空 |
| 缓存保留 | 切本地后：a) 打开另一远端文件；b) 停止后重开同文件；c) 重启 App 后重开同文件；d) 装满 >20 GiB 时看 LRU 是否只淘汰旧/未 pin | a) 若正在本地播，不被删/不 orphan（自动 pin 最近完成，已有）；b/c) 命中缓存（秒开，不重下，不触发 cache_wait）；d) 最近完成/正在用不删；用 `cache_snapshot`/目录/日志验证 |
| 重新触发 | 部分缓存（如手动删 meta 或中途停止）→ 重开同文件 | 从已有进度继续（`cache_wait_buffered` 初始为已有 MB），不从头下 |
| fatal/停滞 | mock 403×2 / 断网 / 磁盘满 | 提示可读、重试按钮可用、重试后从已缓存块续；不永久 99% 无提示（**B15 未修前预计不通过**） |
| 回归 | 夸克 HLS（正常/弱网）、光鸭/迅雷正常播放、本地文件、独立窗口、全屏、音量/停止残影（task-5 范围） | 无回归；HLS 不走 cache_wait；正常盘不被强制整片缓存（若按 L4 打补丁） |

### 8.3 关键量化验收指标

- 触发时延（首帧→cache_wait）、触发时已下载字节/位置；
- 缓存速率（MB/min）与 ETA 误差；完整缓存耗时 vs §3.1 理论值（0.34–0.88 Mbps→2–3.6 h；可用小文件比例外推）；
- 自动切换成功率、从完成到本地首帧耗时、位置一致、标题文本；
- 缓存保留：切其他文件/重启后 `.data` 是否还在、是否命中；
- 无回归：`cargo test -p wp-stream`、`cargo check -p wp-gui`（由 owner 跑并贴结果）；HLS/光鸭/迅雷抽测；
- 日志新增字段：`cache_wait` 触发/完成/本地打开/ETA/失败原因（当前有触发与完成两条 log，缺失败/ETA；完成日志已含位置/全屏/路径）。缓存 pin 日志已有“整文件缓存已完成并固定为最近完成缓存”（`proxy.rs:318-322`）。

---

## 9. 附：关键计算与证据索引

### 9.1 公式

- 内容码率 `C = size×8/T / 1e6` = 10.26 Mbps；`C_MiB = size/1048576×8/T` = 9.785 Mib/s。
- 整片时间 `T_full = size×8/r`。
- 64 MiB 可播 `= 64×1048576×8/C` = 52.32 s；填满 `= 64×1048576×8/r`。
- 1 MiB 可播 = 0.818 s；4 MiB = 3.27 s；0.44 s 内容 = 0.56 MB。
- 首缓冲门槛（从头连续播完）`W = T×(1−r/C)`（秒）；字节 `= W×C×1e6/8/1048576` MiB。
- 缺口 `= C/r`；稳定余量：代理提示 1.15×C（11.8 Mbps），HLS 1.5×C。

### 9.2 日志索引（`出/无数据手动测试-20261221/日志/运行-20261221.log`）

| 行 | 内容 |
|---|---|
| `:40` | `写会话校验通过`（完整可写会话；反驳“重新登录即可”） |
| `:51-55` | 直链/548,120,115 B/522.7 MB/代理 token |
| `:60-69` | 弱网 0.6 Mbps、时长 427.36 s、Playing/首帧、Buffering(0.44 s)/缓冲 0% |
| `:109` | 提示：实测 0.34 Mbps vs 10.26 Mbps |
| `:430, :489, :497` | 04:47:25 连接中止 → 04:47:39 Playing 0.52 → 04:47:40 Buffering 1.64 |
| `:659, :695-699, :714` | 04:48:15 Playing 1.72；04:48:23 9.76/9.84；04:48:26 Buffering 12.80 |
| `:743, :805, :869` | 0.88 / 0.81 / 0.00 Mbps |
| `:807-810, :813-824` | seek 错误 → 自动重取链 → 新会话 → 首帧 seek 12.8 s |
| `:949-950, :958-960` | 04:49:51 连接中止+Paused 12.80；04:49:53 起 3 次热换 |
| `:1457-1466` | 04:51:55 打开别的视频→关闭 548 MB 会话 |

### 9.3 代码索引（05:32 快照；审查期间仍在改动，**以函数名为准**；括号内为当时行号）

| 主题 | 位置 |
|---|---|
| StreamConfig 默认（prefetch_all/readahead/chunk/parallel） | `crates/wp-stream/src/lib.rs:50-131`；pin API `:300-322` |
| prefetch_all 调度/退避/优先块让路 | `crates/wp-stream/src/proxy.rs:1325-1478`（`prefetch_loop`/`prefetch_retry_delay_ms`）；`PriorityGuard` `:736-750`；`note_request` `:930-954`；常量 `:43-53` |
| 首字节 bootstrap / stream_range / ensure_chunk | `proxy.rs:784-1090`（`serve`/`bootstrap_stream`/`stream_range`/`download_chunk`）；`downloaded` 累加 `:970, :1084` |
| stats / bitrate 口径 | `proxy.rs:283-290, 753-779` |
| 缓存 key/写入/持久化/恢复/上限/pin | `crates/wp-stream/src/cache.rs:133-157, 166-236, 244-310, 365-453, 458-577, 577-708`；`cache_key` `:661` |
| `close()`/自动 pin/预读 abort | `proxy.rs:306-341`（`close`/`pin_cache`/`unpin_cache`）；`spawn_prefetch`/`prefetch_loop` `:1294-1478`（现持 `Weak<Session>`） |
| 播放器 cache_wait 字段/判定/ETA/文案 | `crates/wp-gui/src/pages/player/mod.rs:152-174, 176-245`（纯函数）；`:586-610`（字段）；`:1178-1290`（ETA/速率/文案） |
| check_proxy_cache_wait（触发/进度/完成切本地） | `mod.rs:2844-2959`；`FirstFrame` 消费 `pending_seek` 约 `:2740-2760`（搜 `pending_seek.take()`） |
| 播放/停止/seek 动作 | `mod.rs:1059-1075`（seek）、`:2967-3000`（TogglePlay/Stop/Seek 分支） |
| 位置/标签/本地打开/复位 | `mod.rs:797-830`（open_source 复位）、`:1636-1666`（open_player/AI 目标检查）、`:1877+`（open_player_local_file）、`check` 内 `:2920-2958` |
| 缓冲读数/事件/工具 | `mod.rs:1349-1410`（tick/重绘）、`:1614-1630`（buffered_percent）、`:2770+`（on_player_event）、`:5400+`（新测试） |
| UI 状态行/tooltip/媒体名 | `mod.rs:4490+`（`show_status_line`/tooltip，搜“与是否重新登录无关”）；标题用 `media_name()` |
| app 接线/配置/重绘 | `crates/wp-gui/src/app.rs:931-941, 3038, 3252-3254` |
| mpv cache-buffering-state / 状态推导 | `crates/wp-media-mpv/src/engine.rs:748-753, 954-957, 1142-1167` |
| mpv loadfile/source 选项 | `crates/wp-media-mpv/src/props.rs:225-266` |
| wp-stream 测试 | `crates/wp-stream/tests/e2e.rs:1612+`（prefetch_all/重试/seek/关闭/缓存保留）；`cache.rs` 测试区 `concurrent_claim_fetches_and_counts_once`/`pinned_dead_entry_survives_lru_until_unpinned` 等；stream-core 报告 `cargo test -p wp-stream` lib 34/e2e 45/doc 2 全过（我未复跑） |
| 播放器新测试 | `player/mod.rs:5342+`（`cache_wait_due_thresholds`、`recent_window_rate_recovers_after_initial_burst_with_chunk_staircase`、`recent_download_bps_window_and_stall`、`cache_wait_progress_eta_and_text` 等） |

### 9.4 历史文档索引

- `docs/PLAYER_PERF.md:10-23, 50-60`（性能结论、劣化窗口 0.3–0.6 Mbps、弱网自适应 task-18）。
- `docs/排查报告-网盘视频只播演示画面.md:337-350`（v1.0.4 百度限速；809 MB/39.3 s→166 Mbps 刚播就卡）；`:354-364`（四盘测速矩阵：百度 1.7 Mbps/多连无收益）；`:479-504`（BitComet）；`:513-533`（IDM）；`:539-560`（网页/UA/vip/多 host）；`:577-590`（官方客户端 0.97–1.23 Mbps）。
- `出/会员限速研究/RESULTS_优惠券实验.md:18, 35-48, 52-61, 69-90`（券窗口 56–63 MB/s；结束回 ~1 Mbps；直链不一定跟涨）。
- `docs/合法替代与BT集成.md:10-14, 57-60`（内容索引/合法来源/不做自动搜索）。
- `crates/wp-drive-baidu/src/download.rs:103-156`（仅原文件直链，`is_hls:false`）。

---

## 10. 待 owner 决策 / 后续（05:32 汇总）

1. **已闭环（无需再决策）**：B1（LRU/pin，stream-core 已修 + 测试；`cargo test -p wp-stream` 报 lib 34/e2e 45/doc 2 全过；lead 已确认纳入 task-3）；B2–B7、B13、B14（player-ux 已修/加测试，见 §5.1）。**残留小项**：GUI 未显式 `pin_cache/unpin_cache`（依赖“最近完成自动 pin”单槽位；可在停止本地播放/切文件处调 `unpin_cache`）；缓存管理/清理 UI；`stop_clear`/本地播放路径持久化。这些可列后续，不阻塞。
2. **待产品决策（L5/B16）**：`cache_wait` 是保持全自动，还是“首次确认/可记住”？是否加“转为下载任务/换源”按钮？自动整片缓存会占用数小时带宽与 0.5–数 GB 磁盘，建议至少首次确认/可撤销；是否把 `cache_wait` 与下载管线统一。
3. **待产品决策（L4）**：`prefetch_all` 全局默认 `true` 是否改成设置项/按盘启用？（用户要求“持续缓存整文件”与正常盘带宽/缓存占用需权衡；建议正常盘仅窗口、弱网/cache_wait 才全缓存，或设置可关。）
4. **建议立即补（L3/B15）**：停滞/磁盘满/`fatal` 的 watchdog 与可读提示、磁盘空间预检、`write_chunk` 错误上报、`sync_all`/重开校验；这是当前 2–3.6 h 等待体验的最大剩余风险。
5. **后续优化（B17/B18/B20）**：bootstrap 1 MiB 复用（stream-core 明确建议专项，风险较高）；首个 GET 前不抢跑预读/弱网并发 1–2；`cache_wait` 中 seek 的提示或限制；`stream_bench --prefetch-all` 开关；`docs/PLAYER_PERF.md` 等旧预读语义更新。
6. **验收缺口（L8）**：`cargo test -p wp-stream` 已由 stream-core 报告通过；player-ux 已 complete task-5 并确认**未做真机 `cache_wait` 端到端**（无已登录非 VIP 会话/需等 3.5 h）；`cargo check/test -p wp-gui` 与真实 GUI 弱网端到端仍未见实跑记录（自动切换、`.data` 播放、位置续播、标题、pin 保留、ETA 误差、AI 排队）。本文只读未跑，不能替代验收；建议 root 在合并前按 §8 做一轮真机/录屏并贴日志。

> 本文结论以 2026-12-21 05:32 工作区快照与旧 v1.0.6 日志为准；若代码继续改动，请以函数/测试状态更新对应条目；数值结论（§3）不随实现变化。
