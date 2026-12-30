# PikPak 适配器（`wp-drive-pikpak`）

> 接入时间：2026-12-31（**本地改动，未发布**：无 push / tag / release / 版本号 / 更新日志）。
> 目标服务：PikPak（`mypikpak.com`，海外私密云盘）。
> 逆向来源：内置 Chromium 登录真实网页 + CDP 抓包 + 网页端 bundle 静态分析（2026-12 版本）
> + 真实账号接口实测。
>
> 所有示例值均已脱敏（`fake-*` / `13800001234` / `ap1FAKEUSER` / `VPA6fake…` 等）；
> 真实 token / cookie / 邮箱 / 手机号 / 用户 ID 不写入仓库、文档与提交。

## 1. 结论速览

| 项 | 状态 |
|---|---|
| 网络可达 | ✅ 本机直连可达：`mypikpak.com` DNS `43.156.146.72`、HTTPS 200（0.56s）；`api-drive.mypikpak.com` / `user.mypikpak.com` / `upload-a10b.mypikpak.com` 均可解析访问 |
| 登录（内置浏览器） | ✅ 真实账号登录成功（邮箱 + 密码，由用户在内置 Chromium 窗口中自行完成；未伪造登录/未绕验证码） |
| 账号 / 容量 | ✅ 真实接口：`GET user.mypikpak.com/v1/user/me`、`GET api-drive.mypikpak.com/drive/v1/about`、`GET …/privilege/vip` |
| 列目录 / stat / 路径解析 | ✅ 真实账号验证 |
| 建目录 / 重命名 / 删除（回收站） | ✅ 真机验证 |
| 移动 / 复制 | ✅ 真机验证（批量任务） |
| 下载直链 + Range | ✅ 真机验证（206；`web_content_link` 免登录、带 TTL） |
| 上传（SHA1 + 阿里云 OSS STS PUT） | ✅ 真机验证，下载回读逐字节一致；0 字节文件真机验证 |
| 搜索 | ✅ 服务端 `filters.name.contains` 全盘搜索（目录范围由适配器过滤） |
| 分类浏览 | 🟡 video/audio/image 用服务端 MIME 前缀（真机验证参数可用）；doc/app/other 客户端按 MIME 归类；`other`/`all` 真机命中上传文件 |
| 缩略图 | 🟡 列表/详情 `thumbnail_link` 为 CDN 直链（真机验证可访问）；E2E 仅在根目录存在带缩略图条目时校验 |
| 分享（创建/列表/取消/解析） | ✅ 真机验证（`publiclink`、`expiration_days` 语义） |
| 分享转存（`share_save`） | 🟡 真机仅验证「同账号转存被拒（`file_restore_own`）」；成功路径**未真机验证**（无第二账号） |
| 回收站（列/恢复/彻底删/清空） | ✅ 列表/恢复/彻底删除真机验证；清空接口在空回收站时验证 200（未对含用户数据的回收站执行，避免误删） |
| 写权限探测 `write_probe` | ✅ 真机验证（自建自删，无残留） |
| 云添加（离线下载/BT）/ 上传记录 | ❌ 网页端有对应页面，但接口未逆向/未验证 → `caps=false`，方法返回 `Unsupported`（不伪造） |

> 真实账号 E2E（`tests/real_account.rs`）与单测结果见 §7。

## 2. 命名与接入点

| 项 | 值 |
|---|---|
| slug | `pikpak` |
| crate | `wp-drive-pikpak` |
| `DriveKind` | `PikPak` |
| label | `PikPak` |
| icon | `P` |
| 品牌色 | `[30, 144, 255]` |

接入位置（均为**最小新增**，不重构他人代码）：

- `Cargo.toml`：workspace `members` + `[workspace.dependencies]` 加 `wp-drive-pikpak`；
- `crates/wp-core/src/model.rs`：`DriveKind::PikPak`、`ALL`（长度 8→9）、`slug/label/icon/brand_color`；
- `crates/wp-core/src/config.rs`：`default_drives` 加 `DriveConfig::new("pikpak", DriveKind::PikPak, "PikPak")`；
- `crates/wp-gui/Cargo.toml`、`crates/wp-cli/Cargo.toml`：依赖；
- `crates/wp-gui/src/app.rs`：工厂分派 `DriveKind::PikPak => wp_drive_pikpak::create(init)`；缺登录内核时不切扫码而是切 Cookie 手动入口（与联通/移动一致）；
- `crates/wp-cli/src/main.rs`：工厂分派；
- `crates/wp-gui/src/dialogs.rs`：`drive_kind_desc`、令牌提示、`cookie_required`（`access_token`）、`cookie_howto`、`login_url`、`cookie_placeholder`、`browser_footer_hint` 及 `cookie_check` 单测；
- `crates/wp-gui/src/browser_login.rs`：`login_url`（`https://mypikpak.com/zh-CN`）、`required_cookie_keys`（空，登录态在 localStorage）、`cookie_domain_matches`（mypikpak.com / mypikpak.net / pikpak.com）、`poll_pikpak_credentials`（读 localStorage + deviceid）、主循环 `polled` 分支、`Started` 提示、单测；
- `crates/wp-gui/src/pages/guard_page.rs`：敏感词类型列表加 PikPak；
- `crates/wp-transfer/src/engine.rs`：`default_instance_concurrency` 加 `DriveKind::PikPak => 4`；
- 新建 `crates/wp-drive-pikpak/`、`crates/wp-drive-pikpak/tests/real_account.rs`、本文件；
- 未改 `README.md` / `docs/API_COVERAGE.md`（批次多、易冲突，留给 lead 统一整理；如需可照 §3 表格加一行）。

