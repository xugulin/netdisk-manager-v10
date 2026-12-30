//! 搜索与分类浏览。
//!
//! 已真机验证（2026-12）：
//! * 搜索 `weiyunFileSearch/FileSearchbyKeyWord`（cmd 247251）：
//!   `{type:0, key_word, local_context:"", location:0}` → `{search_result_list, total_number,
//!   server_context, finish_flag}`；每个结果 `{type, file_item?, dir_item?, ...}`，
//!   `file_item.pdir_key` 是文件所在目录 key（微云搜索是**全盘**的，没有限定目录参数；
//!   本适配器按 `dir` 参数在本地过滤）。翻页把上一次的 `server_context` 回填到 `local_context`。
//! * 分类 `weiyunFileLibClient/LibNewPageListGet`（cmd 26116）：
//!   `{lib_id, sort_type, local_version, count, group_id, is_desc_order}` →
//!   `{FileItem_items, server_version, finish_flag}`；`lib_id`：1=文档 2=图片 3=音乐 4=视频 5=其他；
//!   翻页把 `server_version` 回填到 `local_version`。
//! * 结果条目的父目录路径用 `weiyunFileLibClient/LibDirPathGet`（cmd 26150）反查：
//!   返回从外层「微云」到目标目录的链，去掉根/顶层后拼成逻辑路径。
//! * 已知限制：微云搜索/分类索引有延迟，刚上传的文件可能几分钟后才出现；`type` 0 之外
//!   （8=OCR、9=标签、10=?）属于扩展搜索，未接入。

use crate::api::{vstr, CMD_LIB_DIR_PATH, CMD_LIB_PAGE_LIST, CMD_SEARCH};
use crate::files;
use crate::WeiyunDrive;
use serde_json::{json, Value};
use std::collections::HashSet;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 分类 → 文件库 `lib_id` 列表（`all` 聚合 1..5）。
pub(crate) fn lib_ids_for(category: &str) -> Result<Vec<i64>> {
    let cat = category.trim().to_ascii_lowercase();
    match cat.as_str() {
        "" | "all" => Ok(vec![1, 2, 3, 4, 5]),
        "doc" | "document" | "docs" => Ok(vec![1]),
        "image" | "img" | "photo" | "picture" => Ok(vec![2]),
        "audio" | "music" => Ok(vec![3]),
        "video" => Ok(vec![4]),
        "app" | "other" => Ok(vec![5]),
        other => Err(Error::unsupported(format!(
            "腾讯微云不支持分类「{other}」（支持 video/audio/image/doc/app/other/all）"
        ))),
    }
}

/// 把 `LibDirPathGet` 的目录链拼成逻辑路径（丢弃外层「微云」根与顶层包装）。
pub(crate) fn path_from_lib_items(items: &[Value], root_key: &str, top_key: &str) -> String {
    let mut names: Vec<String> = Vec::new();
    for it in items {
        let k = vstr(it.get("dir_key"));
        let n = vstr(it.get("dir_name"));
        if n.is_empty() || (!root_key.is_empty() && k == root_key) || (!top_key.is_empty() && k == top_key) {
            continue;
        }
        names.push(n);
    }
    if names.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", names.join("/"))
    }
}

/// 反查目录 key 对应的逻辑路径（带缓存；查不到回退 `/`）。
pub(crate) async fn dir_path_of(drive: &WeiyunDrive, dir_key: &str) -> Option<String> {
    let (root_key, top_key) = files::ensure_root(drive).await.ok()?;
    if dir_key.is_empty() || dir_key == root_key || dir_key == top_key {
        return Some("/".to_string());
    }
    if let Some(p) = drive
        .cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .path_of_id(dir_key)
    {
        return Some(p);
    }
    let data = drive
        .api
        .post_cmd(
            "weiyunFileLibClient",
            "LibDirPathGet",
            CMD_LIB_DIR_PATH,
            json!({"dir_key": dir_key}),
        )
        .await
        .ok()?;
    let items = data.get("items").and_then(Value::as_array)?;
    let path = path_from_lib_items(items, &root_key, &top_key);
    drive
        .cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put_id_path(dir_key, &path);
    Some(path)
}

/// 从搜索/分类结果里拆出 `(条目对象, 是否目录)`。
pub(crate) fn result_item(result: &Value) -> Option<(&Value, bool)> {
    if let Some(f) = result.get("file_item") {
        if f.is_object() && f.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
            return Some((f, false));
        }
    }
    if let Some(d) = result.get("dir_item") {
        if d.is_object() && d.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
            return Some((d, true));
        }
    }
    if result.get("file_id").is_some() {
        return Some((result, false));
    }
    if result.get("dir_key").is_some() {
        return Some((result, true));
    }
    None
}

