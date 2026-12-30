//! 阿里云盘文件浏览与管理。
//!
//! 文件按 `file_id` 定位（根目录固定为 `"root"`），逻辑路径在适配器内解析
//! （路由来自 drive 6.8.12 bundle 的 `WY(path, body, {prefix, version})` 调用）：
//! `POST /adrive/v3/file/list {drive_id, parent_file_id, limit:100, marker, order_by, order_direction}`
//! 逐页列出子项；建目录 `/adrive/v2/file/createWithFolders`、改名 `/adrive/v3/file/update`、
//! 移动 `/adrive/v3/file/move`、复制 `/v2/file/copy`、删除（进回收站）`/v2/recyclebin/trash`。
//!
//! 注意：
//! * 列表响应 `items[].file_id/name/type/size/parent_file_id/created_at/updated_at/thumbnail`；
//!   翻页用 `next_marker`；`type` 取值 `"file"` / `"folder"`；
//! * 新建目录走 `/v2/file/create`（`type:"folder"`，`check_name_mode:"refuse"`）；
//! * 删除是**逐条** `/v2/file/delete`（进回收站，不是彻底删除）；批量操作逐条执行并汇总
//!   `OpReport`，单条失败不中断其余条目。

use crate::api::{vstr, API_BASE};
use crate::AlipanDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

/// 根目录 file_id（阿里云盘固定 `root`）。
pub(crate) const ROOT_ID: &str = "root";
/// 列表默认每页条数（网页端为 100）。
const PAGE_LIMIT: u64 = 100;
/// 列表最大页数保护。
const MAX_PAGES: usize = 200;

/// 路径解析缓存（短 TTL，写操作后整体清空）。
pub(crate) struct PathCache {
    entries: HashMap<String, (RemoteEntry, Instant)>,
    by_id: HashMap<String, String>,
    ttl: Duration,
}

impl PathCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            by_id: HashMap::new(),
            ttl,
        }
    }
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.by_id.clear();
    }
    pub(crate) fn get(&self, path: &str) -> Option<RemoteEntry> {
        let (e, at) = self.entries.get(path)?;
        if at.elapsed() <= self.ttl {
            Some(e.clone())
        } else {
            None
        }
    }
    pub(crate) fn put(&mut self, path: &str, entry: RemoteEntry) {
        self.by_id.insert(entry.id.clone(), path.to_string());
        self.entries
            .insert(path.to_string(), (entry, Instant::now()));
    }
    pub(crate) fn put_id_path(&mut self, id: &str, path: &str) {
        if !id.is_empty() && !path.is_empty() {
            self.by_id.insert(id.to_string(), path.to_string());
        }
    }
    pub(crate) fn path_of_id(&self, id: &str) -> Option<String> {
        self.by_id.get(id).cloned()
    }
}

/// 根目录条目。
pub(crate) fn root_entry() -> RemoteEntry {
    RemoteEntry {
        id: ROOT_ID.to_string(),
        name: String::new(),
        path: "/".to_string(),
        is_dir: true,
        ..Default::default()
    }
}

/// 解析 ISO8601 时间（`2025-01-18T18:27:48.937+08:00` / `...Z`）或 `YYYYMMDDHHMMSS`。
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.timestamp());
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(t, "%Y%m%d%H%M%S") {
        let off = chrono::FixedOffset::east_opt(8 * 3600)?;
        if let Some(dt) = naive.and_local_timezone(off).single() {
            return Some(dt.timestamp());
        }
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(t, fmt) {
            let off = chrono::FixedOffset::east_opt(8 * 3600)?;
            if let Some(dt) = naive.and_local_timezone(off).single() {
                return Some(dt.timestamp());
            }
        }
    }
    None
}

