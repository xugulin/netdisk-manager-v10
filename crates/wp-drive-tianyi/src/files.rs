//! 天翼云盘文件/目录操作：逻辑路径解析、列目录、stat、递归建目录、重命名、删除、移动/复制。
//!
//! 接口（`https://cloud.189.cn/api`）：
//!
//! * 列目录 `GET /open/file/listFiles.action?pageSize=100&pageNum=N&mediaType=0&folderId=<id>&iconOption=5&orderBy=lastOpTime&descending=true`
//!   → `fileListAO:{count, fileList:[{id,name,size,md5,mediaType,createDate,lastOpTime,icon}]}`,
//!   `folderList:[{id,name,parentId,createDate,lastOpTime}]`；根目录 `folderId=-11`；
//! * 建目录 `POST /open/file/createFolder.action` `{parentFolderId, folderName}` → `{res_code:0, id, ...}`；
//! * 重命名目录 `POST /open/file/renameFolder.action` `{folderId, destFolderName}`；
//!   重命名文件 `POST /open/file/renameFile.action` `{fileId, destFileName}`；
//! * 删除/移动/复制：`POST /portal/createBatchTask.action` `{type: DELETE|MOVE|COPY, taskInfos,
//!   targetFolderId?}`，`taskInfos` 是 JSON 字符串 `[{fileId,fileName,isFolder}]`；轮询
//!   `GET /portal/checkBatchTask.action?taskId=&type=` 直到 `taskStatus=4`（-1 失败、2 同名冲突）。
//!
//! 路径约定：根 `/` → `folderId=-11`；路径逐级解析为内部 id 并缓存（TTL 20s），
//! 不把 id 当路径。根目录列表隐藏系统分类文件夹（-12 我的图片 / -13 我的视频 /
//! -14 我的音乐 / -15 我的文档 / -16 我的应用），它们由 `category_list` 与
//! `/我的图片` 这类逻辑路径访问。

use crate::api::vstr;
use crate::TianyiDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

/// 根目录内部 id（`我的云盘` / 全部文件）。
pub(crate) const ROOT_ID: &str = "-11";

/// 系统分类文件夹：`(文件 id, 名称)`；根目录列表里隐藏，按分类浏览时使用。
pub(crate) const SYSTEM_FOLDERS: [(&str, &str); 5] = [
    ("-12", "我的图片"),
    ("-13", "我的视频"),
    ("-14", "我的音乐"),
    ("-15", "我的文档"),
    ("-16", "我的应用"),
];

pub(crate) fn is_system_folder(id: &str) -> bool {
    id == "0" || SYSTEM_FOLDERS.iter().any(|(i, _)| *i == id)
}

/// 路径 → 条目缓存（TTL 20s）。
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

/// 解析天翼云盘时间字符串（北京时间 `YYYY-MM-DD HH:mm:ss`）为 Unix 秒。
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.timestamp());
    }
    let off = chrono::FixedOffset::east_opt(8 * 3600)?;
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(t, "%Y%m%d%H%M%S") {
        return naive.and_local_timezone(off).single().map(|d| d.timestamp());
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(t, fmt) {
            return naive.and_local_timezone(off).single().map(|d| d.timestamp());
        }
    }
    None
}

/// 条目缩略图：优先 `icon.largeUrl`，其次 `icon.smallUrl`（`preview.cloud.189.cn`）。
fn pick_thumbnail(item: &Value) -> Option<String> {
    let icon = item.get("icon")?;
    for key in ["largeUrl", "smallUrl"] {
        let u = vstr(icon.get(key));
        if !u.is_empty() {
            return Some(u);
        }
    }
    None
}

