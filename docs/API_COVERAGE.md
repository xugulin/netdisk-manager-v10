# API 覆盖矩阵（地毯式扫描结果）

> 扫描日期：2026-10-18。目的：把三家网盘**能用的接口全部摊开**，
> 对照本项目的 Rust 统一接口（`wp-drive::Drive`）标出「已实现 / 本次新增 / 未实现及原因」。
>
> 扫描方式：
> 1. 逐文件读三家 Python 适配器的 `核心/接口`、`核心/认证`、`核心/上传`、`核心/下载`、`核心/网络`；
> 2. 提取所有 URL 端点 + 公开函数签名；
> 3. 解析 `百度网盘适配器/_har/百度网盘_完整操作.har`：**95 个百度域名请求路径**（含网页版后台接口）；
> 4. 对照 V2 `v8_3/桥/后端_*.py` 的补丁与真机注释；
> 5. 逐项对照 Rust 适配器已实现的 trait 方法，得出差距。
>
> 图例：✅ 已实现并真机验证 / 🟡 已实现未真机验证 / 🔷 本次新增 / ❌ 不实现（附原因）

## 0. 统一能力矩阵（Rust `Drive` trait）

| 能力 | 百度 | 夸克 | 光鸭 | 本机/演示 |
|---|---|---|---|---|
| 扫码登录 / Cookie / 短信 / 令牌 | ✅扫码 ✅Cookie / — / — | ✅扫码 ✅Cookie / — / — | ✅扫码 ✅短信 ✅令牌 | — |
| 账号信息 / 容量 | ✅（Cookie 会话） | ✅ | ✅ | ✅ / ✅ |
| 列目录 / stat / 搜索 | ✅ / ✅ / 🟡 | ✅ / ✅ / ✅ | ✅ / ✅ / ❌无搜索接口 | ✅ |
| 新建 / 重命名 / 删除 / 移动 / 复制 | ✅ / ✅ / ✅ / ✅ / ✅ | ✅ / ✅ / ✅ / ✅ / ❌无复制接口 | ✅ / ❌无接口 / ✅ / ❌无接口 / ❌无接口 | ✅ |
| 上传（秒传/分片） | ✅（4MiB 串行） | ✅（4MiB 并发） | ✅（单 PUT / OSS multipart） | ✅ / ✅ |
| 下载（直链/续传/分段） | ✅ | ✅ | ✅ | ✅ |
| 分享：创建 / 列表 / 取消 | ✅ / ✅ / ✅ | ✅ / ✅ / ✅ | ✅ / ✅ / ✅ | ✅ / ✅ / ✅ |
| **回收站：列表 / 恢复 / 彻底删除 / 清空** | 🔷 / 🔷 / ❌ / ❌ | 🔷 / 🔷 / 🔷 / 🔷 | 🔷 / ❌ / ❌ / 🔷 | — |
| **云添加（离线下载/BT）** | 🔷 只读任务列表（创建参数未抓到，不猜） | ❌（无此功能） | 🔷 直链+magnet / 任务列表 | — |
| **上传记录 / 操作记录** | ❌（Python 亦未实现） | ❌（无接口） | 🔷 | — |
| **分享校验 / 转存** | 🔷 / 🔷 | 🔷 / 🔷 | ❌（无转存接口） | — |
| **分类浏览（全盘视频/图片/文档…）** | 🔷 | ❌ | ❌ | — |
| 直链（播放/外链） | ✅ | ✅ | ✅ | ✅ |
| 写权限探测 | ✅ | ❌ | ❌ | — |

## 1. 百度网盘

### 1.1 认证与账号

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 二维码申请/轮询 | `GET passport /v2/api/getqrcode`、`/channel/unicast` | 登录服务.py | ✅ |
| 扫码换 BDUSS | `GET passport /v3/login/main/qrbdusslogin` | 登录服务.py | ✅ |
| pan 域会话/子域种植 | `GET passport /v3/login/api/auth[/]` | 登录服务.py | ✅（只读会话限制见 docs/待验证清单.md） |
| 会话自检/引导 | `GET /api/loginStatus`、`/api/gettemplatevariable` | 认证服务.py | ✅ 双通道回退 |
| 用户信息 | `GET /api/user/getinfo` | 认证服务.py | ✅ |
| 容量 | `GET /api/quota` | 认证服务.py | ✅（free 可能是 0，用 total-used 兜底） |
| 会员信息（HAR 发现，未接） | `GET /rest/2.0/membership/user[/info]` | HAR | ❌（`getinfo` 已含 vip 字段，够用） |
| 设备开关/风控问卷（HAR） | `/api/account/getdeviceswitch`、`/api/certuser/get` | HAR | ❌ 非核心 |

### 1.2 文件与目录

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 列目录 | `GET /api/list` | 文件接口.py | ✅ |
| 元信息 | `GET/POST /api/filemetas` | 文件接口.py | ✅（真机 errno:12=不存在，已映射） |
| 新建目录 | `POST /api/create?isdir=1` | 管理接口.py | ✅ |
| 删除/重命名/移动/复制 | `POST /api/filemanager?opera=delete/rename/move/copy` | 管理接口.py | ✅ |
| 分类列表（全盘） | `GET /api/categorylist` | 文件接口.py | ✅ 真机 5000 条（深翻页 31034 已优雅降级） |
| 缩略图 | 条目 `thumbs` 字段（list/categorylist） | 文件接口.py | ✅ 真机 60x44 JPEG；filemetas 无该字段，父目录列表兜底 |
| 上传记录/用户操作 | （Python 为 NotImplemented 占位） | 文件接口.py | ❌ 源码无实现 |
| 目录树/批量下载（HAR 有，未接） | `/api/getsyscfg` 等为网页后台 | HAR | ❌ 非必需 |

### 1.3 分享

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 创建分享 | `POST /share/pset` | 分享接口.py | ✅ |
| 分享列表/取消 | `GET /share/record`、`/share/cancel` | 分享接口.py | ✅ |
| 校验分享链接/提取码 | `GET /share/verify`（+ `/share/surlinfoinrecord` 提取码查询） | 分享接口.py | ✅ 真机校验通过 |
| 转存 | `POST /share/transfer` | 分享接口.py | 🟡 协议已实现；同账号转自己分享被服务端拒（errno:2），需他人分享正向验证 |
| 分享任务查询 | `/share/taskquery` | 分享接口.py | ✅（内部等待用） |

