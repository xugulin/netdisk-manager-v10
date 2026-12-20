# tools/bt — 无界面 libtorrent BT sidecar

`libtorrent_core.py` 是一个 **无 GUI、无 Qt、无 WebUI** 的单文件 BT 下载/做种内核：直接调用
libtorrent 2.x 的 Python 绑定，把 qBittorrent 所用的同一套 libtorrent 能力（tracker / DHT /
LSD / PEX / ut_metadata / Web Seed / 限速）薄封装成命令行进程，供 Rust `BtManager` 以
子进程方式启动并逐行解析 stdout。

> 本目录只有两个文件：`libtorrent_core.py`（实现）与 `README.md`（本说明）。
> 不包含 libtorrent 二进制，不依赖 qBittorrent 安装。

实测环境：Windows 11 Pro 10.0.26100 x64、Python 3.13.1、libtorrent 2.1.3.0
（PyPI 包 `libtorrent` 2.1.3 的 wheel）。代码按 Python 3.9+ 语法编写。

---

## 1. 定位：与 qBittorrent 的关系

qBittorrent 是 libtorrent-rasterbar 的 Qt 图形外壳。本脚本跳过 qBittorrent 的 GUI、WebUI
和全部桌面功能，只保留一次下载任务真正需要的 libtorrent 调用，因此：

**相同点**

- 同一个内核：libtorrent。tracker announce、DHT、LSD、PEX、ut_metadata（磁力链取元数据）、
  Web Seed（BEP 19）、加密握手、限速 token bucket 等协议行为都来自 libtorrent。
- 同样的关键开关：DHT / LSD / PEX、每 IP 多连接、UPnP/NAT-PMP、全局限速等。

**不同点（有意精简）**

- 没有 qBittorrent 的 GUI / WebUI / Qt 依赖；一个进程只负责一个 torrent，完成/退出即结束。
- 不读写 `.fastresume` / 会话状态；每次启动都从零开始（但会保留目录里已有的文件并校验，
  见 §5）。没有全局任务队列、分类、RSS、标签、分享率限制、计划限速、IP 过滤、代理等。
- 限速只有全局一组，不分 per-torrent；`--seed-time-min` 只按时间，不按分享率。
- 不主动发 tracker `stopped`（`stop_tracker_timeout=0`，为了父进程终止时快速退出）。
- 固定关闭 UPnP / NAT-PMP；不自动改路由。
- 不是 qBittorrent 的 fork、不包含其代码、不读取其配置，也不受 qBittorrent 的 EULA 约束
  （但 libtorrent、Python 等依赖的许可证仍适用）。
- 两边的 libtorrent 版本可能不同（本机 Python 绑定为 2.1.3.0；qBittorrent 安装包可能携带
  2.0.x 等），行为以本机 libtorrent 为准。

---

## 2. 依赖与安装

- Python 3.9+（本机 3.13.1）
- libtorrent 2.x 的 Python 绑定（其余只用标准库）

```powershell
python -m pip install libtorrent
python -c "import libtorrent as lt; print(lt.__version__)"   # 本机输出 2.1.3.0
```

无 GUI 依赖、无需安装 qBittorrent、无需编译（PyPI 提供 Windows wheel）。`py -3` 或指定
解释器路径同样可用；`libtorrent_core.py` 带 `#!/usr/bin/env python3` shebang。
如果模块加载失败，脚本仍会按协议向 stdout 输出 `{"type":"error",...}` 并以 1 退出。

---

## 3. 快速开始

以下 PowerShell 示例使用仓库内合法的 Debian 13.8 netinst torrent 与 XIU2 tracker 列表，
输出目录放在临时目录，避免污染仓库：

```powershell
$root  = "E:\我的项目\网盘管理V10"
$legal = "$root\出\会员限速研究\p2p_lab\legal_torrent"

# 1) .torrent + 140 个 tracker，下载 12 秒看 meta/status，Ctrl+C 优雅停止
python "$root\tools\bt\libtorrent_core.py" `
  --source "$legal\debian-13.8.0-amd64-netinst.iso.torrent" `
  --save-dir "$env:TEMP\wp-bt-debian" `
  --trackers-file "$legal\xiu2_all.txt" `
  --listen-port 39800 --max-peers 200 `
  --download-limit-bps 0 --upload-limit-bps 0 `
  --seed-time-min 0 --metadata-timeout 120 --interval-ms 500
```

```powershell
# 2) magnet + tracker 文件（metadata 就绪前只有 status，total=0、state=downloading_metadata）
python "$root\tools\bt\libtorrent_core.py" `
  --source "magnet:?xt=urn:btih:e75a1a6b922815d64cfa9b8904208d3a85143495&dn=debian-13.8.0-amd64-netinst.iso" `
  --save-dir "$env:TEMP\wp-bt-magnet" `
  --trackers-file "$legal\xiu2_all.txt" `
  --metadata-timeout 120 --interval-ms 500
```

```powershell
# 3) Web Seed（可重复 --web-seed；目录 URL 以 / 结尾，单文件 URL 直接指向文件）
python "$root\tools\bt\libtorrent_core.py" `
  --source "$root\出\会员限速研究\p2p_lab\payload.torrent" `
  --save-dir "$env:TEMP\wp-bt-webseed" `
  --web-seed "http://127.0.0.1:39990/payload.bin" `
  --disable-dht --disable-lsd --interval-ms 500

# 4) 完成后继续做种 5 分钟（收到 done 后父进程可提前终止；不终止则 5 分钟后自行 exit 0）
python "$root\tools\bt\libtorrent_core.py" --source "<magnet 或 .torrent>" --save-dir "<目录>" --seed-time-min 5

# 5) 帮助
python "$root\tools\bt\libtorrent_core.py" --help
```

`--help` 是唯一向 stdout 输出非 JSON 内容的模式（标准 argparse 帮助，退出码 0）。其余情况
stdout 严格为 JSON Lines。

---

