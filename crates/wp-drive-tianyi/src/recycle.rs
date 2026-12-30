//! 天翼云盘回收站。
//!
//! * 列表：`GET /api/portal/listRecycleBinFilesV3.action?pageNum=N&pageSize=30&iconOption=1&family=false`
//!   → `{res_code:0, count, fileList:[...], folderList:[...]}`；条目字段是 `id`/`name`/
//!   `pathStr`/`lastOpTime`（与文件列表不同，**不是** `fileListAO`）；
//! * 恢复：`POST /portal/createBatchTask.action` `{type:"RESTORE", taskInfos}`；
//! * 彻底删除：`type:"CLEAR_RECYCLE"` + `taskInfos`；清空回收站：`type:"EMPTY_RECYCLE"`（无 taskInfos）；
//! * 轮询 `GET /portal/checkBatchTask.action?taskId=&type=`，`taskStatus=4` 完成、`-1` 失败、`2` 冲突。
//!
//! 真机已验证：列表、恢复、彻底删除、清空（用 `tianyi_e2e_*` 测试目录，未碰用户条目）。
//! 恢复/彻底删除前会先查回收站列表把 `id → (name, isFolder)` 补齐，再提交任务。

use crate::api::vstr;
use crate::files::parse_time;
use crate::TianyiDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::Result;

/// 回收站一页（`pageSize=30`）。
async fn list_page(drive: &TianyiDrive, page: u32, page_size: u32) -> Result<(Vec<RecycleEntry>, u64)> {
    let v = drive
        .api
        .get(
            "/portal/listRecycleBinFilesV3.action",
            &[
                ("pageNum", page.to_string()),
                ("pageSize", page_size.to_string()),
                ("iconOption", "1".to_string()),
                ("family", "false".to_string()),
            ],
        )
        .await?;
    Ok(parse_recycle_payload(&v))
}

/// 解析回收站响应（顶层 `fileList` / `folderList` / `count`）。
pub(crate) fn parse_recycle_payload(v: &Value) -> (Vec<RecycleEntry>, u64) {
    let mut out = Vec::new();
    let mut push = |item: &Value, is_dir: bool| {
        let id = {
            let a = vstr(item.get("id"));
            if a.is_empty() {
                vstr(item.get("fileId"))
            } else {
                a
            }
        };
        let name = {
            let a = vstr(item.get("name"));
            if a.is_empty() {
                vstr(item.get("fileName"))
            } else {
                a
            }
        };
        let path_str = vstr(item.get("pathStr"));
        let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
        out.push(RecycleEntry {
            id,
            name,
            path: path_str.clone(),
            is_dir,
            size,
            deleted_at: parse_time(&vstr(item.get("lastOpTime"))),
            original_path: path_str,
        });
    };
    if let Some(arr) = v.get("folderList").and_then(Value::as_array) {
        for it in arr {
            push(it, true);
        }
    }
    if let Some(arr) = v.get("fileList").and_then(Value::as_array) {
        for it in arr {
            push(it, false);
        }
    }
    let count = v.get("count").and_then(Value::as_u64).unwrap_or(0);
    (out, count)
}

/// 回收站全部条目（自动翻页，上限 50 页）。
pub(crate) async fn list(drive: &TianyiDrive) -> Result<Vec<RecycleEntry>> {
    let page_size: u32 = 30;
    let mut all: Vec<RecycleEntry> = Vec::new();
    for page in 1..=50u32 {
        let (mut items, count) = list_page(drive, page, page_size).await?;
        let got = items.len();
        all.append(&mut items);
        if got == 0 || got < page_size as usize || (count > 0 && all.len() as u64 >= count) {
            break;
        }
    }
    Ok(all)
}

/// 由回收站条目构造 `taskInfos` JSON；返回 `(task_infos_json, 未找到的 id 列表)`。
pub(crate) fn build_task_infos(
    items: &[RecycleEntry],
    ids: &[String],
) -> (String, Vec<String>) {
    let mut infos: Vec<Value> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for id in ids {
        match items.iter().find(|e| e.id == *id) {
            Some(e) => infos.push(json!({
                "fileId": e.id,
                "fileName": e.name,
                "isFolder": if e.is_dir { 1 } else { 0 }
            })),
            None => missing.push(id.clone()),
        }
    }
    (serde_json::to_string(&infos).unwrap_or_else(|_| "[]".to_string()), missing)
}

