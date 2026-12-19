//! 迅雷云盘云添加（离线下载）与任务列表。
//!
//! 参考 OpenList thunder 的 `OfflineDownload` / `OfflineList`：
//! * 创建：`POST /drive/v1/files`，`upload_type=UPLOAD_TYPE_URL`，`url.url=<链接>`
//! * 列表：`GET /drive/v1/tasks?type=offline&limit=...&page_token=...&space=`
//!
//! 状态字段是 `phase`（`PHASE_TYPE_PENDING/RUNNING/COMPLETE/ERROR/PAUSED`），
//! 进度是 0..100 的整数。对外统一成 `wp_core::model::cloud_status_text`
//! 的数字状态（1 进行中 / 2 完成 / 3 失败 / 4 暂停 / 5 删除）。

use crate::api::{advance_page_token, data_of, field_str, value_i64};
use crate::files;
use crate::XunleiDrive;
use serde_json::{json, Value};
use std::collections::HashSet;
use wp_core::model::CloudTask;
use wp_core::{Error, Result};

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

fn phase_text(phase: &str) -> String {
    match phase.trim() {
        "PHASE_TYPE_PENDING" => "等待中".to_string(),
        "PHASE_TYPE_RUNNING" => "下载中".to_string(),
        "PHASE_TYPE_COMPLETE" => "已完成".to_string(),
        "PHASE_TYPE_ERROR" => "失败".to_string(),
        "PHASE_TYPE_PAUSED" => "已暂停".to_string(),
        "PHASE_TYPE_DELETED" | "PHASE_TYPE_CANCELLED" => "已删除".to_string(),
        "" => "等待中".to_string(),
        other => wp_core::model::cloud_status_text(other),
    }
}

/// 把服务端 `phase` / `status` 归一成共享云任务状态码：
/// `0` 等待、`1` 下载中、`2` 已完成、`3` 失败、`4` 已暂停、`5` 已删除。
///
/// 迅雷的 `PHASE_TYPE_PENDING` 与 `PHASE_TYPE_RUNNING` 都归到 `1`（进行中），
/// 与 GUI 的颜色判断（`2` 成功 / `3` 失败 / `1` 进行中 / 其他告警）一致。
/// 未知状态保留原文，不冒充等待/完成。
fn normalize_status(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return "0".to_string();
    }
    match t.to_ascii_uppercase().as_str() {
        "PHASE_TYPE_PENDING" | "PHASE_TYPE_RUNNING" | "PENDING" | "WAITING" | "RUNNING"
        | "DOWNLOADING" | "0" | "1" => "1".to_string(),
        "PHASE_TYPE_COMPLETE" | "COMPLETE" | "DONE" | "SUCCESS" | "FINISHED" | "2" => {
            "2".to_string()
        }
        "PHASE_TYPE_ERROR" | "ERROR" | "FAILED" | "FAIL" | "3" => "3".to_string(),
        "PHASE_TYPE_PAUSED" | "PAUSED" | "4" => "4".to_string(),
        "PHASE_TYPE_DELETED" | "PHASE_TYPE_CANCELLED" | "DELETED" | "CANCELLED"
        | "CANCELED" | "5" => "5".to_string(),
        _ => t.to_string(),
    }
}

fn task_name_from_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.starts_with("magnet:") {
        return "磁力任务".to_string();
    }
    let no_frag = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let name = no_frag
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim();
    if name.is_empty() {
        "离线下载任务".to_string()
    } else {
        name.to_string()
    }
}