### 1.4 回收站

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 列表 | `GET /api/recycle/list/` | 回收站接口.py | ✅ 真机 130 项 |
| 恢复 | `POST /api/recycle/restore` | 回收站接口.py | ✅ 自建目录闭环 |
| 彻底删除 | —（源码只有说明：会触发 132 短信风控，无公开接口） | 回收站接口.py | ❌ |
| 清空 | — | — | ❌ |

### 1.5 云添加 / 离线下载

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 任务列表（只读） | `GET /rest/2.0/services/cloud_dl?method=list_task` | HAR（响应样本完整） | ✅ 真机只读列表（任务状态 0=完成已单独映射） |
| 任务查询（只读） | `GET .../?method=query_task` | HAR | 🔷 状态语义与通用表相反（百度 0=完成），已单独映射 |
| 创建离线任务 | `POST .../?method=add_task`（form: source_url+save_path；magnet 加 od_type=4） | 真机探测 | 🔷 参数形态已通过服务端校验（账号超容 36009）；错误码 36005~36032 全中文映射；error_code 可能裹在 HTTP 403 JSON 里 |

### 1.6 下载（直链 / 续传 / 分段）

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 取下载直链 | `GET /api/filemetas?target=[{"path":...}]&dlink=1` | 文件接口.py | ✅ 服务端签好 dlink（含 fid/sign/expires，8h 有效），302 → `*.baidupcs.com` |
| 直链下载 | `GET https://d.pcs.baidu.com/file/...`（带 Cookie；支持 Range） | 真机 | ✅ 但**大文件有三条 CDN 限制**（2026-10-19 真机，非会员账号）：① 请求 UA 必须是客户端标识（`netdisk;...`），浏览器 UA → 403 `31326`；② 必须带**有界 Range**（无 Range / `bytes=0-` 开区间均 403 `31326 hitcode:104`）；③ 单次 Range 跨度 **>约 5MB 即 403**。实现：`download_headers()` 用 `DOWNLOAD_UA`；`direct_link()` 手动解析 302（reqwest 跨域跟随会丢 Cookie）；下载器 `max_range_span=4MiB` 按块请求（单连接/多段内均生效） |
| 目录打包下载 | — | — | ❌（`/api/getsyscfg` 等网页后台，未接；跨盘整目录复制也未实现） |

> **真机结果（2026-10-19 晚）**：修复后完整下载两个大文件并上传光鸭云盘 `/IDA pro9.5 加补丁/`：
> * `/IDA95/linux/ida-pro_95_x64linux.run` 722,672,855 B（5,986 s，平均 0.12 MB/s）→
>   `file` 为 ELF 64-bit x86-64；sha256 `3c4337c9…` / md5 `154690688b87753fd768184791458129`；
> * `/IDA95/win/ida-pro_95_x64win.exe` 752,039,466 B（6,224 s，平均 0.12 MB/s）→
>   `file` 为 PE32+ executable (GUI) x86-64；sha256 `5996d7b6…` / md5 `6365ad4216399781cc5c66d8315d193e`；
>
> 两个文件在光鸭云盘的大小/md5 均与本地一致（上传器上报 md5 相同），证明上传完整。

> 注：`31326` 不是「链接失效/无权限」的永久错误——根因是 CDN 按 UA 做授权判定；
> 排查时先用 `curl -r 0-255 -H "User-Agent: netdisk;P2SP;2.2.2.0" -H "Cookie: <登录Cookie>" <dlink>` 复测。

## 2. 夸克网盘

### 2.1 认证与账号

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 扫码（本地生成二维码） | ticket 流程：`/1/clouddrive/...` + `account/info` | 登录服务.py | ✅ |
| Cookie 登录/校验 | `GET /1/clouddrive/member` | 认证服务.py | ✅ |
| 账号/容量/会员 | `GET /1/clouddrive/member` | 认证服务.py | ✅ |

### 2.2 文件与目录

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 列目录 | `GET file/sort`、`file/list` | 文件接口.py | ✅（10s TTL 缓存） |
| 搜索 | `GET file/search` | 文件接口.py | ✅ |
| 文件信息 | `POST file/info` | 文件接口.py | ✅ |
| 新建目录 | `POST file/create`（+ 确保目录） | 文件接口.py | ✅ |
| 删除 | `POST file/delete`（task 等待） | 文件接口.py | ✅ |
| 重命名 / 移动 | `POST file/rename` / `file/move` | 文件接口.py | ✅ |
| 复制 | —（夸克无复制接口；分享转存可替代） | — | ❌ |
| 文件夹树 | `GET file/tree` | 文件接口.py | ❌（目录选择器用逐层列表已够） |
| 缩略图 | 条目 `thumbnail` 字段 | 文件接口.py | ✅ 真机 WebP 133x100（image 需开 webp feature） |
| 批量下载地址 | `POST file/download`（列表形态） | 文件接口.py | 🟡（单文件直链已够传输引擎用） |

### 2.3 分享

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 创建分享（+提取码） | `POST share` + `share/password` + 任务等待 | 分享接口.py | ✅ |
| 分享列表 / 取消 | `GET share/mypage/detail`、`POST share/delete` | 分享接口.py | ✅ |
| 校验分享/取内容 | `POST share/sharepage/token`、`GET share/sharepage/detail` | 分享接口.py | ✅ 真机校验通过（标题/文件/大小） |
| 转存分享 | `POST share/sharepage/save` | 分享接口.py | 🟡 协议已实现；自己分享自己返回 41017（已给中文提示） |

### 2.4 回收站

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 列表 | `GET file/recycle/list` | 文件接口.py | ✅ 真机 |
| 恢复 | `POST file/recycle/recover` | 文件接口.py | ✅ 自建目录闭环 |
| 彻底删除 | `POST file/recycle/remove` | 文件接口.py | ✅ 真机清理 3 项 |
| 清空 | 由「列表全部 + 彻底删除」组合 | 组合实现 | ✅ 组合已真机验证 |

### 2.5 其它

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 任务查询 | `GET task`（taskId 轮询） | 任务接口.py | ✅（内部等待用） |
| 云添加 / 离线下载 | — | — | ❌（夸克无此接口） |
| 上传记录 | — | — | ❌ |

## 3. 光鸭云盘

