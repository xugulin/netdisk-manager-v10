//! 谷歌云盘搜索与分类浏览（基于 Drive 查询语法 `q=...`）。
//!
//! * 搜索：`name contains '<kw>'`；`dir=/` 时全盘递归搜索（结果用父链反查路径），
//!   指定目录时写 `'<dirId>' in parents`（只搜该目录的直接子项，Drive 查询不支持
//!   任意子树递归）。Google Drive 搜索基于已建索引，刚上传的文件可能延迟数秒才可见。
//! * 分类：按 `mimeType` 前缀过滤（video/audio/image/doc/app/other）；`all` 等价根目录列目录。
//!   `other` 为“不在上述分类里”的文件（Drive 查询没有 not 运算符，取全量后客户端过滤）。

use crate::files::{self, escape_query, FOLDER_MIME};
use crate::GdriveDrive;
use wp_core::model::RemoteEntry;
use wp_core::util::norm_path;
use wp_core::{Error, Result};

/// 搜索结果上限（防止全盘查询返回过多）。
pub(crate) const SEARCH_MAX_RESULTS: usize = 500;
/// 分类结果上限。
pub(crate) const CATEGORY_MAX_RESULTS: usize = 1000;

/// 拼搜索查询串（`dir_id=None` 表示全盘）。
pub(crate) fn build_search_query(keyword: &str, dir_id: Option<&str>) -> String {
    let name_q = format!("name contains '{}'", escape_query(keyword));
    match dir_id {
        Some(id) => format!(
            "'{}' in parents and {} and trashed = false",
            escape_query(id),
            name_q
        ),
        None => format!("{name_q} and trashed = false"),
    }
}

/// 搜索：`keyword` 为空返回空；`dir=/` 全盘递归（Drive 查询无父限制），
/// 否则只搜该目录直接子项。
pub(crate) async fn search(
    drive: &GdriveDrive,
    keyword: &str,
    dir: &str,
) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    let d = norm_path(dir);
    let scoped = d != "/";
    let dir_id = if scoped {
        Some(files::resolve_dir_id(drive, &d).await?)
    } else {
        None
    };
    let q = build_search_query(kw, dir_id.as_deref());
    let parent_path = if scoped { d.as_str() } else { "/" };
    let mut items = files::list_by_query(drive, &q, parent_path, 10).await?;
    items.truncate(SEARCH_MAX_RESULTS);
    if !scoped {
        for e in &mut items {
            e.path = files::path_of_id(drive, &e.id).await;
        }
    }
    Ok(items)
}

/// 分类 → Drive 查询片段（不含 `trashed = false`）。
pub(crate) fn category_query(category: &str) -> Option<String> {
    match category {
        "video" => Some("mimeType contains 'video/'".to_string()),
        "audio" => Some("mimeType contains 'audio/'".to_string()),
        "image" => Some("mimeType contains 'image/'".to_string()),
        "doc" => Some(
            "(mimeType contains 'text/' or mimeType contains 'application/pdf' \
             or mimeType contains 'application/msword' \
             or mimeType contains 'application/vnd.openxmlformats-officedocument' \
             or mimeType contains 'application/vnd.ms-' or mimeType contains 'application/rtf' \
             or mimeType contains 'application/vnd.google-apps.document' \
             or mimeType contains 'application/vnd.google-apps.spreadsheet' \
             or mimeType contains 'application/vnd.google-apps.presentation')"
                .to_string(),
        ),
        "app" => Some(
            "(mimeType contains 'application/vnd.android.package-archive' \
             or mimeType contains 'application/x-msdownload' \
             or mimeType contains 'application/x-msi' \
             or mimeType contains 'application/x-apple-diskimage' \
             or mimeType contains 'application/x-executable' \
             or mimeType contains 'application/x-deb' \
             or mimeType contains 'application/x-rpm')"
                .to_string(),
        ),
        "other" => Some(format!("mimeType != '{FOLDER_MIME}'")),
        _ => None,
    }
}

