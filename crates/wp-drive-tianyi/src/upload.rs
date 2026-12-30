//! 天翼云盘上传。
//!
//! 协议还原自网页上传器（`chunk-common.f9b44834.js` 的 `uploader` 组件与 `d7c5` 请求助手），
//! 真机验证到 **`initMultiUpload` 请求签名被服务端接受**（返回业务错误
//! `InsufficientStorageSpace`，测试账号个人空间已超配额，见 docs 验证记录）。
//!
//! 流程：
//!
//! 1. `GET /api/security/generateRsaKey.action` → `{pubKey(DER base64), pkId, expire}`；
//! 2. `GET /api/portal/v2/getUserBriefInfo.action` → `sessionKey`；
//! 3. 计算整文件 MD5（小写 hex，`uniqueIdentifier`）与每个 10MB 分片的 MD5（大写 hex，
//!    base64 原始 16 字节用于 `partInfo`）；`sliceMd5`：单分片 = 整文件 MD5，多分片 =
//!    `md5("分片MD5\n分片MD5...")`（分片 MD5 大写 hex 拼接，结果小写 hex）；
//! 4. `GET https://upload.cloud.189.cn/person/initMultiUpload?params=<AES>`：
//!    `{parentFolderId, fileName(encodeURIComponent), fileSize, sliceSize:10485760,
//!      [fileMd5, sliceMd5] 或 lazyCheck=1}` → `{code:"SUCCESS", data:{uploadFileId, fileDataExists?}}`；
//! 5. `GET /person/getUploadedPartsInfo` `{uploadFileId}` → `data.uploadedPartList`（逗号分隔，断点续传）；
//! 6. 对每个未上传分片：`GET /person/getMultiUploadUrls` `{uploadFileId, partInfo:"<n>-<base64>"}`
//!    → `uploadUrls.partNumber_<n>.{requestURL, requestHeader}`，再 `PUT requestURL`（请求头由
//!    `requestHeader` 以 `k=v&k=v` 给出，带 `&` 需按 JS 逻辑切分；只用第一个 `=` 分界）；
//! 7. `GET /person/commitMultiUploadFile` `{uploadFileId, lazyCheck, fileMd5, sliceMd5}`
//!    → `{code:"SUCCESS", file:{userFileId,...}}`；
//! 8. 上传后重新列目标目录拿到真实条目（大小/修改时间以服务端为准）。
//!
//! 上传请求签名（见 [`crate::api::build_upload_request`]）：
//! `d` = 16~32 位随机 hex，AES-ECB-PKCS7(key=d[..16]) 加密 `k=v&...`；`Signature` =
//! `HMAC-SHA1(key=d, "SessionKey=..&Operate=GET&RequestURI=..&Date=..&params=<AES hex>")`；
//! `EncryptionText` = `RSA-PKCS1v15(pubKey, d)` base64；头带 `SessionKey`/`Signature`/
//! `X-Request-Date`/`X-Request-ID`/`EncryptionText`/`PkId`。
//!
//! 同名策略：同名目录 → 报错；同名文件且大小 + MD5 相同 → 直接复用；否则先将旧文件移入
//! 回收站再上传（与移动/联通适配器一致；因配额限制该分支未真机验证）。

use crate::api::{vstr, Api};
use crate::files;
use crate::TianyiDrive;
use base64::Engine;
use md5::{Digest, Md5};
use serde_json::{json, Value};
use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

/// 分片大小（网页 `D = 10 * f.MB`）。
pub(crate) const CHUNK_SIZE: u64 = 10 * 1024 * 1024;

/// 一个上传分片：`(partNumber 从 1 开始, offset, len)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub part: u32,
    pub offset: u64,
    pub len: u64,
}

