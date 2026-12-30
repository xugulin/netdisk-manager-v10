//! 联通云盘文件浏览 / 目录 / 删除 / 重命名 / 移动复制。
//!
//! 路径解析：统一逻辑路径 `/a/b/c` → 逐级用 `QueryAllFiles`（`parentDirectoryId`）
//! 找到条目的内部 `id`；根目录固定为 `"0"`。`fid` 是下载/分享用的长 token，和
//! 文件管理用的 `id` 不是同一个值，不能混用。
//!
//! * 列目录：`QueryAllFiles {spaceType:"0", parentDirectoryId, pageNum(0 起),
//!   pageSize:50, sortRule:0}` → `DATA.files`；
//! * 建目录：`CreateDirectory {spaceType:"0", familyId:"0", parentDirectoryId,
//!   directoryName}` → `DATA.id`；
//! * 改名：`RenameFileOrDirectory {spaceType, type: 0目录/1文件, fileType, id, name}`；
//! * 删除（进回收站）：`DeleteFile {spaceType, vipLevel:"99999", dirList, fileList}`；
//! * 移动/复制：`MoveFile` / `CopyFile` `{targetDirId, sourceType:"0", targetType:"0",
//!   dirList, fileList, secret:false}`。

use crate::api::{field_str, value_i64, value_u64, CLIENT_ID};
use crate::UnicomDrive;
use chrono::{FixedOffset, NaiveDateTime, TimeZone};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::util::{join_path, norm_path, parent_path};
use wp_core::{Error, Result};

/// 每页拉取条数（对齐网页端 `pageSize:50`）。
const PAGE_SIZE: u64 = 50;

/// 路径 → 条目 的短时缓存（避免每次操作都逐级列目录）。
pub(crate) struct PathCache {
    ttl: Duration,
    inner: Mutex<HashMap<String, (Instant, RemoteEntry)>>,
    id_paths: Mutex<HashMap<String, (Instant, String)>>,
}

impl PathCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            inner: Mutex::new(HashMap::new()),
            id_paths: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.id_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(crate) fn get(&self, path: &str) -> Option<RemoteEntry> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (at, e) = g.get(path)?;
        if at.elapsed() <= self.ttl {
            Some(e.clone())
        } else {
            None
        }
    }

    pub(crate) fn put(&self, path: &str, entry: RemoteEntry) {
        let id = entry.id.clone();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.insert(path.to_string(), (Instant::now(), entry));
        drop(g);
        if !id.is_empty() && id != "0" {
            let mut ip = self.id_paths.lock().unwrap_or_else(|e| e.into_inner());
            ip.insert(id, (Instant::now(), path.to_string()));
        }
    }

    /// 已知路径 → 条目 id 缓存的反向查询：按 id 找路径。
    pub(crate) fn path_of_id(&self, id: &str) -> Option<String> {
        if id.is_empty() || id == "0" {
            return Some("/".to_string());
        }
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (_, (at, e)) in g.iter() {
            if e.id == id && at.elapsed() <= self.ttl {
                return Some(e.path.clone());
            }
        }
        drop(g);
        let ip = self.id_paths.lock().unwrap_or_else(|e| e.into_inner());
        ip.get(id).and_then(|(at, p)| {
            if at.elapsed() <= self.ttl {
                Some(p.clone())
            } else {
                None
            }
        })
    }

    pub(crate) fn put_id_path(&self, id: &str, path: &str) {
        if id.is_empty() || id == "0" {
            return;
        }
        let mut ip = self.id_paths.lock().unwrap_or_else(|e| e.into_inner());
        ip.insert(id.to_string(), (Instant::now(), path.to_string()));
    }
}

/// 解析 `YYYYMMDDHHMMSS`（服务端为北京时间 UTC+8）。
pub(crate) fn parse_time(text: &str) -> Option<i64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    for fmt in ["%Y%m%d%H%M%S", "%Y-%m-%d %H:%M:%S", "%Y%m%d%H%M"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(t, fmt) {
            let off = FixedOffset::east_opt(8 * 3600)?;
            return off.from_local_datetime(&dt).single().map(|d| d.timestamp());
        }
    }
    None
}

/// 根目录合成条目。
pub(crate) fn root_entry() -> RemoteEntry {
    RemoteEntry {
        id: "0".to_string(),
        name: String::new(),
        path: "/".to_string(),
        is_dir: true,
        ..Default::default()
    }
}