/// mimeType 是否命中 video/audio/image/doc/app 之一（用于 `other` 的客户端过滤）。
pub(crate) fn matches_known_category(mime: &str) -> bool {
    let m = mime.trim().to_ascii_lowercase();
    m.starts_with("video/")
        || m.starts_with("audio/")
        || m.starts_with("image/")
        || m.starts_with("text/")
        || m == "application/pdf"
        || m.starts_with("application/msword")
        || m.starts_with("application/vnd.openxmlformats-officedocument")
        || m.starts_with("application/vnd.ms-")
        || m.starts_with("application/rtf")
        || m.starts_with("application/vnd.google-apps.document")
        || m.starts_with("application/vnd.google-apps.spreadsheet")
        || m.starts_with("application/vnd.google-apps.presentation")
        || m.starts_with("application/vnd.android.package-archive")
        || m.starts_with("application/x-msdownload")
        || m.starts_with("application/x-msi")
        || m.starts_with("application/x-apple-diskimage")
        || m.starts_with("application/x-executable")
        || m.starts_with("application/x-deb")
        || m.starts_with("application/x-rpm")
}

/// 分类浏览（全盘）。`all`/空 → 根目录列目录；`other` 客户端过滤。
pub(crate) async fn category_list(drive: &GdriveDrive, category: &str) -> Result<Vec<RemoteEntry>> {
    let c = category.trim().to_ascii_lowercase();
    if c.is_empty() || c == "all" {
        return files::list(drive, "/").await;
    }
    let Some(frag) = category_query(&c) else {
        return Err(Error::unsupported(format!(
            "不支持的谷歌云盘分类：{c}（支持 video/audio/image/doc/app/other/all）"
        )));
    };
    let q = if c == "other" {
        format!("{frag} and trashed = false")
    } else {
        format!("{frag} and trashed = false")
    };
    let mut items = files::list_by_query(drive, &q, "/", 4).await?;
    if c == "other" {
        items.retain(|e| !files::is_google_native(e) && !matches_known_category(&files::mime_of(e)));
    }
    items.truncate(CATEGORY_MAX_RESULTS);
    for e in &mut items {
        e.path = files::path_of_id(drive, &e.id).await;
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_query_without_dir_is_whole_drive() {
        let q = build_search_query("报告", None);
        assert_eq!(q, "name contains '报告' and trashed = false");
        assert!(!q.contains("in parents"));
    }

    #[test]
    fn search_query_with_dir_scopes_parent() {
        let q = build_search_query("b", Some("folder123"));
        assert_eq!(
            q,
            "'folder123' in parents and name contains 'b' and trashed = false"
        );
    }

    #[test]
    fn search_query_escapes_keyword() {
        let q = build_search_query("O'Brien \\ x", None);
        assert_eq!(q, "name contains 'O\\'Brien \\\\ x' and trashed = false");
    }

    #[test]
    fn category_queries_cover_known_kinds() {
        assert_eq!(category_query("video").as_deref(), Some("mimeType contains 'video/'"));
        assert_eq!(category_query("audio").as_deref(), Some("mimeType contains 'audio/'"));
        assert_eq!(category_query("image").as_deref(), Some("mimeType contains 'image/'"));
        let doc = category_query("doc").unwrap();
        assert!(doc.contains("application/pdf"));
        assert!(doc.contains("application/vnd.google-apps.document"));
        let app = category_query("app").unwrap();
        assert!(app.contains("application/vnd.android.package-archive"));
        let other = category_query("other").unwrap();
        assert!(other.contains(FOLDER_MIME));
        assert!(category_query("all").is_none(), "all 不走查询片段");
        assert!(category_query("bogus").is_none());
    }

    #[test]
    fn known_category_mime_matching() {
        assert!(matches_known_category("video/mp4"));
        assert!(matches_known_category("audio/mpeg"));
        assert!(matches_known_category("image/png"));
        assert!(matches_known_category("text/plain"));
        assert!(matches_known_category("application/pdf"));
        assert!(matches_known_category("application/vnd.google-apps.document"));
        assert!(matches_known_category("application/vnd.android.package-archive"));
        assert!(matches_known_category("application/x-msdownload"));
        assert!(!matches_known_category("application/octet-stream"));
        assert!(!matches_known_category("application/zip"));
        assert!(!matches_known_category(""));
    }
}