/// 规划分片：`chunks = max(1, ceil(size / 10MB))`；0 字节文件也按 1 个空分片处理。
pub(crate) fn plan_chunks(size: u64) -> Vec<Chunk> {
    let n = if size == 0 {
        1
    } else {
        (size + CHUNK_SIZE - 1) / CHUNK_SIZE
    };
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let off = i * CHUNK_SIZE;
        let len = if off >= size { 0 } else { (size - off).min(CHUNK_SIZE) };
        out.push(Chunk {
            part: i as u32 + 1,
            offset: off,
            len,
        });
    }
    out
}

/// 分片 base64（`CryptoJS.enc.Base64.stringify(CryptoJS.enc.Hex.parse(c))`，即原始 16 字节 md5）。
pub(crate) fn chunk_md5_b64(md5_upper_hex: &str) -> Option<String> {
    let bytes = hex_decode(md5_upper_hex)?;
    if bytes.len() != 16 {
        return None;
    }
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let t = s.trim();
    if t.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(t.len() / 2);
    for i in (0..t.len()).step_by(2) {
        out.push(u8::from_str_radix(&t[i..i + 2], 16).ok()?);
    }
    Some(out)
}

/// 分片 MD5 全是小写 hex（`md5_hex`），转大写用于 `sliceMd5` 拼接与 `partInfo` 无关。
#[allow(dead_code)]
pub(crate) fn chunk_md5_upper_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    format!("{:x}", h.finalize()).to_ascii_uppercase()
}

/// 整文件 MD5（小写 hex）——`uniqueIdentifier`。
#[allow(dead_code)]
pub(crate) fn full_md5_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

/// 多分片 `sliceMd5`：`md5(分片MD5大写hex 用 \n 连接)`（小写 hex）。
pub(crate) fn slice_md5_multi(chunk_md5_upper: &[String], full_md5_lower: &str) -> String {
    if chunk_md5_upper.len() <= 1 {
        return full_md5_lower.to_string();
    }
    let joined = chunk_md5_upper.join("\n");
    let mut h = Md5::new();
    h.update(joined.as_bytes());
    format!("{:x}", h.finalize())
}

