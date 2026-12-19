//! 迅雷云盘文件接口与路径解析缓存。
//!
//! 迅雷文件接口只支持 `parent_id` 列目录，没有「完整路径 → id」接口；
//! 这里逐级列目录解析，并把列出的条目缓存 20 秒（写操作完成后清空）。
//! 根目录的 `parent_id` 为空字符串 `""`（pan.xunlei.com 网页/YunX 的约定）。

use crate::api::{data_of, field_str, value_i64};
use crate::{XunleiDrive, FILE_KIND_FOLDER};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::util::{join_path, norm_path, parent_path};
use wp_core::{Error, Result};

/// 路径 → 条目缓存。
pub struct PathCache {
    paths: HashMap<String, (Instant, RemoteEntry)>,
    ttl: Duration,
}

impl PathCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            paths: HashMap::new(),
            ttl,
        }
    }

    pub fn get_path(&self, path: &str) -> Option<RemoteEntry> {
        self.paths
            .get(path)
            .filter(|(at, _)| at.elapsed() <= self.ttl)
            .map(|(_, e)| e.clone())
    }

    pub fn put_path(&mut self, path: &str, entry: RemoteEntry) {
        if entry.id.is_empty() {
            return;
        }
        self.paths.insert(path.to_string(), (Instant::now(), entry));
    }

    pub fn clear(&mut self) {
        self.paths.clear();
    }
}

pub(crate) fn root_entry() -> RemoteEntry {
    let mut e = RemoteEntry::dir("/", "/");
    e.id = String::new();
    e
}

fn parse_time(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => {
            let raw = n.as_i64()?;
            Some(if raw > 10_000_000_000 { raw / 1000 } else { raw })
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(n) = t.parse::<i64>() {
                return Some(if n > 10_000_000_000 { n / 1000 } else { n });
            }
            chrono::DateTime::parse_from_rfc3339(t)
                .ok()
                .map(|d| d.timestamp())
        }
        _ => None,
    }
}

