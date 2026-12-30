//! 小飞机网盘文件浏览与管理。
//!
//! 文件/目录统一用服务端 id 定位：根目录 `folderId = 0`（逻辑路径 `"/"`），
//! 子目录 `folderId`、文件 `fileId`；适配器内部把逻辑路径逐级解析为 id（见 [`resolve`]）。
//!
//! 接口（均 `GET`/`POST` 到 `https://api.feijipan.com`，公共 query 见 [`crate::api`]）：
//!
//! | 能力 | 接口 | 参数 |
//! |---|---|---|
//! | 列目录 | `GET /app/record/file/list` | `offset`(页码,1起) `limit` `folderId` `type=0` |
//! | 子目录列表 | `GET /app/record/folder/list` | `offset` `limit` `folderId` |
//! | 路径面包屑 | `GET /app/record/search/path` | `folderId` |
//! | 新建目录 | `POST /app/file/folder/save` | `{folderId, folderName, folderDesc}` |
//! | 文件改名 | `POST /app/file/edit` | `{fileId, fileName, fileDesc}` |
//! | 目录改名 | `POST /app/file/folder/edit` | `{folderId, folderName, folderDesc}` |
//! | 移动 | `POST /app/file/folder/move` | `{fileIds:"a,b", folderIds:"c,d", targetId}` |
//! | 删除（进回收站/彻底） | `POST /app/file/delete` | `{fileIds, folderIds, status:0/-1}` |
//! | 回收站恢复 | `POST /app/file/resume` | `{fileIds, folderIds}` |
//! | 回收站列表 | `GET /app/record/recycle/list` | `offset` `limit` |
//! | 搜索 | `GET /app/record/search/list` | `offset` `limit` `search` `folderId` `type=0` |
//!
//! 列表项字段（抓包/前端字段）：文件 `{fileType:1, fileId, fileName, fileSize, fileUrl, fileIcon,
//! md5, status, updTime}`；目录 `{fileType:2, folderId, folderName, folderIcon, updTime}`；
//! `updTime` 为 `"YYYY-MM-DD HH:mm:ss"` 字符串。网页端**不提供复制**接口，复制返回 `Unsupported`。

use crate::api::vstr;
use crate::FeijipanDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::util::{join_path, norm_path, parent_path};
use wp_core::{Error, Result};

/// 根目录 folderId（网页端 `/console/files/0`）。
pub(crate) const ROOT_ID: &str = "0";
/// 列表每页条数（网页端 `limit: 110`）。
pub(crate) const PAGE_SIZE: usize = 110;
/// 搜索最多翻页数（避免大账号一次拉爆）。
const SEARCH_MAX_PAGES: usize = 5;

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
        let (e, t) = self.entries.get(path)?;
        if t.elapsed() > self.ttl {
            return None;
        }
        Some(e.clone())
    }

    pub(crate) fn put(&mut self, path: &str, entry: RemoteEntry) {
        self.entries
            .insert(path.to_string(), (entry, Instant::now()));
    }

    pub(crate) fn put_id_path(&mut self, id: &str, path: &str) {
        self.by_id.insert(id.to_string(), path.to_string());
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
        size: 0,
        modified: None,
        created: None,
        thumbnail: None,
        raw: None,
    }
}

/// 解析 `updTime`（`"YYYY-MM-DD HH:mm:ss"` 本地时间）为 Unix 秒；也容忍纯数字（秒/毫秒）。
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        let n: i64 = t.parse().ok()?;
        if n <= 0 {
            return None;
        }
        return Some(if n > 100_000_000_000 { n / 1000 } else { n });
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S") {
        if let Some(d) = dt.and_local_timezone(chrono::Local).single() {
            return Some(d.timestamp());
        }
        return Some(dt.and_utc().timestamp());
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d") {
        if let Some(dt) = d.and_hms_opt(0, 0, 0) {
            if let Some(x) = dt.and_local_timezone(chrono::Local).single() {
                return Some(x.timestamp());
            }
        }
    }
    None
}

/// 列表项是否为目录（`fileType == 2`，或只有 folderId/folderName）。
pub(crate) fn item_is_dir(item: &Value) -> bool {
    let ft = vstr(item.get("fileType"));
    if ft == "2" {
        return true;
    }
    if ft == "1" {
        return false;
    }
    item.get("folderId").map(|v| !v.is_null()).unwrap_or(false)
        && item.get("fileId").map(|v| v.is_null()).unwrap_or(true)
}

