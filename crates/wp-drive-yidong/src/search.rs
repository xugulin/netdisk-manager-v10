//! 移动云盘搜索与分类浏览。
//!
//! * 关键词搜索走独立服务：`POST https://search-njs.yun.139.com/search/SearchFile`
//!   ```json
//!   {"conditions":{"type":0,"keyword":"...","owner":"<手机号>"},
//!    "showInfo":{"returnTotalCountFlag":true,"sortInfos":[],"startNum":1,"stopNum":100}}
//!   ```
//!   响应 `rows[]` 在顶层：`type:"1"`=文件、`"2"`=目录；`parentFileId` 根为 `"root"`
//!   （不是 `/`）；`idPath:"root:/<fileId>"`；时间 `"20250118182750"`。
//!   搜索索引是异步建立的，刚上传的文件可能要过一会儿才能搜到。
//! * 分类浏览用个人云 `/hcy/file/search`：`categoryList:["image"|"audio"|"video"|"doc"|"others"]`
//!   （文档/图片/视频/音频/其他），`recursive:true` 全盘递归。

use crate::api::{vstr, ReqOpts, SEARCH_URL};
use crate::files::{self, build_dir_index, entry_from_item, parse_time, pick_thumbnail};
use crate::YidongDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use wp_core::model::RemoteEntry;
use wp_core::util::norm_path;
use wp_core::{Error, Result};

const SEARCH_PAGE: usize = 100;
const CATEGORY_PAGE: usize = 100;

/// 用「父目录路径」构造条目；`parent` 为 `None` 时路径留空（不伪造）。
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

fn parent_of_row(row: &Value, index: &HashMap<String, String>, drive: &YidongDrive) -> Option<String> {
    let pid = vstr(row.get("parentFileId"));
    if pid.is_empty() || pid == "root" || pid == "/" {
        return Some("/".to_string());
    }
    if let Some(p) = drive.cache_path_of_id(&pid) {
        return Some(p);
    }
    index.get(&pid).cloned()
}

/// 关键词搜索（全盘；`dir` 非根时只保留该目录的直接子项，见模块注释）。
pub(crate) async fn search(
    drive: &YidongDrive,
    keyword: &str,
    dir: &str,
) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    let d = norm_path(dir);
    let dir_id = if d == "/" {
        None
    } else {
        let e = files::resolve(drive, &d).await?;
        if !e.is_dir {
            return Err(Error::other(format!("移动云盘：{d} 不是目录")));
        }
        Some(e.id)
    };
    let s = drive.api.snapshot();
    let mut out: Vec<RemoteEntry> = Vec::new();
    let mut start = 1u64;
    let mut index: Option<HashMap<String, String>> = None;
    for _page in 0..50 {
        let body = json!({
            "conditions": {"type": 0, "keyword": kw, "owner": s.account},
            "showInfo": {
                "returnTotalCountFlag": true,
                "sortInfos": [],
                "startNum": start,
                "stopNum": start + SEARCH_PAGE as u64 - 1,
            },
        });
        let root = drive.api.post(SEARCH_URL, &body, ReqOpts::search()).await?;
        let rows = root
            .get("rows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let n = rows.len();
        for row in &rows {
            let is_dir = {
                let t = vstr(row.get("type"));
                t == "2" || vstr(row.get("category")) == "100"
            };
            let parent_id = vstr(row.get("parentFileId"));
            if let Some(want) = dir_id.as_deref() {
                // 服务端没按目录过滤时，退化为「只保留该目录直接子项」。
                let ok = parent_id == want || (parent_id == "root" && want == "/");
                if !ok {
                    continue;
                }
            }
            if index.is_none() {
                let need = {
                    let pid = parent_id.as_str();
                    !(pid.is_empty() || pid == "root" || pid == "/")
                        && drive.cache_path_of_id(pid).is_none()
                };
                if need {
                    index = Some(build_dir_index(drive, 300).await);
                }
            }
            let parent = parent_of_row(row, index.as_ref().unwrap_or(&HashMap::new()), drive);
            let mut e = entry_with_parent(row, parent.as_deref());
            e.is_dir = is_dir;
            e.id = vstr(row.get("fileId"));
            e.name = vstr(row.get("name"));
            e.size = row.get("size").and_then(Value::as_u64).unwrap_or(0);
            e.modified = parse_time(&vstr(row.get("updatedAt")));
            e.created = parse_time(&vstr(row.get("createdAt")));
            e.thumbnail = row
                .get("thumbnailUrls")
                .and_then(pick_thumbnail)
                .or_else(|| row.get("thumbnailList").and_then(pick_thumbnail));
            if e.name.is_empty() && e.id.is_empty() {
                continue;
            }
            out.push(e);
        }
        let total = root
            .get("total")
            .and_then(Value::as_u64)
            .or_else(|| root.get("count").and_then(Value::as_u64))
            .unwrap_or(out.len() as u64);
        if n < SEARCH_PAGE || out.len() as u64 >= total {
            break;
        }
        start += SEARCH_PAGE as u64;
    }
    Ok(out)
}

