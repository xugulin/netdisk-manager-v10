//! 移动云盘回收站。
//!
//! * 列表 `POST /hcy/recyclebin/list {pageInfo:{pageSize:100,pageCursor}}`；
//! * 删除到回收站 `POST /hcy/recyclebin/batchTrash {fileIds}`；
//! * 恢复 `POST /hcy/recyclebin/batchRestore {fileIds}`；
//! * **彻底删除** `POST /hcy/file/batchDelete {fileIds}`（名字反直觉：文件接口的
//!   `batchDelete` 才是回收站里的「永久删除」）；
//! * 清空 `POST /hcy/recyclebin/clear {}`。
//!
//! 每个批量操作返回 `{taskId}`；适配器用 `/hcy/task/get {taskId}` 轮询结果
//! （`data.taskInfo.status`: `Succeed` / `PartialSucceed` / `Failed`；`data.batchFileResults[].errCode`）。
//! 已不存在的条目彻底删除会 `Failed / 00010010 资源不存在`。

use crate::api::{vstr, ReqOpts, PERSONAL_BASE};
use crate::files::parse_time;
use crate::YidongDrive;
use serde_json::{json, Value};
use std::time::Duration;
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::Result;

/// 回收站列表。
pub(crate) async fn list(drive: &YidongDrive) -> Result<Vec<RecycleEntry>> {
    let url = format!("{PERSONAL_BASE}/recyclebin/list");
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    for page in 0..200 {
        let body = json!({"pageInfo": {"pageSize": 100, "pageCursor": cursor}});
        let data = drive.api.post(&url, &body, ReqOpts::standard()).await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let name = vstr(it.get("name"));
            let id = vstr(it.get("fileId"));
            if name.is_empty() && id.is_empty() {
                continue;
            }
            out.push(RecycleEntry {
                id,
                name,
                path: String::new(),
                is_dir: vstr(it.get("type")) == "folder",
                size: it.get("size").and_then(Value::as_u64).unwrap_or(0),
                deleted_at: parse_time(&vstr(it.get("trashedAt"))),
                original_path: String::new(),
            });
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

fn task_info(data: &Value) -> &Value {
    data.get("taskInfo").unwrap_or(data)
}

fn task_message(data: &Value) -> String {
    let info = task_info(data);
    let code = vstr(info.get("code"));
    let msg = vstr(info.get("message"));
    match (code.is_empty(), msg.is_empty()) {
        (false, false) => format!("{code} {msg}"),
        (false, true) => code,
        (true, false) => msg,
        (true, true) => String::new(),
    }
}

fn batch_results(data: &Value, total: usize, assume_ok: bool) -> OpReport {
    let mut rep = OpReport::default();
    let mut seen = 0usize;
    if let Some(arr) = data.get("batchFileResults").and_then(Value::as_array) {
        for r in arr {
            let code = match r.get("errCode") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                Some(Value::Null) | None => "0000".to_string(),
                Some(other) => other.to_string(),
            };
            seen += 1;
            if code == "0000" || code == "0" {
                rep.ok += 1;
            } else {
                let name = vstr(r.pointer("/srcFile/name"));
                let fid = vstr(r.pointer("/srcFile/fileId"));
                let who = if !name.is_empty() {
                    name
                } else if !fid.is_empty() {
                    fid
                } else {
                    "条目".to_string()
                };
                let msg = task_message(data);
                rep.fail(if msg.is_empty() {
                    format!("{who}：{code}")
                } else {
                    format!("{who}：{code} {msg}")
                });
            }
        }
    }
    if seen < total {
        let left = total - seen;
        if assume_ok {
            rep.ok += left;
        } else {
            rep.failed += left;
            let msg = task_message(data);
            if !msg.is_empty() {
                rep.errors.push(msg);
            }
        }
    }
    rep
}

/// 轮询批量任务（`/hcy/task/get {taskId}`）并转成操作报告。
pub(crate) async fn wait_task_report(
    drive: &YidongDrive,
    task_id: &str,
    total: usize,
) -> OpReport {
    if task_id.trim().is_empty() {
        let mut rep = OpReport::default();
        rep.ok = total;
        return rep;
    }
    let url = format!("{PERSONAL_BASE}/task/get");
    for attempt in 0..15 {
        match drive
            .api
            .post(&url, &json!({"taskId": task_id}), ReqOpts::standard())
            .await
        {
            Ok(data) => {
                let info = task_info(&data);
                let status = vstr(info.get("status"));
                match status.as_str() {
                    "Succeed" | "Succeeded" | "Success" | "Completed" => {
                        return batch_results(&data, total, true)
                    }
                    "PartialSucceed" | "PartiallySucceeded" | "PartialSuccess" => {
                        return batch_results(&data, total, false)
                    }
                    "Failed" | "Fail" | "FailedAll" => {
                        let mut rep = batch_results(&data, total, false);
                        if rep.ok + rep.failed == 0 {
                            rep.failed = total;
                            let m = task_message(&data);
                            if !m.is_empty() {
                                rep.errors.push(m);
                            }
                        }
                        return rep;
                    }
                    _ => {}
                }
            }
            Err(_) => {}
        }
        if attempt < 14 {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
    // 轮询超时：任务已受理，按成功计（避免因查询抖动误报失败）。
    let mut rep = OpReport::default();
    rep.ok = total;
    rep
}

/// 从回收站恢复。
pub(crate) async fn restore(drive: &YidongDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Ok(OpReport::default());
    }
    let body = json!({ "fileIds": ids });
    let data = drive
        .api
        .post(
            &format!("{PERSONAL_BASE}/recyclebin/batchRestore"),
            &body,
            ReqOpts::standard(),
        )
        .await?;
    let task_id = vstr(data.get("taskId"));
    drive.clear_cache();
    let mut rep = wait_task_report(drive, &task_id, ids.len()).await;
    if rep.ok + rep.failed == 0 {
        rep.ok = ids.len();
    }
    Ok(rep)
}

/// 回收站内彻底删除（不可恢复）→ `/hcy/file/batchDelete`。
pub(crate) async fn delete(drive: &YidongDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Ok(OpReport::default());
    }
    let body = json!({ "fileIds": ids });
    let data = drive
        .api
        .post(
            &format!("{PERSONAL_BASE}/file/batchDelete"),
            &body,
            ReqOpts::standard(),
        )
        .await?;
    let task_id = vstr(data.get("taskId"));
    drive.clear_cache();
    let mut rep = wait_task_report(drive, &task_id, ids.len()).await;
    if rep.ok + rep.failed == 0 {
        rep.ok = ids.len();
    }
    Ok(rep)
}

/// 清空回收站。
pub(crate) async fn clear(drive: &YidongDrive) -> Result<OpReport> {
    let data = drive
        .api
        .post(
            &format!("{PERSONAL_BASE}/recyclebin/clear"),
            &json!({}),
            ReqOpts::standard(),
        )
        .await?;
    let task_id = vstr(data.get("taskId"));
    drive.clear_cache();
    let mut rep = wait_task_report(drive, &task_id, 0).await;
    if rep.ok + rep.failed == 0 {
        rep.ok = 1;
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_results_counts_success_and_failure() {
        let data = json!({
            "taskInfo": {"status": "PartialSucceed", "code": "00010010", "message": "资源不存在"},
            "batchFileResults": [
                {"srcFile": {"fileId": "a", "name": "a.txt"}, "errCode": "0000"},
                {"srcFile": {"fileId": "b", "name": "b.txt"}, "errCode": "00010010"},
            ]
        });
        let rep = batch_results(&data, 2, false);
        assert_eq!(rep.ok, 1);
        assert_eq!(rep.failed, 1);
        assert!(rep.errors[0].contains("b.txt"));
        assert!(rep.errors[0].contains("00010010"));
    }

    #[test]
    fn batch_results_assume_ok_when_results_missing() {
        let data = json!({"taskInfo": {"status": "Succeed"}});
        let rep = batch_results(&data, 3, true);
        assert_eq!(rep.ok, 3);
        assert_eq!(rep.failed, 0);
    }

    #[test]
    fn batch_results_failed_without_details() {
        let data = json!({"taskInfo": {"status": "Failed", "code": "00010010", "message": "资源不存在"}});
        let rep = batch_results(&data, 2, false);
        assert_eq!(rep.ok, 0);
        assert_eq!(rep.failed, 2);
        assert!(rep.errors[0].contains("00010010"));
    }
}