/// 从列表/回收站项构造 [`RemoteEntry`]。
pub(crate) fn entry_from_item(item: &Value, parent: &str) -> RemoteEntry {
    let is_dir = item_is_dir(item);
    let (id, name) = if is_dir {
        (
            vstr(item.get("folderId")),
            vstr(item.get("folderName")),
        )
    } else {
        (vstr(item.get("fileId")), vstr(item.get("fileName")))
    };
    let name = if name.is_empty() { "(未命名)".to_string() } else { name };
    // 注意：列表/搜索/回收站/分享里的 `fileSize` 单位是 **KB**（实测 145314 → 下载
    // Content-Length 148801565≈145314*1024；网页端用 `1024 * fileSize` 参与字节比较），
    // 内部统一换算成字节。
    let size = if is_dir {
        0
    } else {
        let kb = match item.get("fileSize") {
            Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
            Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
            _ => 0,
        };
        kb.saturating_mul(1024)
    };
    let modified = parse_time(&vstr(item.get("updTime")));
    let created = parse_time(&vstr(item.get("addTime")));
    RemoteEntry {
        id,
        name: name.clone(),
        path: join_path(parent, &name),
        is_dir,
        size,
        modified,
        created,
        thumbnail: pick_thumbnail(item),
        raw: Some(item.clone()),
    }
}

/// 从条目里挑缩略图候选（`fileUrl` 为图片时；网页端未提供独立缩略图字段）。
pub(crate) fn pick_thumbnail(item: &Value) -> Option<String> {
    for key in ["thumbnailUrl", "thumbUrl", "thumb", "fileUrl"] {
        if let Some(u) = item.get(key).and_then(Value::as_str) {
            let u = u.trim();
            if u.starts_with("http") {
                if key == "fileUrl" {
                    // 仅图片/视频才当缩略图候选
                    let name = vstr(item.get("fileName")).to_ascii_lowercase();
                    let is_media = ["jpg", "jpeg", "png", "gif", "webp", "bmp", "mp4", "mov", "mkv"]
                        .iter()
                        .any(|ext| name.ends_with(&format!(".{ext}")));
                    if !is_media {
                        continue;
                    }
                }
                return Some(u.to_string());
            }
        }
    }
    None
}

/// 列出某目录下全部子项（自动翻页）。
pub(crate) async fn list_children(
    drive: &FeijipanDrive,
    dir_id: &str,
    parent_path: &str,
) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    let mut page = 1usize;
    loop {
        let root = drive
            .api
            .get(
                "/app/record/file/list",
                &[
                    ("offset", page.to_string()),
                    ("limit", PAGE_SIZE.to_string()),
                    ("folderId", dir_id.to_string()),
                    ("type", "0".to_string()),
                ],
            )
            .await?;
        // 实测：`list` / `totalPage` / `total` 在**响应根**（不是 data）
        let list = root
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in &list {
            out.push(entry_from_item(item, parent_path));
        }
        let total_page = root
            .get("totalPage")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if list.is_empty() || page >= total_page {
            break;
        }
        page += 1;
        if page > 200 {
            break;
        }
    }
    Ok(out)
}

/// 列出子目录（`/app/record/folder/list`，目录选择器用）。
#[allow(dead_code)]
pub(crate) async fn list_subfolders(
    drive: &FeijipanDrive,
    dir_id: &str,
    parent_path: &str,
) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    let mut page = 1usize;
    loop {
        let root = drive
            .api
            .get(
                "/app/record/folder/list",
                &[
                    ("offset", page.to_string()),
                    ("limit", PAGE_SIZE.to_string()),
                    ("folderId", dir_id.to_string()),
                ],
            )
            .await?;
        let list = root
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in &list {
            let mut e = entry_from_item(item, parent_path);
            e.is_dir = true;
            e.size = 0;
            out.push(e);
        }
        let total_page = root
            .get("totalPage")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if list.is_empty() || page >= total_page {
            break;
        }
        page += 1;
        if page > 200 {
            break;
        }
    }
    Ok(out)
}

