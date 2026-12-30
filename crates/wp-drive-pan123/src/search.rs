//! 123云盘搜索与分类浏览。
//!
//! * 搜索：复用 `GET file/list/new`，带 `SearchData=<关键字>&isSearchOrder=true`，
//!   `parentFileId` 为搜索范围（`0` = 全盘，真机验证：`parentFileId=0` 返回全盘结果、
//!   `parentFileId=<目录 id>` 只返回该目录内结果）；结果条目字段与普通列表相同（PascalCase），
//!   路径由 `ParentFileId` 经 `file/info` 逐级回溯（[`crate::files::dir_path_of_id`]）；
//! * 分类：`GET restful/goapi/v1/file/category/list-by-type`，
//!   `category`：视频=1、图片=2、文档=3、音频=4、其他=5（网页端 `NL` 枚举）；
//!   响应 `data.list[]`、`data.next`、`data.isFirst`；`all` 走根目录列表。

use crate::api::vstr;
use crate::files;
use crate::Pan123Drive;
use serde_json::Value;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 搜索查询串（`event=homeListFile`、`isSearchOrder=true`）。
pub(crate) fn build_search_query(parent_id: &str, next: &str, page: u32, keyword: &str) -> String {
    files::build_list_query(parent_id, next, page, keyword, false, "homeListFile", true)
}

/// 分类名 → 网页端 `category` 枚举值（`None` = 未知分类）。
pub(crate) fn category_number(category: &str) -> Option<u32> {
    match category.trim().to_ascii_lowercase().as_str() {
        "video" | "视频" => Some(1),
        "image" | "img" | "picture" | "图片" => Some(2),
        "doc" | "document" | "文档" => Some(3),
        "audio" | "music" | "音频" => Some(4),
        "other" | "others" | "其他" => Some(5),
        "all" | "全部" | "" => None,
        _ => None,
    }
}

/// 分类查询串。
pub(crate) fn build_category_query(category: u32, next: &str, page: u32) -> String {
    format!(
        "restful/goapi/v1/file/category/list-by-type?driveId=0&limit=100&next={next}&orderBy=update_time&orderDirection=desc&parentFileId=0&trashed=false&SearchData=&page={page}&pageSize=100&OnlyLookAbnormalFile=0&category={category}&fileCategory=0"
    )
}

/// 按关键字搜索；`dir` 为空/`/` 为全盘，否则限定在该目录。
pub(crate) async fn search(drive: &Pan123Drive, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    let dir_path = files::norm_path(if dir.trim().is_empty() { "/" } else { dir });
    let dir_entry = files::resolve(drive, &dir_path).await?;
    if !dir_entry.is_dir {
        return Err(Error::other(format!("123云盘：{dir_path} 不是目录")));
    }
    let mut out = Vec::new();
    let mut next = "0".to_string();
    let mut page = 1u32;
    for _ in 0..200 {
        let q = build_search_query(&dir_entry.id, &next, page, kw);
        let data = drive.api.get(&q).await?;
        let items = data
            .get("InfoList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let pid = vstr(it.get("ParentFileId").or_else(|| it.get("parentFileId")));
            let parent_path = if pid.is_empty() || pid == dir_entry.id {
                dir_entry.path.clone()
            } else {
                files::dir_path_of_id(drive, &pid).await.unwrap_or_else(|| "/".to_string())
            };
            let e = files::entry_from_item(it, &parent_path);
            if !e.name.is_empty() {
                out.push(e);
            }
        }
        let nxt = vstr(data.get("Next"));
        if empty || nxt.is_empty() || nxt == "-1" || nxt == next {
            break;
        }
        next = nxt;
        page += 1;
    }
    Ok(out)
}

/// 按分类列出全盘文件；`all`/空 → 根目录列表。
pub(crate) async fn category_list(drive: &Pan123Drive, category: &str) -> Result<Vec<RemoteEntry>> {
    let Some(num) = category_number(category) else {
        // all / 未知 → 视为「全部」：根目录列表
        return files::list(drive, "/").await;
    };
    let mut out = Vec::new();
    let mut next = "0".to_string();
    let mut page = 1u32;
    for _ in 0..200 {
        let q = build_category_query(num, &next, page);
        let data = drive.api.get(&q).await?;
        let items = data
            .get("list")
            .or_else(|| data.get("InfoList"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let pid = vstr(it.get("ParentFileId").or_else(|| it.get("parentFileId")));
            let parent_path = if pid.is_empty() || pid == "0" {
                "/".to_string()
            } else {
                files::dir_path_of_id(drive, &pid).await.unwrap_or_else(|| "/".to_string())
            };
            let e = files::entry_from_item(it, &parent_path);
            if !e.name.is_empty() {
                out.push(e);
            }
        }
        let nxt = vstr(data.get("next").or_else(|| data.get("Next")));
        if empty || nxt.is_empty() || nxt == "-1" || nxt == next {
            break;
        }
        next = nxt;
        page += 1;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_mapping() {
        assert_eq!(category_number("video"), Some(1));
        assert_eq!(category_number("image"), Some(2));
        assert_eq!(category_number("doc"), Some(3));
        assert_eq!(category_number("document"), Some(4 - 1));
        assert_eq!(category_number("audio"), Some(4));
        assert_eq!(category_number("other"), Some(5));
        assert_eq!(category_number("all"), None);
        assert_eq!(category_number(""), None);
        assert_eq!(category_number("unknown"), None);
        assert_eq!(category_number("视频"), Some(1));
        assert_eq!(category_number("图片"), Some(2));
    }

    #[test]
    fn search_query_has_keyword_and_scope() {
        let q = build_search_query("42", "0", 1, "报告");
        assert!(q.starts_with("file/list/new?"));
        assert!(q.contains("parentFileId=42"));
        assert!(q.contains("SearchData=%E6%8A%A5%E5%91%8A"));
        assert!(q.contains("isSearchOrder=true"));
        assert!(q.contains("trashed=false"));
        assert!(q.contains("event=homeListFile"));
        let q2 = build_search_query("0", "n1", 2, "abc");
        assert!(q2.contains("next=n1"));
        assert!(q2.contains("Page=2"));
    }

    #[test]
    fn category_query_shape() {
        let q = build_category_query(2, "0", 1);
        assert!(q.starts_with("restful/goapi/v1/file/category/list-by-type?"));
        assert!(q.contains("category=2"));
        assert!(q.contains("page=1"));
        assert!(q.contains("pageSize=100"));
        assert!(q.contains("parentFileId=0"));
        assert!(q.contains("limit=100"));
        assert!(!q.contains("operateType"));
    }
}
