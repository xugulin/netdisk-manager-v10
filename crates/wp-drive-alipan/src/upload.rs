//! 阿里云盘上传。
//!
//! 协议逆向自网页端 drive 6.8.12（`UploadTask` / `getCreateFileRequest`）：
//!
//! 1. **哈希与 proof**：整文件 SHA1（小写 hex）作为 `content_hash`（`content_hash_name:"sha1"`）；
//!    `proof_code` = base64(文件从 `offset` 起的 ≤8 字节)，其中
//!    `offset = u64::from_str_radix(md5(access_token)[..16], 16) % size`（网页端
//!    `new BigNumber("0x"+md5(token).slice(0,16)).mod(size)`，字节不足 8 时取到文件尾；
//!    真机验证：服务端按 MD5 算出的 range 校验，SHA1 会 `InvalidRapidProof`）；
//!    `proof_version:"v1"`；
//! 2. **初始化**：`POST /adrive/v2/file/createWithFolders`
//!    `{drive_id, parent_file_id, name, type:"file", check_name_mode:"refuse", size,
//!      part_info_list:[{part_number:1..min(20,n)}], content_hash, content_hash_name:"sha1",
//!      proof_code, proof_version:"v1", create_scene:"", device_name:""}`
//!    → `{file_id, upload_id, rapid_upload, part_info_list:[{part_number, upload_url}]}`；
//!    `rapid_upload=true` 即秒传成功（不再 PUT/complete）；
//! 3. **续取上传地址**：`POST /v2/file/get_upload_url {drive_id, upload_id, file_id,
//!    part_info_list:[{part_number}]}`（每批 20 片）；
//! 4. **分片 PUT**：`PUT <upload_url>`，**`Content-Type` 必须是单个空格 `" "`**
//!    （网页端 `xhr.setRequestHeader("Content-Type", " ")`；传 `application/octet-stream`
//!    会 `403 SignatureDoesNotMatch`，真机已验证）；HTTP 200 或 **409**（分片已存在）均视为成功；
//! 5. **完成**：`POST /v2/file/complete {drive_id, upload_id, file_id}` → 文件条目。
//!
//! 分片规则（网页端 `chunkSize` 计算）：`r = 10MiB` 向上对齐 64 字节（即 10485824），
//! 若 `ceil(size/r) >= 1000` 则 `r = ceil(size/1000)` 向上对齐 64 字节；0 字节文件 0 分片。
//!
//! 同名策略：同目录同名文件内容相同（SHA1+size）→ 直接复用；不同内容 → 先移入回收站再
//! 上传，保持原名；同名目录存在 → 明确报错。

use crate::api::{snippet, vstr, API_BASE};
use crate::files;
use crate::AlipanDrive;
use base64::Engine;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

/// 网页端分片计算的基础块大小（10 MiB）。
pub(crate) const BASE_CHUNK: u64 = 10 * 1024 * 1024;
/// 网页端单文件最多分片数（超出后增大分片）。
pub(crate) const MAX_CHUNKS: u64 = 1000;
/// create / get_upload_url 单批 part_info_list 数量（网页端 `slice(0,20)`）。
pub(crate) const PARTS_PER_BATCH: usize = 20;

/// 一个上传分片：`(part_number, offset, len)`。
pub(crate) type Part = (u32, u64, u64);

/// 按网页端算法算分片大小：10MiB 向上对齐 64 字节；若分片数 ≥1000 则重算。
pub(crate) fn chunk_size_for(size: u64) -> u64 {
    let mut r = BASE_CHUNK;
    r += 64 - r % 64;
    if size == 0 {
        return r;
    }
    let n = size.div_ceil(r);
    if n >= MAX_CHUNKS {
        r = size.div_ceil(MAX_CHUNKS);
        r += 64 - r % 64;
    }
    r
}

/// 规划分片（0 字节 → 0 片；否则按 [`chunk_size_for`] 均分）。
pub(crate) fn plan_parts(size: u64) -> Vec<Part> {
    if size == 0 {
        return Vec::new();
    }
    let cs = chunk_size_for(size);
    let n = size.div_ceil(cs);
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let off = i * cs;
        let len = if i + 1 == n { size - off } else { cs };
        out.push((i as u32 + 1, off, len));
    }
    out
}