/// 对齐 JS `encodeURIComponent`（保留 `A-Za-z0-9-_.!~*'()`，其余 UTF-8 字节 `%XX` 大写）。
pub(crate) fn encode_uri_component(s: &str) -> String {
    const KEEP: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.!~*'()";
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        if KEEP.contains(b) {
            out.push(*b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

/// 构造 `initMultiUpload` 的参数字段（顺序与网页一致，便于对照抓包）。
pub(crate) fn init_form(
    parent_folder_id: &str,
    file_name: &str,
    size: u64,
    chunks: usize,
    full_md5_lower: &str,
    slice_md5: &str,
) -> Vec<(String, String)> {
    let mut data: Vec<(String, String)> = vec![
        ("parentFolderId".to_string(), parent_folder_id.to_string()),
        ("fileName".to_string(), encode_uri_component(file_name)),
        ("fileSize".to_string(), size.to_string()),
        ("sliceSize".to_string(), CHUNK_SIZE.to_string()),
    ];
    if chunks <= 1 {
        data.push(("fileMd5".to_string(), full_md5_lower.to_string()));
        data.push(("sliceMd5".to_string(), slice_md5.to_string()));
    } else {
        data.push(("lazyCheck".to_string(), "1".to_string()));
    }
    data
}

/// 上传前计算文件哈希：返回 `(full_md5_lower, slice_md5, chunk_md5_upper)`。
pub(crate) async fn hash_file(path: &Path, size: u64) -> Result<(String, String, Vec<String>)> {
    let chunks = plan_chunks(size);
    let mut f = tokio::fs::File::open(path).await?;
    let mut full = Md5::new();
    let mut chunk_hexes: Vec<String> = Vec::with_capacity(chunks.len());
    let mut buf = vec![0u8; 1024 * 1024];
    for c in &chunks {
        let mut left = c.len;
        let mut chunk = Md5::new();
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            let n = f.read(&mut buf[..want]).await?;
            if n == 0 {
                return Err(Error::other(format!(
                    "读取本地文件时提前结束（期望 {} 字节，分片 {} 还差 {left} 字节）",
                    size, c.part
                )));
            }
            full.update(&buf[..n]);
            chunk.update(&buf[..n]);
            left -= n as u64;
        }
        chunk_hexes.push(format!("{:x}", chunk.finalize()).to_ascii_uppercase());
    }
    let full_hex = format!("{:x}", full.finalize());
    let slice = slice_md5_multi(&chunk_hexes, &full_hex);
    Ok((full_hex, slice, chunk_hexes))
}

/// 读一个分片的字节。
async fn read_chunk(f: &mut tokio::fs::File, c: Chunk) -> Result<Vec<u8>> {
    f.seek(SeekFrom::Start(c.offset)).await?;
    let mut buf = vec![0u8; c.len as usize];
    if c.len > 0 {
        f.read_exact(&mut buf).await?;
    }
    Ok(buf)
}

/// 解析 `uploadedPartList`（`"1,2"`）为已上传分片号集合。
pub(crate) fn parse_uploaded_parts(v: &Value) -> Vec<u32> {
    let raw = vstr(v.pointer("/data/uploadedPartList"));
    raw.split(',')
        .filter_map(|s| s.trim().parse::<u32>().ok())
        .collect()
}

/// 从 `getMultiUploadUrls` 响应里取指定分片的 `(requestURL, requestHeader)`。
pub(crate) fn pick_upload_url(v: &Value, part: u32) -> Option<(String, String)> {
    let urls = v.get("uploadUrls")?;
    let item = urls.get(format!("partNumber_{part}"))?;
    let url = vstr(item.get("requestURL"));
    let header = vstr(item.get("requestHeader"));
    if url.is_empty() {
        return None;
    }
    Some((url, header))
}

/// 上传一个本地文件到 `remote_dir`。
pub(crate) async fn upload(
    drive: &TianyiDrive,
    local: &Path,
    remote_dir: &str,
    opts: &UploadOptions,
    mut progress: ProgressFn,
) -> Result<RemoteEntry> {
    let meta = tokio::fs::metadata(local).await.map_err(|e| {
        Error::other(format!("无法读取本地文件 {}：{e}", local.display()))
    })?;
    if !meta.is_file() {
        return Err(Error::other(format!("{} 不是普通文件，不能上传", local.display())));
    }
    let size = meta.len();
    let local_name = local
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unnamed")
        .to_string();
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
    let api: &Api = &drive.api;
    if !api.has_login() {
        return Err(Error::auth("天翼云盘未登录：请先登录后再上传"));
    }
    let dir_path = norm_path(remote_dir);
    let dir_id = files::resolve_dir_id(drive, &dir_path).await?;

    // 先回报一次 0 进度（取消检查），再做哈希。
    if !progress(0, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }
    let chunks = plan_chunks(size);
    let (full_md5, slice_md5, chunk_hexes) = hash_file(local, size).await?;

    // 同名处理：目录同名报错；文件同内容复用；不同内容移入回收站后上传。
    let existing = files::list(drive, &dir_path)
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|e| e.name == file_name);
    if let Some(e) = &existing {
        if e.is_dir {
            return Err(Error::other(format!(
                "目标目录已存在同名文件夹：{file_name}，不能覆盖为文件"
            )));
        }
        let same = e.size == size
            && e.raw
                .as_ref()
                .map(|r| vstr(r.get("md5")).eq_ignore_ascii_case(&full_md5))
                .unwrap_or(false);
        if same {
            return Ok(e.clone());
        }
        let old_path = e.path.clone();
        let rep = files::delete(drive, std::slice::from_ref(&old_path)).await?;
        if rep.failed > 0 {
            return Err(Error::other(format!(
                "覆盖上传前无法移除同名旧文件 {old_path}：{}",
                rep.errors.join("；")
            )));
        }
    }

    // 1) 初始化上传，拿 uploadFileId。
    let init_data = init_form(&dir_id, &file_name, size, chunks.len(), &full_md5, &slice_md5);
    let init = api.upload_request("/person/initMultiUpload", &init_data).await?;
    let mut upload_file_id = vstr(init.pointer("/data/uploadFileId"));
    if upload_file_id.is_empty() {
        return Err(Error::other(format!(
            "天翼云盘上传初始化未返回 uploadFileId：{}",
            wp_core::util::ellipsis(&init.to_string(), 200)
        )));
    }
    let mut file_exists = init
        .pointer("/data/fileDataExists")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // 2) 查询已上传分片（断点续传）；异常时按网页逻辑重试初始化一次。
    let mut uploaded_parts: Vec<u32> = Vec::new();
    for attempt in 0..2 {
        let r = api
            .upload_request(
                "/person/getUploadedPartsInfo",
                &[("uploadFileId".to_string(), upload_file_id.clone())],
            )
            .await;
        match r {
            Ok(v) => {
                uploaded_parts = parse_uploaded_parts(&v);
                break;
            }
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("FileDoesExist") {
                    file_exists = true;
                    break;
                }
                if msg.contains("InvalidUploadFileId") && attempt == 0 {
                    let init2 = api.upload_request("/person/initMultiUpload", &init_data).await?;
                    let id2 = vstr(init2.pointer("/data/uploadFileId"));
                    if id2.is_empty() {
                        return Err(Error::other("天翼云盘重新初始化上传失败：未返回 uploadFileId"));
                    }
                    upload_file_id = id2;
                    file_exists = init2
                        .pointer("/data/fileDataExists")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    continue;
                }
                return Err(e);
            }
        }
    }

    // 3) 逐分片上传（顺序；已上传分片跳过）。
    let mut done_bytes: u64 = chunks
        .iter()
        .filter(|c| file_exists || uploaded_parts.contains(&c.part))
        .map(|c| c.len)
        .sum();
    if !progress(done_bytes.min(size), size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }
    if !file_exists {
        let mut f = tokio::fs::File::open(local).await?;
        for (idx, c) in chunks.iter().enumerate() {
            if uploaded_parts.contains(&c.part) {
                continue;
            }
            let md5_upper = chunk_hexes.get(idx).cloned().unwrap_or_default();
            let b64 = chunk_md5_b64(&md5_upper)
                .ok_or_else(|| Error::other("上传分片 MD5 计算异常"))?;
            let part_info = format!("{}-{}", c.part, b64);
            let url_resp = api
                .upload_request(
                    "/person/getMultiUploadUrls",
                    &[
                        ("uploadFileId".to_string(), upload_file_id.clone()),
                        ("partInfo".to_string(), part_info),
                    ],
                )
                .await?;
            let (request_url, request_header) = pick_upload_url(&url_resp, c.part)
                .ok_or_else(|| {
                    Error::other(format!(
                        "天翼云盘未返回第 {} 个分片的上传地址：{}",
                        c.part,
                        wp_core::util::ellipsis(&url_resp.to_string(), 200)
                    ))
                })?;
            let body = read_chunk(&mut f, *c).await?;
            api.upload_put(&request_url, &request_header, body).await?;
            done_bytes = (done_bytes + c.len).min(size);
            if !progress(done_bytes, size) {
                return Err(Error::Canceled("用户取消上传".into()));
            }
        }
    }

    // 4) 提交（秒传/分片上传完成都走同一提交接口）。
    let mut commit_data: Vec<(String, String)> = vec![
        ("uploadFileId".to_string(), upload_file_id.clone()),
        (
            "lazyCheck".to_string(),
            if chunks.len() > 1 { "1".to_string() } else { "0".to_string() },
        ),
        ("fileMd5".to_string(), full_md5.clone()),
        ("sliceMd5".to_string(), slice_md5.clone()),
    ];
    if existing.is_some() {
        // 同名覆盖（旧文件已进回收站）：opertype=3 与原网页「覆盖上传」一致
        commit_data.push(("opertype".to_string(), "3".to_string()));
    }
    let commit = api
        .upload_request("/person/commitMultiUploadFile", &commit_data)
        .await?;

    // 5) 以服务端目录为准解析最终条目。
    drive.clear_cache();
    let entry = match files::list(drive, &dir_path).await {
        Ok(list) => list.into_iter().find(|e| e.name == file_name),
        Err(_) => None,
    };
    if let Some(e) = entry {
        return Ok(e);
    }
    // 兜底：用提交响应或已知信息构造条目
    let file = commit.get("file").cloned().unwrap_or(Value::Null);
    let id = {
        let a = vstr(file.get("userFileId"));
        if a.is_empty() {
            vstr(file.get("fileId"))
        } else {
            a
        }
    };
    let mut e = RemoteEntry::file(&file_name, join_path(&dir_path, &file_name), size);
    e.id = id;
    e.raw = Some(json!({"commit": file, "fallback": true}));
    drive.cache_put(&e.path, e.clone());
    drive.cache_put_id_path(&e.id, &e.path);
    Ok(e)
}

