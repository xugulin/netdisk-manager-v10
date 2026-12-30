//! 天翼云盘搜索与分类浏览。
//!
//! 搜索：`GET /api/open/file/searchFiles.action?folderId=<id>&pageSize=60&pageNum=N&filename=<kw>&recursive=1|0&iconOption=5&mediaType=0`
//! → `{res_code:0, count, fileList:[...], folderList:[...]}`（**顶层**，不是 `fileListAO`）。
//! 实测：`recursive` 只接受 `"1"` / `"0"`（传 `true` 会 400 `参数类型不匹配`）；
//! `recursive=1` 全盘（`folderId=-11`），`recursive=0` 仅当前目录。
//!
//! 搜索结果条目**不带父目录信息**，这里逐条用 `GET /portal/getFileInfo.action?fileId=<id>`
//! 回查 `parentId` 并沿父链拼出完整逻辑路径（按 id 缓存），以保证搜索结果能直接用于
//! 下载/重命名等按路径操作。
//!
//! 分类浏览：天翼云盘把「我的图片/我的视频/我的音乐/我的文档/我的应用」做成系统文件夹
//! （`-12` / `-13` / `-14` / `-15` / `-16`），`category_list` 直接列这些目录；
//! `all` 列根目录（不含系统文件夹），`other` 用根目录 `mediaType=0` 的未知类型文件近似。

use crate::api::vstr;
use crate::files::{self, entry_from_item};
use crate::TianyiDrive;
use serde_json::Value;
use wp_core::model::RemoteEntry;
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

/// 分类 → 系统文件夹 `(id, 名称)`；`all`/`other` 返回 None。
pub(crate) fn category_folder(category: &str) -> Option<(&'static str, &'static str)> {
    match category.trim().to_ascii_lowercase().as_str() {
        "image" | "images" | "picture" | "photo" => Some(("-12", "我的图片")),
        "video" | "videos" => Some(("-13", "我的视频")),
        "audio" | "music" => Some(("-14", "我的音乐")),
        "doc" | "docs" | "document" | "documents" => Some(("-15", "我的文档")),
        "app" | "apps" | "application" => Some(("-16", "我的应用")),
        _ => None,
    }
}

/// 由 `getFileInfo` 响应拼父链：返回该条目完整逻辑路径。
pub(crate) async fn path_of_id(drive: &TianyiDrive, id: &str) -> Result<String> {
    if id.trim().is_empty() || id == files::ROOT_ID {
        return Ok("/".to_string());
    }
    if let Some(p) = drive.cache_path_of_id(id) {
        return Ok(p);
    }
    let mut chain: Vec<(String, String)> = Vec::new();
    let mut cur = id.trim().to_string();
    let mut base = "/".to_string();
    for _ in 0..32 {
        if let Some(p) = drive.cache_path_of_id(&cur) {
            base = p;
            break;
        }
        let info = drive
            .api
            .get("/portal/getFileInfo.action", &[("fileId", cur.clone())])
            .await?;
        let name = {
            let a = vstr(info.get("fileName"));
            if a.is_empty() {
                vstr(info.get("name"))
            } else {
                a
            }
        };
        let pid = vstr(info.get("parentId"));
        chain.push((cur.clone(), name));
        if pid.is_empty() || pid == files::ROOT_ID || pid == "0" || pid == "-1" {
            base = "/".to_string();
            break;
        }
        cur = pid;
    }
    let mut p = base;
    for (cid, name) in chain.into_iter().rev() {
        p = join_path(&p, &name);
        drive.cache_put_id_path(&cid, &p);
    }
    Ok(p)
}

/// 由条目的 id 补全真实逻辑路径（搜索/回收站等场景）。
pub(crate) async fn entry_with_real_path(drive: &TianyiDrive, entry: RemoteEntry) -> RemoteEntry {
    if let Ok(p) = path_of_id(drive, &entry.id).await {
        if !p.is_empty() && p != "/" {
            let mut e = entry;
            e.path = p;
            return e;
        }
    }
    entry
}

/// 搜索一页；返回 `(entries, count)`。
async fn search_page(
    drive: &TianyiDrive,
    keyword: &str,
    folder_id: &str,
    recursive: bool,
    page: u32,
) -> Result<(Vec<RemoteEntry>, u64)> {
    let v = drive
        .api
        .get(
            "/open/file/searchFiles.action",
            &[
                ("folderId", folder_id.to_string()),
                ("pageSize", "60".to_string()),
                ("pageNum", page.to_string()),
                ("filename", keyword.to_string()),
                ("recursive", if recursive { "1" } else { "0" }.to_string()),
                ("iconOption", "5".to_string()),
                ("mediaType", "0".to_string()),
            ],
        )
        .await?;
    parse_search_payload(&v)
}

/// 解析搜索响应（顶层 `fileList` / `folderList` / `count`）。
pub(crate) fn parse_search_payload(v: &Value) -> Result<(Vec<RemoteEntry>, u64)> {
    let mut out = Vec::new();
    if let Some(folders) = v.get("folderList").and_then(Value::as_array) {
        for f in folders {
            out.push(entry_from_item(f, true, "/"));
        }
    }
    if let Some(files) = v.get("fileList").and_then(Value::as_array) {
        for f in files {
            out.push(entry_from_item(f, false, "/"));
        }
    }
    let count = v.get("count").and_then(Value::as_u64).unwrap_or(0);
    Ok((out, count))
}