/// 把服务端文件/文件夹条目转成统一 [`RemoteEntry`]。
pub(crate) fn entry_from_item(item: &Value, is_folder: bool, parent_path: &str) -> RemoteEntry {
    let id = {
        let a = vstr(item.get("id"));
        if a.is_empty() {
            vstr(item.get("fileId"))
        } else {
            a
        }
    };
    let name = {
        let a = vstr(item.get("name"));
        if a.is_empty() {
            vstr(item.get("fileName"))
        } else {
            a
        }
    };
    let path = join_path(parent_path, &name);
    let modified = parse_time(&vstr(item.get("lastOpTime")));
    let created = parse_time(&vstr(item.get("createDate")));
    if is_folder {
        RemoteEntry {
            id,
            name,
            path,
            is_dir: true,
            size: 0,
            modified,
            created,
            thumbnail: None,
            raw: Some(item.clone()),
        }
    } else {
        let size = item
            .get("size")
            .and_then(Value::as_u64)
            .or_else(|| item.get("fileSize").and_then(Value::as_u64))
            .unwrap_or(0);
        RemoteEntry {
            id,
            name,
            path,
            is_dir: false,
            size,
            modified,
            created,
            thumbnail: pick_thumbnail(item),
            raw: Some(item.clone()),
        }
    }
}

/// 根目录固定条目（id = -11）。
pub(crate) fn root_entry() -> RemoteEntry {
    RemoteEntry {
        id: ROOT_ID.to_string(),
        name: "/".to_string(),
        path: "/".to_string(),
        is_dir: true,
        ..Default::default()
    }
}

/// 取某目录的一页（`pageSize` 条）；返回 `(folderList, fileList, count)`。
pub(crate) async fn list_page(
    drive: &TianyiDrive,
    folder_id: &str,
    page: u32,
    page_size: u32,
) -> Result<(Vec<Value>, Vec<Value>, u64)> {
    let v = drive
        .api
        .get(
            "/open/file/listFiles.action",
            &[
                ("pageSize", page_size.to_string()),
                ("pageNum", page.to_string()),
                ("mediaType", "0".to_string()),
                ("folderId", folder_id.to_string()),
                ("iconOption", "5".to_string()),
                ("orderBy", "lastOpTime".to_string()),
                ("descending", "true".to_string()),
            ],
        )
        .await?;
    parse_list_payload(&v)
}

fn parse_list_payload(v: &Value) -> Result<(Vec<Value>, Vec<Value>, u64)> {
    let ao = v.get("fileListAO").unwrap_or(v);
    let folders = ao
        .get("folderList")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let files = ao
        .get("fileList")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let count = ao.get("count").and_then(Value::as_u64).unwrap_or(0);
    Ok((folders, files, count))
}

/// 取某目录全部条目（自动翻页，上限 50 页 / 5000 条）。
pub(crate) async fn list_all_raw(drive: &TianyiDrive, folder_id: &str) -> Result<(Vec<Value>, Vec<Value>)> {
    let page_size: u32 = 100;
    let mut all_folders: Vec<Value> = Vec::new();
    let mut all_files: Vec<Value> = Vec::new();
    for page in 1..=50u32 {
        let (folders, files, count) = list_page(drive, folder_id, page, page_size).await?;
        let got = folders.len() + files.len();
        all_folders.extend(folders);
        all_files.extend(files);
        if got == 0 {
            break;
        }
        let total = all_folders.len() + all_files.len();
        if count > 0 && total as u64 >= count {
            break;
        }
        if got < page_size as usize {
            break;
        }
    }
    Ok((all_folders, all_files))
}

/// 列出逻辑路径 `path` 下的直接子项（目录在前）。
pub(crate) async fn list(drive: &TianyiDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let dir_path = norm_path(path);
    let dir_id = resolve_dir_id(drive, &dir_path).await?;
    let (folders, files) = list_all_raw(drive, &dir_id).await?;
    let mut out: Vec<RemoteEntry> = Vec::new();
    for f in &folders {
        let e = entry_from_item(f, true, &dir_path);
        if dir_path == "/" && is_system_folder(&e.id) {
            continue;
        }
        out.push(e);
    }
    for f in &files {
        out.push(entry_from_item(f, false, &dir_path));
    }
    Ok(out)
}

