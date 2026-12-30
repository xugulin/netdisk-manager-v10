//! 123云盘上传（S3 预签名 + 秒传）。
//!
//! 协议逆向自网页端上传 SDK（`vendors-initial` 内 `66856` 模块）并真机验证：
//!
//! 1. `POST file/upload_request`：
//!    ```json
//!    {"driveId":0,"etag":"<md5hex>","fileName":"a.bin","parentFileId":0,
//!     "size":123,"type":0,"RequestSource":null}
//!    ```
//!    * 秒传命中：`Reuse: true` + `Info`（最终文件条目，`Info.FileId` 即成品）；
//!    * 否则：`Bucket`、`Key`、`UploadId`、`StorageNode`、`FileId`（临时上传 id）、
//!      `SliceSize`（字符串，如 `"16777216"` = 16MB）、`UploadFileStatus`；
//! 2. 分片地址：
//!    * 单分片（`size <= SliceSize`）：`POST file/s3_upload_object/auth`；
//!    * 多分片：`POST file/s3_repare_upload_parts_batch`，body
//!      `{bucket,key,partNumberStart:first+1,partNumberEnd:last+2,uploadId,StorageNode}`；
//!    * 两者都返回 `data.presignedUrls: {"<partNumber>": "<url>"}` 与可选 `data.headers`；
//! 3. `PUT <presignedUrl>`（可带服务器给的 headers；返回 ETag，**完成接口不需要回传分片列表**）；
//! 4. `POST file/upload_complete/v2`：
//!    `{fileId:<临时 id>, bucket, fileSize, key, isMultipart, uploadId, StorageNode}`；
//!    * 响应 `data.file_info` 即最终条目；没有 `file_info` 时轮询
//!      `GET file/upload_complete/result?fileId=..&bucket=..&fileSize=..&key=..&isMultipart=..&uploadId=..&StorageNode=..`；
//! 5. 空文件：`upload_request` 直接 `Reuse: true` 并返回 `Info`（真机验证）。
//!
//! 同名策略：为与其他网盘适配器一致（同目录重名=覆盖），上传前先查目标目录：同名文件先
//! 移入回收站（无回收站权益账号即永久删除），同名目录直接报错；不伪造 MD5，秒传只是让
//! 平台按真实 MD5 判定。

use crate::api::{vstr, LOG_TAG};
use crate::files;
use crate::Pan123Drive;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::{Error, Result};

/// 网页端默认分片大小（16MB）；实际以 `upload_request` 返回的 `SliceSize` 为准。
pub(crate) const DEFAULT_SLICE: u64 = 16 * 1024 * 1024;
/// `upload_complete/result` 轮询上限（次）。
pub(crate) const POLL_MAX: usize = 60;

/// 一个分片：`(partNumber 从 1 开始, offset, len)`。
pub(crate) type Part = (u32, u64, u64);

/// 计算字节 MD5（小写 hex）。
pub(crate) fn md5_hex(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    let mut h = Md5::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

/// 流式计算文件 MD5（小写 hex）。
pub(crate) fn md5_file(path: &Path) -> Result<String> {
    use md5::{Digest, Md5};
    let mut f = std::fs::File::open(path)
        .map_err(|e| Error::other(format!("123云盘：打开本地文件失败（{}）：{e}", path.display())))?;
    let mut h = Md5::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| Error::other(format!("读取本地文件失败：{e}")))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

/// 规划分片：`size <= slice` 单分片；否则按 `slice` 切（`slice == 0` 回退 16MB）。
pub(crate) fn plan_parts(size: u64, slice: u64) -> Vec<Part> {
    let slice = if slice == 0 { DEFAULT_SLICE } else { slice };
    if size == 0 {
        return vec![(1, 0, 0)];
    }
    if size <= slice {
        return vec![(1, 0, size)];
    }
    let n = size.div_ceil(slice);
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let off = i * slice;
        let len = if i + 1 == n { size - off } else { slice };
        out.push((i as u32 + 1, off, len));
    }
    out
}

/// `file/upload_request` 请求体（文件）。
pub(crate) fn build_upload_request_body(
    name: &str,
    parent_id: &str,
    size: u64,
    md5: &str,
) -> Value {
    json!({
        "driveId": 0,
        "etag": md5,
        "fileName": name,
        "parentFileId": files::parse_id(parent_id),
        "size": size,
        "type": 0,
        "RequestSource": null,
    })
}

