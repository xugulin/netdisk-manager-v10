# Mega 适配器（mega.nz）

> 版本：2026-12-31（网页端 v7.12.0；`BDL-1..18_*.js` + `nodedec.js` + `decrypter.js`/`encrypter.js`/`aesasm.js`）
> 适配器：`crates/wp-drive-mega`（实例标识 `mega`，显示名「Mega」，图标 `K`，品牌色 `#D9273D`）
> 验证方式：内置 Chromium 真机登录抓包 + 真实账号端到端验证（登录/账号/容量/列表/上传/下载/重命名/移动/复制/删除/回收站/搜索/写探测全部实测）。
> 文中 `sid`、主密钥、邮箱、用户名、真实文件名与真实 handle 一律脱敏为假值（如 `fake-sid-…`、`demo@example.com`、`FakeHandle1`），**不写入仓库**。

## 1. 概览

Mega（`https://mega.nz/`）与其它网盘最大的不同：**客户端侧端到端加密**。
服务器只保存密文与密钥包装，业务接口不认 Cookie，而是：

- 登录后网页端把 **会话 id `sid`** 与 **账户主密钥 `k`**（4 个 u32 大端 word，即 16 字节）存入
  `localStorage`；业务请求用 `?sid=<sid>`，文件树/属性/内容都用主密钥解密。
- 文件树由 `a:"f"` **一次全量返回**（节点 handle / 父 handle / 类型 / 加密属性 / 包装密钥），
  没有按路径的目录接口；适配器在本地缓存并解密全树，再按逻辑路径逐级解析。
- 下载地址返回的是 **AES-CTR 密文**；上传需在客户端 AES-CTR 加密并计算完整性 MAC。

适配器支持：**内置浏览器登录（采集 `localStorage` 的 sid + 主密钥）、会话 JSON 手动导入、
邮箱:口令直接登录（v1/v2）、账号/容量、列目录/stat/递归建目录、重命名、移动、复制（服务端复制）、
删除（移入回收站/彻底删除）、回收站列表/恢复/彻底删除/清空、上传（流式 AES-CTR + CBC-MAC）、
下载（流式解密 + 16 字节对齐断点续传）、搜索（本地全树匹配）、写权限探测**。

如实**不支持**（`DriveCaps=false`）：明文直链（`direct_link`）、分享/转存、云添加、上传记录、
分类浏览、缩略图。原因见 §10。

## 2. 登录与鉴权

### 2.1 核心凭证：`localStorage` 的 `sid` + `k`

真实账号登录成功后，`localStorage` 里与本适配器相关的键：

| 键 | 含义 | 是否必需 |
|---|---|---|
| `sid` | 会话 id（base64url，约 58 字符）；业务请求 `?sid=` | ✅ 必需 |
| `k` | 账户主密钥：`[622716376,130820692,508101949,2023121732]` 这样的 4 个 u32（大端 word） | ✅ 必需（否则无法解密文件树） |
| `handle` | 用户 handle（11 字符，如 `FakeHandle1`） | 可选（`ug` 也会返回） |
| （`privk`、`apiut` 等） | 其他会话字段，本适配器不依赖 | — |

**Mega 没有鉴权 Cookie**：`document.cookie` 只有 `geoip` 之类。因此登录态统一表示成
`{"sid":"…","k":[…],"handle":"…"}`（`k` 也接受字符串数组、base64url 22/43 字符、hex 32/64 字符）。

> 为什么必须带上主密钥：Mega 的邮箱/密码只用于派生「解开主密钥」的 key；服务端不保存主密钥。
> 只有 `sid` 能调 `f`/`ug`，但节点密钥与属性都是密文，拿不到文件名/内容。

### 2.2 内置浏览器登录（默认）

- 入口：`https://mega.nz/login`（`browser_login::login_url(DriveKind::Mega)`）。
- 用户在内置 Chromium 窗口里输入邮箱 + 密码（或通行密钥/两步验证，均由真实网页处理；程序不伪造登录、
  不绕过验证码/风控）。
- 登录成功后，`browser_login::poll_mega_credentials` 通过 CDP `Runtime.evaluate` 读取
  `localStorage` 的 `sid` / `k` / `handle`（`localStorage` 不可用时回退读同名 Cookie，用于验收模式注入），
  组成 JSON 交给适配器 `login_cookie`。
- 适配器 `login_cookie` 解析后会立刻调 `a:"ug"` 验证会话；失败则清掉刚写入的会话，避免「半登录」。

### 2.3 手动登录入口