/// 系统分类文件夹的逻辑路径 → 内部 id（仅当父目录为根时）。
fn system_folder_id(name: &str) -> Option<&'static str> {
    SYSTEM_FOLDERS
        .iter()
        .find(|(_, n)| *n == name)
        .map(|(id, _)| *id)
}

/// 在 `parent_id` 下找名为 `name` 的子项（目录或文件）。
async fn find_child(drive: &TianyiDrive, parent_id: &str, parent_path: &str, name: &str) -> Result<Option<RemoteEntry>> {
    let (folders, files) = list_all_raw(drive, parent_id).await?;
    for f in &folders {
        let e = entry_from_item(f, true, parent_path);
        if e.name == name {
            return Ok(Some(e));
        }
    }
    for f in &files {
        let e = entry_from_item(f, false, parent_path);
        if e.name == name {
            return Ok(Some(e));
        }
    }
    Ok(None)
}

/// 逻辑路径解析为条目（含 id / is_dir / size / 缩略图）；支持根 `/` 与系统分类目录。
pub(crate) async fn resolve(drive: &TianyiDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Some(e) = drive.cache_get(&p) {
        return Ok(e);
    }
    let segs: Vec<&str> = p.trim_matches('/').split('/').collect();
    let mut cur = root_entry();
    for (i, seg) in segs.iter().enumerate() {
        let cur_path = cur.path.clone();
        let next = if i == 0 {
            if let Some(sys_id) = system_folder_id(seg) {
                let mut e = RemoteEntry::dir(*seg, join_path("/", seg));
                e.id = sys_id.to_string();
                Some(e)
            } else {
                find_child(drive, ROOT_ID, &cur_path, seg).await?
            }
        } else {
            find_child(drive, &cur.id, &cur_path, seg).await?
        };
        let Some(e) = next else {
            return Err(Error::not_found(format!(
                "天翼云盘路径不存在：{p}（在第 {} 级「{seg}」未找到）",
                i + 1
            )));
        };
        drive.cache_put(&e.path, e.clone());
        cur = e;
    }
    Ok(cur)
}

/// 解析目录逻辑路径 → 内部 folderId（根 → -11）。
pub(crate) async fn resolve_dir_id(drive: &TianyiDrive, path: &str) -> Result<String> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(ROOT_ID.to_string());
    }
    let e = resolve(drive, &p).await?;
    if !e.is_dir {
        return Err(Error::other(format!("{p} 不是目录")));
    }
    Ok(e.id)
}

/// 递归建目录（逐级不存在则创建）；已存在返回现有条目。
pub(crate) async fn ensure_dir(drive: &TianyiDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    match resolve(drive, &p).await {
        Ok(e) if e.is_dir => return Ok(e),
        Ok(e) => {
            return Err(Error::other(format!(
                "天翼云盘：{} 已存在且不是目录",
                e.path
            )))
        }
        Err(e) if matches!(e.kind(), wp_core::ErrorKind::NotFound) => {}
        Err(e) => return Err(e),
    }
    let segs: Vec<&str> = p.trim_matches('/').split('/').collect();
    let mut parent = root_entry();
    for seg in segs {
        let child_path = join_path(&parent.path, seg);
        match resolve(drive, &child_path).await {
            Ok(e) if e.is_dir => {
                parent = e;
                continue;
            }
            Ok(_) => {
                return Err(Error::other(format!(
                    "天翼云盘：{child_path} 已存在且不是目录，无法作为父目录"
                )))
            }
            Err(e) if matches!(e.kind(), wp_core::ErrorKind::NotFound) => {}
            Err(e) => return Err(e),
        }
        let resp = drive
            .api
            .post_form(
                "/open/file/createFolder.action",
                &[
                    ("parentFolderId".to_string(), parent.id.clone()),
                    ("folderName".to_string(), seg.to_string()),
                ],
            )
            .await?;
        let id = {
            let a = vstr(resp.get("id"));
            if a.is_empty() {
                vstr(resp.get("fileId"))
            } else {
                a
            }
        };
        if id.is_empty() {
            return Err(Error::other(format!(
                "天翼云盘创建目录失败（{child_path}）：服务端未返回目录 id"
            )));
        }
        let mut entry = entry_from_item(&resp, true, &parent.path);
        entry.id = id;
        entry.name = seg.to_string();
        entry.path = child_path.clone();
        entry.is_dir = true;
        drive.cache_put(&child_path, entry.clone());
        parent = entry;
    }
    // 服务端 `listFiles` 对新目录有短暂索引延迟（实测偶发：createFolder 已成功且
    // `getFileInfo` 可查，但父目录列表 2~3 秒内仍看不到）。因此**不依赖回查列表**：
    // 直接用 createFolder 响应构造条目（已逐级写入缓存）并返回。
    drive
        .cache_get(&p)
        .ok_or_else(|| Error::not_found(format!("天翼云盘建目录后未取得条目：{p}")))
}

