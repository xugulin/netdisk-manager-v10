//! 谷歌云盘文件浏览与管理（Drive REST API v3）。
//!
//! 文件以 **fileId** 定位；逻辑路径（根 `/`）在适配器内逐级解析：每一级用
//! `q = '<parentId>' in parents and name = '<name>' and trashed = false` 查子项。
//! 根目录 `/` 对应 Drive 的 `root` 别名（内部映射为 `root`，对外条目 id 仍是 `/`）。
//!
//! * 列目录：`GET /files?q='<id>' in parents and trashed=false`
//! * 建目录：`POST /files {name, mimeType: application/vnd.google-apps.folder, parents}`
//! * 重命名：`PATCH /files/{id} {name}`
//! * 移动：`PATCH /files/{id}?addParents=&removeParents=`
//! * 复制：`POST /files/{id}/copy`（目录递归复制）
//! * 删除（进回收站）：`PATCH /files/{id} {trashed:true}`

use crate::api::{v_u64, vstr, Api};
use crate::GdriveDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::util::{join_path, norm_path, parent_path};
use wp_core::{Error, Result};

pub(crate) const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

/// 列表/查询统一返回的字段集（`size` 在 Drive JSON 里是字符串，解析时兼容数字）。
pub(crate) const FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime,createdTime,parents,webViewLink,webContentLink,thumbnailLink,trashed,ownedByMe,capabilities(canEdit,canTrash,canDelete)";

/// 单页最大条数（Drive 上限 1000）。
pub(crate) const PAGE_SIZE: &str = "1000";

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
        if !entry.id.is_empty() {
            self.by_id.insert(entry.id.clone(), path.to_string());
        }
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

/// 根目录条目（对外约定：id/path 均为 `/`）。
pub(crate) fn root_entry() -> RemoteEntry {
    RemoteEntry {
        id: "/".to_string(),
        name: String::new(),
        path: "/".to_string(),
        is_dir: true,
        ..Default::default()
    }
}

/// 是否为根目录标识（`/`、空串或 Drive 的 `root` 别名）。
pub(crate) fn is_root_id(id: &str) -> bool {
    let t = id.trim();
    t.is_empty() || t == "/" || t == "root"
}

/// 把逻辑根 `/` 映射为 Drive API 的父目录 id（`root`），其余原样返回。
pub(crate) fn parent_api_id(id: &str) -> &str {
    if is_root_id(id) {
        "root"
    } else {
        id
    }
}

/// 取 Drive 根目录的真实 id（`files/root`），结果缓存在适配器里。
pub(crate) async fn root_id(drive: &GdriveDrive) -> String {
    {
        let g = drive.root_id.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = g.as_ref() {
            return id.clone();
        }
    }
    let got = drive
        .api
        .get_json("/files/root", &[("fields", "id")], "获取根目录")
        .await
        .ok()
        .and_then(|v| {
            let id = vstr(v.get("id"));
            if id.is_empty() {
                None
            } else {
                Some(id)
            }
        })
        .unwrap_or_else(|| "root".to_string());
    let mut g = drive.root_id.lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(got.clone());
    got
}

/// 解析 Drive 的 RFC3339 时间（如 `2025-01-18T18:27:48.937Z`）。
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.timestamp());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.fZ",
        "%Y-%m-%dT%H:%M:%SZ",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(t, fmt) {
            use chrono::TimeZone;
            return Some(chrono::Utc.from_utc_datetime(&ndt).timestamp());
        }
    }
    None
}

/// Drive 查询串转义：`\` → `\\`，`'` → `\'`。
pub(crate) fn escape_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            _ => out.push(ch),
        }
    }
    out
}

/// 把一个 Drive `files` 资源转成 [`RemoteEntry`]。
pub(crate) fn entry_from_item(item: &Value, parent_path: &str) -> RemoteEntry {
    let mime = vstr(item.get("mimeType"));
    let is_dir = mime == FOLDER_MIME;
    let name = vstr(item.get("name"));
    let size = if is_dir { 0 } else { v_u64(item.get("size")) };
    let thumb = vstr(item.get("thumbnailLink"));
    let modified = parse_time(&vstr(item.get("modifiedTime")));
    let created = parse_time(&vstr(item.get("createdTime")));
    RemoteEntry {
        id: vstr(item.get("id")),
        path: join_path(parent_path, &name),
        name,
        is_dir,
        size,
        modified,
        created,
        thumbnail: if thumb.is_empty() { None } else { Some(thumb) },
        raw: Some(item.clone()),
    }
}