/// 取分片预签名地址的请求体（单分片与批量接口共用同一形状）。
pub(crate) fn build_prepare_body(
    bucket: &str,
    key: &str,
    upload_id: &str,
    node: &str,
    first_part: u32,
    last_part: u32,
) -> Value {
    json!({
        "bucket": bucket,
        "key": key,
        "partNumberStart": first_part,
        "partNumberEnd": last_part + 1,
        "uploadId": upload_id,
        "StorageNode": node,
    })
}

/// `file/upload_complete/v2` 请求体。
pub(crate) fn build_complete_body(
    file_id: &str,
    bucket: &str,
    key: &str,
    size: u64,
    is_multipart: bool,
    upload_id: &str,
    node: &str,
) -> Value {
    json!({
        "fileId": files::parse_id(file_id),
        "bucket": bucket,
        "fileSize": size,
        "key": key,
        "isMultipart": is_multipart,
        "uploadId": upload_id,
        "StorageNode": node,
    })
}

/// `file/upload_complete/result` 的查询串。
pub(crate) fn build_complete_poll_query(
    file_id: &str,
    bucket: &str,
    key: &str,
    size: u64,
    is_multipart: bool,
    upload_id: &str,
    node: &str,
) -> String {
    format!(
        "file/upload_complete/result?fileId={}&bucket={}&fileSize={}&key={}&isMultipart={}&uploadId={}&StorageNode={}",
        files::encode_query(file_id),
        files::encode_query(bucket),
        size,
        files::encode_query(key),
        is_multipart,
        files::encode_query(upload_id),
        files::encode_query(node),
    )
}

/// 解析出的上传会话。
#[derive(Debug, Clone, Default)]
pub(crate) struct UploadSession {
    pub(crate) reuse: bool,
    pub(crate) bucket: String,
    pub(crate) key: String,
    pub(crate) upload_id: String,
    pub(crate) node: String,
    pub(crate) cloud_id: String,
    pub(crate) slice_size: u64,
    pub(crate) upload_file_status: i64,
    /// 秒传命中的最终条目（`Info`）。
    pub(crate) info: Option<Value>,
}

/// 从 `upload_request` 的 `data` 解析上传会话。
pub(crate) fn parse_upload_session(data: &Value) -> UploadSession {
    let reuse = data.get("Reuse").and_then(Value::as_bool).unwrap_or(false);
    let info = data.get("Info").and_then(|v| if v.is_object() { Some(v.clone()) } else { None });
    let slice_raw = data.get("SliceSize");
    let slice_size = match slice_raw {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    };
    UploadSession {
        reuse,
        bucket: vstr(data.get("Bucket")),
        key: vstr(data.get("Key")),
        upload_id: vstr(data.get("UploadId")),
        node: vstr(data.get("StorageNode")),
        cloud_id: vstr(data.get("FileId")),
        slice_size,
        upload_file_status: data
            .get("UploadFileStatus")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        info,
    }
}

/// 解析 `presignedUrls`：`{"1": "https://..."}`（key 也可能是数字）。
pub(crate) fn parse_presigned(data: &Value) -> (HashMap<u32, String>, Vec<(String, String)>) {
    let mut map = HashMap::new();
    if let Some(Value::Object(obj)) = data.get("presignedUrls") {
        for (k, v) in obj {
            if let (Ok(n), Some(u)) = (k.trim().parse::<u32>(), v.as_str()) {
                if !u.trim().is_empty() {
                    map.insert(n, u.to_string());
                }
            }
        }
    }
    // 兼容少数情况下单分片返回 url 字段
    if map.is_empty() {
        if let Some(u) = data.get("url").and_then(Value::as_str) {
            if !u.trim().is_empty() {
                map.insert(1, u.to_string());
            }
        }
    }
    let mut headers = Vec::new();
    if let Some(Value::Object(obj)) = data.get("headers") {
        for (k, v) in obj {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            if !k.trim().is_empty() && !s.is_empty() {
                headers.push((k.clone(), s));
            }
        }
    }
    (map, headers)
}

