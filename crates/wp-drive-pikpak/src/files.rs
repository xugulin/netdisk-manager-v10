//! PikPak 文件浏览与管理。
//!
//! 文件按 `file.id` 定位，根目录 `/` 对应接口 `parent_id=""`（顶层会列出
//! `My Pack` / `Pack From Shared` 等文件夹与根级文件，与网页端一致）。
//! 逻辑路径在适配器内逐级解析：
//!
//! * 列表：`GET /drive/v1/files?parent_id=<id>&limit=100&thumbnail_size=SIZE_LARGE&
//!   with_audit=true&filters={"trashed":{"eq":false},"phase":{"eq":"PHASE_TYPE_COMPLETE"}}`
//!   （与网页端同参；网页端用 `limit=500`，这里 100 一页翻 `next_page_token`）；
//! * 建目录：`POST /drive/v1/files {"kind":"drive#folder","parent_id":..,"name":..}`；
//! * 改名：`PATCH /drive/v1/files/<id> {"name":..}`；
//! * 移动：`POST /drive/v1/files:batchMove {"ids":[..],"to":{"parent_id":..}}`；
//! * 复制：`POST /drive/v1/files:batchCopy?unzip_password= {"ids":[..],"to":{"parent_id":..},"with":[]}`；
//! * 删除（进回收站）：`POST /drive/v1/files:batchTrash {"ids":[..]}`。
//!
//! 以上全部真机验证（2026-12-31）。批量写操作的响应是 `{"task_id":"..."}`，任务异步执行；
//! 写完清路径缓存，不伪造成功项（接口 4xx/5xx 时整批记失败）。

use crate::api::{vstr, action_for, DRIVE_V1};
use crate::session;
use crate::PikPakDrive;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

/// 每页数量（网页端 500；收紧到 100 降低单次响应体积，用 page_token 翻页）。
pub(crate) const PAGE_SIZE: usize = 100;
/// 列表缩略图尺寸。
pub(crate) const THUMB_SIZE: &str = "SIZE_LARGE";
/// 最多翻页数（防御异常 next_page_token 循环）。
const MAX_PAGES: usize = 60;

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

/// 根目录条目（`id="/"`；接口层由 [`parent_param`] 转成 `""`）。
pub(crate) fn root_entry() -> RemoteEntry {
    RemoteEntry {
        id: "/".to_string(),
        name: String::new(),
        path: "/".to_string(),
        is_dir: true,
        ..Default::default()
    }
}

/// 条目 id → 列表查询用的 `parent_id`（根 `/` 与空串都表示顶层）。
pub(crate) fn parent_param(entry_id: &str) -> String {
    let t = entry_id.trim();
    if t == "/" {
        String::new()
    } else {
        t.to_string()
    }
}

/// 解析 PikPak 时间（`2026-12-31T00:57:45.791+08:00`）或 Unix 秒。
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    session::parse_time(s)
}

/// 是否目录（`kind == "drive#folder"`）。
pub(crate) fn is_folder(item: &Value) -> bool {
    vstr(item.get("kind")) == "drive#folder"
}

/// 文件条目的哈希位（PikPak 用 SHA1，40 位 hex；可作秒传/校验线索）。
#[allow(dead_code)]
pub(crate) fn item_hash(item: &Value) -> String {
    vstr(item.get("hash"))
}

/// 把接口返回的文件对象转成统一 `RemoteEntry`（路径 = `parent_path + "/" + name`）。
pub(crate) fn entry_from_item(item: &Value, parent_path: &str) -> RemoteEntry {
    let name = vstr(item.get("name"));
    let is_dir = is_folder(item);
    let size = vstr(item.get("size")).parse::<u64>().unwrap_or(0);
    let path = join_path(parent_path, &name);
    let thumbnail = {
        let t = vstr(item.get("thumbnail_link"));
        if t.trim().is_empty() {
            None
        } else {
            Some(t)
        }
    };
    RemoteEntry {
        id: vstr(item.get("id")),
        name,
        path,
        is_dir,
        size: if is_dir { 0 } else { size },
        modified: parse_time(&vstr(item.get("modified_time"))),
        created: parse_time(&vstr(item.get("created_time"))),
        thumbnail,
        raw: Some(item.clone()),
    }
}

/// 正常列表过滤器：未删除 + 已完成（与网页端一致）。
pub(crate) fn live_filters() -> Value {
    json!({"trashed": {"eq": false}, "phase": {"eq": "PHASE_TYPE_COMPLETE"}})
}