/// 列出逻辑路径 `path` 下的子项（`"/"` 为根）。
pub(crate) async fn list(drive: &FeijipanDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let p = norm_path(path);
    let dir = resolve(drive, &p).await?;
    if !dir.is_dir {
        return Err(Error::other(format!("{p} 不是目录")));
    }
    let children = list_children(drive, &dir.id, &p).await?;
    {
        let mut c = drive.cache.lock().unwrap_or_else(|e| e.into_inner());
        c.put(&p, dir);
        for ch in &children {
            c.put(&ch.path, ch.clone());
            c.put_id_path(&ch.id, &ch.path);
        }
    }
    Ok(children)
}

/// 解析逻辑路径为 [`RemoteEntry`]（逐级列目录按名字查找；命中缓存直接返回）。
pub(crate) async fn resolve(drive: &FeijipanDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Some(e) = drive.cache_get(&p) {
        return Ok(e);
    }
    let comps: Vec<&str> = p.trim_start_matches('/').split('/').collect();
    let mut cur_id = ROOT_ID.to_string();
    let mut cur_path = "/".to_string();
    let mut cur = root_entry();
    for (idx, comp) in comps.iter().enumerate() {
        if comp.is_empty() {
            continue;
        }
        let children = list_children(drive, &cur_id, &cur_path).await?;
        let found = children
            .iter()
            .find(|e| e.name == *comp)
            .cloned()
            .ok_or_else(|| {
                Error::not_found(format!(
                    "小飞机网盘路径不存在：{p}（在 {} 下未找到「{comp}」）",
                    cur_path
                ))
            })?;
        let is_last = idx + 1 == comps.len();
        {
            let mut c = drive.cache.lock().unwrap_or_else(|e| e.into_inner());
            c.put(&found.path, found.clone());
            c.put_id_path(&found.id, &found.path);
        }
        if !is_last && !found.is_dir {
            return Err(Error::not_found(format!(
                "小飞机网盘路径不存在：{p}（{} 不是目录）",
                found.path
            )));
        }
        cur = found;
        cur_id = cur.id.clone();
        cur_path = cur.path.clone();
    }
    let _ = parent_path(&p); // 兼容引入
    Ok(cur)
}

/// 解析目录逻辑路径为 folderId；不存在/不是目录报错。
pub(crate) async fn resolve_dir_id(drive: &FeijipanDrive, path: &str) -> Result<String> {
    let e = resolve(drive, path).await?;
    if !e.is_dir {
        return Err(Error::other(format!("{path} 不是目录")));
    }
    Ok(e.id)
}

/// 在 `parent_id` 下新建目录 `name`，返回新建条目（重新列目录定位）。
async fn create_dir(
    drive: &FeijipanDrive,
    parent_id: &str,
    parent_path: &str,
    name: &str,
) -> Result<RemoteEntry> {
    if name.trim().is_empty() {
        return Err(Error::other("目录名不能为空"));
    }
    let root = drive
        .api
        .post(
            "/app/file/folder/save",
            &json!({"folderId": parent_id, "folderName": name, "folderDesc": ""}),
        )
        .await?;
    // 实测响应：{"msg":"成功","code":200,"list":[{"path":"名字","id":2222701031}]}
    if let Some(id) = root.pointer("/list/0/id").map(|v| vstr(Some(v))) {
        if !id.is_empty() {
            return Ok(RemoteEntry {
                id,
                name: name.to_string(),
                path: join_path(parent_path, name),
                is_dir: true,
                size: 0,
                modified: Some(wp_core::util::now_ts()),
                created: Some(wp_core::util::now_ts()),
                thumbnail: None,
                raw: Some(root),
            });
        }
    }
    // 兼容：响应没有 list 时重新列目录找到它的 folderId
    let children = list_children(drive, parent_id, parent_path).await?;
    children
        .into_iter()
        .find(|e| e.name == name && e.is_dir)
        .ok_or_else(|| Error::not_found(format!("目录「{name}」创建后未出现在 {parent_path}")))
}

