//! 迅雷云盘全局搜索与分类浏览（走网页搜索服务）。
//!
//! 搜索接口：`GET https://api-shoulei-ssl.xunlei.com/xlppc.searcher.api/drive_file_search`
//! 返回字段与文件接口不同：`Files[].FileID/Name/Type/Size/Category/ParentID/...`。
//! `Type=1` 表示目录，`Type=0` 表示文件；`keyword=""` + `category=...` 可以按分类翻全盘。
//! 支持的分类值：VIDEO / IMAGE / AUDIO / TEXT / INSTALLER / ARCHIVE / UNKNOWN。
//!
//! 搜索服务只做全局检索，不支持指定目录范围；结果里的 `ParentID` 非空时
//! 无法还原绝对路径，此时 `RemoteEntry.path` 留空而不是伪造 `/<文件名>`。

use crate::api::{advance_page_token, field_str, md5_hex, value_i64};
use crate::XunleiDrive;
use serde_json::Value;
use std::collections::HashSet;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

const CATEGORY_MAX_PAGES: usize = 50;
const CATEGORY_MAX_ITEMS: usize = 5000;
const SEARCH_MAX_PAGES: usize = 20;
/// 服务端确认支持的全部分类（`keyword=""` 时逐分类翻全盘）。
const SERVER_CATEGORIES: [&str; 7] = [
    "VIDEO",
    "IMAGE",
    "AUDIO",
    "TEXT",
    "INSTALLER",
    "ARCHIVE",
    "UNKNOWN",
];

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

fn map_search_item(raw: &Value) -> Option<RemoteEntry> {
    if value_i64(raw.get("IsTrashed").unwrap_or(&Value::Null)).unwrap_or(0) != 0 {
        return None;
    }
    let name = field_str(raw, &["Name", "name"])?;
    if name.trim().is_empty() {
        return None;
    }
    let is_dir = value_i64(raw.get("Type").unwrap_or(&Value::Null)) == Some(1);
    let size = if is_dir {
        0
    } else {
        value_i64(raw.get("Size").unwrap_or(&Value::Null))
            .unwrap_or(0)
            .max(0) as u64
    };
    let path = search_entry_path(raw, &name);
    Some(RemoteEntry {
        id: field_str(raw, &["FileID", "file_id", "id"]).unwrap_or_default(),
        path,
        name,
        is_dir,
        size,
        modified: parse_time(raw.get("UpdateAt").or_else(|| raw.get("updated_at"))),
        created: parse_time(raw.get("CreateAt").or_else(|| raw.get("created_at"))),
        thumbnail: None,
        raw: Some(raw.clone()),
    })
}

/// 只有根级结果（`ParentID` 为空/0/-1 或缺失）才能确定 `/<name>`；
/// 嵌套结果无法从搜索结果还原父路径，留空交给 UI 显示“未知目录”。
fn search_entry_path(raw: &Value, name: &str) -> String {
    let parent = ["ParentID", "parent_id", "parentId", "parentID"]
        .iter()
        .find_map(|key| raw.get(*key));
    let is_root = parent.map(parent_is_root).unwrap_or(true);
    if is_root {
        format!("/{name}")
    } else {
        String::new()
    }
}

fn parent_is_root(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => matches!(s.trim(), "" | "0" | "-1"),
        Value::Number(n) => matches!(n.as_i64(), Some(0) | Some(-1)),
        Value::Array(a) => a.is_empty() || a.iter().all(parent_is_root),
        // 存在但结构异常（对象/布尔等）时按嵌套处理，宁可 path 留空也不伪造根路径。
        _ => false,
    }
}

/// 去重 key：有 id 用 id；id 为空时用原始响应指纹，避免不同结果因空 id 被合并。
fn dedupe_key(e: &RemoteEntry) -> String {
    let id = e.id.trim();
    if !id.is_empty() {
        return format!("id:{id}");
    }
    if let Some(raw) = e.raw.as_ref() {
        return format!("raw:{}", md5_hex(&raw.to_string()));
    }
    format!(
        "fallback:{}|{}|{}|{}",
        e.name,
        e.path,
        e.size,
        e.modified.unwrap_or_default()
    )
}