/// 分类 → `categoryList`。
pub(crate) fn category_values(category: &str) -> Option<&'static [&'static str]> {
    let c = category.trim().to_ascii_lowercase();
    match c.as_str() {
        "video" | "视频" => Some(&["video"]),
        "audio" | "music" | "音乐" | "音频" => Some(&["audio"]),
        "image" | "picture" | "photo" | "图片" | "照片" => Some(&["image"]),
        "doc" | "document" | "text" | "文档" => Some(&["doc"]),
        // 网页端「其他」= others；apk/exe/压缩包等都归 others（没有单独的「应用」分类）。
        "app" | "apk" | "exe" | "installer" | "application" | "应用" | "other" | "others"
        | "其他" | "其它" => Some(&["others"]),
        _ => None,
    }
}

/// 分类全盘浏览；`all` 返回根目录列表。
pub(crate) async fn category_list(drive: &YidongDrive, category: &str) -> Result<Vec<RemoteEntry>> {
    let c = category.trim().to_ascii_lowercase();
    if c.is_empty() || c == "all" {
        return files::list(drive, "/").await;
    }
    let Some(cats) = category_values(&c) else {
        return Err(Error::unsupported(format!(
            "不支持的移动云盘分类：{c}（支持 video/audio/image/doc/app/other/all）"
        )));
    };
    let url = format!("{}/file/search", crate::api::PERSONAL_BASE);
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    let mut index: Option<HashMap<String, String>> = None;
    for page in 0..200 {
        let body = json!({
            "pageInfo": {"pageSize": CATEGORY_PAGE, "pageCursor": cursor},
            "orderBy": "updated_at",
            "orderDirection": "DESC",
            "returnTotalCount": true,
            "categoryList": cats,
            "parentFileId": "/",
            "recursive": true,
            "imageThumbnailStyleList": ["Small", "Large"],
        });
        let data = drive.api.post(&url, &body, ReqOpts::standard()).await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        if !empty && index.is_none() {
            let need = items.iter().any(|it| {
                let pid = vstr(it.get("parentFileId"));
                !(pid.is_empty() || pid == "/" || pid == "root") && drive.cache_path_of_id(&pid).is_none()
            });
            if need {
                index = Some(build_dir_index(drive, 300).await);
            }
        }
        for it in &items {
            let pid = vstr(it.get("parentFileId"));
            let parent = if pid.is_empty() || pid == "/" || pid == "root" {
                Some("/".to_string())
            } else {
                drive
                    .cache_path_of_id(&pid)
                    .or_else(|| index.as_ref().and_then(|m| m.get(&pid).cloned()))
            };
            let e = entry_with_parent(it, parent.as_deref());
            if !e.name.is_empty() {
                out.push(e);
            }
        }
        let next = vstr(data.get("nextPageCursor"));
        if next.is_empty() || empty {
            break;
        }
        cursor = Some(next);
        if page == 199 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_mapping() {
        assert_eq!(category_values("doc"), Some(&["doc"][..]));
        assert_eq!(category_values("图片"), Some(&["image"][..]));
        assert_eq!(category_values("video"), Some(&["video"][..]));
        assert_eq!(category_values("audio"), Some(&["audio"][..]));
        assert_eq!(category_values("app"), Some(&["others"][..]));
        assert_eq!(category_values("other"), Some(&["others"][..]));
        assert_eq!(category_values("bogus"), None);
    }

    #[test]
    fn entry_with_unknown_parent_keeps_path_empty() {
        let row = json!({"fileId":"F1","name":"a.txt","type":"1","size":1});
        let e = entry_with_parent(&row, None);
        assert_eq!(e.path, "");
        assert_eq!(e.name, "a.txt");
        let e2 = entry_with_parent(&row, Some("/docs"));
        assert_eq!(e2.path, "/docs/a.txt");
    }
}