/// 从列表/详情项取缩略图地址：`thumbnail` 可能是 URL 字符串，也可能是 `{url}` /
/// `[{"url":...}]` 形态（兼容不同版本字段）。
pub(crate) fn pick_thumbnail(item: &Value) -> Option<String> {
    fn from_url(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => {
                let u = s.trim();
                if u.is_empty() {
                    None
                } else {
                    Some(u.to_string())
                }
            }
            Value::Object(m) => {
                for k in ["url", "Url", "URL", "small", "Small"] {
                    if let Some(s) = m.get(k).and_then(Value::as_str) {
                        if !s.trim().is_empty() {
                            return Some(s.trim().to_string());
                        }
                    }
                }
                None
            }
            Value::Array(a) => a.iter().find_map(from_url),
            _ => None,
        }
    }
    // 字段优先级：缩略图 URL → 封面/预览 URL。
    for key in ["thumbnail", "thumbnail_url", "cover", "cover_url"] {
        if let Some(v) = item.get(key) {
            if let Some(u) = from_url(v) {
                return Some(u);
            }
        }
    }
    // 部分版本把缩略图放在 `image_media_metadata` / `video_media_metadata` 里。
    for ptr in [
        "/image_media_metadata/thumbnail",
        "/video_media_metadata/thumbnail",
        "/video_media_metadata/cover_url",
        "/video_media_metadata/thumbnail_url",
    ] {
        if let Some(v) = item.pointer(ptr) {
            if let Some(u) = from_url(v) {
                return Some(u);
            }
        }
    }
    None
}

/// 列表/搜索项 → 统一条目。
pub(crate) fn entry_from_item(item: &Value, parent: &str) -> RemoteEntry {
    let name = {
        let n = vstr(item.get("name"));
        if n.is_empty() {
            vstr(item.get("file_name"))
        } else {
            n
        }
    };
    let is_dir = {
        let t = vstr(item.get("type"));
        t == "folder" || t.eq_ignore_ascii_case("folder")
    };
    let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
    let modified = parse_time(&vstr(item.get("updated_at")))
        .or_else(|| parse_time(&vstr(item.get("updatedAt"))));
    let created = parse_time(&vstr(item.get("created_at")))
        .or_else(|| parse_time(&vstr(item.get("createdAt"))));
    let thumbnail = pick_thumbnail(item);
    RemoteEntry {
        id: vstr(item.get("file_id")).or_else_nonempty(|| vstr(item.get("fileId"))),
        name: name.clone(),
        path: if name.is_empty() {
            String::new()
        } else {
            join_path(parent, &name)
        },
        is_dir,
        size,
        modified,
        created,
        thumbnail,
        raw: Some(item.clone()),
    }
}

/// 小工具：`String` 为空时回退。
trait OrElseNonEmpty {
    fn or_else_nonempty<F: FnOnce() -> String>(self, f: F) -> String;
}
impl OrElseNonEmpty for String {
    fn or_else_nonempty<F: FnOnce() -> String>(self, f: F) -> String {
        if self.trim().is_empty() {
            f()
        } else {
            self
        }
    }
}

/// 当前 drive_id（缺省时去 `/v2/user/get` 补全）。
async fn drive_id_of(drive: &AlipanDrive) -> Result<String> {
    let s = drive.api.snapshot();
    if !s.drive_id.trim().is_empty() {
        return Ok(s.drive_id);
    }
    drive.ensure_identity().await?;
    let s = drive.api.snapshot();
    if s.drive_id.trim().is_empty() {
        return Err(Error::other(
            "阿里云盘未取到默认 drive_id：请重新登录（/v2/user/get 未返回 default_drive_id）",
        ));
    }
    Ok(s.drive_id)
}

/// 拉取某目录的全部子项（自动翻页）。
pub(crate) async fn list_children(
    drive: &AlipanDrive,
    dir_id: &str,
    dir_path: &str,
) -> Result<Vec<RemoteEntry>> {
    let drive_id = drive_id_of(drive).await?;
    let mut out = Vec::new();
    let mut marker: Option<String> = None;
    for page in 0..MAX_PAGES {
        let mut body = json!({
            "drive_id": drive_id,
            "parent_file_id": dir_id,
            "limit": PAGE_LIMIT,
            "order_by": "name",
            "order_direction": "ASC",
        });
        if let Some(m) = &marker {
            body["marker"] = json!(m);
        }
        let data = drive
            .api
            .post(&format!("{API_BASE}/adrive/v3/file/list"), &body)
            .await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let e = entry_from_item(it, dir_path);
            if !e.name.is_empty() {
                out.push(e);
            }
        }
        let next = vstr(data.get("next_marker"));
        if next.is_empty() || empty {
            break;
        }
        marker = Some(next);
        if page + 1 == MAX_PAGES {
            break;
        }
    }
    Ok(out)
}