/// 基于自定义 chunk_size 规划分片（0 字节 → 0 片）。
pub(crate) fn plan_parts_with(size: u64, chunk_size: u64) -> Vec<Part> {
    if size == 0 {
        return Vec::new();
    }
    let cs = chunk_size.max(1);
    let n = size.div_ceil(cs);
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let off = i * cs;
        let len = if i + 1 == n { size - off } else { cs };
        out.push((i as u32 + 1, off, len));
    }
    out
}

fn part_info_json(num: u32) -> Value {
    json!({ "part_number": num })
}

/// 流式计算文件 SHA1（1MiB 缓冲，小写 hex）。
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
    Ok(format!("{:x}", hasher.finalize()))
}

/// 计算 proof 偏移：`offset = u64(md5(access_token)[..16]) % size`，取 [offset, offset+8) 字节 base64。
///
/// 网页端 `new BigNumber("0x"+md5(token).slice(0,16)).mod(size)`；真机验证服务端按
/// MD5 计算 range（SHA1 会 `InvalidRapidProof`）。
pub(crate) fn proof_offset(access_token: &str, size: u64) -> u64 {
    if size == 0 {
        return 0;
    }
    let hex = wp_net::crypto::md5_hex(access_token.as_bytes());
    let head = &hex[..16.min(hex.len())];
    let v = u64::from_str_radix(head, 16).unwrap_or(0);
    v % size
}

/// 从文件读出 proof_code（`offset` 处 ≤8 字节的 base64；0 字节文件为空串）。
pub(crate) async fn proof_code(path: &Path, access_token: &str, size: u64) -> Result<String> {
    if size == 0 {
        return Ok(String::new());
    }
    let offset = proof_offset(access_token, size);
    let len = (size - offset).min(8) as usize;
    let mut f = tokio::fs::File::open(path).await?;
    f.seek(SeekFrom::Start(offset)).await?;
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf).await?;
    Ok(base64::engine::general_purpose::STANDARD.encode(&buf))
}