## 4. 命令行参数

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--source <magnet 或 .torrent 路径>` | 必填 | `magnet:?xt=...` 链接，或本地 `.torrent` 文件路径（也接受相对路径）。不支持直接给 HTTP(S) URL。 |
| `--save-dir <dir>` | 必填 | 保存根目录；不存在时递归创建；JSON 中输出其绝对路径。 |
| `--trackers-file <txt>` | 无 | tracker 列表文件，逐行读取；空行、`#` 开头行忽略；仅保留 `http://` / `https://` / `udp://`，`ws://`/`wss://` 跳过并在 stderr 计数。 |
| `--listen-port <port>` | `39800` | 监听 `0.0.0.0:<port>`（IPv4；如需 IPv6 需改代码里的 `listen_interfaces`）。 |
| `--max-peers <n>` | `200` | 该 torrent 的最大 peer 连接数；同时写入 `add_torrent_params.max_connections` 与会话 `connections_limit`。必须 ≥ 1。 |
| `--download-limit-bps <bps>` | `0` | 下载限速，**字节/秒**；`0` = 不限。写入会话 `download_rate_limit`。 |
| `--upload-limit-bps <bps>` | `0` | 上传限速，**字节/秒**；`0` = 不限。写入会话 `upload_rate_limit`。 |
| `--seed-time-min <min>` | `0` | 完成后继续做种的分钟数；`0` = 输出 `done` 后立即退出；`>0` = 完成即输出 `done`，进程继续做种 N 分钟再退出 0。接受小数（如 `0.05` = 3 秒，便于测试）。必须 ≥ 0。 |
| `--metadata-timeout <sec>` | `120` | **仅 magnet**：从进程开始执行起，等待 metadata 的秒数；超时输出 `error` 并退出 1。不限制总下载时长。必须 > 0。 |
| `--interval-ms <ms>` | `500` | `status` 行的输出间隔（毫秒），必须 ≥ 10。 |
| `--web-seed <URL>` | 无 | 追加 Web Seed（HTTP/HTTPS）；可重复指定多次。与 torrent/magnet 内嵌的 web seed 合并、去重。 |
| `--disable-dht` | 关 | 禁用 DHT（默认启用）。 |
| `--disable-lsd` | 关 | 禁用 LSD 本地服务发现（默认启用）。 |
| `--disable-pex` | 关 | 禁用 PEX（默认启用）。 |

参数解析或校验失败（缺必填项、端口越界、负数限速、非法 `--web-seed` 协议、`--interval-ms`
过小等）时，不打印 argparse 用法，而是向 stdout 输出一行 `{"type":"error","message":"参数错误: ..."}`
并以退出码 1 结束（`--help` 仍正常输出帮助）。

---

## 5. 默认行为与 libtorrent 设置

`session_params.settings` 里显式设置的键（其余保持 libtorrent 默认）：

| 设置 | 值 | 说明 |
| --- | --- | --- |
| `listen_interfaces` | `0.0.0.0:<listen-port>` | 仅 IPv4 监听。 |
| `enable_dht` | `not --disable-dht` | 默认开；禁用时同时加 torrent flag `disable_dht`。 |
| `enable_lsd` | `not --disable-lsd` | 默认开；禁用时同时加 torrent flag `disable_lsd`。 |
| PEX | torrent flag `disable_pex`（`--disable-pex` 时） | 默认开。libtorrent 无会话级 PEX 开关，走 per-torrent flag。 |
| `enable_upnp` / `enable_natpmp` | `False` / `False` | **不自动改路由**，不做端口映射。 |
| `allow_multiple_connections_per_ip` | `True` | 按设计要求打开（libtorrent 默认 false）。 |
| `alert_mask` | `0` | 不订阅 alert 队列；状态全部通过 `handle.status()` 轮询。 |
| `download_rate_limit` / `upload_rate_limit` | 对应 CLI 值（0=不限） | 单位字节/秒。 |
| `ignore_limits_on_local_network` | `False` | **相对 libtorrent 默认值（true）的调整**：让限速对本机/局域网 peer、Web Seed 也生效，便于本机 seeder 实验。实测见 §11.6。 |
| `announce_to_all_tiers` | `True` | 每个 tier 都 announce 一个 tracker；配合「文件里每个 tracker 一个 tier」使 140 个 tracker 都真正被使用（见 §7）。 |
| `connections_limit` | `--max-peers` | 与 `add_torrent_params.max_connections` 一致。 |
| `stop_tracker_timeout` | `0` | 退出/移除 torrent 时不逐个向 tracker 发 `stopped` 并等超时，保证优雅退出迅速。 |

`add_torrent_params` / torrent flags：

- 清掉默认的 `paused` 与 `auto_managed`（libtorrent 2.1.3.0 的 `add_torrent_params()` 默认
  flags 为 `0x560b8`，包含这两个位；不清掉 torrent 不会开始传输）。清掉后默认 flags 为
  `0x56088`。
- `--disable-dht/lsd/pex` 分别 OR 上 `torrent_flags.disable_dht/disable_lsd/disable_pex`
  （三者都禁用时为 `0x3d6088`）。
- `params.save_path = abspath(save_dir)`、`params.max_connections = --max-peers`、
  `params.ti`（`.torrent`）或 `lt.parse_magnet_uri()` 返回的 params（magnet）。
- 不使用 `upload_mode`、`seed_mode`、`super_seeding`；全部文件都下载（无 file priority）。
- 存储使用 libtorrent 默认（sparse）；不做 `.fastresume`/resume 持久化，也不写额外状态文件。
  已存在的数据会被校验：`checking_files` → `seeding`（实测见 §11.7），不会因为有旧文件就跳过校验。
- 端口被占用时保留 libtorrent 默认 `listen_system_port_fallback=true`（系统另选端口）；
  stderr 日志里的 `实际端口` 会显示最终值。若需要严格失败请告知或改该设置。
- 未设置代理、IP 过滤、文件优先级、分享率、磁盘缓存策略；加解密策略保持 libtorrent 默认
  （允许加密，不强制）。

---

## 6. stdout JSON 协议（JSON Lines）

每行一个完整 JSON 对象，行尾 `\n`，每次写完立即 `flush`。使用 `ensure_ascii=True` 的紧凑
JSON，所以协议输出是纯 ASCII，不受 Windows 控制台/管道代码页影响；非 ASCII 字符以 `\uXXXX`
转义（JSON 解析后即原文）。诊断日志全部在 stderr，以 `[bt-sidecar] ` 开头。