/// 计算 `sliceMd5` 的公开辅助（测试/文档用）。
#[allow(dead_code)]
pub(crate) fn slice_md5_for(chunk_hexes_upper: &[String], full_md5_lower: &str) -> String {
    slice_md5_multi(chunk_hexes_upper, full_md5_lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_planning_single_and_multi() {
        assert_eq!(
            plan_chunks(0),
            vec![Chunk { part: 1, offset: 0, len: 0 }]
        );
        assert_eq!(
            plan_chunks(5),
            vec![Chunk { part: 1, offset: 0, len: 5 }]
        );
        assert_eq!(
            plan_chunks(CHUNK_SIZE),
            vec![Chunk { part: 1, offset: 0, len: CHUNK_SIZE }]
        );
        let v = plan_chunks(CHUNK_SIZE + 1);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], Chunk { part: 1, offset: 0, len: CHUNK_SIZE });
        assert_eq!(v[1], Chunk { part: 2, offset: CHUNK_SIZE, len: 1 });
        let v = plan_chunks(3 * CHUNK_SIZE);
        assert_eq!(v.len(), 3);
        assert_eq!(v[2], Chunk { part: 3, offset: 2 * CHUNK_SIZE, len: CHUNK_SIZE });
    }

    #[test]
    fn md5_of_known_data() {
        // "hello" 的 MD5 是 5d41402abc4b2a76b9719d911017c592
        assert_eq!(full_md5_hex(b"hello"), "5d41402abc4b2a76b9719d911017c592");
        assert_eq!(chunk_md5_upper_hex(b"hello"), "5D41402ABC4B2A76B9719D911017C592");
        // 空文件 MD5 d41d8cd98f00b204e9800998ecf8427e
        assert_eq!(full_md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    }

    #[test]
    fn chunk_md5_base64_is_raw_digest() {
        let b = chunk_md5_b64("5D41402ABC4B2A76B9719D911017C592").unwrap();
        assert_eq!(b, "XUFAKrxLKna5cZ2REBfFkg==");
        assert_eq!(
            base64::engine::general_purpose::STANDARD.decode(&b).unwrap(),
            hex_decode("5d41402abc4b2a76b9719d911017c592").unwrap()
        );
        assert!(chunk_md5_b64("zz").is_none());
        assert!(chunk_md5_b64("abcd").is_none());
    }

    #[test]
    fn slice_md5_single_and_multi() {
        let h1 = "5D41402ABC4B2A76B9719D911017C592".to_string();
        let h2 = "9E107D9D372BB6826BD81D3542A419D6".to_string();
        // 单分片：sliceMd5 == 整文件 md5
        assert_eq!(slice_md5_multi(&[h1.clone()], "5d41402abc4b2a76b9719d911017c592"), "5d41402abc4b2a76b9719d911017c592");
        // 多分片：md5("H1\nH2")
        let joined = format!("{h1}\n{h2}");
        let mut m = Md5::new();
        m.update(joined.as_bytes());
        let expect = format!("{:x}", m.finalize());
        assert_eq!(slice_md5_multi(&[h1, h2], "ignored"), expect);
    }

    #[test]
    fn encode_uri_component_matches_js() {
        assert_eq!(encode_uri_component("a b.txt"), "a%20b.txt");
        assert_eq!(encode_uri_component("A-Z_a.z~*'()!"), "A-Z_a.z~*'()!");
        assert_eq!(encode_uri_component("中文.txt"), "%E4%B8%AD%E6%96%87.txt");
        assert_eq!(encode_uri_component("a+b&c=d"), "a%2Bb%26c%3Dd");
    }

    #[test]
    fn init_form_single_chunk_includes_md5_fields() {
        let data = init_form("-11", "a.txt", 5, 1, "5d41402abc4b2a76b9719d911017c592", "5d41402abc4b2a76b9719d911017c592");
        let get = |k: &str| data.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("parentFolderId").as_deref(), Some("-11"));
        assert_eq!(get("fileName").as_deref(), Some("a.txt"));
        assert_eq!(get("fileSize").as_deref(), Some("5"));
        assert_eq!(get("sliceSize").as_deref(), Some("10485760"));
        assert_eq!(get("fileMd5").as_deref(), Some("5d41402abc4b2a76b9719d911017c592"));
        assert!(get("lazyCheck").is_none());
        // 中文名会被 percent-encode
        let data = init_form("-11", "中文.txt", 0, 1, "x", "x");
        assert_eq!(
            data.iter().find(|(k, _)| k == "fileName").map(|(_, v)| v.as_str()),
            Some("%E4%B8%AD%E6%96%87.txt")
        );
    }

    #[test]
    fn init_form_multi_chunk_uses_lazy_check() {
        let data = init_form("-11", "big.bin", 20 * 1024 * 1024, 2, "x", "y");
        let get = |k: &str| data.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("lazyCheck").as_deref(), Some("1"));
        assert!(get("fileMd5").is_none());
        assert!(get("sliceMd5").is_none());
    }

    #[test]
    fn parse_uploaded_parts_and_upload_urls() {
        let v = json!({"code":"SUCCESS","data":{"uploadedPartList":"1,3"}});
        assert_eq!(parse_uploaded_parts(&v), vec![1, 3]);
        let empty = json!({"code":"SUCCESS","data":{}});
        assert!(parse_uploaded_parts(&empty).is_empty());
        let urls = json!({"code":"SUCCESS","uploadUrls":{"partNumber_1":{"requestURL":"https://up/x","requestHeader":"a=b&c=d"}}});
        assert_eq!(pick_upload_url(&urls, 1), Some(("https://up/x".into(), "a=b&c=d".into())));
        assert_eq!(pick_upload_url(&urls, 2), None);
        assert_eq!(pick_upload_url(&json!({}), 1), None);
    }

    #[test]
    fn hash_file_matches_manual() {
        let dir = std::env::temp_dir().join(format!(
            "wp-tianyi-hash-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("hello.txt");
        std::fs::write(&p, b"hello").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (full, slice, chunks) = rt.block_on(hash_file(&p, 5)).unwrap();
        assert_eq!(full, "5d41402abc4b2a76b9719d911017c592");
        assert_eq!(slice, full);
        assert_eq!(chunks, vec!["5D41402ABC4B2A76B9719D911017C592".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uploaded_bytes_accounting() {
        // 断点续传：已上传分片计入进度，避免重新上传
        let chunks = plan_chunks(20 * 1024 * 1024);
        let uploaded = vec![1u32];
        let done: u64 = chunks.iter().filter(|c| uploaded.contains(&c.part)).map(|c| c.len).sum();
        assert_eq!(done, CHUNK_SIZE);
    }
}