## 3. 协议

### 3.1 基地址

| 用途 | 地址 |
|---|---|
| Drive API | `https://api-drive.mypikpak.com/drive/v1`（网页端 `E.Sc`） |
| 用户 API | `https://user.mypikpak.com`（`E.AS`） |
| 会员 API | `https://api-drive.mypikpak.com/vip/v1`（`E.v5`） |

### 3.2 登录与凭据

网页端（`mypikpak.com`）使用 OAuth。用户用邮箱/手机/Google/Facebook/Apple/扫码登录后：

- `localStorage["credentials_YUMx5nI8ZU8Ap8pm"]` =
  ```json
  {"token_type":"Bearer","access_token":"eyJ…","refresh_token":"os.…",
   "expires_in":7200,"sub":"ap1FAKEUSER","expires_at":"2026-12-30T18:48:38.368Z"}
  ```
- `localStorage["deviceid"]` = `wdi10.<32位hex>xxxx…`（后 32 位固定 `x` 占位）；接口 `x-device-id`
  与验证码签名只取其中 32 位 hex（`split(".").pop().substring(0, 32)`）。
- Cookie 仅有 `pp_user_id` / `pp_locale` 等辅助字段，**没有** access_token；因此适配器登录态以
  localStorage 凭据为准，`cookie` 只是辅助。

`login_cookie` / `login_token` 统一走 `session::parse_login_input`，支持：

1. 内置浏览器回传 JSON：`{"credentials": {...}, "deviceid": "wdi10.…", "cookies": "…"}`；
2. `credentials` 为 JSON 字符串、或直接就是 localStorage 里那段凭据 JSON；
3. 键值文本：`access_token=…; refresh_token=…; deviceid=…; pp_user_id=…`（可带 `Cookie:` / `Authorization:` 前缀）；
4. 裸 access_token（`eyJ…`）或裸 refresh_token（`os.…`）；`Authorization: Bearer …`；
5. 只有 refresh_token 时先用它换 access_token，再校验账号。

解析后写 `data_dir/session.json`（仅本机）；缺 `deviceid` 时生成 32 位 hex 并补 `wdi10.<id>xxxx…`。
`logout` 只清本地会话文件，不动云端。

### 3.3 令牌刷新（真机验证）

```http
POST https://user.mypikpak.com/v1/auth/token
Content-Type: application/json
x-client-id: YUMx5nI8ZU8Ap8pm
x-device-id: <32位hex>
x-client-version: 1.0.0

{"client_id":"YUMx5nI8ZU8Ap8pm","grant_type":"refresh_token","refresh_token":"os.…"}
```

→ `{token_type, access_token, refresh_token, expires_in, sub}`（**无需 client_secret**）。
适配器在 access_token 过期前 60 秒、或收到 401 / `error_code=16` 时自动续期一次并重放请求。

### 3.4 验证码签名与 `x-captcha-token`（关键，真机比对）

网页端每个业务请求都要 `x-captcha-token`。按「操作名」申请：

```http
POST https://user.mypikpak.com/v1/shield/captcha/init
x-client-id: YUMx5nI8ZU8Ap8pm
x-device-id: <32位hex>
x-client-version: 1.0.0
accept-language: zh-CN

{"client_id":"YUMx5nI8ZU8Ap8pm",
 "action":"GET:/drive/v1/about",
 "device_id":"<32位hex>",
 "meta":{"captcha_sign":"1.<签名>","client_version":"undefined",
         "package_name":"drive.mypikpak.com","user_id":"ap1FAKEUSER",
         "timestamp":"1798632028566"}}
```

→ `{"captcha_token":"ck0.…","expires_in":300}`（若返回非空 `url` 则是浏览器挑战，纯接口无法完成）。

**`captcha_sign` 算法**（`pikcloud_D8SvsxCC.js` 的 `j(algorithms, S)`）：

```text
S   = clientId + clientVersion + packageName + deviceUuid + timestamp
acc = S
for salt in SALTS: acc = md5_hex(acc + salt)          # 10 个盐，顺序不可换
captcha_sign = "1." + acc
```

常量：

