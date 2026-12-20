# 合法替代与无界面 BT 集成（内容一致优先）

> 2026-12-21 新增；只处理**自己拥有、开放许可、明确授权**的内容。不提供公网搜索/版权不明副本，
> 不绕过百度极速下载券/SVIP，不接百度私有 `bcsp2p`。本项目原有 HTTP 直链/aria2 链路保持不变。

## 1. 功能总览

| 开关（设置 → 合法替代与内容一致） | 对应 `download.*` 配置 | 说明 |
|---|---|---|
| 内容一致优先 | `content_first`（默认开） | 下载/跨盘下载/BT 完成后计算 SHA-256、MD5、快速指纹；写 `<文件>.wpmeta.json`；追加 `数据/内容索引.jsonl`；BT 支持期望 SHA-256 严格校验 |
| 合法替代 1：官方开放镜像 / WebSeed | `legal_mirrors` + `mirror_urls` | `mirror_urls` 中 http(s) URL 作为 BT WebSeed（BEP19）传给 libtorrent；仅填你有权分发的镜像 |
| 合法替代 2：其他网盘同内容来源 | `legal_other_drives` | 策略开关：允许把已有的夸克/光鸭/迅雷适配作为合法来源；现有直链/跨盘能力保留（自动按 hash 跨盘匹配为后续规划） |
| 合法替代 5：IPFS / 内容寻址 | `legal_ipfs_webseed` + `ipfs_gateway` | `mirror_urls` 中 `ipfs://CID` 经网关转换为 HTTP WebSeed；需自己有 pin/合法副本，不搜索 CID |
| 合法替代 6：aria2 扩展 BT | `bt_aria2`（默认开） | `.torrent`/magnet 走 aria2c：`--bt-tracker`、`--bt-max-peers`、`--listen-port`、`--seed-time`、DHT/LPD/PEX；libtorrent 不可用时回退 |
| 合法替代 6：libtorrent 无界面核心 | `bt_libtorrent`（默认开） | qBittorrent 同款 libtorrent 内核的薄封装 sidecar（Python），优先于 aria2；无 Qt/GUI/WebUI |
| XIU2 Trackers 自动获取/更新 | `bt_trackers`、`bt_trackers_mode`、`bt_trackers_update_hours` | 从 XIU2/TrackersListCollection 的 `cf.trackerslist.com/{best,all}.txt` 获取，raw.githubusercontent / jsDelivr 回退，缓存到 `数据/工具/trackers`（best.txt/all.txt/meta.json/active.txt） |
| BT 参数 | `bt_max_peers`(200)、`bt_listen_port`(39800)、`bt_seed_time_min`(0)、`bt_python`、`ipfs_gateway` | 详见设置页 |

## 2. 传输页（BT 下载面板）

- 顶部新增「BT 下载（libtorrent 无界面核心 / aria2 扩展 · 仅合法自有或开放许可内容）」。
- 输入 `magnet:?xt=...` 或 `.torrent` **绝对路径** → 「＋ 添加 BT」；可选「期望 SHA-256（主文件）」。
- 任务行显示：名称、状态、进度条、速度、peers/seeds、引擎（libtorrent/aria2）、取消/播放/打开/移除。
- 完成后：
  - 主文件为媒体（mp4/mkv/webm/mp3…）时出现「▶ 播放」，调用现有播放器（libmpv）播放下载文件；
  - 「打开」打开主文件所在目录；
  - `content_first` 时显示「内容一致优先：SHA-256 … 已记录/校验」，并已写侧车与内容索引。
- 任务持久化：`数据/bt_tasks.json`；重启后未完成任务标为已取消（不自动跑未知 BT），已完成的保留。
- 目录：默认 `下载目录/BT/<任务id>/`；`--dir`/保存参数可指定。
- 设置页另有「⟳ 立即更新 XIU2 Trackers」按钮（后台更新，状态显示在设置页/传输页）。

## 3. CLI（便于脚本/验收）

```text
wp-cli [--data-dir <dir>] trackers-update          # 更新 XIU2 best/all → 数据/工具/trackers
wp-cli [--data-dir <dir>] trackers-show            # 查看缓存数量/meta
wp-cli [--data-dir <dir>] content-verify <文件> [--sha256 <期望>]   # 指纹/校验 + 写侧车/索引
wp-cli [--data-dir <dir>] bt-download <magnet|.torrent> [--dir <目录>] [--expected-sha256 <hex>] [--engine auto|libtorrent|aria2] [--timeout-sec N]
```

`--engine aria2` 强制走 aria2 BT；`--engine libtorrent` 强制无界面核心（Python + `pip install libtorrent`）；
`auto` 按设置：libtorrent 可用则用，否则回退 aria2。

## 4. 无界面核心：libtorrent 薄封装