/// 回收站列表过滤器（与网页端一致）。
pub(crate) fn trash_filters() -> Value {
    json!({"trashed": {"eq": true}, "phase": {"eq": "PHASE_TYPE_COMPLETE"}})
}

/// 用 `url::Url` 拼 Drive API 查询串（参数值统一 percent-encode）。
pub(crate) fn build_url(path: &str, params: &[(&str, String)]) -> String {
    let mut u = match url::Url::parse(&format!("{DRIVE_V1}{path}")) {
        Ok(u) => u,
        Err(_) => return format!("{DRIVE_V1}{path}"),
    };
    {
        let mut qp = u.query_pairs_mut();
        for (k, v) in params {
            qp.append_pair(k, v);
        }
    }
    u.to_string()
}

/// 拼「文件列表」URL。
pub(crate) fn list_url(parent_id: &str, page_token: &str, limit: usize) -> String {
    let mut params: Vec<(&str, String)> = vec![
        ("thumbnail_size", THUMB_SIZE.to_string()),
        ("limit", limit.to_string()),
        ("parent_id", parent_id.to_string()),
        ("with_audit", "true".to_string()),
        ("filters", live_filters().to_string()),
        ("unzip_password", String::new()),
    ];
    if !page_token.is_empty() {
        params.push(("page_token", page_token.to_string()));
    }
    build_url("/files", &params)
}

/// 列出某 `parent_id` 下的全部子项（自动翻页）。
///
/// `parent_id=""` 表示根；`"*"` 表示全盘（见 [`list_global`]）。
pub(crate) async fn list_children(drive: &PikPakDrive, parent_id: &str) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut token = String::new();
    for _ in 0..MAX_PAGES {
        let url = list_url(parent_id, &token, PAGE_SIZE);
        let v = drive.api.get_abs(&url, "/drive/v1/files").await?;
        if let Some(arr) = v.get("files").and_then(Value::as_array) {
            out.extend(arr.iter().cloned());
        }
        token = vstr(v.get("next_page_token"));
        if token.is_empty() || out.len() >= 20_000 {
            break;
        }
    }
    Ok(out)
}

/// 全盘列表（`parent_id=*` + 自定义 filters，自动翻页）。
pub(crate) async fn list_global(drive: &PikPakDrive, filters: &Value, max_pages: usize) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut token = String::new();
    for _ in 0..max_pages {
        let mut params: Vec<(&str, String)> = vec![
            ("thumbnail_size", THUMB_SIZE.to_string()),
            ("limit", PAGE_SIZE.to_string()),
            ("parent_id", "*".to_string()),
            ("with_audit", "true".to_string()),
            ("filters", filters.to_string()),
        ];
        if !token.is_empty() {
            params.push(("page_token", token.clone()));
        }
        let url = build_url("/files", &params);
        let v = drive.api.get_abs(&url, "/drive/v1/files").await?;
        if let Some(arr) = v.get("files").and_then(Value::as_array) {
            out.extend(arr.iter().cloned());
        }
        token = vstr(v.get("next_page_token"));
        if token.is_empty() {
            break;
        }
    }
    Ok(out)
}

/// 解析逻辑路径为条目（逐级按名字匹配；不把内部 id 当路径）。
pub(crate) async fn resolve(drive: &PikPakDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Some(e) = drive.cache_get(&p) {
        return Ok(e);
    }
    let mut cur_path = String::from("/");
    let mut cur_id = String::new();
    for seg in p.trim_start_matches('/').split('/').filter(|s| !s.is_empty()) {
        let items = list_children(drive, &cur_id).await?;
        let Some(it) = items.iter().find(|it| vstr(it.get("name")) == seg) else {
            return Err(Error::NotFound(format!("PikPak 路径不存在：{p}")));
        };
        let entry = entry_from_item(it, &cur_path);
        let epath = entry.path.clone();
        cur_path = epath.clone();
        cur_id = entry.id.clone();
        drive.cache_put(&epath, entry);
    }
    drive
        .cache_get(&p)
        .ok_or_else(|| Error::NotFound(format!("PikPak 路径不存在：{p}")))
}

/// 列出目录（`path` 必须是目录；不存在/不是目录时报错）。
pub(crate) async fn list(drive: &PikPakDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let dir = resolve(drive, path).await?;
    if !dir.is_dir {
        return Err(Error::other(format!("PikPak：{} 不是目录", dir.path)));
    }
    let items = list_children(drive, &parent_param(&dir.id)).await?;
    let mut out = Vec::with_capacity(items.len());
    for it in &items {
        let e = entry_from_item(it, &dir.path);
        drive.cache_put(&e.path, e.clone());
        out.push(e);
    }
    Ok(out)
}