- `clientId = YUMx5nI8ZU8Ap8pm`
- `clientVersion = "undefined"`（网页端 bundle 里就是字符串 `undefined`）
- `packageName = drive.mypikpak.com`
- `timestamp = "1798632028566"`（网页端 bundle 里**固化的构建期毫秒值**，不是当前时间）
- `SALTS`（按顺序）：
  `fyZ4+p77W1U4zcWBUwefAIFhFxvADWtT1wzolCxhg9q7etmGUjXr`、
  `uSUX02HYJ1IkyLdhINEFcCf7l2`、
  `iWt97bqD/qvjIaPXB2Ja5rsBWtQtBZZmaHH2rMR41`、
  `3binT1s/5a1pu3fGsN`、
  `8YCCU+AIr7pg+yd7CkQEY16lDMwi8Rh4WNp5`、
  `DYS3StqnAEKdGddRP8CJrxUSFh`、
  `crquW+4`、
  `ryKqvW9B9hly+JAymXCIfag5Z`、
  `Hr08T/NDTX1oSJfHk90c`、
  `i`

**真机比对**：设备 uuid `57f5d3d4ec1944119dd4cc625b9dfe87` → 本机浏览器 localStorage 缓存里
实际出现的 `captcha_sign` 为 `1.3d2a3c066c99d44f45b03e52183944b1`，与实现一致（单测固化）。

`action` 规则（与网页端 `$http` 包装一致）：`<METHOD>:<pathname>`，**不含 query**，例如
`GET:/drive/v1/files`、`POST:/drive/v1/files`、`PATCH:/drive/v1/files/<id>`、
`POST:/drive/v1/files:batchTrash`、`POST:/drive/v1/share`。适配器按 action 缓存令牌（提前 20 秒失效）。

### 3.5 业务请求头

```http
Authorization: Bearer <access_token>
x-user-id: <sub>
x-client-id: YUMx5nI8ZU8Ap8pm
x-device-id: <32位hex>
x-client-version: 1.0.0
x-captcha-token: <ck0.…>
Content-Type: application/json
Accept-Language: zh-CN
```

`GET https://user.mypikpak.com/v1/user/me` **不需要** `x-captcha-token`（真机验证）。
`GET /drive/v1/about` 等 Drive 接口不带 `x-captcha-token` 会返回
`{"error":"captcha_invalid","error_code":9,"error_description":"验证码无效","details":[{"detail":"captcha_token is empty"}]}`
（真机验证）。

### 3.6 错误包络

```json
{"error":"captcha_invalid","error_code":9,"error_description":"验证码无效","error_url":"",
 "details":[{"@type":"type.googleapis.com/google.rpc.DebugInfo","stack_entries":[],"detail":"…"}]}
```

- `error_code=9` / `captcha_invalid` / `captcha_required` → 清掉该 action 的验证码缓存并重试一次；
- `error_code=16` / `unauthenticated` / HTTP 401 → 用 refresh_token 续期后重试一次；
- 其它 → `Error::server(code, "PikPak <描述>（<detail>）[<error>]")`；
- 已知业务错误：`file_restore_own`（code 9，「不允许转存自己的文件或文件夹」）、
  `file_not_found`（code 5）、`invalid_argument`（code 3）。

### 3.7 接口表（均真机验证，除特别标注）