/// 路径是否在给定目录下（`/` 表示全盘）。
pub(crate) fn path_in_dir(path: &str, dir: &str) -> bool {
    if dir == "/" {
        return true;
    }
    if path == dir {
        return true;
    }
    path.starts_with(&format!("{dir}/"))
}

/// 用给定父路径构造搜索结果条目。
pub(crate) fn result_entry(result: &Value, parent_path: &str) -> Option<RemoteEntry> {
    let (item, is_dir) = result_item(result)?;
    if is_dir {
        let e = files::dir_entry(item, parent_path);
        if e.name.is_empty() && e.id.is_empty() {
            None
        } else {
            Some(e)
        }
    } else {
        let e = files::file_entry(item, parent_path);
        if e.name.is_empty() && e.id.is_empty() {
            None
        } else {
            Some(e)
        }
    }
}

/// 构造条目（异步：先反查父目录路径）。
async fn build_entry(drive: &WeiyunDrive, result: &Value) -> Option<RemoteEntry> {
    let (item, is_dir) = result_item(result)?;
    let pkey = vstr(item.get("pdir_key"));
    let parent_path = dir_path_of(drive, &pkey).await.unwrap_or_else(|| "/".to_string());
    let e = if is_dir {
        files::dir_entry(item, &parent_path)
    } else {
        files::file_entry(item, &parent_path)
    };
    if e.name.is_empty() && e.id.is_empty() {
        None
    } else {
        Some(e)
    }
}

/// 全盘搜索（按 `dir` 本地过滤）。
pub(crate) async fn search(
    drive: &WeiyunDrive,
    keyword: &str,
    dir: &str,
) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Err(Error::other("搜索关键词不能为空"));
    }
    let dir_norm = files::normalize_path(dir)?;
    let mut out: Vec<RemoteEntry> = Vec::new();
    let mut local_context = String::new();
    let mut seen: HashSet<String> = HashSet::new();
    for _ in 0..10 {
        let data = drive
            .api
            .post_cmd(
                "weiyunFileSearch",
                "FileSearchbyKeyWord",
                CMD_SEARCH,
                json!({
                    "type": 0,
                    "key_word": kw,
                    "local_context": local_context,
                    "location": 0,
                }),
            )
            .await?;
        let list = data
            .get("search_result_list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let n = list.len();
        for r in &list {
            if let Some(e) = build_entry(drive, r).await {
                let key = format!("{}|{}", if e.is_dir { "d" } else { "f" }, e.id);
                if seen.insert(key) && path_in_dir(&e.path, &dir_norm) {
                    out.push(e);
                }
            }
        }
        let finish = data
            .get("finish_flag")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let next = vstr(data.get("server_context"));
        if finish || n == 0 || next.is_empty() || next == local_context {
            break;
        }
        local_context = next;
        if out.len() >= 500 {
            break;
        }
    }
    Ok(out)
}