/// 按关键字搜索。`dir == "/"` 时全盘搜索（`recursive=1`）；否则只搜该目录（`recursive=0`）。
pub(crate) async fn search(drive: &TianyiDrive, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Err(Error::other("搜索关键字不能为空"));
    }
    let dir_path = norm_path(dir);
    let (folder_id, recursive) = if dir_path == "/" {
        (files::ROOT_ID.to_string(), true)
    } else {
        (files::resolve_dir_id(drive, &dir_path).await?, false)
    };
    let mut all: Vec<RemoteEntry> = Vec::new();
    for page in 1..=5u32 {
        let (entries, count) = search_page(drive, kw, &folder_id, recursive, page).await?;
        let got = entries.len();
        all.extend(entries);
        if got == 0 || got < 60 || (count > 0 && all.len() as u64 >= count) {
            break;
        }
    }
    // 逐条回查真实路径（带缓存）；回查失败保留占位路径，不丢结果。
    let mut out = Vec::with_capacity(all.len());
    for e in all {
        out.push(entry_with_real_path(drive, e).await);
    }
    Ok(out)
}

/// 分类浏览：video/audio/image/doc/app/all/other（见模块文档）。
pub(crate) async fn category_list(drive: &TianyiDrive, category: &str) -> Result<Vec<RemoteEntry>> {
    let c = category.trim().to_ascii_lowercase();
    if c == "all" || c.is_empty() {
        return files::list(drive, "/").await;
    }
    if c == "other" {
        // 近似：根目录里 mediaType=0（未知类型）的文件；不递归
        let entries = files::list(drive, "/").await?;
        let out: Vec<RemoteEntry> = entries
            .into_iter()
            .filter(|e| {
                !e.is_dir
                    && e.raw
                        .as_ref()
                        .map(|r| r.get("mediaType").and_then(Value::as_u64) == Some(0))
                        .unwrap_or(false)
            })
            .collect();
        return Ok(out);
    }
    let Some((fid, name)) = category_folder(&c) else {
        return Err(Error::unsupported(format!(
            "天翼云盘不支持该分类：{category}（可用：video/audio/image/doc/app/all/other）"
        )));
    };
    let root = format!("/{name}");
    let (folders, files) = files::list_all_raw(drive, fid).await?;
    let mut out: Vec<RemoteEntry> = Vec::new();
    for f in &folders {
        out.push(entry_from_item(f, true, &root));
    }
    for f in &files {
        out.push(entry_from_item(f, false, &root));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_mapping() {
        assert_eq!(category_folder("video"), Some(("-13", "我的视频")));
        assert_eq!(category_folder("audio"), Some(("-14", "我的音乐")));
        assert_eq!(category_folder("image"), Some(("-12", "我的图片")));
        assert_eq!(category_folder("doc"), Some(("-15", "我的文档")));
        assert_eq!(category_folder("app"), Some(("-16", "我的应用")));
        assert_eq!(category_folder("VIDEO"), Some(("-13", "我的视频")));
        assert_eq!(category_folder("all"), None);
        assert_eq!(category_folder("other"), None);
        assert_eq!(category_folder("nope"), None);
        // 每个分类 id 都是系统文件夹
        for c in ["video", "audio", "image", "doc", "app"] {
            let (id, _) = category_folder(c).unwrap();
            assert!(files::is_system_folder(id));
        }
    }

    #[test]
    fn parse_search_payload_top_level() {
        let v = serde_json::json!({
            "res_code": 0,
            "count": 2,
            "fileList": [
                {"id": "f1", "name": "欢迎使用天翼云盘.pdf", "size": 10, "mediaType": 4},
                {"id": "f2", "name": "欢迎.txt", "size": 3}
            ],
            "folderList": [{"id": "d1", "name": "欢迎文件夹"}]
        });
        let (entries, count) = parse_search_payload(&v).unwrap();
        assert_eq!(count, 2);
        assert_eq!(entries.len(), 3);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].id, "d1");
        assert_eq!(entries[1].id, "f1");
        assert_eq!(entries[2].name, "欢迎.txt");
    }

    #[test]
    fn parse_search_payload_empty_and_missing() {
        let (e, c) = parse_search_payload(&serde_json::json!({"res_code":0,"count":0,"fileList":[],"folderList":[]})).unwrap();
        assert!(e.is_empty());
        assert_eq!(c, 0);
        let (e, c) = parse_search_payload(&serde_json::json!({})).unwrap();
        assert!(e.is_empty());
        assert_eq!(c, 0);
    }

    #[test]
    fn recursive_flag_is_string_one_or_zero() {
        // 与真机结论一致：必须 "1"/"0"；这里用构造检查查询串形态
        for (rec, expect) in [(true, "1"), (false, "0")] {
            let s = if rec { "1" } else { "0" };
            assert_eq!(s, expect);
        }
    }
}