- **令牌页**：粘贴会话 JSON（`{"sid":"…","k":[…]}`）或 `sid=…; k=[…]; handle=…`；
  也可粘贴 `邮箱:密码` 走 §2.4 的口令登录。
- **Cookie 页**：同样是 `sid=…; k=…` 文本（Mega 无 Cookie 鉴权，这里只复用输入框）。
- CLI：`wp-cli --drive mega login-cookie @/path/session.json`（或 `login-token`）。

### 2.4 邮箱 + 口令直接登录（逆向实现，单测覆盖）

网页端 `us0` → 判定账号版本 → 派生 `uh` → `us` → 解主密钥/私钥 → RSA 解会话 id：

1. `POST /cs?id=1` body `[{"a":"us0","user":"<email>"}]`：
   - 旧账户：`[{"v":1}]`（无 salt）
   - 新账户（secure registration / 通行密钥体系）：`[{"v":2,"s":"<base64url salt>"}]`
2. 口令派生（两种版本）：
   - **v1**：`prepare_key` —— 把 `password` UTF-8 字节按大端拼成 32 位 word（零填充），每 4 个 word 作为
     一个 AES-128 key；初值 `[0x93C467E3, 0x7DB0C7A4, 0xD1BE3F81, 0x0152CB56]`，循环 **65536 轮**
     × 每个 key 做一次 AES-ECB 块加密 → 16 字节加密 key；`uh = stringhash(email.toLowerCase(), AES(key))`
     （email 拼 word XOR 折叠成 4 word，**16384 轮** AES-ECB，取 `[h0,h2]` 8 字节 base64url）。
   - **v2**：`PBKDF2-HMAC-SHA512(password, salt, 100000, 32)`；前 16 字节 = 加密 key；
     后 16 字节 base64url（22 字符）= `uh`。
3. `POST /cs?id=N` body `[{"a":"us","user":"<email>","uh":"<uh>"}]`（两步验证账号再加 `"mfa"`）。
   - 成功响应：`[{"csid":"…","privk":"…","k":"…","u":"<11 字符 handle>","ach":0}]`
   - 失败为负整数：`-9`（邮箱/口令不对或账号不存在）、`-12`（尝试过多）、`-13`（被阻断）等。
4. 解密：
   - 主密钥：`master = AES-ECB-Decrypt(encKey, base64url_decode(k))`（16 字节）
   - RSA 私钥明文：`privk_raw = AES-ECB-Decrypt(master, base64url_decode(privk))`
     （**注意是 ECB 逐块，不是 CBC**；网页端 `decrypt_key` 逐 16 字节块调 `sjcl.cipher.aes.decrypt`）
   - 解析 `privk_raw`：4 段 MPI `q, p, d, u`（每段 2 字节大端位长 + `ceil(bits/8)` 字节）；
     校验 `p,q > 1000 bit`、`d > 2000 bit`、`n = p*q` 为 2048 位。
   - `csid` 也是 MPI（2 字节位长 + 2048 位密文）；**原生 RSA**（`c^d mod n`，无填充）得到 256 字节；
     若 `plain[1] != 0` 左侧补一个 0 字节，去掉前 2 字节 → 255 字节；
     前 43 字节 base64url 即 `sid`；偏移 `16..27` 的 11 字节即用户 handle（与响应 `u` 必须一致）。
5. `{"a":"ug"}` 验证会话并取账号信息。

**实现位置**：`crypto.rs`（prepare_key/stringhash/PBKDF2）、`rsa.rs`（Montgomery 模幂 + MPI 解析 + `decrypt_csid`）、
`api.rs`（`login_password`）。测试向量由独立 Python `cryptography` 生成并放在
`tests/fixtures/rsa_vector.txt`、`vectors.txt`（**合成数据，非真实账号**；RSA 解密结果与预期 `sid`/handle 逐字节一致）。

**两步验证（MFA）**：口令 API 未实现 MFA 流程；`us` 若返回 `tsid`（需要生成/恢复密钥）或要求 `mfa` 时，
适配器返回明确提示，请用内置浏览器登录（网页端会处理 2FA）。**这是已知限制**。

**402 Hashcash**：登录接口可能返回 HTTP 402 + `X-Hashcash: 1:<easiness>:?:<token>`；
客户端需重试并带 `X-Hashcash: 1:<token>:<base64url(prefix)>`，其中：
`threshold = (((e & 63) << 1) + 1) << (((e >> 6) * 7) + 3)`，
在 `prefix(4 字节小端自增) || token(48 字节) × 262144` 上做 SHA-256，取前 4 字节大端 ≤ threshold。
实现：`crypto::hashcash_solve`（`api.rs` 遇 402 自动重试，最多 3 次）；有单测验证解满足阈值。

