//! 移动云盘文件浏览与管理。
//!
//! 文件按 `fileId` 定位（根目录固定 `"/"`），逻辑路径在适配器内解析：
//! `POST /hcy/file/list {parentFileId, pageInfo:{pageSize:100,pageCursor}}` 逐页列出子项；
//! 建目录 `/hcy/file/create`、改名 `/hcy/file/update`、移动 `/hcy/file/batchMove`、
//! 复制 `/hcy/file/batchCopy`、删除（进回收站）`/hcy/recyclebin/batchTrash`。
//!
//! 注意：批量操作的 `fileIds` 必须是**纯 fileId**（传 `"/"+id` 会 `04000010 资源不存在`）；
//! 普通删除进回收站，回收站内彻底删除用 `/hcy/file/batchDelete`（见 [`crate::recycle`]）。

use crate::api::{vstr, PERSONAL_BASE};
use crate::api::ReqOpts;
use crate::YidongDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::util::{join_path, norm_path, parent_path};
use wp_core::{Error, Result};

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
        id: "/".to_string(),
        name: String::new(),
        path: "/".to_string(),
        is_dir: true,
        ..Default::default()
    }
}

/// 解析 ISO8601 时间（`2025-01-18T18:27:48.937+08:00`）或 `YYYYMMDDHHMMSS`。
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.timestamp());
    }
    // 紧凑时间（搜索结果：`20250118182750`），按北京时间解释。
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