单位约定：`total` / `done` / `size` 为字节；`rate` 为字节/秒；`progress` 为 0..1 的小数；
`elapsed_s` 为秒（3 位小数）。`save_path` 是绝对路径；`files[].path` 是**相对 `save_path`**
的路径，统一用 `/` 分隔。

### 6.1 `meta` — 元数据就绪（每个任务仅一次）

`.torrent` 在添加后第一个循环立即输出；magnet 在 `has_metadata` 为真后输出。第一条 `status`
紧随 `meta` 之后输出。

```json
{"type":"meta","name":"debian-13.8.0-amd64-netinst.iso","total":794820608,"save_path":"C:\\Users\\xugul\\AppData\\Local\\Temp\\wp-bt-test\\dl-final-debian","files":[{"path":"debian-13.8.0-amd64-netinst.iso","size":794820608}]}
```

多文件 torrent（实测本地 Web Seed 两文件 torrent）：

```json
{"type":"meta","name":"mytorrent","total":1000000,"save_path":"C:\\Users\\xugul\\AppData\\Local\\Temp\\wp-bt-test\\dl-multi","files":[{"path":"mytorrent/a.txt","size":300000},{"path":"mytorrent/sub/b.bin","size":700000}]}
```

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `name` | string | `torrent_info.name()`（单文件为文件名，多文件为根目录名）。 |
| `total` | int | 上报文件大小之和（字节）。`done` 与其口径一致。 |
| `save_path` | string | `--save-dir` 的绝对路径。 |
| `files` | array | `{path, size}`；`path` 相对 `save_path`，见下方「路径口径」。 |

**路径口径（重要，联调必读）**

libtorrent 2.1.3.0 的 `ti.layout().file_path(i)` 已经是**相对 `save_path`** 的路径：

- 单文件 torrent：`payload.bin` → 落盘 `<save-dir>/payload.bin`；
- 多文件 torrent：`mytorrent/a.txt`、`mytorrent/sub/b.bin` → 落盘
  `<save-dir>/mytorrent/a.txt`、`<save-dir>/mytorrent/sub/b.bin`（**路径里已经带 torrent
  根目录名**）。

已用本地两文件 torrent 经 Web Seed 真实下载并逐字节校验：`meta`/`done` 上报
`mytorrent/a.txt`，磁盘实际位置就是 `<save-dir>/mytorrent/a.txt`。因此 **Rust 侧直接
`save_path.join(file.path)` 即可，不要再拼一次 `name`**。

另外，v2 对齐用的 pad 文件（`file_storage.flag_pad_file`）会从 `files` 中过滤掉，不计入
`total`；`--save-dir` 内除 `files` 外不应依赖其他文件。

### 6.2 `status` — 周期状态（每 `--interval-ms` 一行）

```json
{"type":"status","progress":0.001793,"total":794820608,"done":1425408,"rate":159542,"peers":9,"seeds":2,"state":"downloading"}
```

（实际输出里同一字段的数值会随时间变化。）

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `progress` | float | `torrent_status.progress`，已 clamp 到 0..1，保留 6 位小数。 |
| `total` | int | 元数据就绪后 = `meta.total`；magnet 拿到元数据前 = `torrent_status.total`（实测为 0）。 |
| `done` | int | `torrent_status.total_done`，并 clamp 到 `[0, total]`（`total>0` 时）。 |
| `rate` | int | `torrent_status.download_payload_rate`（字节/秒，下载 payload；Web Seed 流量也计入）。 |
| `peers` | int | `torrent_status.num_peers`（实测 Web Seed 连接也会被 libtorrent 计入，见 §11.6）。 |
| `seeds` | int | `torrent_status.num_seeds`。 |
| `state` | string | libtorrent 状态名，映射自 `torrent_status.state`：`queued_for_checking` / `checking_files` / `downloading_metadata` / `downloading` / `finished` / `seeding` / `allocating` / `checking_resume_data`。实测出现过 `downloading_metadata`、`checking_resume_data`、`checking_files`、`downloading`、`seeding`。 |

- 第一条 `status` 在添加 torrent 后立即输出（`.torrent` 紧跟在 `meta` 后；magnet 在
  `meta` 之前就有 `status`，此时 `total=0`、`progress=0.0`、`state=downloading_metadata`），
  之后大约每 `--interval-ms` 输出一条（实际抖动约 ±0.1s，由轮询粒度决定）。
- `--interval-ms` 很小时（如 10）输出会非常密集，父子管道注意消费速度。

### 6.3 `done` — 完成（每个任务仅一次）

```json
{"type":"done","save_path":"C:\\Users\\xugul\\AppData\\Local\\Temp\\wp-bt-test\\dl-multi","files":[{"path":"mytorrent/a.txt","size":300000},{"path":"mytorrent/sub/b.bin","size":700000}],"elapsed_s":0.129}
```

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `save_path` | string | 与 `meta.save_path` 相同。 |
| `files` | array | 与 `meta.files` 相同，相对 `save_path`。 |
| `elapsed_s` | float | 从 `run()` 开始（已含目录准备、tracker 读取、校验/下载时间；不含 Python 启动与 import 时间）到检测到完成的秒数，3 位小数。 |

完成判定：`torrent_status.is_seeding` 为真，或 `progress >= 1 - 1e-9` 且
`total_wanted_done >= total_wanted > 0`。输出 `done` 前会先输出一条 `progress=1.0` 的
`status`（若本 tick 已输出过则复用该条）。

**`--seed-time-min` 语义**

- `0`：输出 `done` 后立即清理 torrent 并 `exit 0`（不再继续做种）。这是默认值。
- `>0`：完成时**立即**输出 `done`（只此一次），随后进程继续存活并每 `--interval-ms`
  继续输出 `state=seeding`、`progress=1.0` 的 `status`，做种满 N 分钟后 `exit 0`；
  不会再有第二个 `done`。父进程收到 `done` 后可以立即终止子进程（Windows 上
  `Child::kill()` 强制结束即可；sidecar 从不删除已下载数据），也可以按设置让它自然到期退出。