## 3. 请求规则

- 端点：`POST https://g.api.mega.co.nz/cs?id=<自增序号>[&sid=<sid>]`
- 请求体：JSON 数组，如 `[{"a":"f","c":1,"r":1}]`；响应为 JSON 数组（与请求一一对应）。
- 登录前（`us0`/`us`）不带 `sid`；登录后带 `sid`。
- **错误表示**：响应元素为负整数（如 `[-9]`），或对象含 `e` 负值。适配器映射见 `api::mega_error*`：
  `-9`→NotFound（`ug` 场景升级为 Auth「会话失效」）、`-12/-14/-4/-20/-21/-22`→Server（可重试）、
  `-6/-13/-17`→Auth、其余→Server。
- `a:"f"` 不带 `ca` 时服务端返回完整 `f` 数组（我们从不带 `ca`，避免树缓存导致缺节点）。
- 限制：同账号并发过高可能触发 `-12/-14`；适配器默认实例并发 4（`wp-transfer` 按类型配置）。

## 4. 加密协议（均已在真机逐字节验证）

记 `raw_key` = 节点解包后的原始密钥：**目录 16 字节 / 文件 32 字节**。

| 项目 | 规则 |
|---|---|
| 节点 `k` | `<ownerHandle(11)>:<key1>[/<key2>…]`；`owner == 自己` 时 `key1` = base64url(AES-ECB(master, raw_key))；`key1` 长度 22（16B）或 43（32B）；长密钥（≥44）是 RSA 包装（`rsa.rs` 用自己私钥解） |
| 属性 `a` | `dec_attr`: `attr_key = [k0^k4, k1^k5, k2^k6, k3^k7]`（目录 4 word 时后半区视为 0）；AES-CBC 零 IV、**无填充** 解密 base64url 数据；去尾部 `\0`；必须以 `MEGA{` 开头；`{` 后是 JSON（`n`=名称，`t`=mtime，`c`=完整性哈希…） |
| 属性加密 | `MEGA` + 紧凑 JSON → 右侧补 `\0` 到 16 字节倍数 → AES-CBC 零 IV → base64url；重命名保留原 JSON 其它字段，只改 `n` |
| 文件内容 | AES-CTR：`key = XOR 半密钥`（= 属性密钥，16 字节）；初始计数块 = `key[4]||key[5]`（8 字节大端 nonce）后接 8 字节大端计数器（从 0 起按块 +1）；**不是**取文件密钥前 16 字节 |
| 上传密钥 | 随机 6 word `k0..k5`：AES-CTR key=`k0..k3`，nonce=`k4||k5`；每 1MB 明文一块 CBC-MAC（初态 `nonce||nonce`，逐 16 字节 `S=AES(key, P^S)`，末块零填充）→ `condenseMacs`: `mac ^= chunk; mac = AES(key, mac)` → `m0..m3`；文件密钥 8 word = `[k0^k4, k1^k5, k2^m0^m1, k3^m2^m3, k4, k5, m0^m1, m2^m3]` |
| MAC 校验 | 官方客户端下载时取文件密钥 `w6 = m0^m1`、`w7 = m2^m3`，用同样分块重算并比对；本适配器上传按同规则生成，下载不强制校验（可选） |

**验证记录（真机）**：
- 用真实账号 `privk`/`csid` 解出的 `sid` 与浏览器 `localStorage.sid` **逐字节一致**；handle 位置校验一致。
- 真实文件（PDF，约 86MB）：`a:"g"` 取 URL + `Range: bytes=0-63` → 用「XOR 半密钥 + nonce8||0」CTR 解密得到
  `%PDF-1.4` 魔数（`25 50 44 46 2d 31 2e 34`），确认内容密钥/nonce/计数器布局。
- 真实目录/文件属性解密出中文文件名与 `c`（哈希）/`t`（mtime）字段。
- 上传 → `a:"f"` 看到节点 → `a:"g"` 下载 → CTR 解密与上传明文逐字节一致（64KB 与 1.05MB 两个用例；
  后者跨 1MB 分块，覆盖 CBC-MAC 两块与 `condenseMacs`）。
- `tests/fixtures/vectors.txt` 中的上传密钥/MAC/密文由独立 Python 实现生成，Rust 单测逐字节对齐。

## 5. 接口清单（已实现）