### 3.1 认证与账号

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 设备码扫码 | `POST /v1/auth/device/code`、`/v1/auth/token` | 认证服务.py | ✅ |
| 短信登录 | `/v1/shield/captcha/init` → `/v1/auth/verification[/verify]` → `/v1/auth/signin` | 登录服务.py | ✅（真机通过） |
| 令牌登录/刷新 | `POST /v1/auth/token` | 认证服务.py | ✅ |
| 用户信息 | `GET /v1/user/me` | 认证服务.py | ✅ |
| 资产/容量/流量 | `POST /assets/v1/get_assets` | 资产接口.py | ✅（容量已接；流量统计未展示） |
| 权益/流量统计 | `POST /assets/v1/get_user_rights`、`/assets/v1/get_flow_stat`(?) | 资产接口.py | ❌ 非核心（HAR 未覆盖字段） |

### 3.2 文件与目录

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 列目录 | `POST /userres/v1/file/get_file_list` | 文件接口.py | ✅ |
| 新建目录 | `POST /userres/v1/file/create_dir` | 文件接口.py | ✅ |
| 删除（进回收站） | `POST /userres/v1/file/delete_file` | 文件接口.py | ✅ |
| 重命名 / 移动 / 复制 | —（源码与 HAR 均无） | — | ❌ |
| 搜索 | —（无接口） | — | ❌ |
| 缩略图 | 条目 `thumbnail` 字段 | 文件接口.py | ✅ 真机 JPEG 128x96（鉴权用 Bearer） |
| 上传记录 | `POST /userres/v1/get_user_action` | 文件接口.py | ✅ 真机 |
| 上传任务统计 | `POST /userres/v1/query_uploading_tasks_stat` | 文件接口.py | ❌ 非核心 |

### 3.3 分享

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 创建分享 | `POST /userres/v1/share_file`（+ 模板 `/misc/v1/get_share_template`） | 分享接口.py | ✅ |
| 分享列表 / 取消 | `POST /userres/v1/get_share_list`、`/delete_share` | 分享接口.py | ✅ |
| 校验/转存 | —（无接口） | — | ❌ |

### 3.4 回收站

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 列表 | `POST /userres/v1/file/get_file_list`（`dirType=4`） | 文件接口.py | ✅ 真机 |
| 清空 | `POST /userres/v1/file/clear_recycle_bin` | 文件接口.py | 🟡 未执行（会连用户历史一起清空） |
| 恢复 / 彻底删除 | —（无接口） | — | ❌ |

### 3.5 云添加（离线下载 / BT）

| 能力 | 端点 | 来源 | 状态 |
|---|---|---|---|
| 解析直链 | `POST /cloudcollection/v1/resolve_res` | 云添加接口.py | ✅（内部） |
| 解析种子 | `POST /cloudcollection/v1/resolve_torrent` | 云添加接口.py | 🟡（内部，GUI 未接种子文件选择） |
| 创建直链任务 | `POST /cloudcollection/v1/create_task`（`url`+`parentId`） | 云添加接口.py | ✅ 真机端到端（建任务→完成→落地） |
| 创建 BT 任务 | 同上（`url=magnet:?..`，`newName` 可选） | 云添加接口.py | 🟡 与直链同一入口，未提交真实 BT 任务 |
| 任务列表 | `POST /cloudcollection/v1/list_task` | 云添加接口.py | ✅ 真机 |
| 任务详情 / 等待完成 | `POST /cloudcollection/v1/list_task`（`taskIds`） | 云添加接口.py | ✅（内部） |
| 取消任务 | —（源码无取消接口） | — | ❌ |

## 4. 未实现项总表（含原因与后续）

| 未实现 | 归属 | 原因 | 后续 |
|---|---|---|---|
| 百度云添加「任务成功落地」 | 百度 | 创建参数已通过服务端校验，但该账号已超容（used 9.94TB > total 2.21TB），服务端返回 36009 拒绝创建 | 账号清理空间/续费后复测一次即可 |
| 百度回收到彻底删除/清空 | 百度 | 源码无公开接口；彻底删除会触发 132 短信风控 | 需要短信验证交互，价值低 |
| 百度上传记录 | 百度 | Python 源码亦为 `NotImplementedError` | 需抓包 |
| 夸克云添加/上传记录/复制 | 夸克 | 无对应接口 | — |
| 光鸭重命名/移动/复制/搜索/转存/回收站恢复 | 光鸭 | 源码与 HAR 均无接口 | 若官方新增接口再补 |
| 缩略图（已完成） | 三家 | 列表小图 + 详情大图 + 懒加载缓存；夸克 WebP 已解码 | — |
| 多文件批量直链下载（夸克） | 夸克 | 传输引擎按单文件调度已够用 | 可选优化 |

## 5. 扫描方法论（可复用）

1. **以「公开函数 → 端点」建表**：`grep -n "^    def [^_]" 核心/接口/*.py`，逐函数读实现拿 URL/参数/响应字段；
2. **HAR 补齐网页后台接口**：解析 HAR 统计 `(host, path)`，过滤沙箱/埋点/静态资源，剩下的就是 API 面；
3. **V2 注释当"真机事实"**：`v8_3/桥/后端_*.py` 里有大量 2026-09 的真机实测结论（errno 语义、可见性延迟、风控），优先级高于文档；
4. **对照 Rust 现状**：`grep -n "async fn" crates/wp-drive/src/lib.rs` × 各适配器实现，逐项勾选；
5. **不臆造**：源码/HAR 都没有的接口，宁可标 ❌ 也不猜参数——宁可少功能，不可假功能。

## 6. 联通云盘（2026-12-30 新增，`crates/wp-drive-unicom/`）

> 本节的完整协议细节见 [联通云盘适配器](联通云盘适配器.md)；这里只列与统一 `Drive` trait 的对照。

