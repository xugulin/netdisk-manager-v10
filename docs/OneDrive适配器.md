# OneDrive 适配器（`wp-drive-onedrive`）

> 网盘：**微软 OneDrive 个人版**（`https://onedrive.live.com/`，微软账号 / MSA）
> 适配器 slug：`onedrive`　crate：`crates/wp-drive-onedrive/`　`DriveKind::OneDrive`
> 界面名：`OneDrive`　图标：`O`　品牌色：`[0, 120, 212]`
> 逆向/实测日期：2026-12-31（网页版 odsp-web 构建 `odsp-web-prod_2026-12-11.004`）
> 状态：**真机全链路验证通过**（真实个人账号；登录 → 文件 → 上传/下载 → 共享 → 回收站）
> 发布状态：**未发布**（无 push / tag / release / 版本号改动）

---

## 0. 一句话结论

OneDrive 网页版登录态是 **MSAL.js v5 的加密令牌缓存**（不是业务 Cookie），实际文件操作走
**Microsoft Graph v1.0**（不是旧 `skyapi.onedrive.live.com/API/2`，也不再接受 Cookie 直调）。
个人版**回收站不在 Graph 里**，要拿网页版同款 **OneDrive 隐式令牌** 调
`my.microsoftpersonalcontent.com/_api/v2.1/.../recyclebin/items`。

本适配器据此设计：

1. 内置浏览器登录 `onedrive.live.com/login` → 用户在窗口完成微软账号登录（含 2FA）；
2. 程序在页面内用 WebCrypto 解密 `msal.cache.encryption` + `localStorage` 的 MSAL 缓存，取出
   **Graph access_token**、**refresh_token**、**OneDrive 隐式令牌**（`onedrive_implicit.access`）；
3. Graph 负责账号/容量/列目录/建目录/改名/移动/复制/删除/搜索/缩略图/下载/上传/分享；
4. 隐式令牌负责回收站列表/恢复/彻底删除；
5. 两份令牌都可用 refresh_token 自动续期（公开客户端 + 消费者租户）。

---

## 1. 鉴权协议（真机抓包 + 页面源码确认）

### 1.1 登录页结构

- `https://onedrive.live.com/login` 是 odsp-web 的登录壳；真正的登录表单在
  `https://odc.officeapps.live.com/odc/v2.0/hrd?...` 的 iframe 里（微软账号邮箱/密码）。
- 提交邮箱后，微软可能**新开标签页**到 `https://login.live.com/login.srf?...` 做
  Authenticator / 验证码 / 密码 2FA；完成后该标签页回到 `https://onedrive.live.com/` 主页。
- 登录成功标志：`onedrive.live.com` 域出现 `FedAuth` 会话 Cookie（HttpOnly），且应用页面
  的 `localStorage` 出现 `msal.3|…` 令牌条目。

> 适配器只负责打开登录页与轮询，**不伪造登录、不绕过验证码/2FA**；2FA 完全由真实微软页面处理。

### 1.2 MSAL.js v5 加密缓存（关键）

登录后 `localStorage` 里有：

```
msal.3|<homeAccountId>|login.windows.net|accesstoken|<clientId>|<realm>|<scope>
msal.3|<homeAccountId>|login.windows.net|refreshtoken|<clientId>|||
msal.3|<homeAccountId>|login.windows.net|idtoken|...
msal.3.account.keys
```

`clientId = 865367a6-9c28-4844-88ce-259d34dbabae`（OneDrive Web 的公开客户端，无 client_secret），
`realm/tenant = 9188040d-6c67-4c5b-b112-36a304b66dad`（个人微软账号公共租户）。

加密格式（按 `@azure/msal-browser@5.x` 的 `LocalStorage.mjs` / `BrowserCrypto.mjs` 复核并实测）：