/// 列目录。
pub(crate) async fn list(drive: &AlipanDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let p = norm_path(path);
    let dir = resolve(drive, &p).await?;
    if !dir.is_dir {
        return Err(Error::other(format!("阿里云盘：{p} 不是目录")));
    }
    let children = list_children(drive, &dir.id, &dir.path).await?;
    for e in &children {
        drive.cache_put(&e.path, e.clone());
        drive.cache_put_id_path(&e.id, &e.path);
    }
    Ok(children)
}

/// 解析路径 → 条目（逐级列目录匹配文件名）。
pub(crate) async fn resolve(drive: &AlipanDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Some(e) = drive.cache_get(&p) {
        return Ok(e);
    }
    let comps: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    let mut parent_id = ROOT_ID.to_string();
    let mut parent_path = "/".to_string();
    let mut cur = root_entry();
    for comp in comps {
        let path_here = join_path(&parent_path, comp);
        if let Some(e) = drive.cache_get(&path_here) {
            parent_id = e.id.clone();
            parent_path = e.path.clone();
            cur = e;
            continue;
        }
        let children = list_children(drive, &parent_id, &parent_path).await?;
        let Some(e) = children.into_iter().find(|e| e.name == comp) else {
            return Err(Error::not_found(format!(
                "阿里云盘不存在：{p}（缺少 {comp}）"
            )));
        };
        drive.cache_put(&e.path, e.clone());
        drive.cache_put_id_path(&e.id, &e.path);
        parent_id = e.id.clone();
        parent_path = e.path.clone();
        cur = e;
    }
    Ok(cur)
}

/// 解析目录并返回 file_id（根目录 `root`）。
pub(crate) async fn resolve_dir_id(drive: &AlipanDrive, path: &str) -> Result<String> {
    let e = resolve(drive, path).await?;
    if !e.is_dir {
        return Err(Error::other(format!(
            "阿里云盘：{} 不是目录",
            norm_path(path)
        )));
    }
    Ok(e.id)
}

/// 取某目录的显示路径（用于搜索结果拼路径）；未知返回 `None`。
#[allow(dead_code)]
pub(crate) async fn dir_path_of(drive: &AlipanDrive, dir_id: &str) -> Option<String> {
    if dir_id.is_empty() || dir_id == ROOT_ID || dir_id == "/" {
        return Some("/".to_string());
    }
    if let Some(p) = drive.cache_path_of_id(dir_id) {
        return Some(p);
    }
    let index = build_dir_index(drive, 300).await;
    index.get(dir_id).cloned()
}

/// 从根开始 BFS 列出目录 id → 路径（限深/限量，避免大账号翻全盘）。
pub(crate) async fn build_dir_index(
    drive: &AlipanDrive,
    max_dirs: usize,
) -> HashMap<String, String> {
    let mut index: HashMap<String, String> = HashMap::new();
    index.insert(ROOT_ID.to_string(), "/".to_string());
    index.insert("/".to_string(), "/".to_string());
    let mut queue: std::collections::VecDeque<(String, String)> =
        std::collections::VecDeque::new();
    queue.push_back((ROOT_ID.to_string(), "/".to_string()));
    while let Some((id, path)) = queue.pop_front() {
        if index.len() >= max_dirs {
            break;
        }
        let children = match list_children(drive, &id, &path).await {
            Ok(c) => c,
            Err(_) => continue,
        };
        for e in children {
            if !e.is_dir || e.id.is_empty() {
                continue;
            }
            if index.contains_key(&e.id) {
                continue;
            }
            let p = join_path(&path, &e.name);
            drive.cache_put(&p, e.clone());
            drive.cache_put_id_path(&e.id, &p);
            index.insert(e.id.clone(), p.clone());
            queue.push_back((e.id.clone(), p));
            if index.len() >= max_dirs {
                break;
            }
        }
    }
    index
}