/// 迅雷搜索只支持全盘范围；显式拒绝子目录，避免静默忽略 `dir`。
fn check_search_dir(dir: &str) -> Result<()> {
    let d = dir.trim();
    if d.is_empty() || d == "/" {
        return Ok(());
    }
    Err(Error::unsupported(format!(
        "迅雷搜索只支持全盘检索，不支持指定目录 {d:?}；请使用根目录 / 或不传目录"
    )))
}

/// 分类参数 → 服务端分类值；`all` 走聚合/回退，未知分类明确报错而不是冒充 UNKNOWN。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CategoryFilter {
    All,
    One(&'static str),
}

fn parse_category(category: &str) -> Result<CategoryFilter> {
    let key = category.trim().to_ascii_lowercase();
    let one = match key.as_str() {
        "all" | "" => return Ok(CategoryFilter::All),
        "video" => "VIDEO",
        "image" | "picture" | "photo" => "IMAGE",
        "audio" | "music" => "AUDIO",
        "doc" | "document" | "text" => "TEXT",
        "app" | "apk" | "exe" | "installer" => "INSTALLER",
        "archive" | "zip" => "ARCHIVE",
        "other" | "unknown" => "UNKNOWN",
        other => {
            return Err(Error::unsupported(format!(
                "不支持的迅雷分类：{other}（支持 video/image/audio/doc/app/archive/other/all）"
            )))
        }
    };
    Ok(CategoryFilter::One(one))
}

async fn collect_search_pages(
    drive: &XunleiDrive,
    keyword: &str,
    category: Option<&str>,
    max_pages: usize,
    max_items: usize,
    out: &mut Vec<RemoteEntry>,
    seen: &mut HashSet<String>,
) -> Result<()> {
    let mut page_token = String::new();
    let mut seen_tokens = HashSet::new();
    for _ in 0..max_pages {
        let v = drive
            .api
            .search(keyword, category, 100, &page_token)
            .await?;
        let files = v
            .get("Files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if files.is_empty() {
            break;
        }
        for item in files {
            if let Some(e) = map_search_item(&item) {
                if seen.insert(dedupe_key(&e)) {
                    out.push(e);
                }
            }
        }
        if out.len() >= max_items {
            break;
        }
        let next = field_str(&v, &["NextPageToken", "next_page_token"]).unwrap_or_default();
        match advance_page_token(&page_token, next, &mut seen_tokens) {
            Some(t) => page_token = t,
            None => break,
        }
    }
    Ok(())
}

/// 全局关键字搜索（自动翻页，最多 20 页）。
pub async fn search(drive: &XunleiDrive, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
    check_search_dir(dir)?;
    let keyword = keyword.trim();
    if keyword.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    collect_search_pages(
        drive,
        keyword,
        None,
        SEARCH_MAX_PAGES,
        usize::MAX,
        &mut out,
        &mut seen,
    )
    .await?;
    Ok(out)
}