| 项 | 值 |
|---|---|
| 密钥 Cookie | `msal.cache.encryption`（**非 HttpOnly**，`document.cookie` 可读），值 `{"id":"<guid>","key":"<base64url 32B>"}` |
| 条目格式 | `{"id":"<guid>","nonce":"<base64url>","data":"<base64url>"}` |
| 密钥派生 | `HKDF-SHA256(baseKey = b64url(key), salt = b64url(nonce), info = clientId)` → AES-256 密钥 |
| 加密 | AES-256-GCM，`iv = 12 字节全 0`，`data` 为 base64url（GCM tag 附在密文末尾）；无 AAD |
| 上下文 | 条目 key 含 clientId 时 `info=clientId`，否则空串（本场景都含） |

GUI 的 `poll_onedrive_credentials`（`crates/wp-gui/src/browser_login.rs`）在页面里执行等价的
WebCrypto 代码，解出并回传 JSON：

```json
{
  "access_token": "EwB...（Graph，脱敏）",
  "refresh_token": "M.C...（脱敏）",
  "onedrive_token": "EwAo...（隐式令牌，脱敏）",
  "graph_expires_on": 1798653465,
  "onedrive_expires_on": 1798653465,
  "account_id": "00000000-0000-0000-0f0a-...（脱敏）",
  "client_id": "865367a6-9c28-4844-88ce-259d34dbabae"
}
```

该 JSON 原样交给 `Drive::login_cookie` / `Drive::login_token`；适配器也支持手动粘贴：
`access_token=…; refresh_token=…` 键值、裸 Graph token（`EwB…`）、裸 refresh_token（`M.…`）、
裸 JWT（`eyJ…`）。仅给 `EwAo…`（隐式令牌）会明确报错提示「仅回收站可用」。

### 1.3 两份令牌

| 令牌 | 前缀 | 用途 | scope |
|---|---|---|---|
| Graph access_token | `EwB…` | `graph.microsoft.com/v1.0`：账号/容量/文件/搜索/缩略图/分享/下载/上传 | `https://graph.microsoft.com/.default openid profile offline_access` |
| OneDrive 隐式令牌 | `EwAo…` | `api.onedrive.com/v2.1` 与回收站 `my.microsoftpersonalcontent.com/_api/v2.1` | `onedrive_implicit.access` |

**跨用会 401**（实测：Graph token 调回收站 → `{"error":{"code":"unauthenticated"}}`；
EwAo token 调 Graph → `InvalidAuthenticationToken`）。

### 1.4 令牌刷新（实测）

`POST https://login.microsoftonline.com/9188040d-6c67-4c5b-b112-36a304b66dad/oauth2/v2.0/token`
`Content-Type: application/x-www-form-urlencoded`
`client_id=865367a6-9c28-4844-88ce-259d34dbabae&grant_type=refresh_token&refresh_token=M.C…&scope=…`

- 用 `scope=https://graph.microsoft.com/.default openid profile offline_access` 换 Graph 令牌；
- 用 `scope=onedrive_implicit.access openid profile offline_access` 换隐式令牌；
- 响应 `expires_in=3599`（约 1 小时），并**轮换 refresh_token**（实测同一个 refresh 可链式刷新两份）；
- 适配器在令牌过期前 120 秒、或 API 返回 401 时自动刷新并重试一次；refresh_token 失效
  （`invalid_grant`）→ 报 `Auth`，提示重新用内置浏览器登录。

### 1.5 会话持久化

`data_dir/session.json`（仅本机；`logout` 只删本地）。字段：`access_token` / `refresh_token` /
`onedrive_token` / `graph_expires_on` / `onedrive_expires_on` / `client_id` / `account_id` /
`user_name` / `display_name` / `user_id` / `drive_id` / `site_id` / `web_id` / `saved_at`。
**不写仓库、不写日志、不写文档**；测试与文档中的令牌/邮箱均为假值。

---

## 2. 接口表（均已在真实账号实测）

### 2.1 账号与容量

| 用途 | 请求 | 说明 |
|---|---|---|
| 账号 | `GET https://graph.microsoft.com/v1.0/me?$select=id,displayName,mail,userPrincipalName` | 展示名 / 邮箱 / 用户 id（cid） |
| 容量 | `GET https://graph.microsoft.com/v1.0/me/drive?$select=id,driveType,quota,owner` | `quota={total,used,remaining,deleted,state}`；`free=remaining`；`used<=total` |