/// 条目的 mimeType（从 `raw` 里读；未知为空）。
pub(crate) fn mime_of(entry: &RemoteEntry) -> String {
    entry
        .raw
        .as_ref()
        .map(|r| vstr(r.get("mimeType")))
        .unwrap_or_default()
}

/// 是否是 Google 原生文档（Docs/Sheets/Slides/Drawings…，不能 `alt=media` 下载）。
pub(crate) fn is_google_native(entry: &RemoteEntry) -> bool {
    let m = mime_of(entry);
    m.starts_with("application/vnd.google-apps.") && m != FOLDER_MIME
}

/// 按 q 查询并翻页（`parent_path` 用于拼结果路径；全盘查询传 `/`，之后用
/// [`path_of_id`] 修正路径）。
pub(crate) async fn list_by_query(
    drive: &GdriveDrive,
    q: &str,
    parent_path: &str,
    max_pages: usize,
) -> Result<Vec<RemoteEntry>> {
    let fields = format!("nextPageToken,files({FILE_FIELDS})");
    let mut out = Vec::new();
    let mut page_token: Option<String> = None;
    for page in 0..max_pages {
        let mut query: Vec<(&str, &str)> = vec![
            ("q", q),
            ("fields", &fields),
            ("pageSize", PAGE_SIZE),
            ("supportsAllDrives", "true"),
            ("includeItemsFromAllDrives", "true"),
        ];
        if let Some(t) = page_token.as_deref() {
            query.push(("pageToken", t));
        }
        let data = drive
            .api
            .get_json("/files", &query, "列出文件")
            .await?;
        let items = data
            .get("files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let e = entry_from_item(it, parent_path);
            if !e.name.is_empty() {
                out.push(e);
            }
        }
        let next = vstr(data.get("nextPageToken"));
        if next.is_empty() || empty || page + 1 >= max_pages {
            break;
        }
        page_token = Some(next);
    }
    Ok(out)
}

/// 拉取某目录的全部子项（自动翻页）。
pub(crate) async fn list_children(
    drive: &GdriveDrive,
    dir_id: &str,
    dir_path: &str,
) -> Result<Vec<RemoteEntry>> {
    let q = format!(
        "'{}' in parents and trashed = false",
        escape_query(parent_api_id(dir_id))
    );
    list_by_query(drive, &q, dir_path, 50).await
}

/// 在某目录下按名字找一个子项（同名多份时取第一份）。
pub(crate) async fn find_child(
    drive: &GdriveDrive,
    parent_id: &str,
    parent_path: &str,
    name: &str,
) -> Result<Option<RemoteEntry>> {
    let q = format!(
        "'{}' in parents and name = '{}' and trashed = false",
        escape_query(parent_api_id(parent_id)),
        escape_query(name)
    );
    let mut items = list_by_query(drive, &q, parent_path, 1).await?;
    Ok(if items.is_empty() {
        None
    } else {
        Some(items.remove(0))
    })
}

/// 列目录。
pub(crate) async fn list(drive: &GdriveDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let p = norm_path(path);
    let dir = resolve(drive, &p).await?;
    if !dir.is_dir {
        return Err(Error::other(format!("谷歌云盘：{p} 不是目录")));
    }
    let children = list_children(drive, &dir.id, &dir.path).await?;
    for e in &children {
        drive.cache_put(&e.path, e.clone());
        drive.cache_put_id_path(&e.id, &e.path);
    }
    Ok(children)
}

/// 解析路径 → 条目（逐级按名字查找）。
pub(crate) async fn resolve(drive: &GdriveDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Some(e) = drive.cache_get(&p) {
        return Ok(e);
    }
    let comps: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    let mut parent_id = "/".to_string();
    let mut parent_path_s = "/".to_string();
    let mut cur = root_entry();
    for comp in comps {
        let path_here = join_path(&parent_path_s, comp);
        if let Some(e) = drive.cache_get(&path_here) {
            parent_id = e.id.clone();
            parent_path_s = e.path.clone();
            cur = e;
            continue;
        }
        let Some(e) = find_child(drive, &parent_id, &parent_path_s, comp).await? else {
            return Err(Error::not_found(format!(
                "谷歌云盘不存在：{p}（缺少 {comp}）"
            )));
        };
        drive.cache_put(&e.path, e.clone());
        drive.cache_put_id_path(&e.id, &e.path);
        parent_id = e.id.clone();
        parent_path_s = e.path.clone();
        cur = e;
    }
    Ok(cur)
}