| 能力 | 联通云盘 | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认）/ Cookie / 令牌 | 网页端无扫码/短信 API；短信登录由内置浏览器承载 |
| 账号信息 / 容量 | ✅ | `GET /api/bff/member/info/call/card` + 登录态 `wocloudinfo` |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ / ✅ / ✅ / ✅ / ✅ / ✅ / ✅ | `QueryAllFiles` / `CreateDirectory` / `RenameFileOrDirectory` / `DeleteFile` / `MoveFile` / `CopyFile` |
| 搜索 | ✅ | `SearchFile`（全盘搜索；索引异步） |
| 分类浏览 | ✅ | `QueryTypeFiles`，`fileType` 1 图片 / 2 视频 / 3 音乐 / 4 文档 / 5 其他 |
| 上传 | ✅ | `GetZoneInfo` + `upload2C`，8MB 分片、最后一片可达 16MB |
| 下载 / 直链 | ✅ | `GetDownloadUrl` → `hydownload.pan.wo.cn` 直接 GET |
| 分享：创建 / 列表 / 取消 | ✅ / ✅ / ✅ | `ShareFile` / `AllShareFileList` / `CancelOrDelShareFile` |
| 分享校验 / 转存 | ✅ / 🟡 | `QueryShareInfo` + `ShareFileDetail`（clientSecret）/ `ReceiveShare`；转存别人分享未用第二账号正向验证，自己转自己返回 8008 |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / 🟡 | `QueryRecycleData` / `ReductionRecycleData` / `DeleteRecycleData` / `EmptyRecycleData`；清空逻辑与网页一致，未单独压测 |
| 上传记录 | ✅ | `QueryUploadLog` |
| 缩略图 | ✅ | 条目 `thumbUrl` 直链 |
| 云添加（离线下载/BT） | ❌ | 网页端无对应接口 |

## 7. 移动云盘（2026-12-31 新增，`crates/wp-drive-yidong/`）

> 本节的完整协议细节见 [移动云盘适配器](移动云盘适配器.md)；这里只列与统一 `Drive` trait 的对照。

| 能力 | 移动云盘 | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认）/ Cookie / 令牌 | 网页端无扫码/短信 API；短信登录由内置浏览器承载；采集 Cookie `authorization`（非 HttpOnly） |
| 账号信息 / 容量 | ✅ | Cookie（`ud_id` / `ORCHES-I-ACCOUNT-*`）+ `POST /user/disk/quota/detail`（MB→字节） |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ / ✅ / ✅ / ✅ / ✅ / ✅ / ✅ | `/hcy/file/list`、`/hcy/file/create`、`/hcy/file/update`、`/hcy/recyclebin/batchTrash`、`/hcy/file/batchMove`、`/hcy/file/batchCopy`（批量 task 轮询 `/hcy/task/get`） |
| 搜索 | ✅ | `search-njs.yun.139.com/search/SearchFile`（索引异步；根为 `"root"`） |
| 分类浏览 | ✅ | `/hcy/file/search` + `categoryList:["image"|"audio"|"video"|"doc"|"others"]`（全盘递归） |
| 上传 | ✅ | `/hcy/file/create`（SHA256+partInfos）→ PUT 预签名 → `/hcy/file/complete`；≤200MB 单分片、20MB 分片、100 片/批（>2GB `getUploadUrl` 未真机）；同名覆盖=先移回收站再传，同哈希复用 |
| 下载 / 直链 | ✅ | `/hcy/file/getDownloadUrl` → OBS/EOS 预签名（900s，Range 206，HEAD 403）；下载复用 wp-net |
| 分享：创建 / 列表 / 取消 | ✅ / ✅ / ✅ | share-kd `getOutLink`；旧网关 `getOutLinkList` / `delOutLink`（只带 `mcloud-skey`） |
| 分享校验 / 转存 | ✅ / 🟡 | `getOutLinkInfoV6`；`createOuterLinkBatchOprTask` 按 shareweb 逆向实现，同账号被拒 `200000401`，异账号未正向验证 |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅ | `recyclebin/list` / `batchRestore` / `file/batchDelete`（注意：文件接口的 batchDelete 才是永久删除）/ `recyclebin/clear` |
| 上传记录 | ❌ | 网页「传输列表」为页面内存态，未发现服务端记录接口 |
| 缩略图 | ✅ | `thumbnailUrls[{style,url}]`（CDN 无需登录头） |
| 目录打包下载 | 🟡 | `archiveFiles` + `task/get`（taskType=7）真机验证；统一接口按逐文件任务，暂未接入 |
| 云添加（离线下载/BT） | ❌ | 网页端未发现对应接口 |
| 其它 | — | `getUser` 为加密请求，不接（会员等级留空）；`/hcy/file/get`、`videoPreview`、`getWpsUrl` 未单独验证、适配器不依赖 |

## 8. 阿里云盘（2026-12-31 新增，`crates/wp-drive-alipan/`）

> 完整协议细节、真机记录与未验证清单见 [阿里云盘适配器](阿里云盘适配器.md)；这里只列与统一 `Drive` trait 的对照。
> 基地址 `https://api.alipan.com`（等价 `https://api.aliyundrive.com`）；鉴权 `Authorization: Bearer <access_token>`（来自 `localStorage.token`，**不是 Cookie**）+ `X-Canary: client=web,app=adrive,version=v6.8.12` + `x-device-id`。

| 能力 | 阿里云盘 | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认）/ 令牌（`localStorage.token` JSON / Bearer 头）；Cookie 页实为粘贴 token | 网页端扫码/手机号由内置浏览器承载；`poll_alipan_credentials` 读 `localStorage.token`；只给 Cookie 会明确报错 |
| 账号信息 / 容量 | ✅ | `/v2/user/get` + `/adrive/v1/user/getUserCapacityInfo`（`drive_capacity_details`，字节） |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ / ✅ / ✅ / ✅ / ✅ / ✅ / ✅ | `/adrive/v3/file/list`、`/adrive/v2/file/createWithFolders`、`/adrive/v3/file/update`、`/v2/recyclebin/trash`、`/adrive/v3/file/move`、`/v2/file/copy` |
| 搜索 | ✅ | `/adrive/v3/file/search`（`name match "..."`，可 `and parent_file_id = "..."`；索引异步） |
| 分类浏览 | ✅ | 同一搜索接口：`category = "video|audio|image|doc|app|zip|others"`（全盘）；`all` → `type = "file"` |
| 上传 | ✅ | `/adrive/v2/file/createWithFolders`（SHA1 + `proof_code`（**MD5(token)** 偏移））→ 分片 PUT（**`Content-Type: " "` 单空格**）→ `/v2/file/complete`；>20 片 `/v2/file/get_upload_url` 续取；`rapid_upload` 秒传；0 字节可传 |
| 下载 / 直链 | ✅ | `/v2/file/get_download_url`（900s，Range/206）→ OSS 预签名（GET 需带 `Referer`，`x-oss-additional-headers=referer`）；下载复用 wp-net |
| 分享：创建 / 列表 / 取消 | ❌ | 网页端强制 `x-signature`（secp256k1 设备会话）；真机仅 Bearer 直连 `403 Forbidden`（create 提示「请升级至最新版本使用此功能」） |
| 分享校验 / 转存 | ❌ 未接入（未验证） | 令牌/匿名/`list_by_share`/转存请求已按 bundle 逆向保留在 `src/share.rs`（`allow(dead_code)`），未接入 trait |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅ | `/adrive/v2/recyclebin/list`（`order_by` 只能 `name`/`updated_at`）、`/v2/recyclebin/restore`（204）、`/v3/file/delete`（204）、清空=列表+逐条彻底删除（网页端无 clear 接口；E2E 不调用） |
| 上传记录 | ❌ | 网页端传输列表为页面内存态，无服务端记录接口 |
| 缩略图 | ✅ | 列表/搜索项 `thumbnail` CDN 直链（GET 200；无需登录头） |
| 云添加（离线下载/BT） | ❌ | 网页端无对应接口 |
| 其它 | — | 会员等级走 member/business 域未接入（`vip` 留空）；`/v2/file/get_path` 等未使用；目录内分类查询按 bundle 逆向未单独验证 |

