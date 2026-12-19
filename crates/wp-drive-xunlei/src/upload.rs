//! 迅雷云盘上传：gcid 秒传/上传任务 + S3 兼容对象上传。

use crate::api::{data_of, field_str};
use crate::files;
use crate::s3::{self, S3Params};
use crate::XunleiDrive;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::{Error, Result};

const MIN_PART_SIZE: u64 = 5 * 1024 * 1024;
const DEFAULT_PART_SIZE: u64 = 8 * 1024 * 1024;

fn hex_upper(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02X}");
    }
    out
}

/// 迅雷 gcid：按块算 SHA1，再把这些 SHA1 的原始字节拼起来算一次 SHA1。
///
/// 分块大小：从 256 KiB 起，文件大小 / 块大小 > 512 时翻倍，最大 2 MiB。
pub(crate) async fn compute_gcid(
    path: &Path,
    size: u64,
    progress: &mut ProgressFn,
) -> Result<String> {
    let mut block_size: u64 = 0x40000;
    while size / block_size > 0x200 && block_size < 0x200000 {
        block_size <<= 1;
    }
    let mut file = tokio::fs::File::open(path).await?;
    let mut outer = Sha1::new();
    let mut done = 0u64;
    if !progress(0, size) {
        return Err(Error::Canceled("上传已取消（计算 gcid）".into()));
    }
    while done < size {
        let n = std::cmp::min(block_size, size - done) as usize;
        let mut buf = vec![0u8; n];
        file.seek(std::io::SeekFrom::Start(done)).await?;
        file.read_exact(&mut buf).await?;
        let inner = Sha1::digest(&buf);
        outer.update(inner);
        done += n as u64;
    }
    Ok(hex_upper(&outer.finalize()))
}

fn s3_params(root: &Value) -> Option<S3Params> {
    let params = root
        .get("resumable")
        .and_then(|r| r.get("params"))
        .or_else(|| root.get("params"))?;
    if !params.is_object() {
        return None;
    }
    let endpoint = field_str(params, &["endpoint"])?;
    let bucket = field_str(params, &["bucket"])?;
    let key = field_str(params, &["key"])?;
    let access_key_id = field_str(params, &["access_key_id", "accessKeyId"])?;
    let access_key_secret = field_str(params, &["access_key_secret", "accessKeySecret"])?;
    let security_token =
        field_str(params, &["security_token", "securityToken"]).unwrap_or_default();
    Some(S3Params {
        endpoint,
        bucket,
        key,
        access_key_id,
        access_key_secret,
        security_token,
    })
}

fn choose_part_size(size: u64, requested: u64) -> u64 {
    let mut part = if requested > 0 {
        requested.max(MIN_PART_SIZE)
    } else {
        DEFAULT_PART_SIZE
    };
    // 最多 10000 片；确保片大小足够。
    while size > part.saturating_mul(10_000) {
        part = part.saturating_mul(2);
    }
    part
}