/// 递归创建目录（逐级）；已存在目录直接复用。
pub(crate) async fn ensure_dir(drive: &FeijipanDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    let comps: Vec<&str> = p.trim_start_matches('/').split('/').collect();
    let mut cur_id = ROOT_ID.to_string();
    let mut cur_path = "/".to_string();
    let mut cur = root_entry();
    for comp in comps {
        if comp.is_empty() {
            continue;
        }
        let children = list_children(drive, &cur_id, &cur_path).await?;
        if let Some(found) = children.iter().find(|e| e.name == comp).cloned() {
            if !found.is_dir {
                return Err(Error::other(format!(
                    "小飞机网盘 {} 下已有同名文件「{comp}」，不能创建目录",
                    cur_path
                )));
            }
            cur = found;
        } else {
            let created = create_dir(drive, &cur_id, &cur_path, comp).await?;
            cur = created;
        }
        cur_id = cur.id.clone();
        cur_path = cur.path.clone();
    }
    drive.clear_cache();
    let mut c = drive.cache.lock().unwrap_or_else(|e| e.into_inner());
    c.put(&p, cur.clone());
    c.put_id_path(&cur.id, &cur.path);
    Ok(cur)
}

/// 重命名文件/目录，返回更新后的条目。
pub(crate) async fn rename(
    drive: &FeijipanDrive,
    path: &str,
    new_name: &str,
) -> Result<RemoteEntry> {
    let new_name = new_name.trim();
    if new_name.is_empty() {
        return Err(Error::other("新名称不能为空"));
    }
    if new_name.contains('/') {
        return Err(Error::other("名称不能包含 /"));
    }
    let entry = resolve(drive, path).await?;
    if entry.id.is_empty() {
        return Err(Error::other(format!("{} 缺少服务端 id，无法改名", entry.path)));
    }
    if entry.is_dir {
        drive
            .api
            .post(
                "/app/file/folder/edit",
                &json!({"folderId": entry.id, "folderName": new_name, "folderDesc": ""}),
            )
            .await?;
    } else {
        drive
            .api
            .post(
                "/app/file/edit",
                &json!({"fileId": entry.id, "fileName": new_name, "fileDesc": ""}),
            )
            .await?;
    }
    drive.clear_cache();
    let parent = parent_path(&entry.path);
    let mut updated = entry.clone();
    updated.name = new_name.to_string();
    updated.path = join_path(&parent, new_name);
    let mut c = drive.cache.lock().unwrap_or_else(|e| e.into_inner());
    c.put(&updated.path, updated.clone());
    c.put_id_path(&updated.id, &updated.path);
    Ok(updated)
}

/// 删除（`to_recycle=true` 进回收站；`false` 仅用于回收站内彻底删除，见 [`crate::recycle`]）。
pub(crate) async fn delete(drive: &FeijipanDrive, paths: &[String]) -> Result<OpReport> {
    let mut file_ids: Vec<String> = Vec::new();
    let mut folder_ids: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for p in paths {
        match resolve(drive, p).await {
            Ok(e) if e.is_dir => folder_ids.push(e.id),
            Ok(e) => file_ids.push(e.id),
            Err(e) => errors.push(format!("{p}: {e}")),
        }
    }
    let mut ok = 0usize;
    if !file_ids.is_empty() || !folder_ids.is_empty() {
        drive
            .api
            .post(
                "/app/file/delete",
                &json!({
                    "fileIds": file_ids.join(","),
                    "folderIds": folder_ids.join(","),
                    "status": 0,
                }),
            )
            .await?;
        ok = file_ids.len() + folder_ids.len();
    }
    drive.clear_cache();
    Ok(OpReport {
        ok,
        failed: errors.len(),
        errors,
    })
}

/// 移动（`copy=false`）或复制（`copy=true`；小飞机网页端无复制接口 → `Unsupported`）。
pub(crate) async fn move_or_copy(
    drive: &FeijipanDrive,
    paths: &[String],
    dest_dir: &str,
    copy: bool,
) -> Result<OpReport> {
    if copy {
        return Err(Error::unsupported(
            "小飞机网盘网页端未提供复制接口（仅支持移动）",
        ));
    }
    let dest = resolve(drive, dest_dir).await?;
    if !dest.is_dir {
        return Err(Error::other(format!("{dest_dir} 不是目录")));
    }
    let mut file_ids: Vec<String> = Vec::new();
    let mut folder_ids: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for p in paths {
        match resolve(drive, p).await {
            Ok(e) if e.is_dir => {
                if e.id == dest.id {
                    errors.push(format!("{p}: 不能移动到自身"));
                    continue;
                }
                folder_ids.push(e.id);
            }
            Ok(e) => file_ids.push(e.id),
            Err(e) => errors.push(format!("{p}: {e}")),
        }
    }
    let mut ok = 0usize;
    if !file_ids.is_empty() || !folder_ids.is_empty() {
        drive
            .api
            .post(
                "/app/file/folder/move",
                &json!({
                    "fileIds": file_ids.join(","),
                    "folderIds": folder_ids.join(","),
                    "targetId": dest.id,
                }),
            )
            .await?;
        ok = file_ids.len() + folder_ids.len();
    }
    drive.clear_cache();
    Ok(OpReport {
        ok,
        failed: errors.len(),
        errors,
    })
}

