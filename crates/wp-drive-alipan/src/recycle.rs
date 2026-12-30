//! 阿里云盘回收站。
//!
//! 路由来自 drive 6.8.12 bundle（`WY` 调用）与真机验证（2026-12-31）：
//!
//! * 列表：`POST /adrive/v2/recyclebin/list`（`{drive_id, limit, order_by:"updated_at",
//!   order_direction:"DESC", marker}`）→ `items[]`（`file_id/name/type/size/trashed_at/...`）。
//!   注意 `order_by` 只接受 `name` / `updated_at`（传 `trashed_at` 会
//!   `400 InvalidParameter.OrderBy`，真机验证）；`trashed_at` 是返回项里的字段；
//! * 恢复：`POST /v2/recyclebin/restore {drive_id, file_id}`（成功 HTTP 204，空响应体）；
//! * 彻底删除：`POST /v3/file/delete {drive_id, file_id}`（成功 HTTP 204；网页端回收站
//!   「彻底删除」走 `/adrive/v4/file/delete` 批量，本适配器逐条调 v3 单条接口）；
//! * 清空：网页端**没有**单独的 clear 接口（bundle 中无 `recyclebin/clear`）——清空 =
//!   「全选 → 彻底删除」。因此 [`clear`] 先列出回收站全部条目，再逐条彻底删除；调用方
//!   （GUI/CLI）需自行做二次确认，E2E 测试**绝不**调用它。
//!
//! 真机验证记录：trash→list→restore→list→trash→list→permanent delete→list 全链路通过
//! （trash/restore/delete 均 204，最终回收站为空；测试只动 `alipan_e2e_*` 前缀数据）。

use crate::api::{vstr, API_BASE};
use crate::files::parse_time;
use crate::AlipanDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::{Error, Result};

const PAGE_LIMIT: u64 = 100;
const MAX_PAGES: usize = 100;

/// 回收站项 → 统一条目。
pub(crate) fn recycle_from_item(item: &Value) -> RecycleEntry {
    let name = vstr(item.get("name"));
    let is_dir = {
        let t = vstr(item.get("type"));
        t == "folder" || t.eq_ignore_ascii_case("folder")
    };
    let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
    let deleted_at = parse_time(&vstr(item.get("trashed_at")))
        .or_else(|| parse_time(&vstr(item.get("deleted_at"))))
        .or_else(|| parse_time(&vstr(item.get("updated_at"))));
    RecycleEntry {
        id: vstr(item.get("file_id")).or_else_nonempty(|| vstr(item.get("fileId"))),
        name: name.clone(),
        path: name,
        is_dir,
        size,
        deleted_at,
        original_path: vstr(item.get("original_path")),
    }
}

trait OrElseNonEmpty {
    fn or_else_nonempty<F: FnOnce() -> String>(self, f: F) -> String;
}
impl OrElseNonEmpty for String {
    fn or_else_nonempty<F: FnOnce() -> String>(self, f: F) -> String {
        if self.trim().is_empty() {
            f()
        } else {
            self
        }
    }
}

/// 拉取回收站全部条目（自动翻页）。
pub(crate) async fn list(drive: &AlipanDrive) -> Result<Vec<RecycleEntry>> {
    drive.ensure_identity().await?;
    let drive_id = drive.api.snapshot().drive_id;
    if drive_id.trim().is_empty() {
        return Err(Error::other("阿里云盘未取到 drive_id，请重新登录"));
    }
    let mut out = Vec::new();
    let mut marker: Option<String> = None;
    for page in 0..MAX_PAGES {
        let mut body = json!({
            "drive_id": drive_id,
            "limit": PAGE_LIMIT,
            "order_by": "updated_at",
            "order_direction": "DESC",
        });
        if let Some(m) = &marker {
            body["marker"] = json!(m);
        }
        let data = drive
            .api
            .post(&format!("{API_BASE}/adrive/v2/recyclebin/list"), &body)
            .await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let e = recycle_from_item(it);
            if !e.id.is_empty() {
                out.push(e);
            }
        }
        let next = vstr(data.get("next_marker"));
        if next.is_empty() || empty {
            break;
        }
        marker = Some(next);
        if page + 1 == MAX_PAGES {
            break;
        }
    }
    Ok(out)
}

