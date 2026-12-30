//! 谷歌云盘上传：Drive REST **可续传上传（resumable upload）**。
//!
//! 流程（真机抓包/官方协议）：
//! 1. `POST {upload_base}/files?uploadType=resumable&supportsAllDrives=true`
//!    body `{name, parents:[目录id], mimeType}`，头 `X-Upload-Content-Type` /
//!    `X-Upload-Content-Length` → 响应 `Location` 即上传会话 URL；
//! 2. 把文件按 `chunk`（默认 8 MiB，必须是 256 KiB 的倍数）逐块
//!    `PUT <session>`，头 `Content-Range: bytes start-end/total`；
//!    中间块返回 `308 Resume Incomplete`（带 `Range` 表示已收字节），
//!    最后一块返回 `200/201` + 文件元数据；
//! 3. 0 字节文件：建立会话后 `PUT` 空 body + `Content-Range: bytes */0`。
//!
//! * 进度：每块后回调 `progress(已上传字节, 总字节)`；返回 false 视为取消，会尽力
//!   `DELETE <session>` 中止并返回 `Error::Canceled`。
//! * 重试：单块网络错误/429/5xx 最多重试 2 次（指数退避），其余错误直接失败。
//! * 同名文件：Drive 原生允许同名并存，本适配器**不覆盖**已有文件（与网页端一致）；
//!   如需覆盖请先删除旧文件，或直接上传后由用户决定。
//! * 断点续传：会话 URL 仅在本次调用内有效（不落盘）；进程重启后重新上传。

use crate::api::{self, build_url, map_error};
use crate::files::{self, FILE_FIELDS};
use crate::GdriveDrive;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::util::norm_path;
use wp_core::{Error, Result};

/// Drive 要求的分片粒度：256 KiB。
pub(crate) const CHUNK_GRANULARITY: u64 = 256 * 1024;
/// 默认分片：8 MiB。
pub(crate) const DEFAULT_CHUNK: u64 = 8 * 1024 * 1024;
/// Drive 允许的最大单块：64 MiB（保守上限；官方文档上限更宽松）。
pub(crate) const MAX_CHUNK: u64 = 64 * 1024 * 1024;
/// 单块发送失败时的最大重试次数（不含首次）。
pub(crate) const MAX_CHUNK_RETRIES: u32 = 2;

