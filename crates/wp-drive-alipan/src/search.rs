//! 阿里云盘搜索与分类浏览。
//!
//! 路由与查询语法来自 drive 6.8.12 bundle：
//!
//! * 搜索 `POST /adrive/v3/file/search`：
//!   `{drive_id, query: 'name match "<关键字>"', order_by:"type ASC,updated_at DESC",
//!     limit, marker, image_thumbnail_process, image_url_process, video_thumbnail_process}`；
//!   查询语法支持 `and` / `or` / `category = "..."` / `parent_file_id = "..."` /
//!   `type = "folder"` / `file_extension in [...]`（见 bundle `getPDSSearchQuery` /
//!   `searchQuery`）；分页 `next_marker`。搜索索引异步建立，刚上传的文件可能稍后才能搜到；
//! * 分类浏览：网页端用同一搜索接口：
//!   - 目录内分类：`parent_file_id = "<dir>" and (type = "folder" or category = "<cat>")`；
//!   - 全盘分类：`category = "<cat>"`（bundle 搜索过滤器：`category = "video"` 等）；
//!   分类取值：`video` / `audio` / `image` / `doc` / `app` / `zip` / `others`。
//!   本适配器 `category` 参数：`video/audio/image/doc/app/other`（`other`→`others`），
//!   `all` 用 `type = "file"` 列全盘文件。
//!
//! 路径还原：搜索结果只带 `parent_file_id`。优先用适配器路径缓存；缓存没有时从根 BFS
//! 建立目录索引（限量 300 个目录）；仍未知则路径留空（不伪造）。

use crate::api::{vstr, API_BASE};
use crate::files::{self, build_dir_index, entry_from_item, pick_thumbnail};
use crate::AlipanDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use wp_core::model::RemoteEntry;
use wp_core::util::norm_path;
use wp_core::{Error, Result};

const SEARCH_PAGE: u64 = 100;
const MAX_PAGES: usize = 20;

/// 转义查询字符串里的双引号与反斜杠。
pub(crate) fn escape_query(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 构造关键词搜索查询。
pub(crate) fn build_keyword_query(keyword: &str, parent_id: Option<&str>) -> String {
    let base = format!("name match \"{}\"", escape_query(keyword.trim()));
    match parent_id {
        Some(pid) if !pid.is_empty() => format!("{base} and parent_file_id = \"{pid}\""),
        _ => base,
    }
}

/// 分类名归一化（适配器对外 `other` → 阿里 `others`；未知返回 None）。
pub(crate) fn normalize_category(category: &str) -> Option<&'static str> {
    match category.trim().to_ascii_lowercase().as_str() {
        "video" => Some("video"),
        "audio" => Some("audio"),
        "image" | "img" | "photo" => Some("image"),
        "doc" | "document" => Some("doc"),
        "app" => Some("app"),
        "zip" => Some("zip"),
        "other" | "others" => Some("others"),
        _ => None,
    }
}

/// 构造分类浏览查询（`all` → 列全盘文件）。
pub(crate) fn build_category_query(category: &str) -> Option<String> {
    if category.trim().eq_ignore_ascii_case("all") {
        return Some("type = \"file\"".to_string());
    }
    normalize_category(category).map(|c| format!("category = \"{c}\""))
}

/// 用父目录路径构造条目；`parent` 为 `None` 时路径留空（不伪造）。
fn entry_with_parent(item: &Value, parent: Option<&str>) -> RemoteEntry {
    match parent {
        Some(p) => entry_from_item(item, p),
        None => {
            let mut e = entry_from_item(item, "/");
            e.path = String::new();
            e
        }
    }
}

fn parent_of_row(row: &Value, index: &HashMap<String, String>, drive: &AlipanDrive) -> Option<String> {
    let pid = vstr(row.get("parent_file_id")).or_else_nonempty(|| vstr(row.get("parentFileId")));
    if pid.is_empty() || pid == "root" || pid == "/" {
        return Some("/".to_string());
    }
    if let Some(p) = drive.cache_path_of_id(&pid) {
        return Some(p);
    }
    index.get(&pid).cloned()
}