/// 从回收站恢复（逐条）。
pub(crate) async fn restore(drive: &AlipanDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Ok(OpReport::default());
    }
    drive.ensure_identity().await?;
    let drive_id = drive.api.snapshot().drive_id;
    let mut report = OpReport::default();
    for id in ids {
        if id.trim().is_empty() {
            report.fail("空条目 id");
            continue;
        }
        let body = json!({"drive_id": drive_id, "file_id": id});
        match drive
            .api
            .post(&format!("{API_BASE}/v2/recyclebin/restore"), &body)
            .await
        {
            Ok(_) => report.success(),
            Err(e) => report.fail(format!("{id}：{e}")),
        }
    }
    drive.clear_cache();
    Ok(report)
}

/// 从回收站彻底删除（逐条，`/v3/file/delete`）。
pub(crate) async fn delete(drive: &AlipanDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Ok(OpReport::default());
    }
    drive.ensure_identity().await?;
    let drive_id = drive.api.snapshot().drive_id;
    let mut report = OpReport::default();
    for id in ids {
        if id.trim().is_empty() {
            report.fail("空条目 id");
            continue;
        }
        let body = json!({"drive_id": drive_id, "file_id": id});
        match drive
            .api
            .post(&format!("{API_BASE}/v3/file/delete"), &body)
            .await
        {
            Ok(_) => report.success(),
            Err(e) => report.fail(format!("{id}：{e}")),
        }
    }
    drive.clear_cache();
    Ok(report)
}

/// 清空回收站：列出全部条目后逐条彻底删除（网页端无独立 clear 接口）。
///
/// **危险操作**：会永久删除回收站里的所有条目；GUI/CLI 需二次确认，E2E 不调用。
pub(crate) async fn clear(drive: &AlipanDrive) -> Result<OpReport> {
    let items = list(drive).await?;
    let ids: Vec<String> = items.into_iter().map(|r| r.id).collect();
    if ids.is_empty() {
        return Ok(OpReport::default());
    }
    delete(drive, &ids).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recycle_from_item_file_and_folder() {
        let f = json!({"file_id":"F1","name":"a.txt","type":"file","size":12,"trashed_at":"2026-12-30T10:00:00Z","parent_file_id":"root"});
        let e = recycle_from_item(&f);
        assert_eq!(e.id, "F1");
        assert_eq!(e.name, "a.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 12);
        assert_eq!(e.deleted_at, Some(1798624800));
        assert_eq!(e.original_path, "");
        let d = json!({"file_id":"D1","name":"dir","type":"folder","size":0,"trashed_at":"2026-12-30T10:00:00+08:00"});
        let e = recycle_from_item(&d);
        assert!(e.is_dir);
        assert_eq!(e.id, "D1");
        assert_eq!(e.deleted_at, Some(1798596000));
    }

    #[test]
    fn recycle_from_item_fallbacks() {
        let x = json!({"fileId":"F2","name":"b.bin","type":"folder","updated_at":"2026-01-01T00:00:00Z"});
        let e = recycle_from_item(&x);
        assert_eq!(e.id, "F2");
        assert!(e.is_dir);
        assert!(e.deleted_at.is_some());
        let y = json!({"name":"noid"});
        let e = recycle_from_item(&y);
        assert!(e.id.is_empty());
    }

    #[test]
    fn empty_id_lists_return_empty_report() {
        let dir = std::env::temp_dir().join(format!(
            "wp-alipan-recycle-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let drive = crate::create(wp_drive::DriveInit {
            id: "alipan".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let rep = rt.block_on(drive.recycle_restore(&[])).unwrap();
        assert_eq!(rep.ok, 0);
        assert_eq!(rep.failed, 0);
        let rep = rt.block_on(drive.recycle_delete(&[])).unwrap();
        assert_eq!(rep.ok, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