fn report_from_batch(rep: &mut OpReport, v: &Value, submitted: usize) {
    let ok = v.get("successedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    let failed = v.get("failedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    rep.ok += ok.min(submitted);
    rep.failed += failed;
    if failed > 0 {
        rep.errors.push(format!("天翼云盘回收站任务有 {failed} 项失败"));
    }
    if ok + failed < submitted {
        rep.errors.push(format!(
            "天翼云盘回收站任务返回成功 {ok} / 失败 {failed}，共提交 {submitted} 项"
        ));
    }
}

async fn run_task(
    drive: &TianyiDrive,
    ids: &[String],
    task_type: &str,
) -> Result<OpReport> {
    let mut rep = OpReport::default();
    if ids.is_empty() {
        return Ok(rep);
    }
    let items = list(drive).await?;
    let (ti, missing) = build_task_infos(&items, ids);
    for m in missing {
        rep.fail(format!("回收站中未找到条目 {m}（可能已恢复/已彻底删除）"));
    }
    let submitted = ids.len() - rep.failed;
    if submitted == 0 {
        return Ok(rep);
    }
    let v = drive
        .api
        .batch_run(task_type, Some(&ti), None, None)
        .await?;
    report_from_batch(&mut rep, &v, submitted);
    Ok(rep)
}

/// 从回收站恢复。
pub(crate) async fn restore(drive: &TianyiDrive, ids: &[String]) -> Result<OpReport> {
    let rep = run_task(drive, ids, "RESTORE").await?;
    drive.clear_cache();
    Ok(rep)
}

/// 从回收站彻底删除（不可恢复）。
pub(crate) async fn delete(drive: &TianyiDrive, ids: &[String]) -> Result<OpReport> {
    let rep = run_task(drive, ids, "CLEAR_RECYCLE").await?;
    Ok(rep)
}

/// 清空回收站（`EMPTY_RECYCLE`，无 taskInfos）。
///
/// 注意：这会把回收站里**所有**条目（含用户自有）彻底删除，只能由用户显式触发；
/// 适配器的 E2E 测试只在回收站里仅有 `tianyi_e2e_*` 条目时才会调用。
pub(crate) async fn clear(drive: &TianyiDrive) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let before = list(drive).await?.len();
    let v = drive.api.batch_run("EMPTY_RECYCLE", None, None, None).await?;
    let ok = v.get("successedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    let failed = v.get("failedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    rep.ok = if ok > 0 { ok } else { before.saturating_sub(failed) };
    rep.failed = failed;
    if failed > 0 {
        rep.errors.push(format!("天翼云盘清空回收站有 {failed} 项失败"));
    }
    Ok(rep)
}

/// 解析一个任务条目（测试/工具用）：`id → (name, isFolder)`。
#[allow(dead_code)]
pub(crate) fn task_info_ids(ti: &str) -> Vec<(String, String, bool)> {
    let mut out = Vec::new();
    if let Ok(v) = serde_json::from_str::<Value>(ti) {
        if let Some(arr) = v.as_array() {
            for it in arr {
                out.push((
                    vstr(it.get("fileId")),
                    vstr(it.get("fileName")),
                    it.get("isFolder").and_then(Value::as_u64) == Some(1),
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_recycle_payload_fields() {
        let v = json!({
            "res_code": 0,
            "count": 1,
            "fileList": [{"id": "f1", "name": "a.txt", "size": 5, "pathStr": "个人文件/a.txt", "lastOpTime": "2026-12-31 01:00:34"}],
            "folderList": [{"id": "d1", "name": "tianyi_e2e_x", "pathStr": "个人文件/tianyi_e2e_x", "lastOpTime": "2026-12-31 01:00:34"}]
        });
        let (items, count) = parse_recycle_payload(&v);
        assert_eq!(count, 1);
        assert_eq!(items.len(), 2);
        assert!(items[0].is_dir);
        assert_eq!(items[0].id, "d1");
        assert_eq!(items[0].path, "个人文件/tianyi_e2e_x");
        assert_eq!(items[0].original_path, "个人文件/tianyi_e2e_x");
        assert_eq!(items[1].size, 5);
        assert!(!items[1].is_dir);
        assert!(items[1].deleted_at.is_some());
    }

    #[test]
    fn build_task_infos_matches_js_shape() {
        let items = vec![
            RecycleEntry { id: "d1".into(), name: "tianyi_e2e_x".into(), is_dir: true, ..Default::default() },
            RecycleEntry { id: "f1".into(), name: "a.txt".into(), is_dir: false, size: 5, ..Default::default() },
        ];
        let (ti, missing) = build_task_infos(&items, &["d1".into(), "f1".into(), "zzz".into()]);
        assert_eq!(missing, vec!["zzz".to_string()]);
        let v: Value = serde_json::from_str(&ti).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0], json!({"fileId":"d1","fileName":"tianyi_e2e_x","isFolder":1}));
        assert_eq!(arr[1], json!({"fileId":"f1","fileName":"a.txt","isFolder":0}));
    }

    #[test]
    fn report_from_batch_counts() {
        let mut rep = OpReport::default();
        report_from_batch(&mut rep, &json!({"taskStatus":4,"successedCount":2,"failedCount":0}), 2);
        assert_eq!(rep.ok, 2);
        assert_eq!(rep.failed, 0);
        done(&rep);
        let mut rep = OpReport::default();
        report_from_batch(&mut rep, &json!({"taskStatus":4,"successedCount":1,"failedCount":1}), 2);
        assert_eq!(rep.ok, 1);
        assert_eq!(rep.failed, 1);
        assert!(!rep.errors.is_empty());
    }

    fn done(r: &OpReport) {
        assert!(r.is_ok());
    }

    #[test]
    fn task_info_ids_parses() {
        let ids = task_info_ids(r#"[{"fileId":"a","fileName":"x","isFolder":1}]"#);
        assert_eq!(ids, vec![("a".to_string(), "x".to_string(), true)]);
    }

    #[test]
    fn parse_e2e_name_detection() {
        // E2E 清理只认 tianyi_e2e_ 前缀
        let items = vec![
            RecycleEntry { id: "1".into(), name: "tianyi_e2e_abc".into(), ..Default::default() },
            RecycleEntry { id: "2".into(), name: "用户文件".into(), ..Default::default() },
        ];
        let mine: Vec<&RecycleEntry> = items.iter().filter(|e| e.name.starts_with("tianyi_e2e_")).collect();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].id, "1");
    }
}