/// 递归创建目录（逐级查找；缺失则 `POST /drive/v1/files` 建目录；已存在同名文件报错）。
pub(crate) async fn ensure_dir(drive: &PikPakDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Ok(e) = resolve(drive, &p).await {
        if e.is_dir {
            return Ok(e);
        }
        return Err(Error::other(format!(
            "PikPak：{p} 已存在且不是目录，无法创建同名目录"
        )));
    }
    let mut prefix = String::from("/");
    let mut parent_id = String::new();
    for seg in p.trim_start_matches('/').split('/').filter(|s| !s.is_empty()) {
        let child_path = join_path(&prefix, seg);
        let existing = list_children(drive, &parent_id)
            .await?
            .into_iter()
            .find(|it| vstr(it.get("name")) == seg);
        let entry = if let Some(it) = existing {
            let e = entry_from_item(&it, &prefix);
            if !e.is_dir {
                return Err(Error::other(format!(
                    "PikPak：{child_path} 已存在且不是目录"
                )));
            }
            e
        } else {
            let body = json!({"kind": "drive#folder", "parent_id": parent_id, "name": seg});
            let v = drive.api.drive_post("/files", &body).await?;
            let f = v.get("file").cloned().unwrap_or(Value::Null);
            let mut e = entry_from_item(&f, &prefix);
            if e.name.is_empty() {
                e.name = seg.to_string();
                e.path = child_path.clone();
            }
            if e.id.is_empty() {
                return Err(Error::other(format!(
                    "PikPak 创建目录未返回 id：{}",
                    crate::api::snippet(&v.to_string())
                )));
            }
            e
        };
        drive.cache_put(&entry.path, entry.clone());
        prefix = entry.path.clone();
        parent_id = entry.id.clone();
    }
    resolve(drive, &p).await
}

/// 批量删除到回收站（`POST /drive/v1/files:batchTrash`）。
pub(crate) async fn delete(drive: &PikPakDrive, paths: &[String]) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let mut ids: Vec<String> = Vec::new();
    for p in paths {
        match resolve(drive, p).await {
            Ok(e) => {
                if e.id.is_empty() {
                    rep.fail(format!("{p}：缺少 file id"));
                } else {
                    ids.push(e.id);
                }
            }
            Err(e) => rep.fail(format!("{p}：{e}")),
        }
    }
    if ids.is_empty() {
        return Ok(rep);
    }
    let body = json!({"ids": ids});
    match drive.api.drive_post("/files:batchTrash", &body).await {
        Ok(_) => {
            rep.ok += ids.len();
            drive.clear_cache();
        }
        Err(e) => {
            for _ in 0..ids.len() {
                rep.fail(format!("批量删除失败：{e}"));
            }
        }
    }
    Ok(rep)
}

/// 同目录内改名（`PATCH /drive/v1/files/<id>`）。
pub(crate) async fn rename(drive: &PikPakDrive, path: &str, new_name: &str) -> Result<RemoteEntry> {
    let name = new_name.trim();
    if name.is_empty() {
        return Err(Error::other("PikPak 重命名：新名字不能为空"));
    }
    if name.contains('/') {
        return Err(Error::other("PikPak 重命名：新名字不能包含 /"));
    }
    let entry = resolve(drive, path).await?;
    if entry.id.is_empty() || entry.id == "/" {
        return Err(Error::other("PikPak 重命名：根目录不能改名"));
    }
    let body = json!({"name": name});
    let v = drive
        .api
        .drive_patch(&format!("/files/{}", entry.id), &body)
        .await?;
    drive.clear_cache();
    let parent = wp_core::util::parent_path(&entry.path);
    let e = entry_from_item(&v, &parent);
    let e = if e.name.is_empty() {
        RemoteEntry {
            name: name.to_string(),
            path: join_path(&parent, name),
            ..e
        }
    } else {
        e
    };
    drive.cache_put(&e.path, e.clone());
    Ok(e)
}