/// 把迅雷 `files[]` 条目转成统一的 `RemoteEntry`。
pub(crate) fn map_entry(raw: &Value, dir_path: &str) -> Option<RemoteEntry> {
    let name = raw.get("name").and_then(Value::as_str)?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let kind = raw.get("kind").and_then(Value::as_str).unwrap_or("");
    let is_dir = kind == FILE_KIND_FOLDER;
    let size = if is_dir {
        0
    } else {
        raw.get("size")
            .and_then(value_i64)
            .unwrap_or(0)
            .max(0) as u64
    };
    let id = raw
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let modified = parse_time(raw.get("modified_time").or_else(|| raw.get("modifiedTime")));
    let created = parse_time(raw.get("created_time").or_else(|| raw.get("createdTime")));
    let thumbnail = raw
        .get("thumbnail_link")
        .or_else(|| raw.get("thumbnailLink"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    Some(RemoteEntry {
        id,
        name: name.clone(),
        path: join_path(dir_path, &name),
        is_dir,
        size,
        modified,
        created,
        thumbnail,
        raw: Some(raw.clone()),
    })
}

/// 调 `GET /drive/v1/files` 列出某目录的全部原始文件对象（自动翻页）。
pub(crate) async fn list_raw(drive: &XunleiDrive, parent_id: &str) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut page_token = String::new();
    for _ in 0..200 {
        let query = vec![
            ("parent_id".to_string(), parent_id.to_string()),
            ("page_token".to_string(), page_token.clone()),
            ("limit".to_string(), "100".to_string()),
            ("with_audit".to_string(), "true".to_string()),
            (
                "filters".to_string(),
                r#"{"trashed":{"eq":false}}"#.to_string(),
            ),
            ("thumbnail_size".to_string(), "SIZE_SMALL".to_string()),
        ];
        let v = drive
            .api
            .get("/drive/v1/files", &query, "GET:/drive/v1/files")
            .await?;
        let root = data_of(&v);
        if let Some(files) = root.get("files").and_then(Value::as_array) {
            out.extend(files.iter().cloned());
        }
        let next = root
            .get("next_page_token")
            .or_else(|| root.get("nextPageToken"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if next.is_empty() {
            break;
        }
        page_token = next;
    }
    Ok(out)
}

/// 解析逻辑路径为远端条目。
pub async fn resolve(drive: &XunleiDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Some(e) = drive
        .cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_path(&p)
    {
        return Ok(e);
    }
    let segments: Vec<&str> = p
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut parent_id = String::new();
    let mut cur = String::from("/");
    let mut last: Option<RemoteEntry> = None;
    for (idx, seg) in segments.iter().enumerate() {
        let raws = list_raw(drive, &parent_id).await?;
        let mapped: Vec<RemoteEntry> = raws
            .iter()
            .filter_map(|raw| map_entry(raw, &cur))
            .collect();
        {
            let mut cache = drive.cache.lock().unwrap_or_else(|e| e.into_inner());
            for e in &mapped {
                cache.put_path(&e.path, e.clone());
            }
        }
        let found = mapped.into_iter().find(|e| e.name == *seg);
        let Some(e) = found else {
            return Err(Error::not_found(format!("迅雷云盘路径不存在：{p}")));
        };
        if idx + 1 < segments.len() && !e.is_dir {
            return Err(Error::not_found(format!("迅雷云盘路径不存在：{p}")));
        }
        parent_id = e.id.clone();
        cur = e.path.clone();
        last = Some(e);
    }
    last.ok_or_else(|| Error::not_found(format!("迅雷云盘路径不存在：{p}")))
}

pub async fn list(drive: &XunleiDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let dir = resolve(drive, path).await?;
    if !dir.is_dir {
        return Err(Error::other(format!("不是目录：{}", dir.path)));
    }
    let raws = list_raw(drive, &dir.id).await?;
    let mapped: Vec<RemoteEntry> = raws
        .iter()
        .filter_map(|raw| map_entry(raw, &dir.path))
        .collect();
    {
        let mut cache = drive.cache.lock().unwrap_or_else(|e| e.into_inner());
        for e in &mapped {
            cache.put_path(&e.path, e.clone());
        }
    }
    Ok(mapped)
}

pub async fn stat(drive: &XunleiDrive, path: &str) -> Result<RemoteEntry> {
    resolve(drive, path).await
}

/// 在指定父目录下新建文件夹，返回新条目。
pub(crate) async fn create_folder(
    drive: &XunleiDrive,
    parent_id: &str,
    parent_path: &str,
    name: &str,
) -> Result<RemoteEntry> {
    let name = name.trim();
    if name.is_empty() || name.contains('/') {
        return Err(Error::other("目录名不能为空或包含 /"));
    }
    let body = json!({
        "kind": FILE_KIND_FOLDER,
        "name": name,
        "parent_id": parent_id,
        "space": "",
    });
    let v = drive
        .api
        .post("/drive/v1/files", body, "POST:/drive/v1/files")
        .await?;
    let root = data_of(&v);
    let mut id = field_str(root, &["id"]).unwrap_or_default();
    if id.is_empty() {
        if let Some(file) = root.get("file") {
            id = field_str(file, &["id"]).unwrap_or_default();
        }
    }
    if id.is_empty() {
        // 某些响应不直接给 id，重新列父目录按名字找。
        let raws = list_raw(drive, parent_id).await?;
        for raw in raws {
            let n = raw.get("name").and_then(Value::as_str).unwrap_or("");
            if n == name {
                id = raw
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                break;
            }
        }
    }
    if id.is_empty() {
        return Err(Error::other(format!(
            "迅雷创建目录成功但未返回目录 id：{}",
            crate::api::snippet(&v.to_string(), 300)
        )));
    }
    let mut entry = RemoteEntry::dir(name, join_path(parent_path, name));
    entry.id = id;
    drive
        .cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put_path(&entry.path, entry.clone());
    Ok(entry)
}

pub async fn ensure_dir(drive: &XunleiDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    let segments: Vec<&str> = p
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut parent_id = String::new();
    let mut cur = String::from("/");
    let mut last: Option<RemoteEntry> = None;
    for seg in segments {
        let raws = list_raw(drive, &parent_id).await?;
        let mapped: Vec<RemoteEntry> = raws
            .iter()
            .filter_map(|raw| map_entry(raw, &cur))
            .collect();
        {
            let mut cache = drive.cache.lock().unwrap_or_else(|e| e.into_inner());
            for e in &mapped {
                cache.put_path(&e.path, e.clone());
            }
        }
        if let Some(e) = mapped.into_iter().find(|e| e.name == seg) {
            if !e.is_dir {
                return Err(Error::other(format!("{} 已存在且不是目录", e.path)));
            }
            parent_id = e.id.clone();
            cur = e.path.clone();
            last = Some(e);
        } else {
            let created = create_folder(drive, &parent_id, &cur, seg).await?;
            parent_id = created.id.clone();
            cur = created.path.clone();
            last = Some(created);
            drive.clear_cache();
        }
    }
    last.ok_or_else(|| Error::not_found(format!("无法创建目录：{p}")))
}

pub async fn delete(drive: &XunleiDrive, paths: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    if paths.is_empty() {
        return Ok(report);
    }
    let mut items: Vec<(String, String)> = Vec::new();
    for p in paths {
        match resolve(drive, p).await {
            Ok(e) => {
                if e.id.is_empty() || e.path == "/" {
                    report.fail(format!("{p}: 根目录不能删除"));
                } else {
                    items.push((e.id, p.clone()));
                }
            }
            Err(e) => report.fail(format!("{p}: {e}")),
        }
    }
    for chunk in items.chunks(100) {
        let ids: Vec<String> = chunk.iter().map(|(id, _)| id.clone()).collect();
        let body = json!({"ids": ids, "space": ""});
        match drive
            .api
            .post(
                "/drive/v1/files:batchTrash",
                body,
                "POST:/drive/v1/files:batchTrash",
            )
            .await
        {
            Ok(_) => {
                for _ in chunk {
                    report.success();
                }
            }
            Err(e) => {
                for (_, p) in chunk {
                    report.fail(format!("{p}: {e}"));
                }
            }
        }
    }
    drive.clear_cache();
    Ok(report)
}

pub async fn rename(drive: &XunleiDrive, path: &str, new_name: &str) -> Result<RemoteEntry> {
    let new_name = new_name.trim();
    if new_name.is_empty() || new_name.contains('/') {
        return Err(Error::other("名称不能为空或包含 /"));
    }
    let e = resolve(drive, path).await?;
    if e.path == "/" {
        return Err(Error::other("根目录不能重命名"));
    }
    let body = json!({"name": new_name, "space": ""});
    let v = drive
        .api
        .patch(
            &format!("/drive/v1/files/{}", e.id),
            body,
            &format!("PATCH:/drive/v1/files/{}", e.id),
        )
        .await?;
    let _ = v;
    let parent = parent_path(&e.path);
    let mut updated = e.clone();
    updated.name = new_name.to_string();
    updated.path = join_path(&parent, new_name);
    drive.clear_cache();
    Ok(updated)
}

/// 批量移动（`is_move=true`）或复制（`is_move=false`）。
pub async fn move_or_copy(
    drive: &XunleiDrive,
    paths: &[String],
    dest_dir: &str,
    is_move: bool,
) -> Result<OpReport> {
    let mut report = OpReport::default();
    if paths.is_empty() {
        return Ok(report);
    }
    let dest = resolve(drive, dest_dir).await?;
    if !dest.is_dir {
        return Err(Error::other(format!("目标不是目录：{}", dest.path)));
    }
    let mut items: Vec<(String, String)> = Vec::new();
    for p in paths {
        match resolve(drive, p).await {
            Ok(e) => {
                if e.id.is_empty() {
                    report.fail(format!("{p}: 不能移动/复制根目录或缺少 id 的条目"));
                } else {
                    items.push((e.id, p.clone()));
                }
            }
            Err(e) => report.fail(format!("{p}: {e}")),
        }
    }
    let (path, action) = if is_move {
        (
            "/drive/v1/files:batchMove",
            "POST:/drive/v1/files:batchMove",
        )
    } else {
        (
            "/drive/v1/files:batchCopy",
            "POST:/drive/v1/files:batchCopy",
        )
    };
    for chunk in items.chunks(100) {
        let ids: Vec<String> = chunk.iter().map(|(id, _)| id.clone()).collect();
        let body = json!({
            "ids": ids,
            "to": {"parent_id": dest.id, "space": ""},
            "space": "",
        });
        match drive.api.post(path, body, action).await {
            Ok(_) => {
                for _ in chunk {
                    report.success();
                }
            }
            Err(e) => {
                for (_, p) in chunk {
                    report.fail(format!("{p}: {e}"));
                }
            }
        }
    }
    drive.clear_cache();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_folder_and_file() {
        let folder = json!({
            "id":"f1","name":"电影","kind":"drive#folder",
            "created_time":"2024-01-01T00:00:00Z",
            "modified_time":"2024-01-02T00:00:00Z"
        });
        let e = map_entry(&folder, "/").unwrap();
        assert!(e.is_dir);
        assert_eq!(e.path, "/电影");
        assert_eq!(e.id, "f1");
        let file = json!({"id":"g1","name":"a.mp4","kind":"drive#file","size":"12345","thumbnail_link":"https://x/t.jpg"});
        let f = map_entry(&file, "/电影").unwrap();
        assert!(!f.is_dir);
        assert_eq!(f.size, 12345);
        assert_eq!(f.path, "/电影/a.mp4");
        assert_eq!(f.thumbnail.as_deref(), Some("https://x/t.jpg"));
    }

    #[test]
    fn root_is_empty_parent() {
        assert_eq!(root_entry().id, "");
    }
}