### 6.4 `error` — 失败

```json
{"type":"error","message":"获取元数据超时: 1.5 秒内未收到 metadata（magnet）"}
```

（上面的中文在真实 stdout 中会以 `\uXXXX` 转义出现；解析 JSON 后即原文。）

失败时输出一行 `error` 并以退出码 1 结束。覆盖：

- 参数错误（缺参数、非法值、非法 `--web-seed`）；
- `--source` 不存在/不是文件/不是合法 `.torrent`/无法解析的 magnet；
- `--trackers-file` 无法读取；
- 无法创建 `--save-dir` / 会话创建失败 / `add_torrent` 失败；
- magnet 在 `--metadata-timeout` 内没有拿到元数据；
- 运行中的致命 torrent 错误（`status.errc` 非 0）或 handle 失效；
- 其它未预期异常（兜底捕获，输出 `未预期错误: ...`）。

在错误之前的正常 `status` 行可能已经输出（例如 metadata 超时前会有若干
`downloading_metadata` 状态）；解析端应以最后/任意 `error` 行判定失败。

### 6.5 事件顺序、退出码与信号

| 场景 | stdout 顺序 | 退出码 | 已下载文件 |
| --- | --- | --- | --- |
| `.torrent`，seed-time=0 | `meta` → `status`* → `done` | 0 | 保留 |
| magnet，seed-time=0 | `status`*(downloading_metadata) → `meta` → `status`* → `done` | 0 | 保留 |
| 任意来源，seed-time>0 | 同上，`done` 后继续 `status`*(seeding) 满 N 分钟 | 0 | 保留 |
| 失败 | 可能已有 `status`* → `error` | 1 | 保留已写入部分 |
| SIGTERM / SIGINT / SIGBREAK / Ctrl+C | 可能已有 `status`*，**无 `done`、无 `error`** | 0 | 保留（不删除） |
| 父进程关闭 stdout 管道 | 停止写入，无 `error` | 0 | 保留 |

- 信号处理只置位，主循环在 ≤0.1s 的轮询点退出；`finally` 里只做
  `session.remove_torrent(handle)`（**不传删除文件的选项**）。
- 退出时会话不发送 tracker `stopped`（`stop_tracker_timeout=0`），所以不会因为 140 个
  tracker 卡住退出。
- Windows 上 Rust `Child::kill()` / `taskkill /F` 是强制终止，不经过信号处理；文件同样保留
  （libtorrent 每完成一个 piece 即写盘校验，`done` 之后再终止是安全的）。若要“优雅”，
  可在 `done` 后等待其自行退出（seed-time=0 时通常几十毫秒内退出）。
- `done` 之后的 `status`（做种阶段）是正常心跳，不代表重复完成；只有一条 `done`。

---

## 7. tracker 处理

### 7.1 文件解析

`--trackers-file` 按 UTF-8（带 BOM 兼容）逐行读取：

- `strip()` 后为空或 `#` 开头 → 忽略；行内仅取第一个空白分隔 token（容忍行尾 `#` 注释）；
- 仅接受 `http://`、`https://`、`udp://`；`ws://`、`wss://` 以及其它协议计入 skipped，
  写 stderr，不加入；
- 完全相同的 URL 去重（保持文件顺序）。

实测 `xiu2_all.txt`：141 行 URL（30 http + 25 https + 85 udp + 1 wss）→ **140 个可用
tracker** + 1 个 wss 跳过；stderr：
`trackers 文件中有 1 行不受支持（仅支持 http/https/udp，ws/wss 等已跳过）`。

### 7.2 `.torrent`

- 加载 `ti = lt.torrent_info(path)`，读取内嵌 trackers（`ti.trackers()`，元素带
  `.url`/`.tier`）。
- 文件里的每个新 tracker 在 `session.add_torrent()` **之前**调用
  `ti.add_tracker(url, tier)`；tier = 现有最大 tier + 1 起逐个递增；与内嵌 URL 重复的跳过。
  实测 Debian：内嵌 1 个（tier 0）+ 文件 140 个（tier 1..140）→ `handle.trackers()` 141 个。
- `ti.trackers()` 在 2.1 绑定里有 DeprecationWarning（已屏蔽），仍可正常用；加 tracker 用
  的是非弃用的 `ti.add_tracker(url, tier)`。

### 7.3 magnet

- `params = lt.parse_magnet_uri(source)`；把内嵌 trackers（受支持协议）放进
  `params.trackers`，对应 tier 放进 `params.tracker_tiers`；文件里的新 tracker 追加在
  后面、tier 继续递增；然后 `session.add_torrent(params)`。
- metadata 就绪后核对 `handle.trackers()`，缺的用
  `handle.add_tracker({"url": url, "tier": tier})` 补加。
  **API 实测**：2.1.3.0 的 `handle.trackers()` 返回 `list[dict]`（key 为 `url`/`tier` 等），
  不是带 `.url` 属性的对象；`handle.add_tracker` 也只接受 dict（`AnnounceEntrydict`），
  不是 `(url, tier)` 位置参数。代码对两种形态都做了兼容。
- 实测 Debian magnet + xiu2：内嵌 1 + 文件 140 = `handle.trackers()` 141，metadata 在约
  2–3 秒内拿到（DHT + trackers 同时工作）。

### 7.4 tier 与 announce 策略

文件里的每个 tracker 各占一个新 tier（顺序递增），并设 `announce_to_all_tiers=True`：
libtorrent 会对每个 tier 各 announce 一个 tracker，因此 140 个文件 tracker 都会真正被
announce。若保持默认 `False`，libtorrent 只会用第一个可用的 tier，xiu2 列表的其余 tracker
基本不会生效。同一 tier 内仍遵循 libtorrent 默认（`announce_to_all_trackers=False`）。
不做 scrape、不设置 tracker login、不强制 reannounce。

---

## 8. Web Seed 处理（API 实测）

任务描述里提到 `url_seeds` 可能是 `[(url, tier)]`；**在本机 libtorrent 2.1.3.0 的 Python
绑定里实测不是这样**：

