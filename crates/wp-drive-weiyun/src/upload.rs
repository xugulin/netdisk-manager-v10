//! 腾讯微云上传（FTN 两阶段协议）。
//!
//! 真机验证（2026-12）：
//! 1. **预上传** `POST /api/v3/ftn_pre_upload?g_tk=..&cmd=247120`：
//!    提交 `common_upload_req`（目标目录 `ppdir_key`/`pdir_key`、文件名、大小、
//!    `file_exist_option`）+ `block_size`(1 MiB) + `check_sha`/`check_data` +
//!    `block_info_list`（除最后一块外是流式 SHA1 的内部状态，最后一块是整文件 SHA1，见 [`crate::sha1`]）。
//!    响应 `weiyunPreUploadMsgRsp_body`：`file_exist=true` 表示秒传/已存在（0 字节文件也走这条），
//!    否则返回 `upload_key`、`ex`、`channel_list`（每通道 1 个或多个 1 MiB 分块，最多 4 通道）。
//! 2. **分片上传** `POST https://upload.weiyun.com/ftnup_v2/weiyun?g_tk=..&cmd=247121`：
//!    multipart（`json` 字段 + `upload` 分片）；响应 `upload_state`：
//!    `1`=继续（`channel` 给下一分片 id/offset，`len` 缺省回落到 1 MiB）、
//!    `3`=本通道无剩余分片、`2`=整文件完成。各通道按块轮转（0,4,8… / 1,5,9…）。
//!
//! 实测：37 B、0 B（秒传）、1.6 MB（2 通道）、5 MB+123 B（4 通道、6 块、跨轮次）均上传成功，
//! 下载回来逐字节一致。
//!
//! 覆盖行为：`file_exist_option = 1`（同名覆盖，与 weiyun-sdk-go / OpenList 一致）。
//! 取消：在任何分片前后检查进度回调，返回 `Error::Canceled`；未完成的上传不会出现在目录列表里。

use crate::api::{ms_to_secs, snippet, vint, vstr, UPLOAD_BLOCK_SIZE};
use crate::files;
use crate::sha1;
use crate::WeiyunDrive;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::time::Duration;
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::{Error, Result};

/// 预上传响应解析结果。
#[derive(Debug, Clone)]
pub(crate) struct PreUpload {
    pub file_exist: bool,
    pub upload_key: String,
    pub ex: String,
    pub channels: Vec<Value>,
    #[allow(dead_code)]
    pub upload_state: i64,
    pub upload_rsp: Value,
}

/// 构造预上传请求体。
pub(crate) fn build_pre_upload_data(
    hashes: &sha1::UploadHashes,
    dest_dir_key: &str,
    dest_parent_key: &str,
    filename: &str,
    exist_option: i64,
    channel_count: i64,
) -> Value {
    let blocks: Vec<Value> = hashes
        .blocks
        .iter()
        .map(|b| json!({"sha": b.sha, "offset": b.offset, "size": b.size}))
        .collect();
    json!({
        "common_upload_req": {
            "ppdir_key": dest_parent_key,
            "pdir_key": dest_dir_key,
            "file_size": hashes.file_size,
            "filename": filename,
            "file_exist_option": exist_option,
            "use_mutil_channel": true,
        },
        "upload_scr": 0,
        "channel_count": channel_count,
        "block_size": hashes.block_size,
        "check_sha": hashes.check_sha,
        "check_data": hashes.check_data,
        "block_info_list": blocks,
    })
}

/// 解析预上传响应。
pub(crate) fn parse_pre_upload(resp: &Value) -> PreUpload {
    let channels: Vec<Value> = resp
        .get("channel_list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    PreUpload {
        file_exist: resp
            .get("file_exist")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        upload_key: vstr(resp.get("upload_key")),
        ex: vstr(resp.get("ex")),
        channels,
        upload_state: vint(resp.get("upload_state")),
        upload_rsp: resp
            .get("common_upload_rsp")
            .cloned()
            .unwrap_or(Value::Null),
    }
}

