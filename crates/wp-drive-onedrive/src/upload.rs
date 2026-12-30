//! OneDrive 上传（Graph）。
//!
//! * **≤ 4 MiB**：简单上传 `PUT /me/drive/root:/{path}:/content`（`Content-Type: application/octet-stream`）；
//! * **> 4 MiB**：`POST /me/drive/root:/{path}:/createUploadSession`
//!   `{"item":{"@microsoft.graph.conflictBehavior":"replace","name":…}}` → `uploadUrl`，
//!   再按 10 MiB 分块 `PUT uploadUrl`，头 `Content-Range: bytes {start}-{end}/{total}`；
//!   非末块返回 `202`（`nextExpectedRanges`），末块返回 `201`/`200` + item JSON。
//! * 分块大小必须是 320 KiB 的整数倍（Graph 约束；10 MiB = 32 × 320 KiB）；上限 60 MiB。
//! * 0 字节文件走简单上传（实测 `PUT` 空体 → `201`）。
//! * 上传完成校验返回条目的 `size` 与本地一致；进度回调返回 `false` 时取消并尽量 `DELETE uploadUrl`。
//!
//! 实测（2026-12）：5 MiB 文件单块上传 → `201`；0 字节 → `201`；均带 `size`。

use crate::api::{self, GRAPH_BASE};
use crate::files;
use crate::session::TokenKind;
use crate::OnedriveDrive;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

/// 简单上传上限（Graph 文档：4 MiB）。
pub const SIMPLE_UPLOAD_MAX: u64 = 4 * 1024 * 1024;
/// 默认分块大小（10 MiB = 32 × 320 KiB）。
pub const UPLOAD_CHUNK: u64 = 10 * 1024 * 1024;
/// Graph 分块粒度（320 KiB）。
pub const CHUNK_GRANULARITY: u64 = 320 * 1024;
/// 单块上限（60 MiB）。
pub const UPLOAD_CHUNK_MAX: u64 = 60 * 1024 * 1024;

/// 规范化分块大小：向上取 320 KiB 整数倍并夹在 [320 KiB, 60 MiB]；0/非法用默认 10 MiB。
pub fn normalize_chunk_size(hint: u64) -> u64 {
    if hint == 0 {
        return UPLOAD_CHUNK;
    }
    // 先夹上限再对齐，避免大值 div_ceil/multiply 溢出
    let capped = hint.min(UPLOAD_CHUNK_MAX);
    let mut aligned = (capped / CHUNK_GRANULARITY) * CHUNK_GRANULARITY;
    if aligned < capped {
        aligned += CHUNK_GRANULARITY;
    }
    if aligned < CHUNK_GRANULARITY {
        aligned = CHUNK_GRANULARITY;
    }
    aligned.min(UPLOAD_CHUNK_MAX)
}

/// 规划分块区间 `(start, end_inclusive)`（纯函数，可单测）。
pub fn chunk_plan(total: u64, chunk: u64) -> Vec<(u64, u64)> {
    let chunk = chunk.max(1);
    let mut out = Vec::new();
    let mut start = 0u64;
    while start < total {
        let end = (start + chunk - 1).min(total - 1);
        out.push((start, end));
        start = end + 1;
    }
    out
}

/// `Content-Range` 头值：`bytes {start}-{end}/{total}`。
pub fn content_range(start: u64, end: u64, total: u64) -> String {
    format!("bytes {start}-{end}/{total}")
}

/// 校验并归一化上传文件名（不含路径分隔符）。
pub fn normalize_upload_name(opts: &UploadOptions, local: &Path) -> Result<String> {
    let raw = opts
        .rename_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            local
                .file_name()
                .map(|n| n.to_string_lossy().trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| Error::other("OneDrive：无法确定上传文件名（请设置 rename_to）"))?;
    if raw.contains('/') || raw.contains('\\') {
        return Err(Error::other("OneDrive：上传文件名不能包含路径分隔符"));
    }
    if raw == "." || raw == ".." {
        return Err(Error::other("OneDrive：非法上传文件名"));
    }
    Ok(raw)
}

fn parse_uploaded(v: &Value, parent: &str, local_size: u64) -> Result<RemoteEntry> {
    let mut e = files::parse_item(v, parent)
        .ok_or_else(|| Error::other("OneDrive：上传响应解析失败"))?;
    if let Some(sz) = v.get("size").and_then(Value::as_u64) {
        if sz != local_size {
            return Err(Error::other(format!(
                "OneDrive：上传完成但大小不一致（本地 {local_size}，云端 {sz}）"
            )));
        }
    }
    if e.name.is_empty() {
        e.name = wp_core::util::base_name(&e.path);
    }
    Ok(e)
}