会员等级：网页/Graph 不返回（只有 `storagePlanInformation.upgradeAvailable` 布尔），`vip` 留空，不伪造。

### 2.2 文件浏览与管理（Graph）

| 操作 | 请求 | 备注 |
|---|---|---|
| 根 stat | `GET /me/drive/root?$select=id,name,size,folder,root` | 根 id 为 `…!sea8…` 形式 |
| 路径 stat | `GET /me/drive/root:/{path}?$select=…&$expand=thumbnails` | 路径逐段 percent-encode（中文/空格/`#`/`%`） |
| 列目录 | `GET /me/drive/root/children?$select=…&$expand=thumbnails&$top=200` 或 `/me/drive/root:/{path}:/children?…` | 跟随 `@odata.nextLink` 翻页 |
| 建目录 | `POST /me/drive/root:/{parent}:/children` `{"name":"x","folder":{}}` | 409 同名时重新解析确认是目录 |
| 改名 | `PATCH /me/drive/items/{id}` `{"name":"新名"}` | 不允许含 `/ \` |
| 移动 | `PATCH /me/drive/items/{id}` `{"parentReference":{"id":destId}}` | 目标目录先 resolve 成 id；根用 `GET /me/drive/root?$select=id` |
| 复制 | `POST /me/drive/items/{id}/copy` `{"parentReference":{"driveId":"…","id":destId},"name":"…"}` → `202` + `Location` | 轮询 monitor URL（**不带 Authorization**，自带 tempauth）直到 `status=completed`；`resourceId` 为新条目 |
| 删除 | `DELETE /me/drive/items/{id}` → `204` | 个人版进回收站 |
| 搜索 | `GET /me/drive/root/search(q='kw')` 或 `GET /me/drive/items/{dirId}/search(q='kw')` | `q` 做 percent-encode（单引号编码成 `%27`）；结果路径由 `parentReference.path` 还原（percent-decode） |
| 缩略图 | 列表/stat 的 `$expand=thumbnails`；或 `GET /me/drive/items/{id}/thumbnails` | 取 `large → medium → small` 的 `url`；缩略图 URL 无需 Authorization |

`$select` 集合：`id,name,size,folder,file,createdDateTime,lastModifiedDateTime,parentReference,thumbnails`。

### 2.3 下载

| 操作 | 请求 | 备注 |
|---|---|---|
| 直链 | `GET /me/drive/items/{id}/content`（Bearer，**不跟随重定向**）→ `302` | `Location=https://my.microsoftpersonalcontent.com/personal/<cid>/_layouts/15/download.aspx?UniqueId=…&tempauth=…`（约 1 小时） |
| 下载 | `wp_net::download::download`（分段/断点/进度/取消） | 预签名 URL 支持 `Range` → `206`（实测 `Range: bytes=0-4` 返回 `hello`/5 字节）；**无需再带 Authorization** |

直链 `expire_at` 取「当前时间 + 3600s」的近似值（tempauth 的 `exp` 实测约 1 小时）。
若服务端不重定向而直接 200，则回退为「API 地址 + `Authorization: Bearer` 头」直链。

### 2.4 上传

| 大小 | 方式 | 请求 |
|---|---|---|
| ≤ 4 MiB（含 0 字节） | 简单上传 | `PUT /me/drive/root:/{path}:/content`，`Content-Type: application/octet-stream` → `201` + item |
| > 4 MiB | 上传会话 | `POST /me/drive/root:/{path}:/createUploadSession` `{"item":{"@microsoft.graph.conflictBehavior":"replace","name":"…"}}` → `uploadUrl`；再 `PUT uploadUrl` 分块 |

- 分块：默认 **10 MiB**（= 32 × 320 KiB，Graph 要求 320 KiB 整数倍）；`Content-Range: bytes {start}-{end}/{total}`；
  非末块 `202`（`nextExpectedRanges`），末块 `201`/`200` + item JSON；