| 功能 | 方法与路径 | 说明 |
|---|---|---|
| 用户信息 | `GET user.mypikpak.com/v1/user/me` | `{sub,name,email,password,created_at}`；无需验证码 |
| 容量 | `GET /drive/v1/about` | `quota.{limit,usage,usage_in_trash}`（**字符串字节数**） |
| 会员 | `GET /drive/v1/privilege/vip` | `data.{status,type,expire}`；on `novip`/`invalid` → 「普通用户」 |
| 列表 | `GET /drive/v1/files?parent_id=<id>&limit=100&thumbnail_size=SIZE_LARGE&with_audit=true&filters={"trashed":{"eq":false},"phase":{"eq":"PHASE_TYPE_COMPLETE"}}&unzip_password=` | 网页端同参（`limit=500`）；翻 `next_page_token`；根 `/` ↔ `parent_id=""` |
| 详情 | `GET /drive/v1/files/<id>` | 含 `web_content_link`/`links`/`medias`/`hash`/`phase`/`thumbnail_link` |
| 建目录 | `POST /drive/v1/files` `{"kind":"drive#folder","parent_id":"<id>","name":"…"}` | → `{file:{id,…}}` |
| 改名 | `PATCH /drive/v1/files/<id>` `{"name":"…"}` | → 文件对象 |
| 移动 | `POST /drive/v1/files:batchMove` `{"ids":[…],"to":{"parent_id":"<id>"}}` | → `{task_id}`（异步） |
| 复制 | `POST /drive/v1/files:batchCopy?unzip_password=` `{"ids":[…],"to":{"parent_id":"<id>"},"with":[]}` | → `{task_id}`（异步） |
| 删除进回收站 | `POST /drive/v1/files:batchTrash` `{"ids":[…]}` | → `{task_id}` |
| 回收站列表 | `GET /drive/v1/files?parent_id=*&limit=100&with_audit=true&filters={"trashed":{"eq":true},"phase":{"eq":"PHASE_TYPE_COMPLETE"}}` | `parent_id=*` = 全盘 |
| 恢复 | `POST /drive/v1/files:batchUntrash` `{"ids":[…]}` | → `{task_id}` |
| 彻底删除 | `POST /drive/v1/files:batchDelete` `{"ids":[…]}` | → `{task_id}` |
| 清空回收站 | `PATCH /drive/v1/files/trash:empty` | 空回收站时 → `{"task_id":""}` |
| 搜索 | `GET /drive/v1/files?parent_id=*&limit=100&filters={"name":{"contains":"<kw>"},"trashed":{"eq":false},"phase":{"eq":"PHASE_TYPE_COMPLETE"}}` | 大小写不敏感、即时；网页端本身是本地索引 |
| 分类（video/audio/image） | 同搜索列表，`filters` 加 `"mime_type":{"prefix":"video"}` | 真机验证 `prefix` 生效 |
| 创建分享 | `POST /drive/v1/share` `{"file_ids":[…],"share_to":"publiclink","expiration_days":7,"pass_code":"","title":"…"}` | → `{share_id,share_url,pass_code,share_text}` |
| 分享列表 | `GET /drive/v1/share/list?limit=100&thumbnail_size=SIZE_LARGE` | → `data[]`（`share_id,share_url,pass_code,expiration_days,expiration_at,title,share_status,…`） |
| 分享解析 | `GET /drive/v1/share/detail?share_id=<id>&pass_code=<pw>&limit=100&thumbnail_size=SIZE_LARGE` | → `{share_status,share_status_text,files[],pass_code_token,next_page_token}` |
| 取消分享 | `POST /drive/v1/share:batchDelete` `{"ids":[…]}` | → `{}` |
| 转存分享 | `POST /drive/v1/share/restore` `{"share_id","pass_code_token","file_ids":[…],"parent_id":"<id>"}` | 同账号被拒 `file_restore_own`；成功路径**未验证** |
| 上传（初始化） | `POST /drive/v1/files` `{"kind":"drive#file","parent_id":"<id>","name":"…","size":"26","hash":"<SHA1大写>","upload_type":"UPLOAD_TYPE_RESUMABLE","folder_type":"NORMAL"}` | → `{upload_type,resumable:{provider:"PROVIDER_ALIYUN",params:{…}},file:{…},task:{…}}`；0 字节 → `UPLOAD_TYPE_UNKNOWN` + `phase=PHASE_TYPE_COMPLETE` |
| 上传（数据） | `PUT https://<endpoint>/<key>`（`cname=true`） | 阿里云 OSS STS 签名；见 §3.8 |
| 事件（操作记录） | `GET /drive/v1/events?limit=<n>&thumbnail_size=SIZE_SMALL` | 真机返回 `TYPE_RESTORE` 等；**未**用于上传记录 |

## 4. 上传细节（阿里云 OSS STS，真机验证）

`POST /drive/v1/files` 的响应示例（脱敏）：

```json
{"upload_type":"UPLOAD_TYPE_RESUMABLE",
 "resumable":{"kind":"drive#resumable","provider":"PROVIDER_ALIYUN",
   "params":{"access_key_id":"STS.fake","access_key_secret":"fake-secret",
     "bucket":"vip-lixian-07","cname":"true","endpoint":"upload-a10b.mypikpak.com",
     "key":"upload_tmp/<SHA1>_<时间戳>","expiration":"2026-12-31T12:57:45.000+08:00",
     "security_token":"CAIS…"}},
 "file":{"id":"VPA6fakeFile","name":"a.txt","size":"26","phase":"PHASE_TYPE_PENDING",…},
 "task":{"id":"VPA6fakeTask","type":"upload",…}}
```

数据 PUT（真机验证）：

```text
PUT https://upload-a10b.mypikpak.com/upload_tmp/<SHA1>_<ts>      # cname=true 时直接用 endpoint
Date: <RFC1123 GMT>
Content-Type: application/octet-stream
x-oss-security-token: <security_token>
Authorization: OSS <access_key_id>:<base64(HMAC-SHA1(access_key_secret, StringToSign))>

StringToSign = "PUT\n" + "" + "\n" + Content-Type + "\n" + Date + "\n"
             + "x-oss-security-token:" + security_token + "\n"
             + "/" + bucket + "/" + key
```

踩坑记录（均真机踩过）：

1. **签名串里不能多插行**；`StringToSign` 的第二个字段（Content-MD5）为空串，第三是
   `Content-Type`、第四是 `Date`，随后是排序后的 `x-oss-*` 头（这里只有 `x-oss-security-token`）。
2. **即使走 CNAME 主机，CanonicalizedResource 也必须是 `/<bucket>/<key>`**（不是 `/<key>`）；
   否则 `SignatureDoesNotMatch`。
3. `endpoint` 主机可解析（本机 `upload-a10b.mypikpak.com` → `47.79.49.x`）；
   不要用 `<bucket>.<endpoint>` 这种虚拟主机形式（本机 DNS 不可解析，且 `cname=true`）。