## 9. OneDrive（2026-12-31 新增，`crates/wp-drive-onedrive/`）

> 本节的完整协议细节见 [OneDrive 适配器](OneDrive适配器.md)；这里只列与统一 `Drive` trait 的对照。

| 能力 | OneDrive | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认）/ 令牌 / Cookie（键值形态） | 网页版登录态是 **MSAL.js v5 加密令牌缓存**（非业务 Cookie）；GUI 在页面内用 WebCrypto 解出 Graph `access_token` + `refresh_token` + OneDrive 隐式令牌（`onedrive_implicit.access`）；2FA 由真实微软页面处理 |
| 账号信息 / 容量 | ✅ | Graph `GET /me` + `GET /me/drive?$select=id,driveType,quota,owner`（`quota.total/used/remaining`） |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ / ✅ / ✅ / ✅ / ✅ / ✅ / ✅ | Graph `root/children`（`@odata.nextLink` 翻页）、`root:/{path}`、`POST …/children`、`PATCH items/{id}`、`DELETE items/{id}`、`POST items/{id}/copy`（异步 monitor 轮询） |
| 搜索 | ✅ | `GET /me/drive/root/search(q='…')` / `GET /me/drive/items/{id}/search(q='…')`（索引异步；新建条目有延迟） |
| 分类浏览 | ❌ | Graph 个人版没有按类型聚合接口（网页分类走内部 GraphQL），如实 `Unsupported` |
| 上传 | ✅ | ≤4 MiB 简单 `PUT …/content`；>4 MiB `createUploadSession` + 10 MiB 分块（320 KiB 对齐）；0 字节实测 `201` |
| 下载 / 直链 | ✅ | `GET items/{id}/content` → `302` 到 `download.aspx?…&tempauth=…`（约 1 小时，Range/206，无需 Authorization）；下载复用 wp-net |
| 分享：创建 / 列表 / 取消 | ✅ / 🟡 本地记录 / ✅ | `POST items/{id}/createLink`（view + anonymous → `1drv.ms` 短链）；取消 = `DELETE items/{id}/permissions/{perm}`；列表只覆盖本程序创建过的链接（Graph 无全盘分享列表接口） |
| 分享校验 / 转存 | ❌ / ❌ | 未实现（`caps=false`，如实 `Unsupported`） |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅（清空未真机执行） | **非 Graph**：需 OneDrive 隐式令牌调 `my.microsoftpersonalcontent.com/_api/v2.1/sites/<host>,<siteId>,<webId>/recyclebin/items`；`restore`/`delete` 参数名 `ids`（207/204） |
| 上传记录 | ❌ | 网页/Graph 个人版无该接口 |
| 缩略图 | ✅ | 列表 `$expand=thumbnails` + `GET items/{id}/thumbnails`（mediap URL，无需 Authorization） |
| 云添加（离线下载/BT） | ❌ | OneDrive 无此功能 |
| 其它 | — | 令牌跨用 401（Graph token ≠ 隐式令牌）；refresh_token 轮换；个人保管库作为普通目录出现；AAD 组织账号未适配 |

## 10. UC网盘（2026-12-31 新增，`crates/wp-drive-uc/`）

> 完整协议细节见 [UC网盘适配器](UC网盘适配器.md)；这里只列与统一 `Drive` trait 的对照。
> 真机验证（内置浏览器登录后真实账号 E2E）：列目录/stat/建目录/重命名/删除/移动/复制、小文件+5MiB 多分片上传、直链、下载逐字节一致、搜索、分类、缩略图、分享创建/列表/解析/取消、回收站列表/恢复/彻底删除。

| 能力 | UC网盘 | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认）/ Cookie | `drive.uc.cn` 网页登录（CAS：手机号/密码/微信扫码，真实网页处理验证码）；采集 `__puus/__kps/__kp/__uid/__ktd`；无公开扫码 API（`qr=false`） |
| 账号信息 / 容量 | ✅ | `GET pc-api.uc.cn/1/clouddrive/member`（`total_capacity/use_capacity/member_type`）+ `GET drive.uc.cn/account/info`（nickname/uid）；`NORMAL` 不显示会员 |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ ×7 | `file/sort`、`file`、`file/rename`、`file/delete {action_type:2}`、`file/move {action_type:1}`、`file/copy`（网页未暴露，真机可用） |
| 搜索 | ✅ | `GET file/search?q=...&_is_hl=1`（可选 `pdir_fid` + 本地二次过滤） |
| 分类浏览 | 🟡 | `GET file/category?cat=video\|document\|audio\|image\|bt`；`app/other/all` 无对应值 → `Unsupported` |
| 上传 | ✅ | `file/upload/pre`（4MiB 分片，`upload_url=http://pds.uc.cn`+`bucket=ul-sz` → `https://ul-sz.pds.uc.cn`）→ `update/hash` → 每片 `upload/auth`（`X-Oss-Hash-Ctx`）→ OSS PUT → `upload/finish`；真机 3.7KB 单片 + 5.25MB 2 片通过 |
| 下载 / 直链 | ✅ | `POST file/download`（客户端 UA）→ `dl-pc-sz-cf.pds.uc.cn` 签名直链；直链请求带 Cookie+`Referer: https://drive.uc.cn/`；403 刷新 `__puus` 重试；23018 走 `file/v2/play` HLS 兜底（未触发） |
| 分享：创建 / 列表 / 取消 | ✅ / ✅ / ✅ | `POST share`（`url_type 1公开/2私密`、`expired_type 1永久/2/3/4/5/7`）→ task → `POST share/password` 回查；`GET share/mypage/detail`；`POST share/delete {share_ids}` + 回查 |
| 分享校验 / 转存 | ✅ / 🟡 | `POST share/sharepage/token` → `POST share/sharepage/v2/detail`（`data.detail_info.share/list`）→ `POST share/sharepage/save`（`fid_list`+`fid_token_list` 成对来自 `share_fid_token`）；同账号转存被 `41017` 拒绝，异账号未正向验证 |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / 🟡 | `file/recycle/list` / `recover`（`only_recycle:false`）/ `remove`（`select_mode:2`）/ 清空 `remove {select_mode:1,record_list:[]}`（网页 clearAll；真机未清空真实回收站）；**恢复语义：进入 `/文件恢复/<YYYYMMDD>/`，非原路径** |
| 上传记录 | ❌ | 只有 `download/list`（下载记录），非上传记录 |
| 缩略图 | ✅ | 条目 `thumbnail/big_thumbnail/preview_url`；真机 URL 指向 `pc-api.uc.cn/file/video/thumbnail?fid=...`，需会话 Cookie |
| 云添加（离线下载/BT） | ❌ | `offline/download/*` 需 `X-U-Content-Encoding: wg` + 前端加密 body，未逆清不伪造 |
| 深度回收站 | ❌ | `file/deep_recycle/*` 不接入 |
| 视频播放 | 🟡 | `file/v2/play` 仅作 23018 下载兜底，未做播放器验证 |