/// 按扩展名猜 MIME（Drive 元数据用；猜不出按 `application/octet-stream`）。
pub(crate) fn guess_mime(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "aac" | "m4a" => "audio/aac",
        "ogg" => "audio/ogg",
        "zip" => "application/zip",
        "rar" => "application/vnd.rar",
        "7z" => "application/x-7z-compressed",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "apk" => "application/vnd.android.package-archive",
        "exe" => "application/x-msdownload",
        "msi" => "application/x-msi",
        "dmg" => "application/x-apple-diskimage",
        "iso" => "application/x-iso9660-image",
        "rs" => "text/plain",
        "bin" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

/// 计算实际分片大小：按 256 KiB 对齐、夹在 `[256 KiB, 64 MiB]`；
/// 文件比一块小则单块传完（返回文件大小，0 字节返回 0）。
pub(crate) fn effective_chunk(requested: u64, size: u64) -> u64 {
    if size == 0 {
        return 0;
    }
    let mut c = if requested == 0 {
        DEFAULT_CHUNK
    } else {
        requested
    };
    // 向下取整到 256 KiB 的倍数（至少 256 KiB）；超过上限截断
    c = (c / CHUNK_GRANULARITY).max(1) * CHUNK_GRANULARITY;
    c = c.min(MAX_CHUNK);
    if c > size {
        size
    } else {
        c
    }
}

/// `Content-Range: bytes start-end/total`。
pub(crate) fn content_range(offset: u64, len: u64, total: u64) -> String {
    let end = offset + len.saturating_sub(1);
    format!("bytes {offset}-{end}/{total}")
}

/// 解析 308 响应的 `Range: bytes=0-123` → 下一字节偏移 124。
pub(crate) fn next_offset_from_range(header: &str) -> Option<u64> {
    let h = header.trim();
    let rest = h.strip_prefix("bytes=")?;
    let (_, end) = rest.split_once('-')?;
    let end: u64 = end.trim().parse().ok()?;
    Some(end + 1)
}

/// 本次上传的远端文件名（`rename_to` 优先，否则本地文件名），并校验合法性。
pub(crate) fn upload_name(local: &Path, rename_to: Option<&str>) -> Result<String> {
    let raw = match rename_to {
        Some(n) if !n.trim().is_empty() => n.trim().to_string(),
        _ => local
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
    };
    if raw.trim().is_empty() {
        return Err(Error::other("上传文件名不能为空（本地路径没有文件名且未指定 rename_to）"));
    }
    files::check_name(&raw)
}

/// 上传本地文件到远端目录。
pub(crate) async fn upload(
    drive: &GdriveDrive,
    local: &Path,
    remote_dir: &str,
    opts: &UploadOptions,
    mut progress: ProgressFn,
) -> Result<RemoteEntry> {
    let s = drive.api.require_session()?;
    let dir_path = norm_path(remote_dir);
    let dir = files::resolve(drive, &dir_path).await?;
    if !dir.is_dir {
        return Err(Error::other(format!("谷歌云盘：{dir_path} 不是目录")));
    }
    let dest_id = files::parent_api_id(&dir.id).to_string();
    let dest_path = dir.path.clone();

    let name = upload_name(local, opts.rename_to.as_deref())?;
    let meta = tokio::fs::metadata(local).await.map_err(|e| {
        Error::Io(std::io::Error::new(
            e.kind(),
            format!("读取本地文件失败（{}）：{e}", local.display()),
        ))
    })?;
    if meta.is_dir() {
        return Err(Error::other(format!(
            "{} 是目录，不能作为文件上传",
            local.display()
        )));
    }
    let total = meta.len();
    let mime = guess_mime(&name);

    if !progress(0, total) {
        return Err(Error::Canceled("用户取消上传".into()));
    }

    // ── 1. 初始化可续传会话（Cookie 模式带 key，失效时轮换备用 key）──
    let init_body = json!({
        "name": name,
        "parents": [dest_id],
        "mimeType": mime,
    });
    let init_body_raw = serde_json::to_vec(&init_body)?;
    let mut init_location: Option<String> = None;
    let mut last_key_err: Option<Error> = None;
    for key in drive.api.api_keys(&s) {
        let mut query: Vec<(&str, &str)> = vec![
            ("uploadType", "resumable"),
            ("supportsAllDrives", "true"),
            ("fields", FILE_FIELDS),
        ];
        if !key.is_empty() {
            query.push(("key", key.as_str()));
        }
        let init_url = build_url(drive.api.upload_base(&s), "/files", &query);
        let init_resp = drive
            .http
            .post(&init_url)
            .headers(drive.api.auth_headers(&s, &init_url))
            .header("Content-Type", "application/json; charset=UTF-8")
            .header("X-Upload-Content-Type", mime)
            .header("X-Upload-Content-Length", total.to_string())
            .body(init_body_raw.clone())
            .send()
            .await
            .map_err(|e| Error::network(format!("谷歌云盘上传初始化请求失败：{e}")))?;
        let init_status = init_resp.status().as_u16();
        if (200..300).contains(&init_status) {
            let loc = init_resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            if loc.is_none() {
                return Err(Error::other(
                    "谷歌云盘上传初始化未返回 Location（无法继续分片上传）",
                ));
            }
            init_location = loc;
            break;
        }
        let text = init_resp.text().await.unwrap_or_default();
        if !s.has_bearer() && api::is_key_error(init_status, &text) {
            wp_core::log_warn!(
                "谷歌",
                "上传初始化 API key 不可用（HTTP {init_status}），尝试下一个备用 key"
            );
            last_key_err = Some(map_error(init_status, &text, "上传初始化"));
            continue;
        }
        return Err(map_error(init_status, &text, "上传初始化"));
    }
    let Some(location) = init_location else {
        return Err(last_key_err.unwrap_or_else(|| {
            Error::other("谷歌云盘上传初始化失败：没有可用的 API key")
        }));
    };

    // ── 2a. 0 字节文件 ──
    if total == 0 {
        let resp = drive
            .http
            .put(&location)
            .headers(drive.api.auth_headers(&s, &location))
            .header("Content-Range", "bytes */0")
            .header("Content-Length", "0")
            .header("Content-Type", mime)
            .body(Vec::<u8>::new())
            .send()
            .await
            .map_err(|e| Error::network(format!("谷歌云盘空文件上传失败：{e}")))?;
        let data = drive.api.read_json(resp, "上传空文件").await?;
        let entry = finish_entry(drive, &data, &name, &dest_path)?;
        let _ = progress(0, 0);
        return Ok(entry);
    }

    // ── 2b. 逐块上传 ──
    let mut file = tokio::fs::File::open(local).await.map_err(|e| {
        Error::Io(std::io::Error::new(
            e.kind(),
            format!("打开本地文件失败（{}）：{e}", local.display()),
        ))
    })?;
    let chunk = effective_chunk(opts.chunk_size, total);
    let mut offset: u64 = 0;
    let mut final_data: Option<Value> = None;

    while offset < total {
        let len = (total - offset).min(chunk) as usize;
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf).await.map_err(|e| {
            Error::other(format!(
                "读取本地文件失败（{}，偏移 {offset}，需读 {len} 字节）：{e}",
                local.display()
            ))
        })?;
        let range = content_range(offset, len as u64, total);
        let mut attempt: u32 = 0;
        loop {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(600 * attempt as u64)).await;
            }
            let resp = drive
                .http
                .put(&location)
                .headers(drive.api.auth_headers(&s, &location))
                .header("Content-Range", &range)
                .header("Content-Length", len.to_string())
                .header("Content-Type", mime)
                .body(buf.clone())
                .send()
                .await;
            match resp {
                Ok(r) => {
                    let st = r.status().as_u16();
                    if st == 308 {
                        // 已收到部分数据；Drive 的 Range 是已确认的区间
                        let range_hdr = r
                            .headers()
                            .get("Range")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let next = next_offset_from_range(&range_hdr).unwrap_or(offset + len as u64);
                        if next <= offset {
                            // 没有前进：按失败重试
                            attempt += 1;
                            if attempt > MAX_CHUNK_RETRIES {
                                let _ = drive.http.delete(&location).send().await;
                                return Err(Error::other(format!(
                                    "谷歌云盘上传分片未推进（偏移 {offset}，Range={range_hdr}）"
                                )));
                            }
                            continue;
                        }
                        offset = next;
                        break;
                    } else if (200..300).contains(&st) {
                        let data = drive.api.read_json(r, "上传分片").await?;
                        final_data = Some(data);
                        offset += len as u64;
                        break;
                    } else if st == 429 || (500..=599).contains(&st) {
                        let text = r.text().await.unwrap_or_default();
                        attempt += 1;
                        if attempt > MAX_CHUNK_RETRIES {
                            let _ = drive.http.delete(&location).send().await;
                            return Err(map_error(st, &text, "上传分片"));
                        }
                        continue;
                    } else {
                        let text = r.text().await.unwrap_or_default();
                        let _ = drive.http.delete(&location).send().await;
                        return Err(map_error(st, &text, "上传分片"));
                    }
                }
                Err(e) => {
                    attempt += 1;
                    if attempt > MAX_CHUNK_RETRIES {
                        let _ = drive.http.delete(&location).send().await;
                        return Err(Error::network(format!(
                            "谷歌云盘上传分片网络错误（偏移 {offset}）：{e}"
                        )));
                    }
                    continue;
                }
            }
        }
        if !progress(offset, total) {
            let _ = drive.http.delete(&location).send().await;
            return Err(Error::Canceled("用户取消上传".into()));
        }
        if final_data.is_some() {
            break;
        }
    }

    let data = final_data.ok_or_else(|| {
        Error::other(format!(
            "谷歌云盘上传结束但未收到文件元数据（{name}，{total} 字节）"
        ))
    })?;
    let entry = finish_entry(drive, &data, &name, &dest_path)?;
    Ok(entry)
}