/// 已上传完成的分片号（断点续传用；服务端只认完整分片）。
pub(crate) fn uploaded_parts(data: &Value) -> Vec<u32> {
    let arr = data
        .get("Parts")
        .or_else(|| data.get("parts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut v: Vec<u32> = Vec::new();
    for p in &arr {
        let num = p.get("PartNumber").or_else(|| p.get("partNumber")).and_then(Value::as_u64).unwrap_or(0);
        if num >= 1 {
            v.push(num as u32);
        }
    }
    v.sort_unstable();
    v.dedup();
    v
}

/// 从 `file_info`（或 `Info`）构造条目的原始 JSON。
pub(crate) fn file_info_of(data: &Value) -> Option<Value> {
    for ptr in ["/file_info", "/Info", "/info"] {
        if let Some(v) = data.pointer(ptr) {
            if v.is_object() {
                return Some(v.clone());
            }
        }
    }
    None
}

async fn put_part(
    drive: &Pan123Drive,
    url: &str,
    headers: &[(String, String)],
    bytes: Vec<u8>,
) -> Result<()> {
    let mut req = drive.http.put(url).body(bytes);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| Error::network(format!("123云盘分片上传请求失败：{e}")))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(Error::other(format!(
            "123云盘分片上传失败（HTTP {}）：{}",
            status.as_u16(),
            crate::api::snippet(&body)
        )));
    }
    Ok(())
}

fn read_part(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path)
        .map_err(|e| Error::other(format!("123云盘：打开本地文件失败（{}）：{e}", path.display())))?;
    f.seek(SeekFrom::Start(offset))
        .map_err(|e| Error::other(format!("定位文件失败：{e}")))?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf)
        .map_err(|e| Error::other(format!("读取分片失败：{e}")))?;
    Ok(buf)
}