/// 某目录的祖先链（从根开始、不含自身）：`GET /app/record/search/path?folderId=<id>`。
///
/// 实测返回 `{list:[{name,id}]}`（根的直接子目录返回空 list）。
async fn ancestors_of(drive: &FeijipanDrive, folder_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    if folder_id.is_empty() || folder_id == ROOT_ID {
        return out;
    }
    if let Ok(root) = drive
        .api
        .get(
            "/app/record/search/path",
            &[("folderId", folder_id.to_string())],
        )
        .await
    {
        if let Some(list) = root.get("list").and_then(Value::as_array) {
            for it in list {
                let n = vstr(it.get("name"));
                if !n.is_empty() {
                    out.push(n);
                }
            }
        }
    }
    out
}

/// 搜索关键词（`/app/record/search/list`）；`dir` 为 `"/"` 或空表示全盘。
///
/// 实测响应 `{total, code, offset, totalPage, limit, list:[...]}`（`list` 在根）；
/// 结果项带 `parentId` + `parentName`（父目录名）与 `addTime/updTime`；完整逻辑路径
/// 用 `/app/record/search/path?folderId=<parentId>` 的祖先链拼出（按 parentId 缓存）。
pub(crate) async fn search(drive: &FeijipanDrive, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Err(Error::other("搜索关键词不能为空"));
    }
    let (folder_id, base) = if dir.trim().is_empty() || norm_path(dir) == "/" {
        (ROOT_ID.to_string(), "/".to_string())
    } else {
        let p = norm_path(dir);
        (resolve_dir_id(drive, &p).await?, p)
    };
    let mut out: Vec<RemoteEntry> = Vec::new();
    let mut parent_cache: HashMap<String, String> = HashMap::new();
    let mut page = 1usize;
    loop {
        let root = drive
            .api
            .get(
                "/app/record/search/list",
                &[
                    ("offset", page.to_string()),
                    ("limit", PAGE_SIZE.to_string()),
                    ("search", kw.to_string()),
                    ("folderId", folder_id.clone()),
                    ("type", "0".to_string()),
                ],
            )
            .await?;
        let list = root
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in &list {
            let pid = vstr(item.get("parentId"));
            let parent = if pid.is_empty() || pid == ROOT_ID {
                "/".to_string()
            } else if let Some(p) = parent_cache.get(&pid) {
                p.clone()
            } else {
                let pname = vstr(item.get("parentName"));
                let mut parts = ancestors_of(drive, &pid).await;
                if !pname.is_empty() {
                    parts.push(pname);
                }
                let p = if parts.is_empty() {
                    base.clone()
                } else {
                    format!("/{}", parts.join("/"))
                };
                parent_cache.insert(pid.clone(), p.clone());
                p
            };
            let mut e = entry_from_item(item, &parent);
            // 若条目自带完整 path（未来接口变更）则优先
            let item_path = vstr(item.get("path"));
            if item_path.starts_with('/') {
                e.path = norm_path(&item_path);
            }
            out.push(e);
        }
        let total_page = root
            .get("totalPage")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if list.is_empty() || page >= total_page || page >= SEARCH_MAX_PAGES {
            break;
        }
        page += 1;
    }
    Ok(out)
}

/// 分类浏览：网页端列表接口的 `type` 过滤值。
///
/// `0` 全部、`1` 文件、`2` 文件夹、`3` 视频、`4` 压缩包、`5` 图片、`6` 其他、`7` 音频。
pub(crate) fn category_type(category: &str) -> Option<u32> {
    match category.to_ascii_lowercase().as_str() {
        "all" | "" => Some(0),
        "video" => Some(3),
        "audio" => Some(7),
        "image" => Some(5),
        "archive" => Some(4),
        "other" => Some(6),
        // 「文档」「应用」网页端没有对应 type：取文件类后按扩展名本地筛
        "doc" | "app" => Some(1),
        _ => None,
    }
}