/// 把接口返回的文件/目录条目映射成 [`RemoteEntry`]。
pub(crate) fn entry_from_value(v: &Value, parent_path: &str) -> RemoteEntry {
    let name = field_str(v, &["name", "fileName", "dirName"]).unwrap_or_else(|| "(未命名)".into());
    let id = field_str(v, &["id"]).unwrap_or_default();
    let typ = value_i64(v, &["type"]).unwrap_or(1);
    let is_dir = typ == 0;
    let size = if is_dir {
        0
    } else {
        value_u64(v, &["size", "fileSize"]).unwrap_or(0)
    };
    let created = parse_time(&field_str(v, &["createTime", "shootingTime"]).unwrap_or_default());
    let modified = parse_time(
        &field_str(v, &["modifyTime", "createTime", "shootingTime"]).unwrap_or_default(),
    );
    let thumbnail = field_str(v, &["thumbUrl", "thumbnail"]).filter(|s| s.starts_with("http"));
    let path = join_path(parent_path, &name);
    RemoteEntry {
        id,
        name,
        path,
        is_dir,
        size,
        modified: modified.or(created),
        created,
        thumbnail,
        raw: Some(v.clone()),
    }
}

/// 拉取某目录下的全部条目（自动翻页，`pageNum` 从 0 开始）。
pub(crate) async fn fetch_children(drive: &UnicomDrive, dir_id: &str) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    let mut page_num = 0u64;
    loop {
        let params = json!({
            "spaceType": "0",
            "parentDirectoryId": dir_id,
            "pageNum": page_num,
            "pageSize": PAGE_SIZE,
            "sortRule": 0,
            "clientId": CLIENT_ID,
        });
        let data = drive.api.call_token("QueryAllFiles", params).await?;
        let files = data
            .get("files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let n = files.len();
        for f in &files {
            let e = entry_from_value(f, "");
            out.push(e);
        }
        if n < PAGE_SIZE as usize {
            break;
        }
        page_num += 1;
        if page_num > 2000 {
            break;
        }
    }
    Ok(out)
}

fn cache_children(drive: &UnicomDrive, dir_path: &str, children: &[RemoteEntry]) {
    for c in children {
        let path = join_path(dir_path, &c.name);
        let mut e = c.clone();
        e.path = path.clone();
        drive.cache_put(&path, e);
        drive.cache_put_id_path(&c.id, &path);
    }
}

/// 已知目录 id → 逻辑路径（用于搜索/分类结果补全路径）。
///
/// 先查缓存；未命中时从根目录 BFS（只遍历目录，最多 400 个，避免大账号卡住）。
pub(crate) async fn dir_path_of(drive: &UnicomDrive, dir_id: &str) -> Option<String> {
    if dir_id.is_empty() || dir_id == "0" {
        return Some("/".to_string());
    }
    if let Some(p) = drive.cache_path_of_id(dir_id) {
        return Some(p);
    }
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    queue.push_back(("0".to_string(), "/".to_string()));
    let mut seen = 0usize;
    while let Some((id, path)) = queue.pop_front() {
        if seen >= 400 {
            break;
        }
        seen += 1;
        let Ok(children) = fetch_children(drive, &id).await else {
            break;
        };
        for c in children {
            let cp = join_path(&path, &c.name);
            let mut e = c.clone();
            e.path = cp.clone();
            drive.cache_put(&cp, e);
            drive.cache_put_id_path(&c.id, &cp);
            if c.id == dir_id {
                return Some(cp);
            }
            if c.is_dir {
                queue.push_back((c.id, cp));
            }
        }
    }
    None
}

/// 列目录。
pub(crate) async fn list(drive: &UnicomDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let p = norm_path(path);
    let dir = if p == "/" {
        root_entry()
    } else {
        resolve(drive, &p).await?
    };
    if !dir.is_dir {
        return Err(Error::other(format!("{p} 不是目录")));
    }
    let mut children = fetch_children(drive, &dir.id).await?;
    for c in &mut children {
        c.path = join_path(&p, &c.name);
    }
    cache_children(drive, &p, &children);
    Ok(children)
}