/// 由最终元数据构造条目、清缓存并写入缓存。
fn finish_entry(
    drive: &GdriveDrive,
    data: &Value,
    fallback_name: &str,
    dest_path: &str,
) -> Result<RemoteEntry> {
    let mut e = files::entry_from_item(data, dest_path);
    if e.id.is_empty() {
        return Err(Error::other(format!(
            "谷歌云盘上传未返回文件 id：{}",
            api::snippet(&data.to_string())
        )));
    }
    if e.name.is_empty() {
        e.name = fallback_name.to_string();
        e.path = wp_core::util::join_path(dest_path, fallback_name);
    }
    drive.clear_cache();
    drive.cache_put(&e.path, e.clone());
    drive.cache_put_id_path(&e.id, &e.path);
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guess_mime_common_extensions() {
        assert_eq!(guess_mime("a.txt"), "text/plain");
        assert_eq!(guess_mime("a.PDF"), "application/pdf");
        assert_eq!(guess_mime("a.png"), "image/png");
        assert_eq!(guess_mime("movie.mp4"), "video/mp4");
        assert_eq!(guess_mime("song.mp3"), "audio/mpeg");
        assert_eq!(guess_mime("doc.docx"), "application/vnd.openxmlformats-officedocument.wordprocessingml.document");
        assert_eq!(guess_mime("app.apk"), "application/vnd.android.package-archive");
        assert_eq!(guess_mime("noext"), "application/octet-stream");
        assert_eq!(guess_mime("weird.zzz"), "application/octet-stream");
    }

    #[test]
    fn effective_chunk_rules() {
        // 小文件单块
        assert_eq!(effective_chunk(0, 100), 100);
        // 默认 8 MiB
        assert_eq!(effective_chunk(0, 100 * 1024 * 1024), DEFAULT_CHUNK);
        // 自定义 1 MiB
        assert_eq!(effective_chunk(1024 * 1024, 100 * 1024 * 1024), 1024 * 1024);
        // 对齐到 256 KiB
        assert_eq!(effective_chunk(300 * 1024, 100 * 1024 * 1024), 256 * 1024);
        assert_eq!(effective_chunk(600 * 1024, 100 * 1024 * 1024), 512 * 1024);
        // 上限 64 MiB
        assert_eq!(effective_chunk(1024 * 1024 * 1024, 2 * 1024 * 1024 * 1024), MAX_CHUNK);
        // 0 字节
        assert_eq!(effective_chunk(0, 0), 0);
    }

    #[test]
    fn content_range_middle_and_last() {
        assert_eq!(content_range(0, 1024, 4096), "bytes 0-1023/4096");
        assert_eq!(content_range(1024, 1024, 4096), "bytes 1024-2047/4096");
        assert_eq!(content_range(3072, 1024, 4096), "bytes 3072-4095/4096");
        assert_eq!(content_range(0, 1, 1), "bytes 0-0/1");
    }

    #[test]
    fn parse_resume_range_header() {
        assert_eq!(next_offset_from_range("bytes=0-123"), Some(124));
        assert_eq!(next_offset_from_range("bytes=0-262143"), Some(262144));
        assert_eq!(next_offset_from_range("bytes=0-0"), Some(1));
        assert_eq!(next_offset_from_range(""), None);
        assert_eq!(next_offset_from_range("bytes=0-abc"), None);
        assert_eq!(next_offset_from_range("items=0-1"), None);
    }

    #[test]
    fn upload_name_prefers_rename_to() {
        let p = std::path::Path::new("/tmp/local.txt");
        assert_eq!(upload_name(p, None).unwrap(), "local.txt");
        assert_eq!(upload_name(p, Some("远端.txt")).unwrap(), "远端.txt");
        assert_eq!(upload_name(p, Some("  ")).unwrap(), "local.txt");
        assert!(upload_name(p, Some("a/b")).is_err());
    }

    #[test]
    fn upload_name_rejects_empty_path() {
        let p = std::path::Path::new("/");
        assert!(upload_name(p, None).is_err());
    }

    #[test]
    fn init_url_is_resumable_upload() {
        let u = build_url(
            "https://clients6.google.com/upload/drive/v3",
            "/files",
            &[
                ("uploadType", "resumable"),
                ("supportsAllDrives", "true"),
                ("fields", "id,name"),
            ],
        );
        assert_eq!(
            u,
            "https://clients6.google.com/upload/drive/v3/files?uploadType=resumable&supportsAllDrives=true&fields=id%2Cname"
        );
    }
}