/// 递归创建目录（逐级解析/创建）。
pub(crate) async fn ensure_dir(drive: &AlipanDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    let drive_id = drive_id_of(drive).await?;
    let comps: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    let mut parent_path = "/".to_string();
    let mut parent_id = ROOT_ID.to_string();
    let mut cur = root_entry();
    for comp in comps {
        let path_here = join_path(&parent_path, comp);
        if let Some(e) = drive.cache_get(&path_here) {
            if !e.is_dir {
                return Err(Error::other(format!(
                    "阿里云盘：{path_here} 已存在且不是目录"
                )));
            }
            parent_id = e.id.clone();
            parent_path = e.path.clone();
            cur = e;
            continue;
        }
        // 先看父目录现有子项（避免重复创建）。
        let children = list_children(drive, &parent_id, &parent_path).await?;
        if let Some(e) = children.into_iter().find(|e| e.name == comp) {
            if !e.is_dir {
                return Err(Error::other(format!(
                    "阿里云盘：{path_here} 已存在且不是目录"
                )));
            }
            drive.cache_put(&e.path, e.clone());
            drive.cache_put_id_path(&e.id, &e.path);
            parent_id = e.id.clone();
            parent_path = e.path.clone();
            cur = e;
            continue;
        }
        let body = json!({
            "drive_id": drive_id,
            "parent_file_id": parent_id,
            "name": comp,
            "type": "folder",
            "check_name_mode": "refuse",
        });
        match drive
            .api
            .post(&format!("{API_BASE}/adrive/v2/file/createWithFolders"), &body)
            .await
        {
            Ok(data) => {
                let id = vstr(data.get("file_id")).or_else_nonempty(|| vstr(data.get("fileId")));
                let actual = {
                    let n = vstr(data.get("name"));
                    if n.is_empty() {
                        vstr(data.get("file_name"))
                    } else {
                        n
                    }
                };
                let actual = if actual.is_empty() { comp.to_string() } else { actual };
                let e = RemoteEntry {
                    id: id.clone(),
                    name: actual.clone(),
                    path: join_path(&parent_path, &actual),
                    is_dir: true,
                    modified: parse_time(&vstr(data.get("updated_at"))).or_else(|| Some(wp_core::util::now_ts())),
                    created: parse_time(&vstr(data.get("created_at"))).or_else(|| Some(wp_core::util::now_ts())),
                    raw: Some(data),
                    ..Default::default()
                };
                drive.cache_put(&e.path, e.clone());
                drive.cache_put_id_path(&e.id, &e.path);
                parent_id = e.id.clone();
                parent_path = e.path.clone();
                cur = e;
            }
            Err(e) => {
                // 并发/重试下可能已被创建：重新列父目录确认。
                let msg = format!("{e}");
                let children = list_children(drive, &parent_id, &parent_path).await?;
                if let Some(found) = children.into_iter().find(|x| x.name == comp && x.is_dir) {
                    drive.cache_put(&found.path, found.clone());
                    drive.cache_put_id_path(&found.id, &found.path);
                    parent_id = found.id.clone();
                    parent_path = found.path.clone();
                    cur = found;
                    continue;
                }
                return Err(Error::other(format!(
                    "阿里云盘创建目录 {path_here} 失败：{msg}"
                )));
            }
        }
    }
    Ok(cur)
}

