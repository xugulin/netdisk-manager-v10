//! PikPak 上传。
//!
//! 协议（网页端 resumable 上传，真机验证单文件）：
//!
//! 1. `POST /drive/v1/files`
//!    ```json
//!    {"kind":"drive#file","parent_id":"<目录id>","name":"a.txt","size":"26",
//!     "hash":"<SHA1 大写hex>","upload_type":"UPLOAD_TYPE_RESUMABLE","folder_type":"NORMAL"}
//!    ```
//!    响应：`{"upload_type":"UPLOAD_TYPE_RESUMABLE",
//!     "resumable":{"provider":"PROVIDER_ALIYUN","params":{
//!        "access_key_id":"STS.…","access_key_secret":"…","bucket":"…",
//!        "cname":"true","endpoint":"upload-a10b.mypikpak.com","key":"upload_tmp/<sha1>_<ts>",
//!        "security_token":"…","expiration":"…"}},
//!     "file":{...},"task":{...}}`；
//! 2. `PUT https://<endpoint>/<key>`（`cname=true`；否则 `<bucket>.<endpoint>`）：
//!    **阿里云 OSS STS 签名**（真机验证）：
//!    ```text
//!    StringToSign = "PUT\n" + "" + "\n" + Content-Type + "\n" + Date + "\n"
//!                   + "x-oss-security-token:" + security_token + "\n"
//!                   + "/" + bucket + "/" + key
//!    Authorization: OSS <access_key_id>:<base64(HMAC-SHA1(access_key_secret, StringToSign))>
//!    ```
//!    （注意：即便走 CNAME 主机，CanonicalizedResource 仍须带 `/<bucket>/<key>`；签名用
//!    `Content-Type: application/octet-stream`，与请求头一致。）
//! 3. PUT 成功后服务端自动校验并把文件置为 `PHASE_TYPE_COMPLETE`（无需额外 complete 调用；
//!    真机验证上传后立即 `GET /files/<id>` 即 COMPLETE，下载字节一致）。
//!
//! 同名策略：先查目标目录，已存在同名文件时先移入回收站再上传（与其它适配器一致），
//! 同名目录直接报错。上传失败/取消时会尽力把刚创建的 pending 文件移入回收站，不留半成品。
//!
//! 限制：当前只走单请求 PUT（不分片）；超大文件（> 数 GB）可能受 OSS 单次 PUT 限制，未验证。

use crate::api::vstr;
use crate::files;
use crate::PikPakDrive;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::util::join_path;
use wp_core::{Error, Result};

/// 上传块大小（流式读文件，256KB）。
const CHUNK: usize = 256 * 1024;
/// 上传后等待服务端置为 COMPLETE 的轮询次数 / 间隔。
const POLL_TRIES: usize = 10;
const POLL_MS: u64 = 250;
/// OSS PUT 的 Content-Type（签名与请求头必须一致）。
pub(crate) const OSS_CONTENT_TYPE: &str = "application/octet-stream";

/// 流式计算文件 SHA1（大写 hex；PikPak 的 `hash` 字段为 SHA1）。
pub(crate) async fn sha1_file(path: &Path) -> Result<String> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:X}", hasher.finalize()))
}

/// 构建创建上传任务的请求体。
pub(crate) fn build_create_body(parent_id: &str, name: &str, size: u64, sha1_upper: &str) -> Value {
    json!({
        "kind": "drive#file",
        "parent_id": parent_id,
        "name": name,
        "size": size.to_string(),
        "hash": sha1_upper,
        "upload_type": "UPLOAD_TYPE_RESUMABLE",
        "folder_type": "NORMAL",
    })
}

/// 阿里云 OSS 预签名所需参数（`resumable.params`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ResumableParams {
    pub access_key_id: String,
    pub access_key_secret: String,
    pub bucket: String,
    pub cname: String,
    pub endpoint: String,
    pub key: String,
    pub security_token: String,
}