pub async fn upload(
    drive: &XunleiDrive,
    local: &Path,
    remote_dir: &str,
    opts: &UploadOptions,
    mut progress: ProgressFn,
) -> Result<RemoteEntry> {
    let meta = tokio::fs::metadata(local).await?;
    if !meta.is_file() {
        return Err(Error::other("只能上传普通文件"));
    }
    let size = meta.len();
    if size == 0 {
        return Err(Error::other("迅雷云盘暂不支持上传 0 字节空文件"));
    }
    let file_name = opts
        .rename_to
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            local
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
        })
        .ok_or_else(|| Error::other("无法确定上传文件名"))?;
    let file_name = file_name.trim().to_string();
    if file_name.is_empty() || file_name.contains('/') {
        return Err(Error::other("上传文件名不能为空或包含 /"));
    }
    let parent = files::ensure_dir(drive, remote_dir).await?;
    if !parent.is_dir {
        return Err(Error::other(format!("目标不是目录：{}", parent.path)));
    }

    let gcid = compute_gcid(local, size, &mut progress).await?;
    let body = json!({
        "kind": "drive#file",
        "parent_id": parent.id,
        "name": file_name,
        "size": size,
        "hash": gcid,
        "upload_type": "UPLOAD_TYPE_RESUMABLE",
        "space": "",
    });
    let v = drive
        .api
        .post("/drive/v1/files", body, "POST:/drive/v1/files")
        .await?;
    let root = data_of(&v);
    let upload_type = root.get("upload_type").and_then(Value::as_str).unwrap_or("");
    let mut file_id = field_str(root, &["id"]).unwrap_or_default();
    if file_id.is_empty() {
        if let Some(f) = root.get("file") {
            file_id = field_str(f, &["id"]).unwrap_or_default();
        }
    }
    if let Some(params) = s3_params(root) {
        let part_size = choose_part_size(size, opts.chunk_size);
        s3::upload_file(drive, &params, local, size, part_size, &mut progress).await?;
    } else if upload_type != "UPLOAD_TYPE_INSTANT" && file_id.is_empty() {
        return Err(Error::other(format!(
            "迅雷上传接口未返回可上传参数（upload_type={upload_type}）：{}",
            crate::api::snippet(&v.to_string(), 300)
        )));
    }

    drive.clear_cache();
    // 上传完成后文件可能秒级才可见；轮询父目录按文件名找。
    let mut last_err = None;
    for attempt in 0..10 {
        match files::list_raw(drive, &parent.id).await {
            Ok(raws) => {
                for raw in raws {
                    if raw.get("name").and_then(Value::as_str) != Some(file_name.as_str()) {
                        continue;
                    }
                    if let Some(entry) = files::map_entry(&raw, &parent.path) {
                        drive
                            .cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .put_path(&entry.path, entry.clone());
                        return Ok(entry);
                    }
                }
                if attempt < 9 {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
            Err(e) => {
                last_err = Some(e);
                if attempt < 9 {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
        }
    }
    // 列表还没可见但预创建已返回 id：返回一个可用的条目，后续操作按 id/路径走。
    if !file_id.is_empty() {
        let mut entry = RemoteEntry::file(&file_name, format!("{}/{}", parent.path.trim_end_matches('/'), file_name), size);
        entry.id = file_id;
        drive
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put_path(&entry.path, entry.clone());
        return Ok(entry);
    }
    Err(last_err.unwrap_or_else(|| Error::other(format!("上传后未在目标目录找到文件：{file_name}"))))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn block_size_matches_protocol() {
        // 256KiB 起；文件大小 / 块大小 > 512 时翻倍，最大 2MiB。
        fn bs(size: u64) -> u64 {
            let mut b = 0x40000u64;
            while size / b > 0x200 && b < 0x200000 {
                b <<= 1;
            }
            b
        }
        assert_eq!(bs(1), 0x40000);
        assert_eq!(bs(0x40000 * 512), 0x40000);
        assert_eq!(bs(0x40000 * 513), 0x80000);
        assert_eq!(bs(u64::MAX / 4), 0x200000);
    }

    #[test]
    fn gcid_matches_known_small_file() {
        let dir = std::env::temp_dir().join(format!("wp-xunlei-gcid-{}", wp_core::util::random_hex(8)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.bin");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(b"hello xunlei")
            .unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut progress: ProgressFn = Box::new(|_, _| true);
        let gcid = rt.block_on(compute_gcid(&path, 12, &mut progress)).unwrap();
        // SHA1("hello xunlei")（单块时外层是 SHA1(20字节digest)）
        use sha1::Digest;
        let inner = Sha1::digest(b"hello xunlei");
        let expected = hex_upper(&Sha1::digest(inner));
        assert_eq!(gcid, expected);
        assert_eq!(gcid.len(), 40);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s3_params_parse() {
        let v = serde_json::json!({
            "upload_type": "UPLOAD_TYPE_RESUMABLE",
            "resumable": {"params": {
                "endpoint":"bucket.s3.example.com","bucket":"bucket","key":"uploads/a",
                "access_key_id":"ak","access_key_secret":"sk","security_token":"st"
            }}
        });
        let p = s3_params(data_of(&v)).unwrap();
        assert_eq!(p.bucket, "bucket");
        assert_eq!(p.access_key_id, "ak");
        assert_eq!(p.security_token, "st");
    }
}