/// 简单上传（≤ 4 MiB）：`PUT /me/drive/root:/{path}:/content`。
async fn put_simple(
    drive: &OnedriveDrive,
    encoded_path: &str,
    bytes: Vec<u8>,
) -> Result<Value> {
    let url = format!("{GRAPH_BASE}/me/drive/root:/{encoded_path}:/content");
    let mut refreshed = false;
    loop {
        let token = drive.api.token(TokenKind::Graph).await?;
        let resp = drive
            .api
            .http
            .put(&url)
            .bearer_auth(&token)
            .header("Content-Type", "application/octet-stream")
            .header("Accept", "application/json")
            // 0 字节文件必须显式带 Content-Length: 0，否则服务端 411 Length Required（实测）
            .header("Content-Length", bytes.len().to_string())
            .body(bytes.clone())
            .send()
            .await
            .map_err(wp_net::client::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status == 401 && !refreshed {
            refreshed = true;
            drive.api.refresh(Some(TokenKind::Graph)).await?;
            continue;
        }
        if status >= 400 {
            return Err(api::map_error(status, &text));
        }
        return wp_net::client::parse_json_text(&text);
    }
}

/// 创建上传会话并返回 `uploadUrl`。
async fn create_session(
    drive: &OnedriveDrive,
    encoded_path: &str,
    name: &str,
) -> Result<String> {
    let url = format!("{GRAPH_BASE}/me/drive/root:/{encoded_path}:/createUploadSession");
    let body = json!({
        "item": {
            "@microsoft.graph.conflictBehavior": "replace",
            "name": name,
        }
    });
    let v = drive.api.graph("POST", &url, Some(&body)).await?;
    let up = v
        .get("uploadUrl")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if up.is_empty() {
        return Err(Error::other("OneDrive：createUploadSession 未返回 uploadUrl"));
    }
    Ok(up)
}

/// 取消上传会话（尽力而为）。
async fn cancel_session(drive: &OnedriveDrive, upload_url: &str) {
    let _ = drive.api.http.delete(upload_url).send().await;
}

/// 分块上传（> 4 MiB）。
async fn upload_session(
    drive: &OnedriveDrive,
    local: &Path,
    encoded_path: &str,
    name: &str,
    total: u64,
    chunk: u64,
    progress: &mut ProgressFn,
) -> Result<Value> {
    let upload_url = create_session(drive, encoded_path, name).await?;
    let mut file = std::fs::File::open(local)?;
    let plan = chunk_plan(total, chunk);
    let mut last_item: Value = Value::Null;
    for (start, end) in plan {
        let len = (end - start + 1) as usize;
        let mut buf = vec![0u8; len];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf)
            .map_err(|e| Error::other(format!("读取本地文件失败（offset {start}）：{e}")))?;
        let resp = drive
            .api
            .http
            .put(&upload_url)
            .header("Content-Range", content_range(start, end, total))
            .header("Content-Type", "application/octet-stream")
            .header("Accept", "application/json")
            .body(buf)
            .send()
            .await
            .map_err(wp_net::client::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status >= 400 {
            return Err(api::map_error(status, &text));
        }
        let done = end + 1;
        let mut cancelled = false;
        if !progress(done, total) {
            cancelled = true;
        }
        if cancelled {
            cancel_session(drive, &upload_url).await;
            return Err(Error::Canceled("OneDrive 上传已取消".into()));
        }
        if status == 200 || status == 201 {
            last_item = wp_net::client::parse_json_text(&text).unwrap_or(Value::Null);
            // 末块（或服务端提前完成）
            break;
        }
        // 202：继续下一块（nextExpectedRanges 可校验，这里按本地计划继续）
    }
    if last_item.is_null() {
        return Err(Error::other("OneDrive：分块上传结束但未收到条目响应"));
    }
    Ok(last_item)
}

/// 上传本地文件到远端目录。
pub(crate) async fn upload(
    drive: &OnedriveDrive,
    local: &Path,
    remote_dir: &str,
    opts: &UploadOptions,
    mut progress: ProgressFn,
) -> Result<RemoteEntry> {
    let name = normalize_upload_name(opts, local)?;
    let meta = std::fs::metadata(local)
        .map_err(|e| Error::other(format!("读取本地文件信息失败：{e}")))?;
    if meta.is_dir() {
        return Err(Error::other("OneDrive：不支持上传目录（请逐文件上传）"));
    }
    let total = meta.len();
    let dir = norm_path(remote_dir);
    files::ensure_dir(drive, &dir).await?;
    let remote_path = join_path(&dir, &name);
    let encoded = api::encode_path(&remote_path);

    let item = if total <= SIMPLE_UPLOAD_MAX {
        let bytes = std::fs::read(local)
            .map_err(|e| Error::other(format!("读取本地文件失败：{e}")))?;
        if bytes.len() as u64 != total {
            return Err(Error::other("OneDrive：读取本地文件大小发生变化，请重试"));
        }
        let v = put_simple(drive, &encoded, bytes).await?;
        let _ = progress(total, total);
        v
    } else {
        let chunk = normalize_chunk_size(opts.chunk_size);
        upload_session(drive, local, &encoded, &name, total, chunk, &mut progress).await?
    };

    let mut e = parse_uploaded(&item, &dir, total)?;
    if e.path.is_empty() {
        e.path = remote_path;
    }
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wp_core::model::UploadOptions;

    #[test]
    fn chunk_plan_exact_multiple() {
        let p = chunk_plan(20, 10);
        assert_eq!(p, vec![(0, 9), (10, 19)]);
    }

    #[test]
    fn chunk_plan_with_remainder() {
        let p = chunk_plan(25, 10);
        assert_eq!(p, vec![(0, 9), (10, 19), (20, 24)]);
    }

    #[test]
    fn chunk_plan_single_chunk() {
        assert_eq!(chunk_plan(1, 10), vec![(0, 0)]);
        assert_eq!(chunk_plan(10, 10), vec![(0, 9)]);
    }

    #[test]
    fn chunk_plan_empty_for_zero_or_chunk_zero_guard() {
        assert!(chunk_plan(0, 10).is_empty());
        // chunk=0 被 max(1) 兜底，不会死循环
        assert_eq!(chunk_plan(3, 0).len(), 3);
    }

    #[test]
    fn chunk_plan_covers_file_contiguously() {
        let total = 5 * 1024 * 1024 + 12345;
        let plan = chunk_plan(total, UPLOAD_CHUNK);
        assert_eq!(plan.first().unwrap().0, 0);
        assert_eq!(plan.last().unwrap().1, total - 1);
        for w in plan.windows(2) {
            assert_eq!(w[0].1 + 1, w[1].0, "块之间应连续无重叠");
        }
    }

    #[test]
    fn content_range_formats() {
        assert_eq!(content_range(0, 5242879, 5242880), "bytes 0-5242879/5242880");
        assert_eq!(content_range(10, 19, 25), "bytes 10-19/25");
    }

    #[test]
    fn normalize_chunk_size_aligns_to_320k() {
        assert_eq!(normalize_chunk_size(0), UPLOAD_CHUNK);
        assert_eq!(normalize_chunk_size(1), CHUNK_GRANULARITY);
        assert_eq!(normalize_chunk_size(CHUNK_GRANULARITY), CHUNK_GRANULARITY);
        assert_eq!(normalize_chunk_size(CHUNK_GRANULARITY + 1), 2 * CHUNK_GRANULARITY);
        assert_eq!(normalize_chunk_size(10 * 1024 * 1024), 10 * 1024 * 1024);
        assert_eq!(normalize_chunk_size(u64::MAX), UPLOAD_CHUNK_MAX);
        assert_eq!(normalize_chunk_size(0).count_ones() > 0, true);
    }

    #[test]
    fn normalize_chunk_size_always_multiple_of_granularity() {
        for h in [1u64, 100, 320 * 1024, 4 * 1024 * 1024, 7 * 1024 * 1024, 30 * 1024 * 1024] {
            let c = normalize_chunk_size(h);
            assert_eq!(c % CHUNK_GRANULARITY, 0, "hint={h} → {c}");
        }
    }

    #[test]
    fn upload_name_from_local_or_rename() {
        let p = Path::new("/tmp/本地 文件.txt");
        let o = UploadOptions::default();
        assert_eq!(normalize_upload_name(&o, p).unwrap(), "本地 文件.txt");
        let o2 = UploadOptions {
            rename_to: Some("改名.txt".into()),
            ..Default::default()
        };
        assert_eq!(normalize_upload_name(&o2, p).unwrap(), "改名.txt");
    }

    #[test]
    fn upload_name_rejects_separators() {
        let p = Path::new("/tmp/a.txt");
        let o = UploadOptions {
            rename_to: Some("a/b.txt".into()),
            ..Default::default()
        };
        assert!(normalize_upload_name(&o, p).is_err());
        let o = UploadOptions {
            rename_to: Some("a\\b.txt".into()),
            ..Default::default()
        };
        assert!(normalize_upload_name(&o, p).is_err());
        let o = UploadOptions {
            rename_to: Some("  ".into()),
            ..Default::default()
        };
        assert_eq!(normalize_upload_name(&o, p).unwrap(), "a.txt");
        let o = UploadOptions {
            rename_to: Some("..".into()),
            ..Default::default()
        };
        assert!(normalize_upload_name(&o, p).is_err());
    }

    #[test]
    fn parse_uploaded_checks_size() {
        let v = json!({"id": "ID!1", "name": "a.txt", "size": 10, "file": {"mimeType": "text/plain"}});
        let e = parse_uploaded(&v, "/dir", 10).unwrap();
        assert_eq!(e.path, "/dir/a.txt");
        assert_eq!(e.size, 10);
        let err = parse_uploaded(&v, "/dir", 11).unwrap_err();
        assert!(err.to_string().contains("大小不一致"));
    }

    #[test]
    fn parse_uploaded_without_size_field_ok() {
        let v = json!({"id": "ID!1", "name": "a.txt"});
        let e = parse_uploaded(&v, "/dir", 5).unwrap();
        assert_eq!(e.path, "/dir/a.txt");
    }
}