```python
params.url_seeds = [("http://x/", 0)]
# TypeError: No registered converter was able to produce a C++ rvalue of type
#   std::basic_string<...> from this Python object of type tuple
params.url_seeds = ["http://x/"]            # ✅ 正确：list[str]
```

- `add_torrent_params.url_seeds` 只接受 `list[str]`，tier 无法通过该属性指定（默认 tier 0）。
  因此 `--web-seed` 的每个 URL 作为一个字符串追加；不伪造 tuple。
- `.torrent`：在 `add_torrent` 前 `params.url_seeds = 已有 + 新增`。已内嵌的 `ti.web_seeds()`
  会保留（未设置 `override_web_seeds` flag），新 URL 与之合并。实测 Debian（内嵌 2 个
  cdimage 镜像）+ 追加 2 个 → `handle.url_seeds()` 返回 4 个；只追加时 2+1=3。
- magnet：`parse_magnet_uri` 会把 `ws=` 参数解析进 `params.url_seeds`；`--web-seed` 追加到
  其后。实测 Debian magnet 带 2 个内嵌 `ws=`，新增 0 → handle 中 2 个。
- metadata 就绪后核对 `handle.url_seeds()`（返回 `list[str]`），缺的用
  `handle.add_url_seed(url)` 补加（该 handle 方法只收 URL 字符串）。
- `--web-seed` 只允许 `http://` / `https://`，按出现顺序去重；在 `.torrent` 中已内嵌的 URL
  不重复添加。

**本地 Web Seed 验证**

- 两文件 torrent（根目录 `mytorrent`，`a.txt` 300000 字节、`sub/b.bin` 700000 字节），
  以 `--web-seed http://127.0.0.1:39988/` 提供（目录 URL）；libtorrent 依次请求
  `/mytorrent/a.txt`、`/mytorrent/sub/b.bin`，0.13s 完成；`done` 后逐文件 SHA1 与源一致。
- 32MB 单文件 `payload.torrent`，`--web-seed http://127.0.0.1:39990/payload.bin`（直接文件
  URL，本地服务支持 HTTP Range）：0.13s 完成，SHA1 与 `payload.bin` 一致。

> 测试提示：Python 自带 `python -m http.server` **不实现 Range 请求**，小文件（上面的
> 300KB/700KB）能下完，但 32MB 单文件会被 libtorrent 中止重试（日志里是 GET 200 后连接被
> reset，进度始终 0）。改用支持 `Range`/`206 Content-Range` 的 HTTP 服务即成功。这是
> 测试用 HTTP 服务的限制，不是 sidecar 或 libtorrent 的 Web Seed 功能问题；真实 Web Seed
> CDN 通常都支持 Range。

---

## 9. 给 Rust `BtManager` 的集成约定

1. **启动**：每个任务 spawn 一个
   `python <repo>\tools\bt\libtorrent_core.py --source ... --save-dir ... [其它参数]`。
   用参数数组传参（magnet/路径/中文不要经过 shell 引号拼接）。工作目录任意均可（脚本不依赖 cwd）。
2. **消费 stdout**：按行读取（`BufReader::lines()`），每行 `serde_json::from_str`；按 `type`
   分发 `meta` / `status` / `done` / `error`。字段与本 README §6 完全一致，没有额外字段。
   `--help` 不应在正常任务中使用。
3. **stderr**：独立线程/管道收集并写日志；不要混入 JSON 解析。日志行以 `[bt-sidecar] `
   开头，包括 tracker/web seed 数量、实际监听端口、元数据就绪、完成、清理耗时（≥0.2s 才打印）、
   错误原因。
4. **路径**：`PathBuf::from(done.save_path).join(&file.path)` 即最终文件路径（`file.path`
   使用 `/`，Windows 可直接 join）；多文件时不要再加一次 `meta.name`。
5. **完成**：收到 `done` 即任务完成。`--seed-time-min 0`（默认）时子进程会在随后自行
   exit 0；`>0` 时会继续存活并输出 `seeding` 状态，是否立即 kill 由 root 决定。
6. **取消**：root 可直接 kill 子进程；sidecar 不会删任何已下载文件。能发信号时
   SIGTERM/SIGINT/CTRL_BREAK 会以 exit 0 干净退出、不输出 `done`/`error`。因此「exit 0 但
   没有 done」应视为被取消/中断；「exit 1 + error 行」为失败；「exit 1 且没有 error 行」
   通常是强制终止（被 kill）或解释器/依赖级崩溃。
7. **超时**：`--metadata-timeout` 只负责 magnet 拿元数据；没有总下载超时、也没有
   stall/无进度超时，需由 root 根据 `status` 自行判断或取消。若 root 需要，可后续增加
   `--idle-timeout`（本任务未要求，未实现）。
8. **端口**：默认 39800；如并发多个任务，为每个任务分配不同 `--listen-port`（或被占时由
   libtorrent 自动回退，实际端口见 stderr）。
9. **字符编码**：stdout 为纯 ASCII JSON（`\uXXXX` 转义）；stderr 为 UTF-8；按 UTF-8 读取即可。
10. **并发/文件锁**：同一 `save-dir` 不要同时跑两个任务（libtorrent 无跨进程锁）；由 root 保证。

---

## 10. 与 qBittorrent 的参数/功能对应