/// 文档扩展名（`category=doc` 本地筛选）。
const DOC_EXT: &[&str] = &[
    "doc", "docx", "xls", "xlsx", "ppt", "pptx", "pdf", "txt", "md", "rtf", "csv", "wps", "ofd",
    "epub", "json", "xml", "log",
];
/// 应用/安装包扩展名（`category=app` 本地筛选）。
const APP_EXT: &[&str] = &[
    "apk", "ipa", "exe", "msi", "dmg", "pkg", "deb", "rpm", "appimage", "app", "bat", "sh", "jar",
    "xapk", "hap",
];

/// 分类浏览（根目录下按 `type` 过滤；`doc`/`app` 为客户端扩展名筛选）。
pub(crate) async fn category(drive: &FeijipanDrive, category: &str) -> Result<Vec<RemoteEntry>> {
    let cat = category.trim().to_ascii_lowercase();
    let ty = category_type(&cat)
        .ok_or_else(|| Error::unsupported(format!("小飞机网盘不支持分类「{category}」")))?;
    let mut out: Vec<RemoteEntry> = Vec::new();
    let mut page = 1usize;
    let max_pages = if cat == "doc" || cat == "app" {
        10
    } else {
        SEARCH_MAX_PAGES
    };
    loop {
        let root = drive
            .api
            .get(
                "/app/record/file/list",
                &[
                    ("offset", page.to_string()),
                    ("limit", PAGE_SIZE.to_string()),
                    ("folderId", ROOT_ID.to_string()),
                    ("type", ty.to_string()),
                ],
            )
            .await?;
        let list = root
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in &list {
            let e = entry_from_item(item, "/");
            // 分类浏览只列文件（目录不参与分类）
            if e.is_dir {
                continue;
            }
            if cat == "doc" || cat == "app" {
                let ext = e
                    .name
                    .rsplit_once('.')
                    .map(|(_, x)| x.to_ascii_lowercase())
                    .unwrap_or_default();
                let wanted = if cat == "doc" { DOC_EXT } else { APP_EXT };
                if !wanted.contains(&ext.as_str()) {
                    continue;
                }
            }
            out.push(e);
        }
        let total_page = root
            .get("totalPage")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if list.is_empty() || page >= total_page || page >= max_pages {
            break;
        }
        page += 1;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_time_formats() {
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("   "), None);
        // 本地时间解析成 Unix 秒（不硬编码时区，仅校验范围与顺序）
        let t = parse_time("2026-12-31 01:02:03").unwrap();
        assert!(t > 1_700_000_000 && t < 2_000_000_000);
        let t0 = parse_time("2026-12-31 00:00:00").unwrap();
        assert_eq!(t - t0, 3723);
        // 纯数字：秒 / 毫秒
        assert_eq!(parse_time("1700000000"), Some(1_700_000_000));
        assert_eq!(parse_time("1700000000000"), Some(1_700_000_000));
        assert_eq!(parse_time("0"), None);
        assert_eq!(parse_time("not-a-time"), None);
    }

    #[test]
    fn entry_from_file_item() {
        let item = json!({
            "fileType": 1,
            "fileId": "F100",
            "fileName": "报告.pdf",
            "fileSize": 2048,
            "fileIcon": "https://cdn/icon/pdf.png",
            "md5": "abc",
            "status": 0,
            "updTime": "2026-12-30 12:00:00"
        });
        let e = entry_from_item(&item, "/文档");
        assert!(!e.is_dir);
        assert_eq!(e.id, "F100");
        assert_eq!(e.name, "报告.pdf");
        assert_eq!(e.path, "/文档/报告.pdf");
        // fileSize 是 KB → 内部字节
        assert_eq!(e.size, 2048 * 1024);
        assert!(e.modified.is_some());
        assert!(e.thumbnail.is_none()); // 非媒体文件不把 fileUrl 当缩略图
        assert!(e.raw.is_some());
    }

    #[test]
    fn entry_from_folder_item() {
        let item = json!({
            "fileType": 2,
            "folderId": 123,
            "folderName": "照片",
            "folderIcon": "https://cdn/folder.png",
            "updTime": "2026-12-29 08:30:00"
        });
        let e = entry_from_item(&item, "/");
        assert!(e.is_dir);
        assert_eq!(e.id, "123");
        assert_eq!(e.path, "/照片");
        assert_eq!(e.size, 0);
        assert!(e.modified.is_some());
    }

    #[test]
    fn item_is_dir_heuristics() {
        assert!(item_is_dir(&json!({"fileType": 2})));
        assert!(item_is_dir(&json!({"fileType": "2"})));
        assert!(!item_is_dir(&json!({"fileType": 1, "folderId": 5})));
        assert!(item_is_dir(&json!({"folderId": 7, "folderName": "x"})));
        assert!(!item_is_dir(&json!({"fileId": "9", "fileName": "a"})));
        // 字符串数字类型的字段也兼容
        let e = entry_from_item(&json!({"fileType": "1", "fileId": 77, "fileName": "n", "fileSize": "10"}), "/");
        assert_eq!(e.id, "77");
        assert_eq!(e.size, 10 * 1024);
    }

    #[test]
    fn media_item_has_thumbnail_candidate() {
        let e = entry_from_item(
            &json!({"fileType": 1, "fileId": "I1", "fileName": "a.JPG", "fileUrl": "https://cdn/a.jpg?sig=1"}),
            "/",
        );
        assert_eq!(e.thumbnail.as_deref(), Some("https://cdn/a.jpg?sig=1"));
        let e = entry_from_item(
            &json!({"fileType": 1, "fileId": "I1", "fileName": "a.pdf", "fileUrl": "https://cdn/a.pdf"}),
            "/",
        );
        assert!(e.thumbnail.is_none());
        // 显式 thumbnail 字段优先
        let e = entry_from_item(
            &json!({"fileType": 1, "fileId": "I1", "fileName": "a.pdf", "thumbnailUrl": "https://cdn/t.jpg"}),
            "/",
        );
        assert_eq!(e.thumbnail.as_deref(), Some("https://cdn/t.jpg"));
    }

    #[test]
    fn root_entry_fields() {
        let r = root_entry();
        assert_eq!(r.id, "0");
        assert_eq!(r.path, "/");
        assert!(r.is_dir);
        assert_eq!(r.size, 0);
    }

    #[test]
    fn cache_ttl_and_id_map() {
        let mut c = PathCache::new(Duration::from_millis(50));
        let e = entry_from_item(&json!({"fileType": 1, "fileId": "F1", "fileName": "a.txt"}), "/");
        c.put("/a.txt", e.clone());
        c.put_id_path("F1", "/a.txt");
        assert_eq!(c.get("/a.txt").map(|x| x.id), Some("F1".to_string()));
        assert_eq!(c.path_of_id("F1").as_deref(), Some("/a.txt"));
        std::thread::sleep(Duration::from_millis(70));
        assert!(c.get("/a.txt").is_none());
        c.clear();
        assert!(c.path_of_id("F1").is_none());
    }

    #[test]
    fn category_type_mapping() {
        assert_eq!(category_type("all"), Some(0));
        assert_eq!(category_type("video"), Some(3));
        assert_eq!(category_type("audio"), Some(7));
        assert_eq!(category_type("image"), Some(5));
        assert_eq!(category_type("other"), Some(6));
        assert_eq!(category_type("archive"), Some(4));
        assert_eq!(category_type("doc"), Some(1));
        assert_eq!(category_type("app"), Some(1));
        assert_eq!(category_type("unknown"), None);
        assert!(DOC_EXT.contains(&"pdf"));
        assert!(APP_EXT.contains(&"apk"));
    }

    #[test]
    fn doc_and_app_extensions() {
        for f in ["a.pdf", "b.DOCX", "c.xlsx", "d.md", "e.txt"] {
            let ext = f.rsplit_once('.').unwrap().1.to_ascii_lowercase();
            assert!(DOC_EXT.contains(&ext.as_str()), "{f}");
        }
        for f in ["a.apk", "b.EXE", "c.dmg", "d.jar"] {
            let ext = f.rsplit_once('.').unwrap().1.to_ascii_lowercase();
            assert!(APP_EXT.contains(&ext.as_str()), "{f}");
        }
        assert!(!DOC_EXT.contains(&"mp4"));
        assert!(!APP_EXT.contains(&"pdf"));
    }
}