4. PUT 成功后**无需** complete 调用：服务端自动校验，`GET /drive/v1/files/<id>` 立即
   `phase=PHASE_TYPE_COMPLETE`（真机验证；下载回读与上传字节一致）。
5. `hash` 字段是 **SHA1（大写 hex）**，不是 MD5（真机：`F8EC2531A78A8735F5C9171E95BED9E0661D209D`
   对应 26 字节 payload，且 `file.hash` 回显同值）。
6. 0 字节文件：`POST /files` 直接返回 `UPLOAD_TYPE_UNKNOWN` + `phase=PHASE_TYPE_COMPLETE`，
   无需 OSS PUT（真机验证）。
7. 同名覆盖：适配器先查同名文件并移入回收站再上传（与其它适配器一致）；同名目录报错。
   上传失败/取消会尽力把已创建的 pending 文件移入回收站。

## 5. 下载细节

- `GET /drive/v1/files/<id>` → `web_content_link`（形如
  `https://dl.pikpak.site/v1/signature/…/ttl/1798736069/filename/…/…?fid=…`）：
  **无需 Authorization**，支持 `Range`（实测 `Range: bytes=0-63` → HTTP 206，`Content-Range` 正确）；
- 链接里 `/ttl/<unix秒>/` 即过期时间（适配器解析为 `DirectLink.expire_at`）；
- 兜底取 `links["application/octet-stream"].url`、`medias[*].link.url`；
- `medias` 是转码流（可能需会员），统一接口取原始文件 `web_content_link`，保证逐字节一致；
- 下载器复用 `wp-net` 的分段/断点/进度/限速；直链过期后重新取链（`direct_link` 每次现取）。

## 6. 坑位与限制

1. **`share_to` 枚举**：必须是 `publiclink` 或 `encryptedlink`；`PUBLIC` / `public` / `LINK` 等均
   报 `invalid share_to`。
2. **`expiration_days` 而非 `expire_days`**：传 `expire_days` 会被忽略并**立即过期**
   （`share_status=EXPIRED`，`expiration_at=当前时间`）；`-1`=永久、`7/14/30`=天数。
   `ShareOptions.expire_days=0` 映射为 `-1`。
3. **自定义提取码**：`pass_code:"ab12"` + `pass_code_option`（`CUSTOM`/`RANDOM`/`DEFAULT`/`NONE`）
   真机创建后 `pass_code` 均回显空串；提取码分享/解析未验证，暂只支持无提取码分享。
4. **同账号转存被拒**：`POST /share/restore` 对自己的分享返回
   `{"error":"file_restore_own","error_code":9,"error_description":"不允许转存自己的文件或文件夹"}`；
   适配器翻译为明确提示。失败调用后服务端会在根目录预建 `Pack From Shared` 空目录
   （测试后已清理）。
5. **`parent_id=*` 是全盘**（回收站列表、全盘搜索/分类用）；根目录是 `parent_id=""`，不是 `*`。
6. **回收站不要用 `parent_id=trash`**（404 `file_not_found`）；用 `filters.trashed.eq=true`。
7. **`trash:empty` / `batchDelete` 是异步任务**：真机观察到「彻底删除/清空」后条目会带未来
   `delete_time` 短暂出现在未过滤的 `parent_id=""` 原始列表（`trashed=true`）；网页端与适配器列表
   都带 `trashed=false` 过滤，因此界面/正常列表不可见；回收站列表为空。清理测试数据后本机确认
   根目录正常列表仅剩用户原有条目。
8. **本地列表过滤器**：网页端列表同时过滤 `trashed=false` 与 `phase=PHASE_TYPE_COMPLETE`；
   适配器一致，避免把未完成上传/待清理条目当正常文件。
9. **搜索是本地索引（网页端）**；服务端 `filters.name.contains` 真机可用但**不覆盖全文检索**。
   搜索结果路径靠 BFS 建目录索引回填（最多 400 目录）；索引不到的条目不伪造路径。
10. **分类 doc/app/other 为客户端归类**（服务端只支持 `mime_type.prefix`，`in` 真机不生效）；
    全盘列表最多翻 50 页（5000 条），超出可能漏项。
11. **`x-client-version` 两套值**：请求头用 `1.0.0`；验证码 meta 的 `client_version` 用
    `"undefined"`（网页端 bundle 原样）。混用会导致签名不匹配。
12. **`captcha_sign` 的 timestamp 是构建期常量**，不是当前时间；若服务端升级 bundle 可能变化
    → 症状是 `captcha_invalid` 重试仍失败；届时需要按新 bundle 更新常量与盐值。
13. 海外服务：HTTP 客户端尊重系统代理环境变量（`HTTPS_PROXY` 等）；无代理时直连（本机直连可用）。
14. 上传当前为**单请求 PUT**（无分片）；超大文件（数 GB 级）受 OSS 单次 PUT 限制，**未验证**。
15. 若 shield 返回 `url`（浏览器挑战），纯接口无法完成，会给出明确错误提示；正常真机未触发。

