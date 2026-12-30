//! 城通网盘上传（`upload.ctfile.com/web/public_upload.do`）。
//!
//! 网页端分两阶段（逆向自 `drive.ctfile.com` bundle）：
//!
//! 1. `POST /home/file/manage/upload {workspace_id, folder_id, path, size, checksum, carrier}`
//!    → `{exists, instant_upload, file_name, uploadUrl}`；`checksum` = 文件**前 1,000,000 字节**
//!    的 MD5（十六进制小写）；`exists/instant_upload` 为真时秒传完成；
//! 2. `PUT uploadUrl?hash=…&path=…&contentlength=…`（`application/octet-stream`）：
//!    * `hash` = `md5(checksum + "\0" + size + "\0" + task_id)`，`task_id` 每次上传随机
//!      （`up-<base36 毫秒>-<随机>`），同一上传的各分片共用；
//!    * `path` = 文件名，`contentlength` = 文件总大小 − 本片起始偏移；
//!    * 网页端每片 128 MiB；适配器默认 8 MiB（进度/取消更平滑），服务端按偏移追加；
//!    * 成功响应 `{"code":200,"message":"upload complete","id":<数字>,"name":…,"size":…}`，
//!      文件 fid 为 `f<id>`；
//!    * HTTP 503 + `{partial:true, uploaded:N}` 表示已收到 N 字节，可从中断处继续；
//!    * `GET uploadUrl?hash=…` → `{code:200, filesize}` 查询服务端已收字节数（断点续传）。
//!
//! 同名策略（对照网页端「跳过/重命名」的设置，本适配器统一为**覆盖**）：
//! 同名不同内容 → 先把旧文件移入回收站，再上传新文件保持原名；同名目录 → 报错；
//! 同名且内容一致（列表里的 `file_real_name` 为 `<md5>-<size>` 且与本地一致）→ 直接复用。

use crate::api;
use crate::files;
use crate::CtfileDrive;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::{Error, Result};

/// 响应是否为「上传完成」。
fn parse_put_ok(root: &Value) -> Option<(u64, String, u64)> {
    let code = api::vint(root.get("code"));
    let msg = api::vstr(root.get("message"));
    let id = api::vuint(root.get("id"));
    let size = api::vuint(root.get("size"));
    let name = api::vstr(root.get("name"));
    if code == 200 && id > 0 && (msg == "upload complete" || msg.is_empty()) {
        Some((id, name, size))
    } else {
        None
    }
}

/// 503 部分上传：返回已确认偏移（`partial:true` 且 `start < uploaded <= end` 且未到文件尾）。
fn parse_partial(root: &Value, start: u64, end: u64, size: u64) -> Option<u64> {
    if root.get("partial").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let up = api::vuint(root.get("uploaded"));
    if up > start && up <= end && up < size {
        Some(up)
    } else {
        None
    }
}

/// 错误响应 → 统一错误（带上服务端 message）。
fn put_error(status: u16, root: Option<&Value>, text: &str) -> Error {
    let msg = root
        .map(|r| {
            let m = api::vstr(r.get("message"));
            if m.is_empty() {
                api::vstr(r.get("msg"))
            } else {
                m
            }
        })
        .unwrap_or_default();
    let detail = if msg.is_empty() {
        api::snippet(text)
    } else {
        msg
    };
    match status {
        401 => Error::auth(format!("城通上传鉴权失败（401）：{detail}")),
        413 | 507 => Error::other(format!("城通上传失败：文件过大或空间不足（{status}：{detail}）")),
        429 => Error::server(429, format!("城通上传被限流（429）：{detail}")),
        500..=599 => Error::server(status as i64, format!("城通上传服务端错误（{status}）：{detail}")),
        _ if status == 0 => Error::network(format!("城通上传网络错误：{detail}")),
        _ => Error::other(format!("城通上传失败（{status}）：{detail}")),
    }
}

fn read_chunk(f: &mut std::fs::File, start: u64, len: usize) -> Result<Vec<u8>> {
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let n = f.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    if filled != len {
        return Err(Error::other(format!(
            "读取本地文件失败：期望 {len} 字节，实际 {filled} 字节（文件在传输中被修改？）"
        )));
    }
    Ok(buf)
}