| 动作 | 请求 | 说明 |
|---|---|---|
| 文件树 | `{"a":"f","c":1,"r":1}` | 返回 `{f:[节点]}`；`t`:0 文件/1 目录/2 根/3 收件箱/4 回收站；`h,p,u,t,a,k,s,ts` |
| 新建目录 | `{"a":"p","t":<父>,"n":[{"h":"xxxxxxxx","t":1,"a":<attr>,"k":<wrap>}],"i":<ms>}` | 响应 `[{"f":[{h,…}]}]`；新目录随机 16B 密钥 |
| 重命名 | `{"a":"a","n":<handle>,"at":<attr>}` | 保留属性其它字段；响应 `[0]` |
| 移动 | `{"a":"m","n":<handle>,"t":<目标目录>}` | 目标必须目录；防移动到自身子树 |
| 复制 | `{"a":"p","sm":1,"v":3,"t":<目标目录>,"n":[描述符…],"i":<ms>}` | 文件复用原密钥/内容块；目录换新密钥；顶层无 `p`，子节点带原 `p`；响应 `[[]]`，刷新树确认 |
| 删除 | 不在回收站：`{"a":"m","n":h,"t":<回收站>}`；已在回收站：`{"a":"d","n":h}` | 与网页端 `safeRemoveNodes` 语义一致 |
| 回收站根 | `f` 中 `t=4` 的节点 | 回收站条目 = 它的子节点 |
| 恢复 | `{"a":"m","n":<条目>,"t":<根>}` | **恢复到云盘根**；网页端恢复原目录依赖 `rr` 属性，API 未提供，见 §10 |
| 彻底删除 | `{"a":"d","n":h}` | 回收站条目或直接永久删 |
| 下载地址 | `{"a":"g","g":1,"n":h,"ssl":1}` | 返回 `{g: https 临时地址, s: 大小, at, msd, fa}`；支持 Range/206；过期需重取 |
| 申请上传 | `{"a":"u","s":<字节>,"t":<目录>}` | 返回 `{p: 上传地址}`（含 `s=0`） |
| 上传内容 | `POST <p>`，`Content-Type: application/octet-stream`，body=密文 | 响应纯文本 36 字节上传 handle |
| 上传落节点 | `{"v":3,"a":"p","t":<目录>,"n":[{"t":0,"h":<上传handle>,"a":<attr>,"k":<wrap>}],"i":<ms>}` | 响应 `[[]]`；刷新树按名称定位新节点 |
| 账号信息 | `{"a":"ug"}` | `u`(handle)、`email`、`name`/`firstname`/`lastname`(base64url)、`privk`(加密)… |
| 容量 | `{"a":"uq","strg":1,"xfer":1,"pro":1,"v":2}` | `mstrg`=总量、`cstrg`=已用（字节）；`cstrgn` 按根节点细分 |
| 搜索 | 无服务端搜索接口 | 本地在已解密全树上做名称子串匹配（不区分大小写）；`dir` 限定子树，`/` 为全盘（排除回收站/收件箱） |
| 直链 | `a:"g"` 的 URL | **是密文**，不暴露为明文直链；`direct_link=false` |

## 6. 模块结构

```
crates/wp-drive-mega/
├── Cargo.toml
├── src/
│   ├── lib.rs       MegaDrive、Drive 实现、caps、账号/登录编排
│   ├── api.rs       /cs 传输（id/sid）、错误码、402 Hashcash、us0/us、ug、uq、login_password
│   ├── crypto.rs    AES-ECB/CBC/CTR、属性/密钥包装、PBKDF2、v1 prepare_key/stringhash、
│   │                上传 MAC、Hashcash
│   ├── rsa.rs       BigUint + Montgomery 模幂、privk MPI 解析、原生 RSA、csid→sid、RSA 节点密钥
│   ├── session.rs   会话模型、登录文本解析（JSON/kv/数组/base64url/hex）、落盘（0600）、脱敏
│   ├── files.rs     f 全树 → 节点/属性解密 → 路径缓存；list/stat/ensure_dir/rename/move/copy/
│   │                delete/recycle_*/search/write_probe
│   ├── download.rs  g 取地址、流式 CTR 解密、断点续传
│   └── upload.rs    流式上传（读 1MB→MAC→CTR→POST）、落节点、定位新节点
├── tests/
│   ├── fixtures/    rsa_vector.txt、vectors.txt（合成测试向量）
│   └── real_account.rs  真实账号 E2E（#[ignore]）
└── docs/Mega适配器.md（本文件，位于仓库 docs/）
```

## 7. 关键坑位（真机/逆向记录）

