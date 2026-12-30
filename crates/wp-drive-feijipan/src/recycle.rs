//! 小飞机网盘回收站。
//!
//! 网页端（`chunk.RecycleBin`）：
//!
//! * 列表：`GET /app/record/recycle/list`（`offset` 页码 / `limit`），条目与文件列表同构：
//!   文件 `{fileType:1, fileId, fileName, fileSize, updTime, ...}`、
//!   目录 `{fileType:2, folderId, folderName, ...}`（`updTime` 为删除/修改时间）；
//! * 恢复：`POST /app/file/resume {fileIds:"a,b", folderIds:"c,d"}`；
//! * 彻底删除：`POST /app/file/delete {fileIds:"a,b", folderIds:"c,d", status:-1}`；
//!   清空回收站：`fileIds:"-1"`（网页端 `deleteAll` 时的约定）。
//!
//! 回收站列表**不返回原路径**，`RecycleEntry.path` 只放名称（`original_path` 留空，不伪造）。
//! 注意：`clear` 会清空整个回收站，属于用户显式操作；自动化测试绝不调用它。

use crate::api::vstr;
use crate::files::{self, item_is_dir};
use crate::FeijipanDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::{Error, Result};

const RECYCLE_PAGE: usize = 110;

/// 回收站页大小（网页端 `limit: 110`）。
pub(crate) fn page_size() -> usize {
    RECYCLE_PAGE
}

/// 回收站条目 → [`RecycleEntry`]。
pub(crate) fn entry_from_item(item: &Value) -> RecycleEntry {
    let is_dir = item_is_dir(item);
    let id = if is_dir {
        vstr(item.get("folderId"))
    } else {
        vstr(item.get("fileId"))
    };
    let mut name = if is_dir {
        vstr(item.get("folderName"))
    } else {
        vstr(item.get("fileName"))
    };
    if name.is_empty() {
        name = "(未命名)".to_string();
    }
    // fileSize 单位 KB（与列表一致）→ 字节
    let size = if is_dir {
        0
    } else {
        let kb = match item.get("fileSize") {
            Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
            Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
            _ => 0,
        };
        kb.saturating_mul(1024)
    };
    let deleted_at = files::parse_time(&vstr(item.get("updTime")));
    RecycleEntry {
        id,
        name: name.clone(),
        // 服务端不返回原路径：path 只放名称，original_path 留空
        path: name,
        is_dir,
        size,
        deleted_at,
        original_path: String::new(),
    }
}

/// 拉取全部回收站条目（自动翻页）。
pub(crate) async fn list_raw(drive: &FeijipanDrive) -> Result<Vec<(RecycleEntry, Value)>> {
    let mut out = Vec::new();
    let mut page = 1usize;
    loop {
        let root = drive
            .api
            .get(
                "/app/record/recycle/list",
                &[
                    ("offset", page.to_string()),
                    ("limit", RECYCLE_PAGE.to_string()),
                ],
            )
            .await?;
        // `list` / `totalPage` 在响应根（实测）
        let list = root
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in &list {
            out.push((entry_from_item(item), item.clone()));
        }
        let total_page = root
            .get("totalPage")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if list.is_empty() || page >= total_page {
            break;
        }
        page += 1;
        if page > 200 {
            break;
        }
    }
    Ok(out)
}

/// 回收站列表。
pub(crate) async fn list(drive: &FeijipanDrive) -> Result<Vec<RecycleEntry>> {
    Ok(list_raw(drive).await?.into_iter().map(|(e, _)| e).collect())
}

/// 按 id 查回收站条目的类型（决定放进 `fileIds` 还是 `folderIds`）。
async fn resolve_ids(drive: &FeijipanDrive, ids: &[String]) -> Result<(Vec<String>, Vec<String>, usize)> {
    let raw = list_raw(drive).await?;
    let mut files: Vec<String> = Vec::new();
    let mut folders: Vec<String> = Vec::new();
    let mut missing = 0usize;
    for id in ids {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        match raw.iter().find(|(e, _)| e.id == id) {
            Some((e, _)) if e.is_dir => folders.push(id.to_string()),
            Some(_) => files.push(id.to_string()),
            None => missing += 1,
        }
    }
    Ok((files, folders, missing))
}

