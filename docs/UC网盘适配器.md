# UC网盘适配器（drive.uc.cn）

> 状态：**完成（真机验证 + 单测）**；不发布（本地提交，无 push/tag/release）。
> 适配器 crate：`crates/wp-drive-uc/`（`wp-drive-uc`）；`DriveKind::Uc`、slug `uc`、label `UC网盘`、icon `C`、品牌色 `[255,153,0]`。

## 1. 概览

UC 网盘（[drive.uc.cn](https://drive.uc.cn/)）与夸克网盘同属阿里 clouddrive 体系，但以下关键点与夸克不同（均已从 UC 网页主应用 bundle 与真机抓包确认）：

| 项 | UC | 备注 |
|---|---|---|
| 网页域名 | `drive.uc.cn` | 登录页 SPA；登录后 `drive.uc.cn/list#/list/all` |
| 业务 API 主机 | **`pc-api.uc.cn/1/clouddrive`** | 对 `drive.uc.cn/1/clouddrive/...` 请求会命中 SPA fallback 返回登录页 HTML |
| 固定查询参数 | `pr=UCBrowser&fr=pc` | 客户端 UA 下载时另加 `sys=win32&ve=1.8.8` |
| Cookie | `__puus`（必需会话）、`__pus`、`__kps`、`__kp`、`__uid`、`__ktd`、`ctoken` | 域名 `.uc.cn`；`__puus/__kps/__kp/__uid/__ktd` 非 HttpOnly，`__pus` HttpOnly |
| 分享详情 | **POST** `share/sharepage/v2/detail` | 响应 `data.detail_info.share` + `data.detail_info.list` |
| 创建分享 | `POST share` → 异步 `task` | 回查用 `POST share/password {share_id}`（`share/batch` 单条查询会 500） |
| 上传 OSS | `upload_url=http://pds.uc.cn` + `bucket=ul-sz` → **`https://ul-sz.pds.uc.cn`** | 网页用 ali-oss SDK 按 `{bucket}.{endpoint_host}` 组装 |
| 下载直链 | `POST file/download` → `dl-pc-sz-cf.pds.uc.cn/...` | 直链请求必须带 Cookie + `Referer: https://drive.uc.cn/` |

协议逆向来源：

1. **UC 网页主应用 bundle**（未登录也可从 CDN 静态获取）：
   - `https://g.alicdn.com/uc-cloud-drive-web-system/cloud-drive-web/2.20.3/index.js`（1.7 MB）
   - `share-modal.js`、`vendors~ali-oss-uc.js`（ali-oss 6.x）
   - 所有端点、请求体、枚举值（`url_type 1=公开/2=私密`、`expired_type 1=永久/2=1天/3=7天/4=30天/5=60天/7=180天`、任务 `status 2=finish`）均取自该 bundle。
2. **内置浏览器真机抓包**（CDP 9344，`/tmp/uc_net_full.jsonl`）：登录后真实请求与响应（`member`/`account/info`/`file/sort`/`file/download`/`file/upload/pre` 等）。
3. 交叉参考：LinkSwift 用户脚本（AGPL，仅取协议事实）、公开 UC 协议文档（GeZi-downloader MULTI-PAN、YunX `UCConstants.kt`，仅取协议事实，不抄代码）。
4. 同系参考：`crates/wp-drive-quark` 的阿里 clouddrive 工程结构（OSS 分片/签名串/路径缓存/任务轮询等）。

## 2. 登录与鉴权

### 2.1 核心凭证：Cookie

- **必需**：`__puus`（会话凭证，列表/直链/分享都需要，非 HttpOnly）。
- **建议一起带**：`__kps`、`__kp`、`__uid`、`__ktd`；`ctoken` 可选（`pc-api` 不要求 CSRF，但网页在 `drive.uc.cn` 前端路由需要）。
- 真机登录后 `document.cookie`/CDP 可见关键 Cookie（已脱敏）：

```
__puus=fake-session; __pus=fake-old; __kps=fake-kps; __kp=fake-kp; __uid=fake-uid; __ktd=fake-ktd; ctoken=fake-ctoken
```

- 适配器 `REQUIRED_KEYS = ["__puus"]`；手工粘贴只给 `__puus` 也可通过本地校验，最终由服务端判定。
- `CRITICAL_KEYS = ["__puus","__pus","__kps","__kp","__uid"]`：只有这些参与 Set-Cookie 滚动捕获与写回 `凭证.json`（0600）。

### 2.2 登录方式

- **内置浏览器（默认）**：GUI 打开 `https://drive.uc.cn/`；UC 登录由 CAS（`api.open.uc.cn`）完成——手机号/密码/微信扫码都可能出现，可能带滑块/验证码，均由真实网页处理。登录成功后跳 `drive.uc.cn/list#/list/all`，GUI 通过 CDP `Network.getAllCookies` 采集 `.uc.cn` 域 Cookie，必需键 `["__puus","__kps","__uid"]` 齐全即导入。**本适配器不伪造登录、不绕验证码。**
- **手工 Cookie / 令牌**：粘贴整行 Cookie（支持 `Cookie:` 前缀、换行、分号分隔）；`__puus` 必需。可只粘贴变化字段（与旧 Cookie 合并）。
- **扫码登录**：`begin_qr/poll_qr/cancel_qr` 明确返回 `Unsupported`——UC 网页端没有公开的扫码状态接口（`uop.uc.cn` 不存在）。`AuthCaps.qr=false, cookie=true, browser=true`。
- **退出登录**：只删除本地 `凭证.json`，不动云端。

### 2.3 登录态失效识别

- HTTP 401 + `{"status":401,"code":31001,"message":"require login [guest]"}` → `Error::Auth`。
- HTTP 200 但返回 **登录页 HTML**（以 `<` 开头 / 含 `<html` / `<!DOCTYPE`）→ `Error::Auth`（提示重新登录）。
- 本地 `expires_at` 只作提示，不硬拦截：交给服务端判定，避免滚动 `__puus` 长传输被本地误判过期。

## 3. 请求规则

### 3.1 通用请求头

```
GET/POST https://pc-api.uc.cn/1/clouddrive/<path>?pr=UCBrowser&fr=pc&uc_param_str=&__dt=1000&__t=<ms>
Cookie: <__puus=...; __pus=...; __kps=...; __kp=...; __uid=...; ...>
Referer: https://drive.uc.cn/
Origin: https://drive.uc.cn
Content-Type: application/json
User-Agent: <Chrome 130 UA>（file/download 用 UC 客户端 UA）
```

- 普通业务接口用网页 Chrome UA 即可；`file/download` 用 UC 客户端 UA（LinkSwift 实测：`uc-cloud-drive/1.8.8 ... Channel/ucpan_other_ch`），避免大文件被 23018 限制。
- 下载直链（OSS）请求头：`Cookie`（完整会话）+ `Referer: https://drive.uc.cn/` + `Origin: https://drive.uc.cn` + `Accept: */*` + UC 客户端 UA。**缺 Referer 会被 CDN 回调拒绝/限速**。

### 3.2 响应包络与错误码

```json
{"status":200,"code":0,"message":"ok","timestamp":...,"data":{...},"metadata":{...}}
```

- 成功：`status=200` 且 `code=0`（`account/info` 例外：`{"success":true,"data":{...},"code":"OK"}`）。
- 常见错误：
  - HTTP 401 / `code=31001` `require login [guest]` → 登录失效。
  - `code=41006` `分享不存在` → 分享不存在/失效。
  - `code=41017` `用户禁止转存自己的分享` → 不能转存自己的分享（映射为可读提示）。
  - 其余 `status>=400` / `code!=0` 保留业务码与消息（`Error::Server`）。
  - 网络类错误只对「连接未建立」重试（避免非幂等 POST 重复执行）。

### 3.3 任务轮询

`GET /task?task_id=...&retry_index=...`；`data.status`：1=running，**2=finish**，3=fail，4=pause。`wait_task_timeout` 轮询到 `2`。删除/重命名/移动/复制/创建分享/转存都走任务（部分移动在 `action_type=1(SYNC)` 下立即成功、响应无 `task_id` 时按成功处理）。

## 4. 接口清单（已实现）

### 4.1 账号 / 容量

| 方法 | 接口 | 说明 |
|---|---|---|
| `account` / `login_cookie` | `GET member?pr=UCBrowser&fr=pc&fetch_subscribe=true&_ch=home` | `data.total_capacity` / `use_capacity` / `member_type`（`NORMAL` 不显示会员字样） |
| 补昵称/UID | `GET https://drive.uc.cn/account/info?fr=pc&platform=pc` | `data.nickname` / `data.uid`；真机实测 Cookie 即可，无需 `st` |
| 容量 | 来自 `member`：`total_capacity` / `use_capacity` → `Quota{total,used,free}` | 真机：10 GiB / 3.85 MB |

### 4.2 文件与目录

| 能力 | 接口 | 请求 |
|---|---|---|
| 列目录 | `GET file/sort` | `pdir_fid=0&_page=1&_size=50&_fetch_total=1&_fetch_sub_dirs=0&_sort=file_type:asc,updated_at:desc`；响应 `data.list`，`metadata._total` |
| 建目录 | `POST file` | `{pdir_fid, file_name, dir_path:"", dir_init_lock:false}` |
| 重命名 | `POST file/rename` | `{fid, file_name}` |
| 删除（进回收站） | `POST file/delete` | `{action_type:2(ASYNC), filelist:[...], exclude_fids:[]}`；**不传 `current_dir_fid`** |
| 移动 | `POST file/move` | `{action_type:1(SYNC), filelist, to_pdir_fid, exclude_fids:[]}` |
| 复制 | `POST file/copy` | `{filelist, to_pdir_fid}`（网页端未暴露，**真机实测可用**） |
| 搜索 | `GET file/search` | `q=<kw>&_page=1&_size=100&_fetch_total=1&_is_hl=1`（可选 `pdir_fid` 目录过滤 + 本地二次过滤） |
| 分类 | `GET file/category` | `cat=video\|document\|audio\|image\|bt`，`_page/_size/_fetch_total/_sort`；`bt` 加 `file_ext=torrent` |
| 写权限探测 | `write_probe()` | 根目录建 `.wp_probe_<hex>` → 删除 → 从回收站彻底删除自己这条记录（只按名字/ID 清理）；**真机 CLI 冒烟已验证** |

- 路径解析：无「完整路径→fid」接口，逐级 `file/sort` 解析，10 秒 TTL 缓存；空列表重试一次（秒级可见性延迟）。
- 条目字段：`fid/file_name/dir/file_type/size/created_at/updated_at(ms)/thumbnail`（目录 `file_type=0`/`dir=true`）。
- 分类映射：`video→video`、`audio/music→audio`、`image/img→image`、`doc/document→document`、`bt→bt`；`app/other/all` 在 UC 分类接口无对应值 → `Unsupported`。
- **分类结果的路径限制**：`file/category` 条目只带 `pdir_fid`、不带完整路径（`file/info` 也不给路径）；适配器把 `path` 填为 `/<文件名>`。根目录条目可直接操作；位于子目录的条目请回到目录浏览里操作（避免用分类结果直接重命名/移动造成误定位）。

### 4.3 上传（4 MiB 分片 + 秒传判定 + OSS）

```
POST file/upload/pre  {ccp_hash_update:true, parallel_upload:true, pdir_fid, dir_name:"",
                       size, file_name, format_type, l_updated_at, l_created_at[, md5, sha1]}
  → data: task_id, finish, upload_id, obj_key, upload_url, bucket, callback, auth_info, auth_info_expried, fid
    metadata: part_size=4194304, part_thread=3
POST file/update/hash {task_id, md5, sha1}            → data.finish=true 时直接 finish（0 字节秒传）
POST file/upload/auth?__partNumber=N  {task_id, auth_info, auth_meta} → data.auth_key
PUT  https://{bucket}.{upload_url_host}/{obj_key}?partNumber=N&uploadId=U
     headers: Content-Type, x-oss-date, x-oss-user-agent, authorization, X-Oss-Hash-Ctx(第2片起)
POST file/upload/auth {task_id, auth_info, auth_meta(complete XML 签名)} → auth_key
POST https://{bucket}.{upload_url_host}/{obj_key}?uploadId=U  (CompleteMultipartUpload XML + x-oss-callback)
POST file/upload/finish {task_id, obj_key} → data.fid
```

- **`upload_url` 组装**（真机）：`upload_url="http://pds.uc.cn"`, `bucket="ul-sz"` → OSS 基址 `https://ul-sz.pds.uc.cn`（`oss_base_from_pre`，兼容已带 bucket 子域/`https` 的情况）。
- **`auth_meta` 签名串**：ali-oss 6.x 规范为
  `PUT\n\n{mime}\n{date}\nx-oss-date:{date}\nx-oss-user-agent:{UA}\n/{bucket}/{key}?partNumber=N&uploadId=U`；
  第 2 片起 `X-Oss-Hash-Ctx:{ctx}`。UC 网页端把该行插在 `x-oss-date:` **之前**（bundle 实测），
  适配器第 1 次按 UC 网页端顺序；若 OSS 返回 403，下一次重试改用标准字典序（`x-oss-date`、`x-oss-hash-ctx`、`x-oss-user-agent`）。**真机大文件（5 MiB+，2 片）上传通过**。
- 第 1 片无 `X-Oss-Hash-Ctx`；从第 2 片起 `X-Oss-Hash-Ctx` 为前缀所有字节的 SHA1 中间状态（base64 JSON `hash_type/h0..h4/Nl/Nh/data/num`）。
- 合并 200/203 都算成功；OSS 日期用 locale 无关的 RFC1123。
- 上传后 `resolve_retry` 等列表可见性（最多 ~3 秒），仍不可见则返回合成条目（上传已成功）。

### 4.4 下载与直链

| 能力 | 接口 | 说明 |
|---|---|---|
| 直链 | `POST file/download`（客户端 UA）`{fids:[fid]}` | 响应 `data[]` 每项含 `fid/file_name/size/download_url`；真机：`https://dl-pc-sz-cf.pds.uc.cn/...` |
| 下载 | `wp-net::download::download` | 带 Cookie/Referer/Origin/UA 头；支持 Range/断点/分段/进度/取消；小文件逐字节校验 |
| 403 兜底 | 强制 `GET member` 刷新 `__puus` 后重试一次 | 回调拒绝（`RequestDeniedByCallback` / `auth miss` / `require login`） |
| 23018 兜底 | `file/v2/play` 云端转码 HLS（`is_hls=true`） | 与夸克同链路；UC 大文件在客户端 UA 下一般不受限，作为兜底保留 |

### 4.5 缩略图

- 条目字段 `thumbnail`（`https://pc-api.uc.cn/1/clouddrive/file/video/thumbnail?fid=...`）优先，兼容 `big_thumbnail` / `preview_url` / `thumb_url`；URL 文本里的字面量 `\u0026` 会还原成 `&`。
- 拉取时带会话 Cookie + 下载头；5 MiB 上限、20 秒超时。

### 4.6 分享

| 能力 | 接口 | 请求 |
|---|---|---|
| 创建分享 | `POST share` | `{fid_list, title, url_type:1公开/2私密, passcode?, expired_type, public_search:0}`；异步任务后 `share/password {share_id}` 回查 URL/提取码 |
| 我的分享 | `GET share/mypage/detail` | `_page/_size/_order_field=created_at&_order_type=desc&_fetch_total=1&_fetch_notify_follow=1`；`data.list[]` 含 `share_id/pwd_id/share_url/passcode/expired_at` |
| 取消分享 | `POST share/delete` | `{share_ids:[...]}`；回查「我的分享」确认（最多 4 次 × 1.5 秒） |
| 校验/预览 | `POST share/sharepage/token {pwd_id, passcode}` → `POST share/sharepage/v2/detail` | token 取 `data.stoken`；v2/detail body 见 `share_detail_body`，含 `stoken`；响应 `data.detail_info.share/list` + `metadata.detail_meta._total` |
| 转存 | `POST share/sharepage/save` | `{to_pdir_fid, fid_list, fid_token_list, pwd_id, stoken, pdir_fid:"0"}`；`fid_list`/`fid_token_list` 成对来自详情 `share_fid_token`（分页收集） |

- 分享 URL：`https://drive.uc.cn/s/<pwd_id>`；提取码解析支持 `?pwd=`、`密码：`、`提取码：`、`访问码：`。
- 提取码策略：显式传入优先；有提取码时 `url_type=2` 并回传 `passcode`。
- 有效期：`0→1(永久)`、`1→2`、`7→3`、`30→4`、`60→5`、`180→7`；非标准天数取不超过请求值的最大档。
- 同账号转存自己的分享 → 服务端 `41017`，映射为可读中文错误（不伪造成功）。

### 4.7 回收站

| 能力 | 接口 | 请求 |
|---|---|---|
| 列表 | `GET file/recycle/list` | `_page/_size/sort=move_recycle_at:desc`；条目主键 `record_id` |
| 恢复 | `POST file/recycle/recover` | `{select_mode:2, only_recycle:false, record_list:[...]}`；**真机：恢复到 `/文件恢复/<YYYYMMDD>/<name>`，不是原路径** |
| 彻底删除 | `POST file/recycle/remove` | `{select_mode:2, record_list:[...]}` |
| 清空 | `POST file/recycle/remove` | `{select_mode:1, record_list:[]}`（网页端 clearAll；失败回退分页逐条 remove） |

- 批量 `recover/remove` 上限 100 条/批；失败时降级逐条以定位具体 `record_id`；分页上限 200 页 × 50。
- **恢复语义（真机实测）**：`recycle/recover` 不会把条目放回原目录，而是放到 `文件恢复/<YYYYMMDD>/`（阿里 clouddrive 的「文件恢复」目录，与回收站 `record_id`/`pdir_fid` 无关）。调用方（GUI/CLI/E2E）恢复后要在 `/文件恢复` 下找条目；E2E 已按此断言并清理（删除只针对 `uc_e2e_*`，日期目录空时才一并删除）。
- 不操作深度回收站（`file/deep_recycle/*`）。

### 4.8 未接入 / 不支持（如实标注）

| 能力 | 状态 | 原因 |
|---|---|---|
| 扫码登录（`begin_qr/poll_qr`） | ❌ `Unsupported` | UC 网页端无公开扫码状态接口；网页登录走 CAS（手机号/密码/微信扫码） |
| 上传记录 `upload_records` | ❌ `false` | 只有下载记录接口 `download/list`（网页端「传输记录」），非上传记录；不伪造 |
| 云添加/离线下载 `cloud_add/cloud_tasks` | ❌ `false` | 网页端 `offline/download/parse|submit` 请求体需 `X-U-Content-Encoding: wg` + `window.encryption(...)` 加密，未逆清，不伪造 |
| 秒传预检 `try_flash_import_md5` | ❌ 默认不支持 | 需要上传会话（`upload/pre`）；未单独暴露 0 字节秒传预检 |
| 分类 `app/other/all` | ❌ `Unsupported` | UC `file/category` 仅支持 video/document/audio/image/bt |
| 深度回收站 | ❌ 不接入 | `file/deep_recycle/*` 为二次回收站，避免误删不可恢复数据 |
| 分享转存到同账号 | ❌ 服务端拒绝 | `41017`，返回可读提示 |
| 视频在线播放（`file/v2/play`） | 🟡 仅作下载 23018 兜底 | 未单独做 HLS 播放器验证 |

## 5. 模块结构

```
crates/wp-drive-uc/
├── Cargo.toml
├── src/
│   ├── lib.rs        # 常量/Drive 实现/错误分类/URL 构建 + 单测
│   ├── session.rs    # Cookie 会话/凭证 0600 原子写/请求层/Set-Cookie 滚动/HTML 登录页识别/任务轮询
│   ├── auth.rs       # Cookie 登录、member + account/info 账号解析、退出
│   ├── files.rs      # file/sort 路径解析缓存、建目录/重命名/删除/移动/复制/搜索/分类
│   ├── upload.rs     # 4 MiB 分片 + SHA1 中间状态 + OSS 签名/合并 + 秒传判定
│   ├── download.rs   # 直链获取/下载头/403 刷新重试/23018 兜底
│   ├── share.rs      # 分享创建/列表/取消/校验/转存（v2/detail + save）
│   ├── recycle.rs    # 回收站列表/恢复/彻底删除/清空
│   ├── thumbnail.rs  # 缩略图提取与拉取
│   └── play.rs       # file/v2/play HLS（23018 兜底）
└── tests/real_account.rs  # 真机 E2E（#[ignore]，UC_LOGIN / UC_LOGIN_FILE）
```

## 6. 关键坑位（真机记录）

1. **API 主机不是 `drive.uc.cn`**：`drive.uc.cn/1/clouddrive/...` 返回 SPA 登录页 HTML（HTTP 200）；必须是 `pc-api.uc.cn/1/clouddrive`。未带登录态时 `pc-api` 返回 HTTP 401 `code=31001`。
2. **登录态失效可能返回 HTML**：`handle_response` 对非 JSON 且像 HTML 的响应映射为 `Error::Auth`，避免「响应不是合法 JSON」的误导。
3. **`member` 参数**：`fetch_subscribe=true&_ch=home`；`member_type=NORMAL` 是普通用户（不要显示成会员）。
4. **`account/info`**：真机 `GET https://drive.uc.cn/account/info?fr=pc&platform=pc` 仅靠 Cookie 即返回 `nickname/uid`；`data.mobilekps` 是加密串，不当作明文手机号。
5. **`file/sort` 排序**：网页端用 `_fetch_sub_dirs=0&_sort=file_type:asc,updated_at:desc`；`file_type=0`/`dir=true` 是目录。
6. **上传 OSS 域名**：`upload/pre` 返回 `upload_url=http://pds.uc.cn` 与 `bucket=ul-sz`；实际请求 `https://ul-sz.pds.uc.cn/...`（不是裸 `pds.uc.cn`）。`part_size=4194304`、`part_thread=3`。
7. **`auth_meta` 顺序**：UC 网页把 `X-Oss-Hash-Ctx` 插在 `x-oss-date:` 前；适配器优先该顺序，403 时回退标准字典序（真机 2 片上传通过）。
8. **`share/batch` 单条查询 500**：创建分享后回查用 `POST share/password {share_id}`（返回 `share_url/pwd_id/passcode/expired_at`）；列表用 `share/mypage/detail`。
9. **`v2/detail` 结构**：分享与文件列表在 `data.detail_info.share` / `data.detail_info.list`，总数在 `metadata.detail_meta._total`；列表项带 `share_fid_token`，转存必须与 `fid` 成对。
10. **`move` 需 `action_type=1(SYNC)`**；无 `action_type` 时服务端行为不稳定。移动/删除后路径解析有秒级可见性延迟（E2E 轮询确认旧路径消失）。
11. **复制 `file/copy`**：网页 bundle 未暴露该端点，但服务端可用（真机复制成功并已清理副本）；保留 `move_copy=true`。
11.1 **回收站恢复不是放回原路径**：真机 `file/recycle/recover` 后条目出现在 `/文件恢复/<YYYYMMDD>/<name>`；E2E 已据此定位并清理（`cleanup_restored_folder`）。
12. **下载直链必须带 Referer/Cookie**；缺 Referer 会被 OSS 回调拒绝/限速。UC 客户端 UA 对 `file/download` 更稳。
13. **Cookie `__puus` 非 HttpOnly**：内置浏览器可经 `document.cookie`/`getAllCookies` 读到；`__pus` 是 HttpOnly，不强制。
14. **缩略图重定向要手动跟随**：`file/video/thumbnail` 302 到 CDN（`thumb-c.cdn.yun.cn` / `img-view-c-sz.drive.uc.cn`）；用 reqwest 自动跟随重定向会得到 **403**（同 URL 手动跟随/curl 均 200），适配器因此关闭自动重定向、手动逐跳跟随（`Policy::none()` + 最多 5 跳），真机拿到 2038B WebP。缩略图 URL 需带会话 Cookie。
15. **写权限探测不能先建后按路径删**：刚建的目录在列表里有可见性延迟，`resolve(path)` 可能命中「列表还没有它」的 10 秒缓存而删不掉；`write_probe` 改用 `ensure_dir` 返回的 fid 直接 `file/delete`（`delete_fids`），再从回收站按名字/ID 彻底删除。
16. **路径缓存 TTL=10s 会掩盖可见性变化**：删除/移动后若立刻 `stat` 旧路径，可能命中缓存；E2E 用「等 11 秒再查」的 `wait_gone` 处理（真机服务器实际状态在 1–2 秒内已更新）。

## 7. 能力矩阵（`DriveCaps`）

| 能力 | 值 | 真机验证 |
|---|---|---|
| auth.cookie / auth.browser | ✅ true | ✅ 浏览器登录+手动 Cookie |
| auth.qr | ❌ false | — |
| mkdir / rename / delete / move_copy | ✅ | ✅ 建目录/重命名/删除/移动/复制 |
| list / stat / 逻辑路径 | ✅ | ✅ |
| search | ✅ | ✅ |
| categories | ✅ | ✅ video/doc/image/audio/bt（app 明确 Unsupported） |
| direct_link / download | ✅ | ✅ 直链 + 下载逐字节一致（小文件 + 5 MiB 多分片） |
| upload | ✅ | ✅ 3.7 KB 单片 + 5.25 MB 2 片 |
| recycle（list/restore/delete/clear） | ✅ | ✅ 列表/恢复/彻底删除（清空单接口未在真机对真实回收站执行，见 §10） |
| share（create/list/cancel/info/save） | ✅ | ✅ 创建/列表/解析/取消；转存见 §10 |
| thumbnail | ✅ | ✅ 条目 URL 提取/拉取（真机抓包确认 URL 需登录 Cookie） |
| upload_records / cloud_add / cloud_tasks | ❌ false | — |
| share_info / share_save | ✅ | ✅ 解析；同账号转存被 41017 拒绝 |

## 8. 验证记录

### 8.1 单元测试（离线）

`cargo test -p wp-drive-uc --lib` → **69 passed; 0 failed**（`cargo test` 默认离线，不依赖网络/账号）。

覆盖：URL 构建与中文编码、业务状态/HTTP 错误分类、Cookie 文本解析、`member`/`account/info` 字段映射、`NORMAL` 普通用户、容量换算、路径缓存 TTL、`map_entry` 目录/缩略图/时间戳、删除/移动/复制请求体、`source_guard`、搜索、分类、回收站映射与请求体、OSS 签名串两种顺序、`oss_base_from_pre`、SHA1 中间状态向量、分片规划、合并 XML、分享链接解析（含抗 `code=`/`pwd=` 误判）、`expired_type` 映射、分享创建/详情/转存请求体、策略错误映射、任务轮询退避与超时文案等。

### 8.2 真机 E2E（`tests/real_account.rs`，`#[ignore]`）

命令见 §9。2026-12-31 真机结果：**`1 passed; 0 failed`（38.76s）**，使用真实账号（昵称/UID/容量 10 GiB 已脱敏记录），逐项通过：

| 步骤 | 结果 | 真机观测 |
|---|---|---|
| 登录（Cookie：`__puus/__pus/__kps/__kp/__uid/__ktd/ctoken/_c_WBKFrO`） | ✅ | 8 个字段，`__puus=有`；`account()` 复读一致 |
| 账号/容量 | ✅ | `display_name=测试昵称`（脱敏）、`uid=<脱敏>`、`vip` 空（`member_type=NORMAL`）、`total=10 GiB`、`used≈3.85 MB`、`free=total-used` |
| 根目录/stat/list | ✅ | 根 3 项；`stat("/")` 为目录 |
| 递归建目录 | ✅ | `/uc_e2e_<hex>/sub` |
| 小文件上传（3,731 B） | ✅ | 首轮真机经 OSS 单片完成；末轮内容相同命中秒传（`update/hash finish=true`，0 字节） |
| 直链 | ✅ | `https://dl-pc-sz-cf.pds.uc.cn/...`，带 Cookie/Referer/Origin/UA 头 |
| 下载 + 逐字节校验 | ✅ | 小文件、5.25 MB 大文件均与本地字节一致 |
| 大文件上传（5,255,225 B） | ✅ | 首轮真机 2 片 OSS 分片（4 MiB + 1 MiB）通过；末轮命中秒传 |
| 重命名 | ✅ | 改名后列表只见新名 |
| 移动（文件→子目录） | ✅ | `action_type=1(SYNC)`；旧路径在缓存 TTL 过期后不可见 |
| 复制 | ✅ | `file/copy` 成功（`copied=true`），副本已删除 |
| 搜索 | ✅ | `"uc_e2e_big"` 命中 2 项（大文件 + 复制/重命名后的条目） |
| 分类 | ✅ | `video` 返回 1 项；`doc/image/audio/bt` 可调用；`app` 明确报 Unsupported |
| 分享创建 | ✅ | `share_id`、`url=https://drive.uc.cn/s/<pwd_id>`、`pwd=abcd`、7 天有效期 |
| 我的分享列表 | ✅ | 包含刚创建的分享 |
| 分享详情解析 | ✅ | `title=uc_e2e_share`、`files=1`（`share_fid_token` 可收集） |
| 取消分享 | ✅ | 列表回查确认已消失 |
| 回收站删除→列表 | ✅ | `record_id=...-recycleV2`，`dir=true` |
| 回收站恢复 | ✅ | record 离开回收站；条目出现在 **`/文件恢复/20261231/<name>`**（2 个文件） |
| 再删除→彻底删除 | ✅ | 恢复目录再删除→回收站→`recycle/remove`→列表确认消失 |
| 收尾清理 | ✅ | 根目录/回收站/分享均回到测试前状态（`/文件恢复` 副产物也已彻底清理） |

> 另一轮（同一天较早运行）验证了 OSS 分片上传未命中秒传的真实路径（小文件 1 片、大文件 2 片）；末轮验证了秒传命中路径。两条上传分支均真机通过。

### 8.3 其它验证

| 检查 | 结果 |
|---|---|
| `cargo test -p wp-drive-uc --lib` | ✅ 69 passed; 0 failed |
| `cargo check --workspace`（本地 NVMe target，含 wp-gui/wp-cli/wp-transfer） | ✅ Finished（0 error） |
| `cargo test -p wp-core` | ✅ 25 passed; 0 failed（+1 ignored doctest） |
| `cargo test -p wp-gui` | ⏭️ **未跑**（按 lead 统一安排：合并后由 lead 统一跑全量；本适配器对 wp-gui 的改动已随 `cargo check --workspace` 编译通过） |
| 真机 E2E（`real_account`，`#[ignore]`） | ✅ 1 passed; 0 failed（多轮：28.30s / 38.76s / 48.34s；最新一轮 48.34s，含缓存 TTL 等待） |

### 8.4 CLI 冒烟（真机，独立数据目录 `/tmp/uc_cli_data`，`--drive uc`）

`login-cookie` → `caps` → `account` → `mkdir` → `upload` → `ls` → `stat` → `link` → `download`（`cmp` 逐字节一致 `DOWNLOAD_CMP=OK`）→ `rename` → `search` → `categories video` → `thumb "<根目录样例视频>"`（**2038 字节 WebP**）→ `share --days 7 --password abcd`（返回 `share_id`/`https://drive.uc.cn/s/<pwd_id>`）→ `shares` → `share-info`（files=1）→ `cancel-shares` → `rm` → `recycle-list` → `recycle-delete` → `write-probe`（返回「UC 网盘写入正常」）。全部成功；测试数据清理后根目录/回收站/分享均回到测试前状态。

## 9. 复现

```bash
cd 网盘管理_V10_wt/uc

# 1) 离线单测（本地 target，避免共享 target 交叉污染）
CARGO_TARGET_DIR=$PWD/target CARGO_BUILD_JOBS=4 cargo test -p wp-drive-uc --lib

# 2) 真机 E2E（先在浏览器登录 drive.uc.cn，导出整行 Cookie 到文件；__puus 必需）
UC_LOGIN_FILE=/path/to/uc_cookie.txt \
  CARGO_TARGET_DIR=$PWD/target CARGO_BUILD_JOBS=4 \
  cargo test -p wp-drive-uc --test real_account -- --ignored --nocapture
# 或：UC_LOGIN='__puus=...; __kps=...; __uid=...'

# 3) CLI 冒烟（隔离数据目录）
export WP_DATA_DIR=/tmp/uc_cli_data
CARGO_TARGET_DIR=$PWD/target CARGO_BUILD_JOBS=4 cargo run -p wp-cli -- --drive uc login-cookie @/path/to/uc_cookie.txt
CARGO_TARGET_DIR=$PWD/target CARGO_BUILD_JOBS=4 cargo run -p wp-cli -- --drive uc account
# ... ls / stat / mkdir / upload / download / link / rename / rm / search / categories / recycle-list / share-create / write-probe
```

脱敏：本文件中的 Cookie/手机号/分享链接均为假值；真实 Cookie 只保存在 `/tmp` 或 `_archive/uc/`（不入库）。E2E 只创建并清理 `uc_e2e_*` 前缀的数据（根目录 + 回收站 + 分享），不触碰用户其它文件、不 `recycle_clear` 用户回收站。

## 10. 已知限制 / 未验证项（如实）

- **`recycle_clear`（清空回收站）**：实现为 `remove {select_mode:1, record_list:[]}`（网页端 clearAll 同款），E2E **未**对真实回收站执行清空（避免清掉用户已有回收站条目）；仅验证了 `recycle_list/restore/delete`。
- **回收站恢复落点**：真机恢复进入 `/文件恢复/<YYYYMMDD>/`（非原路径）；已在 E2E 与清理逻辑中处理，文档如实标注。
- **`save_shared`（转存他人分享）**：协议已按 `share/sharepage/save` + `detail_info.list[].share_fid_token` 实现，逻辑/请求体有单测；用**同账号**测试分享时预期被 `41017` 拒绝，未用第二个真实账号验证成功转存。
- **上传 `auth_meta` 顺序**：真机 2 片 OSS 上传按 UC 网页端顺序一次通过；标准字典序兜底分支未在真机触发（无 403 场景）。
- **上传秒传**：真机已自然触发 `update/hash finish=true` 秒传命中（重复内容第二次上传，跳过 OSS 分片并返回原 fid）；`upload/pre finish=true` 分支未单独构造。
- **分享转存成功路径**：未用第二个账号正向验证（同账号被 41017 拒绝）；`save` 请求体与 `fid_token` 收集有单测。
- **23018 大文件兜底 / HLS 播放**：未触发（客户端 UA 下小/中文件直链正常）。
- **分享创建打开取码（`url_type=2`）与列表/取消/解析已在真机验证**；分享 `share/password` 返回的 `share_url` 与 `pwd_id` 已验证。
- **刷新 `__puus`**：滚动 Set-Cookie 捕获/写回有单测与代码路径；真机一次会话内未等到过期刷新场景。
- **`account` 手机号**：`account/info` 只返回 `mobilekps`（加密），`user_name` 为空；展示名/UID/容量均正常。
- **`cargo test -p wp-gui`**：未跑（按 lead 统一安排合并后由 lead 跑全量）；本适配器在 wp-gui 的改动点（工厂、登录对话框、内置浏览器登录、敏感词类型）已通过 `cargo check --workspace`，但**未在 GUI 里实际点击验证**内置浏览器登录按钮全链路（本次真机是用同一登录内核+CDP 打开 `drive.uc.cn` 让用户真实登录，再采集 Cookie 验证适配器；GUI 侧 `poll_cookies`/`format_cookie_header` 复用通用实现，必需键 `["__puus","__kps","__uid"]` 与本次采集一致）。
- **GUI 验收钩子（`--features acceptance` 注入测试 Cookie）** 未跑。
- **深度回收站 / 离线下载 / 上传记录**：未接入（见 §4.8），`caps` 如实为 `false`。
- **分享转存到同账号**：明确报错，不伪造成功。
- 11 个适配器并行开发期间机器负载高，编译/测试耗时显著变长；所有验证使用本 worktree 的本地 `target/`（避免共享 target 的 rlib 污染）。
- 「不发布」：未 push/tag/release、未改版本号、未写更新日志、未上传产物。