## 11. 123云盘（2026-12-31 新增，`crates/wp-drive-pan123/`）

> 完整协议见 [123云盘适配器](123云盘适配器.md)。API `https://api.123278.com/b/api/`（回退 `api.123panapi.com/.cn`）；`Authorization: Bearer <authorToken>`（来自 localStorage `authorToken` + `LoginUuid`）；每个业务请求带 `dykey` 动态参数（参数名=crc32(时间数字映射)，值=`时间戳-随机-crc32`，真机逐字节校验一致）。

| 能力 | 123云盘 | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认，扫码/短信/密码）+ Cookie/令牌 | 采集 `authorToken`/`LoginUuid` |
| 账号信息 / 容量 | ✅ | `user/info`；`SpaceUsed/SpacePermanent/UID/Nickname/Passport` |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ ×7 | `file/list/new`、`file/rename`、`file/trash`、`file/mod_pid` 等 |
| 上传 | ✅ | `file/upload_request` → S3 预签名 PUT → `file/upload_complete`；秒传（0 字节命中）；17MB 两分片；同名覆盖；旧文件进回收站 |
| 下载 / 直链 | ✅ | `v2/file/download_info`（Range 206，逐字节一致） |
| 搜索 | ✅ | 服务端搜索；索引约 2–3 秒延迟 |
| 分类浏览 | ✅ | `caps.categories=true`（见适配器文档） |
| 分享：创建 / 列表 / 取消 | ✅ / ✅ / ✅ | `share/create`、`share/list` 等 |
| 分享校验 / 转存 | ❌ / ❌ | 分享页另一套协议未逆向；`caps.share_info/share_save=false` |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅ | `file/trash` 等 |
| 上传记录 / 云添加 | ❌ / ❌ | 未验证/无接口，`caps=false` |

## 12. 天翼云盘（2026-12-31 新增，`crates/wp-drive-tianyi/`）

> 完整协议见 [天翼云盘适配器](天翼云盘适配器.md)。Cookie `COOKIE_LOGIN_USER`（HttpOnly）+ `JSESSIONID`；`getAccessTokenBySsKey`（AppKey=600100422，md5(sorted(AppKey,Timestamp,sessionKey))）→ accessToken；业务签名 `md5(sorted(AccessToken,Timestamp,参数))`；上传 `upload.cloud.189.cn/person/*` 用 AES-128-ECB+HMAC-SHA1+RSA-PKCS1v15（`src/bigint.rs` 自实现，无新依赖）。

| 能力 | 天翼云盘 | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认，手机短信）+ Cookie/令牌 | CDP `Network.getAllCookies` 读 HttpOnly `COOKIE_LOGIN_USER` |
| 账号信息 / 容量 | ✅ | `getUserSizeInfo` |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ / ✅ / ✅ / ✅(目录改名) / ✅ / ✅ / 🟡 | `open/file/listFiles`、`createFolder` 等；copy 任务可建/轮询，账号超配额子任务失败，成功路径未真机 |
| 搜索 | ✅ | 全盘 `recursive=1` / 目录内 `recursive=0`，父链回查路径 |
| 分类浏览 | ✅ | `-12..-16` 系统目录 + `all` |
| 上传 | 🟡 协议已还原，受账号配额限制 | `initMultiUpload` 签名被服务端接受，返回 `InsufficientStorageSpace`（账号 used≈391GB / total≈30GB）；分片 PUT/commit/秒传未真机 |
| 下载 / 直链 | ✅ | `getFileDownloadUrl`（md5(AccessToken&Timestamp&fileId)）；Range/分段，11.4MB 真机逐字节 |
| 分享：创建 / 列表 / 取消 | ✅ / ✅ / ✅ | 单个分享创建；服务端异步审核（实测 `ShareAuditWaiting`/`ShareAuditNotPass`） |
| 分享校验 / 转存 | 🟡 未验证 | `caps.share_info/share_save=true`，真机被审核拦截 |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅(探针) | — |
| 上传记录 | ✅ | 接口真实（当前为空） |
| 缩略图 | ✅ | mp4 实测 31,463B JPEG（PDF 无缩略图→Unsupported） |
| 云添加（离线下载/BT） | ❌ | 网页端无接口 |

## 13. 腾讯微云（2026-12-31 新增，`crates/wp-drive-weiyun/`）

> 完整协议见 [腾讯微云适配器](腾讯微云适配器.md)。`POST https://www.weiyun.com/webapp/json/{weiyunQdisk|weiyunQdiskClient|weiyunFileLibClient|weiyunShare|weiyunFileSearch}/<Cmd>?g_tk=<cookie wyctoken>`，body 为 `{req_header:"<json串>", req_body:"<json串>"}`；本账号微信 OpenID 登录（`wy_uf=2`，`wyctoken/wy_uf/uin/weiyun_wx_*`）。

