//! 联通云盘上传与上传记录。
//!
//! 上传流程（对齐网页 `Uploader.js` / `globalUploader` 组件）：
//!
//! 1. `GetZoneInfo {appId:"10000001", clientId}` → 上传域名（实际为
//!    `https://hyupload.pan.wo.cn`，取不到时退回 `https://du.smartont.net:8443`）；
//! 2. `POST {host}/openapi/client/upload2C`，`multipart/form-data`，字段顺序：
//!    `uniqueId`（`时间戳_6位随机`）、`accessToken`、`fileName`、`psToken(undefined)`、
//!    `fileSize`、`totalPart`、`partSize`、`partIndex`（从 1 开始）、`channel(wocloud)`、
//!    `directoryId`、`fileInfo`、`file`；
//!    `fileInfo` = base64(AES-128-CBC/PKCS7(JSON, key=token 前 16 位))，
//!    明文 `{"spaceType":"0","directoryId":"...","batchNo":"32位随机","fileName":"...",
//!    "fileSize":N,"fileType":"4"}`；
//! 3. 分片规则（`chunkSize=8388608`，`forceChunkSize=false`）：
//!    `totalPart = max(floor(size/8MB), 1)`；前面的片固定 8MB，**最后一片是
//!    `size-(totalPart-1)*8MB`**（8MB..16MB，例如 17MB → 8MB + 9MB）；
//!    每片一个 POST，同一 `uniqueId`；前面片返回 `data:{}`，最后一片返回
//!    `data.fid` / `fileVersion` / `wcFileId`；
//! 4. 上传完成后列一次目标目录定位最终文件：**同目录重名上传是覆盖**（同 id/fid，
//!    `fileVersion` 递增），不会自动改名；`CopyFile` 复制才会自动改名 `(1)`。
//!    0 字节文件网页端会直接过滤、直发 upload2C 返回 HTTP 400，适配器提前拒绝。
//!
//! 上传记录：`QueryUploadLog {clientId, pageNo(0 起), pageSize, sortType, orderType}`
//! → `DATA.fileLogs`。

use crate::api::{encode_param, field_str, map_biz_error, value_u64, CLIENT_ID, UPLOAD_CHUNK_SIZE, UPLOAD_HOST_FALLBACK};
use crate::files;
use crate::UnicomDrive;
use serde_json::{json, Value};
use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions, UploadRecord};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

/// 扩展名 → 联通 `fileType`（1 图片 / 2 视频 / 3 音乐 / 4 文档 / 5 其他）。
/// 映射来自网页 localStorage `wo_file_type`。
pub(crate) fn file_type_for_name(name: &str) -> &'static str {
    let ext = name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if name.contains('.') {
        match ext.as_str() {
            "jpg" | "jpeg" | "png" | "bmp" | "tiff" | "tif" | "psd" | "pcd" | "raw" | "tga"
            | "livp" | "heic" | "ico" | "webp" | "gif" => return "1",
            "asf" | "avi" | "dv" | "flv" | "mkv" | "mov" | "mp4" | "rm" | "swf" | "ts"
            | "vob" | "wmv" | "rmvb" | "mpg" | "webm" | "ogv" | "m4v" | "f4v" | "3gp" | "m3u8"
            | "dat" | "m3us" => return "2",
            "ac3" | "flac" | "m4a" | "mp2" | "mp3" | "wav" | "wma" | "ape" | "mpc" | "tta"
            | "ogg" | "amr" | "aac" | "aiff" | "au" | "mka" | "wv" => return "3",
            "txt" | "rtf" | "doc" | "docx" | "ppt" | "pptx" | "xls" | "xlsx" | "md" | "pdf"
            | "hlp" | "csv" | "dot" | "dotx" | "xlt" | "xltx" | "pps" | "ppsx" | "pot"
            | "potx" => return "4",
            _ => {}
        }
    }
    "5"
}

