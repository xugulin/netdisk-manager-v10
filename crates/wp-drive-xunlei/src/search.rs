//! 迅雷云盘全局搜索与分类浏览（走网页搜索服务）。
//!
//! 搜索接口：`GET https://api-shoulei-ssl.xunlei.com/xlppc.searcher.api/drive_file_search`
//! 返回字段与文件接口不同：`Files[].FileID/Name/Type/Size/Category/ParentID/...`。
//! `Type=1` 表示目录，`Type=0` 表示文件；`keyword=""` + `category=...` 可以按分类翻全盘。
//! 支持的分类值：VIDEO / IMAGE / AUDIO / TEXT / INSTALLER / ARCHIVE / UNKNOWN。

use crate::api::{field_str, value_i64};
use crate::XunleiDrive;
use serde_json::Value;
use wp_core::model::RemoteEntry;
use wp_core::Result;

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
    Some(RemoteEntry {
        id: field_str(raw, &["FileID", "file_id", "id"]).unwrap_or_default(),
        path: format!("/{name}"),
        name,
        is_dir,
        size,
        modified: parse_time(raw.get("UpdateAt").or_else(|| raw.get("updated_at"))),
        created: parse_time(raw.get("CreateAt").or_else(|| raw.get("created_at"))),
        thumbnail: None,
        raw: Some(raw.clone()),
    })
}

/// 全局关键字搜索（自动翻页，最多 20 页）。
pub async fn search(drive: &XunleiDrive, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
    let keyword = keyword.trim();
    if keyword.is_empty() {
        return Ok(Vec::new());
    }
    // 迅雷搜索服务是全局的；如果用户给了子目录，只能先搜索再按路径无法确定，
    // 因此这里对子目录仍返回全局结果（path 为 `/<文件名>`）。CLI/GUI 以名称展示。
    let _ = dir;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut page_token = String::new();
    for _ in 0..20 {
        let v = drive
            .api
            .search(keyword, None, 100, &page_token)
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
                if seen.insert(e.id.clone()) {
                    out.push(e);
                }
            }
        }
        page_token = field_str(&v, &["NextPageToken", "next_page_token"]).unwrap_or_default();
        if page_token.is_empty() {
            break;
        }
    }
    Ok(out)
}

/// 分类全盘浏览。`category` 沿用百度分类名（video/audio/image/doc/app/other/all）。
pub async fn category_list(drive: &XunleiDrive, category: &str) -> Result<Vec<RemoteEntry>> {
    let key = category.trim().to_ascii_lowercase();
    let cat = match key.as_str() {
        "video" => Some("VIDEO"),
        "image" | "picture" | "photo" => Some("IMAGE"),
        "audio" | "music" => Some("AUDIO"),
        "doc" | "document" => Some("TEXT"),
        "app" | "apk" | "exe" => Some("INSTALLER"),
        "archive" | "zip" => Some("ARCHIVE"),
        "other" => Some("UNKNOWN"),
        "all" | "" => None,
        // 直接传服务端分类值也接受。
        "installer" => Some("INSTALLER"),
        "unknown" => Some("UNKNOWN"),
        "text" => Some("TEXT"),
        _ => Some("UNKNOWN"),
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut page_token = String::new();
    for _ in 0..50 {
        let v = drive
            .api
            .search("", cat, 100, &page_token)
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
                if seen.insert(e.id.clone()) {
                    out.push(e);
                }
            }
        }
        page_token = field_str(&v, &["NextPageToken", "next_page_token"]).unwrap_or_default();
        if page_token.is_empty() {
            break;
        }
        if out.len() >= 5000 {
            break;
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
        let raw = json!({
            "FileID":"f1", "Name":"a.mp4", "Type":0, "Size":123, "IsTrashed":0,
            "Category":"VIDEO", "CreateAt":"2026-12-20T04:00:00.000+08:00"
        });
        let e = map_search_item(&raw).unwrap();
        assert_eq!(e.id, "f1");
        assert_eq!(e.name, "a.mp4");
        assert!(!e.is_dir);
        assert_eq!(e.size, 123);
    }

    #[test]
    fn skips_trashed_search_result() {
        let raw = json!({"FileID":"f1","Name":"x","Type":0,"IsTrashed":1});
        assert!(map_search_item(&raw).is_none());
    }
}