/// 解析路径为条目（逐级列目录，带缓存）。
pub(crate) async fn resolve(drive: &UnicomDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    let segs: Vec<&str> = p.trim_start_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let mut cur_id = "0".to_string();
    let mut cur_path = String::from("/");
    let mut last: Option<RemoteEntry> = None;
    for (idx, seg) in segs.iter().enumerate() {
        cur_path = join_path(&cur_path, seg);
        let is_last = idx + 1 == segs.len();
        if let Some(e) = drive.cache_get(&cur_path) {
            if !is_last && !e.is_dir {
                return Err(Error::not_found(format!("{p}：{cur_path} 不是目录")));
            }
            cur_id = e.id.clone();
            last = Some(e);
            continue;
        }
        let children = fetch_children(drive, &cur_id).await?;
        let found = children.iter().find(|e| e.name == *seg).cloned();
        match found {
            Some(mut e) => {
                e.path = cur_path.clone();
                if !is_last && !e.is_dir {
                    return Err(Error::not_found(format!("{p}：{cur_path} 不是目录")));
                }
                cur_id = e.id.clone();
                drive.cache_put(&cur_path, e.clone());
                last = Some(e);
            }
            None => {
                return Err(Error::not_found(format!("联通云盘不存在：{p}")));
            }
        }
    }
    last.ok_or_else(|| Error::not_found(format!("联通云盘不存在：{p}")))
}

/// 解析目录路径 → 目录 id；不是目录则报错。
pub(crate) async fn resolve_dir_id(drive: &UnicomDrive, path: &str) -> Result<String> {
    let p = norm_path(path);
    if p == "/" {
        return Ok("0".to_string());
    }
    let e = resolve(drive, &p).await?;
    if !e.is_dir {
        return Err(Error::other(format!("{p} 不是目录")));
    }
    Ok(e.id)
}

pub(crate) async fn stat(drive: &UnicomDrive, path: &str) -> Result<RemoteEntry> {
    resolve(drive, path).await
}

/// 递归创建目录，返回最终目录条目。
pub(crate) async fn ensure_dir(drive: &UnicomDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    let mut cur_id = "0".to_string();
    let mut cur_path = String::from("/");
    let mut last: Option<RemoteEntry> = None;
    let segs: Vec<&str> = p.trim_start_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    for (idx, seg) in segs.iter().enumerate() {
        cur_path = join_path(&cur_path, seg);
        let is_last = idx + 1 == segs.len();
        let children = fetch_children(drive, &cur_id).await?;
        let existing = children.into_iter().find(|e| e.name == *seg);
        let entry = match existing {
            Some(mut e) => {
                if !e.is_dir {
                    return Err(Error::other(format!("{cur_path} 已存在且不是目录")));
                }
                e.path = cur_path.clone();
                e
            }
            None => {
                let data = drive
                    .api
                    .call_token(
                        "CreateDirectory",
                        json!({
                            "spaceType": "0",
                            "familyId": "0",
                            "parentDirectoryId": cur_id,
                            "directoryName": seg,
                            "clientId": CLIENT_ID,
                        }),
                    )
                    .await?;
                let id = field_str(&data, &["id"]).ok_or_else(|| {
                    Error::other(format!("新建目录 {cur_path} 失败：响应缺少 id"))
                })?;
                RemoteEntry {
                    id,
                    name: seg.to_string(),
                    path: cur_path.clone(),
                    is_dir: true,
                    ..Default::default()
                }
            }
        };
        cur_id = entry.id.clone();
        drive.cache_put(&cur_path, entry.clone());
        last = Some(entry);
        if !is_last && !cur_id.is_empty() {
            // 继续下一级
        }
    }
    drive.clear_cache();
    last.ok_or_else(|| Error::other("无效目录路径"))
}

/// 批量删除（移入回收站）。
pub(crate) async fn delete(drive: &UnicomDrive, paths: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    let mut file_ids: Vec<String> = Vec::new();
    let mut dir_ids: Vec<String> = Vec::new();
    for p in paths {
        match resolve(drive, p).await {
            Ok(e) => {
                if e.id.is_empty() {
                    report.fail(format!("{p}：缺少条目 id"));
                } else if e.is_dir {
                    dir_ids.push(e.id);
                } else {
                    file_ids.push(e.id);
                }
            }
            Err(e) => report.fail(format!("{p}：{e}")),
        }
    }
    if file_ids.is_empty() && dir_ids.is_empty() {
        return Ok(report);
    }
    let params = json!({
        "spaceType": "0",
        "vipLevel": "99999",
        "dirList": dir_ids,
        "fileList": file_ids,
        "clientId": CLIENT_ID,
    });
    match drive.api.call_token("DeleteFile", params).await {
        Ok(_) => {
            report.ok += paths.len().saturating_sub(report.failed);
            drive.clear_cache();
        }
        Err(e) => {
            let msg = format!("删除失败：{e}");
            for _ in 0..(paths.len().saturating_sub(report.failed)) {
                report.fail(msg.clone());
            }
        }
    }
    Ok(report)
}