| 本脚本 | qBittorrent 对应（大致） | 备注 |
| --- | --- | --- |
| `--source` | 「添加 Torrent 文件 / 添加 Torrent 链接」 | 支持 `.torrent` 与 `magnet:`；不支持 HTTP `.torrent` URL。 |
| `--save-dir` | 选项→下载→默认保存路径 / 添加时保存路径 | 必须已存在或自动创建；JSON 输出绝对路径。 |
| `--trackers-file` | 选项→BitTorrent→自动添加 trackers / 手动编辑 trackers | 追加到内嵌 trackers；每个 tracker 一个 tier；`ws` 跳过。 |
| `--web-seed` | 添加 torrent 时的「Web 种子 / HTTP 源」 | 合并内嵌 `url_seeds`；可重复。 |
| `--listen-port` | 选项→连接→监听端口 | 绑定 `0.0.0.0:<port>`（IPv4）。 |
| `--max-peers` | 每 torrent 最大连接数 / 连接数限制 | 同时设置 per-torrent 与会话上限（单 torrent）。 |
| `--download-limit-bps`、`--upload-limit-bps` | 选项→速度→全局下载/上传速度限制 | 只有全局一组；0=不限；字节/秒（qBittorrent UI 常显示 KiB/s，换算 ×1024）。 |
| `--seed-time-min` | 选项→BitTorrent→做种时间限制（分钟） | 只按时间；0=完成即停；>0=done 后继续做种 N 分钟；无分享率条件。 |
| `--metadata-timeout` | 磁力链获取元数据的内部超时/重试 | qBittorrent 不直接暴露；本脚本为单值硬超时，超时即 error + exit 1。 |
| `--interval-ms` | 无直接对应（UI 刷新/状态轮询） | 仅控制 sidecar 向 root 推 `status` 的频率。 |
| `--disable-dht` / `--disable-lsd` / `--disable-pex` | 选项→BitTorrent→启用 DHT / 启用本地 Peer 发现 / 启用 Peer 交换 | 默认全开（与 qBittorrent 默认一致）。 |
| UPnP / NAT-PMP 固定关闭 | 选项→连接→使用 UPnP/NAT-PMP 端口转发（关闭） | 不自动改路由。 |
| `allow_multiple_connections_per_ip=True` | libtorrent 同名设置（qBittorrent 高级选项/对应自同一内核） | 按本任务要求强制 `True`（libtorrent 默认 false）。 |
| `announce_to_all_tiers=True` | 「向所有 tier 的 tracker 发送 announce」类选项 | 为了让多 tracker 文件生效而打开；libtorrent 默认 false。 |
| `ignore_limits_on_local_network=False` | 「是否对本地网络 peer 限速」类选项 | libtorrent 默认 true（不限本机/LAN）；本脚本设为 false，便于本地限速实验。 |
| `alert_mask=0`、`stop_tracker_timeout=0` | 无 UI / 退出时停止通知 | sidecar 特化设置。 |

未提供、也不在本次范围内的 qBittorrent 功能：GUI/WebUI、RSS、分类/标签、队列调度、
分享率限制、做种数限制、计划限速、每 torrent 限速、IP 过滤、代理、端口映射、
文件优先级/选择性下载、.fastresume/会话恢复、tracker 登录/抓取、磁盘缓存与 I/O 高级选项。

---

## 11. 实际验证（2026-12-21，本机）

所有测试均在最终代码上重新跑过；测试脚本、临时 torrent、临时下载目录与本地 HTTP 服务都放在
`%TEMP%\wp-bt-test`，测试后已清理，未写入仓库其它文件。实际下载的 Debian 分片在测试目录中
已删除（未下载完整 758MB）。

### 11.1 `--help`

```powershell
python tools\bt\libtorrent_core.py --help
```

退出码 0，列出全部 14 个选项（source/save-dir/trackers-file/listen-port/max-peers/
download-limit-bps/upload-limit-bps/seed-time-min/metadata-timeout/interval-ms/web-seed/
disable-dht/disable-lsd/disable-pex）以及 `-h`。

### 11.2 Debian `.torrent` + `xiu2_all.txt`（真实网络，10 秒）

```powershell
python tools\bt\libtorrent_core.py `
  --source "...\debian-13.8.0-amd64-netinst.iso.torrent" `
  --save-dir "$env:TEMP\wp-bt-test\dl-final-debian" `
  --trackers-file "...\xiu2_all.txt" `
  --listen-port 39800 --max-peers 200 --download-limit-bps 0 --upload-limit-bps 0 `
  --seed-time-min 0 --metadata-timeout 120 --interval-ms 500
```

运行约 10 秒后发送 CTRL_BREAK（Windows 的“优雅中断”；harness 记录到退出码 0）。结果：

- stdout 共 **21 行 JSON**：1 行 `meta` + 20 行 `status`（500ms 一条），没有 error。
- `meta` 第一行：`name=debian-13.8.0-amd64-netinst.iso`、`total=794820608`、
  `files=[{"path":"debian-13.8.0-amd64-netinst.iso","size":794820608}]`。
- 网络实际连上 peer 并开始下载：`peers` 最高 19、`seeds` 最高 2、`rate` 最高 159542 B/s、
  `progress` 最高 0.001793（1425408 字节），`state=downloading`。
- stderr 关键行：

```text
[bt-sidecar] trackers 文件中有 1 行不受支持（仅支持 http/https/udp，ws/wss 等已跳过）
[bt-sidecar] .torrent 内已有 1 个 tracker，从文件追加 140 个（tier 各自递增）
[bt-sidecar] .torrent 内已有 2 个 web seed，新增 0 个
[bt-sidecar] 会话已启动: listen=0.0.0.0:39800 (实际端口 39800), max_peers=200, dht=on, lsd=on, pex=on, upnp=off, natpmp=off, limits(rx/tx)=0/0 B/s
[bt-sidecar] 元数据就绪: name=debian-13.8.0-amd64-netinst.iso, total=794820608 bytes, files=1
[bt-sidecar] handle 就绪: trackers=141, url_seeds=2
[bt-sidecar] 收到退出信号，优雅停止（保留已下载文件）
```

stdout 首尾（中间 status 省略）：

```json
{"type":"meta","name":"debian-13.8.0-amd64-netinst.iso","total":794820608,"save_path":"C:\\Users\\xugul\\AppData\\Local\\Temp\\wp-bt-test\\dl-final-debian","files":[{"path":"debian-13.8.0-amd64-netinst.iso","size":794820608}]}
{"type":"status","progress":0.0,"total":794820608,"done":0,"rate":0,"peers":0,"seeds":0,"state":"downloading"}
...
{"type":"status","progress":0.001607,"total":794820608,"done":1277952,"rate":159542,"peers":15,"seeds":2,"state":"downloading"}
{"type":"status","progress":0.001793,"total":794820608,"done":1425408,"rate":159542,"peers":9,"seeds":2,"state":"downloading"}
```

### 11.3 Debian magnet + `xiu2_all.txt`（真实网络，12 秒）

magnet 由 `lt.make_magnet_uri(lt.torrent_info(debian_torrent))` 生成（含 `tr=` 与两个
`ws=` 镜像），再传 `--trackers-file xiu2_all.txt`、`--metadata-timeout 120`、`--interval-ms 500`。

- stdout 共 **25 行**：前 6 条 `status` 是 `state=downloading_metadata`、`total=0`；
  第 7 行出现 `meta`（约 3 秒拿到元数据）；之后 `downloading` 状态继续。
- `meta` 与 `.torrent` 场景完全一致（`name`、`total=794820608`、单文件）。
- 后续 `peers` 最高 42、`seeds` 最高 5、`rate` 最高 659836 B/s、`progress` 最高 0.007091
  （5636096 字节）。
- stderr：`magnet 内嵌受支持 tracker 1 个，从文件追加 140 个（共 141 个...）`、
  `handle 就绪: trackers=141, url_seeds=2`；约 12 秒后 CTRL_BREAK，退出码 0。

节选：

```json
{"type":"status","progress":0.0,"total":0,"done":0,"rate":0,"peers":10,"seeds":0,"state":"downloading_metadata"}
{"type":"meta","name":"debian-13.8.0-amd64-netinst.iso","total":794820608,"save_path":"C:\\Users\\xugul\\AppData\\Local\\Temp\\wp-bt-test\\dl-final-magnet","files":[{"path":"debian-13.8.0-amd64-netinst.iso","size":794820608}]}
{"type":"status","progress":0.0,"total":794820608,"done":0,"rate":0,"peers":16,"seeds":3,"state":"downloading"}
...
{"type":"status","progress":0.007091,"total":794820608,"done":5636096,"rate":659836,"peers":20,"seeds":5,"state":"downloading"}
```

### 11.4 多文件 + 本地 Web Seed（完整下载到 `done`）

在 `%TEMP%\wp-bt-test` 手工构造一个两文件 torrent（`mytorrent/a.txt` 300000 字节、
`mytorrent/sub/b.bin` 700000 字节，piece 16KiB）并用本地 HTTP 目录（端口 39988）做 Web Seed：

```powershell
python tools\bt\libtorrent_core.py `
  --source "$env:TEMP\wp-bt-test\multi.torrent" `
  --save-dir "$env:TEMP\wp-bt-test\dl-multi" `
  --web-seed "http://127.0.0.1:39988/" `
  --listen-port 39814 --interval-ms 250 --disable-dht --disable-lsd --seed-time-min 0