/// 从回收站恢复（放回原目录）。
pub(crate) async fn restore(drive: &FeijipanDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Err(Error::other("恢复需要提供回收站条目 id"));
    }
    let (files, folders, missing) = resolve_ids(drive, ids).await?;
    if files.is_empty() && folders.is_empty() {
        return Err(Error::not_found(
            "回收站中未找到指定条目（可能已被恢复/彻底删除）",
        ));
    }
    drive
        .api
        .post(
            "/app/file/resume",
            &json!({
                "fileIds": files.join(","),
                "folderIds": folders.join(","),
            }),
        )
        .await?;
    drive.clear_cache();
    Ok(OpReport {
        ok: files.len() + folders.len(),
        failed: missing,
        errors: if missing > 0 {
            vec![format!("{missing} 个条目不在回收站中")]
        } else {
            Vec::new()
        },
    })
}

/// 彻底删除回收站条目。
pub(crate) async fn delete(drive: &FeijipanDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Err(Error::other("彻底删除需要提供回收站条目 id"));
    }
    let (files, folders, missing) = resolve_ids(drive, ids).await?;
    if files.is_empty() && folders.is_empty() {
        return Err(Error::not_found(
            "回收站中未找到指定条目（可能已被恢复/彻底删除）",
        ));
    }
    drive
        .api
        .post(
            "/app/file/delete",
            &json!({
                "fileIds": files.join(","),
                "folderIds": folders.join(","),
                "status": -1,
            }),
        )
        .await?;
    Ok(OpReport {
        ok: files.len() + folders.len(),
        failed: missing,
        errors: if missing > 0 {
            vec![format!("{missing} 个条目不在回收站中")]
        } else {
            Vec::new()
        },
    })
}

/// 清空回收站（**危险**：用户显式调用；网页端 `deleteAll` 用 `fileIds:"-1"`）。
pub(crate) async fn clear(drive: &FeijipanDrive) -> Result<OpReport> {
    let raw = list_raw(drive).await?;
    drive
        .api
        .post(
            "/app/file/delete",
            &json!({"fileIds": "-1", "folderIds": "", "status": -1}),
        )
        .await?;
    Ok(OpReport {
        ok: raw.len(),
        failed: 0,
        errors: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recycle_entry_file() {
        let item = json!({
            "fileType": 1, "fileId": "F1", "fileName": "a.txt",
            "fileSize": 12, "updTime": "2026-12-30 10:00:00", "status": 0
        });
        let e = entry_from_item(&item);
        assert_eq!(e.id, "F1");
        assert_eq!(e.name, "a.txt");
        assert_eq!(e.path, "a.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 12 * 1024);
        assert!(e.deleted_at.is_some());
        assert!(e.original_path.is_empty());
    }

    #[test]
    fn recycle_entry_folder() {
        let item = json!({"fileType": 2, "folderId": 88, "folderName": "资料"});
        let e = entry_from_item(&item);
        assert_eq!(e.id, "88");
        assert_eq!(e.name, "资料");
        assert!(e.is_dir);
        assert_eq!(e.size, 0);
        assert_eq!(e.deleted_at, None);
    }

    #[test]
    fn recycle_entry_defaults() {
        let e = entry_from_item(&json!({}));
        assert_eq!(e.name, "(未命名)");
        assert_eq!(e.id, "");
        assert!(!e.is_dir);
        assert_eq!(e.size, 0);
        assert!(e.original_path.is_empty());
    }

    #[test]
    fn page_size_matches_web() {
        assert_eq!(page_size(), 110);
    }
}