/// 上传分片规划：返回 (start, len) 列表。
///
/// 对齐 Flow.js（`chunkSize=8MB`，`forceChunkSize=false`）：
/// totalPart = max(floor(size/8MB), 1)；前 n-1 片 8MB，最后一片剩余全部（可能 > 8MB）。
pub(crate) fn plan_parts(size: u64, chunk_size: u64) -> Vec<(u64, u64)> {
    let chunk = chunk_size.max(1024);
    let total = (size / chunk).max(1);
    let mut out = Vec::with_capacity(total as usize);
    for i in 0..total {
        let start = i * chunk;
        let end = if i + 1 == total {
            size
        } else {
            (start + chunk).min(size)
        };
        out.push((start, end.saturating_sub(start)));
    }
    out
}

fn random_alnum(n: usize) -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut rng = rand::thread_rng();
    (0..n)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect()
}

fn new_unique_id() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{ms}_{}", random_alnum(6))
}

/// 取上传域名。
async fn upload_host(drive: &UnicomDrive) -> String {
    match drive
        .api
        .call_token(
            "GetZoneInfo",
            json!({ "appId": "10000001", "clientId": CLIENT_ID }),
        )
        .await
    {
        Ok(d) => field_str(&d, &["url"])
            .map(|u| u.trim_end_matches('/').to_string())
            .filter(|u| u.starts_with("http"))
            .unwrap_or_else(|| UPLOAD_HOST_FALLBACK.to_string()),
        Err(_) => UPLOAD_HOST_FALLBACK.to_string(),
    }
}