```

- 退出码 0，耗时约 0.32s；stdout：`meta` → `status(downloading)` →
  `status(seeding, progress=1.0)` → `done`（`elapsed_s: 0.129`）。
- `done.files`：
  `[{"path":"mytorrent/a.txt","size":300000},{"path":"mytorrent/sub/b.bin","size":700000}]`。
- 磁盘实际文件：`<save-dir>\mytorrent\a.txt`（300000）与
  `<save-dir>\mytorrent\sub\b.bin`（700000），SHA1 与源一致（`390c17aa08dba8ae…`、
  `6efa7d51f0d94838…`）。验证了多文件路径口径与 web seed 落盘。
- stderr：`handle 就绪: trackers=0, url_seeds=1`、`下载完成，耗时 0.129s；seed-time-min=0，输出 done 后退出`。

### 11.5 32MB 单文件 Web Seed（Range HTTP 服务）

`payload.torrent`（v2，`payload.bin` 33554432 字节），
`--web-seed http://127.0.0.1:39990/payload.bin`，`--disable-dht --disable-lsd`：

- 退出码 0，stdout：`meta` → `status` → `status(seeding, progress=1.0)` →
  `done`（`elapsed_s: 0.131`）；磁盘 `payload.bin` 大小 33554432、SHA1 与源一致。
- 对比：同一个文件用不自带 Range 的 `python -m http.server` 做 Web Seed 时，libtorrent 的
  GET 收到 200 后主动断开、进度始终 0；换成支持 Range 的本地服务即成功（见 §8 测试提示）。

### 11.6 限速（`--download-limit-bps 250000`，1MB 本地 Web Seed）

同一两文件 torrent 加 `--download-limit-bps 250000`（250000 B/s）：

- 完整下载耗时 **7.669s**（不限速对照为 0.129s），`done.elapsed_s=7.669`；
  `rate` 多数处于 38–60KB/s（含 libtorrent 限速器启动阶段与最后的 burst 167591）。
  说明 `download_rate_limit` 生效，并且因为 `ignore_limits_on_local_network=False`，
  对回环地址上的 Web Seed 同样生效。
- 未单独做真实公网上传限速的吞吐测试；`upload_rate_limit` 以同样方式写入会话设置。
  注意 libtorrent 的限速是 token bucket + 慢启动，短时间小流量会有突发，不应期望瞬时严格等于上限。

### 11.7 `--seed-time-min 0.05`（=3 秒）：done 后继续做种

把完整的 32MB `payload.bin` 预先放进 save-dir，再对 `payload.torrent` 运行：

```powershell
python tools\bt\libtorrent_core.py `
  --source "...\payload.torrent" --save-dir "$env:TEMP\wp-bt-test\dl-seedcheck" `
  --listen-port 39816 --interval-ms 250 --disable-dht --disable-lsd --seed-time-min 0.05
```

结果：

- 启动后先校验已有文件：`meta` → `status(checking_files, progress=0)` →
  `status(seeding, progress=1.0, done=33554432)` → `done`（`elapsed_s: 0.256`）；
- `done` 之后又输出 10 条 `state=seeding, progress=1.0` 的 `status`，约 3 秒后自行退出 0
  （总耗时 3.45s）；`done` **只出现一次**；stderr 有 `继续做种 0.05 分钟...` 与
  `做种 0.05 分钟已满，退出`。
- 这同时验证了“已有完整数据也能完成 + seed-time>0 的行为”，无需真实做种 peer 连接。

### 11.8 magnet 元数据超时 → `error` + exit 1

```powershell
python tools\bt\libtorrent_core.py `
  --source "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=no-such-content" `
  --save-dir "$env:TEMP\wp-bt-test\dl-bogus" `
  --listen-port 39819 --metadata-timeout 1.5 --interval-ms 400 --disable-dht --disable-lsd
