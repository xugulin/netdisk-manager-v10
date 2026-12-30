//! 联通云盘搜索与分类浏览。
//!
//! * 搜索：`SearchFile {searchType:"2"(个人云), keyWord, pageNo(1 起), pageSize:20}`
//!   → `DATA.personalResult`。服务端是**全盘搜索**，不支持限定目录；结果里带
//!   `directoryId`（所在目录 id），用它反查完整路径（查不到则留空，不伪造）。
//!   注意：搜索索引是异步建立的，刚上传的文件可能要过一会儿才能搜到。
//! * 分类：`QueryTypeFiles {clientId, spaceType:"0", fileType:"1".."5", pageNum(0 起),
//!   pageSize:50, sortRule:0, isMergeSysFile:"1"}` → `DATA.files`。
//!   fileType 1 图片 / 2 视频 / 3 音乐 / 4 文档 / 5 其他。

use crate::api::{field_str, value_i64, CLIENT_ID};
use crate::files;
use crate::UnicomDrive;
use serde_json::{json, Value};
use wp_core::model::RemoteEntry;
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};

const SEARCH_PAGE_SIZE: u64 = 20;
const TYPE_PAGE_SIZE: u64 = 50;

/// 搜索（全盘）。
pub(crate) async fn search(drive: &UnicomDrive, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
    let d = norm_path(dir);
    if d != "/" {
        return Err(Error::unsupported(
            "联通云盘搜索为全盘搜索，不支持限定目录；请把目录留空或填 /",
        ));
    }
    let kw = keyword.trim();
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut page = 1u64;
    loop {
        let data = drive
            .api
            .call_token(
                "SearchFile",
                json!({
                    "searchType": "2",
                    "keyWord": kw,
                    "pageNo": page,
                    "pageSize": SEARCH_PAGE_SIZE,
                    "clientId": CLIENT_ID,
                }),
            )
            .await?;
        let arr = data
            .get("personalResult")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let n = arr.len();
        let mut results = Vec::with_capacity(n);
        for it in &arr {
            let mut e = files::entry_from_value(it, "");
            // 搜索结果里 type 可能为空字符串：只有明确为 0 才是目录。
            e.is_dir = value_i64(it, &["type"]) == Some(0);
            let dir_id = field_str(it, &["directoryId"]).unwrap_or_default();
            let dir_path = files::dir_path_of(drive, &dir_id).await.unwrap_or_default();
            e.path = if dir_path.is_empty() {
                String::new()
            } else {
                join_path(&dir_path, &e.name)
            };
            results.push(e);
        }
        out.extend(results);
        if n < SEARCH_PAGE_SIZE as usize {
            break;
        }
        page += 1;
        if page > 50 {
            break;
        }
    }
    Ok(out)
}

/// 分类 → 联通 `fileType`。
pub(crate) fn category_file_type(category: &str) -> Option<&'static str> {
    let c = category.trim().to_ascii_lowercase();
    match c.as_str() {
        "image" | "picture" | "photo" | "图片" | "照片" => Some("1"),
        "video" | "视频" => Some("2"),
        "audio" | "music" | "音乐" => Some("3"),
        "doc" | "document" | "text" | "文档" => Some("4"),
        // 联通没有单独的「应用」分类：apk/exe/压缩包等都在「其他」(5)。
        "app" | "apk" | "exe" | "installer" | "应用" | "other" | "其他" | "其它" => Some("5"),
        _ => None,
    }
}

/// 分类全盘浏览。`all` 返回根目录列表（等同网页「全部文件」）。
pub(crate) async fn category_list(drive: &UnicomDrive, category: &str) -> Result<Vec<RemoteEntry>> {
    let c = category.trim().to_ascii_lowercase();
    if c.is_empty() || c == "all" {
        return files::list(drive, "/").await;
    }
    let Some(ft) = category_file_type(&c) else {
        return Err(Error::unsupported(format!(
            "不支持的联通云盘分类：{c}（支持 video/audio/image/doc/app/other/all）"
        )));
    };
    let mut out = Vec::new();
    let mut page = 0u64;
    loop {
        let data = drive
            .api
            .call_token(
                "QueryTypeFiles",
                json!({
                    "clientId": CLIENT_ID,
                    "spaceType": "0",
                    "fileType": ft,
                    "pageNum": page,
                    "pageSize": TYPE_PAGE_SIZE,
                    "sortRule": 0,
                    "isMergeSysFile": "1",
                }),
            )
            .await?;
        let arr = data
            .get("files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let n = arr.len();
        for it in &arr {
            let mut e = files::entry_from_value(it, "");
            let dir_id = field_str(it, &["parentDirectoryId"]).unwrap_or_default();
            let dir_path = files::dir_path_of(drive, &dir_id).await.unwrap_or_default();
            e.path = if dir_path.is_empty() {
                String::new()
            } else {
                join_path(&dir_path, &e.name)
            };
            out.push(e);
        }
        if n < TYPE_PAGE_SIZE as usize {
            break;
        }
        page += 1;
        if page > 200 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_categories() {
        assert_eq!(category_file_type("image"), Some("1"));
        assert_eq!(category_file_type("video"), Some("2"));
        assert_eq!(category_file_type("audio"), Some("3"));
        assert_eq!(category_file_type("doc"), Some("4"));
        assert_eq!(category_file_type("other"), Some("5"));
        assert_eq!(category_file_type("app"), Some("5"));
        assert_eq!(category_file_type("music"), Some("3"));
        assert_eq!(category_file_type("weird"), None);
    }

    #[test]
    fn category_enum_is_shared() {
        // 与 DriveKind 无关，仅确认映射稳定
        for c in ["image", "video", "audio", "doc", "app", "other"] {
            assert!(category_file_type(c).is_some(), "{c}");
        }
    }
}