/// 重命名（同目录内改名）。
pub(crate) async fn rename(drive: &AlipanDrive, path: &str, new_name: &str) -> Result<RemoteEntry> {
    let name = new_name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Err(Error::other("阿里云盘：新名称不能为空，且不能包含路径分隔符"));
    }
    let drive_id = drive_id_of(drive).await?;
    let old = resolve(drive, path).await?;
    if old.path == "/" || old.id == ROOT_ID {
        return Err(Error::other("不能重命名根目录"));
    }
    let body = json!({
        "drive_id": drive_id,
        "file_id": old.id,
        "name": name,
        "check_name_mode": "refuse",
    });
    let data = drive
        .api
        .post(&format!("{API_BASE}/adrive/v3/file/update"), &body)
        .await?;
    let actual = vstr(data.get("name"));
    let actual = if actual.is_empty() { name.to_string() } else { actual };
    let parent = wp_core::util::parent_path(&old.path);
    let entry = RemoteEntry {
        id: old.id.clone(),
        name: actual.clone(),
        path: join_path(&parent, &actual),
        is_dir: old.is_dir,
        size: old.size,
        modified: parse_time(&vstr(data.get("updated_at"))).or(old.modified),
        created: old.created,
        thumbnail: old.thumbnail.clone(),
        raw: Some(data),
    };
    drive.clear_cache();
    drive.cache_put(&entry.path, entry.clone());
    drive.cache_put_id_path(&entry.id, &entry.path);
    Ok(entry)
}

/// 删除（进回收站）。
pub(crate) async fn delete(drive: &AlipanDrive, paths: &[String]) -> Result<OpReport> {
    if paths.is_empty() {
        return Ok(OpReport::default());
    }
    let mut ids: Vec<(String, String)> = Vec::with_capacity(paths.len());
    let mut report = OpReport::default();
    for p in paths {
        let e = match resolve(drive, p).await {
            Ok(e) => e,
            Err(err) => {
                report.fail(format!("{p}：{err}"));
                continue;
            }
        };
        if e.path == "/" || e.id == ROOT_ID || e.id == "/" {
            report.fail(format!("{p}：不能删除根目录"));
            continue;
        }
        ids.push((p.clone(), e.id));
    }
    let drive_id = drive_id_of(drive).await?;
    for (p, id) in ids {
        let body = json!({"drive_id": drive_id, "file_id": id});
        match drive
            .api
            .post(&format!("{API_BASE}/v2/recyclebin/trash"), &body)
            .await
        {
            Ok(_) => report.success(),
            Err(e) => report.fail(format!("{p}：{e}")),
        }
    }
    drive.clear_cache();
    Ok(report)
}

