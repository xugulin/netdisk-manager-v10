//! 移动云盘上传。
//!
//! 协议（网页端 `PersonalSassUploadTask`，已真机验证单分片）：
//!
//! 1. `POST /hcy/file/create`（头 `x-yun-op-type: 1`）：
//!    ```json
//!    {"fileRenameMode":"auto_rename","contentType":"application/octet-stream","type":"file",
//!     "name":"a.txt","size":41,"contentHashAlgorithm":"SHA256","contentHash":"<sha256hex>",
//!     "partInfos":[{"parallelHashCtx":{"partOffset":0},"partNumber":1,"partSize":41}],
//!     "parentFileId":"/","commonAccountInfo":{"account":"...","accountType":1}}
//!    ```
//!    响应 `data:{fileId, uploadId, rapidUpload, exist, partInfos:[{partNumber,uploadUrl}]}`；
//! 2. `PUT <uploadUrl>`（OBS/EOS 预签名，**只带** `Content-Type: application/octet-stream`，
//!    不要带 Authorization/mcloud-sign 等业务头）；HTTP 200 即成功；
//! 3. `POST /hcy/file/complete`（头 `x-yun-op-type: 1`）：
//!    `{"fileId","uploadId","contentHash","contentHashAlgorithm":"SHA256"}` → `data` 是完整文件条目。
//!
//! 分片规则（对齐网页端）：`size <= 200MB` 单分片；`> 200MB` 按 20MB 分片；
//! create 一次最多带 100 个 partInfos（2GB），更多分片用 `POST /hcy/file/getUploadUrl`
//! `{fileId, uploadId, partInfos:[...]}` 分批取上传地址（>2GB 场景，JS 推得，未真机验证）。
//! 本适配器**始终发送全量 SHA256**（不启用 >1GB 的 preHash 优化；网页端在 `04010301`
//! 时也会退回全量哈希）。
//!
//! 同名策略：网页端 `auto_rename` 遇同名不同内容会改名为 `name_日期_时间.ext`；
//! 为与其他网盘适配器保持一致（同目录重名上传=覆盖），适配器先查目标目录：
//! 同名且内容相同 → 直接返回已有条目；同名不同内容 → 先移入回收站再上传，
//! 使新文件保持原名。同名目录存在时明确报错。

use crate::api::{map_biz_error, vstr, ReqOpts, PERSONAL_BASE};
use crate::files;
use crate::YidongDrive;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

/// 单分片上限（<= 该值走单分片）。
pub(crate) const MULTIPART_THRESHOLD: u64 = 200 * 1024 * 1024;
/// 分片大小（> 阈值时）。
pub(crate) const PART_SIZE: u64 = 20 * 1024 * 1024;
/// create 一次最多携带的 partInfos 数（2GB）。
pub(crate) const MAX_PARTS_PER_BATCH: usize = 100;

/// 一个上传分片：`(partNumber, offset, len)`。
pub(crate) type Part = (u32, u64, u64);

/// 规划分片（对齐网页端 `generatePartInfos`）。
pub(crate) fn plan_parts(size: u64) -> Vec<Part> {
    if size <= MULTIPART_THRESHOLD {
        return vec![(1, 0, size)];
    }
    let n = (size + PART_SIZE - 1) / PART_SIZE;
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let off = i * PART_SIZE;
        let len = if i + 1 == n { size - off } else { PART_SIZE };
        out.push((i as u32 + 1, off, len));
    }
    out
}

fn part_info_json(p: &Part) -> Value {
    json!({
        "parallelHashCtx": {"partOffset": p.1},
        "partNumber": p.0,
        "partSize": p.2,
    })
}

fn fill_urls(urls: &mut [Option<String>], arr: &[Value]) {
    for p in arr {
        let num = p.get("partNumber").and_then(Value::as_u64).unwrap_or(0) as usize;
        let u = vstr(p.get("uploadUrl"));
        if num >= 1 && num <= urls.len() && !u.is_empty() {
            urls[num - 1] = Some(u);
        }
    }
}

/// 流式计算文件 SHA256（1MB 缓冲）。
pub(crate) async fn sha256_file(path: &Path) -> Result<String> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn entry_from_upload_data(drive: &YidongDrive, data: &Value, dir_path: &str, fallback_name: &str, size: u64) -> RemoteEntry {
    let name = {
        let n = vstr(data.get("name"));
        if n.is_empty() {
            let n2 = vstr(data.get("fileName"));
            if n2.is_empty() {
                fallback_name.to_string()
            } else {
                n2
            }
        } else {
            n
        }
    };
    let e = RemoteEntry {
        id: vstr(data.get("fileId")),
        name: name.clone(),
        path: join_path(dir_path, &name),
        is_dir: false,
        size: data.get("size").and_then(Value::as_u64).unwrap_or(size),
        modified: files::parse_time(&vstr(data.get("updatedAt"))),
        created: files::parse_time(&vstr(data.get("createdAt"))),
        thumbnail: data
            .get("thumbnailUrls")
            .and_then(files::pick_thumbnail),
        raw: Some(data.clone()),
    };
    drive.cache_put(&e.path, e.clone());
    drive.cache_put_id_path(&e.id, &e.path);
    e
}