## 7. 验证记录

### 7.1 逆向与真机验证（2026-12-30 16:45 – 2026-12-31 01:15，北京时间）

- 内置 Chromium（`登录内核/chrome`）CDP 端口 9349，profile `/tmp/login-profile-pikpak`；
- 用户在内置窗口自行完成登录（邮箱 + 密码；验证码由真实网页处理，未绕过）；
- 抓包确认：`POST user.mypikpak.com/v1/shield/captcha/init`（`POST:/v1/auth/signin`）、
  `POST user.mypikpak.com/v1/auth/signin`、`GET api-drive.mypikpak.com/drive/v1/about` 等；
- 登录后 localStorage 出现 `credentials_YUMx5nI8ZU8Ap8pm` 与 `deviceid`（已脱敏记录）；
- 随后用真实 access_token 对 §3.7 接口逐个实测（全部只操作 `pikpak_e2e_*` 前缀测试数据或只读）。

### 7.2 本机实测结果（2026-12-31 01:30–01:50，北京时间）

| 命令 | 结果 |
|---|---|
| `cargo test -p wp-drive-pikpak --lib` | **78 passed; 0 failed**（不联网；覆盖验证码签名、凭据解析、URL/过滤/错误映射、OSS 签名、分享/回收站映射等） |
| `PIKPAK_LOGIN_FILE=/tmp/pikpak_login.json cargo test -p wp-drive-pikpak --test real_account -- --ignored --nocapture` | **1 passed; 41 项子检查全部通过，0 失败**（41.79s） |
| `cargo check --workspace` | **通过**（`Finished dev profile`，EXIT:0；含 wp-gui / wp-cli / 全部适配器） |
| `cargo test -p wp-core` | **通过**（EXIT:0） |
| `cargo test -p wp-gui` | **通过**：`96 passed; 0 failed; 1 ignored`（EXIT:0） |
| CLI 冒烟（`wp-cli --drive pikpak`） | **全部 EXIT:0**（登录/账号/能力/列目录/建目录/上传/列表/stat/直链/下载逐字节/搜索/分类/缩略图/改名/复制/移动/分享/分享列表/分享解析/取消分享/删除/回收站列/恢复/彻底删/清空?（未调用 clear）/写探测/最终回收站为空） |

E2E 实际通过清单（节选，原始输出）：

```text
  ✓ login_cookie（真实账号）
    account: display=PikPak 用户 user_name= user_id=ap1…(已脱敏) vip="普通用户" quota=12.3 MB / 6.00 GB（已用 0.2%）
  ✓ account.user_id      ✓ account.quota（真实接口 /drive/v1/about）   ✓ account() 二次调用
  ✓ list("/")：3 项       ✓ stat("/")      ✓ fetch_thumbnail（PikPak Tutorial.mkv：34283 字节）
  ✓ ensure_dir（嵌套 / 幂等）  ✓ upload 小文件（4321 字节）  ✓ list 确认刚上传文件
  ✓ download 逐字节一致（4321 字节）  ✓ direct_link  ✓ direct_link Range 206 前 16 字节一致
  ✓ upload 0 字节
  ✓ search 全盘命中（1 项）  ✓ search 目录范围命中
  ✓ category_list(video) 可用（1 项）  audio/image/doc/app 可用  ✓ other/all 命中上传文件
  ✓ rename  ✓ copy_entries → /  ✓ 复制结果出现在根目录  ✓ move_entries
  ✓ create_share（7 天，expire_at 正确） ✓ list_shares 包含新分享 ✓ share_info 解析到 1 个文件
  ✓ save_shared 同账号被拒（file_restore_own，符合预期） ✓ cancel_shares
  ✓ delete（进回收站） ✓ recycle_list 找到 ✓ recycle_restore 恢复成功 ✓ recycle_delete（回收站消失）
  ✓ write_probe：PikPak 写入正常
```

> 观察：E2E 运行期间 `user.mypikpak.com` 发生一次瞬时 DNS 解析失败
> （`failed to lookup address information`），`/v1/user/me` 按设计降级为「不影响登录态」
> （`user_name` 为空、`display_name` 回退为「PikPak 用户」；`user_id` 来自会话/`sub`）；
> 随后的 Drive 接口（含同样走 `user.mypikpak.com` 的验证码申请）均成功。稍后重复 `getent hosts`
> 解析正常。适配器对 `user/me` 失败做非致命降级；`about`/`vip` 的 Auth 失败仍会整体失败。
> 另：本次 E2E 中 `direct_link.expire_at` 为 `None`（该次返回的直链未带 `/ttl/<秒>/` 段），
> 下载与 Range 均正常；`parse_ttl` 已单测覆盖带 `/ttl/` 的形态（首次探针链接带 TTL）。

### 7.2b 真机验证通过的项

