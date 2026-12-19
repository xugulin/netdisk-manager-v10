//! 迅雷云盘回收站：列表 / 恢复 / 彻底删除 / 清空。
//!
//! * 列表：`GET /drive/v1/files?filters={"trashed":{"eq":true}}`
//! * 恢复：`PATCH /drive/v1/files/{id}/untrash`
//! * 彻底删除：`POST /drive/v1/files:batchDelete`
//! * 清空：列表后按 100 条分批 batchDelete
//!
//! 判废回收站条目没有独立的列表接口，使用 files 接口的 `trashed=true` 过滤器。

use crate::api::{
    advance_page_token, data_of, error_fields, failure_items, field_str, map_error_body, value_i64,
};
use crate::XunleiDrive;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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
    // 没有 id 的条目无法恢复/彻底删除，直接跳过而不是列表里挂一个空 id。
    let id = field_str(raw, &["id", "file_id", "fileId"])?;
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
        id,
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
    let mut seen_tokens = HashSet::new();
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
        let next = field_str(root, &["next_page_token", "nextPageToken"]).unwrap_or_default();
        match advance_page_token(&page_token, next, &mut seen_tokens) {
            Some(t) => page_token = t,
            None => break,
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
    // 去掉首尾空白并跳过空 id，避免把带空格的 id 直接发给服务端。
    let clean: Vec<String> = ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if clean.is_empty() {
        return Ok(report);
    }
    for chunk in clean.chunks(100) {
        let body = json!({
            "ids": chunk.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            "space": "",
        });
        let resp = drive
            .api
            .post(
                "/drive/v1/files:batchDelete",
                body,
                "POST:/drive/v1/files:batchDelete",
            )
            .await;
        match resp {
            Ok(v) => {
                let sub = batch_delete_report(chunk, &v);
                report.ok += sub.ok;
                report.failed += sub.failed;
                report.errors.extend(sub.errors);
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

/// `batchDelete` 响应 → 逐项报告：识别 data 层 error 与 failed_* 失败项，
/// 未出现在失败项里的 id 才算成功。
fn batch_delete_report(ids: &[String], v: &Value) -> OpReport {
    let mut report = OpReport::default();
    if let Some(body) = error_fields(v) {
        let e = map_error_body(body, "迅雷回收站删除", 0);
        for id in ids {
            report.fail(format!("{id}: {e}"));
        }
        return report;
    }
    let failed: HashMap<String, String> = failure_items(v).into_iter().collect();
    if failed.is_empty() {
        let root = data_of(v);
        let count = [v, root]
            .iter()
            .find_map(|scope| {
                ["failed_count", "failedCount", "failed_num", "failedNum", "fail_count"]
                    .iter()
                    .find_map(|k| scope.get(*k).and_then(value_i64))
            })
            .or_else(|| root.get("failed").and_then(value_i64))
            .or_else(|| v.get("failed").and_then(value_i64))
            .unwrap_or(0);
        if count > 0 {
            for id in ids {
                report.fail(format!("{id}: 服务端报告 {count} 项删除失败"));
            }
            return report;
        }
    }
    for id in ids {
        let id = id.trim();
        match failed.get(id) {
            Some(why) if !why.trim().is_empty() => report.fail(format!("{id}: {}", why.trim())),
            Some(_) => report.fail(format!("{id}: 服务端标记删除失败")),
            None => report.success(),
        }
    }
    report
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

    #[test]
    fn skips_recycle_entry_without_id() {
        let raw = json!({"name": "orphan", "kind": "drive#file"});
        assert!(map_recycle(&raw).is_none());
        let raw = json!({"id": "  ", "name": "blank-id", "kind": "drive#file"});
        assert!(map_recycle(&raw).is_none());
    }

    #[test]
    fn batch_delete_reports_partial_failures() {
        let ids = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let v = json!({
            "data": {
                "failed_ids": ["b"],
                "failed_files": [{"file_id": "c", "error": "文件不存在"}]
            }
        });
        let r = batch_delete_report(&ids, &v);
        assert_eq!((r.ok, r.failed), (1, 2), "{r:?}");
        assert!(r.errors.iter().any(|e| e.contains("b")), "{r:?}");
        assert!(
            r.errors.iter().any(|e| e.contains("c") && e.contains("文件不存在")),
            "{r:?}"
        );
    }

    #[test]
    fn batch_delete_detects_data_level_error_and_success_shape() {
        let ids = vec!["a".to_string()];
        let err = json!({"data": {"error": "permission_denied"}});
        let r = batch_delete_report(&ids, &err);
        assert_eq!((r.ok, r.failed), (0, 1), "{r:?}");
        assert!(r.errors[0].contains("permission_denied"), "{r:?}");

        let ok = json!({"error": "success", "error_code": 0, "task_id": "t1"});
        let r = batch_delete_report(&ids, &ok);
        assert_eq!((r.ok, r.failed), (1, 0), "{r:?}");

        // 只给失败数量、没给具体 id 时也不能当全部成功。
        let count_only = json!({"data": {"failed_count": 2}});
        let r = batch_delete_report(&ids, &count_only);
        assert_eq!((r.ok, r.failed), (0, 1), "{r:?}");
        assert!(r.errors[0].contains("2"), "{r:?}");
    }
}