/// 按分类列出全盘文件。
pub(crate) async fn category_list(
    drive: &WeiyunDrive,
    category: &str,
) -> Result<Vec<RemoteEntry>> {
    let libs = lib_ids_for(category)?;
    let mut out: Vec<RemoteEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for lib in libs {
        let mut local_version = String::new();
        for _ in 0..10 {
            let data = drive
                .api
                .post_cmd(
                    "weiyunFileLibClient",
                    "LibNewPageListGet",
                    CMD_LIB_PAGE_LIST,
                    json!({
                        "lib_id": lib,
                        "sort_type": 0,
                        "local_version": local_version,
                        "count": 100,
                        "group_id": 0,
                        "is_desc_order": true,
                    }),
                )
                .await?;
            let items = data
                .get("FileItem_items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let n = items.len();
            for it in &items {
                let pdir = vstr(it.get("pdir_key"));
                let parent_path = dir_path_of(drive, &pdir)
                    .await
                    .unwrap_or_else(|| "/".to_string());
                let e = files::file_entry(it, &parent_path);
                if !e.id.is_empty() && seen.insert(e.id.clone()) {
                    out.push(e);
                }
            }
            let finish = data
                .get("finish_flag")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let next = vstr(data.get("server_version"));
            if finish || n == 0 || next.is_empty() || next == local_version {
                break;
            }
            local_version = next;
            if out.len() >= 500 {
                break;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lib_id_mapping() {
        assert_eq!(lib_ids_for("all").unwrap(), vec![1, 2, 3, 4, 5]);
        assert_eq!(lib_ids_for("").unwrap(), vec![1, 2, 3, 4, 5]);
        assert_eq!(lib_ids_for("doc").unwrap(), vec![1]);
        assert_eq!(lib_ids_for("image").unwrap(), vec![2]);
        assert_eq!(lib_ids_for("audio").unwrap(), vec![3]);
        assert_eq!(lib_ids_for("video").unwrap(), vec![4]);
        assert_eq!(lib_ids_for("app").unwrap(), vec![5]);
        assert_eq!(lib_ids_for("other").unwrap(), vec![5]);
        assert_eq!(lib_ids_for("VIDEO").unwrap(), vec![4]);
        let e = lib_ids_for("unknown").unwrap_err();
        assert!(format!("{e}").contains("不支持分类"));
    }

    #[test]
    fn path_from_lib_items_drops_root_and_top() {
        // 真机样例：根(微云) → 网络硬盘收藏夹 → ... → 驱动玩法
        let items = vec![
            json!({"dir_key": "ROOT", "dir_name": "微云", "pdir_key": "TOP"}),
            json!({"dir_key": "A", "dir_name": "网络硬盘收藏夹"}),
            json!({"dir_key": "B", "dir_name": "教程"}),
            json!({"dir_key": "C", "dir_name": "驱动玩法"}),
        ];
        assert_eq!(
            path_from_lib_items(&items, "ROOT", "TOP"),
            "/网络硬盘收藏夹/教程/驱动玩法"
        );
        // 只有根
        let items = vec![json!({"dir_key": "ROOT", "dir_name": "微云"})];
        assert_eq!(path_from_lib_items(&items, "ROOT", "TOP"), "/");
        // 顶层包装也丢弃
        let items = vec![json!({"dir_key": "TOP", "dir_name": "微云"}), json!({"dir_key": "X", "dir_name": "x"})];
        assert_eq!(path_from_lib_items(&items, "ROOT", "TOP"), "/x");
        assert_eq!(path_from_lib_items(&[], "ROOT", "TOP"), "/");
    }

    #[test]
    fn path_in_dir_rules() {
        assert!(path_in_dir("/a/b", "/"));
        assert!(path_in_dir("/a/b", "/a"));
        assert!(path_in_dir("/a", "/a"));
        assert!(!path_in_dir("/ab", "/a"));
        assert!(!path_in_dir("/a/b", "/a/b/c"));
    }

    #[test]
    fn result_item_file_shape() {
        // 真机搜索回执：type=1 + file_item
        let r = json!({"type": 1, "file_item": {"file_id": "F1", "filename": "a.apk", "pdir_key": "D1"}, "dir_item": {}});
        let (item, is_dir) = result_item(&r).unwrap();
        assert!(!is_dir);
        assert_eq!(item["file_id"], "F1");
    }

    #[test]
    fn result_item_dir_shape() {
        let r = json!({"type": 2, "dir_item": {"dir_key": "D1", "dir_name": "文件夹"}, "file_item": {}});
        let (item, is_dir) = result_item(&r).unwrap();
        assert!(is_dir);
        assert_eq!(item["dir_key"], "D1");
    }

    #[test]
    fn result_item_bare_shapes() {
        let (_, d) = result_item(&json!({"file_id": "F"})).unwrap();
        assert!(!d);
        let (_, d) = result_item(&json!({"dir_key": "D"})).unwrap();
        assert!(d);
        assert!(result_item(&json!({"type": 1, "file_item": {}, "dir_item": {}})).is_none());
        assert!(result_item(&json!({})).is_none());
    }

    #[test]
    fn result_entry_builds_path_and_dir_flag() {
        let r = json!({"type": 1, "file_item": {"file_id": "F1", "filename": "a.bin", "file_size": 9, "pdir_key": "D1"}});
        let e = result_entry(&r, "/资料").unwrap();
        assert_eq!(e.path, "/资料/a.bin");
        assert_eq!(e.size, 9);
        assert!(!e.is_dir);
        let r = json!({"type": 2, "dir_item": {"dir_key": "D2", "dir_name": "子目录"}});
        let e = result_entry(&r, "/资料").unwrap();
        assert_eq!(e.path, "/资料/子目录");
        assert!(e.is_dir);
        assert!(result_entry(&json!({}), "/").is_none());
    }

    #[test]
    fn category_responses_use_lib_ids() {
        // 校验分类请求的 lib_id 与计数（纯逻辑，不发请求）
        for (cat, expected) in [
            ("doc", 1i64),
            ("image", 2),
            ("audio", 3),
            ("video", 4),
            ("other", 5),
        ] {
            let ids = lib_ids_for(cat).unwrap();
            assert_eq!(ids, vec![expected], "分类 {cat}");
        }
    }
}