- ✅ 验证码签名与浏览器缓存值一致（`1.3d2a3c066c99d44f45b03e52183944b1`，设备 uuid 见 §3.4）；
- ✅ 令牌刷新（`grant_type=refresh_token`，无 client_secret）→ 新 access_token/refresh_token；
- ✅ 账号信息 `/v1/user/me`、容量 `/about`（6 GiB 上限、约 12 MB 已用）、会员 `/privilege/vip`；
- ✅ 根目录列表（`My Pack` / `Animeko-Playing` / `PikPak Tutorial.mkv`）；
- ✅ 建目录、改名、移动、复制、进回收站、回收站列表、恢复、彻底删除；
- ✅ 上传小文件（26 字节探针 + 4321 字节 E2E）→ OSS PUT → COMPLETE → 下载回读逐字节一致；
- ✅ 0 字节上传（`UPLOAD_TYPE_UNKNOWN`，直接 COMPLETE）；
- ✅ 下载直链 + `Range` 206；
- ✅ 分享创建（`publiclink`，7 天 / -1 永久）、列表、解析、取消；
- ✅ 同账号转存被拒（`file_restore_own`）；
- ✅ 搜索（`filters.name.contains` 大小写不敏感全盘命中）；
- ✅ 分类：`mime_type.prefix=video` 真机只返回视频；`other`/`all` 命中上传的 `.bin`；
- ✅ 回收站清空接口在**空回收站**时返回 200 `{"task_id":""}`（未对含用户数据回收站执行）；
- ✅ `events` 列表可读（仅作协议确认，未作为功能）；
- ✅ 测试数据清理：全部 `pikpak_e2e_*` 条目/分享已清理；回收站列表为空；根目录正常列表仅剩用户原有条目
  `My Pack` / `Animeko-Playing` / `PikPak Tutorial.mkv`（残留的彻底删除排队项带 `trashed=true`，
  网页/适配器 `trashed=false` 列表均不可见，见 §6.7；转存探测时服务端预建的 `Pack From Shared`
  空目录已清理并确认消失）。

### 7.3 未验证 / 仅静态或仅代码路径

- 🟡 **分享转存成功路径**：无第二账号；仅验证同账号 `file_restore_own`。`save_shared` 的 body/目标目录
  逻辑来自 bundle + 实测错误，成功链路未跑通；
- 🟡 **提取码分享**（创建带 `pass_code` / 解析需提取码）：创建时服务端回显空提取码，未验证；
- 🟡 **分享详情分页**（>100 项）与文件夹分享的转存/展开：未验证；
- 🟡 **内置浏览器自动导入链路**（`poll_pikpak_credentials` + GUI）：本任务用 CDP 手动执行同款 JS
  读取 localStorage 验证（拿到 credentials + deviceid），但未从 GUI 完整点一次「打开内置登录窗口」；
  未跑 `--features acceptance`；
- 🟡 **`recycle_clear` 对非空回收站**：为避免误删用户数据，E2E 未调用；实现为 `PATCH /files/trash:empty`；
- 🟡 **超大文件上传（> 数 GB）/ 断点续传 / 上传取消**：代码路径已实现（流式 PUT + 取消错误映射），
  未真机验证；无分片；
- 🟡 **缩略图 E2E**：`fetch_thumbnail` 仅在根目录存在带 `thumbnail_link` 的条目时校验
  （本机账号 `PikPak Tutorial.mkv` 列表里带缩略图链接；抓包时确认链接可访问）；
- 🟡 **CLI 冒烟**：见 §7.4（如实际执行结果）；未跑 GUI 菜单级操作；
- ❌ **云添加（离线下载/BT）/ 上传记录 / 操作记录**：`caps=false`，返回 `Unsupported`；`events`
  仅见 `TYPE_RESTORE`，未找到上传记录接口；
- ❌ **全盘分类/搜索超过 5000 条**、**秒传**（未做 MD5 秒传预检，`flash_import_supported=false`）；
- ❌ **验证码浏览器挑战**（shield 返回 `url`）：不支持，给出明确错误。

### 7.6 工作区级检查与 CLI 冒烟（2026-12-31 01:50–02:05）

- `cargo check --workspace` → **通过**（`/tmp` 临时 target；1m40s；EXIT:0；仅有仓库既有的
  unused-dependency / authors 等 warning，无 error）。
- `cargo test -p wp-core` → **通过**（EXIT:0）。
- `cargo test -p wp-gui` → **通过**：`96 passed; 0 failed; 1 ignored`（EXIT:0，含本轮新增的
  `pikpak_login_url_domain_and_cookie_keys`、`cookie_check` PikPak 断言）。
- `cargo build -p wp-cli`（NVMe target）→ **通过**（1m51s；EXIT:0）。
- CLI 冒烟（真实账号，`WP_DATA_DIR=/tmp/pikpak_cli_data`，二进制
  `.../target/debug/wp-cli --drive pikpak`，日志 `/tmp/pikpak_cli_smoke.log`）：
  `login-cookie @/tmp/pikpak_login.json`、`account`、`caps`、`ls /`、`mkdir`、`upload`、`ls`、
  `stat`、`link`、`download`（`DOWNLOAD_BYTES_MATCH`）、`search`、`categories other`、`thumb`
  （`/PikPak Tutorial.mkv` → PNG 落盘）、`rename`、`cp / …`、`mv`、`share --days 7`、`shares`、
  `share-info`、`cancel-shares`、`rm`、`recycle-list`、`recycle-restore`、`recycle-delete`、
  `write-probe` —— **全部 EXIT:0**；结束时 `recycle-list` 为 `[]`、根目录恢复为用户原有条目。
  （`recycle-clear` 未在真实账号上执行，避免误清用户回收站。）