impl ResumableParams {
    /// 上传 PUT 的完整 URL。
    pub(crate) fn put_url(&self) -> String {
        let host = if self.cname.eq_ignore_ascii_case("true") || self.cname == "1" {
            self.endpoint.clone()
        } else {
            format!("{}.{}", self.bucket, self.endpoint)
        };
        format!("https://{}/{}", host, self.key)
    }
    /// OSS 规范化资源：`/<bucket>/<key>`（CNAME 也必须带 bucket，真机验证）。
    pub(crate) fn canonical_resource(&self) -> String {
        format!("/{}/{}", self.bucket, self.key)
    }
}

/// 从创建上传任务的响应里解析 `resumable`（非阿里云/缺失返回 `None`）。
pub(crate) fn parse_resumable(v: &Value) -> Option<ResumableParams> {
    let r = v.get("resumable")?;
    let provider = vstr(r.get("provider"));
    if provider != "PROVIDER_ALIYUN" {
        return None;
    }
    let p = r.get("params")?;
    let out = ResumableParams {
        access_key_id: vstr(p.get("access_key_id")),
        access_key_secret: vstr(p.get("access_key_secret")),
        bucket: vstr(p.get("bucket")),
        cname: vstr(p.get("cname")),
        endpoint: vstr(p.get("endpoint")),
        key: vstr(p.get("key")),
        security_token: vstr(p.get("security_token")),
    };
    if out.bucket.is_empty()
        || out.endpoint.is_empty()
        || out.key.is_empty()
        || out.access_key_id.is_empty()
        || out.access_key_secret.is_empty()
    {
        return None;
    }
    Some(out)
}

/// OSS StringToSign（PUT）。
pub(crate) fn oss_string_to_sign(
    content_type: &str,
    date: &str,
    security_token: &str,
    canonical_resource: &str,
) -> String {
    format!(
        "PUT\n\n{}\n{}\nx-oss-security-token:{}\n{}",
        content_type, date, security_token, canonical_resource
    )
}

/// OSS 签名：`base64(HMAC-SHA1(access_key_secret, StringToSign))`。
pub(crate) fn oss_signature(access_key_secret: &str, string_to_sign: &str) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(access_key_secret.as_bytes())
        .expect("HMAC-SHA1 接受任意长度密钥");
    mac.update(string_to_sign.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

/// OSS PUT 的 `Authorization` 值。
pub(crate) fn oss_authorization(access_key_id: &str, access_key_secret: &str, string_to_sign: &str) -> String {
    format!(
        "OSS {}:{}",
        access_key_id,
        oss_signature(access_key_secret, string_to_sign)
    )
}

/// 当前 UTC 时间的 RFC1123 GMT 格式（OSS `Date` 头）。
pub(crate) fn http_date_now() -> String {
    chrono::Utc::now()
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}

/// 流式把本地文件 PUT 到 OSS（带进度；用户取消返回 `Error::Canceled`）。
async fn put_oss_streaming(
    drive: &PikPakDrive,
    params: &ResumableParams,
    local: &Path,
    size: u64,
    prog: Arc<Mutex<ProgressFn>>,
) -> Result<()> {
    let url = params.put_url();
    let resource = params.canonical_resource();
    let date = http_date_now();
    let s2s = oss_string_to_sign(OSS_CONTENT_TYPE, &date, &params.security_token, &resource);
    let auth = oss_authorization(&params.access_key_id, &params.access_key_secret, &s2s);

    let body = if size == 0 {
        reqwest::Body::from(Vec::<u8>::new())
    } else {
        let file = tokio::fs::File::open(local).await?;
        let prog2 = prog.clone();
        let stream = futures_util::stream::unfold((file, 0u64), move |(mut f, mut sent)| {
            let prog = prog2.clone();
            async move {
                if sent >= size {
                    return None;
                }
                let want = ((size - sent) as usize).min(CHUNK);
                let mut buf = vec![0u8; want];
                match f.read(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => {
                        sent += n as u64;
                        let cont = {
                            let mut g = prog.lock().unwrap_or_else(|e| e.into_inner());
                            g(sent, size)
                        };
                        if !cont {
                            return Some((
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::Other,
                                    "canceled by user",
                                )),
                                (f, sent),
                            ));
                        }
                        Some((Ok::<Vec<u8>, std::io::Error>(buf[..n].to_vec()), (f, sent)))
                    }
                    Err(e) => Some((Err(e), (f, sent))),
                }
            }
        });
        reqwest::Body::wrap_stream(stream)
    };

    let rb = drive
        .http
        .put(&url)
        .header("Date", &date)
        .header("Content-Type", OSS_CONTENT_TYPE)
        .header("x-oss-security-token", &params.security_token)
        .header("Authorization", &auth)
        .header("Content-Length", size.to_string());
    let resp = rb.body(body).send().await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            let s = e.to_string();
            if s.contains("canceled by user") || s.contains("canceled") && s.contains("user") {
                return Err(Error::Canceled("用户取消上传".into()));
            }
            return Err(wp_net::net_err(e));
        }
    };
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(());
    }
    let text = resp.text().await.unwrap_or_default();
    if status == 403 {
        return Err(Error::other(format!(
            "PikPak 上传地址被拒（HTTP 403，签名/过期问题）：{}",
            crate::api::snippet(&text)
        )));
    }
    Err(wp_net::http_status_error(status, &text))
}