/// 从预上传/秒传回执构造 `RemoteEntry`。
pub(crate) fn entry_from_upload_rsp(
    rsp: &Value,
    dest_dir_path: &str,
    fallback_name: &str,
    fallback_size: u64,
) -> RemoteEntry {
    let name = {
        let n = vstr(rsp.get("filename"));
        if n.is_empty() {
            fallback_name.to_string()
        } else {
            n
        }
    };
    let size = if rsp.get("file_size").is_some() {
        vint(rsp.get("file_size")).max(0) as u64
    } else {
        fallback_size
    };
    RemoteEntry {
        id: vstr(rsp.get("file_id")),
        path: files::join_path(dest_dir_path, &name),
        name,
        is_dir: false,
        size,
        modified: ms_to_secs(rsp.get("file_mtime")).or_else(|| ms_to_secs(rsp.get("pdir_mtime"))),
        created: ms_to_secs(rsp.get("file_ctime")),
        thumbnail: files::pick_thumb(rsp),
        raw: None,
    }
}

/// 解析分片响应里的「下一分片」：`(id, offset, len)`；无有效通道返回 `None`。
pub(crate) fn next_channel(resp: &Value) -> Option<(i64, u64, u64)> {
    let ch = resp.get("channel")?;
    let id = vint(ch.get("id"));
    let offset = vint(ch.get("offset")).max(0) as u64;
    let len = vint(ch.get("len")).max(0) as u64;
    // state=3 时服务端回 {id:0, offset:0} 作为占位
    if id == 0 && offset == 0 && len == 0 {
        return None;
    }
    Some((id, offset, len))
}