/// 分类全盘浏览。`category` 沿用百度分类名（video/audio/image/doc/app/other/all）。
pub async fn category_list(drive: &XunleiDrive, category: &str) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    match parse_category(category)? {
        CategoryFilter::One(cat) => {
            collect_search_pages(
                drive,
                "",
                Some(cat),
                CATEGORY_MAX_PAGES,
                CATEGORY_MAX_ITEMS,
                &mut out,
                &mut seen,
            )
            .await?;
        }
        CategoryFilter::All => {
            // 先尝试不带 category 的真实“全部”查询；服务端不支持或返回空时，
            // 回退为逐分类抓取并合并去重，避免把 all 静默当成空结果。
            let mut direct = Vec::new();
            let mut direct_seen = HashSet::new();
            if collect_search_pages(
                drive,
                "",
                None,
                CATEGORY_MAX_PAGES,
                CATEGORY_MAX_ITEMS,
                &mut direct,
                &mut direct_seen,
            )
            .await
            .is_ok()
                && !direct.is_empty()
            {
                return Ok(direct);
            }
            for cat in SERVER_CATEGORIES {
                collect_search_pages(
                    drive,
                    "",
                    Some(cat),
                    CATEGORY_MAX_PAGES,
                    CATEGORY_MAX_ITEMS,
                    &mut out,
                    &mut seen,
                )
                .await?;
                if out.len() >= CATEGORY_MAX_ITEMS {
                    break;
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_search_result_fields() {
        // 根级文件（无 ParentID）给 /<name>。
        let raw = json!({
            "FileID":"f1", "Name":"a.mp4", "Type":0, "Size":123, "IsTrashed":0,
            "Category":"VIDEO", "CreateAt":"2026-12-20T04:00:00.000+08:00"
        });
        let e = map_search_item(&raw).unwrap();
        assert_eq!(e.id, "f1");
        assert_eq!(e.name, "a.mp4");
        assert_eq!(e.path, "/a.mp4");
        assert!(!e.is_dir);
        assert_eq!(e.size, 123);
    }

    #[test]
    fn skips_trashed_search_result() {
        let raw = json!({"FileID":"f1","Name":"x","Type":0,"IsTrashed":1});
        assert!(map_search_item(&raw).is_none());
    }

    #[test]
    fn nested_search_result_path_is_not_fabricated() {
        let nested = json!({"FileID":"f1","Name":"deep.mp4","Type":0,"ParentID":"parent-123"});
        assert_eq!(map_search_item(&nested).unwrap().path, "");
        for root_parent in ["", "0", "-1"] {
            let raw = json!({"FileID":"f1","Name":"root.mp4","Type":0,"ParentID":root_parent});
            assert_eq!(map_search_item(&raw).unwrap().path, "/root.mp4", "{root_parent:?}");
        }
        let missing = json!({"FileID":"f1","Name":"root.mp4","Type":0});
        assert_eq!(map_search_item(&missing).unwrap().path, "/root.mp4");
        // 结构异常的 ParentID 宁可留空也不伪造根路径。
        let arr_nested = json!({"FileID":"f1","Name":"x.mp4","Type":0,"ParentID":["parent-1"]});
        assert_eq!(map_search_item(&arr_nested).unwrap().path, "");
        let arr_root = json!({"FileID":"f1","Name":"x.mp4","Type":0,"ParentID":[]});
        assert_eq!(map_search_item(&arr_root).unwrap().path, "/x.mp4");
        let odd = json!({"FileID":"f1","Name":"x.mp4","Type":0,"ParentID":{"a":1}});
        assert_eq!(map_search_item(&odd).unwrap().path, "");
    }

    #[test]
    fn search_dir_scope_is_explicit() {
        assert!(check_search_dir("").is_ok());
        assert!(check_search_dir("/").is_ok());
        assert!(check_search_dir(" / ").is_ok());
        for dir in ["/电影", "movie", "/a/b"] {
            let err = check_search_dir(dir).unwrap_err();
            assert_eq!(err.kind(), wp_core::ErrorKind::Unsupported, "{dir}: {err}");
        }
    }

    #[test]
    fn parses_categories_and_rejects_unknown() {
        assert_eq!(parse_category("all").unwrap(), CategoryFilter::All);
        assert_eq!(parse_category("").unwrap(), CategoryFilter::All);
        assert_eq!(parse_category("video").unwrap(), CategoryFilter::One("VIDEO"));
        assert_eq!(parse_category("TEXT").unwrap(), CategoryFilter::One("TEXT"));
        assert_eq!(
            parse_category("other").unwrap(),
            CategoryFilter::One("UNKNOWN")
        );
        assert_eq!(
            parse_category("unknown").unwrap(),
            CategoryFilter::One("UNKNOWN")
        );
        // 未知分类不能静默落到 UNKNOWN。
        let err = parse_category("bogus").unwrap_err();
        assert_eq!(err.kind(), wp_core::ErrorKind::Unsupported, "{err}");
    }

    #[test]
    fn dedupe_key_uses_id_or_raw_fingerprint() {
        let with_id = RemoteEntry::file("a", "/a", 1).with_id("id-1");
        assert_eq!(dedupe_key(&with_id), "id:id-1");

        let mut a = RemoteEntry::file("a", "", 1);
        a.raw = Some(json!({"Name": "a", "Size": 1, "FileID": ""}));
        let mut b = RemoteEntry::file("b", "", 1);
        b.raw = Some(json!({"Name": "b", "Size": 1, "FileID": ""}));
        let mut a2 = a.clone();
        a2.raw = Some(json!({"Name": "a", "Size": 1, "FileID": ""}));
        assert_ne!(dedupe_key(&a), dedupe_key(&b));
        assert_eq!(dedupe_key(&a), dedupe_key(&a2));

        // 没有 raw 时用字段指纹兜底。
        let x = RemoteEntry::file("x", "", 10);
        let y = RemoteEntry::file("x", "", 11);
        assert_ne!(dedupe_key(&x), dedupe_key(&y));
    }
}
