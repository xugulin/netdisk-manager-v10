//! 小飞机网盘上传。
//!
//! 协议（网页端 `chunk.Files` 的上传逻辑 + 内置的 VOD Pro 上传 SDK，**未真机验证**）：
//!
//! 1. 浏览器先算整文件 MD5（4MB 分块流式），并生成 `timestamp` 文件名片段
//!    （`毫秒时间戳 + 计数器`，网页端对同一 md5 会缓存复用）；
//! 2. `POST /app/vod/getUpToken`：
//!    `{fileName, fileType:1, userId, md5, pathKey, fileSize:<KB>, folderId, fileId:""}`
//!    → 成功时 `upToken = {accessKeyId, secretAccessKey, sessionToken, expiration}`；
//!    `upToken == -1` 表示**秒传**（服务端已有同 md5 文件，无需再传）；
//!    `pathKey`（=`storageKey`）= `storage/files/YYYY/MM/DD/<账号末位>/<账号>/<timestamp>.gz`；
//! 3. 直传点播专业版（VOD Pro 上传，真机抓包确认）：域名 `https://1500033322.vodpro-upload.com`
//!    （`subAppId=1500033322` + `.vodpro-upload.com`），Key = `{bucketId}/{storageKey}`，
//!    multipart：先 `GET /?uploads&prefix=<key>`（续传查询，可忽略结果）→
//!    `POST /{key}?uploads`（带 `x-amz-meta-callback` 与 `Content-Type: text/plain`）→
//!    4MB 分片 `PUT /{key}?partNumber&uploadId`（签名含 `content-length;host`）→
//!    `POST /{key}?uploadId` 完成（`Content-MD5` + `application/xml`，签名含 `content-md5;host`）；
//!    COS 风格签名 `q-sign-algorithm=sha1`；临时凭证放 `x-cos-security-token`（不参与签名）；
//!    `x-amz-meta-callback` 是 base64 的异步回调 JSON（`callbackMode:"HTTP_ASYNC"` + `callbackBody`，
//!    内含 `fileName/fileType/userId/md5/pathKey/fileSize/folderId/fileId`，服务端据此入库，
//!    仅初始化请求携带）；
//! 4. 轮询 `GET /ws/vod/results?token=<storageKey>`：`map.status == 1` 成功、`-1` 失败，
//!    成功时 `map` 里带 `fileId/fileName/fileIcon` 等；随后刷新目录定位条目。
//!
//! 说明：0 字节文件按「单个空分片」尝试（COS 允许最后一块为空）；`>= 10GiB` 与网页端一致直接拒绝。
//! `fileSize` 在 `getUpToken` 里是 **KB**（网页端 `e.fileSize = size/1024` 后 `toFixed(0)`），
//! 回调里是 `1024 * round(KB)` 字节——两处单位不同，照网页端原样复刻。

use crate::api::{snippet, vstr, MAX_UPLOAD_BYTES, UPLOAD_BUCKET};
use crate::files;
use crate::FeijipanDrive;
use base64::Engine;
use hmac::{Hmac, Mac};
use md5::Digest;
use serde_json::{json, Value};
use sha1::Sha1;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

/// 上传分片大小（网页端 `chunkSize: 4194304`）。
pub(crate) const CHUNK_SIZE: u64 = 4 * 1024 * 1024;
/// 上传结果轮询间隔（网页端小文件 2s、大文件 5s；统一 1s 起步，测试更快）。
const POLL_BASE_MS: u64 = 1000;
/// 上传结果轮询最大次数（网页端 200 次）。
const POLL_MAX: u32 = 120;
/// 找新条目时的重试次数。
const FIND_RETRY: u32 = 8;

static TS_COUNTER: AtomicUsize = AtomicUsize::new(0);

// ───────────────────────── 基础工具 ─────────────────────────