/// 上传本地文件到远端目录。
pub(crate) async fn upload(
    drive: &Pan123Drive,
    local: &Path,
    remote_dir: &str,
    opts: &UploadOptions,
    mut progress: ProgressFn,
) -> Result<RemoteEntry> {
    let meta = std::fs::metadata(local)
        .map_err(|e| Error::other(format!("123云盘：读取本地文件信息失败（{}）：{e}", local.display())))?;
    if meta.is_dir() {
        return Err(Error::other("123云盘：暂不支持上传目录，请由传输引擎展开为逐文件"));
    }
    let size = meta.len();
    let name = match &opts.rename_to {
        Some(n) if !n.trim().is_empty() => n.trim().to_string(),
        _ => local
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "unnamed".to_string()),
    };
    if name.contains('/') {
        return Err(Error::other("123云盘：文件名不能包含 /"));
    }
    let dir_path = files::norm_path(remote_dir);
    let dir = files::ensure_dir(drive, &dir_path).await?;

    // 同名覆盖：同名文件先移入回收站；同名目录报错。
    let children = files::list_children(drive, &dir.id, &dir.path).await?;
    if let Some(old) = children.iter().find(|e| e.name == name) {
        if old.is_dir {
            return Err(Error::other(format!(
                "123云盘：目标目录已存在同名目录 {name}，无法上传同名文件"
            )));
        }
        let _ = files::delete(drive, &[old.path.clone()]).await;
    }

    if !progress(0, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }

    // 1) MD5（阻塞计算放 spawn_blocking）
    let local_owned = local.to_path_buf();
    let md5 = tokio::task::spawn_blocking(move || md5_file(&local_owned))
        .await
        .map_err(|e| Error::other(format!("计算 MD5 任务失败：{e}")))??;
    if !progress(0, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }

    // 2) upload_request
    let body = build_upload_request_body(&name, &dir.id, size, &md5);
    let data = drive.api.post("file/upload_request", &body).await?;
    let sess = parse_upload_session(&data);
    if sess.reuse {
        if let Some(info) = &sess.info {
            let mut e = files::entry_from_item(info, &dir.path);
            if e.name.is_empty() {
                e.name = name.clone();
                e.path = files::join_path(&dir.path, &name);
            }
            drive.clear_cache();
            if !progress(size, size) {
                return Err(Error::Canceled("用户取消上传".into()));
            }
            wp_core::log_debug!(LOG_TAG, "秒传命中：{}（{} 字节）", e.name, size);
            return Ok(e);
        }
        // Reuse 但没有 Info：回退到列目录按名字找（防御式）
        let children = files::list_children(drive, &dir.id, &dir.path).await?;
        if let Some(e) = children.into_iter().find(|e| e.name == name) {
            if !progress(size, size) {
                return Err(Error::Canceled("用户取消上传".into()));
            }
            return Ok(e);
        }
        return Err(Error::other("123云盘：秒传命中但未返回文件信息，请刷新目录确认"));
    }
    if sess.bucket.is_empty() || sess.key.is_empty() || sess.cloud_id.is_empty() {
        return Err(Error::other(format!(
            "123云盘 upload_request 返回异常：{}",
            crate::api::snippet(&data.to_string())
        )));
    }

    let parts = plan_parts(size, sess.slice_size);
    let is_multipart = parts.len() > 1;

    // 3) 已上传分片（断点续传；新上传时为空）
    let mut done: Vec<u32> = Vec::new();
    if is_multipart && sess.upload_file_status != 255 && !sess.upload_id.is_empty() {
        if let Ok(d) = drive
            .api
            .post(
                "file/s3_list_upload_parts",
                &json!({"bucket": sess.bucket, "key": sess.key, "uploadId": sess.upload_id, "StorageNode": sess.node}),
            )
            .await
        {
            done = uploaded_parts(&d)
                .into_iter()
                .filter(|n| parts.iter().any(|p| p.0 == *n))
                .collect();
        }
    }

    // 4) 逐分片取地址并 PUT
    if sess.upload_file_status != 255 {
        let mut uploaded_bytes = 0u64;
        for (num, off, len) in &parts {
            if done.contains(num) {
                uploaded_bytes += *len;
                if !progress(uploaded_bytes.min(size), size) {
                    return Err(Error::Canceled("用户取消上传".into()));
                }
                continue;
            }
            let prep_body = build_prepare_body(
                &sess.bucket,
                &sess.key,
                &sess.upload_id,
                &sess.node,
                *num,
                *num,
            );
            let prep = drive
                .api
                .post(
                    if is_multipart {
                        "file/s3_repare_upload_parts_batch"
                    } else {
                        "file/s3_upload_object/auth"
                    },
                    &prep_body,
                )
                .await?;
            let (urls, headers) = parse_presigned(&prep);
            let url = urls.get(num).ok_or_else(|| {
                Error::other(format!(
                    "123云盘未返回第 {num} 分片上传地址：{}",
                    crate::api::snippet(&prep.to_string())
                ))
            })?;
            let path_owned = local.to_path_buf();
            let bytes = {
                let off = *off;
                let len = *len;
                tokio::task::spawn_blocking(move || read_part(&path_owned, off, len))
                    .await
                    .map_err(|e| Error::other(format!("读取分片任务失败：{e}")))?
            }?;
            put_part(drive, url, &headers, bytes).await?;
            uploaded_bytes += *len;
            if !progress(uploaded_bytes.min(size), size) {
                return Err(Error::Canceled("用户取消上传".into()));
            }
        }
    }

    // 5) 合并
    let complete = build_complete_body(
        &sess.cloud_id,
        &sess.bucket,
        &sess.key,
        size,
        is_multipart,
        &sess.upload_id,
        &sess.node,
    );
    let comp = drive.api.post("file/upload_complete/v2", &complete).await?;
    let mut info = file_info_of(&comp);
    if info.is_none() {
        // 异步合并：轮询 upload_complete/result
        let q = build_complete_poll_query(
            &sess.cloud_id,
            &sess.bucket,
            &sess.key,
            size,
            is_multipart,
            &sess.upload_id,
            &sess.node,
        );
        for _ in 0..POLL_MAX {
            let wait = comp
                .get("duration")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .clamp(1, 10);
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            let d = drive.api.get(&q).await?;
            if let Some(fi) = file_info_of(&d) {
                info = Some(fi);
                break;
            }
            if let Some(st) = d.get("status").and_then(Value::as_i64) {
                if st >= 3 {
                    return Err(Error::other(format!(
                        "123云盘上传合并失败：{}",
                        crate::api::snippet(&d.to_string())
                    )));
                }
            }
        }
    }
    let Some(info) = info else {
        return Err(Error::other("123云盘上传完成但未返回文件信息，请刷新目录确认"));
    };
    let mut e = files::entry_from_item(&info, &dir.path);
    if e.name.is_empty() {
        e.name = name.clone();
        e.path = files::join_path(&dir.path, &name);
    }
    drive.clear_cache();
    if !progress(size, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }
    wp_core::log_debug!(LOG_TAG, "上传完成：{}（{} 字节，{} 分片）", e.name, size, parts.len());
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex("中文".as_bytes()), "a7bac2239fcdcb3a067903d8077c4a07");
    }

    #[test]
    fn md5_file_matches_bytes() {
        let p = std::env::temp_dir().join(format!("pan123_md5_{}.bin", std::process::id()));
        std::fs::write(&p, b"hello pan123").unwrap();
        assert_eq!(md5_file(&p).unwrap(), md5_hex(b"hello pan123"));
        let _ = std::fs::remove_file(&p);
        assert!(md5_file(Path::new("/nonexistent/pan123")).is_err());
    }

    #[test]
    fn plan_parts_small_single() {
        assert_eq!(plan_parts(0, 0), vec![(1, 0, 0)]);
        assert_eq!(plan_parts(1, DEFAULT_SLICE), vec![(1, 0, 1)]);
        assert_eq!(plan_parts(DEFAULT_SLICE, DEFAULT_SLICE), vec![(1, 0, DEFAULT_SLICE)]);
        assert_eq!(plan_parts(1024, 0), vec![(1, 0, 1024)]);
    }

    #[test]
    fn plan_parts_multipart() {
        let slice = 16 * 1024 * 1024u64;
        let size = 17 * 1024 * 1024u64 + 5;
        let parts = plan_parts(size, slice);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], (1, 0, slice));
        assert_eq!(parts[1], (2, slice, size - slice));
        assert_eq!(parts.iter().map(|p| p.2).sum::<u64>(), size);
        // 恰好两倍分片
        let p2 = plan_parts(slice * 2, slice);
        assert_eq!(p2.len(), 2);
        assert_eq!(p2[1].2, slice);
        // 超过 3 片
        let p3 = plan_parts(slice * 3 + 1, slice);
        assert_eq!(p3.len(), 4);
        assert_eq!(p3[3].1, slice * 3);
        assert_eq!(p3[3].2, 1);
    }

    #[test]
    fn upload_request_body_shape() {
        let b = build_upload_request_body("a.bin", "42", 100, "md5hex");
        assert_eq!(b["driveId"], 0);
        assert_eq!(b["etag"], "md5hex");
        assert_eq!(b["fileName"], "a.bin");
        assert_eq!(b["parentFileId"], 42);
        assert_eq!(b["size"], 100);
        assert_eq!(b["type"], 0);
        assert!(b["RequestSource"].is_null());
    }

    #[test]
    fn prepare_body_shape() {
        let b = build_prepare_body("123-527", "k/1", "2~abc", "m8009", 1, 1);
        assert_eq!(b["bucket"], "123-527");
        assert_eq!(b["key"], "k/1");
        assert_eq!(b["partNumberStart"], 1);
        assert_eq!(b["partNumberEnd"], 2);
        assert_eq!(b["uploadId"], "2~abc");
        assert_eq!(b["StorageNode"], "m8009");
        let b = build_prepare_body("b", "k", "u", "n", 3, 5);
        assert_eq!(b["partNumberStart"], 3);
        assert_eq!(b["partNumberEnd"], 6);
    }

    #[test]
    fn complete_body_shape() {
        let b = build_complete_body("118950964630609", "123-527", "k/1", 29, false, "2~abc", "m8009");
        assert_eq!(b["fileId"], 118950964630609i64);
        assert_eq!(b["bucket"], "123-527");
        assert_eq!(b["fileSize"], 29);
        assert_eq!(b["key"], "k/1");
        assert_eq!(b["isMultipart"], false);
        assert_eq!(b["uploadId"], "2~abc");
        assert_eq!(b["StorageNode"], "m8009");
    }

    #[test]
    fn complete_poll_query_contains_fields() {
        let q = build_complete_poll_query("1", "b", "k/x", 10, true, "u", "n");
        assert!(q.starts_with("file/upload_complete/result?"));
        assert!(q.contains("fileId=1"));
        assert!(q.contains("bucket=b"));
        assert!(q.contains("fileSize=10"));
        assert!(q.contains("key=k%2Fx"));
        assert!(q.contains("isMultipart=true"));
        assert!(q.contains("uploadId=u"));
        assert!(q.contains("StorageNode=n"));
    }

    #[test]
    fn parse_upload_session_non_reuse() {
        let d = json!({
            "Key": "c7f2/1815742301-0/c7f2", "Bucket": "123-527", "FileId": 118950964630609i64,
            "Reuse": false, "Info": null, "UploadId": "2~kPk", "StorageNode": "m8009",
            "SliceSize": "16777216", "UploadFileStatus": 0
        });
        let s = parse_upload_session(&d);
        assert!(!s.reuse);
        assert_eq!(s.bucket, "123-527");
        assert_eq!(s.key, "c7f2/1815742301-0/c7f2");
        assert_eq!(s.cloud_id, "118950964630609");
        assert_eq!(s.upload_id, "2~kPk");
        assert_eq!(s.node, "m8009");
        assert_eq!(s.slice_size, 16777216);
        assert!(s.info.is_none());
    }

    #[test]
    fn parse_upload_session_reuse_with_info() {
        let d = json!({
            "Reuse": true,
            "Info": {"FileId": 70656865, "FileName": "empty.txt", "Type": 0, "Size": 0,
                     "Etag": "d41d8cd98f00b204e9800998ecf8427e", "ParentFileId": 70857879}
        });
        let s = parse_upload_session(&d);
        assert!(s.reuse);
        let info = s.info.unwrap();
        assert_eq!(info["FileId"], 70656865);
        let e = files::entry_from_item(&info, "/d");
        assert_eq!(e.path, "/d/empty.txt");
        assert_eq!(e.size, 0);
    }

    #[test]
    fn parse_presigned_urls_and_headers() {
        let d = json!({
            "presignedUrls": {"1": "https://a/1", "2": "https://a/2"},
            "headers": {"x-amz-acl": "private", "Content-Type": "application/octet-stream"}
        });
        let (m, h) = parse_presigned(&d);
        assert_eq!(m.get(&1).map(String::as_str), Some("https://a/1"));
        assert_eq!(m.get(&2).map(String::as_str), Some("https://a/2"));
        assert_eq!(h.len(), 2);
        // 只有单 url 的兜底
        let (m2, h2) = parse_presigned(&json!({"url": "https://only"}));
        assert_eq!(m2.get(&1).map(String::as_str), Some("https://only"));
        assert!(h2.is_empty());
        // 空/坏数据
        let (m3, _) = parse_presigned(&json!({}));
        assert!(m3.is_empty());
        let (m4, _) = parse_presigned(&json!({"presignedUrls": {"x": "u", "3": "https://a/3"}}));
        assert_eq!(m4.len(), 1);
        assert_eq!(m4.get(&3).map(String::as_str), Some("https://a/3"));
    }

    #[test]
    fn uploaded_parts_parse() {
        let d = json!({"Parts": [{"PartNumber": 2, "ETag": "e2", "Size": 5}, {"PartNumber": 1, "ETag": "e1", "Size": 16}]});
        assert_eq!(uploaded_parts(&d), vec![1, 2]);
        let d = json!({"parts": [{"partNumber": 3}]});
        assert_eq!(uploaded_parts(&d), vec![3]);
        assert!(uploaded_parts(&json!({})).is_empty());
        assert!(uploaded_parts(&json!({"Parts": "bad"})).is_empty());
    }

    #[test]
    fn file_info_extraction() {
        let d = json!({"file_info": {"FileId": 70903618, "FileName": "a.txt", "Type": 0, "Size": 29}});
        assert_eq!(file_info_of(&d).unwrap()["FileId"], 70903618);
        let d = json!({"Info": {"FileId": 1}});
        assert!(file_info_of(&d).is_some());
        assert!(file_info_of(&json!({"file_info": null})).is_none());
        assert!(file_info_of(&json!({})).is_none());
    }

    #[test]
    fn entry_after_complete_has_final_id_and_path() {
        let info = json!({"FileId": 70903618, "FileName": "probe.txt", "Type": 0, "Size": 29,
            "Etag": "c7f2", "ParentFileId": 70857879, "CreateAt": "2026-12-31T00:56:44+08:00"});
        let e = files::entry_from_item(&info, "/dir/sub");
        assert_eq!(e.id, "70903618");
        assert_eq!(e.path, "/dir/sub/probe.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 29);
    }
}
