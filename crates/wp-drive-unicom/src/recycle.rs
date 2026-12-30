//! 联通云盘回收站。
//!
//! * 列表：`QueryRecycleData {pageNo(1 起), pageSize:100, sortRule:0}` → `DATA` 数组，
//!   条目 `deleteNo`（回收站记录 id，恢复/删除都传它）、`name`、`fileSize`、
//!   `type`（"1" 文件 / "0" 目录）、`deleteTime`、`keepDays`；
//! * 恢复：`ReductionRecycleData {deleteNos:[...]}`；
//! * 彻底删除：`DeleteRecycleData {deleteNos:[...]}`；
//! * 清空：`EmptyRecycleData {clientId}`。

use crate::api::{field_str, value_i64, value_u64, CLIENT_ID};
use crate::files::parse_time;
use crate::UnicomDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::Result;

/// 每页条数。实测同秒删除的记录分页没有稳定 tiebreaker（会跨页重复），
/// 因此用较大 pageSize + 按 `deleteNo` 去重。
const PAGE_SIZE: u64 = 100;

pub(crate) fn entry_from_value(v: &Value) -> RecycleEntry {
    let delete_no = field_str(v, &["deleteNo", "fid", "id"]).unwrap_or_default();
    let name = field_str(v, &["name", "fileName"]).unwrap_or_else(|| "(未命名)".into());
    let typ = value_i64(v, &["type"]).unwrap_or(1);
    let is_dir = typ == 0;
    let size = if is_dir {
        0
    } else {
        value_u64(v, &["fileSize", "size"]).unwrap_or(0)
    };
    let deleted_at = parse_time(&field_str(v, &["deleteTime"]).unwrap_or_default());
    RecycleEntry {
        id: delete_no,
        name,
        path: String::new(),
        is_dir,
        size,
        deleted_at,
        original_path: String::new(),
    }
}

pub(crate) async fn list(drive: &UnicomDrive) -> Result<Vec<RecycleEntry>> {
    let mut out = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut page = 1u64;
    loop {
        let data = drive
            .api
            .call_token(
                "QueryRecycleData",
                json!({
                    "pageNo": page,
                    "pageSize": PAGE_SIZE,
                    "sortRule": 0,
                    "clientId": CLIENT_ID,
                }),
            )
            .await?;
        let arr = data.as_array().cloned().unwrap_or_default();
        let n = arr.len();
        for it in &arr {
            let e = entry_from_value(it);
            // 同秒删除可能跨页重复：按 deleteNo 去重（没有 id 的条目保留）。
            if !e.id.is_empty() && !seen.insert(e.id.clone()) {
                continue;
            }
            out.push(e);
        }
        if n < PAGE_SIZE as usize {
            break;
        }
        page += 1;
        if page > 500 {
            break;
        }
    }
    Ok(out)
}

/// 批量恢复。
pub(crate) async fn restore(drive: &UnicomDrive, ids: &[String]) -> Result<OpReport> {
    batch_op(drive, ids, "ReductionRecycleData", "恢复").await
}

/// 批量彻底删除。
pub(crate) async fn delete(drive: &UnicomDrive, ids: &[String]) -> Result<OpReport> {
    batch_op(drive, ids, "DeleteRecycleData", "彻底删除").await
}

async fn batch_op(
    drive: &UnicomDrive,
    ids: &[String],
    method: &str,
    label: &str,
) -> Result<OpReport> {
    let mut report = OpReport::default();
    if ids.is_empty() {
        return Ok(report);
    }
    let params = json!({ "deleteNos": ids, "clientId": CLIENT_ID });
    match drive.api.call_token(method, params).await {
        Ok(_) => {
            report.ok = ids.len();
            drive.clear_cache();
            return Ok(report);
        }
        Err(batch_err) => {
            // 批量失败时逐条重试，尽量给出准确的成功/失败明细。
            for id in ids {
                let one = json!({ "deleteNos": [id], "clientId": CLIENT_ID });
                match drive.api.call_token(method, one).await {
                    Ok(_) => report.success(),
                    Err(e) => report.fail(format!("{label} {id} 失败：{e}")),
                }
            }
            if report.ok == 0 {
                // 全部失败时把批量错误也带上，便于排查（如登录失效）。
                if report.errors.is_empty() {
                    report.fail(format!("{label}失败：{batch_err}"));
                }
            } else {
                drive.clear_cache();
            }
        }
    }
    Ok(report)
}

pub(crate) async fn clear(drive: &UnicomDrive) -> Result<OpReport> {
    let mut report = OpReport::default();
    let items = list(drive).await?;
    if items.is_empty() {
        return Ok(report);
    }
    match drive
        .api
        .call_token("EmptyRecycleData", json!({ "clientId": CLIENT_ID }))
        .await
    {
        Ok(_) => {
            report.ok = items.len();
            drive.clear_cache();
        }
        Err(e) => report.fail(format!("清空回收站失败：{e}")),
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn map_recycle_entry() {
        let v = json!({
            "deleteNo":"107f30e8b9d74007883a313422afdd34",
            "deleteTime":"20261230232038","fid":"f7a1","fileSize":37,
            "name":"wo_cap3_renamed.txt","type":"1","keepDays":7,
            "id":"f7a1","fileType":"4"
        });
        let e = entry_from_value(&v);
        assert_eq!(e.id, "107f30e8b9d74007883a313422afdd34");
        assert_eq!(e.name, "wo_cap3_renamed.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 37);
        assert_eq!(e.deleted_at, Some(1798644038));
    }

    #[test]
    fn map_recycle_dir() {
        let v = json!({"deleteNo":"d1","name":"dir","type":"0","fileSize":0});
        let e = entry_from_value(&v);
        assert!(e.is_dir);
        assert_eq!(e.size, 0);
    }
}
