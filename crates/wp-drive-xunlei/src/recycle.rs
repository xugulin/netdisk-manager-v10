//! 迅雷云盘回收站：列表 / 恢复 / 彻底删除 / 清空。
//!
//! * 列表：`GET /drive/v1/files?filters={"trashed":{"eq":true}}`
//! * 恢复：`PATCH /drive/v1/files/{id}/untrash`
//! * 彻底删除：`POST /drive/v1/files:batchDelete`
//! * 清空：列表后按 100 条分批 batchDelete
//!
//! 判废回收站条目没有独立的列表接口，使用 files 接口的 `trashed=true` 过滤器。

use crate::api::{data_of, field_str, value_i64};
use crate::XunleiDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RecycleEntry};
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

fn map_recycle(raw: &Value) -> Option<RecycleEntry> {
    let name = field_str(raw, &["name"])?;
    let is_dir = field_str(raw, &["kind"]).as_deref() == Some(crate::FILE_KIND_FOLDER);
    let size = if is_dir {
        0
    } else {
        value_i64(raw.get("size").unwrap_or(&Value::Null))
            .unwrap_or(0)
            .max(0) as u64
    };
    Some(RecycleEntry {
        id: field_str(raw, &["id"]).unwrap_or_default(),
        path: format!("/{name}"),
        name,
        is_dir,
        size,
        deleted_at: parse_time(raw.get("delete_time").or_else(|| raw.get("deleteTime"))),
        original_path: field_str(raw, &["original_path", "originalPath"]).unwrap_or_default(),
    })
}

/// 回收站列表（自动翻页）。
pub async fn list(drive: &XunleiDrive) -> Result<Vec<RecycleEntry>> {
    let mut out = Vec::new();
    let mut page_token = String::new();
    for _ in 0..200 {
        let query = vec![
            ("parent_id".to_string(), String::new()),
            ("page_token".to_string(), page_token.clone()),
            ("limit".to_string(), "100".to_string()),
            ("with_audit".to_string(), "true".to_string()),
            (
                "filters".to_string(),
                r#"{"trashed":{"eq":true}}"#.to_string(),
            ),
            ("thumbnail_size".to_string(), "SIZE_SMALL".to_string()),
        ];
        let v = drive
            .api
            .get("/drive/v1/files", &query, "GET:/drive/v1/files")
            .await?;
        let root = data_of(&v);
        if let Some(items) = root.get("files").and_then(Value::as_array) {
            out.extend(items.iter().filter_map(map_recycle));
        }
        page_token = field_str(root, &["next_page_token", "nextPageToken"]).unwrap_or_default();
        if page_token.is_empty() {
            break;
        }
    }
    Ok(out)
}

/// 从回收站恢复。
pub async fn restore(drive: &XunleiDrive, ids: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    for id in ids {
        let id = id.trim();
        if id.is_empty() {
            report.fail("空的回收站条目 id");
            continue;
        }
        let path = format!("/drive/v1/files/{id}/untrash");
        match drive
            .api
            .patch(
                &path,
                json!({}),
                &format!("PATCH:/drive/v1/files/{id}/untrash"),
            )
            .await
        {
            Ok(_) => report.success(),
            Err(e) => report.fail(format!("{id}: {e}")),
        }
    }
    drive.clear_cache();
    Ok(report)
}

/// 彻底删除回收站条目（不可恢复）。
pub async fn delete(drive: &XunleiDrive, ids: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    let clean: Vec<&String> = ids.iter().filter(|s| !s.trim().is_empty()).collect();
    if clean.is_empty() {
        return Ok(report);
    }
    for chunk in clean.chunks(100) {
        let body = json!({
            "ids": chunk.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            "space": "",
        });
        match drive
            .api
            .post(
                "/drive/v1/files:batchDelete",
                body,
                "POST:/drive/v1/files:batchDelete",
            )
            .await
        {
            Ok(_) => {
                for _ in chunk {
                    report.success();
                }
            }
            Err(e) => {
                for id in chunk {
                    report.fail(format!("{id}: {e}"));
                }
            }
        }
    }
    drive.clear_cache();
    Ok(report)
}

/// 清空回收站：先列出全部条目，再分批彻底删除。
pub async fn clear(drive: &XunleiDrive) -> Result<OpReport> {
    let entries = list(drive).await?;
    let ids: Vec<String> = entries
        .into_iter()
        .map(|e| e.id)
        .filter(|id| !id.trim().is_empty())
        .collect();
    if ids.is_empty() {
        return Ok(OpReport::default());
    }
    delete(drive, &ids).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_recycle_entry() {
        let raw = json!({
            "id":"d1", "name":"old", "kind":"drive#folder",
            "delete_time":"2026-12-20T04:00:00.000+08:00", "size":"0"
        });
        let e = map_recycle(&raw).unwrap();
        assert_eq!(e.id, "d1");
        assert!(e.is_dir);
        assert!(e.deleted_at.is_some());
    }
}