/// 分页拉取一次搜索/分类查询的全部结果。
async fn run_search(
    drive: &AlipanDrive,
    query: &str,
    drive_id: &str,
) -> Result<Vec<RemoteEntry>> {
    let mut out: Vec<RemoteEntry> = Vec::new();
    let mut marker: Option<String> = None;
    let mut index: Option<HashMap<String, String>> = None;
    for page in 0..MAX_PAGES {
        let mut body = json!({
            "drive_id": drive_id,
            "query": query,
            "order_by": "type ASC,updated_at DESC",
            "limit": SEARCH_PAGE,
            "image_thumbnail_process": "image/resize,w_160/format,jpeg",
            "video_thumbnail_process": "video/snapshot,t_1000,f_jpg,ar_auto,w_320",
        });
        if let Some(m) = &marker {
            body["marker"] = json!(m);
        }
        let data = drive
            .api
            .post(&format!("{API_BASE}/adrive/v3/file/search"), &body)
            .await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if items.is_empty() {
            break;
        }
        // 需要路径时才建目录索引（避免每次搜索都 BFS 全盘）。
        let need_index = items.iter().any(|it| {
            let pid = vstr(it.get("parent_file_id"));
            !(pid.is_empty() || pid == "root" || pid == "/")
                && drive.cache_path_of_id(&pid).is_none()
        });
        if need_index && index.is_none() {
            index = Some(build_dir_index(drive, 300).await);
        }
        for it in &items {
            let parent = parent_of_row(
                it,
                index.as_ref().unwrap_or(&HashMap::new()),
                drive,
            );
            let mut e = entry_with_parent(it, parent.as_deref());
            // 搜索项字段以 `file_id/name/...` 为准，统一覆盖一遍（兼容旧字段）。
            e.id = vstr(it.get("file_id")).or_else_nonempty(|| vstr(it.get("fileId")));
            e.name = vstr(it.get("name"));
            e.size = it.get("size").and_then(Value::as_u64).unwrap_or(0);
            e.thumbnail = pick_thumbnail(it);
            out.push(e);
        }
        let next = vstr(data.get("next_marker"));
        if next.is_empty() {
            break;
        }
        marker = Some(next);
        if page + 1 == MAX_PAGES {
            break;
        }
    }
    Ok(out)
}

trait OrElseNonEmpty {
    fn or_else_nonempty<F: FnOnce() -> String>(self, f: F) -> String;
}
impl OrElseNonEmpty for String {
    fn or_else_nonempty<F: FnOnce() -> String>(self, f: F) -> String {
        if self.trim().is_empty() {
            f()
        } else {
            self
        }
    }
}

/// 关键词搜索（全盘；`dir` 非根时用 `parent_file_id = "<dir>"` 限定该目录直接子项）。
pub(crate) async fn search(
    drive: &AlipanDrive,
    keyword: &str,
    dir: &str,
) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    drive.ensure_identity().await?;
    let drive_id = drive.api.snapshot().drive_id;
    if drive_id.trim().is_empty() {
        return Err(Error::other("阿里云盘未取到 drive_id，请重新登录"));
    }
    let d = norm_path(dir);
    let parent_id = if d == "/" {
        None
    } else {
        let e = files::resolve(drive, &d).await?;
        if !e.is_dir {
            return Err(Error::other(format!("阿里云盘：{d} 不是目录")));
        }
        Some(e.id)
    };
    let query = build_keyword_query(kw, parent_id.as_deref());
    run_search(drive, &query, &drive_id).await
}