- 说明：本轮 11 个适配器并行编译，11 份 worktree 本地 target 同在外置盘导致块设备 I/O 打满
  （`vmstat` `wa≈38%`、load≈30、rustc 长时间睡眠）；crate 单测/E2E 改在 `/run/user/1000`
  tmpfs target 完成（随后删除），工作区检查在 `/tmp` 临时 target 完成（随后删除），CLI 构建在
  NVMe `/home/xgl/.cache/pikpak-target` 完成（按 lead 通告）。worktree 内旧外置盘 `target/` 已删除；
  全程未使用/未清理主仓库共享 target。
- 清理：全部 `pikpak_e2e_*` 云测试数据与分享已清；回收站为空；根目录正常列表恢复为
  `My Pack` / `Animeko-Playing` / `PikPak Tutorial.mkv`（转存探测时服务端预建的
  `Pack From Shared` 空目录已清理并确认消失）；浏览器（9349）与抓包脚本已按 PID 关闭；
  含真实凭据的 `/tmp/pikpak_login.json`、抓包、日志等已从 /tmp 删除（`/tmp/login-profile-pikpak`
  profile 保留，不含仓库文件）。

### 7.4 复现

```bash
# 1) 登录：内置浏览器打开 https://mypikpak.com/zh-CN → 点「登录/注册」→ 自行完成登录
#    GUI 会自动采集 localStorage 的 credentials_YUMx5nI8ZU8Ap8pm + deviceid；
#    或手工导出（脱敏示例）：
#    {"credentials":{"token_type":"Bearer","access_token":"eyJfake…","refresh_token":"os.fake…",
#                    "expires_in":7200,"sub":"ap1FAKEUSER","expires_at":"2026-12-30T18:48:38.368Z"},
#     "deviceid":"wdi10.0123456789abcdef0123456789abcdefxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"}

# 2) 单测（不联网）
CARGO_TARGET_DIR=$PWD/target CARGO_BUILD_JOBS=4 cargo test -p wp-drive-pikpak --lib

# 3) 真实账号 E2E（需要联网 + 真实账号；自动清理 pikpak_e2e_*）
PIKPAK_LOGIN_FILE=/tmp/pikpak_login.json \
  CARGO_TARGET_DIR=$PWD/target CARGO_BUILD_JOBS=4 \
  cargo test -p wp-drive-pikpak --test real_account -- --ignored --nocapture

# 4) CLI 冒烟（示例）
WP_DATA_DIR=/tmp/pikpak_cli_data CARGO_TARGET_DIR=$PWD/target \
  cargo run -p wp-cli -- --drive pikpak login-cookie "$(cat /tmp/pikpak_login.json)"
WP_DATA_DIR=/tmp/pikpak_cli_data CARGO_TARGET_DIR=$PWD/target \
  cargo run -p wp-cli -- --drive pikpak account
WP_DATA_DIR=/tmp/pikpak_cli_data CARGO_TARGET_DIR=$PWD/target \
  cargo run -p wp-cli -- --drive pikpak ls /
```

### 7.5 脱敏自查

- 仓库内无真实 token / cookie / 邮箱 / 用户 ID / 分享链接（文档与测试全部用 `fake-*` / `ap1FAKE*` /
  `VPA6fake*` / `wdi10.0123…` 假值）；真实登录文件仅存于 `/tmp/pikpak_login.json`（不在仓库）。
- 提交前 `git grep -n` 对真实邮箱/用户 ID/access_token 片段自查为 0（见报告）。

## 8. 文件清单

- `crates/wp-drive-pikpak/Cargo.toml`
- `src/session.rs`：会话结构、登录输入解析、验证码签名、持久化
- `src/api.rs`：Drive/User 基地址、验证码申请与缓存、令牌刷新、错误映射、请求重试
- `src/files.rs`：列表/解析/建目录/改名/删除/移动/复制/目录索引
- `src/search.rs`：搜索（服务端 name.contains）与分类
- `src/download.rs`：直链提取、TTL 解析、下载
- `src/upload.rs`：SHA1、创建上传、OSS STS 签名 PUT、完成轮询、失败清理
- `src/recycle.rs`：回收站列/恢复/彻底删/清空
- `src/share.rs`：分享创建/列表/取消/解析/转存
- `src/thumb.rs`：缩略图
- `src/lib.rs`：`PikPakDrive`、`Drive` 实现、`write_probe`、单测
- `tests/real_account.rs`：真实账号 E2E（`#[ignore]`）
- `docs/PikPak适配器.md`：本文件