| 能力 | 腾讯微云 | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认，微信扫码）+ Cookie/令牌 | `wyctoken` 等 |
| 账号信息 / 容量 | ✅ | `DiskUserInfoGet`(2201) |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ ×6 / ❌ 复制 | 2208、2614、2605、2509、2618 等；个人盘唯一 copy 命令 255000 实测 `190045`，`copy_entries`→Unsupported |
| 上传 | ✅ | `ftn_pre_upload`(247120) + `upload.weiyun.com/ftnup_v2/weiyun`(247121/247122)，1MiB 块、流式 SHA1（与 Go 参考逐字节对齐）；37B/0B/1.6MB/5MiB 真机 |
| 下载 / 直链 | ✅ | `DiskFileBatchDownload`(2402) → `download_url` + `FTN5K` Cookie，Range 206 逐字节一致 |
| 搜索 | ✅ | `FileSearchbyKeyWord`(247251) |
| 分类浏览 | ✅ | `LibNewPageListGet`(26116)，lib 1–5 |
| 分享：创建 / 列表 / 取消 | ✅ / ✅ / ✅ | `WeiyunShareAddV2`(12100)、`List`(12008)、`Delete`(12007)；6 位提取码+有效期 |
| 分享校验 / 转存 | ❌ / ❌ | `share.weiyun.com` 独立协议未接入 |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅ | 2702/2708/2710；恢复回根 `/`（接口不返回原目录） |
| 缩略图 | 🟡 | URL 可取，abstract CDN 实测 404，取字节链路未成功验证 |
| 上传记录 / 云添加 | ❌ / ❌ | 无接口/未验证 |

## 14. 城通网盘（2026-12-31 新增，`crates/wp-drive-ctfile/`）

> 完整协议见 [城通网盘适配器](城通网盘适配器.md)。Cookie `ctfile_session`(HttpOnly, 64hex)+`ct_uid`；`POST /home/user/auth/refresh-token {"rotate_token":false}` → Bearer(900s)；API `api.ctfile.com/home/*`。

| 能力 | 城通网盘 | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认，邮箱/手机/扫码）+ Cookie/令牌 | CDP `getAllCookies` 读 HttpOnly `ctfile_session` |
| 账号信息 / 容量 | ✅ | workspace `space_quota`（字节） |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ / ✅ / ✅ / ✅ / ✅→回收站 / ✅(job) / 🟡 仅会员 | copy 免费账号 `upgrade_required` → 明确 Unsupported |
| 搜索 | ✅ | 关键字≥2 字符；索引异步约 2–4 分钟 |
| 上传 | ✅ | 前 1,000,000B MD5 秒传 + 分片 PUT + 503 partial 续传 + 同名复用/覆盖；0 字节服务端拒绝 |
| 下载 / 直链 | ✅ | `create-download-auth` → `download-list` → `fetch-url-direct`（签名 URL ~6h，Range 206） |
| 分享：创建 / 列表 / 取消 | ✅ / ❌ / ❌ | 逐条独立链接、共用提取码；网页端无 list/cancel 接口 |
| 分享校验 / 转存 | ❌ / ❌ | 独立分享页未接入 |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅(未调用) | 后台 job；清空会清全部 |
| 缩略图 | ✅ | `imgsrc` → `thumbnails.ctfile.com` 公开 CDN |
| 分类 / 上传记录 / 云添加 | ❌ / ❌ / ❌ | `caps=false` |
| 其它 | — | 写操作约 1 秒 1 次（429 自动重试）；`drfs` 直链对新文件 404；`ctfile_session_pref` 非 workspace id（坑） |

## 15. 小飞机网盘（2026-12-31 新增，`crates/wp-drive-feijipan/`）

> 完整协议见 [小飞机网盘适配器](小飞机网盘适配器.md)。登录态在 localStorage `disk-pc-vuex.common.appToken`（**不是 Cookie**），全局 query 参数 `appToken`；API `https://api.feijipan.com/ws/`；AES 时间戳。

| 能力 | 小飞机网盘 | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认，账号密码/App 扫码）+ 令牌/Cookie | 采集 `appToken` |
| 账号信息 / 容量 | ✅ | `user/info/map`、`user/account/map`（`totalSize/usedSize` 单位 **KB**→字节） |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ ×6 / ❌ 复制 | `file/list`、`folder/save`、`file/edit`、`folder/edit`、`folder/move`、`delete`；网页无复制接口 |
| 上传 | ✅ | 整文件 MD5 → VOD Pro `1500033322.vodpro-upload.com` 4MB 分片 multipart → `/ws/vod/results` 轮询；秒传 `upToken="-1"`；COS 签名分步（init 只签 host / 分片 `content-length;host` / complete `content-md5;host`） |
| 下载 / 直链 | ✅ | `/ws/file/redirect` 必须 `auth=AES(fileId|ms)`、**不能带 `extra=2`**、必须 `Referer`；302→CDN，Range 206，56B/4MB/148MB 逐字节 |
| 搜索 | ✅ | `search/list`（索引异步；软校验） |
| 分类浏览 | ✅ | `type` 过滤 + doc/app 扩展名本地筛 |
| 分享：创建 / 列表 / 取消 | ✅ / ✅ / ✅ | `shareUrl` 在响应根、`shareId` 反查 |
| 分享校验 / 转存 | ❌ / ❌ | `share.feijipan.com` 独立站点未逆向 |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅(API 有、E2E 不调用) | 按 id 精确清理 |
| 缩略图 | 🟡 | 仅条目带缩略图字段/媒体 `fileUrl` 时；真机列表未观测到字段 |
| 上传记录 / 云添加 | ❌ / ❌ | 网页无接口 |

## 16. PikPak（2026-12-31 新增，`crates/wp-drive-pikpak/`）

> 完整协议见 [PikPak适配器](PikPak适配器.md)。凭据在 localStorage `credentials_YUMx5nI8ZU8Ap8pm`（access/refresh/sub/expires_at）+ `deviceid`；Drive API `https://api-drive.mypikpak.com/drive/v1`，User `https://user.mypikpak.com`；每个业务请求带 `x-captcha-token`（`POST /v1/shield/captcha/init`，`meta.captcha_sign="1."+迭代 md5(clientId+clientVersion+package+deviceUuid+timestamp, 10 盐)`，与浏览器缓存值比对一致）；`/v1/auth/token` refresh_token 续期。