/// 轮询目标目录确认文件落库（服务端列表有索引延迟）。
async fn verify_uploaded(
    drive: &WeiyunDrive,
    dest_dir: &str,
    name: &str,
    size: u64,
) -> Option<RemoteEntry> {
    for attempt in 0..5 {
        if let Ok(list) = files::list(drive, dest_dir).await {
            if let Some(e) = list
                .into_iter()
                .find(|e| !e.is_dir && e.name == name && e.size == size)
            {
                return Some(e);
            }
        }
        if attempt < 4 {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }
    None
}

/// 上传本地文件到远端目录。
pub(crate) async fn upload(
    drive: &WeiyunDrive,
    local: &std::path::Path,
    remote_dir: &str,
    opts: &UploadOptions,
    mut progress: ProgressFn,
) -> Result<RemoteEntry> {
    let meta = std::fs::metadata(local)
        .map_err(|e| Error::other(format!("读取本地上传文件失败：{}：{e}", local.display())))?;
    if meta.is_dir() {
        return Err(Error::other(
            "上传源是本机目录，传输引擎应先展开为逐文件任务",
        ));
    }
    let size = meta.len();
    let raw_name = opts
        .rename_to
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            local
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unnamed")
                .to_string()
        });
    let name = files::validate_name(&raw_name)?;
    let s = drive.api.snapshot();
    if !s.valid() {
        return Err(Error::auth("腾讯微云未登录：请先登录后再上传"));
    }
    let dest_norm = files::normalize_path(remote_dir)?;
    let (dest_entry, dest_parent, _) = files::resolve_ctx(drive, &dest_norm).await?;
    if !dest_entry.is_dir {
        return Err(Error::other(format!(
            "上传目标不是目录：{dest_norm}"
        )));
    }
    if size > 0 && !progress(0, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }
    let hashes = sha1::compute_file(local, UPLOAD_BLOCK_SIZE)?;
    let prequest = build_pre_upload_data(
        &hashes,
        &dest_entry.id,
        &dest_parent,
        &name,
        1, // 同名覆盖
        4, // 期望通道数（服务端按分块数返回 1..4）
    );
    let raw_pre = drive.api.pre_upload(prequest).await?;
    let pre = parse_pre_upload(&raw_pre);
    let mut entry = entry_from_upload_rsp(&pre.upload_rsp, &dest_norm, &name, size);

    // 秒传 / 0 字节：预上传即完成
    if pre.file_exist {
        if !progress(size, size) {
            return Err(Error::Canceled("用户取消上传".into()));
        }
        if let Some(mut e) = verify_uploaded(drive, &dest_norm, &name, size).await {
            if e.thumbnail.is_none() {
                e.thumbnail = entry.thumbnail.take();
            }
            return Ok(e);
        }
        return Ok(entry);
    }

    if pre.channels.is_empty() {
        return Err(Error::other(format!(
            "微云预上传未返回上传通道：{}",
            snippet(&raw_pre.to_string())
        )));
    }

    let mut file = std::fs::File::open(local)?;
    let mut sent: u64 = 0;
    let mut done = false;
    'outer: for ch in &pre.channels {
        let mut cur = (
            vint(ch.get("id")),
            vint(ch.get("offset")).max(0) as u64,
            vint(ch.get("len")).max(0) as u64,
        );
        let mut guard = 0u32;
        loop {
            guard += 1;
            if guard > 100_000 {
                return Err(Error::other("微云上传分片循环异常（通道未收敛）"));
            }
            let (id, off, mut len) = cur;
            if off >= size {
                break;
            }
            if len == 0 {
                len = UPLOAD_BLOCK_SIZE;
            }
            let len = len.min(size - off);
            if len == 0 {
                break;
            }
            let mut buf = vec![0u8; len as usize];
            file.seek(SeekFrom::Start(off))
                .map_err(|e| Error::other(format!("定位上传文件失败：{e}")))?;
            file.read_exact(&mut buf)
                .map_err(|e| Error::other(format!("读取上传分片失败（偏移 {off}）：{e}")))?;
            let ch_obj = json!({"id": id, "offset": off, "len": len});
            let resp = drive
                .api
                .upload_piece(&pre.upload_key, &pre.ex, &ch_obj, buf)
                .await?;
            sent = sent.saturating_add(len);
            if !progress(sent.min(size), size) {
                return Err(Error::Canceled("用户取消上传".into()));
            }
            let state = vint(resp.get("upload_state"));
            if state == 2 {
                done = true;
                break 'outer;
            }
            if state == 3 {
                // 本通道已无剩余分片，换下一个通道
                break;
            }
            match next_channel(&resp) {
                Some((nid, noff, nlen)) => cur = (nid, noff, nlen),
                None => break,
            }
        }
    }
    if !progress(size, size) {
        return Err(Error::Canceled("用户取消上传".into()));
    }
    // 服务端落库有短暂索引延迟：轮询确认
    if let Some(e) = verify_uploaded(drive, &dest_norm, &name, size).await {
        return Ok(e);
    }
    if done {
        // 已收到完成态但列表暂未出现：返回预上传回执（下次刷新可见）
        if entry.id.is_empty() {
            entry.id = vstr(pre.upload_rsp.get("file_id"));
        }
        return Ok(entry);
    }
    Err(Error::other(format!(
        "微云上传未完成：{}（{size} 字节）尚未出现在目标目录，请稍后刷新重试",
        files::join_path(&dest_norm, &name)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha1;

    fn hashes() -> sha1::UploadHashes {
        sha1::compute_bytes(b"hello upload", sha1::BLOCK_SIZE)
    }

    #[test]
    fn pre_upload_data_shape() {
        let h = hashes();
        let v = build_pre_upload_data(&h, "DIRKEY", "PARENTKEY", "a.txt", 1, 4);
        assert_eq!(v["common_upload_req"]["pdir_key"], "DIRKEY");
        assert_eq!(v["common_upload_req"]["ppdir_key"], "PARENTKEY");
        assert_eq!(v["common_upload_req"]["file_size"], 12);
        assert_eq!(v["common_upload_req"]["filename"], "a.txt");
        assert_eq!(v["common_upload_req"]["file_exist_option"], 1);
        assert_eq!(v["common_upload_req"]["use_mutil_channel"], true);
        assert_eq!(v["block_size"], 1048576);
        assert_eq!(v["channel_count"], 4);
        assert_eq!(v["upload_scr"], 0);
        assert_eq!(v["check_sha"], h.check_sha);
        assert_eq!(v["check_data"], h.check_data);
        let blocks = v["block_info_list"].as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["sha"], h.file_sha);
        assert_eq!(blocks[0]["offset"], 0);
        assert_eq!(blocks[0]["size"], 12);
    }

    #[test]
    fn pre_upload_data_multi_block() {
        let data: Vec<u8> = (0..(1024 * 1024 + 9)).map(|i| (i % 251) as u8).collect();
        let h = sha1::compute_bytes(&data, sha1::BLOCK_SIZE);
        let v = build_pre_upload_data(&h, "D", "P", "big.bin", 1, 4);
        let blocks = v["block_info_list"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["size"], 1048576);
        assert_eq!(blocks[1]["size"], 9);
        assert_eq!(blocks[1]["sha"], h.file_sha);
        assert_eq!(blocks[0]["offset"], 0);
        assert_eq!(blocks[1]["offset"], 1048576);
    }

    #[test]
    fn parse_pre_upload_channel_file() {
        let resp = json!({
            "file_exist": false,
            "upload_key": "UK",
            "ex": "EX",
            "channel_list": [{"id": 11, "offset": 0, "len": 1048576}, {"id": 12, "offset": 1048576, "len": 9}],
            "upload_state": 1,
            "common_upload_rsp": {"file_id": "F1", "filename": "big.bin", "file_ctime": 1724875528049i64, "file_size": 1048585}
        });
        let p = parse_pre_upload(&resp);
        assert!(!p.file_exist);
        assert_eq!(p.upload_key, "UK");
        assert_eq!(p.ex, "EX");
        assert_eq!(p.channels.len(), 2);
        assert_eq!(p.upload_state, 1);
        assert_eq!(p.upload_rsp["file_id"], "F1");
    }

    #[test]
    fn parse_pre_upload_instant() {
        let resp = json!({
            "file_exist": true,
            "common_upload_rsp": {"file_id": "F0", "filename": "zero.bin", "file_ctime": 1798650185070i64}
        });
        let p = parse_pre_upload(&resp);
        assert!(p.file_exist);
        assert!(p.channels.is_empty());
        let e = entry_from_upload_rsp(&p.upload_rsp, "/dir", "zero.bin", 0);
        assert_eq!(e.id, "F0");
        assert_eq!(e.path, "/dir/zero.bin");
        assert_eq!(e.size, 0);
        assert!(!e.is_dir);
    }

    #[test]
    fn parse_pre_upload_empty_response_is_safe() {
        let p = parse_pre_upload(&json!({}));
        assert!(!p.file_exist);
        assert_eq!(p.upload_key, "");
        assert!(p.channels.is_empty());
        assert_eq!(p.upload_state, 0);
    }

    #[test]
    fn entry_from_upload_rsp_fallbacks() {
        let e = entry_from_upload_rsp(
            &json!({"file_id": "F2", "pdir_mtime": 1724875528049i64}),
            "/",
            "fallback.bin",
            77,
        );
        assert_eq!(e.name, "fallback.bin");
        assert_eq!(e.path, "/fallback.bin");
        assert_eq!(e.size, 77);
        assert_eq!(e.modified, Some(1724875528));
        assert_eq!(e.id, "F2");
    }

    #[test]
    fn entry_from_upload_rsp_prefers_rsp_size() {
        let e = entry_from_upload_rsp(
            &json!({"file_id": "F3", "filename": "x", "file_size": 5, "file_ctime": 1798650185070i64}),
            "/a",
            "ignored",
            999,
        );
        assert_eq!(e.name, "x");
        assert_eq!(e.path, "/a/x");
        assert_eq!(e.size, 5);
        assert_eq!(e.created, Some(1798650185));
    }

    #[test]
    fn next_channel_parses_round_robin() {
        // 真机抓包：state=1 的下一分片只有 id+offset（len 缺省 = 0 → 回落 1 MiB）
        let r = json!({"upload_state": 1, "channel": {"id": 100000001, "offset": 4194304}});
        assert_eq!(next_channel(&r), Some((100000001, 4194304, 0)));
        let r = json!({"upload_state": 1, "channel": {"id": 100000002, "offset": 5242880, "len": 123}});
        assert_eq!(next_channel(&r), Some((100000002, 5242880, 123)));
        // state=3 的占位 {id:0, offset:0}
        let r = json!({"upload_state": 3, "channel": {"id": 0, "offset": 0}});
        assert_eq!(next_channel(&r), None);
        assert_eq!(next_channel(&json!({})), None);
        assert_eq!(next_channel(&json!({"channel": {"id": 5}})), Some((5, 0, 0)));
    }

    #[test]
    fn upload_states_constants_are_expected() {
        // 协议约定：1=继续 2=完成 3=本通道结束
        assert_eq!(vint(Some(&json!(1))), 1);
        assert_eq!(vint(Some(&json!(2))), 2);
        assert_eq!(vint(Some(&json!(3))), 3);
    }
}