- 0 字节：实测 `PUT` 空体 → `201`；
- 上传后校验响应 `size` 与本地文件大小一致（不一致报错）；读文件失败/大小变化报错；
- 进度回调返回 `false` → `DELETE uploadUrl` 取消并返回 `Canceled`；
- `UploadOptions.chunk_size` 会向上对齐到 320 KiB 并夹在 `[320 KiB, 60 MiB]`。

### 2.5 分享（Graph `createLink`）

| 操作 | 请求 | 响应 |
|---|---|---|
| 创建 | `POST /me/drive/items/{id}/createLink` `{"type":"view","scope":"anonymous"}` | `201`，`{id: <permission-guid>, shareId: "u!…", link:{webUrl:"https://1drv.ms/…", scope, type}}` |
| 列出（本地记录） | 读 `data_dir/onedrive_shares.json` | 仅本程序创建过的分享 |
| 取消 | `DELETE /me/drive/items/{item_id}/permissions/{permission_id}` → `204` | 需本地记录映射 `share_id → item_id + permission_id` |
| 解析/转存 | — | **不支持**（`caps.share_info=false`、`share_save=false`，返回 `Unsupported`） |

> Graph 个人版没有「列出全盘所有分享链接」的接口（网页「已共享」走内部 GraphQL），因此
> `list_shares` 只返回本程序创建并记录的链接——创建/取消是真实 API，不是伪造。
> `createLink` 不接受自定义密码/有效期（由账号策略决定），`ShareOptions.expire_days/password` 忽略。

### 2.6 回收站（**不是 Graph**，需隐式令牌）

```
GET  https://my.microsoftpersonalcontent.com/_api/v2.1/drives/{driveId}/root?select=sharepointIds
     → sharepointIds.siteId / webId（适配器缓存到 session）
GET  https://my.microsoftpersonalcontent.com/_api/v2.1/sites/my.microsoftpersonalcontent.com,{siteId},{webId}/recyclebin/items?$orderby=deletedDateTime%20desc&$top=200
     → value[]：{id: "<guid>", name, size, deletedDateTime, deletedFromLocation, itemType: "Folder"|"File", deletedBy}
POST …/recyclebin/items/restore  {"ids":["<guid>",…]}  → 207
POST …/recyclebin/items/delete   {"ids":["<guid>",…]}  → 204
```

- 恢复/彻底删除的请求体参数名是 **`ids`**；`itemId` / `itemIds` / `items` / `id` 都会报
  `[actionParameters] The parameter '…' is not a valid parameter for the operation`（实测）；
- 回收站条目 `id` 是 **GUID**（不是文件 item id）；恢复后回到原位置；
- `recycle_clear`：先列全部 → 分批（≤100）`delete` 全部 id；**只应由用户显式触发**；
- Graph 侧的 `special/recycleBin`、`drive/recycleBin` 均 400（`invalidRequest` / `Resource not found`），
  所以不能只用 Graph 做回收站。

### 2.7 不支持（如实返回 `Unsupported`，`caps=false`）

| 能力 | 原因 |
|---|---|
| 分类浏览 `categories` | Graph 个人版没有按 video/audio/image/doc 聚合的接口（网页分类走内部 GraphQL） |
| 上传记录 `upload_records` | 网页/Graph 个人版没有该接口 |
| 云添加 / 离线下载 `cloud_add` / `cloud_tasks` | OneDrive 无离线下载/BT 云任务 |
| 分享解析 / 转存 `share_info` / `share_save` | 未实现匿名分享解析（Graph 个人版无公开的分享元数据接口；不伪造） |

---

## 3. 能力矩阵

