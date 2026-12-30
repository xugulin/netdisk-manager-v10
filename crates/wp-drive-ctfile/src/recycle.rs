//! 城通网盘回收站。
//!
//! * 列表：`/home/file/trash/list {workspace_id, location:"workspace", orderby:"recent", start, pagesize}`
//!   → `data.results[]`（`fid`/`name`/`ext`/`size`/`deleted_at`/`days_remaining`/`can_restore`…）；
//! * 恢复：`/home/file/trash/restore {workspace_id, ids}`（后台 job）；
//! * 彻底删除：`/home/file/trash/delete {workspace_id, ids, confirm:1}`（后台 job）；
//! * 清空：`/home/file/trash/empty {workspace_id, confirm:1}`（后台 job，**清空全部**）。
//!
//! 注意：`trash/empty` 会清空账号回收站里的**全部**条目（含用户自己的），适配器如实提供，
//! 但 E2E/自动化测试绝不调用；E2E 只按自己创建条目的 `fid` 精确彻底删除。

use crate::api::{vint, vstr, vuint};
use crate::files;
use crate::CtfileDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::{Error, Result};

/// 回收站条目映射。
pub(crate) fn map_recycle_item(item: &Value) -> RecycleEntry {
    let fid = vstr(item.get("fid"));
    let name = vstr(item.get("name"));
    let ext = vstr(item.get("ext"));
    let is_dir = ext.eq_ignore_ascii_case("folder") || fid.starts_with('d');
    let deleted = {
        let a = vint(item.get("deleted_at"));
        if a > 0 {
            a
        } else {
            vint(item.get("date"))
        }
    };
    RecycleEntry {
        id: fid,
        name: name.clone(),
        // 回收站列表不返回原路径；留空，由调用方按名字展示。
        path: String::new(),
        is_dir,
        size: if is_dir { 0 } else { vuint(item.get("size")) },
        deleted_at: if deleted > 0 { Some(deleted) } else { None },
        original_path: String::new(),
    }
}

/// 回收站列表（自动翻页）。
pub(crate) async fn list(drive: &CtfileDrive) -> Result<Vec<RecycleEntry>> {
    let ws = files::workspace_id(drive).await?;
    let mut out: Vec<RecycleEntry> = Vec::new();
    let mut start = 0u64;
    let mut guard = 0u32;
    loop {
        let root = drive
            .api
            .post(
                "/home/file/trash/list",
                &json!({
                    "workspace_id": ws,
                    "location": "workspace",
                    "start": start,
                    "pagesize": 100,
                    "orderby": "recent",
                }),
            )
            .await?;
        let results = root
            .pointer("/data/results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if results.is_empty() {
            break;
        }
        let n = results.len() as u64;
        out.extend(results.iter().map(map_recycle_item));
        start += n;
        let total = vuint(root.pointer("/data/totalNum"));
        guard += 1;
        if start >= total || n < 100 || guard >= 100 {
            break;
        }
    }
    Ok(out)
}

/// 校验并归一化要操作的 id 列表（空 → 错误）。
fn check_ids(ids: &[String]) -> Result<Vec<String>> {
    let out: Vec<String> = ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if out.is_empty() {
        return Err(Error::other("城通回收站操作：未指定条目 id"));
    }
    for id in &out {
        if id.contains(',') || id.contains(' ') {
            return Err(Error::other(format!("城通回收站操作：非法 id `{id}`")));
        }
    }
    Ok(out)
}

/// 恢复回收站条目。
pub(crate) async fn restore(drive: &CtfileDrive, ids: &[String]) -> Result<OpReport> {
    let ids = check_ids(ids)?;
    let ws = files::workspace_id(drive).await?;
    let mut rep = OpReport::default();
    for chunk in ids.chunks(100) {
        let r = files::run_write_op(
            drive,
            "/home/file/trash/restore",
            json!({"workspace_id": ws, "ids": chunk.join(",")}),
            chunk.len(),
        )
        .await?;
        rep.ok += r.ok;
        rep.failed += r.failed;
        rep.errors.extend(r.errors);
    }
    drive.clear_cache();
    Ok(rep)
}

/// 彻底删除回收站条目（`confirm:1`）。
pub(crate) async fn purge(drive: &CtfileDrive, ids: &[String]) -> Result<OpReport> {
    let ids = check_ids(ids)?;
    let ws = files::workspace_id(drive).await?;
    let mut rep = OpReport::default();
    for chunk in ids.chunks(100) {
        let r = files::run_write_op(
            drive,
            "/home/file/trash/delete",
            json!({"workspace_id": ws, "ids": chunk.join(","), "confirm": 1}),
            chunk.len(),
        )
        .await?;
        rep.ok += r.ok;
        rep.failed += r.failed;
        rep.errors.extend(r.errors);
    }
    drive.clear_cache();
    Ok(rep)
}

/// 清空回收站（**会清空全部条目**，自动化测试不要调用）。
pub(crate) async fn clear(drive: &CtfileDrive) -> Result<OpReport> {
    let ws = files::workspace_id(drive).await?;
    // 先取当前条数，仅用于报告 ok 数（不用于删除范围）。
    let count = list(drive).await.map(|v| v.len()).unwrap_or(0);
    let mut rep = files::run_write_op(
        drive,
        "/home/file/trash/empty",
        json!({"workspace_id": ws, "confirm": 1}),
        count,
    )
    .await?;
    if rep.ok == 0 && rep.failed == 0 && count == 0 {
        rep.ok = 0;
    }
    drive.clear_cache();
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_recycle_item_file() {
        let v = json!({
            "fid":"f17569924632005","name":"a.txt","ext":"txt","size":1150,
            "deleted_at":1798649730,"date":1798649730,"days_remaining":5,"can_restore":true,
            "in_recycle":1,"folder_id":"d0"
        });
        let e = map_recycle_item(&v);
        assert_eq!(e.id, "f17569924632005");
        assert_eq!(e.name, "a.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 1150);
        assert_eq!(e.deleted_at, Some(1798649730));
        assert!(e.path.is_empty());
        assert!(e.original_path.is_empty());
    }

    #[test]
    fn map_recycle_item_folder() {
        let v = json!({"fid":"d170380272","name":"dir","ext":"folder","size":0,"date":1});
        let e = map_recycle_item(&v);
        assert!(e.is_dir);
        assert_eq!(e.size, 0);
        assert_eq!(e.deleted_at, Some(1));
    }

    #[test]
    fn map_recycle_item_missing_times() {
        let v = json!({"fid":"f1","name":"x","ext":"bin","size":5});
        let e = map_recycle_item(&v);
        assert_eq!(e.deleted_at, None);
        assert!(!e.is_dir);
    }

    #[test]
    fn check_ids_rejects_empty_and_commas() {
        assert!(check_ids(&[]).is_err());
        assert!(check_ids(&["  ".into()]).is_err());
        assert!(check_ids(&["f1,d2".into()]).is_err());
        assert!(check_ids(&["f 1".into()]).is_err());
        assert_eq!(check_ids(&[" f1 ".into(), "d2".into()]).unwrap(), vec!["f1".to_string(), "d2".to_string()]);
    }

    #[test]
    fn check_ids_dedup_not_needed_but_keeps_order() {
        let ids = check_ids(&["d2".into(), "f1".into()]).unwrap();
        assert_eq!(ids, vec!["d2".to_string(), "f1".to_string()]);
    }
}