/// 批量移动 / 复制到目标目录（逐条执行）。
pub(crate) async fn move_or_copy(
    drive: &AlipanDrive,
    paths: &[String],
    dest_dir: &str,
    is_move: bool,
) -> Result<OpReport> {
    if paths.is_empty() {
        return Ok(OpReport::default());
    }
    let drive_id = drive_id_of(drive).await?;
    let dest = resolve(drive, dest_dir).await?;
    if !dest.is_dir {
        return Err(Error::other(format!(
            "阿里云盘：目标 {} 不是目录",
            norm_path(dest_dir)
        )));
    }
    let mut report = OpReport::default();
    let mut items: Vec<(String, RemoteEntry)> = Vec::new();
    for p in paths {
        match resolve(drive, p).await {
            Ok(e) => {
                if e.path == "/" || e.id == ROOT_ID || e.id == "/" {
                    report.fail(format!("{p}：不能移动/复制根目录"));
                    continue;
                }
                items.push((p.clone(), e));
            }
            Err(err) => report.fail(format!("{p}：{err}")),
        }
    }
    for (p, e) in items {
        let (url, body) = if is_move {
            (
                format!("{API_BASE}/adrive/v3/file/move"),
                json!({
                    "drive_id": drive_id,
                    "file_id": e.id,
                    "to_parent_file_id": dest.id,
                    "check_name_mode": "refuse",
                }),
            )
        } else {
            (
                format!("{API_BASE}/v2/file/copy"),
                json!({
                    "drive_id": drive_id,
                    "file_id": e.id,
                    "to_drive_id": drive_id,
                    "to_parent_file_id": dest.id,
                    "auto_rename": false,
                    "check_name_mode": "refuse",
                }),
            )
        };
        match drive.api.post(&url, &body).await
        {
            Ok(_) => report.success(),
            Err(err) => report.fail(format!("{p}：{err}")),
        }
    }
    drive.clear_cache();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_iso_and_compact_times() {
        assert_eq!(parse_time("2025-01-18T18:27:48.937+08:00"), Some(1737196068));
        assert_eq!(parse_time("2025-01-18T10:27:48Z"), Some(1737196068));
        assert_eq!(parse_time("20250118182750"), Some(1737196070));
        assert_eq!(parse_time("2025-01-18 18:27:48"), Some(1737196068));
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("not-a-time"), None);
    }

    #[test]
    fn pick_thumbnail_shapes() {
        assert_eq!(
            pick_thumbnail(&json!({"thumbnail": "https://x/t.jpg"})).as_deref(),
            Some("https://x/t.jpg")
        );
        assert_eq!(
            pick_thumbnail(&json!({"thumbnail": {"url": "https://x/t2.jpg"}})).as_deref(),
            Some("https://x/t2.jpg")
        );
        assert_eq!(
            pick_thumbnail(&json!({"image_media_metadata": {"thumbnail": "https://x/t3.jpg"}})).as_deref(),
            Some("https://x/t3.jpg")
        );
        assert_eq!(
            pick_thumbnail(&json!({"video_media_metadata": {"cover_url": "https://x/c.jpg"}})).as_deref(),
            Some("https://x/c.jpg")
        );
        assert_eq!(pick_thumbnail(&json!({"thumbnail": "  "})), None);
        assert_eq!(pick_thumbnail(&json!({})), None);
    }

    #[test]
    fn entry_from_item_folder_and_file() {
        let folder = json!({"file_id":"F1","parent_file_id":"root","name":"AI空间","type":"folder","size":0,"created_at":"2026-12-31T00:02:49.402+08:00","updated_at":"2026-12-31T00:02:49.402+08:00"});
        let e = entry_from_item(&folder, "/");
        assert_eq!(e.id, "F1");
        assert_eq!(e.path, "/AI空间");
        assert!(e.is_dir);
        assert!(e.modified.is_some());

        let file = json!({"file_id":"F2","name":"a.pdf","type":"file","size":123,"thumbnail":"https://x/s.jpg","created_at":"2026-01-01T00:00:00Z"});
        let e = entry_from_item(&file, "/docs");
        assert_eq!(e.id, "F2");
        assert_eq!(e.path, "/docs/a.pdf");
        assert!(!e.is_dir);
        assert_eq!(e.size, 123);
        assert_eq!(e.thumbnail.as_deref(), Some("https://x/s.jpg"));
        assert!(e.created.is_some());

        // 兼容驼峰字段（旧接口）
        let camel = json!({"fileId":"F3","name":"b.txt","type":"file","size":9,"parentFileId":"root"});
        let e = entry_from_item(&camel, "/");
        assert_eq!(e.id, "F3");
        assert_eq!(e.path, "/b.txt");
    }

    #[test]
    fn cache_expires_and_maps_ids() {
        let mut c = PathCache::new(Duration::from_millis(20));
        let e = RemoteEntry::dir("d", "/d").with_id("ID1");
        c.put("/d", e);
        assert_eq!(c.get("/d").unwrap().id, "ID1");
        assert_eq!(c.path_of_id("ID1").as_deref(), Some("/d"));
        std::thread::sleep(Duration::from_millis(35));
        assert!(c.get("/d").is_none());
    }

    #[test]
    fn root_entry_is_root() {
        let r = root_entry();
        assert_eq!(r.path, "/");
        assert_eq!(r.id, "root");
        assert!(r.is_dir);
    }

    #[test]
    fn or_else_nonempty_helper() {
        assert_eq!(String::new().or_else_nonempty(|| "x".into()), "x");
        assert_eq!("a".to_string().or_else_nonempty(|| "x".into()), "a");
    }
}