| 能力 | 状态 | 验证 |
|---|---|---|
| 内置浏览器登录（微软账号，含 2FA） | ✅ | 真机（用户实际登录：邮箱 → Authenticator 2FA → 主页） |
| 令牌自动解析（MSAL 解密）/ 令牌刷新 | ✅ | 真机（解出 Graph + 隐式令牌；refresh 两份令牌 200） |
| 手动登录（JSON / 键值 / 裸令牌） | ✅ | 单测 + E2E（`ONEDRIVE_LOGIN_FILE`） |
| 账号信息 / 容量 | ✅ 真机 | `/me` + `/me/drive quota` |
| 列目录 / stat / 路径解析 | ✅ 真机 | 根 + 子目录 + 中文/空格/`#` 路径 |
| 递归建目录 / 改名 / 移动 / 复制 | ✅ 真机 | E2E |
| 删除（进回收站） | ✅ 真机 | E2E |
| 下载（直链 + 分段/断点） | ✅ 真机 | E2E 逐字节校验（小文件 + 5 MiB） |
| 上传（≤4 MiB 简单 / >4 MiB 分块 / 0 字节） | ✅ 真机 | E2E（小、0 字节、5 MiB） |
| 搜索（全盘 / 目录内） | ✅ 真机 | 真实内容搜索（既有目录）+ E2E 非强制（索引延迟说明） |
| 分享创建 / 列表 / 取消 | ✅ 真机 | E2E（`1drv.ms` 短链、取消 204） |
| 回收站：列表 / 恢复 / 彻底删除 / 清空 | ✅ 真机 | E2E（列表、207 恢复、204 彻底删除；清空仅实现未真机清空） |
| 缩略图 | ✅ 真机 | 列表 `$expand=thumbnails` + 缩略图 URL 下载（JPEG 200）；E2E 非强制 |
| write_probe | ✅ 真机 | E2E |
| 分类 / 上传记录 / 云添加 / 分享解析与转存 | ❌ 不支持（`caps=false`，如实 `Unsupported`） | — |

---

## 4. 真机验证记录（2026-12-31，真实个人账号，脱敏）

**登录**：内置浏览器打开 `onedrive.live.com/login` → iframe 输入邮箱 → 新标签页
`login.live.com` 完成 Authenticator 2FA → 回到 `onedrive.live.com/` 主页。`localStorage` 出现
Graph/隐式令牌，`document.cookie` 含 `msal.cache.encryption`。程序 JS 解密成功（`access_token`
1464 字符、隐式令牌 1420 字符、refresh 457 字符）。

**curl 探针**（真实账号，结果记录如下；数据已清理）：

| 操作 | 结果 |
|---|---|
| `GET /me` | 200：`displayName`、`mail`、`id`（cid） |
| `GET /me/drive` | 200：`total=5368709120`、`used=322122548`、`remaining=5046586572`（5 GiB 个人版） |
| `GET /me/drive/root/children` | 200：真实目录列表（23 项）+ `@odata.nextLink` 翻页可用 |
| `GET /me/drive/root:/教程`、`…:/children` | 200：中文路径寻址正常 |
| `POST …/children` 建目录 | 201 |
| `PUT …/content` 小文件 | 201；5 MiB `createUploadSession` + 单块 PUT → 201；0 字节 → 201 |
| `GET items/{id}/content` | 302 → `download.aspx?…&tempauth=…`；`Range: bytes=0-4` → 206、5 字节 |
| `PATCH` 改名 / 移动 | 200 |
| `POST …/copy` → monitor | 202 + `Location`；**不带 Authorization** 轮询得 `{"percentageComplete":100,"status":"completed","resourceId":…}`；目标文件出现 |
| `PATCH` 移动、`DELETE` | 200 / 204 |
| `search(q='教程')`、目录内 `search(q='淘宝')` | 200 命中（内容/名称搜索均可用）；新建文件有索引延迟（实测改名后立即搜未命中） |
| `POST createLink` | 201：`link.webUrl=https://1drv.ms/…`、`shareId=u!…`、`id=<perm-guid>` |
| `GET permissions` / `DELETE permissions/{guid}` | 200（含 owner 权限，不能删 owner）/ 204 |
| `GET …/recyclebin/items` | 200：刚删目录（`id` 为 GUID、`itemType=Folder`、`deletedDateTime`、`deletedFromLocation`） |
| `POST …/recyclebin/items/restore {"ids":[…]}` | 207 → 目录恢复回根 |
| `POST …/recyclebin/items/delete {"ids":[…]}` | 204 → 回收站清空（仅本测试条目） |
| `GET /items/{id}/thumbnails` + 下载 | 200 `image/jpeg`（136×176） |
| `POST …/oauth2/v2.0/token`（refresh） | 200：Graph 1464 / 隐式 1420 / 新 refresh；链式再刷新 200 |