/// 上传单个文件。
pub(crate) async fn upload(
    drive: &UnicomDrive,
    local: &Path,
    remote_dir: &str,
    opts: &UploadOptions,
    mut progress: ProgressFn,
) -> Result<RemoteEntry> {
    let meta = tokio::fs::metadata(local).await?;
    if meta.is_dir() {
        return Err(Error::other("上传源是本机目录，传输引擎应先展开为逐文件任务"));
    }
    let size = meta.len();
    if size == 0 {
        return Err(Error::other(
            "联通云盘不支持上传 0 字节空文件（网页端会直接过滤，接口返回 HTTP 400）",
        ));
    }
    let local_name = local
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unnamed".to_string());
    let file_name = opts
        .rename_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(local_name);
    if file_name.contains('/') || file_name.contains('\\') {
        return Err(Error::other("上传文件名不能包含路径分隔符"));
    }
    let dir_path = norm_path(remote_dir);
    let dir_id = files::resolve_dir_id(drive, &dir_path).await?;
    let token = drive.api.snapshot().token;
    if token.trim().is_empty() {
        return Err(Error::auth("联通云盘未登录"));
    }
    let key = {
        let b = token.as_bytes();
        let mut k = [0u8; 16];
        let n = b.len().min(16);
        k[..n].copy_from_slice(&b[..n]);
        k
    };

    // 上传前记录目录现有条目，便于上传后按「新出现的条目」定位（复制/改名场景）；
    // 重名覆盖时 id 不变，会走下面的「同名条目」分支。
    let before = files::list(drive, &dir_path).await.unwrap_or_default();
    let before_ids: std::collections::HashSet<String> =
        before.iter().map(|e| e.id.clone()).collect();

    let host = upload_host(drive).await;
    let url = format!("{host}/openapi/client/upload2C");
    let unique_id = new_unique_id();
    let batch_no = wp_core::util::random_hex(32);
    let file_type = file_type_for_name(&file_name);
    let file_info = json!({
        "spaceType": "0",
        "directoryId": dir_id,
        "batchNo": batch_no,
        "fileName": file_name,
        "fileSize": size,
        "fileType": file_type,
    });
    let file_info_enc = encode_param(&key, &file_info)?;

    let parts = plan_parts(size, UPLOAD_CHUNK_SIZE);
    let total_parts = parts.len();
    let device_id = {
        let s = drive.api.snapshot();
        if s.device_id.trim().is_empty() {
            "00000000-0000-4000-8000-000000000000".to_string()
        } else {
            s.device_id
        }
    };

    let mut fid = String::new();
    let mut file = tokio::fs::File::open(local).await?;
    let mut sent: u64 = 0;
    for (idx, (start, len)) in parts.iter().enumerate() {
        let part_index = idx + 1;
        let mut buf = vec![0u8; *len as usize];
        if *len > 0 {
            file.seek(SeekFrom::Start(*start)).await?;
            file.read_exact(&mut buf).await?;
        }
        let part = reqwest::multipart::Part::bytes(buf)
            .file_name(file_name.clone())
            .mime_str("application/octet-stream")
            .map_err(|e| Error::other(format!("构造上传分片失败：{e}")))?;
        let form = reqwest::multipart::Form::new()
            .text("uniqueId", unique_id.clone())
            .text("accessToken", token.clone())
            .text("fileName", file_name.clone())
            .text("psToken", "undefined")
            .text("fileSize", size.to_string())
            .text("totalPart", total_parts.to_string())
            .text("partSize", len.to_string())
            .text("partIndex", part_index.to_string())
            .text("channel", "wocloud")
            .text("directoryId", dir_id.clone())
            .text("fileInfo", file_info_enc.clone())
            .part("file", part);
        let resp = drive
            .api
            .http
            .post(&url)
            .header("accesstoken", token.trim())
            .header("X-YP-Client-Id", CLIENT_ID)
            .header("X-YP-Device-Id", &device_id)
            .header("X-YP-Device-Type", "web")
            .header("X-YP-Device-Model", "chrome")
            .header("origin", "https://pan.wo.cn")
            .header("referer", "https://pan.wo.cn/")
            .header("Accept", "application/json, text/plain, */*")
            .multipart(form)
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(wp_net::net_err)?;
        if !(200..300).contains(&status) {
            return Err(wp_net::http_status_error(status, &text));
        }
        let root: Value = serde_json::from_str(&text)
            .map_err(|e| Error::other(format!("上传响应不是合法 JSON：{e}（{}）", crate::api::snippet(&text))))?;
        let code = root
            .get("code")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        if code != "0000" {
            let msg = field_str(&root, &["msg", "message"]).unwrap_or_default();
            return Err(map_biz_error(&code, &msg));
        }
        if let Some(f) = root
            .get("data")
            .and_then(|d| d.get("fid"))
            .and_then(Value::as_str)
        {
            if !f.trim().is_empty() {
                fid = f.to_string();
            }
        }
        sent += len;
        if !progress(sent.min(size), size) {
            return Err(Error::Canceled("用户取消上传".into()));
        }
    }

    // 上传完成后定位最终条目（等服务端列目录刷新，最多 ~4 秒）。
    // 覆盖场景（同 id）没有「新条目」，等列表刷新后按同名取新鲜条目。
    let target_path = join_path(&dir_path, &file_name);
    let mut fallback_fid_entry: Option<RemoteEntry> = None;
    for attempt in 0..10 {
        let children = files::list(drive, &dir_path).await.unwrap_or_default();
        let mut new_entries: Vec<&RemoteEntry> = children
            .iter()
            .filter(|e| !before_ids.contains(&e.id))
            .collect();
        new_entries.sort_by_key(|e| e.name != file_name);
        if let Some(e) = new_entries.first() {
            return Ok((*e).clone());
        }
        if let Some(e) = children.iter().find(|e| e.name == file_name) {
            if attempt >= 3 {
                return Ok(e.clone());
            }
        }
        // 兜底：按 fid 在原始返回里构造条目（列表刷新慢时）。
        if !fid.is_empty() && fallback_fid_entry.is_none() {
            fallback_fid_entry = Some(RemoteEntry {
                id: String::new(),
                name: file_name.clone(),
                path: target_path.clone(),
                is_dir: false,
                size,
                modified: Some(wp_core::util::now_ts()),
                created: Some(wp_core::util::now_ts()),
                thumbnail: None,
                raw: Some(json!({ "fid": fid, "name": file_name, "size": size })),
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
    if let Some(e) = fallback_fid_entry {
        return Err(Error::other(format!(
            "上传成功（fid={}），但目标目录暂未刷新出条目，请稍后刷新目录",
            e.raw
                .as_ref()
                .and_then(|v| v.get("fid"))
                .and_then(Value::as_str)
                .unwrap_or("")
        )));
    }
    Err(Error::other(format!(
        "上传已发送但未能确认结果：{target_path}（请刷新目录查看）"
    )))
}

/// 上传记录（最近 limit 条）。
pub(crate) async fn upload_records(drive: &UnicomDrive, limit: usize) -> Result<Vec<UploadRecord>> {
    let limit = limit.max(1).min(500);
    let page_size: u64 = 20;
    let mut out = Vec::new();
    let mut page = 0u64;
    while out.len() < limit {
        let data = drive
            .api
            .call_token(
                "QueryUploadLog",
                json!({
                    "clientId": CLIENT_ID,
                    "pageNo": page,
                    "pageSize": page_size,
                    "sortType": 2,
                    "orderType": 2,
                }),
            )
            .await?;
        let logs = data
            .get("fileLogs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let n = logs.len();
        for it in &logs {
            let id = field_str(it, &["id", "fid"]).unwrap_or_default();
            let name = field_str(it, &["fileName", "name"]).unwrap_or_default();
            let size = value_u64(it, &["fileSize", "size"]).unwrap_or(0);
            let time = crate::files::parse_time(
                &field_str(it, &["createTime", "time"]).unwrap_or_default(),
            );
            out.push(UploadRecord {
                id,
                name,
                path: String::new(),
                size,
                time,
                action: "上传".to_string(),
                parent: String::new(),
            });
            if out.len() >= limit {
                break;
            }
        }
        if n < page_size as usize {
            break;
        }
        page += 1;
        if page > 100 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_small_and_exact() {
        assert_eq!(plan_parts(0, 8 * 1024 * 1024), vec![(0, 0)]);
        assert_eq!(plan_parts(37, 8 * 1024 * 1024), vec![(0, 37)]);
        let mb = 1024 * 1024;
        assert_eq!(
            plan_parts(9 * mb, 8 * mb),
            vec![(0, 9 * mb)],
            "9MB 只有一片且大小为 9MB"
        );
        assert_eq!(
            plan_parts(17 * mb, 8 * mb),
            vec![(0, 8 * mb), (8 * mb, 9 * mb)],
            "17MB → 8MB + 9MB"
        );
        assert_eq!(
            plan_parts(16 * mb, 8 * mb),
            vec![(0, 8 * mb), (8 * mb, 8 * mb)]
        );
        assert_eq!(
            plan_parts(25 * mb, 8 * mb),
            vec![(0, 8 * mb), (8 * mb, 8 * mb), (16 * mb, 9 * mb)]
        );
    }

    #[test]
    fn maps_file_types() {
        assert_eq!(file_type_for_name("a.PNG"), "1");
        assert_eq!(file_type_for_name("a.mp4"), "2");
        assert_eq!(file_type_for_name("a.mp3"), "3");
        assert_eq!(file_type_for_name("a.txt"), "4");
        assert_eq!(file_type_for_name("a.pdf"), "4");
        assert_eq!(file_type_for_name("a.zip"), "5");
        assert_eq!(file_type_for_name("a.bin"), "5");
        assert_eq!(file_type_for_name("noext"), "5");
    }

    #[test]
    fn unique_id_shape() {
        let u = new_unique_id();
        let (ms, rand) = u.split_once('_').unwrap();
        assert_eq!(rand.len(), 6);
        assert!(ms.chars().all(|c| c.is_ascii_digit()));
        assert!(rand.chars().all(|c| c.is_ascii_alphanumeric()));
    }
}