fn entry_from_upload_data(
    drive: &AlipanDrive,
    data: &Value,
    dir_path: &str,
    fallback_name: &str,
    size: u64,
) -> RemoteEntry {
    let name = {
        let n = vstr(data.get("name"));
        if n.is_empty() {
            let n2 = vstr(data.get("file_name"));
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
        id: vstr(data.get("file_id")).or_nonempty(|| vstr(data.get("fileId"))),
        name: name.clone(),
        path: join_path(dir_path, &name),
        is_dir: false,
        size: data.get("size").and_then(Value::as_u64).unwrap_or(size),
        modified: files::parse_time(&vstr(data.get("updated_at"))),
        created: files::parse_time(&vstr(data.get("created_at"))),
        thumbnail: files::pick_thumbnail(data),
        raw: Some(data.clone()),
    };
    drive.cache_put(&e.path, e.clone());
    drive.cache_put_id_path(&e.id, &e.path);
    e
}

trait OrNonEmpty {
    fn or_nonempty<F: FnOnce() -> String>(self, f: F) -> String;
}
impl OrNonEmpty for String {
    fn or_nonempty<F: FnOnce() -> String>(self, f: F) -> String {
        if self.trim().is_empty() {
            f()
        } else {
            self
        }
    }
}

pub(crate) async fn upload(
    drive: &AlipanDrive,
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
    if s.access_token.trim().is_empty() {
        return Err(Error::auth("阿里云盘未登录：请先登录后再上传"));
    }
    drive.ensure_identity().await?;
    let drive_id = drive.api.snapshot().drive_id;
    let dir_path = norm_path(remote_dir);
    let dir_id = files::resolve_dir_id(drive, &dir_path).await?;

    // 先回报一次 0 进度（取消检查），再做哈希。
    if !progress(0, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }
    let hash = sha1_file(local).await?;

    // 同名处理：内容相同 → 直接复用；不同内容 → 覆盖（旧文件进回收站）。
    let before = files::list(drive, &dir_path).await.unwrap_or_default();
    if let Some(existing) = before.iter().find(|e| e.name == file_name) {
        if existing.is_dir {
            return Err(Error::other(format!(
                "目标目录已存在同名文件夹：{file_name}，不能覆盖为文件"
            )));
        }
        let same_hash = existing
            .raw
            .as_ref()
            .and_then(|r| r.get("content_hash"))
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

    let parts = if opts.chunk_size > 0 {
        plan_parts_with(size, opts.chunk_size)
    } else {
        plan_parts(size)
    };
    let first_batch = parts.len().min(PARTS_PER_BATCH);
    let proof = proof_code(local, &s.access_token, size).await?;
    let create_body = json!({
        "drive_id": drive_id,
        "parent_file_id": dir_id,
        "name": file_name,
        "type": "file",
        "check_name_mode": "refuse",
        "size": size,
        "create_scene": "",
        "device_name": "",
        "part_info_list": (0..first_batch).map(|i| part_info_json(parts[i].0)).collect::<Vec<_>>(),
        "content_hash": hash,
        "content_hash_name": "sha1",
        "proof_code": proof,
        "proof_version": "v1",
    });
    let data = drive
        .api
        .post(&format!("{API_BASE}/adrive/v2/file/createWithFolders"), &create_body)
        .await?;
    let rapid = data.get("rapid_upload").and_then(Value::as_bool).unwrap_or(false);
    if rapid {
        let e = entry_from_upload_data(drive, &data, &dir_path, &file_name, size);
        // 秒传后补一次详情（create 响应可能没有 name/thumbnail）；路径必须按目标目录拼，
        // 不能按根目录（`/v2/file/get` 不返回父目录路径）。
        let e = match fetch_entry(drive, &drive_id, &e.id, &dir_path).await {
            Ok(Some(full)) => {
                let mut full = full;
                if full.name.is_empty() {
                    full.name = file_name.clone();
                }
                full.path = join_path(&dir_path, &full.name);
                drive.cache_put(&full.path, full.clone());
                full
            }
            _ => e,
        };
        if !progress(size, size) {
            return Err(Error::Canceled("用户取消上传".into()));
        }
        drive.clear_cache();
        return Ok(e);
    }
    let file_id = vstr(data.get("file_id")).or_nonempty(|| vstr(data.get("fileId")));
    let upload_id = vstr(data.get("upload_id")).or_nonempty(|| vstr(data.get("uploadId")));
    if file_id.is_empty() {
        return Err(Error::other(format!(
            "阿里云盘上传初始化未返回 file_id：{}",
            snippet(&data.to_string())
        )));
    }

    // 收集各分片上传地址：create 返回首批；其余每 20 片用 get_upload_url 续取。
    let mut urls: Vec<Option<String>> = vec![None; parts.len()];
    fill_urls(&mut urls, &data);
    let mut start = first_batch;
    while start < parts.len() {
        if !upload_id.is_empty() && urls[start..].iter().any(|u| u.is_none()) {
            let end = (start + PARTS_PER_BATCH).min(parts.len());
            let infos: Vec<Value> = (start..end).map(|i| part_info_json(parts[i].0)).collect();
            let body = json!({
                "drive_id": drive_id,
                "upload_id": upload_id,
                "file_id": file_id,
                "part_info_list": infos,
            });
            let d = drive
                .api
                .post(&format!("{API_BASE}/v2/file/get_upload_url"), &body)
                .await?;
            fill_urls(&mut urls, &d);
        }
        start += PARTS_PER_BATCH;
    }
    let missing: Vec<usize> = urls
        .iter()
        .enumerate()
        .filter(|(_, u)| u.is_none())
        .map(|(i, _)| i + 1)
        .collect();
    if !missing.is_empty() {
        return Err(Error::other(format!(
            "阿里云盘未返回部分分片的上传地址（part {}）",
            missing
                .iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(",")
        )));
    }

    // 顺序 PUT 各分片（预签名 URL 不带业务头；200/409 均成功）。
    let mut file = tokio::fs::File::open(local).await?;
    let mut sent: u64 = 0;
    for (idx, (num, off, len)) in parts.iter().enumerate() {
        let url = urls[idx].clone().unwrap_or_default();
        let mut buf = vec![0u8; *len as usize];
        if *len > 0 {
            file.seek(SeekFrom::Start(*off)).await?;
            file.read_exact(&mut buf).await?;
        }
        // 网页端 `xhr.setRequestHeader("Content-Type", " ")`：必须是单个空格，否则 OSS
        // 预签名校验失败 `403 SignatureDoesNotMatch`（真机验证）。
        let resp = drive
            .http
            .put(&url)
            .header("Content-Type", " ")
            .body(buf)
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        if !((200..300).contains(&status) || status == 409) {
            let text = resp.text().await.unwrap_or_default();
            if status == 403 {
                return Err(Error::other(format!(
                    "阿里云盘上传地址已过期（分片 {num}，HTTP 403），请重试上传"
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
        "drive_id": drive_id,
        "upload_id": upload_id,
        "file_id": file_id,
    });
    let done = drive
        .api
        .post(&format!("{API_BASE}/v2/file/complete"), &complete_body)
        .await?;
    drive.clear_cache();
    if !progress(size, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }
    let mut entry = entry_from_upload_data(drive, &done, &dir_path, &file_name, size);
    if entry.name.is_empty() || entry.id.is_empty() {
        entry.name = file_name.clone();
        entry.id = file_id.clone();
        entry.path = join_path(&dir_path, &file_name);
    }
    Ok(entry)
}

fn fill_urls(urls: &mut [Option<String>], data: &Value) {
    if let Some(arr) = data
        .get("part_info_list")
        .or_else(|| data.get("part_info_list_list"))
        .and_then(Value::as_array)
    {
        for p in arr {
            let num = p.get("part_number").and_then(Value::as_u64).unwrap_or(0) as usize;
            let u = vstr(p.get("upload_url"));
            if num >= 1 && num <= urls.len() && !u.is_empty() {
                urls[num - 1] = Some(u);
            }
        }
    }
}

/// `POST /v2/file/get` 取条目详情（best-effort）；`dir_path` 为目标目录路径。
async fn fetch_entry(
    drive: &AlipanDrive,
    drive_id: &str,
    file_id: &str,
    dir_path: &str,
) -> Result<Option<RemoteEntry>> {
    if file_id.is_empty() {
        return Ok(None);
    }
    let body = json!({"drive_id": drive_id, "file_id": file_id});
    let data = drive
        .api
        .post(&format!("{API_BASE}/v2/file/get"), &body)
        .await?;
    if data.get("file_id").is_none() && data.get("fileId").is_none() {
        return Ok(None);
    }
    let e = files::entry_from_item(&data, dir_path);
    Ok(Some(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_size_aligns_to_64_and_scales() {
        // 10MiB 本身是 64 的倍数 → 向上再加 64（对齐网页端 `r += 64 - r % 64`）
        let cs = chunk_size_for(100);
        assert_eq!(cs, BASE_CHUNK + 64);
        assert_eq!(cs % 64, 0);
        // 小文件：1 片
        let p = plan_parts(41);
        assert_eq!(p, vec![(1, 0, 41)]);
        // 0 字节：0 片
        assert!(plan_parts(0).is_empty());
        // 稍大于 1 个分片 → 2 片
        let p = plan_parts(cs + 1);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0], (1, 0, cs));
        assert_eq!(p[1], (2, cs, 1));
        // 总长守恒
        for size in [0u64, 1, 41, 1_000_000, cs, cs + 1, 3 * cs + 7, 100_000_000] {
            let parts = plan_parts(size);
            let total: u64 = parts.iter().map(|p| p.2).sum();
            assert_eq!(total, size, "size={size}");
            for (i, (num, off, len)) in parts.iter().enumerate() {
                assert_eq!(*num as usize, i + 1);
                assert_eq!(*off, i as u64 * chunk_size_for(size));
                assert!(*len > 0);
            }
        }
    }

    #[test]
    fn chunk_size_scales_for_huge_files() {
        // 20 GiB：ceil(size / 10MiB) ≈ 2048 ≥ 1000 → chunk = ceil(size/1000) 对齐 64
        let size = 20u64 * 1024 * 1024 * 1024;
        let cs = chunk_size_for(size);
        assert!(cs > BASE_CHUNK + 64);
        assert_eq!(cs % 64, 0);
        let parts = plan_parts(size);
        assert_eq!(parts.len() as u64, size.div_ceil(cs));
        assert!(parts.len() <= 1001);
    }

    #[test]
    fn plan_parts_with_custom_chunk() {
        let p = plan_parts_with(10, 4);
        assert_eq!(p, vec![(1, 0, 4), (2, 4, 4), (3, 8, 2)]);
        assert!(plan_parts_with(0, 4).is_empty());
        // chunk_size=0 兜底为 1
        assert_eq!(plan_parts_with(3, 0).len(), 3);
    }

    #[test]
    fn part_info_shape() {
        assert_eq!(part_info_json(1), json!({"part_number": 1}));
        assert_eq!(part_info_json(20)["part_number"], 20);
    }

    #[test]
    fn proof_offset_and_code() {
        // 偏移由 md5(access_token) 前 16 hex 对 size 取模（真机：服务端 range 与 MD5 一致）
        let off = proof_offset("fake-token", 1000);
        let expect = u64::from_str_radix(&wp_net::crypto::md5_hex(b"fake-token")[..16], 16).unwrap() % 1000;
        assert_eq!(off, expect);
        assert!(off < 1000);
        // 与 sha1 派生值不同（回归：曾误用 sha1 → InvalidRapidProof）
        let sha = u64::from_str_radix(&wp_net::crypto::sha1_hex(b"fake-token")[..16], 16).unwrap() % 1000;
        assert_ne!(off, sha);
        // size=0 时偏移固定 0，无 proof
        assert_eq!(proof_offset("fake-token", 0), 0);
        // 短 token 也不 panic
        let _ = proof_offset("", 10);
    }

    #[tokio::test]
    async fn sha1_and_proof_of_known_bytes() {
        let p = std::env::temp_dir().join(format!(
            "wp-alipan-sha1-{}-{}.txt",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let data = b"alipan-upload-probe-2026\nhello world\n";
        std::fs::write(&p, data).unwrap();
        let h = sha1_file(&p).await.unwrap();
        assert_eq!(h, wp_net::crypto::sha1_hex(data));
        assert_eq!(h.len(), 40);
        // proof 读取：拿实际文件按 md5(token) 偏移校验 base64 解码后的字节
        let token = "fake-access-token";
        let proof = proof_code(&p, token, data.len() as u64).await.unwrap();
        let off = proof_offset(token, data.len() as u64) as usize;
        let end = (off + 8).min(data.len());
        let expect = base64::engine::general_purpose::STANDARD.encode(&data[off..end]);
        assert_eq!(proof, expect);
        // 0 字节文件 proof 为空串
        let empty = std::env::temp_dir().join(format!(
            "wp-alipan-empty-{}-{}.bin",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(proof_code(&empty, token, 0).await.unwrap(), "");
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&empty);
    }

    #[test]
    fn fill_urls_maps_by_part_number() {
        let mut urls = vec![None; 3];
        let data = json!({"part_info_list":[{"part_number":2,"upload_url":"https://u/2"},{"part_number":1,"upload_url":"https://u/1"}]});
        fill_urls(&mut urls, &data);
        assert_eq!(urls[0].as_deref(), Some("https://u/1"));
        assert_eq!(urls[1].as_deref(), Some("https://u/2"));
        assert!(urls[2].is_none());
        // 越界/空 URL 忽略
        let mut urls = vec![None; 1];
        fill_urls(&mut urls, &json!({"part_info_list":[{"part_number":5,"upload_url":"https://u/5"},{"part_number":1,"upload_url":""}]}));
        assert!(urls[0].is_none());
    }

    #[test]
    fn upload_entry_from_upload_data() {
        let dir = std::env::temp_dir().join(format!(
            "wp-alipan-upload-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let drive = crate::create(wp_drive::DriveInit {
            id: "alipan".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let _ = drive;
        // 直接构造（不经过 trait 对象）：用内部工厂创建实例
        let alipan = {
            let api_http = wp_net::client::build_client(wp_net::client::ClientOptions {
                user_agent: crate::api::WEB_UA.to_string(),
                timeout_secs: 10,
                connect_timeout_secs: 5,
                follow_redirects: false,
                no_proxy: true,
                http2: false,
            })
            .unwrap();
            crate::AlipanDrive {
                id: "alipan".into(),
                name: "阿里云盘".into(),
                api: crate::api::Api::new(dir.clone(), api_http),
                http: reqwest::Client::new(),
                cache: std::sync::Mutex::new(crate::files::PathCache::new(std::time::Duration::from_secs(20))),
            }
        };
        let e = entry_from_upload_data(
            &alipan,
            &json!({"file_id":"F9","name":"a.txt","size":12,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}),
            "/docs",
            "fallback.txt",
            12,
        );
        assert_eq!(e.id, "F9");
        assert_eq!(e.path, "/docs/a.txt");
        assert_eq!(e.name, "a.txt");
        assert!(e.created.is_some());
        assert_eq!(alipan.cache_get("/docs/a.txt").unwrap().id, "F9");
        let _ = std::fs::remove_dir_all(&dir);
    }

}