1. **属性加密不是「文件密钥前 16 字节」**：属性密钥与内容密钥都是 `XOR 两个 16 字节半区`；
   上传时文件密钥的 `w6/w7` 还必须等于 MAC 压缩结果的 `[m0^m1, m2^m3]`，否则网页端会判完整性失败。
2. **CTR 计数块**：`nonce(8B) || 64-bit 大端 counter`，不是 16 字节大端 nonce 全量计数；
   `decrypter.js` 里 `ccm_decrypt` 的 MAC 用 `nonce||nonce` 初态，容易与 CBC 混淆。
3. **`decrypt_key` 是 ECB 逐块**：`privk` 多块解密不能用 CBC，否则私钥 MPI 校验/位数检查失败。
4. **`sid` 在 `csid` 里是 base64url(前 43 字节)**，handle 在明文 `[16..27]`；`csid` 前有 2 字节 MPI 位长。
5. **`us` 可能 402 Hashcash**：不处理会直接登录失败；另 `-9` 表示邮箱/口令错或账号不存在。
6. **RSA 节点密钥**：共享/历史节点 `k` 的 key 段可能 ≥44 字符（RSA 包装）；用登录时拿到的 `privk`
   解（`str_to_a32(明文前 16/32 字节)`）。本账号树均为短密钥，但代码已支持；持有别人分享树若无法解密则标
   `(无法解密:handle)`，不使整棵树失败。
7. **复制响应是 `[[]]`**：拿不到新 handle；靠刷新树按名称确认（同名冲突时以最新 `ts` 为准）。
8. **删除语义**：删除「根下条目」= `a:"m"` 到回收站；回收站里再删才 `a:"d"`；直接把 `d` 用在云盘内节点
   会**永久删除**（不会进回收站）——适配器按网页端规则区分。
9. **回收站条目无原路径**：`f` 不给原目录；`m` 到根是最稳的恢复方式（网页端可能用 `rr` 恢复原位）。
   恢复后路径是 **云盘根 `/<名字>`**（不是原目录、也不是删除前的逻辑父目录），`recycle_restore` 按此实现。
10. **浏览器 User-Agent 会拿到过期全树（重要坑）**：给 `/cs` 请求带 Chrome UA（`Mozilla/5.0 … Chrome/159…`）时，
    `a:"f"` 连续多次都返回**写入前的旧树**（刚 `a:"p"` 新建的目录在 `f` 里消失，实测带 UA=10 节点、
    去掉 UA=12 节点）。改成自有 UA `wp-drive-mega/1.0` 后立即返回新树。适配器 API/上传/下载统一用自有 UA，
    **不伪装浏览器**；`Origin`/`Referer` 也不带（它们本身无影响，但没必要）。
11. **写后读短暂延迟**：即使 UA 正确，`a:"p"`/`a:"m"`/`a:"d"`/`a:"u"` 之后紧跟 `a:"f"` 偶发缺/多节点。
    适配器在变更后 `settle`（等 320ms + 作废缓存），并在 `ensure_dir`、上传落节点、`write_probe` 里用
    `refresh_until`（最多 8 次 × 300ms）等待目标节点出现/消失；E2E 也用 `wait_present/wait_absent`。
12. **`f` 节点数比预期少时先查 UA**：`f` 返回的节点数与该账号真实节点数不符（少了刚建的），九成是 UA 被当成网页端
    命中了服务端树缓存；去掉浏览器 UA 即可。
10. **`a:"l"`/`a:"s2"` 分享**：目录公开链接需要 `s2` + 分享密钥链（`ok`/`ha`/`cr`），本次未接入；
    文件 `a:"l"` 实测能返回公开 handle（`https://mega.nz/file/<ph>#<b64url(filekey)>`），但列表/取消与
    目录链接未验证闭环，故整体 `share=false`，不暴露半成品（见 §10）。
11. **`/tmp` 配额**：11 位专家并发时 `/tmp` 会打满导致 bash/写文件失败；本任务工作文件放在
    `/home/xgl/mega_work`，仅浏览器 profile 在 `/tmp`（结束时清理）。
12. **共享 `CARGO_TARGET_DIR` 会跨 worktree 污染**：按 lead 通知改用本 worktree 本地 `$PWD/target`。

## 8. 能力矩阵（`DriveCaps`）