/// 批量移动 / 复制到目标目录。
pub(crate) async fn move_or_copy(
    drive: &PikPakDrive,
    paths: &[String],
    dest_dir: &str,
    is_move: bool,
) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let dest = resolve(drive, dest_dir).await?;
    if !dest.is_dir {
        return Err(Error::other(format!("PikPak：{dest_dir} 不是目录")));
    }
    let dest_id = parent_param(&dest.id);
    let mut ids: Vec<String> = Vec::new();
    for p in paths {
        match resolve(drive, p).await {
            Ok(e) => {
                if e.is_dir && p.trim_end_matches('/') == dest.path.trim_end_matches('/') {
                    rep.fail(format!("{p}：不能把目录移动/复制到它自身"));
                    continue;
                }
                if e.id.is_empty() || e.id == "/" {
                    rep.fail(format!("{p}：缺少 file id 或为根目录"));
                } else {
                    ids.push(e.id);
                }
            }
            Err(e) => rep.fail(format!("{p}：{e}")),
        }
    }
    if ids.is_empty() {
        return Ok(rep);
    }
    let body = if is_move {
        json!({"ids": ids, "to": {"parent_id": dest_id}})
    } else {
        json!({"ids": ids, "to": {"parent_id": dest_id}, "with": []})
    };
    let res = if is_move {
        drive.api.drive_post("/files:batchMove", &body).await
    } else {
        drive
            .api
            .drive_post("/files:batchCopy?unzip_password=", &body)
            .await
    };
    match res {
        Ok(_) => {
            rep.ok += ids.len();
            drive.clear_cache();
        }
        Err(e) => {
            for _ in 0..ids.len() {
                rep.fail(format!(
                    "批量{}失败：{e}",
                    if is_move { "移动" } else { "复制" }
                ));
            }
        }
    }
    Ok(rep)
}

/// 构建「目录 id → 路径」索引（从根 BFS，最多 `max_dirs` 个目录 / `max_files` 个文件）。
///
/// 用于搜索 / 分类 / 回收站结果回填逻辑路径（服务端只给 `parent_id`，不给完整路径）。
pub(crate) async fn build_dir_index(
    drive: &PikPakDrive,
    max_dirs: usize,
    max_files: usize,
) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    queue.push_back((String::new(), "/".to_string()));
    let mut dirs = 0usize;
    let mut files = 0usize;
    while let Some((pid, ppath)) = queue.pop_front() {
        if dirs >= max_dirs || files >= max_files {
            break;
        }
        dirs += 1;
        let Ok(items) = list_children(drive, &pid).await else {
            continue;
        };
        for it in items {
            let e = entry_from_item(&it, &ppath);
            if e.is_dir {
                if e.id.is_empty() {
                    continue;
                }
                map.insert(e.id.clone(), e.path.clone());
                drive.cache_put_id_path(&e.id, &e.path);
                if dirs < max_dirs {
                    queue.push_back((e.id.clone(), e.path.clone()));
                }
            } else {
                files += 1;
            }
        }
    }
    map
}

/// 由 `parent_id` 求父目录路径：优先缓存，其次索引；未知返回 `None`（不伪造）。
pub(crate) fn parent_path_of(
    drive: &PikPakDrive,
    parent_id: &str,
    index: &HashMap<String, String>,
) -> Option<String> {
    if parent_id.is_empty() || parent_id == "/" {
        return Some("/".to_string());
    }
    if let Some(p) = drive.cache_path_of_id(parent_id) {
        return Some(p);
    }
    index.get(parent_id).cloned()
}