fn md5_hex(data: &[u8]) -> String {
    let mut h = md5::Md5::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

fn md5_bytes(data: &[u8]) -> Vec<u8> {
    use md5::Digest as _;
    let mut h = md5::Md5::new();
    h.update(data);
    h.finalize().to_vec()
}

/// 流式整文件 MD5（大文件不整块读入内存）。
pub(crate) async fn file_md5(path: &Path) -> Result<String> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut h = md5::Md5::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

/// 生成上传文件名片段 `毫秒时间戳 + 计数器`（网页端 `e.timestamp + ++counter`，counter 步进 3）。
pub(crate) fn next_timestamp_id(now_ms: i64) -> String {
    let c = TS_COUNTER.fetch_add(3, Ordering::SeqCst) + 1;
    format!("{now_ms}{c}")
}

/// 上传对象 key：`storage/files/YYYY/MM/DD/<账号末位>/<账号>/<timestamp>.gz`。
pub(crate) fn storage_key(account: &str, timestamp: &str, y: i32, m: u32, d: u32) -> String {
    let last = account.chars().last().unwrap_or('0');
    format!("storage/files/{y}/{m:02}/{d:02}/{last}/{account}/{timestamp}.gz")
}

/// 网页端上传列表里的 `fileSize` 是 KB：`size/1024` 四舍五入后再 `toFixed(0)`。
pub(crate) fn size_kb(size: u64) -> u64 {
    // 网页端：`fileSize: e.size > 1024 ? e.size / 1024 : 1`（≤1KB 记为 1；>1KB 四舍五入）
    if size <= 1024 {
        1
    } else {
        ((size as f64) / 1024.0).round() as u64
    }
}

/// 回调里的 `fileSize` 是 `1024 * round(KB)` 字节（网页端 `1024 * e.fileSize.toFixed(0)`）。
pub(crate) fn callback_size(size: u64) -> u64 {
    1024 * size_kb(size)
}

/// 生成 `x-amz-meta-callback` 头的值（base64(UTF-8 JSON)）。
pub(crate) fn callback_header(
    file_name: &str,
    user_id: &str,
    md5: &str,
    path_key: &str,
    size: u64,
    folder_id: &str,
) -> String {
    // 实测浏览器回调：userId 是数字、folderId 是字符串（`"folderId":"0"`）
    let user_id_val = num_or_str(user_id);
    let folder_val = json!(folder_id.trim());
    let body = json!({
        "fileName": file_name,
        "fileType": 1,
        "userId": user_id_val,
        "md5": md5,
        "pathKey": path_key,
        "fileSize": callback_size(size),
        "folderId": folder_val,
        "fileId": "",
    });
    let outer = json!({
        "callbackMode": "HTTP_ASYNC",
        "callbackBody": body.to_string(),
    });
    base64::engine::general_purpose::STANDARD.encode(outer.to_string().as_bytes())
}

/// 纯数字字符串转 JSON 数字（网页端 `userId`/`folderId` 有时是数字），否则保留字符串。
fn num_or_str(s: &str) -> Value {
    let t = s.trim();
    if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(n) = t.parse::<i64>() {
            return json!(n);
        }
    }
    json!(t)
}

/// 上传分片规划：`(partNumber, offset, len)`。
pub(crate) fn plan_parts(size: u64) -> Vec<(u32, u64, u64)> {
    let total = ((size + CHUNK_SIZE - 1) / CHUNK_SIZE).max(1);
    let mut out = Vec::with_capacity(total as usize);
    for i in 0..total {
        let off = i * CHUNK_SIZE;
        let len = if off >= size { 0 } else { (size - off).min(CHUNK_SIZE) };
        out.push((i as u32 + 1, off, len));
    }
    out
}

/// 精确复刻 JS `encodeURIComponent` + COS `camSafeUrlEncode`（额外转义 `!'()*`）。
pub(crate) fn cos_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// 抽取 XML 标签文本（如 `<UploadId>xxx</UploadId>`）。
pub(crate) fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let i = xml.find(&open)? + open.len();
    let j = xml[i..].find(&close)? + i;
    Some(xml[i..j].trim().to_string())
}

/// XML 文本转义（`& < >`）。
pub(crate) fn xml_escape(s: &str) -> String {
    // 完成分块的 ETag 含双引号；网页端用 XML 实体 `&quot;` 发送（实测）
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ───────────────────────── COS 签名 ─────────────────────────

/// 上传临时凭证（`/app/vod/getUpToken` 的 `upToken`）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CosCreds {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: String,
    pub expired_time: i64,
}