/// 解析目录并返回 Drive API 用的目录 id（根 `/` → `root`）。
pub(crate) async fn resolve_dir_id(drive: &GdriveDrive, path: &str) -> Result<String> {
    let d = norm_path(path);
    let e = resolve(drive, &d).await?;
    if !e.is_dir {
        return Err(Error::other(format!("谷歌云盘：{d} 不是目录")));
    }
    Ok(parent_api_id(&e.id).to_string())
}

/// 从 fileId 反查逻辑路径（用于全盘搜索/分类结果；未知父链时尽量拼）。
pub(crate) async fn path_of_id(drive: &GdriveDrive, id: &str) -> String {
    if is_root_id(id) {
        return "/".to_string();
    }
    if let Some(p) = drive.cache_path_of_id(id) {
        return p;
    }
    let root = root_id(drive).await;
    let mut parts: Vec<String> = Vec::new();
    let mut cur = id.to_string();
    for _ in 0..32 {
        if cur == root || is_root_id(&cur) {
            break;
        }
        let meta = match drive
            .api
            .get_json(
                &format!("/files/{}", cur),
                &[("fields", "id,name,parents"), ("supportsAllDrives", "true")],
                "查询文件路径",
            )
            .await
        {
            Ok(v) => v,
            Err(_) => break,
        };
        let name = vstr(meta.get("name"));
        let parents = meta
            .get("parents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let parent = parents
            .first()
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if parent.is_empty() {
            // 根目录本身（My Drive）或不挂父的共享文件
            if cur == root {
                break;
            }
            if !name.is_empty() {
                parts.push(name);
            }
            break;
        }
        if !name.is_empty() {
            parts.push(name);
        }
        cur = parent;
    }
    parts.reverse();
    if parts.is_empty() {
        format!("/{id}")
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// 新建目录。
pub(crate) async fn create_dir(
    drive: &GdriveDrive,
    parent_id: &str,
    parent_path: &str,
    name: &str,
) -> Result<RemoteEntry> {
    let body = json!({
        "name": name,
        "mimeType": FOLDER_MIME,
        "parents": [parent_api_id(parent_id)],
    });
    let data = drive
        .api
        .post_json(
            "/files",
            &[("supportsAllDrives", "true"), ("fields", FILE_FIELDS)],
            &body,
            "新建目录",
        )
        .await?;
    let mut e = entry_from_item(&data, parent_path);
    if e.name.is_empty() {
        e.name = name.to_string();
        e.path = join_path(parent_path, name);
    }
    if e.id.is_empty() {
        return Err(Error::other(format!(
            "谷歌云盘新建目录未返回 id：{}",
            crate::api::snippet(&data.to_string())
        )));
    }
    e.is_dir = true;
    Ok(e)
}

/// 递归创建目录（已存在则复用；同名文件冲突报错）。
pub(crate) async fn ensure_dir(drive: &GdriveDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    let comps: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    let mut parent_id = "/".to_string();
    let mut parent_path_s = "/".to_string();
    let mut cur = root_entry();
    for comp in comps {
        if let Some(e) = find_child(drive, &parent_id, &parent_path_s, comp).await? {
            if !e.is_dir {
                return Err(Error::other(format!(
                    "谷歌云盘路径冲突：{} 已是文件，不能再建同名目录",
                    e.path
                )));
            }
            drive.cache_put(&e.path, e.clone());
            drive.cache_put_id_path(&e.id, &e.path);
            parent_id = e.id.clone();
            parent_path_s = e.path.clone();
            cur = e;
        } else {
            let e = create_dir(drive, &parent_id, &parent_path_s, comp).await?;
            drive.cache_put(&e.path, e.clone());
            drive.cache_put_id_path(&e.id, &e.path);
            parent_id = e.id.clone();
            parent_path_s = e.path.clone();
            cur = e;
        }
    }
    Ok(cur)
}

/// 校验新名称（非空、无路径分隔符、非 `.`/`..`）。
pub(crate) fn check_name(name: &str) -> Result<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(Error::other("新名称不能为空"));
    }
    if n.contains('/') || n.contains('\\') {
        return Err(Error::other("名称不能包含路径分隔符"));
    }
    if n == "." || n == ".." {
        return Err(Error::other("名称不能是 . 或 .."));
    }
    Ok(n.to_string())
}

/// 重命名（同目录内改名；Drive 允许同名，重名不会自动覆盖）。
pub(crate) async fn rename(drive: &GdriveDrive, path: &str, new_name: &str) -> Result<RemoteEntry> {
    let name = check_name(new_name)?;
    let old = resolve(drive, path).await?;
    if old.path == "/" {
        return Err(Error::other("不能重命名根目录"));
    }
    let data = drive
        .api
        .patch_json(
            &format!("/files/{}", old.id),
            &[("supportsAllDrives", "true"), ("fields", FILE_FIELDS)],
            &json!({ "name": name }),
            "重命名",
        )
        .await?;
    let parent = parent_path(&old.path);
    let mut entry = entry_from_item(&data, &parent);
    if entry.id.is_empty() {
        entry.id = old.id.clone();
    }
    if entry.name.is_empty() {
        entry.name = name.clone();
        entry.path = join_path(&parent, &name);
    }
    entry.is_dir = old.is_dir;
    drive.clear_cache();
    drive.cache_put(&entry.path, entry.clone());
    drive.cache_put_id_path(&entry.id, &entry.path);
    Ok(entry)
}

/// 批量删除（进回收站；Drive 30 天内可恢复）。
pub(crate) async fn delete(drive: &GdriveDrive, paths: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    if paths.is_empty() {
        return Ok(report);
    }
    for p in paths {
        let np = norm_path(p);
        if np == "/" {
            report.fail("不能删除根目录");
            continue;
        }
        let e = match resolve(drive, &np).await {
            Ok(e) => e,
            Err(e) => {
                report.fail(format!("{p}：{e}"));
                continue;
            }
        };
        if e.path == "/" || e.id == "/" {
            report.fail("不能删除根目录");
            continue;
        }
        match drive
            .api
            .patch_json(
                &format!("/files/{}", e.id),
                &[("supportsAllDrives", "true"), ("fields", FILE_FIELDS)],
                &json!({ "trashed": true }),
                "删除（移入回收站）",
            )
            .await
        {
            Ok(_) => report.success(),
            Err(err) => report.fail(format!("{p}：{err}")),
        }
    }
    drive.clear_cache();
    Ok(report)
}

/// 读取条目的父目录 id 列表（优先用 raw，缺了再查接口）。
async fn parents_of(drive: &GdriveDrive, entry: &RemoteEntry) -> Result<Vec<String>> {
    if let Some(raw) = entry.raw.as_ref() {
        if let Some(arr) = raw.get("parents").and_then(Value::as_array) {
            let list: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect();
            if !list.is_empty() {
                return Ok(list);
            }
        }
    }
    let data = drive
        .api
        .get_json(
            &format!("/files/{}", entry.id),
            &[("fields", "parents"), ("supportsAllDrives", "true")],
            "查询父目录",
        )
        .await?;
    Ok(data
        .get("parents")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default())
}

/// 批量移动到目标目录。
pub(crate) async fn move_entries(
    drive: &GdriveDrive,
    paths: &[String],
    dest_dir: &str,
) -> Result<OpReport> {
    let mut report = OpReport::default();
    if paths.is_empty() {
        return Ok(report);
    }
    let dest_path = norm_path(dest_dir);
    let dest_id = resolve_dir_id(drive, &dest_path).await?;
    for p in paths {
        let np = norm_path(p);
        if np == "/" {
            report.fail("不能移动根目录");
            continue;
        }
        let e = match resolve(drive, &np).await {
            Ok(e) => e,
            Err(err) => {
                report.fail(format!("{p}：{err}"));
                continue;
            }
        };
        let parents = match parents_of(drive, &e).await {
            Ok(v) => v,
            Err(err) => {
                report.fail(format!("{p}：{err}"));
                continue;
            }
        };
        if parents.iter().any(|x| x == &dest_id) {
            report.success();
            continue;
        }
        // 不能把目录移进自己或自己的子目录
        if e.is_dir && (dest_id == e.id || dest_path.starts_with(&format!("{}/", np))) {
            report.fail(format!("{p}：不能把目录移动到自身或其子目录"));
            continue;
        }
        let mut query: Vec<(&str, &str)> = vec![
            ("addParents", &dest_id),
            ("supportsAllDrives", "true"),
            ("fields", FILE_FIELDS),
        ];
        let old = parents.join(",");
        if !old.is_empty() {
            query.push(("removeParents", &old));
        }
        match drive
            .api
            .patch_json(&format!("/files/{}", e.id), &query, &json!({}), "移动")
            .await
        {
            Ok(_) => report.success(),
            Err(err) => report.fail(format!("{p}：{err}")),
        }
    }
    drive.clear_cache();
    Ok(report)
}

/// 复制单个条目到目标目录（目录递归复制子项）。
pub(crate) async fn copy_one(
    drive: &GdriveDrive,
    src: &RemoteEntry,
    dest_parent_id: &str,
    dest_parent_path: &str,
) -> Result<RemoteEntry> {
    if src.id.trim().is_empty() {
        return Err(Error::other(format!("{} 缺少 fileId", src.name)));
    }
    if src.is_dir {
        let new_dir = create_dir(drive, dest_parent_id, dest_parent_path, &src.name).await?;
        let children = list_children(drive, &src.id, &src.path).await?;
        for ch in &children {
            Box::pin(copy_one(drive, ch, &new_dir.id, &new_dir.path)).await?;
        }
        Ok(new_dir)
    } else {
        let body = json!({ "name": src.name, "parents": [dest_parent_id] });
        let data = drive
            .api
            .post_json(
                &format!("/files/{}/copy", src.id),
                &[("supportsAllDrives", "true"), ("fields", FILE_FIELDS)],
                &body,
                "复制",
            )
            .await?;
        let mut e = entry_from_item(&data, dest_parent_path);
        if e.id.is_empty() {
            return Err(Error::other(format!(
                "谷歌云盘复制未返回 id：{}",
                crate::api::snippet(&data.to_string())
            )));
        }
        if e.name.is_empty() {
            e.name = src.name.clone();
            e.path = join_path(dest_parent_path, &src.name);
        }
        Ok(e)
    }
}

/// 批量复制到目标目录（目录递归复制）。
pub(crate) async fn copy_entries(
    drive: &GdriveDrive,
    paths: &[String],
    dest_dir: &str,
) -> Result<OpReport> {
    let mut report = OpReport::default();
    if paths.is_empty() {
        return Ok(report);
    }
    let dest_path = norm_path(dest_dir);
    let dest_id = resolve_dir_id(drive, &dest_path).await?;
    for p in paths {
        let np = norm_path(p);
        if np == "/" {
            report.fail("不能复制根目录");
            continue;
        }
        let e = match resolve(drive, &np).await {
            Ok(e) => e,
            Err(err) => {
                report.fail(format!("{p}：{err}"));
                continue;
            }
        };
        if e.is_dir && (dest_id == e.id || dest_path.starts_with(&format!("{}/", np))) {
            report.fail(format!("{p}：不能把目录复制到自身或其子目录"));
            continue;
        }
        match copy_one(drive, &e, &dest_id, &dest_path).await {
            Ok(_) => report.success(),
            Err(err) => report.fail(format!("{p}：{err}")),
        }
    }
    drive.clear_cache();
    Ok(report)
}

/// 当前账号是否已登录（诊断用）。
#[allow(dead_code)]
pub(crate) fn session_ok(api: &Api) -> bool {
    api.snapshot().is_valid()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn root_entry_conventions() {
        let r = root_entry();
        assert_eq!(r.id, "/");
        assert_eq!(r.path, "/");
        assert!(r.is_dir);
        assert!(r.name.is_empty());
    }

    #[test]
    fn root_id_mapping() {
        assert!(is_root_id("/"));
        assert!(is_root_id(""));
        assert!(is_root_id("root"));
        assert!(is_root_id(" root "));
        assert!(!is_root_id("abc123"));
        assert_eq!(parent_api_id("/"), "root");
        assert_eq!(parent_api_id(""), "root");
        assert_eq!(parent_api_id("root"), "root");
        assert_eq!(parent_api_id("file-xyz"), "file-xyz");
    }

    #[test]
    fn escape_query_escapes_quote_and_backslash() {
        assert_eq!(escape_query("O'Brien"), "O\\'Brien");
        assert_eq!(escape_query("a\\b"), "a\\\\b");
        assert_eq!(escape_query("plain name"), "plain name");
        assert_eq!(escape_query("it's a \\ test"), "it\\'s a \\\\ test");
    }

    #[test]
    fn parse_time_handles_rfc3339() {
        assert_eq!(parse_time("2025-01-18T18:27:48.937Z"), Some(1737224868));
        assert_eq!(parse_time("2025-01-18T18:27:48Z"), Some(1737224868));
        assert_eq!(parse_time("2025-01-18T18:27:48+00:00"), Some(1737224868));
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("not-a-time"), None);
    }

    #[test]
    fn entry_from_item_file_and_folder() {
        let file = json!({
            "id": "f1",
            "name": "报告.docx",
            "mimeType": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "size": "1024",
            "modifiedTime": "2025-01-18T18:27:48.937Z",
            "createdTime": "2025-01-18T18:00:00.000Z",
            "thumbnailLink": "https://lh3.googleusercontent.com/thumb",
            "parents": ["root"]
        });
        let e = entry_from_item(&file, "/");
        assert_eq!(e.id, "f1");
        assert_eq!(e.name, "报告.docx");
        assert_eq!(e.path, "/报告.docx");
        assert!(!e.is_dir);
        assert_eq!(e.size, 1024);
        assert_eq!(e.modified, Some(1737224868));
        // 2025-01-18T18:00:00Z
        assert_eq!(e.created, Some(1737223200));
        assert_eq!(
            e.thumbnail.as_deref(),
            Some("https://lh3.googleusercontent.com/thumb")
        );
        assert_eq!(mime_of(&e), "application/vnd.openxmlformats-officedocument.wordprocessingml.document");
        assert!(!is_google_native(&e));

        let folder = json!({
            "id": "d1",
            "name": "子目录",
            "mimeType": FOLDER_MIME,
            "parents": ["root"]
        });
        let d = entry_from_item(&folder, "/");
        assert!(d.is_dir);
        assert_eq!(d.size, 0);
        assert_eq!(d.path, "/子目录");
        assert_eq!(mime_of(&d), FOLDER_MIME);
        assert!(!is_google_native(&d));

        let nested = entry_from_item(&json!({"id":"x","name":"a.txt","mimeType":"text/plain"}), "/子目录");
        assert_eq!(nested.path, "/子目录/a.txt");
    }

    #[test]
    fn entry_from_item_numeric_size_and_missing_thumbnail() {
        let item = json!({"id": "f2", "name": "b.bin", "mimeType": "application/octet-stream", "size": 42});
        let e = entry_from_item(&item, "/");
        assert_eq!(e.size, 42);
        assert_eq!(e.thumbnail, None);
        assert_eq!(e.modified, None);
        assert_eq!(e.created, None);
    }

    #[test]
    fn google_native_detection() {
        let doc = entry_from_item(
            &json!({"id":"g1","name":"文档","mimeType":"application/vnd.google-apps.document"}),
            "/",
        );
        assert!(is_google_native(&doc));
        let sheet = entry_from_item(
            &json!({"id":"g2","name":"表","mimeType":"application/vnd.google-apps.spreadsheet"}),
            "/",
        );
        assert!(is_google_native(&sheet));
        let folder = entry_from_item(
            &json!({"id":"g3","name":"夹","mimeType":FOLDER_MIME}),
            "/",
        );
        assert!(!is_google_native(&folder));
        let plain = entry_from_item(&json!({"id":"g4","name":"a.jpg","mimeType":"image/jpeg"}), "/");
        assert!(!is_google_native(&plain));
    }

    #[test]
    fn check_name_rules() {
        assert_eq!(check_name("  hello  ").unwrap(), "hello");
        assert!(check_name("").is_err());
        assert!(check_name("a/b").is_err());
        assert!(check_name("a\\b").is_err());
        assert!(check_name(".").is_err());
        assert!(check_name("..").is_err());
    }

    #[test]
    fn path_cache_ttl_and_id_lookup() {
        let mut c = PathCache::new(Duration::from_secs(60));
        let e = RemoteEntry::file("a.txt", "/a.txt", 3).with_id("id1");
        c.put("/a.txt", e);
        assert!(c.get("/a.txt").is_some());
        assert_eq!(c.path_of_id("id1").as_deref(), Some("/a.txt"));
        c.put_id_path("id2", "/dir/b.txt");
        assert_eq!(c.path_of_id("id2").as_deref(), Some("/dir/b.txt"));
        c.clear();
        assert!(c.get("/a.txt").is_none());
        assert!(c.path_of_id("id1").is_none());
    }
}