fn map_task(raw: &Value) -> Option<CloudTask> {
    let id = field_str(raw, &["id", "task_id", "taskId"])?;
    let phase = field_str(raw, &["phase", "status"]).unwrap_or_default();
    let status = normalize_status(&phase);
    let progress_raw = raw
        .get("progress")
        .and_then(|v| v.as_f64())
        .or_else(|| value_i64(raw.get("progress").unwrap_or(&Value::Null)).map(|v| v as f64))
        .unwrap_or(0.0);
    // 服务端 progress 是 0..100 的百分比；progress=1 表示 1%，不是 100%。
    let progress_f64 = (progress_raw / 100.0).clamp(0.0, 1.0);
    let progress = progress_f64 as f32;
    let total = value_i64(raw.get("file_size").unwrap_or(&Value::Null))
        .unwrap_or(0)
        .max(0) as u64;
    let done = ((total as f64) * progress_f64) as u64;
    let message =
        field_str(raw, &["message", "error", "error_msg", "errorMsg"]).unwrap_or_default();
    let save_path = field_str(
        raw,
        &[
            "save_path",
            "savePath",
            "parent_name",
            "parentName",
            "dest_dir",
            "destDir",
            "path",
        ],
    )
    .or_else(|| {
        raw.get("params").and_then(|p| {
            field_str(
                p,
                &[
                    "save_path",
                    "savePath",
                    "parent_name",
                    "parentName",
                    "dest_dir",
                    "destDir",
                    "path",
                ],
            )
        })
    })
    .unwrap_or_default();
    Some(CloudTask {
        id,
        name: field_str(raw, &["name", "file_name", "fileName"]).unwrap_or_default(),
        url: raw
            .get("params")
            .and_then(|p| p.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        status: status.clone(),
        status_text: phase_text(&phase),
        progress,
        total,
        done,
        created: parse_time(raw.get("created_time").or_else(|| raw.get("createdTime"))),
        // 不伪造 "/"：响应没有保存路径时留空，由 UI 显示为空。
        save_path,
        error: if status == "3" { message } else { String::new() },
    })
}

/// 创建离线下载任务；返回任务 id（服务端未返回 task 时退化为 file_id）。
pub async fn add(drive: &XunleiDrive, url: &str, dest_dir: &str) -> Result<String> {
    let url = url.trim();
    if url.is_empty() {
        return Err(Error::other("云添加链接不能为空"));
    }
    let dest = files::ensure_dir(drive, dest_dir).await?;
    let name = task_name_from_url(url);
    let body = json!({
        "kind": "drive#file",
        "name": name,
        "parent_id": dest.id,
        "upload_type": "UPLOAD_TYPE_URL",
        "space": "",
        "url": {"url": url},
    });
    let v = drive
        .api
        .post("/drive/v1/files", body, "POST:/drive/v1/files")
        .await?;
    let root = data_of(&v);
    let id = root
        .get("task")
        .and_then(|t| field_str(t, &["id", "task_id"]))
        .or_else(|| field_str(root, &["task_id", "id"]))
        .or_else(|| field_str(root, &["file_id"]))
        .unwrap_or_default();
    if id.is_empty() {
        return Err(Error::other("迅雷云添加响应缺少任务 id"));
    }
    drive.clear_cache();
    Ok(id)
}

/// 离线任务列表（自动翻页）。
pub async fn tasks(drive: &XunleiDrive) -> Result<Vec<CloudTask>> {
    let mut out = Vec::new();
    let mut page_token = String::new();
    let mut seen_tokens = HashSet::new();
    for _ in 0..50 {
        let query = vec![
            ("type".to_string(), "offline".to_string()),
            ("limit".to_string(), "100".to_string()),
            ("page_token".to_string(), page_token.clone()),
            ("space".to_string(), String::new()),
        ];
        let v = drive
            .api
            .get("/drive/v1/tasks", &query, "GET:/drive/v1/tasks")
            .await?;
        let root = data_of(&v);
        if let Some(items) = root.get("tasks").and_then(Value::as_array) {
            out.extend(items.iter().filter_map(map_task));
        }
        let next = field_str(root, &["next_page_token", "nextPageToken"]).unwrap_or_default();
        match advance_page_token(&page_token, next, &mut seen_tokens) {
            Some(t) => page_token = t,
            None => break,
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_task_name() {
        assert_eq!(task_name_from_url("https://example.com/a/b.zip?x=1"), "b.zip");
        assert_eq!(task_name_from_url("magnet:?xt=urn:btih:abc"), "磁力任务");
    }

    #[test]
    fn maps_phase_and_progress() {
        let raw = json!({
            "id":"t1", "name":"a.zip", "phase":"PHASE_TYPE_RUNNING", "progress":50,
            "file_size":"1000", "created_time":"2026-12-20T04:00:00.000+08:00"
        });
        let t = map_task(&raw).unwrap();
        assert_eq!(t.status, "1");
        assert_eq!(t.status_text, "下载中");
        assert!((t.progress - 0.5).abs() < 0.001);
        assert_eq!(t.done, 500);
        assert_eq!(t.save_path, "");
    }

    #[test]
    fn progress_is_percent_0_to_100() {
        for (raw, want, done) in [
            (0, 0.0_f32, 0_u64),
            (1, 0.01, 10),
            (50, 0.5, 500),
            (100, 1.0, 1000),
        ] {
            let v = json!({"id": "t", "phase": "PHASE_TYPE_RUNNING", "progress": raw, "file_size": "1000"});
            let t = map_task(&v).unwrap();
            assert!(
                (t.progress - want).abs() < 0.0001,
                "progress={raw} => {}, want {want}",
                t.progress
            );
            assert_eq!(t.done, done, "progress={raw}");
        }
    }

    #[test]
    fn normalizes_phase_to_shared_status_codes() {
        for (phase, code, text) in [
            ("PHASE_TYPE_PENDING", "1", "等待中"),
            ("PHASE_TYPE_RUNNING", "1", "下载中"),
            ("PHASE_TYPE_COMPLETE", "2", "已完成"),
            ("PHASE_TYPE_ERROR", "3", "失败"),
            ("PHASE_TYPE_PAUSED", "4", "已暂停"),
            ("PHASE_TYPE_DELETED", "5", "已删除"),
            ("PHASE_TYPE_CANCELLED", "5", "已删除"),
        ] {
            let v = json!({"id": "t", "phase": phase});
            let t = map_task(&v).unwrap();
            assert_eq!(t.status, code, "{phase}");
            assert_eq!(t.status_text, text, "{phase}");
        }
        // 未知状态保留原值，不伪装成完成/等待。
        let t = map_task(&json!({"id": "t", "phase": "PHASE_TYPE_QUEUED"})).unwrap();
        assert_eq!(t.status, "PHASE_TYPE_QUEUED");
    }

    #[test]
    fn save_path_never_fabricated() {
        let v = json!({"id": "t", "phase": "PHASE_TYPE_RUNNING", "save_path": "/电影"});
        assert_eq!(map_task(&v).unwrap().save_path, "/电影");
        let v = json!({"id": "t", "phase": "PHASE_TYPE_RUNNING", "params": {"parent_name": "/来自云添加"}});
        assert_eq!(map_task(&v).unwrap().save_path, "/来自云添加");
        let v = json!({"id": "t", "phase": "PHASE_TYPE_RUNNING"});
        let p = map_task(&v).unwrap().save_path;
        assert!(p.is_empty(), "未知保存路径应为空，实际 {p:?}");
    }

    #[test]
    fn error_only_for_failed_status() {
        let v = json!({"id": "t", "phase": "PHASE_TYPE_ERROR", "message": "空间不足"});
        let t = map_task(&v).unwrap();
        assert_eq!(t.status, "3");
        assert_eq!(t.error, "空间不足");
        let v = json!({"id": "t", "phase": "PHASE_TYPE_RUNNING", "message": "still going"});
        assert!(map_task(&v).unwrap().error.is_empty());
    }
}