**E2E 测试**（`crates/wp-drive-onedrive/tests/real_account.rs`，`#[ignore]`）：
`ONEDRIVE_LOGIN_FILE=/tmp/onedrive_login.json cargo test -p wp-drive-onedrive --test real_account -- --ignored --nocapture`
→ **1 passed / 0 failed，76.67 s**，全部断言通过（登录 → 账号/容量 → 建目录 → 小/0 字节/5 MiB 上传 →
逐字节下载 → 直链 → 改名 → 复制 → 移动 → 搜索 → 分享/取消 → 删除 → 回收站列表/恢复/彻底删除 →
write_probe → 不支持项 → logout）。其中「搜『教程』」真实命中 3 条（另有新建条目索引延迟的提示）。
云端测试数据（`onedrive_e2e_*`）已全部清理：跑完后根目录 24 项、无 `onedrive_e2e_*`/`.wp_probe_*`，
回收站 0 项；未触碰用户其它文件、未执行「清空回收站」。

**CLI 冒烟**（`wp-cli --drive onedrive`，`WP_DATA_DIR=/tmp/onedrive_cli_data`）：**全部通过**
（`login-cookie` / `account` / `caps` / `ls` / `mkdir`（含嵌套）/ `upload` / `stat` / `link` /
`download`（逐字节一致）/ `rename` / `cp` / `mv` / `search`（1 条命中）/ `thumb`（8 KB JPEG）/
`share` / `shares` / `cancel-shares` / `rm` / `recycle-list` / `recycle-restore` /
`recycle-delete` / `write-probe` / `categories`·`records`·`share-info` → `Unsupported` /
`logout` 后 `account` 失败）。之后根目录/回收站均无 `onedrive_cli_smoke_*` 残留。

**其它检查**：`cargo test -p wp-core` → 25 passed；`cargo test -p wp-drive-onedrive --lib` →
**74 passed**；`cargo build -p wp-cli` EXIT 0；`cargo check -p wp-gui` **EXIT 0**（3m06s，无新增告警；按 lead 安排
不跑 `cargo test -p wp-gui` 全量，合并后在干净 target 统一跑）。


---

## 5. 坑位与限制（踩过的）

1. **不是 Cookie API**：网页版不认 `FedAuth`/`WLSSC` 直调文件接口；`api.onedrive.com/v2.1`
   只认 `EwAo…` 隐式令牌，且**写操作**（如根下建目录）实测返回
   `503 serviceNotAvailable / itemDisabledDueToUserContentMigration`——所以读写都走 Graph。
2. **Graph 没有个人版回收站**：`/me/drive/special/recycleBin/*`、`/me/drive/recycleBin` 全 400；
   必须用隐式令牌 + `my.microsoftpersonalcontent.com/_api/v2.1/sites/<host>,<siteId>,<webId>/recyclebin/items`。
3. **回收站 restore/delete 参数名是 `ids`**（数组），不是 `itemId(s)`；恢复成功是 **207**。
4. **回收站条目 id 是 GUID**，与文件 item id 不同；`deletedFromLocation` 形如
   `personal/<cid>/Documents`。
5. **复制 monitor 地址不要带 Authorization**：带 Graph token 轮询会 401（虽然 body 仍是状态 JSON），
   不带则 200；带 `EwAo` token 会 303。monitor URL 自带 `tempauth`。
6. **下载直链是 302 预签名**：`/content` 用 Graph Bearer 且不跟随重定向拿 `Location`；
   之后下载**不要再带 Authorization**（Range 206 正常）。