/// 分类浏览（全盘）。
pub(crate) async fn category_list(drive: &AlipanDrive, category: &str) -> Result<Vec<RemoteEntry>> {
    let Some(query) = build_category_query(category) else {
        return Err(Error::unsupported(format!(
            "阿里云盘不支持分类：{category}（可用 video/audio/image/doc/app/zip/other/all）"
        )));
    };
    drive.ensure_identity().await?;
    let drive_id = drive.api.snapshot().drive_id;
    if drive_id.trim().is_empty() {
        return Err(Error::other("阿里云盘未取到 drive_id，请重新登录"));
    }
    run_search(drive, &query, &drive_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn escape_query_handles_quotes() {
        assert_eq!(escape_query("a\"b"), "a\\\"b");
        assert_eq!(escape_query("a\\b"), "a\\\\b");
        assert_eq!(escape_query("普通"), "普通");
    }

    #[test]
    fn build_keyword_query_shapes() {
        assert_eq!(build_keyword_query("报告", None), "name match \"报告\"");
        assert_eq!(
            build_keyword_query("a\"b", Some("root")),
            "name match \"a\\\"b\" and parent_file_id = \"root\""
        );
        assert_eq!(
            build_keyword_query("x", Some("")),
            "name match \"x\""
        );
        // 空白关键字被 trim
        assert_eq!(build_keyword_query("  x  ", None), "name match \"x\"");
    }

    #[test]
    fn category_normalization() {
        assert_eq!(normalize_category("video"), Some("video"));
        assert_eq!(normalize_category("other"), Some("others"));
        assert_eq!(normalize_category("others"), Some("others"));
        assert_eq!(normalize_category("document"), Some("doc"));
        assert_eq!(normalize_category("img"), Some("image"));
        assert_eq!(normalize_category("nope"), None);
        assert_eq!(build_category_query("video").as_deref(), Some("category = \"video\""));
        assert_eq!(build_category_query("other").as_deref(), Some("category = \"others\""));
        assert_eq!(build_category_query("all").as_deref(), Some("type = \"file\""));
        assert!(build_category_query("unknown").is_none());
        assert_eq!(build_category_query("IMAGE").as_deref(), Some("category = \"image\""));
    }

    #[test]
    fn entry_with_parent_does_not_fake_path() {
        let item = json!({"file_id":"F1","name":"a.txt","type":"file","size":5});
        let e = entry_with_parent(&item, Some("/docs"));
        assert_eq!(e.path, "/docs/a.txt");
        let e = entry_with_parent(&item, None);
        assert_eq!(e.path, "");
        assert_eq!(e.name, "a.txt");
    }

    #[test]
    fn parent_of_row_resolves_root_and_unknown() {
        let drive = {
            let dir = std::env::temp_dir().join(format!(
                "wp-alipan-search-{}-{}",
                std::process::id(),
                wp_core::util::random_hex(4)
            ));
            let api_http = wp_net::client::build_client(wp_net::client::ClientOptions {
                user_agent: crate::api::WEB_UA.to_string(),
                timeout_secs: 10,
                connect_timeout_secs: 5,
                follow_redirects: false,
                no_proxy: true,
                http2: false,
            })
            .unwrap();
            crate::AlipanDrive {
                id: "alipan".into(),
                name: "阿里云盘".into(),
                api: crate::api::Api::new(dir.clone(), api_http),
                http: reqwest::Client::new(),
                cache: std::sync::Mutex::new(crate::files::PathCache::new(std::time::Duration::from_secs(20))),
            }
        };
        let idx: HashMap<String, String> = HashMap::new();
        assert_eq!(parent_of_row(&json!({"parent_file_id":"root"}), &idx, &drive).as_deref(), Some("/"));
        assert_eq!(parent_of_row(&json!({"parent_file_id":""}), &idx, &drive).as_deref(), Some("/"));
        assert_eq!(parent_of_row(&json!({"parent_file_id":"UNKNOWN"}), &idx, &drive), None);
        let mut idx2 = HashMap::new();
        idx2.insert("D1".to_string(), "/dir1".to_string());
        assert_eq!(parent_of_row(&json!({"parent_file_id":"D1"}), &idx2, &drive).as_deref(), Some("/dir1"));
    }
}