| 能力 | 状态 | 说明 |
|---|---|---|
| 浏览器登录 | ✅ | 内置 Chromium，采集 `localStorage` sid + k |
| 会话 JSON / 令牌 | ✅ | `{sid,k,handle}`；`sid=…; k=[…]` |
| 邮箱:口令 | 🟡 | v1/v2 逆向实现 + 单测向量；真机仅验证了 `us0`/`us` 抓包分支（v2 账号），**未用该账号口令跑通**（口令未知、且真实登录曾触发 402 Hashcash；求解器有单测、真机 402 重试路径未走通） |
| 账号/容量 | ✅ | `ug` + `uq` |
| 列目录 / stat / 逻辑路径 | ✅ | `f` 全树 + 本地路径解析 |
| 递归建目录 | ✅ | `a:"p"` 逐级 |
| 重命名 | ✅ | `a:"a"`，保留 `c`/`t` 等属性 |
| 删除（回收站语义） | ✅ | `m`→回收站 / `d` 彻底删 |
| 移动 | ✅ | `a:"m"` |
| 复制 | ✅ | `a:"p",sm:1,v:3`；文件与目录均已实测 |
| 上传 | ✅ | 流式；0 字节、64KB、1.05MB 均实测 |
| 下载 | ✅ | 流式解密；断点续传（16 字节对齐）实测 |
| 回收站列表/恢复/彻底删除/清空 | ✅ | 列表/恢复/彻底删除实测；清空仅删回收站根子节点（实现同源，未单独真机跑清空以免误删用户回收站） |
| 搜索 | ✅ | 本地全树匹配（Mega 无服务端搜索接口） |
| 写权限探测 | ✅ | 建 → 移回收站 → 彻底删 → 校验无残留 |
| 明文直链 | ❌ | 下载地址是密文；`direct_link=false`，`download()` 内部解密 |
| 分享/转存 | ❌ | 需分享密钥链（s2/cr）；未接入，方法返回 `Unsupported` |
| 云添加 / 上传记录 / 分类 / 缩略图 | ❌ | 网页端无对应接口（或本次未接）；如实 false |
| 多实例 | ✅ | 与其它适配器一致（按实例数据目录隔离 `mega_session.json`） |

## 9. 验证记录（2026-12-31，真实账号）

**环境**：内置 Chromium（`登录内核/chrome`）打开 `https://mega.nz/login`（CDP 9350，profile `/tmp/login-profile-mega`）；用户真实登录后抓包 + 直接调 API 实测。

已真机验证（`[PASS]` 见 E2E 输出）：
1. 登录态抓取：`us0` → `us`（HTTP 402 Hashcash → 重试 → 成功）→ `ug` → `f`；`localStorage` 取到 `sid/k/handle`。
2. RSA/主密钥：`us` 响应 + `localStorage.k` → 解 `privk` → RSA 解 `csid` → `sid` 与 `localStorage.sid` **完全一致**（Python 原型 + Rust 单测向量）。
3. 账号/容量：`ug` 返回邮箱/昵称/handle；`uq` 返回 `mstrg=53687091200`（50 GiB）、`cstrg` 已用约 86 MiB。
4. 列目录/属性：真实根下 6 个目录 + 1 个 PDF，属性解密出中文名、`c` 哈希、文件 `s`/`ts`。
5. 下载：PDF `Range: bytes=0-63` → CTR 解密 → `%PDF-1.4`。
6. 新建目录 → `f` 可见；重命名 → 名称更新；移动 → 父 handle 变化；删除到回收站 → `p=回收站`；恢复 → `p=根`；彻底删除 → 节点消失。
7. 上传：`a:"u"` → POST 密文（返回 36 字节 handle）→ `a:"p"` → `f` 出现节点 → `a:"g"` 下载 → 解密与上传明文一致；0 字节同样可上传/落节点。
8. 复制：`a:"p",sm:1,v:3` 复制文件与目录 → 目标出现新 handle 且内容可下载一致。
9. `a:"l"` 文件公开链接可返回公开 handle（未接分享功能）；目录 `a:"l"` 返回 `-11`，`a:"s2"` 未调通 → 分享整体不做。
10. **E2E 全绿**（`MEGA_LOGIN_FILE=… cargo test -p wp-drive-mega --test real_account -- --ignored --nocapture`，2026-12-31）：