pub(crate) async fn upload(
    drive: &YidongDrive,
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
    if file_name.contains('/') || file_name.contains('\\') {
        return Err(Error::other("上传文件名不能包含路径分隔符"));
    }
    let s = drive.api.snapshot();
    if s.authorization.trim().is_empty() {
        return Err(Error::auth("移动云盘未登录：请先登录后再上传"));
    }
    let dir_path = norm_path(remote_dir);
    let dir_id = files::resolve_dir_id(drive, &dir_path).await?;

    // 先回报一次 0 进度（取消检查），再做哈希。
    if !progress(0, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }
    let hash = sha256_file(local).await?;

    // 同名处理：内容相同 → 直接复用；不同内容 → 覆盖（旧文件进回收站）。
    let before = files::list(drive, &dir_path).await.unwrap_or_default();
    if let Some(existing) = before.iter().find(|e| e.name == file_name) {
        if existing.is_dir {
            return Err(Error::other(format!(
                "目标目录已存在同名文件夹：{}，不能覆盖为文件",
                file_name
            )));
        }
        let same_hash = existing
            .raw
            .as_ref()
            .and_then(|r| r.get("contentHash"))
            .and_then(Value::as_str)
            .map(|h| h.eq_ignore_ascii_case(&hash))
            .unwrap_or(false);
        if same_hash && existing.size == size {
            if !progress(size, size) {
                return Err(Error::Canceled("用户取消上传".into()));
            }
            return Ok(existing.clone());
        }
        let rep = files::delete(drive, std::slice::from_ref(&existing.path)).await?;
        if rep.failed > 0 {
            return Err(Error::other(format!(
                "覆盖上传前删除同名旧文件失败：{}",
                rep.errors.join("；")
            )));
        }
    }

    let parts = plan_parts(size);
    let first_batch = parts.len().min(MAX_PARTS_PER_BATCH);
    let create_body = json!({
        "fileRenameMode": "auto_rename",
        "contentType": "application/octet-stream",
        "type": "file",
        "name": file_name,
        "size": size,
        "contentHashAlgorithm": "SHA256",
        "contentHash": hash,
        "partInfos": (0..first_batch).map(|i| part_info_json(&parts[i])).collect::<Vec<_>>(),
        "parentFileId": dir_id,
        "commonAccountInfo": {"account": s.account, "accountType": 1},
    });
    let root = drive
        .api
        .post_raw(
            &format!("{PERSONAL_BASE}/file/create"),
            &create_body,
            ReqOpts::upload(),
        )
        .await?;
    let code = vstr(root.get("code"));
    let ok = root.get("success").and_then(Value::as_bool).unwrap_or(false) && code == "0000";
    if !ok {
        return Err(map_biz_error(&code, &vstr(root.get("message"))));
    }
    let data = root.get("data").cloned().unwrap_or(Value::Null);
    let rapid = data.get("rapidUpload").and_then(Value::as_bool).unwrap_or(false);
    let exist = data.get("exist").and_then(Value::as_bool).unwrap_or(false);
    if rapid || exist {
        let e = entry_from_upload_data(drive, &data, &dir_path, &file_name, size);
        if !progress(size, size) {
            return Err(Error::Canceled("用户取消上传".into()));
        }
        drive.clear_cache();
        return Ok(e);
    }
    let file_id = vstr(data.get("fileId"));
    let upload_id = vstr(data.get("uploadId"));
    if file_id.is_empty() || upload_id.is_empty() {
        return Err(Error::other(format!(
            "移动云盘上传初始化未返回 fileId/uploadId：{}",
            crate::api::snippet(&data.to_string())
        )));
    }

    // 收集各分片上传地址：create 返回首批；超过 100 片时用 getUploadUrl 续取。
    let mut urls: Vec<Option<String>> = vec![None; parts.len()];
    if let Some(arr) = data.get("partInfos").and_then(Value::as_array) {
        fill_urls(&mut urls, arr);
    }
    let mut batch_start = MAX_PARTS_PER_BATCH;
    while batch_start < parts.len() {
        let batch_end = (batch_start + MAX_PARTS_PER_BATCH).min(parts.len());
        if urls[batch_start..batch_end].iter().any(|u| u.is_none()) {
            let infos: Vec<Value> = (batch_start..batch_end)
                .map(|i| part_info_json(&parts[i]))
                .collect();
            let body = json!({
                "fileId": file_id,
                "uploadId": upload_id,
                "partInfos": infos,
            });
            let d = drive
                .api
                .post(
                    &format!("{PERSONAL_BASE}/file/getUploadUrl"),
                    &body,
                    ReqOpts::upload(),
                )
                .await?;
            if let Some(arr) = d.get("partInfos").and_then(Value::as_array) {
                fill_urls(&mut urls, arr);
            }
        }
        batch_start = batch_end;
    }
    let missing: Vec<usize> = urls
        .iter()
        .enumerate()
        .filter(|(_, u)| u.is_none())
        .map(|(i, _)| i + 1)
        .collect();
    if !missing.is_empty() {
        return Err(Error::other(format!(
            "移动云盘未返回部分分片的上传地址（part {}）",
            missing
                .iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(",")
        )));
    }

    // 顺序 PUT 各分片（预签名 URL 不带业务头）。
    let mut file = tokio::fs::File::open(local).await?;
    let mut sent: u64 = 0;
    for (idx, (num, off, len)) in parts.iter().enumerate() {
        let url = urls[idx].clone().unwrap_or_default();
        let mut buf = vec![0u8; *len as usize];
        if *len > 0 {
            file.seek(SeekFrom::Start(*off)).await?;
            file.read_exact(&mut buf).await?;
        }
        let resp = drive
            .http
            .put(&url)
            .header("Content-Type", "application/octet-stream")
            .body(buf)
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let text = resp.text().await.unwrap_or_default();
            if status == 403 {
                return Err(Error::other(format!(
                    "移动云盘上传地址已过期（分片 {num}，HTTP 403），请重试上传"
                )));
            }
            return Err(wp_net::http_status_error(status, &text));
        }
        sent += *len;
        if !progress(sent.min(size), size) {
            return Err(Error::Canceled("用户取消上传".into()));
        }
    }

    let complete_body = json!({
        "fileId": file_id,
        "uploadId": upload_id,
        "contentHash": hash,
        "contentHashAlgorithm": "SHA256",
    });
    let done = drive
        .api
        .post(
            &format!("{PERSONAL_BASE}/file/complete"),
            &complete_body,
            ReqOpts::upload(),
        )
        .await?;
    drive.clear_cache();
    if !progress(size, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }
    Ok(entry_from_upload_data(drive, &done, &dir_path, &file_name, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_parts_thresholds() {
        // <= 200MB 单分片
        assert_eq!(plan_parts(0), vec![(1, 0, 0)]);
        assert_eq!(plan_parts(41), vec![(1, 0, 41)]);
        let at = MULTIPART_THRESHOLD;
        assert_eq!(plan_parts(at), vec![(1, 0, at)]);
        // 略大于 200MB → 11 片（10×20MB + 余数）
        let over = MULTIPART_THRESHOLD + 1;
        let p = plan_parts(over);
        assert_eq!(p.len(), 11);
        assert_eq!(p[0], (1, 0, PART_SIZE));
        assert_eq!(p[9], (10, 9 * PART_SIZE, PART_SIZE));
        assert_eq!(p[10], (11, 10 * PART_SIZE, over - 10 * PART_SIZE));
        // 正好 100×20MB（2,097,152,000 字节）→ 100 片（一次 create 拿全）
        let max_single_batch = 100 * PART_SIZE;
        assert_eq!(plan_parts(max_single_batch).len(), 100);
        assert_eq!(
            plan_parts(max_single_batch)[99],
            (100, 99 * PART_SIZE, PART_SIZE)
        );
        // 2GiB = 103 片（100×20MB=2,097,152,000B < 2GiB），超出首批 100 片 → 需 getUploadUrl 续取
        let two_gib = 2 * 1024 * 1024 * 1024u64;
        assert_eq!(plan_parts(two_gib).len(), 103);
        // 总和守恒
        for size in [0u64, 1, 41, PART_SIZE, PART_SIZE + 1, MULTIPART_THRESHOLD + 1, 2_500_000_000] {
            let parts = plan_parts(size);
            let total: u64 = parts.iter().map(|p| p.2).sum();
            assert_eq!(total, size);
            for (i, p) in parts.iter().enumerate() {
                assert_eq!(p.0 as usize, i + 1);
                let expect_off = if size > MULTIPART_THRESHOLD {
                    i as u64 * PART_SIZE
                } else {
                    0
                };
                assert_eq!(p.1, expect_off);
            }
        }
    }

    #[test]
    fn part_info_shape() {
        let v = part_info_json(&(1, 0, 41));
        assert_eq!(v["parallelHashCtx"]["partOffset"], 0);
        assert_eq!(v["partNumber"], 1);
        assert_eq!(v["partSize"], 41);
    }

    #[tokio::test]
    async fn sha256_of_known_bytes() {
        let p = std::env::temp_dir().join(format!(
            "wp-yidong-sha-{}-{}.txt",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        std::fs::write(&p, b"cmcc-upload-probe-2026-12-31\nhello world\n").unwrap();
        let h = sha256_file(&p).await.unwrap();
        assert_eq!(
            h,
            "ffcfbedf08df328c2cba0ab42a98e78f754585e26b669469006d4e96d02a5878"
        );
        let _ = std::fs::remove_file(&p);
    }
}