7. **简单上传上限 4 MiB**：>4 MiB 必须 `createUploadSession`；分块必须 320 KiB 整数倍
   （默认 10 MiB）；0 字节走简单上传（201）。
8. **`$expand=thumbnails` 要同时 `$select=…,thumbnails`** 才回缩略图；搜索接口不 expand。
9. **搜索索引延迟**：新上传/改名的条目不会立刻被 `search` 搜到；既有内容秒出。
10. **2FA 新标签页**：微软可能在新标签页做 Authenticator 确认；GUI 的
    `wait_onedrive_target` 会优先选 `onedrive.live.com` 的非 `/login` 页面，等主页出现再取令牌。
11. **MSAL 缓存加密**：key 在非 HttpOnly cookie `msal.cache.encryption`，需 HKDF + AES-GCM
    （12 字节零 IV）；不按这个解会得到 `id mismatch` 或 GCM 校验失败。若用户勾选
    「保持登录」导致条目为明文（无 `id/nonce/data`），代码也兼容直接 JSON.parse。
12. **令牌跨用 401**；刷新时 refresh_token 会轮换，必须保存最新值。
13. **`$select` 不能带 `user`**（`/me/drive` 无此属性）；账号邮箱取 `/me.mail` / `userPrincipalName`。
14. 网页版「个人保管库」（Personal Vault）会作为一个普通文件夹出现在根列表，适配器不特殊处理。

---

## 6. 复现

```bash
cd <worktree>            # 例如 网盘管理_V10_wt/onedrive
export CARGO_TARGET_DIR="$PWD/target" CARGO_BUILD_JOBS=4

# 1) 单测（不联网）
cargo test -p wp-drive-onedrive --lib

# 2) 真实账号 E2E（需登录回传 JSON，见下）
ONEDRIVE_LOGIN_FILE=/tmp/onedrive_login.json \
  cargo test -p wp-drive-onedrive --test real_account -- --ignored --nocapture

# 3) CLI 冒烟
export WP_DATA_DIR=/tmp/onedrive_cli_data
cargo run -p wp-cli -- --drive onedrive login-cookie @/tmp/onedrive_login.json
cargo run -p wp-cli -- --drive onedrive account
cargo run -p wp-cli -- --drive onedrive ls /
#   … mkdir / upload / download / link / rename / cp / mv / search /
#       share / shares / cancel-shares / rm / recycle-list / recycle-restore /
#       recycle-delete / thumb / write-probe

# 4) 工作区检查
cargo check --workspace
cargo test -p wp-core
cargo test -p wp-gui
```

`/tmp/onedrive_login.json` 可由内置浏览器登录后从页面 MSAL 缓存解出（即
`poll_onedrive_credentials` 的返回 JSON），或直接手写：

```json
{
  "access_token": "EwB...fake-graph-token",
  "refresh_token": "M.C...fake-refresh-token",
  "onedrive_token": "EwAo...fake-onedrive-token",
  "graph_expires_on": 1799999999,
  "onedrive_expires_on": 1799999999
}
```

（仅 `access_token` + `refresh_token` 也行；`onedrive_token` 缺失时会用 refresh_token 自动换。）

---

## 7. 文件与接入点

**新 crate** `crates/wp-drive-onedrive/`：

| 文件 | 内容 |
|---|---|
| `src/lib.rs` | `OnedriveDrive`、`create()`、`Drive` 实现、账号/容量、`caps`、`write_probe` |
| `src/api.rs` | Graph/onedrive/回收站 HTTP、路径编码与 URL 构造、错误映射、令牌刷新 |
| `src/session.rs` | 登录输入解析（JSON/键值/裸令牌）、令牌刷新表单、会话持久化 |
| `src/files.rs` | 列目录/stat/建目录/改名/移动/复制/删除/搜索、item 解析、时间/缩略图解析 |
| `src/download.rs` | 直链（302 预签名）与 `wp-net` 下载器 |
| `src/upload.rs` | 简单上传 + 上传会话分块、大小校验、取消 |
| `src/share.rs` | `createLink`、本地分享记录、取消权限 |
| `src/recycle.rs` | 回收站列表/恢复/彻底删除/清空（隐式令牌） |
| `src/thumb.rs` | 缩略图 URL 获取与下载 |
| `tests/real_account.rs` | 真实账号 E2E（`#[ignore]`，`ONEDRIVE_LOGIN` / `ONEDRIVE_LOGIN_FILE`） |