| 能力 | PikPak | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认，邮箱/手机/第三方/二维码）+ 令牌/JSON | 采集 `credentials_*` + `deviceid` |
| 账号信息 / 容量 | ✅ | `/v1/user/me`、`/drive/v1/about`、`/privilege/vip` |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ ×7 | `/drive/v1/files` 等；批量任务 |
| 上传 | ✅ | `POST /files`（SHA1）→ 阿里云 OSS STS 签名 PUT → 自动 COMPLETE；0 字节直接 COMPLETE；单请求 PUT（无分片），>数 GB 未验证 |
| 下载 / 直链 | ✅ | `web_content_link` 免登录直链，Range 206；下载复用 wp-net |
| 搜索 | ✅ | 服务端 `filters.name.contains` 全盘（大小写不敏感），目录范围适配器过滤 |
| 分类浏览 | ✅ | video/audio/image 用 `mime_type.prefix`；doc/app/other 客户端归类 |
| 分享：创建 / 列表 / 详情 / 取消 | ✅ / ✅ / ✅ / ✅ | `share_to=publiclink`、`expiration_days`(-1 永久/n 天)；同账号转存被拒 `file_restore_own`（转存成功路径无第二账号未验证） |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅(空回收站验证 200) | — |
| 上传记录 / 云添加 | ❌ / ❌ | `caps=false` |
| 缩略图 | ✅ | Tutorial.mkv 实测 34,283B |
| 其它 | — | 验证码浏览器挑战（shield 返回 url）不支持→明确错误；搜索/分类 >5000 条可能漏项 |

## 17. Mega（2026-12-31 新增，`crates/wp-drive-mega/`）

> 完整协议见 [Mega适配器](Mega适配器.md)。登录态 = localStorage `sid` + `k`（master key）；v2 登录 `us0 → us → {k,csid,privk,u}`，PBKDF2-SHA512(100k) + AES-ECB + RSA 解出 csid→sid（与 localStorage 逐字节一致）；文件内容 AES-CTR、属性 AES-CBC（XOR 半密钥）、完整性 CBC-MAC/condenseMacs，全客户端侧端到端加密。

| 能力 | Mega | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认）+ 会话 JSON/`sid=…; k=[…]` | 真实登录走浏览器；邮箱:口令 v1/v2 整链路仅单测（真实无口令），MFA/tsid 不支持 |
| 账号信息 / 容量 | ✅ | `ug`、`uq`（50GiB/86MiB 实测） |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ ×7 | `a:"f"` 全树 + 属性解密；`a:"m"`→回收站、`a:"d"` 彻底删；`a:"p",sm:1,v:3` 服务端复制（文件/目录实测） |
| 上传 | ✅ | `a:"u"`→POST 密文→36B handle→`a:"p"`；流式 CTR + 1MB CBC-MAC；0B/64KB/1.05MB 真机；单请求，>16MB 网页端可能走 WS 未实现 |
| 下载 | ✅ | `a:"g"`→URL + Range 206；流式 AES-CTR 解密 + 16B 对齐断点续传；真实 PDF 魔数校验 |
| 直链 | ❌ | 下载 URL 是密文，`direct_link` 返回 Unsupported，传输回退 download |
| 搜索 | ✅ | Mega 无服务端搜索→本地全树匹配 |
| 分类 / 缩略图 / 上传记录 / 云添加 | ❌ ×4 | 如实 `caps=false` |
| 分享 / 转存 | ❌ / ❌ | 需 s2 + 分享密钥链，未接入 |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅ | 恢复统一回到根 `/<名>`（非原目录） |
| 其它 | — | 调 Mega `/cs` 不要带浏览器 UA（否则按树缓存返回旧全树）；写后 settle+refresh；删除语义 `m`→回收站 / `d`→永久删 |

## 18. 谷歌云盘（2026-12-31 新增，`crates/wp-drive-gdrive/`）

> 完整协议见 [谷歌云盘适配器](谷歌云盘适配器.md)。Cookie 模式：`Cookie` + `Authorization: SAPISIDHASH ts_sha1("<ts> <SAPISID> https://drive.google.com")` + Origin/Referer + X-Goog-Authuser + X-Same-Domain，后端 `https://clients6.google.com/drive/v3`，**必须带 `key=<Drive 网页公开 API key>`**（内置 4 个自动轮换，`GDRIVE_API_KEY` 可覆盖）；Bearer 模式（`ya29.`）为备选未真机。登录就绪判定=页面回到 `drive.google.com` 且具备 SAPISID 系+SID 系。

| 能力 | 谷歌云盘 | 说明 |
|---|---|---|
| 登录 | ✅ 内置浏览器（默认，Google 账号含 selfie 验证）+ Cookie/令牌 | 采集 `*.google.com` 全部 Cookie（含 HttpOnly） |
| 账号信息 / 容量 | ✅ | `about`（真实 limit/usage） |
| 列目录 / stat / 建目录 / 重命名 / 删除 / 移动 / 复制 | ✅ ×7 | copy 含目录递归；delete→回收站 |
| 上传 | ✅ | resumable `clients6 .../upload/drive/v3`，默认 8MiB/256KiB 对齐；0 字节 `bytes */0`；429/5xx/网络重试 2 次；取消 DELETE session |
| 下载 / 直链 | ✅ | Cookie 模式直链 `drive.usercontent.google.com/download?id=..&export=download&confirm=t&authuser=0`（Range 206；`clients6 alt=media` 被拒、`drive.google.com/uc?export=download` 跨域重定向丢 Cookie）；Google 原生文档走 `docs.google.com/.../export?format=docx|xlsx|pptx|png`（实测 200） |
| 搜索 | ✅ | 全盘 + 目录内 |
| 分类浏览 | ✅ | video/audio/image/doc/app/other/all |
| 分享：创建 / 列表 / 取消 / 解析 / 转存 | ✅ / ✅ / ✅ / ✅ / ✅ | permissions `{role:reader,type:anyone}`（无提取码/过期）；转存=copy（目录递归）；列表=本地台账+远端 permissions 校验 |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ / ✅ / ✅ / ✅(未真机) | trashed 列表；ghost 404 已处理 |
| 缩略图 | ✅ | 实测 84/1005B |
| 上传记录 / 云添加 | ❌ / ❌ | `caps=false` |
| 其它 | — | API key 若轮换需 `GDRIVE_API_KEY`；Cookie 过期需重新登录；同名上传不覆盖（Drive 原生）；共享云端硬盘/多账号 authuser 未适配 |