/// 从 `thumbnailUrls` 取一张缩略图地址。
///
/// 实测结构为 `[{"style":"Small","url":"..."},{"style":"Large","url":"..."}]`；
/// 兼容对象映射（`{"Small":"..."}`）与直接字符串。
pub(crate) fn pick_thumbnail(v: &Value) -> Option<String> {
    fn non_empty(s: Option<&str>) -> Option<String> {
        s.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
    match v {
        Value::Array(arr) => {
            for want in ["Small", "small", "Large", "large"] {
                for it in arr {
                    let style = it.get("style").and_then(Value::as_str).unwrap_or("");
                    if style.eq_ignore_ascii_case(want) {
                        if let Some(u) = non_empty(it.get("url").and_then(Value::as_str)) {
                            return Some(u);
                        }
                    }
                }
            }
            arr.iter()
                .find_map(|it| non_empty(it.get("url").and_then(Value::as_str)))
        }
        Value::Object(map) => {
            for key in ["Small", "small", "Large", "large", "Middle", "middle"] {
                if let Some(u) = non_empty(map.get(key).and_then(Value::as_str)) {
                    return Some(u);
                }
            }
            None
        }
        Value::String(s) => non_empty(Some(s.as_str())),
        _ => None,
    }
}

/// 列表/搜索项 → 统一条目。
pub(crate) fn entry_from_item(item: &Value, parent: &str) -> RemoteEntry {
    let name = vstr(item.get("name"));
    let is_dir = vstr(item.get("type")) == "folder";
    let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
    let modified = parse_time(&vstr(item.get("updatedAt")));
    let created = parse_time(&vstr(item.get("createdAt")));
    let thumbnail = item.get("thumbnailUrls").and_then(pick_thumbnail);
    RemoteEntry {
        id: vstr(item.get("fileId")),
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

/// 拉取某目录的全部子项（自动翻页）。
pub(crate) async fn list_children(
    drive: &YidongDrive,
    dir_id: &str,
    dir_path: &str,
) -> Result<Vec<RemoteEntry>> {
    let url = format!("{PERSONAL_BASE}/file/list");
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    for page in 0..200 {
        let body = json!({
            "pageInfo": {"pageSize": 100, "pageCursor": cursor},
            "orderBy": "updated_at",
            "orderDirection": "DESC",
            "parentFileId": dir_id,
            "imageThumbnailStyleList": ["Small", "Large"],
        });
        let data = drive.api.post(&url, &body, ReqOpts::standard()).await?;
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
        let next = vstr(data.get("nextPageCursor"));
        if next.is_empty() || empty {
            break;
        }
        cursor = Some(next);
        if page == 199 {
            break;
        }
    }
    Ok(out)
}

/// 列目录。
pub(crate) async fn list(drive: &YidongDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let p = norm_path(path);
    let dir = resolve(drive, &p).await?;
    if !dir.is_dir {
        return Err(Error::other(format!("移动云盘：{p} 不是目录")));
    }
    let children = list_children(drive, &dir.id, &dir.path).await?;
    for e in &children {
        drive.cache_put(&e.path, e.clone());
        drive.cache_put_id_path(&e.id, &e.path);
    }
    Ok(children)
}

/// 解析路径 → 条目（逐级列目录匹配文件名）。
pub(crate) async fn resolve(drive: &YidongDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Some(e) = drive.cache_get(&p) {
        return Ok(e);
    }
    let comps: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    let mut parent_id = "/".to_string();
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
                "移动云盘不存在：{p}（缺少 {comp}）"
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

/// 解析目录并返回 fileId（根目录 `/`）。
pub(crate) async fn resolve_dir_id(drive: &YidongDrive, path: &str) -> Result<String> {
    let e = resolve(drive, path).await?;
    if !e.is_dir {
        return Err(Error::other(format!(
            "移动云盘：{} 不是目录",
            norm_path(path)
        )));
    }
    Ok(e.id)
}

/// 取某目录的显示路径（用于搜索结果拼路径）；未知返回 `None`。
#[allow(dead_code)]
pub(crate) async fn dir_path_of(drive: &YidongDrive, dir_id: &str) -> Option<String> {
    if dir_id.is_empty() || dir_id == "/" || dir_id == "root" {
        return Some("/".to_string());
    }
    if let Some(p) = drive.cache_path_of_id(dir_id) {
        return Some(p);
    }
    let index = build_dir_index(drive, 300).await;
    index.get(dir_id).cloned()
}

/// 从根开始 BFS 列出目录 id → 路径（限深/限量，避免大账号翻全盘）。
pub(crate) async fn build_dir_index(drive: &YidongDrive, max_dirs: usize) -> HashMap<String, String> {
    let mut index: HashMap<String, String> = HashMap::new();
    index.insert("/".to_string(), "/".to_string());
    index.insert("root".to_string(), "/".to_string());
    let mut queue: std::collections::VecDeque<(String, String)> = std::collections::VecDeque::new();
    queue.push_back(("/".to_string(), "/".to_string()));
    while let Some((id, path)) = queue.pop_front() {
        if index.len() >= max_dirs {
            break;
        }
        let children = match list_children(drive, &id, &path).await {
            Ok(c) => c,
            Err(_) => continue,
        };
        for e in children {
            if e.is_dir && !index.contains_key(&e.id) {
                index.insert(e.id.clone(), e.path.clone());
                drive.cache_put_id_path(&e.id, &e.path);
                queue.push_back((e.id, e.path));
                if index.len() >= max_dirs {
                    break;
                }
            }
        }
    }
    index
}

/// 新建目录（返回服务端条目）。
async fn create_dir(drive: &YidongDrive, parent_id: &str, parent_path: &str, name: &str) -> Result<RemoteEntry> {
    let body = json!({
        "parentFileId": parent_id,
        "name": name,
        "description": "",
        "type": "folder",
        "fileRenameMode": "force_rename",
    });
    let data = drive
        .api
        .post(&format!("{PERSONAL_BASE}/file/create"), &body, ReqOpts::standard())
        .await?;
    let actual = {
        let n = vstr(data.get("fileName"));
        if n.is_empty() {
            name.to_string()
        } else {
            n
        }
    };
    Ok(RemoteEntry {
        id: vstr(data.get("fileId")),
        name: actual.clone(),
        path: join_path(parent_path, &actual),
        is_dir: true,
        created: parse_time(&vstr(data.get("createdAt"))),
        modified: parse_time(&vstr(data.get("updatedAt"))),
        raw: Some(data),
        ..Default::default()
    })
}

/// 递归确保目录存在（逐级创建）；返回最终目录条目。
pub(crate) async fn ensure_dir(drive: &YidongDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    let comps: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    let mut parent_id = "/".to_string();
    let mut parent_path = "/".to_string();
    let mut cur = root_entry();
    for comp in comps {
        let children = list_children(drive, &parent_id, &parent_path).await?;
        if let Some(e) = children.into_iter().find(|e| e.name == comp) {
            if !e.is_dir {
                return Err(Error::other(format!(
                    "移动云盘路径冲突：{} 已是文件，不能再建同名目录",
                    e.path
                )));
            }
            drive.cache_put(&e.path, e.clone());
            drive.cache_put_id_path(&e.id, &e.path);
            parent_id = e.id.clone();
            parent_path = e.path.clone();
            cur = e;
        } else {
            let e = create_dir(drive, &parent_id, &parent_path, comp).await?;
            drive.cache_put(&e.path, e.clone());
            drive.cache_put_id_path(&e.id, &e.path);
            parent_id = e.id.clone();
            parent_path = e.path.clone();
            cur = e;
            // 新目录同名冲突时的服务端自动改名：重新按名字找一次。
            if cur.name != comp {
                let children = list_children(drive, &parent_id, &parent_path).await?;
                if let Some(found) = children.into_iter().find(|e| e.name == comp) {
                    drive.cache_put(&found.path, found.clone());
                    cur = found;
                }
            }
        }
    }
    Ok(cur)
}

/// 重命名（同目录内改名）。
pub(crate) async fn rename(drive: &YidongDrive, path: &str, new_name: &str) -> Result<RemoteEntry> {
    let name = new_name.trim();
    if name.is_empty() {
        return Err(Error::other("新名称不能为空"));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(Error::other("名称不能包含路径分隔符"));
    }
    let old = resolve(drive, path).await?;
    let body = json!({
        "fileId": old.id,
        "name": name,
        "description": "",
    });
    let data = drive
        .api
        .post(&format!("{PERSONAL_BASE}/file/update"), &body, ReqOpts::standard())
        .await?;
    let actual = {
        let n = vstr(data.get("name"));
        if n.is_empty() {
            name.to_string()
        } else {
            n
        }
    };
    let parent = parent_path(&old.path);
    let entry = RemoteEntry {
        id: vstr(data.get("fileId")),
        name: actual.clone(),
        path: join_path(&parent, &actual),
        is_dir: old.is_dir,
        size: old.size,
        modified: parse_time(&vstr(data.get("updatedAt"))).or(old.modified),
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
pub(crate) async fn delete(drive: &YidongDrive, paths: &[String]) -> Result<OpReport> {
    if paths.is_empty() {
        return Ok(OpReport::default());
    }
    let mut ids = Vec::with_capacity(paths.len());
    for p in paths {
        let e = resolve(drive, p).await?;
        if e.path == "/" || e.id == "/" {
            return Err(Error::other("不能删除根目录"));
        }
        ids.push(e.id);
    }
    let body = json!({ "fileIds": ids });
    let data = drive
        .api
        .post(
            &format!("{PERSONAL_BASE}/recyclebin/batchTrash"),
            &body,
            ReqOpts::standard(),
        )
        .await?;
    let task_id = vstr(data.get("taskId"));
    drive.clear_cache();
    Ok(crate::recycle::wait_task_report(drive, &task_id, ids.len()).await)
}

/// 批量移动 / 复制到目标目录。
pub(crate) async fn move_or_copy(
    drive: &YidongDrive,
    paths: &[String],
    dest_dir: &str,
    is_move: bool,
) -> Result<OpReport> {
    if paths.is_empty() {
        return Ok(OpReport::default());
    }
    let dest = resolve(drive, dest_dir).await?;
    if !dest.is_dir {
        return Err(Error::other(format!(
            "移动云盘：目标 {} 不是目录",
            norm_path(dest_dir)
        )));
    }
    let mut ids = Vec::with_capacity(paths.len());
    for p in paths {
        let e = resolve(drive, p).await?;
        if e.path == "/" || e.id == "/" {
            return Err(Error::other("不能移动/复制根目录"));
        }
        ids.push(e.id);
    }
    let endpoint = if is_move {
        "file/batchMove"
    } else {
        "file/batchCopy"
    };
    let body = json!({ "fileIds": ids, "toParentFileId": dest.id });
    let data = drive
        .api
        .post(
            &format!("{PERSONAL_BASE}/{endpoint}"),
            &body,
            ReqOpts::standard(),
        )
        .await?;
    let task_id = vstr(data.get("taskId"));
    drive.clear_cache();
    Ok(crate::recycle::wait_task_report(drive, &task_id, ids.len()).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_iso_and_compact_times() {
        assert_eq!(parse_time("2025-01-18T18:27:48.937+08:00"), Some(1737196068));
        assert_eq!(parse_time("20250118182750"), Some(1737196070));
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("not-a-time"), None);
    }

    #[test]
    fn pick_thumbnail_shapes() {
        let arr = json!([{"style":"Large","url":"https://x/l.png"},{"style":"Small","url":"https://x/s.png"}]);
        assert_eq!(pick_thumbnail(&arr).as_deref(), Some("https://x/s.png"));
        let arr2 = json!([{"style":"Large","url":"https://x/l.png"}]);
        assert_eq!(pick_thumbnail(&arr2).as_deref(), Some("https://x/l.png"));
        let obj = json!({"small":"https://x/s.png","Large":"https://x/l.png"});
        assert_eq!(pick_thumbnail(&obj).as_deref(), Some("https://x/s.png"));
        assert_eq!(pick_thumbnail(&json!("https://x/a.png")).as_deref(), Some("https://x/a.png"));
        assert_eq!(pick_thumbnail(&json!([])), None);
        assert_eq!(pick_thumbnail(&Value::Null), None);
    }

    #[test]
    fn entry_from_item_folder_and_file() {
        let folder = json!({"fileId":"F1","parentFileId":"/","name":"AI空间","type":"folder","category":"folder","size":null,"createdAt":"2026-12-31T00:02:49.402+08:00","updatedAt":"2026-12-31T00:02:49.402+08:00","thumbnailUrls":[]});
        let e = entry_from_item(&folder, "/");
        assert_eq!(e.id, "F1");
        assert_eq!(e.path, "/AI空间");
        assert!(e.is_dir);
        assert_eq!(e.size, 0);
        assert!(e.modified.is_some());

        let file = json!({"fileId":"F2","name":"a.pdf","type":"file","size":123,"thumbnailUrls":[{"style":"Small","url":"https://x/s.png"}]});
        let e = entry_from_item(&file, "/docs");
        assert_eq!(e.path, "/docs/a.pdf");
        assert!(!e.is_dir);
        assert_eq!(e.size, 123);
        assert_eq!(e.thumbnail.as_deref(), Some("https://x/s.png"));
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
        assert_eq!(r.id, "/");
        assert!(r.is_dir);
    }
}