```

stdout 共 5 行：4 行 `status(state=downloading_metadata)` + 1 行
`{"type":"error","message":"获取元数据超时: 1.5 秒内未收到 metadata（magnet）"}`；
进程在 1.62s 后以退出码 1 结束。

### 11.9 启动/参数/输入错误

以下情况均输出**恰好一行** `{"type":"error","message":...}` 且退出码 1（实测）：

- 缺少必填参数（`the following arguments are required: --source, --save-dir`）；
- `--listen-port 99999`、`--interval-ms 1`、`--web-seed ftp://x` → `参数错误: ...`；
- 不存在的 `.torrent` 路径 → `torrent 文件不存在: ...`；
- `--source https://example.com/a.torrent` → 不支持直接下载 `.torrent` URL；
- 非法 `.torrent` 内容（not bencoded）→ `无法解析 .torrent 文件 ...: expected value ...`；
- 不存在的 `--trackers-file` → `无法读取 trackers 文件 ...`；
- 无 `xt` 的 magnet → `无法解析 magnet 链接: missing info-hash from URI`。

### 11.10 设置/标志的单元式断言

在 Python 中直接 import `libtorrent_core` 校验（非提交的临时脚本）：

- 默认 flags：`0x56088`，`paused=False`、`auto_managed=False`、三个 disable 位均为 0；
- `--disable-dht --disable-lsd --disable-pex`：flags `0x3d6088`，三个 disable 位均为 1；
- 会话 `get_settings()` 回读：`listen_interfaces=0.0.0.0:39824`、`enable_dht=True`、
  `enable_lsd=True`、`enable_upnp=False`、`enable_natpmp=False`、
  `allow_multiple_connections_per_ip=True`、`alert_mask=0`、`download_rate_limit=45678`、
  `upload_rate_limit=2345`、`ignore_limits_on_local_network=False`、
  `announce_to_all_tiers=True`、`connections_limit=123`、`stop_tracker_timeout=0`（示例值）；
- `xiu2_all.txt` 解析出 140 个受支持且互不重复的 tracker（无 ws）；合成样例中的注释/空行/
  BOM/行尾注释/重复/ws/非法行均按 §7.1 处理；
- 文件列表：Debian → 1 个文件 794820608；payload → 1 个文件 33554432；
  两文件 torrent → `mytorrent/a.txt` 300000 + `mytorrent/sub/b.bin` 700000，和均为 1000000。

### 11.11 信号与退出

- 真实 Debian 测试中发送 Windows `CTRL_BREAK_EVENT`（Python 信号 `SIGBREAK`）：退出码 0，
  stderr 有 `收到退出信号，优雅停止（保留已下载文件）`，无 `done`/`error`；已下载的部分文件保留。
- `finally` 里 `remove_torrent` 实测 <0.2s（没有触发 ≥0.2s 的清理耗时日志）。
- 未在 Linux/macOS 上实跑 SIGTERM；代码路径相同（`signal.SIGTERM` → 置位 → 主循环退出 0）。

---

## 12. 已知限制 / 注意事项

- 一个进程只处理一个 torrent；不存在多任务管理 API。
- 无 resume 数据持久化：重启会重新校验已有文件；如果目录里有同名但不同内容的文件，会被
  libtorrent 覆盖或重新下载；启动前请确认 save-dir 空间与内容。
- 不删除任何用户文件（即使取消/失败）；未完成的 `.part`/稀疏文件可能留在 save-dir，由调用方清理。
- `--web-seed`、magnet 的 `ws=` 属于 HTTP(S) Web Seed；`ws://`/`wss://` 作为 **tracker** 被跳过。
- 监听仅 IPv4；没有代理/IP 过滤/端口映射；需要这些时得改代码或扩展 CLI（本次任务未要求）。
- 限速为 token bucket 行为；本脚本为了让本地实验可见，把 `ignore_limits_on_local_network`
  设为 false（与 libtorrent 默认不同，已在上文标注）。
- `peers`/`seeds` 直接取 libtorrent 字段；Web Seed 连接也可能计入 `peers`（实测下载 Web Seed 时
  `peers=1, seeds=1`），并不严格等于“BitTorrent 对等节点数”。
- `elapsed_s` 不含 Python 解释器启动/libtorrent 导入时间；`--metadata-timeout` 从 `run()` 开始计时。
- 未做长时间（>10 秒级别真实下载/做种、>1MB 限速）耐久测试；本地完整下载、32MB Web Seed、
  10 秒真实公网 Debian 下载/12 秒 magnet 均已通过。
- `--help` 的说明文字为中文；stdout JSON 为 ASCII 转义，不受编码影响。
- 测试使用的 `xiu2_all.txt` 是公开第三方列表，tracker 可用性随时间变化；本次 140 个中实际
  连上并产生 peer 的只是其中一部分（另有 DHT 贡献；未逐一统计）。
- 仅 Windows 11 + Python 3.13.1 + libtorrent 2.1.3.0 实测；其它平台/版本未验证。

---

## 13. 合法性与 EULA 提醒

- 本工具只应处理**你拥有版权、已获授权，或属于开放许可/公有领域**的内容（例如 Debian 官方
  netinst 镜像，受 Debian 项目许可与商标条款约束；CC 许可作品等）。
- 不要用它下载、上传或分享侵权内容，也不要用于规避 DRM、付费墙、会员/带宽限制或违反
  你与 ISP、网站、tracker 之间的条款。公开 tracker 与 DHT 会暴露你的 IP；是否合规由使用者自负。
- `xiu2_all.txt` 等 tracker 列表来自第三方公开项目，本仓库不保证其可用性、安全性或合法性；
  使用前请遵守来源项目的条款。tracker 可能记录 IP/客户端信息。
- 本脚本自身不附带 libtorrent 二进制、不包含 qBittorrent 代码；安装/使用 libtorrent
  （BSD-3-Clause 等）与 Python 须遵守各自许可证。qBittorrent 的 EULA/许可不适用于本脚本。
- 软件按“现状”提供，不附带任何明示或默示担保；因使用造成的数据丢失、版权纠纷、账号或
  网络责任由使用者承担。