/// 分片失败时查询服务端已收偏移（`GET uploadUrl?hash=`）；失败返回 `None` 由调用方决定重试。
async fn query_offset(drive: &CtfileDrive, url: &str, hash: &str) -> Option<u64> {
    let resp = drive
        .http
        .get(url)
        .query(&[("hash", hash)])
        .header("User-Agent", api::WEB_UA)
        .send()
        .await
        .ok()?;
    let status = resp.status().as_u16();
    let text = resp.text().await.ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    if status >= 400 || api::vint(v.get("code")) != 200 {
        return None;
    }
    v.get("filesize").and_then(Value::as_u64)
}

/// 上传入口。
pub(crate) async fn upload(
    drive: &CtfileDrive,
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
    if file_name.contains('/') || file_name.contains('\\') || file_name == "." || file_name == ".." {
        return Err(Error::other("上传文件名不合法（不能含路径分隔符）"));
    }
    let s = drive.api.snapshot();
    if s.cookie.is_empty() && s.refresh_token.is_empty() && s.access_token.is_empty() {
        return Err(Error::auth("城通未登录：请先登录后再上传"));
    }
    // 真机验证：服务端 upload 初始化对 size=0 返回
    // `api.upload.invalid_file_params`（参数错误: 需要提供有效文件名和大小），网页端也不支持
    // 上传空文件；适配器明确报错而不是伪装成功。
    if size == 0 {
        return Err(Error::other(
            "城通网盘不支持上传 0 字节空文件（服务端 upload 初始化返回 api.upload.invalid_file_params）",
        ));
    }
    let dir_path = files::normalize_path(remote_dir);
    // 目标目录不存在时自动递归创建（与写权限探测/传输引擎配合更友好）。
    let (folder_id, dir_path) = match files::resolve_dir_id(drive, &dir_path).await {
        Ok((id, p)) => (id, p),
        Err(Error::NotFound(_)) => {
            let e = files::ensure_dir(drive, &dir_path).await?;
            (e.id, e.path)
        }
        Err(e) => return Err(e),
    };
    let ws = files::workspace_id(drive).await?;

    if !progress(0, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }
    let checksum = api::md5_file_prefix(local)?;

    // 同名处理（覆盖策略）：同名目录报错；同名同内容复用；同名不同内容先移入回收站。
    let before = files::list(drive, &dir_path).await.unwrap_or_default();
    if let Some(existing) = before.iter().find(|e| e.name == file_name) {
        if existing.is_dir {
            return Err(Error::other(format!(
                "目标目录已存在同名文件夹：{file_name}，不能覆盖为文件"
            )));
        }
        let real_name = existing
            .raw
            .as_ref()
            .and_then(|r| r.get("file_real_name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let same = existing.size == size
            && !real_name.is_empty()
            && real_name.eq_ignore_ascii_case(&format!("{checksum}-{size}"));
        if same {
            if !progress(size, size) {
                return Err(Error::Canceled("用户取消上传".into()));
            }
            return Ok(existing.clone());
        }
        let rep = files::delete_entries(drive, std::slice::from_ref(&existing.path)).await?;
        if rep.failed > 0 {
            return Err(Error::other(format!(
                "覆盖上传前删除同名旧文件失败：{}（旧文件可能被锁定）",
                rep.errors.join("；")
            )));
        }
    }

    // 1) 初始化上传
    let init = drive
        .api
        .post(
            "/home/file/manage/upload",
            &json!({
                "workspace_id": ws,
                "folder_id": folder_id,
                "path": file_name,
                "size": size,
                "checksum": checksum,
                "carrier": 0,
            }),
        )
        .await?;
    let data = init.get("data").cloned().unwrap_or(Value::Null);
    let instant = api::vuint(data.get("exists")) == 1
        || data.get("instant_upload").and_then(Value::as_bool) == Some(true);
    let final_name = {
        let n = api::vstr(data.get("file_name"));
        if n.is_empty() {
            file_name.clone()
        } else {
            n
        }
    };
    if instant {
        if !progress(size, size) {
            return Err(Error::Canceled("用户取消上传".into()));
        }
        // 秒传：列表里按名字取回真实条目（含 fid / date）。
        for attempt in 0..5 {
            let items = files::list(drive, &dir_path).await.unwrap_or_default();
            if let Some(e) = items.into_iter().find(|e| e.name == final_name) {
                return Ok(e);
            }
            if attempt < 4 {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
        }
        return Err(Error::other(format!(
            "城通秒传完成但列表中未找到文件：{final_name}（请刷新目录确认）"
        )));
    }
    let upload_url = {
        let u = api::vstr(data.get("uploadUrl"));
        if u.is_empty() {
            api::vstr(data.get("upload_url"))
        } else {
            u
        }
    };
    if !upload_url.starts_with("http") {
        return Err(Error::server(
            502,
            format!("城通上传初始化未返回有效 uploadUrl：{}", api::snippet(&init.to_string())),
        ));
    }
    let task_id = api::new_upload_task_id();
    let hash = api::upload_hash(&checksum, size, &task_id);

    // 2) 分片 PUT
    let mut chunk_size = if opts.chunk_size > 0 {
        opts.chunk_size.min(128 * 1024 * 1024)
    } else {
        api::DEFAULT_CHUNK
    };
    if size > 0 && chunk_size > size {
        chunk_size = size;
    }
    let mut f = std::fs::File::open(local)?;
    let mut start = 0u64;
    let mut first = true;
    let mut last_name = final_name.clone();
    let mut done: Option<(u64, u64)> = None;
    while start < size || (first && size == 0) {
        first = false;
        let end = (start + chunk_size).min(size);
        let len = (end - start) as usize;
        let body = read_chunk(&mut f, start, len)?;
        let cl = (size - start).to_string();
        let resp = drive
            .http
            .put(&upload_url)
            .query(&[
                ("hash", hash.as_str()),
                ("path", last_name.as_str()),
                ("contentlength", cl.as_str()),
            ])
            .header("Content-Type", "application/octet-stream")
            .header("User-Agent", api::WEB_UA)
            .header("Origin", "https://drive.ctfile.com")
            .header("Referer", "https://drive.ctfile.com/")
            .body(body)
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(wp_net::net_err)?;
        let root: Option<Value> = serde_json::from_str(&text).ok();
        // 503 + partial：服务端只收了一部分，按 uploaded 继续。
        if status == 503 {
            if let Some(r) = root.as_ref() {
                if let Some(up) = parse_partial(r, start, end, size) {
                    if !progress(up, size) {
                        return Err(Error::Canceled("用户取消上传".into()));
                    }
                    start = up;
                    continue;
                }
            }
            return Err(put_error(status, root.as_ref(), &text));
        }
        if (200..300).contains(&status) {
            if let Some(r) = root.as_ref() {
                if let Some((id, name, rsize)) = parse_put_ok(r) {
                    if rsize != size {
                        return Err(Error::other(format!(
                            "城通上传结果大小不一致：本地 {size} 字节，服务端 {rsize} 字节"
                        )));
                    }
                    if !name.is_empty() {
                        last_name = name.clone();
                    }
                    done = Some((id, rsize));
                    break;
                }
            }
        }
        // 失败：尝试查询服务端已收偏移，能续传就续传一次；否则报错。
        if let Some(up) = query_offset(drive, &upload_url, &hash).await {
            if up > start && up < size {
                if !progress(up, size) {
                    return Err(Error::Canceled("用户取消上传".into()));
                }
                start = up;
                continue;
            }
        }
        return Err(put_error(status, root.as_ref(), &text));
    }
    let (fid_num, rsize) = done.ok_or_else(|| Error::other("城通上传未收到完成响应"))?;
    // 服务端已确认完成：最后进度回调不参与取消判断（避免「已完成却报取消」）。
    let _ = progress(rsize, size);
    drive.clear_cache();
    // 3) 上传后校验：目录里按名字/ id 找到新条目（最多重试 5 次）。
    let fid = format!("f{fid_num}");
    for attempt in 0..5 {
        let items = files::list(drive, &dir_path).await.unwrap_or_default();
        if let Some(e) = items
            .iter()
            .find(|e| e.id == fid || e.name == last_name)
            .cloned()
        {
            if !e.is_dir && e.size == size {
                return Ok(e);
            }
        }
        if attempt < 4 {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
    }
    // 列表刷新延迟：退回用上传完成响应构造条目（真实 fid/size 来自服务端）。
    Ok(RemoteEntry {
        id: fid,
        name: last_name,
        path: files::join_path(&dir_path, &file_name),
        is_dir: false,
        size: rsize,
        modified: Some(api::now_ts()),
        raw: Some(json!({"uploaded": true})),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_put_ok_reads_complete_response() {
        let v = json!({"code":200,"message":"upload complete","id":17569924632005u64,"name":"a.txt","size":1150});
        let (id, name, size) = parse_put_ok(&v).unwrap();
        assert_eq!(id, 17569924632005);
        assert_eq!(name, "a.txt");
        assert_eq!(size, 1150);
    }

    #[test]
    fn parse_put_ok_rejects_other_responses() {
        assert!(parse_put_ok(&json!({"code":200,"message":"something else","id":1,"size":2})).is_none());
        assert!(parse_put_ok(&json!({"code":400,"message":"upload complete","id":1,"size":2})).is_none());
        assert!(parse_put_ok(&json!({"code":200,"message":"upload complete","id":0,"size":2})).is_none());
        assert!(parse_put_ok(&json!({})).is_none());
    }

    #[test]
    fn parse_put_ok_allows_empty_message() {
        let v = json!({"code":200,"id":5,"size":7,"name":"b"});
        assert_eq!(parse_put_ok(&v), Some((5, "b".to_string(), 7)));
    }

    #[test]
    fn parse_partial_only_inside_current_chunk() {
        let v = json!({"code":503,"partial":true,"uploaded":100});
        assert_eq!(parse_partial(&v, 0, 200, 300), Some(100));
        assert_eq!(parse_partial(&v, 50, 200, 300), Some(100));
        assert_eq!(parse_partial(&v, 100, 200, 300), None);
        assert_eq!(parse_partial(&v, 200, 300, 400), None);
        // uploaded == end 且 end < size：整片已完成，可从 end 续传
        assert_eq!(parse_partial(&v, 0, 100, 200), Some(100));
        // uploaded == size：已完成，不算 partial
        assert_eq!(parse_partial(&json!({"partial":true,"uploaded":100}), 0, 100, 100), None);
        assert_eq!(parse_partial(&json!({"partial":false,"uploaded":100}), 0, 200, 300), None);
        assert_eq!(parse_partial(&json!({"partial":true}), 0, 200, 300), None);
    }

    #[test]
    fn put_error_maps_statuses() {
        assert!(matches!(put_error(401, None, "x"), Error::Auth(_)));
        assert!(matches!(put_error(413, None, "x"), Error::Other(_)));
        assert!(matches!(put_error(507, None, "x"), Error::Other(_)));
        assert!(matches!(put_error(429, None, "x"), Error::Server { code: 429, .. }));
        assert!(matches!(put_error(503, None, "x"), Error::Server { code: 503, .. }));
        assert!(matches!(put_error(0, None, "x"), Error::Network(_)));
        match put_error(400, Some(&json!({"message":"bad"})), "raw") {
            Error::Other(m) => assert!(m.contains("bad") && m.contains("400"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn read_chunk_reads_exact_slice() {
        let dir = std::env::temp_dir().join(format!("ctfile_chunk_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("x.bin");
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 256) as u8).collect();
        std::fs::write(&p, &data).unwrap();
        let mut f = std::fs::File::open(&p).unwrap();
        let c = read_chunk(&mut f, 100, 200).unwrap();
        assert_eq!(c, &data[100..300]);
        let tail = read_chunk(&mut f, 950, 50).unwrap();
        assert_eq!(tail, &data[950..1000]);
        assert!(read_chunk(&mut f, 990, 20).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
