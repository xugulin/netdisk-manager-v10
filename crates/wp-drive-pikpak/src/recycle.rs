//! PikPak 回收站。
//!
//! 真机验证（2026-12-31）：
//!
//! * 列表：`GET /drive/v1/files?parent_id=*&filters={"trashed":{"eq":true},"phase":{"eq":"PHASE_TYPE_COMPLETE"}}`
//!   → `files[]`（条目 `trashed=true`、`delete_time` 为删除时间）；
//! * 恢复：`POST /drive/v1/files:batchUntrash {"ids":[…]}`；
//! * 彻底删除：`POST /drive/v1/files:batchDelete {"ids":[…]}`；
//! * 清空：`PATCH /drive/v1/files/trash:empty`（空回收站时返回 `{"task_id":""}`）。
//!
//! 说明：PikPak 服务端对「彻底删除/清空」是异步任务；真机观察到刚删完的条目在回收站列表
//! 可能短暂延迟，随后消失。适配器只按 id 操作，**不会**按名字猜测删除。

use crate::api::vstr;
use crate::files;
use crate::PikPakDrive;
use serde_json::json;
use std::collections::HashMap;
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::{Error, Result};

/// 回收站条目 → `RecycleEntry`（`original_path` 用目录索引回填；未知留空不伪造）。
pub(crate) fn recycle_entry(item: &serde_json::Value, parent_path: Option<&str>) -> RecycleEntry {
    let name = vstr(item.get("name"));
    let is_dir = files::is_folder(item);
    let size = vstr(item.get("size")).parse::<u64>().unwrap_or(0);
    let deleted_at = files::parse_time(&vstr(item.get("delete_time")))
        .or_else(|| files::parse_time(&vstr(item.get("modified_time"))));
    let original_path = parent_path
        .map(|p| wp_core::util::join_path(p, &name))
        .unwrap_or_default();
    RecycleEntry {
        id: vstr(item.get("id")),
        name,
        path: original_path.clone(),
        is_dir,
        size: if is_dir { 0 } else { size },
        deleted_at,
        original_path,
    }
}

/// 回收站列表。
pub(crate) async fn list(drive: &PikPakDrive) -> Result<Vec<RecycleEntry>> {
    let filters = files::trash_filters();
    let items = files::list_global(drive, &filters, 20).await?;
    // 回填原路径：建目录索引（回收站条目的 parent_id 指向原目录）
    let need_index = items.iter().any(|it| {
        let pid = vstr(it.get("parent_id"));
        !pid.is_empty() && drive.cache_path_of_id(&pid).is_none()
    });
    let index: HashMap<String, String> = if need_index {
        files::build_dir_index(drive, 400, 4000).await
    } else {
        HashMap::new()
    };
    let mut out = Vec::with_capacity(items.len());
    for it in &items {
        let pid = vstr(it.get("parent_id"));
        let pp = files::parent_path_of(drive, &pid, &index);
        out.push(recycle_entry(it, pp.as_deref()));
    }
    Ok(out)
}

/// 批量恢复。
pub(crate) async fn restore(drive: &PikPakDrive, ids: &[String]) -> Result<OpReport> {
    batch(drive, "/files:batchUntrash", ids, "恢复").await
}

/// 批量彻底删除。
pub(crate) async fn delete(drive: &PikPakDrive, ids: &[String]) -> Result<OpReport> {
    batch(drive, "/files:batchDelete", ids, "彻底删除").await
}

async fn batch(drive: &PikPakDrive, path: &str, ids: &[String], verb: &str) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let ids: Vec<String> = ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if ids.is_empty() {
        return Err(Error::other(format!("PikPak 回收站{verb}：缺少条目 id")));
    }
    match drive.api.drive_post(path, &json!({"ids": ids})).await {
        Ok(_) => {
            rep.ok += ids.len();
            drive.clear_cache();
        }
        Err(e) => {
            for _ in 0..ids.len() {
                rep.fail(format!("回收站{verb}失败：{e}"));
            }
        }
    }
    Ok(rep)
}

/// 清空回收站（`PATCH /drive/v1/files/trash:empty`）。
///
/// 注意：这是不可恢复操作；`Drive::recycle_clear` 由用户显式触发，测试中不要随意调用。
pub(crate) async fn clear(drive: &PikPakDrive) -> Result<OpReport> {
    let mut rep = OpReport::default();
    match drive
        .api
        .drive_patch("/files/trash:empty", &json!({}))
        .await
    {
        Ok(_) => {
            rep.ok += 1;
            drive.clear_cache();
        }
        Err(e) => rep.fail(format!("清空回收站失败：{e}")),
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycle_entry_maps_fields() {
        let it = serde_json::json!({
            "kind": "drive#folder", "id": "VPA6trash1", "parent_id": "",
            "name": "pikpak_e2e_probe_0c1ed_r", "size": "0",
            "trashed": true, "delete_time": "2027-01-15T01:01:08.232+08:00",
            "modified_time": "2026-12-31T00:54:10.565+08:00"
        });
        let e = recycle_entry(&it, Some("/"));
        assert_eq!(e.id, "VPA6trash1");
        assert_eq!(e.name, "pikpak_e2e_probe_0c1ed_r");
        assert!(e.is_dir);
        assert_eq!(e.size, 0);
        assert_eq!(e.original_path, "/pikpak_e2e_probe_0c1ed_r");
        assert_eq!(e.path, "/pikpak_e2e_probe_0c1ed_r");
        // delete_time 优先于 modified_time
        assert_eq!(e.deleted_at, Some(1799946068));
    }

    #[test]
    fn recycle_entry_file_without_parent_path() {
        let it = serde_json::json!({
            "kind": "drive#file", "id": "F1", "name": "a.txt", "size": "26",
            "trashed": true, "delete_time": "2026-12-31T00:57:45.791+08:00"
        });
        let e = recycle_entry(&it, None);
        assert!(!e.is_dir);
        assert_eq!(e.size, 26);
        assert_eq!(e.original_path, "");
        assert_eq!(e.path, "");
        assert_eq!(e.deleted_at, Some(1798649865));
    }
}