- 脚本：[tools/bt/libtorrent_core.py](../tools/bt/libtorrent_core.py)（910 行；仅标准库 + `libtorrent`，Python 3.9+；编译时内嵌进 `wp-transfer`，运行期写到 `数据/工具/bt/libtorrent_core.py`）。
- 依赖：Python + `python -m pip install libtorrent`（本机实测 libtorrent 2.1.3.0 / Python 3.13）。设置里可填 Python 路径；环境变量 `WP_PYTHON` 也支持。
- 参数配齐：DHT、LSD、PEX、DHT bootstrap；`--trackers-file`（XIU2 列表，逐个 tier + `announce_to_all_tiers`）；`--max-peers`（connections_limit/peer limit）；`--listen-port`（0.0.0.0，端口占用自动回退）；`--download-limit-bps`/`--upload-limit-bps`（含回环生效）；`--seed-time-min`（0=完成即停）；`--web-seed`（BEP19）；`--metadata-timeout`（magnet）；`--disable-dht/lsd/pex`；UPnP/NAT-PMP 关闭。
- JSON 协议（stdout 逐行）：`meta`（name/total/save_path/files）、`status`（progress/total/done/rate/peers/seeds/state）、`done`（save_path/files/elapsed_s）、`error`（message）；`BtManager` 逐行解析。
- 详情见 [tools/bt/README.md](../tools/bt/README.md)。
- qBittorrent 的 GUI/WebUI **不在数据路径**；本实现直接用同一内核，无界面、无 Qt。实测同一合法 Debian ISO 在 02:42 qBit/03:04 纯核心/03:08 qBit 均受 swarm/时间波动影响（14.26 → 1.34 / 1.53MB/s），核心与完整客户端同时间段相当。

## 5. 内容一致优先（完整方案的最小落地）

1. **计算**：`wp_transfer::legal::fingerprint_file`（4MiB 缓冲；自定义纯 Rust SHA-256/MD5 + 头/尾/采样 quick SHA-256；完整读过 size 校验防边读边变）。
2. **侧车**：`<文件>.wpmeta.json`：size/sha256/md5/quick_sha256/path/source/verified_at。
3. **内容索引**：`数据/内容索引.jsonl`：每条 sha256/md5/quick_sha256/size/path/source/verified_at；同 sha256+path 幂等。
4. **下载后自动**：普通下载（`Download`）在 aria2 或内置下载成功后调用 `record_content_first`（失败即任务失败）；BT 任务在 `BtManager::verify_files` 中逐文件计算/写侧车/索引，主文件支持期望 SHA-256 严格比对（不一致判失败并保留错误文件供排查）。
5. **播放**：BT 完成后主文件若为媒体，传输页「▶ 播放」直接进播放器；普通下载的播放逻辑不变。
6. **边界**：不自动搜索公网副本；`mirror_urls` 只由用户填写；「其他网盘同内容」当前是策略开关，现有夸克/光鸭/迅雷直链与跨盘功能保持；自动跨盘 hash 匹配尚未实现（后续可在现有 `Drive::search` + `direct_link` 上做候选解析）。同一内容不同文件名需用哈希验证；BT infohash 改文件名会变（不要指望 tracker 自动搜索）。

## 6. 已做验证（2026-12-21）

- `cargo test -p wp-transfer --lib`：31 passed / 1 ignored（含 legal 8 项、bt 3 项、aria2 parse 等）。
- `wp-cli trackers-update`：真实拉取 `cf.trackerslist.com` → best 89 / all 141；缓存 `数据/工具/trackers`。
- `wp-cli content-verify payload.bin --sha256 ...`：指纹匹配、侧车/索引写入（SHA-256 `a45fe91b…`）。
- `wp-cli bt-download debian.torrent --engine libtorrent --timeout-sec 20`：真实 meta/status；`total=794820608`、进度 ~3.8%、cancel 正常（31.6MB 已下）。
- `wp-cli bt-download debian.torrent --engine aria2 --timeout-sec 20`：aria2 BT 成功解析 `CN:25 / SD:10`、cancel 正常。
- 本地合法 WebSeed 4MB：libtorrent sidecar 从本地 HTTP Range 源下载完成；`done`、4MB、SHA-256 `f1caf40f…`、`verified=true`、侧车/索引写入；`expected_sha256=000…` 正确判失败（不写 `verified`）。
- `cargo check -p wp-gui` 编译通过；`--page transfers --screenshot` 截图验证 BT 面板（完成行/进度/引擎/播放打开移除）；settings 页新增开关（源码编译；截图因页面长未滚到新段，UI 文案与字段已在设置页）。
- 未做：自动跨盘同内容解析、IPFS 实际喂给 libtorrent 的端到端（只做了 URL 展开单测）、多并发 BT 任务端口冲突压测、GUI 手动点击全链路（CLI 已覆盖核心）。

## 7. 安全/合法性提醒

- 只填自己拥有/开放许可/明确授权的 magnet/.torrent/mirror；不要用本功能下载版权不明副本。
- 公开 tracker/DHT 会暴露本机 IP；做种前确认内容可分发；`bt_seed_time_min>0` 才继续做种。
- `bt_trackers` 仅拉取 XIU2 公共列表（不搜索内容）；`mirror_urls`/`ipfs_gateway` 仅供你自备合法镜像/副本。
- 本功能不绕过百度券/SVIP；百度非会员仍受限速，不是本模块能解决的。