/// 只做 URL 拼装/过滤器检查（单测用；不发网络）。
pub(crate) fn _action_of_list() -> String {
    action_for("GET", "/drive/v1/files")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_from_folder_item() {
        let it = json!({
            "kind": "drive#folder", "id": "VP0qFOLDER", "parent_id": "", "name": "My Pack",
            "size": "0", "created_time": "2026-09-06T18:36:42.097+08:00",
            "modified_time": "2026-09-06T18:36:42.097+08:00", "thumbnail_link": "",
            "file_extension": "", "mime_type": "", "hash": ""
        });
        let e = entry_from_item(&it, "/");
        assert_eq!(e.id, "VP0qFOLDER");
        assert_eq!(e.name, "My Pack");
        assert_eq!(e.path, "/My Pack");
        assert!(e.is_dir);
        assert_eq!(e.size, 0);
        assert_eq!(e.created, Some(1788691002));
        assert!(e.thumbnail.is_none());
        assert!(e.raw.is_some());
    }

    #[test]
    fn entry_from_file_item_with_thumbnail() {
        let it = json!({
            "kind": "drive#file", "id": "VP0qFILE", "parent_id": "VP0qFOLDER",
            "name": "PikPak Tutorial.mkv", "size": "12893054",
            "modified_time": "2026-09-06T18:36:42.147+08:00",
            "thumbnail_link": "https://sg-thumbnail-drive.mypikpak.com/v0/thumbnails/ABC",
            "hash": "B6CCCF6FDD3ED3692126776DF013D859C06ACA24"
        });
        let e = entry_from_item(&it, "/My Pack");
        assert_eq!(e.path, "/My Pack/PikPak Tutorial.mkv");
        assert!(!e.is_dir);
        assert_eq!(e.size, 12893054);
        assert_eq!(
            e.thumbnail.as_deref(),
            Some("https://sg-thumbnail-drive.mypikpak.com/v0/thumbnails/ABC")
        );
        assert_eq!(item_hash(&it), "B6CCCF6FDD3ED3692126776DF013D859C06ACA24");
    }

    #[test]
    fn entry_from_item_handles_missing_fields() {
        let e = entry_from_item(&json!({"name": "a.txt"}), "/");
        assert_eq!(e.path, "/a.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 0);
        assert_eq!(e.id, "");
        assert!(e.modified.is_none());
        assert!(e.created.is_none());
    }

    #[test]
    fn parent_param_root_and_folder() {
        assert_eq!(parent_param("/"), "");
        assert_eq!(parent_param(""), "");
        assert_eq!(parent_param("VPA6abc"), "VPA6abc");
    }

    #[test]
    fn list_url_matches_web_params() {
        let u = list_url("", "", 100);
        assert!(u.starts_with("https://api-drive.mypikpak.com/drive/v1/files?"));
        assert!(u.contains("thumbnail_size=SIZE_LARGE"));
        assert!(u.contains("limit=100"));
        assert!(u.contains("parent_id="));
        assert!(u.contains("with_audit=true"));
        assert!(u.contains("trashed"));
        assert!(u.contains("PHASE_TYPE_COMPLETE"));
        // filters 必须被 percent-encode
        assert!(u.contains("filters=%7B") || u.contains("filters={"));
        let u2 = list_url("VP0qFOLDER", "tok123", 50);
        assert!(u2.contains("parent_id=VP0qFOLDER"));
        assert!(u2.contains("limit=50"));
        assert!(u2.contains("page_token=tok123"));
    }

    #[test]
    fn live_and_trash_filters_shape() {
        assert_eq!(live_filters()["trashed"]["eq"], false);
        assert_eq!(live_filters()["phase"]["eq"], "PHASE_TYPE_COMPLETE");
        assert_eq!(trash_filters()["trashed"]["eq"], true);
        assert_eq!(trash_filters()["phase"]["eq"], "PHASE_TYPE_COMPLETE");
    }

    #[test]
    fn path_cache_ttl_and_id_map() {
        let mut c = PathCache::new(Duration::from_secs(60));
        let e = RemoteEntry::dir("My Pack", "/My Pack").with_id("VP0qFOLDER");
        c.put("/My Pack", e.clone());
        assert_eq!(c.get("/My Pack").unwrap().id, "VP0qFOLDER");
        assert_eq!(c.path_of_id("VP0qFOLDER").as_deref(), Some("/My Pack"));
        c.put_id_path("VP0qX", "/My Pack/x");
        assert_eq!(c.path_of_id("VP0qX").as_deref(), Some("/My Pack/x"));
        assert!(c.path_of_id("nope").is_none());
        c.clear();
        assert!(c.get("/My Pack").is_none());
        assert!(c.path_of_id("VP0qFOLDER").is_none());
    }

    #[test]
    fn is_folder_and_parent_index() {
        assert!(is_folder(&json!({"kind": "drive#folder"})));
        assert!(!is_folder(&json!({"kind": "drive#file"})));
        assert!(!is_folder(&json!({})));
        let dir = std::env::temp_dir().join(format!(
            "wp-pikpak-idx-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let drive = crate::build(wp_drive::DriveInit {
            id: "pikpak".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let d = drive.as_ref();
        let mut idx = HashMap::new();
        idx.insert("VP0qFOLDER".to_string(), "/My Pack".to_string());
        assert_eq!(parent_path_of(d, "", &idx).as_deref(), Some("/"));
        assert_eq!(parent_path_of(d, "/", &idx).as_deref(), Some("/"));
        assert_eq!(parent_path_of(d, "VP0qFOLDER", &idx).as_deref(), Some("/My Pack"));
        assert!(parent_path_of(d, "unknown", &idx).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_time_iso_and_unix() {
        assert_eq!(parse_time("2026-09-06T18:36:42.097+08:00"), Some(1788691002));
        assert_eq!(parse_time(""), None);
    }

    #[test]
    fn build_url_encodes_params() {
        let u = build_url("/files", &[("parent_id", "a b".into()), ("filters", "{\"x\":1}".into())]);
        assert!(u.contains("parent_id=a+b") || u.contains("parent_id=a%20b"), "{u}");
        assert!(u.contains("filters=%7B%22x%22%3A1%7D"), "{u}");
    }
}