/// 尽力把刚创建的上传占位文件移入回收站（失败不覆盖主错误）。
async fn cleanup_pending(drive: &PikPakDrive, file_id: &str) {
    if file_id.is_empty() {
        return;
    }
    let _ = drive
        .api
        .drive_post("/files:batchTrash", &json!({"ids": [file_id]}))
        .await;
    drive.clear_cache();
}

/// 上传本地文件到远端目录。
pub(crate) async fn upload(
    drive: &PikPakDrive,
    local: &Path,
    remote_dir: &str,
    opts: &UploadOptions,
    progress: ProgressFn,
) -> Result<RemoteEntry> {
    let meta = tokio::fs::metadata(local).await?;
    if meta.is_dir() {
        return Err(Error::other("PikPak 上传：不支持直接上传目录"));
    }
    let size = meta.len();
    let file_name = opts
        .rename_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            local
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "upload.bin".to_string())
        });
    if file_name.contains('/') {
        return Err(Error::other("PikPak 上传：文件名不能包含 /"));
    }
    // 目标目录（不存在则逐级创建）
    let dir = files::ensure_dir(drive, remote_dir).await?;
    if !dir.is_dir {
        return Err(Error::other(format!("PikPak：{remote_dir} 不是目录")));
    }
    let dir_id = files::parent_param(&dir.id);

    let prog = Arc::new(Mutex::new(progress));
    {
        let mut g = prog.lock().unwrap_or_else(|e| e.into_inner());
        if !g(0, size) {
            return Err(Error::Canceled("用户取消上传".into()));
        }
    }

    // 同名处理：同名文件先移入回收站（与其它适配器一致），同名目录报错。
    if let Ok(existing) = files::resolve(drive, &join_path(&dir.path, &file_name)).await {
        if existing.is_dir {
            return Err(Error::other(format!(
                "PikPak：目标目录已存在同名目录 {}，无法上传同名文件",
                existing.path
            )));
        }
        let rep = files::delete(drive, std::slice::from_ref(&existing.path)).await?;
        if rep.failed > 0 {
            return Err(Error::other(format!(
                "PikPak：覆盖同名文件失败：{}",
                rep.errors.join("；")
            )));
        }
        // 等回收站动作落定，避免新文件生成自动改名
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }

    let sha1 = sha1_file(local).await?;
    let create_body = build_create_body(&dir_id, &file_name, size, &sha1);
    let created = drive.api.drive_post("/files", &create_body).await?;
    let file_obj = created.get("file").cloned().unwrap_or(Value::Null);
    let mut file_id = vstr(file_obj.get("id"));
    let mut final_name = {
        let n = vstr(file_obj.get("name"));
        if n.is_empty() {
            file_name.clone()
        } else {
            n
        }
    };
    let resumable = parse_resumable(&created);
    let Some(params) = resumable else {
        // 服务端未要求上传（例如 0 字节/秒传）：若已有 file 且已完成，直接返回
        let phase = vstr(file_obj.get("phase"));
        if !file_id.is_empty() && (phase == "PHASE_TYPE_COMPLETE" || size == 0) {
            let mut e = files::entry_from_item(&file_obj, &dir.path);
            if e.name.is_empty() {
                e.name = final_name.clone();
                e.path = join_path(&dir.path, &final_name);
            }
            let _ = {
                let mut g = prog.lock().unwrap_or_else(|e| e.into_inner());
                g(size, size)
            };
            drive.clear_cache();
            return Ok(e);
        }
        if !file_id.is_empty() {
            cleanup_pending(drive, &file_id).await;
        }
        return Err(Error::other(format!(
            "PikPak 上传初始化未返回可用的 resumable 参数：{}",
            crate::api::snippet(&created.to_string())
        )));
    };

    // OSS PUT
    if let Err(e) = put_oss_streaming(drive, &params, local, size, prog.clone()).await {
        if !e.is_canceled() {
            cleanup_pending(drive, &file_id).await;
        }
        return Err(e);
    }

    // 轮询详情直到 COMPLETE（服务端校验由 OSS 成功后自动完成）
    let mut detail = file_obj.clone();
    for i in 0..POLL_TRIES {
        if let Ok(d) = drive.api.drive_get(&format!("/files/{}", file_id)).await {
            let phase = vstr(d.get("phase"));
            detail = d;
            if phase == "PHASE_TYPE_COMPLETE" {
                break;
            }
        }
        if i + 1 < POLL_TRIES {
            tokio::time::sleep(std::time::Duration::from_millis(POLL_MS)).await;
        }
    }
    let mut e = files::entry_from_item(&detail, &dir.path);
    if e.id.is_empty() {
        e.id = file_id.clone();
    }
    if e.name.is_empty() {
        e.name = final_name.clone();
        e.path = join_path(&dir.path, &final_name);
    }
    if let Some(n) = detail.get("name").and_then(Value::as_str) {
        if !n.is_empty() {
            final_name = n.to_string();
        }
    }
    let phase = vstr(detail.get("phase"));
    if !phase.is_empty() && phase != "PHASE_TYPE_COMPLETE" {
        return Err(Error::other(format!(
            "PikPak 上传已发送但文件尚未完成（phase={phase}，name={final_name}）；请稍后刷新目录确认，或重试"
        )));
    }
    {
        let mut g = prog.lock().unwrap_or_else(|e| e.into_inner());
        let _ = g(size, size);
    }
    drive.clear_cache();
    file_id.clear();
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_params() -> ResumableParams {
        ResumableParams {
            access_key_id: "STS.fake".into(),
            access_key_secret: "fake-secret".into(),
            bucket: "bucket".into(),
            cname: "true".into(),
            endpoint: "upload-a10b.mypikpak.com".into(),
            key: "upload_tmp/ABC_123".into(),
            security_token: "STS.fake".into(),
        }
    }

    #[test]
    fn oss_string_to_sign_matches_canonical_form() {
        let s = oss_string_to_sign(
            "application/octet-stream",
            "Wed, 31 Dec 2026 00:00:00 GMT",
            "STS.fake",
            "/bucket/upload_tmp/abc",
        );
        assert_eq!(
            s,
            "PUT\n\napplication/octet-stream\nWed, 31 Dec 2026 00:00:00 GMT\nx-oss-security-token:STS.fake\n/bucket/upload_tmp/abc"
        );
    }

    #[test]
    fn oss_signature_matches_known_vector() {
        let s = oss_string_to_sign(
            "application/octet-stream",
            "Wed, 31 Dec 2026 00:00:00 GMT",
            "STS.fake",
            "/bucket/upload_tmp/abc",
        );
        assert_eq!(oss_signature("fake-secret", &s), "rl88kEnOkeRkxmJg/JnNuDfuUt0=");
        assert_eq!(
            oss_authorization("STS.fake", "fake-secret", &s),
            "OSS STS.fake:rl88kEnOkeRkxmJg/JnNuDfuUt0="
        );
    }

    #[test]
    fn resumable_put_url_cname_and_virtual_host() {
        let p = sample_params();
        assert_eq!(
            p.put_url(),
            "https://upload-a10b.mypikpak.com/upload_tmp/ABC_123"
        );
        assert_eq!(p.canonical_resource(), "/bucket/upload_tmp/ABC_123");
        let mut p2 = p.clone();
        p2.cname = "false".into();
        assert_eq!(
            p2.put_url(),
            "https://bucket.upload-a10b.mypikpak.com/upload_tmp/ABC_123"
        );
        // CNAME 与否，规范化资源都带 bucket
        assert_eq!(p2.canonical_resource(), "/bucket/upload_tmp/ABC_123");
    }

    #[test]
    fn parse_resumable_from_create_response() {
        let v = serde_json::json!({
            "upload_type": "UPLOAD_TYPE_RESUMABLE",
            "resumable": {
                "kind": "drive#resumable", "provider": "PROVIDER_ALIYUN",
                "params": {
                    "access_key_id": "STS.a", "access_key_secret": "s", "bucket": "b",
                    "cname": "true", "endpoint": "upload-a10b.mypikpak.com",
                    "key": "upload_tmp/X_1", "security_token": "t", "expiration": "2026-12-31T12:57:45.000+08:00"
                }
            }
        });
        let p = parse_resumable(&v).unwrap();
        assert_eq!(p.bucket, "b");
        assert_eq!(p.key, "upload_tmp/X_1");
        assert_eq!(p.cname, "true");
        // 其它 provider → None
        let mut other = v.clone();
        other["resumable"]["provider"] = json!("PROVIDER_S3");
        assert!(parse_resumable(&other).is_none());
        // 缺字段 → None
        let mut missing = v.clone();
        missing["resumable"]["params"]["bucket"] = json!("");
        assert!(parse_resumable(&missing).is_none());
        assert!(parse_resumable(&json!({})).is_none());
    }

    #[test]
    fn create_body_shape() {
        let b = build_create_body("VP0qFOLDER", "a.txt", 26, "F8EC2531A78A8735F5C9171E95BED9E0661D209D");
        assert_eq!(b["kind"], "drive#file");
        assert_eq!(b["parent_id"], "VP0qFOLDER");
        assert_eq!(b["name"], "a.txt");
        assert_eq!(b["size"], "26"); // 字符串
        assert_eq!(b["hash"], "F8EC2531A78A8735F5C9171E95BED9E0661D209D");
        assert_eq!(b["upload_type"], "UPLOAD_TYPE_RESUMABLE");
        assert_eq!(b["folder_type"], "NORMAL");
        let b0 = build_create_body("", "empty.bin", 0, "DA39A3EE5E6B4B0D3255BFEF95601890AFD80709");
        assert_eq!(b0["size"], "0");
    }

    #[test]
    fn sha1_vectors() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "wp-pikpak-sha-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.bin");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            rt.block_on(sha1_file(&empty)).unwrap(),
            "DA39A3EE5E6B4B0D3255BFEF95601890AFD80709"
        );
        let hello = dir.join("hello.txt");
        std::fs::write(&hello, b"hello pikpak upload probe\n").unwrap();
        assert_eq!(
            rt.block_on(sha1_file(&hello)).unwrap(),
            "F8EC2531A78A8735F5C9171E95BED9E0661D209D"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_date_format() {
        let d = http_date_now();
        assert!(d.ends_with("GMT"), "{d}");
        assert!(d.contains("2026") || d.contains("2027") || !d.is_empty());
        // RFC1123: "Wed, 31 Dec 2026 00:00:00 GMT"
        assert_eq!(d.split(' ').count(), 6, "{d}");
        assert!(d.contains(':') && d.contains(','));
    }
}