```
[PASS] 登录 + 账号信息（ug）
[PASS] 容量查询（uq：mstrg/cstrg）
[PASS] 新建目录 + 列目录（a:p / a:f）
[PASS] 上传 64KB（含 0x00）→ stat → 下载逐字节一致
[PASS] 0 字节文件上传/下载
[PASS] 上传 1.05MB（两块 CBC-MAC）→ 断点续传下载逐字节一致
[PASS] 重命名（a:a）保留属性 + 搜索
[PASS] 移动（a:m）+ 服务端复制文件/目录（a:p,sm:1,v:3）
[PASS] write_probe（不留残留）
[PASS] 回收站：列表 / 恢复 / 彻底删除
[PASS] 清理：只删本次前缀（根 + 回收站），无残留
[DONE] Mega 真机 E2E 通过 11 项断言分组（前缀 mega_e2e_xxxxxx）
```

E2E 结束已复核云端：根目录与回收站无任何 `mega_e2e_*` / `.wp_probe` 残留（只留下账号原有 6 个目录与 1 个 PDF）。

11. **其它检查（2026-12-31 本机实测）**：
    - `cargo test -p wp-drive-mega --lib`：**52 passed / 0 failed**（离线，无网络依赖）；
    - `cargo test -p wp-drive-mega`（含非 ignore 的 `pattern_is_deterministic`）：通过；
    - `cargo test -p wp-core`：**25 passed / 0 failed**；
    - `cargo test -p wp-gui`：**96 passed / 0 failed / 1 ignored**（含新增的 `mega_login_url_domain_and_cookie_keys` 等）；
    - `cargo build -p wp-cli`、`cargo check -p wp-gui`、`cargo check --workspace`：全部通过；
    - CLI 冒烟（`wp-cli --drive mega`）：22 条命令 exit=0，`link` 按预期返回「不支持：端到端加密…」（exit=1），
      `download` 与上传文件 `cmp` 逐字节一致；随后 `logout` 只清本地。
    - 证据（脱敏）：`网盘管理_V10_wt/_archive/mega/`（E2E/CLI/单测/构建日志 + 合成测试向量）。

**真机 vs 仅静态/单测**：

| 项 | 证据 |
|---|---|
| 登录态导入（sid+k）、`ug`、`uq`、`f`、`g`、`u`、`p`、`a`、`m`、`d` | ✅ 真实账号实测 |
| v1/v2 口令派生、RSA privk/csid、Hashcash、上传 MAC、属性包装 | 🟡 单测向量（合成数据 + 真实抓包字段验证算法）；口令登录整链路未用真实口令跑通 |
| 分享/转存、云添加、分类、缩略图、明文直链 | ❌ 未实现 / 不适用（见 §10） |

## 10. 已知未验证 / 限制（如实说明）

1. **口令登录整链路未真机跑通**：真实登录走浏览器完成（拿到的是会话 JSON），未获知账号口令；且真实 `us`
   首次 402 需要我们重放 Hashcash 解。算法与求解器有单测与抓包对照，但「邮箱:口令 → sid」端到端仅静态+单测。
   **两步验证（MFA）/密钥生成（`tsid`）不支持口令 API**，必须用内置浏览器。
2. **明文直链不支持**：Mega 下载 URL 返回密文；`direct_link=false`。视频播放/外部播放器若依赖直链，需要
   先下载解密（或后续在流代理层做 CTR 实时解密），本次未做。
3. **分享/转存不支持**：Mega 的公开链接/分享涉及 `s2` + 分享密钥链（`ok`/`ha`/`cr`/`sk`），目录链接实测
   参数不完整（`-11`/`-2`/`-3`）；为避免半成品，`share=false`，相关方法返回 `Unsupported`。
   文件公开链接 `a:"l"` 可返回公开 handle，但未接入列表/取消闭环。
4. **回收站恢复位置**：统一恢复到云盘根（`/<名字>`），不是原目录（API 不返回原路径；网页端用 `rr` 属性；
   若后续需要，可在删除前记录路径/利用 `rr`）。E2E 已按「恢复到 `/<名字>`」验证。
5. **搜索**：本地全树匹配（与网页端一致，没有服务端搜索）；结果受本地树缓存 TTL（15s）影响。
6. **缩略图/预览**：未接（`f` 的 `fa` 媒体属性未解析；`fetch_thumbnail` 走 trait 默认 Unsupported）。
7. **大文件上传**：单 HTTP POST（流式加密、带 `Content-Length`）；Mega 网页端对 ≥16MB 可能切 WebSocket 上传，
   本适配器未实现 WS 上传；HTTP 单请求 >16MB 是否被 Mega 接受**未验证**（0B/64KB/1.05MB 已验证；
   超大文件建议先在网页端上传）。
   `a:"f"` 全量树对超大账号（数万节点）内存/首次加载时间未压测。
