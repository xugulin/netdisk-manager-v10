//! 迅雷云盘云添加（离线下载）与任务列表。
//!
//! 参考 OpenList thunder 的 `OfflineDownload` / `OfflineList`：
//! * 创建：`POST /drive/v1/files`，`upload_type=UPLOAD_TYPE_URL`，`url.url=<链接>`
//! * 列表：`GET /drive/v1/tasks?type=offline&limit=...&page_token=...&space=`
//!
//! 状态字段是 `phase`（`PHASE_TYPE_PENDING/RUNNING/COMPLETE/ERROR/PAUSED`），
//! 进度是 0..100 的整数。

use crate::api::{data_of, field_str, value_i64};
use crate::files;
use crate::XunleiDrive;
use serde_json::{json, Value};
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
    match phase {
        "PHASE_TYPE_PENDING" => "等待中".to_string(),
        "PHASE_TYPE_RUNNING" => "下载中".to_string(),
        "PHASE_TYPE_COMPLETE" => "已完成".to_string(),
        "PHASE_TYPE_ERROR" => "失败".to_string(),
        "PHASE_TYPE_PAUSED" => "已暂停".to_string(),
        "PHASE_TYPE_DELETED" | "PHASE_TYPE_CANCELLED" => "已删除".to_string(),
        other => wp_core::model::cloud_status_text(other),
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
    let progress_raw = raw
        .get("progress")
        .and_then(|v| v.as_f64())
        .or_else(|| value_i64(raw.get("progress").unwrap_or(&Value::Null)).map(|v| v as f64))
        .unwrap_or(0.0);
    let progress = if progress_raw > 1.0 {
        (progress_raw / 100.0).clamp(0.0, 1.0) as f32
    } else {
        progress_raw.clamp(0.0, 1.0) as f32
    };
    let total = value_i64(raw.get("file_size").unwrap_or(&Value::Null))
        .unwrap_or(0)
        .max(0) as u64;
    let done = ((total as f64) * (progress as f64)) as u64;
    let message = field_str(raw, &["message"]).unwrap_or_default();
    Some(CloudTask {
        id,
        name: field_str(raw, &["name", "file_name", "fileName"]).unwrap_or_default(),
        url: raw
            .get("params")
            .and_then(|p| p.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        status: phase.clone(),
        status_text: phase_text(&phase),
        progress,
        total,
        done,
        created: parse_time(raw.get("created_time").or_else(|| raw.get("createdTime"))),
        save_path: "/".to_string(),
        error: if phase.contains("ERROR") { message } else { String::new() },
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
        page_token = field_str(root, &["next_page_token", "nextPageToken"]).unwrap_or_default();
        if page_token.is_empty() {
            break;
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
        assert_eq!(t.status_text, "下载中");
        assert!((t.progress - 0.5).abs() < 0.001);
        assert_eq!(t.done, 500);
    }
}