/// 重命名。
pub(crate) async fn rename(drive: &UnicomDrive, path: &str, new_name: &str) -> Result<RemoteEntry> {
    let new_name = new_name.trim();
    if new_name.is_empty() || new_name.contains('/') || new_name.contains('\\') {
        return Err(Error::other("新名称不能为空，且不能包含路径分隔符"));
    }
    let entry = resolve(drive, path).await?;
    let file_type = entry
        .raw
        .as_ref()
        .and_then(|v| field_str(v, &["fileType"]))
        .unwrap_or_default();
    let params = json!({
        "spaceType": "0",
        "type": if entry.is_dir { 0 } else { 1 },
        "fileType": if entry.is_dir { String::new() } else { file_type },
        "id": entry.id,
        "name": new_name,
        "clientId": CLIENT_ID,
    });
    drive
        .api
        .call_token("RenameFileOrDirectory", params)
        .await?;
    drive.clear_cache();
    let parent = parent_path(&entry.path);
    let mut new_entry = entry;
    new_entry.name = new_name.to_string();
    new_entry.path = join_path(&parent, new_name);
    Ok(new_entry)
}

/// 批量移动 / 复制到目标目录。
pub(crate) async fn move_or_copy(
    drive: &UnicomDrive,
    paths: &[String],
    dest_dir: &str,
    is_move: bool,
) -> Result<OpReport> {
    let mut report = OpReport::default();
    let target_id = resolve_dir_id(drive, dest_dir).await?;
    let mut file_ids: Vec<String> = Vec::new();
    let mut dir_ids: Vec<String> = Vec::new();
    for p in paths {
        match resolve(drive, p).await {
            Ok(e) => {
                if e.id.is_empty() {
                    report.fail(format!("{p}：缺少条目 id"));
                } else if e.is_dir {
                    dir_ids.push(e.id);
                } else {
                    file_ids.push(e.id);
                }
            }
            Err(e) => report.fail(format!("{p}：{e}")),
        }
    }
    if file_ids.is_empty() && dir_ids.is_empty() {
        return Ok(report);
    }
    let method = if is_move { "MoveFile" } else { "CopyFile" };
    let params = json!({
        "targetDirId": target_id,
        "sourceType": "0",
        "targetType": "0",
        "dirList": dir_ids,
        "fileList": file_ids,
        "secret": false,
        "clientId": CLIENT_ID,
    });
    match drive.api.call_token(method, params).await {
        Ok(_) => {
            report.ok += paths.len().saturating_sub(report.failed);
            drive.clear_cache();
        }
        Err(e) => {
            let msg = format!("{}失败：{e}", if is_move { "移动" } else { "复制" });
            for _ in 0..(paths.len().saturating_sub(report.failed)) {
                report.fail(msg.clone());
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_server_time_as_beijing() {
        // 2026-12-30 23:17:19 +08:00 = 1798643839
        assert_eq!(parse_time("20261230231719"), Some(1798643839));
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("not-a-time"), None);
    }

    #[test]
    fn map_file_entry() {
        let v = json!({
            "id":"f7a1","name":"a.txt","type":1,"size":37,"fileType":"4",
            "createTime":"20261230231719","modifyTime":"20261230231720",
            "thumbUrl":"https://cdn/x","parentDirectoryId":"0","fid":"longtoken"
        });
        let e = entry_from_value(&v, "/dir");
        assert_eq!(e.id, "f7a1");
        assert_eq!(e.name, "a.txt");
        assert_eq!(e.path, "/dir/a.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 37);
        assert_eq!(e.created, Some(1798643839));
        assert_eq!(e.modified, Some(1798643840));
        assert_eq!(e.thumbnail.as_deref(), Some("https://cdn/x"));
    }

    #[test]
    fn map_dir_entry() {
        let v = json!({"id":"d1","name":"sub","type":0,"size":0,"fileType":""});
        let e = entry_from_value(&v, "/");
        assert!(e.is_dir);
        assert_eq!(e.path, "/sub");
        assert_eq!(e.size, 0);
    }

    #[test]
    fn map_share_entry() {
        // 分享接口字段名不同：fileName / fileSize
        let v = json!({"id":"s1","fileName":"s.txt","fileSize":"3","type":"1"});
        let e = entry_from_value(&v, "/share");
        assert_eq!(e.name, "s.txt");
        assert_eq!(e.size, 3);
        assert!(!e.is_dir);
        assert_eq!(e.path, "/share/s.txt");
    }

    #[test]
    fn cache_ttl() {
        let c = PathCache::new(Duration::from_secs(60));
        let e = RemoteEntry::dir("a", "/a");
        c.put("/a", e.clone());
        assert_eq!(c.get("/a").map(|x| x.name), Some("a".to_string()));
        c.clear();
        assert!(c.get("/a").is_none());
    }
}