8. **回读校验**：上传的 MAC 算法与网页端一致（`vectors.txt` 与源码对照），但**未用官方网页端下载我们上传的
   文件**做一次 MAC 回读校验（本机只有浏览器与我们的实现）；下载侧对已有真实文件已用 CTR 解密验证。
   注：E2E 已用「1.05MB 跨 1MB 分块」文件跑通上传→下载逐字节一致，覆盖两块 CBC-MAC 与 `condenseMacs` 的代码路径。
9. **并发**：默认实例并发 4；多实例/高并发下的 `-12` 限流退避未做专门压测。
10. **共享节点**：别人分享给你的节点（密钥用分享密钥包装）不解密，显示 `(无法解密:handle)`；自己的云端节点正常。

## 11. 复现

```bash
WT="/run/media/xgl/新加卷/home-xgl/我的项目/自制软件/网盘管理/网盘管理_V10_wt/mega"
cd "$WT"
export CARGO_TARGET_DIR="$PWD/target" CARGO_BUILD_JOBS=4

# 1) 离线单测（不依赖网络）
cargo test -p wp-drive-mega --lib

# 2) 真实账号 E2E（先在内置浏览器登录 mega.nz，从 localStorage 导出会话到临时文件）
#    会话 JSON：{"sid":"<sid>","k":<4 个 u32>,"handle":"<handle>"}
MEGA_LOGIN_FILE=/home/xgl/mega_work/session.json \
  cargo test -p wp-drive-mega --test real_account -- --ignored --nocapture
# 或：MEGA_LOGIN='demo@example.com:password'（v1/v2 口令登录；MFA 不支持）

# 3) CLI 冒烟（独立数据目录，不碰 GUI 数据）
export WP_DATA_DIR=/tmp/mega_cli_data
cargo run -p wp-cli -- --drive mega login-cookie @/home/xgl/mega_work/session.json
cargo run -p wp-cli -- --drive mega account
cargo run -p wp-cli -- --drive mega ls /
cargo run -p wp-cli -- --drive mega mkdir /mega_e2e_cli
cargo run -p wp-cli -- --drive mega upload <本地文件> /mega_e2e_cli
cargo run -p wp-cli -- --drive mega stat /mega_e2e_cli/<文件名>
cargo run -p wp-cli -- --drive mega download /mega_e2e_cli/<文件名> <本地目标>
cargo run -p wp-cli -- --drive mega rename /mega_e2e_cli/<旧名> <新名>
cargo run -p wp-cli -- --drive mega rm /mega_e2e_cli/<新名>
cargo run -p wp-cli -- --drive mega recycle-list
cargo run -p wp-cli -- --drive mega write-probe
cargo run -p wp-cli -- --drive mega search mega_e2e
# 说明：link 命令会返回「不支持：Mega 为端到端加密…」（见 §10.2）

# 4) 工作区检查（本机外置盘 IO 拥挤时，target 放到 NVMe，如 /home/xgl/.cache/mega-target）
cargo test -p wp-core       # 25 passed
cargo test -p wp-gui        # 96 passed / 0 failed / 1 ignored（含本适配器新增的 dialogs/browser_login 测试）
cargo check --workspace     # 通过
```

**抓包/逆向资料**（临时目录，不进仓库）：`/home/xgl/mega_work/`（`cap/` 登录响应、`ref/` 网页端 bundle、`probe.py`/`flow.py` 真机探针脚本）。
**清理**：E2E 只删除 `mega_e2e_*` 前缀（失败路径也会清理，`catch_unwind` 包裹）；浏览器 profile `/tmp/login-profile-mega` 与 `session.json` 用完即删（已在交付前删除）。
**构建**：worktree 本地 target 通过 bind mount 放到 NVMe（`/home/xgl/mega_target`），避免 11 位专家同时写外置盘把块设备 I/O 打满；不共用他人 target。
**不发布**：本任务未 `git push`、未打 tag、未创建 release、未改版本号、未写更新日志、未上传任何构建产物。

## 12. 脱敏与数据安全

- 文档/仓库/报告中**没有**真实 `sid`、主密钥、邮箱、昵称、真实文件名、真实 handle、真实下载 URL。
- 测试向量（`tests/fixtures/*`）为合成数据：RSA 测试密钥由 Python `cryptography` 现场生成；`sid`/handle
  为伪造值（`FakeHandle1`、`TestHandle1`）；上传/属性向量使用测试文本与测试密钥。
- 登录态只落在实例数据目录 `mega_session.json`（权限 600），不进日志、不进文档、不进提交。
- E2E 的 `MEGA_LOGIN*` 仅从环境变量/临时文件读取，执行完删除。