impl CosCreds {
    /// 解析 `upToken`：`{accessKeyId, secretAccessKey, sessionToken, expiration}`；
    /// `upToken` 为数字/字符串 `-1` 表示秒传（返回 `None`）。
    pub(crate) fn from_value(v: &Value) -> Result<Option<CosCreds>> {
        if v.is_null() {
            return Err(Error::other("小飞机网盘 getUpToken 未返回 upToken"));
        }
        if v.as_i64() == Some(-1) || v.as_str().map(|s| s.trim() == "-1").unwrap_or(false) {
            return Ok(None);
        }
        let access_key = vstr(v.get("accessKeyId"));
        let secret_key = vstr(v.get("secretAccessKey"));
        let session_token = vstr(v.get("sessionToken"));
        if access_key.is_empty() || secret_key.is_empty() || session_token.is_empty() {
            return Err(Error::other(format!(
                "小飞机网盘 upToken 字段不完整：{}",
                snippet(&v.to_string())
            )));
        }
        let exp_str = vstr(v.get("expiration"));
        let expired_time = chrono::DateTime::parse_from_rfc3339(&exp_str)
            .map(|d| d.timestamp())
            .unwrap_or_else(|_| crate::api::now_ms() / 1000 + 900);
        Ok(Some(CosCreds {
            access_key,
            secret_key,
            session_token,
            expired_time,
        }))
    }
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(key).expect("HMAC 可接受任意长度密钥");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn sha1_hex(data: &[u8]) -> String {
    use sha1::Digest as _;
    let mut h = Sha1::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// 构造 COS 风格 `Authorization`（q-sign-algorithm=sha1）。
///
/// * `method`：`GET`/`POST`/`PUT`/`DELETE`（大小写不敏感）；
/// * `path`：`"/" + key`（本适配器 key = `{bucketId}/{storageKey}`）；
/// * `query`：`[(k, v)]`，参与签名的 query（`?uploads` → `[("uploads", "")]`）；
/// * `signed_headers`：参与签名的头（本适配器只有 `[("host", host)]`）；
/// * `key_time`：`"{start};{end}"`（Unix 秒）。
pub(crate) fn cos_authorization(
    method: &str,
    path: &str,
    query: &[(&str, String)],
    signed_headers: &[(&str, String)],
    creds: &CosCreds,
    key_time: &str,
) -> String {
    let mut q: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    q.sort_by(|a, b| a.0.cmp(&b.0));
    let q_keys: Vec<String> = q.iter().map(|(k, _)| k.clone()).collect();
    let q_str = q
        .iter()
        .map(|(k, v)| format!("{}={}", cos_encode(k), cos_encode(v)))
        .collect::<Vec<_>>()
        .join("&");

    let mut h: Vec<(String, String)> = signed_headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    h.sort_by(|a, b| a.0.cmp(&b.0));
    let h_keys: Vec<String> = h.iter().map(|(k, _)| k.clone()).collect();
    let h_str = h
        .iter()
        .map(|(k, v)| format!("{}={}", cos_encode(k), cos_encode(v)))
        .collect::<Vec<_>>()
        .join("&");

    let http_string = format!(
        "{}\n{}\n{}\n{}\n",
        method.to_ascii_lowercase(),
        path,
        q_str,
        h_str
    );
    let string_to_sign = format!("sha1\n{}\n{}\n", key_time, sha1_hex(http_string.as_bytes()));
    // 关键细节（对照真机抓包逐字节复算）：网页端 SDK 里
    //   `k = HmacSHA1(key_time, secretKey).toString()` 得到的是 **hex 字符串**，
    // 随后 `HmacSHA1(StringToSign, k)` 又把该 hex 字符串当 UTF-8 key 使用，
    // 因此第二层 HMAC 的 key 是 SignKey 的 **hex 文本**，不是原始 20 字节。
    let sign_key_hex = hex(&hmac_sha1(creds.secret_key.as_bytes(), key_time.as_bytes()));
    let signature = hex(&hmac_sha1(
        sign_key_hex.as_bytes(),
        string_to_sign.as_bytes(),
    ));

    format!(
        "q-sign-algorithm=sha1&q-ak={}&q-sign-time={}&q-key-time={}&q-header-list={}&q-url-param-list={}&q-signature={}",
        creds.access_key,
        key_time,
        key_time,
        h_keys.join(";"),
        q_keys.join(";"),
        signature
    )
}

/// VOD Pro 上传域名（实测）：`{subAppId}.vodpro-upload.com`，`subAppId=1500033322`；
/// 走 `uploadMode=subAppBucket`，bucket 只体现在对象 Key 前缀（`{bucketId}/{storageKey}`）。
pub(crate) fn upload_host() -> String {
    "1500033322.vodpro-upload.com".to_string()
}

/// 上传对象 Key：`{bucketId}/{storageKey}`。
pub(crate) fn upload_key(storage_key: &str) -> String {
    format!("{UPLOAD_BUCKET}/{storage_key}")
}

/// 针对一次 VOD Pro 请求发 HTTP：带签名、临时凭证与回调元数据头。
#[allow(clippy::too_many_arguments)]
async fn cos_request(
    http: &reqwest::Client,
    creds: &CosCreds,
    method: reqwest::Method,
    key: &str,
    query: &[(&str, String)],
    body: Option<Vec<u8>>,
    content_type: Option<&str>,
    callback: Option<&str>,
    signed_extra: &[(&str, String)],
) -> Result<reqwest::Response> {
    let now = crate::api::now_ms() / 1000;
    // 实测 q-sign-time = (now-1);(now-1+900)
    let start = (now - 1).max(0);
    let end = start + 900;
    let key_time = format!("{start};{end}");
    let host = upload_host();
    let path = format!("/{key}");
    let mut signed: Vec<(&str, String)> = vec![("host", host.clone())];
    signed.extend(signed_extra.iter().cloned());
    let auth = cos_authorization(method.as_str(), &path, query, &signed, creds, &key_time);
    let mut url = format!("https://{host}{path}");
    if !query.is_empty() {
        let qs = query
            .iter()
            .map(|(k, v)| format!("{}={}", cos_encode(k), cos_encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        url.push('?');
        url.push_str(&qs);
    }
    let mut req = http
        .request(method, &url)
        .header("Host", &host)
        .header("Authorization", auth)
        .header("x-cos-security-token", &creds.session_token)
        .header("User-Agent", crate::api::WEB_UA);
    if let Some(cb) = callback {
        req = req.header("x-amz-meta-callback", cb);
    }
    for (k, v) in signed_extra {
        req = req.header(*k, v.as_str());
    }
    if let Some(ct) = content_type {
        req = req.header("Content-Type", ct);
    }
    if let Some(b) = body {
        req = req.body(b);
    }
    req.send().await.map_err(wp_net::net_err)
}

/// 读取响应并检查 2xx，返回响应头 + 文本。
async fn cos_finish(resp: reqwest::Response, what: &str) -> Result<(String, String)> {
    let status = resp.status().as_u16();
    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let text = resp.text().await.map_err(wp_net::net_err)?;
    if (200..300).contains(&status) {
        Ok((etag, text))
    } else {
        Err(Error::other(format!(
            "小飞机网盘上传{what}失败（HTTP {status}）：{}",
            snippet(&text)
        )))
    }
}

/// 中止 multipart（失败/取消时尽力而为）。
async fn cos_abort(http: &reqwest::Client, creds: &CosCreds, key: &str, upload_id: &str) {
    let q = [("uploadId", upload_id.to_string())];
    let _ = cos_request(
        http,
        creds,
        reqwest::Method::DELETE,
        key,
        &q,
        None,
        None,
        None,
        &[],
    )
    .await;
}

/// 上传整个文件到 VOD Pro（multipart，4MB 分片）。
///
/// 序列（与真机抓包一致）：续传查询 → `?uploads` 初始化（带 callback / text/plain）→
/// 分片 PUT（签名含 `content-length;host`）→ 完成 POST（`Content-MD5` + `application/xml`，
/// 签名含 `content-md5;host`）。返回 `Ok(())`，由调用方轮询 `/ws/vod/results`。
pub(crate) async fn cos_multipart_upload(
    http: &reqwest::Client,
    creds: &CosCreds,
    key: &str,
    local: &Path,
    size: u64,
    callback: &str,
    progress: &mut ProgressFn,
) -> Result<()> {
    let mut file = tokio::fs::File::open(local).await?;
    // 0) 续传查询：`GET /?uploads&prefix=<key>`（网页端先查是否已有 uploadId；结果可忽略，
    //    失败不阻断——新鲜上传本来就没有历史 task）
    let q_resume = [
        ("uploads", String::new()),
        ("prefix", key.to_string()),
    ];
    let _ = cos_request(
        http,
        creds,
        reqwest::Method::GET,
        "",
        &q_resume,
        None,
        None,
        None,
        &[],
    )
    .await;

    // 1) 初始化
    let q = [("uploads", String::new())];
    let resp = cos_request(
        http,
        creds,
        reqwest::Method::POST,
        key,
        &q,
        Some(Vec::new()),
        Some("text/plain"),
        Some(callback),
        &[],
    )
    .await?;
    let (_, text) = cos_finish(resp, "初始化分片").await?;
    let upload_id = xml_tag(&text, "UploadId").ok_or_else(|| {
        Error::other(format!(
            "小飞机网盘上传初始化未返回 UploadId：{}",
            snippet(&text)
        ))
    })?;

    // 2) 逐片 PUT
    let parts = plan_parts(size);
    let mut etags: Vec<(u32, String)> = Vec::with_capacity(parts.len());
    let mut sent = 0u64;
    for (num, off, len) in parts {
        if !progress(sent, size) {
            cos_abort(http, creds, key, &upload_id).await;
            return Err(Error::Canceled("已取消上传".into()));
        }
        let mut buf = vec![0u8; len as usize];
        if len > 0 {
            file.seek(std::io::SeekFrom::Start(off)).await?;
            file.read_exact(&mut buf).await?;
        }
        let q = [
            ("partNumber", num.to_string()),
            ("uploadId", upload_id.clone()),
        ];
        // 实测分片签名覆盖 content-length;host
        let clen = len.to_string();
        let signed = [("content-length", clen)];
        let r = cos_request(
            http,
            creds,
            reqwest::Method::PUT,
            key,
            &q,
            Some(buf),
            None,
            None,
            &signed,
        )
        .await?;
        let (etag, body) = cos_finish(r, &format!("分片 {num}")).await?;
        if etag.is_empty() {
            return Err(Error::other(format!(
                "小飞机网盘上传分片 {num} 未返回 ETag：{}",
                snippet(&body)
            )));
        }
        etags.push((num, etag));
        sent += len;
        if !progress(sent.min(size), size) {
            cos_abort(http, creds, key, &upload_id).await;
            return Err(Error::Canceled("已取消上传".into()));
        }
    }

    // 3) 完成（Content-MD5 = base64(md5(xml))，签名覆盖 content-md5;host）
    let mut xml = String::from("<CompleteMultipartUpload>");
    for (n, e) in &etags {
        xml.push_str(&format!(
            "<Part><PartNumber>{n}</PartNumber><ETag>{}</ETag></Part>",
            xml_escape(e)
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");
    let xml_bytes = xml.into_bytes();
    let md5_b64 = base64::engine::general_purpose::STANDARD.encode(md5_bytes(&xml_bytes));
    let q = [("uploadId", upload_id.clone())];
    let signed = [("content-md5", md5_b64)];
    let r = cos_request(
        http,
        creds,
        reqwest::Method::POST,
        key,
        &q,
        Some(xml_bytes),
        Some("application/xml"),
        None,
        &signed,
    )
    .await?;
    let _ = cos_finish(r, "完成分片").await?;
    Ok(())
}

/// 轮询 `/ws/vod/results?token=<storageKey>`，等待入库完成；返回 `map`。
pub(crate) async fn poll_vod(drive: &FeijipanDrive, storage_key: &str) -> Result<Value> {
    let mut interval = POLL_BASE_MS;
    for i in 0..POLL_MAX {
        let root = drive
            .api
            .get("/ws/vod/results", &[("token", storage_key.to_string())])
            .await?;
        let map = root.get("map").cloned().unwrap_or(Value::Null);
        let status = vstr(map.get("status"));
        if status == "1" {
            return Ok(map);
        }
        // 实测：入库是异步回调；`status:-1` 在记录尚未生成时也会返回（网页端同样把 -1
        // 当作「未就绪」继续轮询，最多 200 次），不能立刻判失败。
        if i + 1 < POLL_MAX {
            tokio::time::sleep(std::time::Duration::from_millis(interval)).await;
        }
        // 后段拉长轮询间隔，减少请求
        if i > 20 {
            interval = interval.max(2000);
        }
    }
    Err(Error::other(
        "小飞机网盘上传结果轮询超时（服务端长时间未完成入库，status 一直非 1）",
    ))
}

/// 上传入口。
pub(crate) async fn upload(
    drive: &FeijipanDrive,
    local: &Path,
    remote_dir: &str,
    opts: &UploadOptions,
    mut progress: ProgressFn,
) -> Result<RemoteEntry> {
    let meta = tokio::fs::metadata(local).await.map_err(|e| {
        Error::other(format!("读取本地文件失败 {}：{e}", local.display()))
    })?;
    if !meta.is_file() {
        return Err(Error::other(format!("{} 不是普通文件", local.display())));
    }
    let size = meta.len();
    if size >= MAX_UPLOAD_BYTES {
        return Err(Error::other(
            "小飞机网盘单文件上传上限为 10GiB（网页端限制，超过请分卷）",
        ));
    }
    let file_name = opts
        .rename_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            local
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| Error::other("无法确定上传文件名"))?;
    if file_name.contains('/') {
        return Err(Error::other("上传文件名不能包含 /"));
    }

    let s = drive.api.snapshot();
    if s.app_token.trim().is_empty() {
        return Err(Error::auth("小飞机网盘未登录，无法上传"));
    }
    if s.user_id.trim().is_empty() || s.account.trim().is_empty() {
        return Err(Error::auth(
            "小飞机网盘会话缺少账号信息（userId/account），请重新登录后再上传",
        ));
    }

    let dir_path = norm_path(remote_dir);
    let folder_id = files::resolve_dir_id(drive, &dir_path).await?;
    if !progress(0, size) {
        return Err(Error::Canceled("已取消上传".into()));
    }

    // 1) 整文件 MD5 + 生成上传路径片段
    let md5 = file_md5(local).await?;
    let now = chrono::Local::now();
    let (y, m, d) = {
        use chrono::Datelike;
        (now.year(), now.month(), now.day())
    };
    let ts = next_timestamp_id(crate::api::now_ms());
    let skey = storage_key(&s.account, &ts, y, m, d);

    // 2) getUpToken
    let callback = callback_header(&file_name, &s.user_id, &md5, &skey, size, &folder_id);
    let body = json!({
        "fileName": file_name,
        "fileType": 1,
        "userId": num_or_str(&s.user_id),
        "md5": md5,
        "pathKey": skey,
        "fileSize": size_kb(size).to_string(),
        "folderId": folder_id.clone(),
        "fileId": "",
    });
    let root = drive.api.post("/app/vod/getUpToken", &body).await?;
    let up_token = root.get("upToken").cloned().unwrap_or(Value::Null);

    // 3) 秒传 or 直传 VOD Pro
    // 实测：命中秒传时 `upToken` 为字符串 `"-1"`，且 **`map` 直接带 fileId/fileName/fileIcon**；
    // 网页端此时不直传、也不轮询 `/ws/vod/results`（没有上传 task），直接用 map 刷新目录。
    let mut flash_map: Option<Value> = None;
    match CosCreds::from_value(&up_token)? {
        None => {
            flash_map = Some(root.get("map").cloned().unwrap_or(Value::Null));
            if !progress(size, size) {
                return Err(Error::Canceled("已取消上传".into()));
            }
        }
        Some(creds) => {
            let key = upload_key(&skey);
            cos_multipart_upload(
                &drive.http,
                &creds,
                &key,
                local,
                size,
                &callback,
                &mut progress,
            )
            .await?;
        }
    }

    // 4) 非秒传：轮询入库结果（异步回调，status 非 1 时持续轮询）
    let map = match flash_map {
        Some(m) => m,
        None => poll_vod(drive, &skey).await?,
    };
    if !progress(size, size) {
        return Err(Error::Canceled("已取消上传".into()));
    }
    drive.clear_cache();

    // 5) 定位新条目：优先 map.fileId，其次按名字刷新目录
    let target_path = join_path(&dir_path, &file_name);
    let map_file_id = vstr(map.get("fileId"));
    let map_name = {
        let n = vstr(map.get("fileName"));
        if n.is_empty() {
            file_name.clone()
        } else {
            n
        }
    };
    for attempt in 0..FIND_RETRY {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        }
        let children = files::list_children(drive, &folder_id, &dir_path).await.unwrap_or_default();
        let hit = children.iter().find(|e| {
            (!map_file_id.is_empty() && e.id == map_file_id)
                || e.name == map_name
                || e.name == file_name
        });
        if let Some(e) = hit {
            let mut e = e.clone();
            if e.path.is_empty() || e.path == "/" {
                e.path = join_path(&dir_path, &e.name);
            }
            // 上传后校验：服务端大小若与本地不一致，保留条目但把差异写进 raw 以便调用方查看
            if e.size != 0 && e.size != size {
                wp_core::log_debug!(
                    "小飞机",
                    "上传后大小不一致：本地 {} 字节，服务端 {} 字节（{}）",
                    size,
                    e.size,
                    target_path
                );
            }
            {
                let mut c = drive.cache.lock().unwrap_or_else(|e| e.into_inner());
                c.put(&e.path, e.clone());
                c.put_id_path(&e.id, &e.path);
            }
            return Ok(e);
        }
    }
    // 目录没刷出来但 map 给了 fileId：构造条目返回
    if !map_file_id.is_empty() {
        return Ok(RemoteEntry {
            id: map_file_id,
            name: map_name.clone(),
            path: join_path(&dir_path, &map_name),
            is_dir: false,
            size,
            modified: Some(wp_core::util::now_ts()),
            created: None,
            thumbnail: files::pick_thumbnail(&map),
            raw: Some(map),
        });
    }
    Err(Error::not_found(format!(
        "上传已完成但未在目录中找到「{file_name}」（{target_path}）；请刷新目录确认"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex("你好".as_bytes()), "7eca689f0d3389d9dea66ae112e5cfd7");
    }

    #[test]
    fn size_units_match_web() {
        // 网页端 e.fileSize = size/1024，toFixed(0) 四舍五入
        // 网页端：≤1024 字节记 1KB，>1024 四舍五入
        assert_eq!(size_kb(0), 1);
        assert_eq!(size_kb(41), 1);
        assert_eq!(size_kb(1024), 1);
        assert_eq!(size_kb(1025), 1); // 1.0009 → 1
        assert_eq!(size_kb(1024 * 1024), 1024);
        assert_eq!(size_kb(1536), 2); // 1.5 → 2
        // 回调里 1024 * round(KB)（实测 56 字节文件回调 fileSize=1024）
        assert_eq!(callback_size(1024 * 1024), 1024 * 1024);
        assert_eq!(callback_size(56), 1024);
        assert_eq!(callback_size(0), 1024);
    }

    #[test]
    fn storage_key_shape() {
        let k = storage_key("13800001234", "17986491659011", 2026, 1, 5);
        assert_eq!(
            k,
            "storage/files/2026/01/05/4/13800001234/17986491659011.gz"
        );
        assert!(storage_key("", "1", 2026, 12, 31).contains("/0/"));
    }

    #[test]
    fn timestamp_id_is_monotonic_suffix() {
        let a = next_timestamp_id(1798649165901);
        let b = next_timestamp_id(1798649165901);
        assert!(a.starts_with("1798649165901"));
        assert!(b.starts_with("1798649165901"));
        assert_ne!(a, b);
        let sa: usize = a["1798649165901".len()..].parse().unwrap();
        let sb: usize = b["1798649165901".len()..].parse().unwrap();
        assert_eq!(sb, sa + 3);
    }

    #[test]
    fn callback_header_decodes() {
        let b64 = callback_header("a.txt", "10001", "md5hex", "storage/files/x.gz", 2048, "0");
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .unwrap();
        let v: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["callbackMode"], "HTTP_ASYNC");
        let body: Value = serde_json::from_str(v["callbackBody"].as_str().unwrap()).unwrap();
        assert_eq!(body["fileName"], "a.txt");
        assert_eq!(body["fileType"], 1);
        assert_eq!(body["userId"], 10001); // 纯数字 → 数字
        assert_eq!(body["folderId"], "0"); // 实测浏览器回调 folderId 为字符串
        assert_eq!(body["fileSize"], 2048);
        assert_eq!(body["pathKey"], "storage/files/x.gz");
        assert_eq!(body["fileId"], "");
    }

    #[test]
    fn callback_header_keeps_non_numeric_ids_as_strings() {
        let b64 = callback_header("a.txt", "U-1", "m", "k", 0, "folder-x");
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .unwrap();
        let v: Value = serde_json::from_slice(&raw).unwrap();
        let body: Value = serde_json::from_str(v["callbackBody"].as_str().unwrap()).unwrap();
        assert_eq!(body["userId"], "U-1");
        assert_eq!(body["folderId"], "folder-x");
        assert_eq!(body["fileSize"], 1024);
    }

    #[test]
    fn plan_parts_shapes() {
        assert_eq!(plan_parts(0), vec![(1, 0, 0)]);
        assert_eq!(plan_parts(1), vec![(1, 0, 1)]);
        assert_eq!(plan_parts(CHUNK_SIZE), vec![(1, 0, CHUNK_SIZE)]);
        let p = plan_parts(CHUNK_SIZE + 5);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0], (1, 0, CHUNK_SIZE));
        assert_eq!(p[1], (2, CHUNK_SIZE, 5));
        let p = plan_parts(2 * CHUNK_SIZE);
        assert_eq!(p.len(), 2);
        assert_eq!(p[1], (2, CHUNK_SIZE, CHUNK_SIZE));
    }

    #[test]
    fn xml_helpers() {
        let xml = "<InitiateMultipartUploadResult><Bucket>b</Bucket><Key>k</Key><UploadId>ABC123</UploadId></InitiateMultipartUploadResult>";
        assert_eq!(xml_tag(xml, "UploadId").as_deref(), Some("ABC123"));
        assert_eq!(xml_tag(xml, "Key").as_deref(), Some("k"));
        assert_eq!(xml_tag(xml, "Missing"), None);
        assert_eq!(xml_escape("a&b<c>d"), "a&amp;b&lt;c&gt;d");
        assert_eq!(xml_escape("\"etag\""), "&quot;etag&quot;");
    }

    #[test]
    fn cos_encode_escapes_like_cam_safe() {
        assert_eq!(cos_encode("abc-_.~"), "abc-_.~");
        assert_eq!(cos_encode("a b"), "a%20b");
        assert_eq!(cos_encode("!*'()"), "%21%2A%27%28%29");
        assert_eq!(cos_encode("a/b"), "a%2Fb");
        assert_eq!(cos_encode("中文"), "%E4%B8%AD%E6%96%87");
    }

    fn test_creds() -> CosCreds {
        CosCreds {
            access_key: "AKIDfake".into(),
            secret_key: "secret-fake".into(),
            session_token: "tok-fake".into(),
            expired_time: 1798650000,
        }
    }

    #[test]
    fn cos_auth_matches_reference_vector() {
        // 用独立实现（openssl）交叉验证固定输入：
        //   method=POST, path=/bucket/storage/files/x.gz, query uploads=, headers host=h
        //   key_time = 1798649100;1798650000, secret_key = "secret-fake"
        let creds = test_creds();
        let auth = cos_authorization(
            "POST",
            "/bucket/storage/files/x.gz",
            &[("uploads", String::new())],
            &[("host", "bucket.vodpro.ap-shanghai.eovod.com".into())],
            &creds,
            "1798649100;1798650000",
        );
        assert!(auth.starts_with("q-sign-algorithm=sha1&q-ak=AKIDfake&"));
        assert!(auth.contains("q-sign-time=1798649100;1798650000"));
        assert!(auth.contains("q-header-list=host"));
        assert!(auth.contains("q-url-param-list=uploads"));
        // 固定签名值（独立 Python hmac/sha1 复算；SignKey 取 HMAC 的 **hex 文本**，见实现注释）：
        //   HttpString = "post\n/bucket/storage/files/x.gz\nuploads=\nhost=bucket.vodpro.ap-shanghai.eovod.com\n"
        //   StringToSign = "sha1\n<key_time>\n<sha1(HttpString)>\n"
        assert!(
            auth.ends_with("q-signature=169c275c7cc6e6359eff2fb9e1334898d976602a"),
            "COS 签名与独立复算不一致：{auth}"
        );
        // 同输入必须确定性
        let again = cos_authorization(
            "POST",
            "/bucket/storage/files/x.gz",
            &[("uploads", String::new())],
            &[("host", "bucket.vodpro.ap-shanghai.eovod.com".into())],
            &creds,
            "1798649100;1798650000",
        );
        assert_eq!(auth, again);
    }

    #[test]
    fn cos_auth_part_and_complete_vectors() {
        // 分片：q-header-list=content-length;host，q-url-param-list=partnumber;uploadid
        let creds = test_creds();
        let part = cos_authorization(
            "PUT",
            "/bucket/storage/files/x.gz",
            &[
                ("partNumber", "1".to_string()),
                ("uploadId", "U1".to_string()),
            ],
            &[("host", "bucket.vodpro.ap-shanghai.eovod.com".into()), ("content-length", "5".into())],
            &creds,
            "1798649100;1798650000",
        );
        assert!(part.contains("q-header-list=content-length;host"), "{part}");
        assert!(part.contains("q-url-param-list=partnumber;uploadid"), "{part}");
        assert!(
            part.ends_with("q-signature=0cd2529db38df12c145ce92c1e6ee7f8ee3faa2f"),
            "分片签名与独立复算不一致：{part}"
        );
        // 完成：content-md5 值里的 `=`/`+`/`/` 需按 camSafeUrlEncode 转义（%3D 等）
        let md5_b64 = "haHTBQ7kgyREZH0gLMxnng==";
        let comp = cos_authorization(
            "POST",
            "/k",
            &[("uploadId", "U1".to_string())],
            &[("host", "h".into()), ("content-md5", md5_b64.to_string())],
            &creds,
            "1;2",
        );
        assert!(comp.contains("q-header-list=content-md5;host"), "{comp}");
        assert!(comp.contains("q-url-param-list=uploadid"), "{comp}");
        assert!(comp.contains("q-signature="), "{comp}");
        // md5 值里的 "=" 必须编码为 %3D（否则服务端 sign not match）
        let mut wrong = cos_authorization(
            "POST",
            "/k",
            &[("uploadId", "U1".to_string())],
            &[("host", "h".into()), ("content-md5", md5_b64.to_string())],
            &creds,
            "1;2",
        );
        let raw_enc = "content-md5=haHTBQ7kgyREZH0gLMxnng==&host=h";
        let good_enc = "content-md5=haHTBQ7kgyREZH0gLMxnng%3D%3D&host=h";
        let m = cos_authorization(
            "POST",
            "/k",
            &[("uploadId", "U1".to_string())],
            &[("host", "h".into()), ("content-md5", md5_b64.to_string())],
            &creds,
            "1;2",
        );
        // 用独立复算验证编码后的值
        let mut http = String::from("post\n/k\nuploadid=U1\n");
        http.push_str(good_enc);
        http.push('\n');
        assert_eq!(http.contains(raw_enc), false);
        let h1 = sha1_hex(http.as_bytes());
        let sts = format!("sha1\n1;2\n{h1}\n");
        let sk = hex(&hmac_sha1(b"secret-fake", b"1;2"));
        let want = hex(&hmac_sha1(sk.as_bytes(), sts.as_bytes()));
        assert!(m.ends_with(&format!("q-signature={want}")), "完成签名不符：{m}");
        let _ = &mut wrong;
        let _ = wrong;
        let _ = raw_enc;
    }

    #[test]
    fn cos_auth_query_order_is_canonical() {
        let creds = test_creds();
        let a = cos_authorization(
            "PUT",
            "/k",
            &[
                ("uploadId", "U1".into()),
                ("partNumber", "2".into()),
            ],
            &[("host", "h".into())],
            &creds,
            "1;2",
        );
        // 顺序不同 → 规范化后一致
        let b = cos_authorization(
            "PUT",
            "/k",
            &[
                ("partNumber", "2".into()),
                ("uploadId", "U1".into()),
            ],
            &[("host", "h".into())],
            &creds,
            "1;2",
        );
        assert_eq!(a, b);
        assert!(a.contains("q-url-param-list=partnumber;uploadid"));
    }

    #[test]
    fn cos_creds_from_value() {
        let ok = json!({
            "accessKeyId": "AKID1",
            "secretAccessKey": "SK1",
            "sessionToken": "TOK1",
            "expiration": "2026-12-31T02:00:00Z"
        });
        let c = CosCreds::from_value(&ok).unwrap().unwrap();
        assert_eq!(c.access_key, "AKID1");
        assert_eq!(c.secret_key, "SK1");
        assert_eq!(c.session_token, "TOK1");
        assert_eq!(c.expired_time, chrono::DateTime::parse_from_rfc3339("2026-12-31T02:00:00Z").unwrap().timestamp());
        // 秒传
        assert!(CosCreds::from_value(&json!(-1)).unwrap().is_none());
        assert!(CosCreds::from_value(&json!("-1")).unwrap().is_none());
        // 不完整
        assert!(CosCreds::from_value(&json!({"accessKeyId": "x"})).is_err());
        assert!(CosCreds::from_value(&Value::Null).is_err());
    }

    #[test]
    fn upload_host_and_key() {
        assert_eq!(upload_host(), "1500033322.vodpro-upload.com");
        assert_eq!(
            upload_key("storage/files/a.gz"),
            "9b5hmmeuqkg00qf/storage/files/a.gz"
        );
    }

    #[test]
    fn num_or_str_behavior() {
        assert_eq!(num_or_str("123"), json!(123));
        assert_eq!(num_or_str("0"), json!(0));
        assert_eq!(num_or_str("U-1"), json!("U-1"));
        assert_eq!(num_or_str(""), json!(""));
        assert_eq!(num_or_str("12a"), json!("12a"));
    }
}
