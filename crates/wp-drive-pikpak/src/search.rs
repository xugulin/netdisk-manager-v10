//! PikPak 搜索与分类浏览。
//!
//! * 关键词搜索：网页端是**本地索引**搜索，没有独立搜索接口；适配器改用服务端列表过滤器
//!   `filters={"name":{"contains":"<关键字>","trashed":{"eq":false},"phase":{"eq":"PHASE_TYPE_COMPLETE"}}`
//!   + `parent_id=*`（全盘），真机验证可用（大小写不敏感、索引即时）。
//!   结果按 `parent_id` 回填路径（BFS 建目录索引）；`dir` 非根时只保留该目录子树内的条目。
//! * 分类浏览：网页端同样是本地索引；`GET /drive/v1/files?parent_id=*` 支持
//!   `filters={"mime_type":{"prefix":"video"}}`（真机验证），故 video/audio/image 用服务端前缀过滤，
//!   doc/app/other 用全盘列表 + 客户端按 MIME 归类（对齐网页「视频/图片/文档/音乐/其他」语义）。
//!
//! 明确限制：搜索结果只覆盖 `name.contains` 能匹配到的文件；PikPak 的 full-text/内容搜索未接入。

use crate::api::vstr;
use crate::files;
use crate::PikPakDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use wp_core::model::RemoteEntry;
use wp_core::util::norm_path;
use wp_core::Result;

/// 搜索最多翻页数（每页 100）。
const SEARCH_MAX_PAGES: usize = 20;
/// 分类全盘列表最多翻页数。
const CATEGORY_MAX_PAGES: usize = 50;
/// 路径回填时最多遍历的目录数。
const INDEX_MAX_DIRS: usize = 400;

/// 分类 → 服务端 MIME 前缀（仅 video/audio/image 可用；其余客户端归类）。
pub(crate) fn category_mime_prefix(category: &str) -> Option<&'static str> {
    match category.trim().to_ascii_lowercase().as_str() {
        "video" => Some("video"),
        "audio" | "music" => Some("audio"),
        "image" | "picture" => Some("image"),
        _ => None,
    }
}

/// 文档类 MIME 判定（text/* 与常见办公/PDF/电子书）。
pub(crate) fn is_doc_mime(mime: &str) -> bool {
    let m = mime.to_ascii_lowercase();
    m.starts_with("text/")
        || [
            "pdf",
            "msword",
            "wordprocessingml",
            "excel",
            "spreadsheetml",
            "powerpoint",
            "presentationml",
            "rtf",
            "epub",
            "opendocument",
        ]
        .iter()
        .any(|k| m.contains(k))
}

/// 应用类 MIME 判定（安装包 / 可执行文件）。
pub(crate) fn is_app_mime(mime: &str) -> bool {
    let m = mime.to_ascii_lowercase();
    [
        "android.package-archive",
        "x-msdownload",
        "x-msdos-program",
        "x-executable",
        "x-dosexec",
        "vnd.appimage",
        "x-deb",
        "x-rpm",
        "x-apple.diskimage",
        "x-iso9660-image",
    ]
    .iter()
    .any(|k| m.contains(k))
}

/// 分类归类（`video`/`audio`/`image`/`doc`/`app`/`other`/`all`）。
pub(crate) fn category_matches(category: &str, mime: &str) -> bool {
    let m = mime.to_ascii_lowercase();
    match category.trim().to_ascii_lowercase().as_str() {
        "" | "all" => true,
        "video" => m.starts_with("video/"),
        "audio" | "music" => m.starts_with("audio/"),
        "image" | "picture" => m.starts_with("image/"),
        "doc" | "document" | "docs" => is_doc_mime(&m),
        "app" | "application" | "apps" => is_app_mime(&m),
        "other" | "others" => {
            !(m.starts_with("video/")
                || m.starts_with("audio/")
                || m.starts_with("image/")
                || is_doc_mime(&m)
                || is_app_mime(&m))
        }
        _ => true,
    }
}

/// 搜索用 filters（名称包含 + 未删除 + 已完成）。
pub(crate) fn search_filters(keyword: &str) -> Value {
    json!({
        "trashed": {"eq": false},
        "phase": {"eq": "PHASE_TYPE_COMPLETE"},
        "name": {"contains": keyword},
    })
}