**共享文件最小新增**（详见交付报告，供 lead 合并）：

- `Cargo.toml`：members + `wp-drive-onedrive` 依赖；
- `crates/wp-core/src/model.rs`：`DriveKind::OneDrive` 变体、`ALL`（9）、`slug/label/icon/brand_color`；
- `crates/wp-core/src/config.rs`：`default_drives` 增加 `onedrive`；
- `crates/wp-gui/Cargo.toml`、`crates/wp-cli/Cargo.toml`：依赖；
- `crates/wp-gui/src/app.rs`：工厂分支、`is_unicom` 集合加入 OneDrive（默认内置浏览器登录）；
- `crates/wp-cli/src/main.rs`：工厂分支；
- `crates/wp-gui/src/dialogs.rs`：`drive_kind_desc` / 令牌提示 / `cookie_required` / `cookie_howto` / `login_url` / `cookie_placeholder` / `browser_tab_hint` / `browser_footer_hint` / 测试；
- `crates/wp-gui/src/browser_login.rs`：`login_url`、`required_cookie_keys`、`cookie_domain_matches`、`inject_test_cookies` 域、`poll_onedrive_credentials`（MSAL 解密）、`wait_onedrive_target`、主循环分支、`Started` 提示、测试；
- `crates/wp-gui/src/pages/guard_page.rs`：敏感词类型 `("onedrive", "OneDrive", DriveKind::OneDrive)`；
- `crates/wp-transfer/src/engine.rs`：`default_instance_concurrency(OneDrive)=4`；
- `README.md` / `docs/API_COVERAGE.md`：最小一行/一节（见交付报告）。

---

## 8. 未验证 / 已知限制

- **分享解析/转存**：未实现（`Unsupported`）；`list_shares` 只覆盖本程序创建过的链接。
- **分类浏览**：不支持（Graph 无聚合接口）。
- **回收站清空**：代码已实现（列全部 → 分批彻底删除），但**未在真实账号执行**（测试纪律：
  绝不清用户回收站；只对 `onedrive_e2e_*` 前缀做过恢复/彻底删除）。
- **超大文件上传（>数 GiB）**：分块逻辑按 10 MiB 设计，只实测了 5 MiB；未测试断点续传
  （Graph 上传会话可续，本适配器未做跨进程续传）。
- **复制大目录/大文件**：异步任务轮询上限 60 次 × 0.5 s ≈ 30 s；超时报告「仍在进行」。
- **个人版匿名分享**的过期/密码/权限类型：由账号策略决定，适配器只创建 `view + anonymous`。
- **组织账号（AAD）**：未适配（`/me/drive` 的 driveType=personal 路径；企业租户需另做）。
- **`share_id` 作为分享链接**：`ShareInfo.url` 是 `1drv.ms` 短链；取消需要用本程序记录的映射。
- 缩略图 E2E 为**非强制**（新上传文件缩略图生成有延迟）；已有内容的缩略图 URL/下载已实测。
- 网页端「已共享」列表、操作记录、回收站里的「显示个人保管库项目」等内部 GraphQL 功能未接入。

## 9. 脱敏

- 文档/测试/代码中的邮箱、令牌、账号 id、链接一律为假值（如 `user@example.com`、`EwB...fake`、
  `M.Cfake`、`https://1drv.ms/fake`）；真实令牌/账号只存在于本机 `/tmp` 与 `data_dir/session.json`，
  不在仓库、提交、文档或报告正文中。
- 抓包与验证日志存 `/tmp/onedrive_*`；测试数据前缀 `onedrive_e2e_`，结束即清理。