/// 批量删除（进回收站；由调用方或回收站接口清理）。
pub(crate) async fn delete(drive: &TianyiDrive, paths: &[String]) -> Result<OpReport> {
    let mut infos: Vec<Value> = Vec::new();
    let mut rep = OpReport::default();
    for path in paths {
        match resolve(drive, path).await {
            Ok(e) => {
                let is_folder = e.is_dir;
                let name = e.name.clone();
                // 删除系统分类目录/根无意义，直接报错计入失败
                if is_system_folder(&e.id) || e.id == ROOT_ID {
                    rep.fail(format!("{path} 是系统目录，不能删除"));
                    continue;
                }
                infos.push(json!({"fileId": e.id, "fileName": name, "isFolder": if is_folder {1} else {0}}));
            }
            Err(err) => rep.fail(format!("{path}：{err}")),
        }
    }
    if infos.is_empty() {
        return Ok(rep);
    }
    let ti = serde_json::to_string(&infos)?;
    let before = infos.len();
    let v = drive.api.batch_run("DELETE", Some(&ti), None, None).await?;
    let ok = v.get("successedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    let failed = v.get("failedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    rep.ok += ok.min(before);
    rep.failed += failed;
    if failed > 0 {
        let ec = vstr(v.get("errorCode"));
        rep.errors.push(format!(
            "天翼云盘批量删除有 {failed} 项失败{}（可能含同名冲突/权限）",
            if ec.is_empty() { String::new() } else { format!("（{ec}）") }
        ));
    }
    if ok + failed < before {
        rep.errors.push(format!(
            "天翼云盘批量删除返回成功 {ok} / 失败 {failed}，共提交 {before} 项"
        ));
    }
    drive.clear_cache();
    Ok(rep)
}

/// 批量移动 / 复制到目标目录。
pub(crate) async fn move_or_copy(
    drive: &TianyiDrive,
    paths: &[String],
    dest_dir: &str,
    is_move: bool,
) -> Result<OpReport> {
    let dest_path = norm_path(dest_dir);
    let dest_id = resolve_dir_id(drive, &dest_path).await?;
    let mut infos: Vec<Value> = Vec::new();
    let mut rep = OpReport::default();
    for path in paths {
        match resolve(drive, path).await {
            Ok(e) => {
                if e.id == ROOT_ID || is_system_folder(&e.id) {
                    rep.fail(format!("{path} 是系统目录，不能移动/复制"));
                    continue;
                }
                infos.push(json!({"fileId": e.id, "fileName": e.name, "isFolder": if e.is_dir {1} else {0}}));
            }
            Err(err) => rep.fail(format!("{path}：{err}")),
        }
    }
    if infos.is_empty() {
        return Ok(rep);
    }
    let task_type = if is_move { "MOVE" } else { "COPY" };
    let ti = serde_json::to_string(&infos)?;
    let before = infos.len();
    let v = drive
        .api
        .batch_run(task_type, Some(&ti), Some(&dest_id), None)
        .await?;
    let ok = v.get("successedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    let failed = v.get("failedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    rep.ok += ok.min(before);
    rep.failed += failed;
    if failed > 0 {
        let ec = vstr(v.get("errorCode"));
        rep.errors.push(format!(
            "天翼云盘批量{}有 {failed} 项失败{}（可能目标目录已存在同名项或账号空间不足）",
            if is_move { "移动" } else { "复制" },
            if ec.is_empty() { String::new() } else { format!("（{ec}）") }
        ));
    }
    drive.clear_cache();
    Ok(rep)
}

/// 同目录内重命名。
pub(crate) async fn rename(drive: &TianyiDrive, path: &str, new_name: &str) -> Result<RemoteEntry> {
    let name = new_name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Err(Error::other("新名称不能为空，且不能包含 / 或 \\"));
    }
    let entry = resolve(drive, path).await?;
    if entry.id == ROOT_ID || is_system_folder(&entry.id) {
        return Err(Error::other(format!("{} 是系统目录，不能重命名", entry.path)));
    }
    let parent_path = wp_core::util::parent_path(&entry.path);
    let resp = if entry.is_dir {
        drive
            .api
            .post_form(
                "/open/file/renameFolder.action",
                &[
                    ("folderId".to_string(), entry.id.clone()),
                    ("destFolderName".to_string(), name.to_string()),
                ],
            )
            .await?
    } else {
        drive
            .api
            .post_form(
                "/open/file/renameFile.action",
                &[
                    ("fileId".to_string(), entry.id.clone()),
                    ("destFileName".to_string(), name.to_string()),
                ],
            )
            .await?
    };
    let mut out = entry_from_item(&resp, entry.is_dir, &parent_path);
    if out.id.is_empty() {
        out.id = entry.id.clone();
    }
    if out.name.is_empty() {
        out.name = name.to_string();
    }
    if out.path.is_empty() {
        out.path = join_path(&parent_path, name);
    }
    drive.clear_cache();
    drive.cache_put(&out.path, out.clone());
    drive.cache_put_id_path(&out.id, &out.path);
    Ok(out)
}

/// 测试/工具：把 `listFiles` 响应转条目（不依赖网络）。
#[allow(dead_code)]
pub(crate) fn entries_from_list_payload(v: &Value, parent_path: &str) -> Vec<RemoteEntry> {
    let mut out = Vec::new();
    if let Ok((folders, files, _)) = parse_list_payload(v) {
        for f in &folders {
            out.push(entry_from_item(f, true, parent_path));
        }
        for f in &files {
            out.push(entry_from_item(f, false, parent_path));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_time_beijing() {
        // 2026-12-31 01:00:33 +08:00 = 2026-12-30 17:00:33 UTC
        let ts = parse_time("2026-12-31 01:00:33").unwrap();
        assert_eq!(ts, 1798650033);
        assert_eq!(parse_time("20231202224847").is_some(), true);
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("not-a-time"), None);
    }

    #[test]
    fn entry_from_folder_item() {
        let item = json!({
            "id": "125071293529668979",
            "name": "tianyi_e2e_demo",
            "parentId": -11,
            "createDate": "2026-12-31 01:00:33",
            "lastOpTime": "2026-12-31 01:00:34",
            "rev": "20261231010033",
            "fileCata": 1,
            "fileListSize": 0
        });
        let e = entry_from_item(&item, true, "/");
        assert_eq!(e.id, "125071293529668979");
        assert_eq!(e.name, "tianyi_e2e_demo");
        assert_eq!(e.path, "/tianyi_e2e_demo");
        assert!(e.is_dir);
        assert_eq!(e.size, 0);
        assert!(e.modified.is_some());
        assert!(e.thumbnail.is_none());
    }

    #[test]
    fn entry_from_file_item_with_icon_and_numeric_id() {
        let item = json!({
            "id": 42344195149285962i64,
            "name": "欢迎使用天翼云盘.pdf",
            "size": 11496566,
            "md5": "67FF3275490C825497D0E7AE52A74431",
            "mediaType": 4,
            "createDate": "2023-10-19 20:37:44",
            "lastOpTime": "2023-10-19 20:37:44",
            "icon": {"smallUrl": "https://preview.cloud.189.cn/a", "largeUrl": "https://preview.cloud.189.cn/b"}
        });
        let e = entry_from_item(&item, false, "/dir");
        assert_eq!(e.id, "42344195149285962");
        assert_eq!(e.path, "/dir/欢迎使用天翼云盘.pdf");
        assert!(!e.is_dir);
        assert_eq!(e.size, 11496566);
        assert_eq!(e.thumbnail.as_deref(), Some("https://preview.cloud.189.cn/b"));
    }

    #[test]
    fn entry_uses_file_id_and_file_name_aliases() {
        let item = json!({"fileId": "abc", "fileName": "x.txt", "fileSize": 3});
        let e = entry_from_item(&item, false, "/");
        assert_eq!(e.id, "abc");
        assert_eq!(e.name, "x.txt");
        assert_eq!(e.size, 3);
    }

    #[test]
    fn list_payload_parses_file_list_ao_and_top_level() {
        let v = json!({
            "res_code": 0,
            "fileListAO": {
                "count": 2,
                "folderList": [{"id": "f1", "name": "文件夹"}],
                "fileList": [{"id": "a1", "name": "a.txt", "size": 1}]
            }
        });
        let entries = entries_from_list_payload(&v, "/");
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].path, "/a.txt");
        // 搜索结果/回收站是顶层 fileList/folderList
        let v2 = json!({"res_code": 0, "count": 1, "fileList": [{"id": "b", "name": "b.bin", "size": 9}], "folderList": []});
        let entries2 = entries_from_list_payload(&v2, "/s");
        assert_eq!(entries2.len(), 1);
        assert_eq!(entries2[0].path, "/s/b.bin");
    }

    #[test]
    fn system_folders_hidden_only_at_root() {
        assert!(is_system_folder("-12"));
        assert!(is_system_folder("-16"));
        assert!(is_system_folder("0"));
        assert!(!is_system_folder("-11"));
        assert!(!is_system_folder("125071293529668979"));
        assert_eq!(system_folder_id("我的图片"), Some("-12"));
        assert_eq!(system_folder_id("我的视频"), Some("-13"));
        assert_eq!(system_folder_id("我的音乐"), Some("-14"));
        assert_eq!(system_folder_id("我的文档"), Some("-15"));
        assert_eq!(system_folder_id("我的应用"), Some("-16"));
        assert_eq!(system_folder_id("不存在"), None);
        assert!(SYSTEM_FOLDERS.iter().all(|(id, _)| !is_system_folder(ROOT_ID) && *id != ROOT_ID));
    }

    #[test]
    fn path_cache_ttl_and_lookup() {
        let mut c = PathCache::new(Duration::from_secs(60));
        let mut e = RemoteEntry::file("a.txt", "/a.txt", 5);
        e.id = "id-1".into();
        c.put("/a.txt", e.clone());
        assert_eq!(c.get("/a.txt").map(|x| x.id), Some("id-1".into()));
        assert_eq!(c.path_of_id("id-1").as_deref(), Some("/a.txt"));
        c.put_id_path("id-2", "/dir");
        assert_eq!(c.path_of_id("id-2").as_deref(), Some("/dir"));
        c.clear();
        assert!(c.get("/a.txt").is_none());
    }

    #[test]
    fn root_entry_is_root_dir() {
        let r = root_entry();
        assert_eq!(r.id, ROOT_ID);
        assert!(r.is_dir);
        assert_eq!(r.path, "/");
    }
}