/// 把全盘列表里的条目按 `parent_id` 回填路径。
///
/// * `scope`：`Some(dir)` 时只保留该目录子树内的条目（`None` = 全盘）；
/// * `only_files`：分类浏览时只要文件（去掉文件夹）；
/// * `category`：非空时按 MIME 归类。
async fn map_global_entries(
    drive: &PikPakDrive,
    items: &[Value],
    scope: Option<&str>,
    only_files: bool,
    category: Option<&str>,
) -> Vec<RemoteEntry> {
    let scope = scope.map(norm_path);
    // 仅当有条目的父目录路径未知时才建索引（避免无谓遍历）。
    let need_index = items.iter().any(|it| {
        let pid = vstr(it.get("parent_id"));
        !pid.is_empty() && drive.cache_path_of_id(&pid).is_none()
    });
    let index: HashMap<String, String> = if need_index {
        files::build_dir_index(drive, INDEX_MAX_DIRS, 4000).await
    } else {
        HashMap::new()
    };
    let mut out: Vec<RemoteEntry> = Vec::new();
    for it in items {
        if only_files && files::is_folder(it) {
            continue;
        }
        if let Some(cat) = category {
            if !category_matches(cat, &vstr(it.get("mime_type"))) {
                continue;
            }
        }
        let pid = vstr(it.get("parent_id"));
        let ppath = files::parent_path_of(drive, &pid, &index);
        match ppath {
            Some(pp) => {
                if let Some(sc) = scope.as_deref() {
                    if sc != "/" {
                        // 只保留该目录自身及其子孙
                        if !(pp == sc || pp.starts_with(&format!("{sc}/"))) {
                            continue;
                        }
                    }
                }
                let e = files::entry_from_item(it, &pp);
                drive.cache_put(&e.path, e.clone());
                out.push(e);
            }
            None => {
                // 父目录未知：只在全盘视图下保留（路径留空，不伪造）
                if scope.as_deref().map(|s| s == "/").unwrap_or(true) {
                    let mut e = files::entry_from_item(it, "/");
                    e.path = String::new();
                    out.push(e);
                }
            }
        }
    }
    out
}

/// 关键词搜索。`dir` 非根时只返回该目录子树内的匹配项。
pub(crate) async fn search(
    drive: &PikPakDrive,
    keyword: &str,
    dir: &str,
) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    let d = norm_path(dir);
    // 目录必须存在且是目录
    if d != "/" {
        let e = files::resolve(drive, &d).await?;
        if !e.is_dir {
            return Err(wp_core::Error::other(format!("PikPak：{d} 不是目录")));
        }
    }
    let filters = search_filters(kw);
    let items = files::list_global(drive, &filters, SEARCH_MAX_PAGES).await?;
    let scope = if d == "/" { None } else { Some(d.as_str()) };
    Ok(map_global_entries(drive, &items, scope, false, None).await)
}

/// 分类浏览（`video`/`audio`/`image`/`doc`/`app`/`other`/`all`）。
pub(crate) async fn category_list(
    drive: &PikPakDrive,
    category: &str,
) -> Result<Vec<RemoteEntry>> {
    let cat = category.trim().to_ascii_lowercase();
    let cat = if cat.is_empty() { "all".to_string() } else { cat };
    let mut filters = json!({"trashed": {"eq": false}, "phase": {"eq": "PHASE_TYPE_COMPLETE"}});
    if let Some(prefix) = category_mime_prefix(&cat) {
        filters["mime_type"] = json!({"prefix": prefix});
    }
    let items = files::list_global(drive, &filters, CATEGORY_MAX_PAGES).await?;
    let client_cat = if category_mime_prefix(&cat).is_some() {
        None
    } else if cat == "all" {
        None
    } else {
        Some(cat.as_str())
    };
    Ok(map_global_entries(drive, &items, None, true, client_cat).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_filters_shape() {
        let f = search_filters("PikPak");
        assert_eq!(f["trashed"]["eq"], false);
        assert_eq!(f["phase"]["eq"], "PHASE_TYPE_COMPLETE");
        assert_eq!(f["name"]["contains"], "PikPak");
    }

    #[test]
    fn category_mime_prefix_supported() {
        assert_eq!(category_mime_prefix("video"), Some("video"));
        assert_eq!(category_mime_prefix("audio"), Some("audio"));
        assert_eq!(category_mime_prefix("music"), Some("audio"));
        assert_eq!(category_mime_prefix("image"), Some("image"));
        assert_eq!(category_mime_prefix("doc"), None);
        assert_eq!(category_mime_prefix("app"), None);
        assert_eq!(category_mime_prefix("other"), None);
        assert_eq!(category_mime_prefix("all"), None);
    }

    #[test]
    fn category_matches_video_audio_image() {
        assert!(category_matches("video", "video/x-matroska"));
        assert!(!category_matches("video", "audio/mpeg"));
        assert!(category_matches("audio", "audio/mpeg"));
        assert!(category_matches("image", "image/png"));
        assert!(category_matches("all", ""));
        assert!(category_matches("", "video/mp4"));
    }

    #[test]
    fn category_matches_doc_app_other() {
        assert!(category_matches("doc", "application/pdf"));
        assert!(category_matches("doc", "application/msword"));
        assert!(category_matches("doc", "text/plain"));
        assert!(category_matches("doc", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"));
        assert!(category_matches("app", "application/vnd.android.package-archive"));
        assert!(category_matches("app", "application/x-msdownload"));
        assert!(!category_matches("app", "video/mp4"));
        assert!(category_matches("other", "application/octet-stream"));
        assert!(category_matches("other", "application/zip"));
        assert!(!category_matches("other", "image/jpeg"));
    }

    #[test]
    fn unknown_category_falls_back_to_match_all() {
        assert!(category_matches("whatever", "video/mp4"));
        assert!(category_matches("whatever", ""));
    }

    #[test]
    fn doc_and_app_mime_helpers() {
        assert!(is_doc_mime("TEXT/PLAIN"));
        assert!(is_doc_mime("application/vnd.ms-excel"));
        assert!(!is_doc_mime("video/mp4"));
        assert!(is_app_mime("application/x-executable"));
        assert!(is_app_mime("application/x-deb"));
        assert!(!is_app_mime("text/plain"));
    }
}
