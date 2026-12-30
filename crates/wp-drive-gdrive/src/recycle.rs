//! 谷歌云盘回收站（Drive 的“回收站”= 已移入回收站的 `trashed` 文件，默认保留 30 天）。
//!
//! * 列表：`GET /files?q=trashed = true`
//! * 恢复：`PATCH /files/{id} {trashed:false}`
//! * 彻底删除：`DELETE /files/{id}`（不可恢复）
//! * 清空：`DELETE /files/trash`（**会清空整个回收站**，仅在用户明确确认后调用；
//!   测试/清理流程绝不调用它）
//!
//! 注意：Drive v3 不暴露“移入回收站时间”字段，`deleted_at` 取 `modifiedTime`
//! （最后修改时间）作近似；原路径也不可得（移入回收站后 `parents` 会被清空）。

use crate::api::{v_u64, vstr};
use crate::files::{self, parse_time, FILE_FIELDS, FOLDER_MIME};
use crate::GdriveDrive;
use serde_json::Value;
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::{Error, Result};

/// 由 Drive `files` 资源构造回收站条目。
pub(crate) fn recycle_entry_from_item(item: &Value) -> RecycleEntry {
    let mime = vstr(item.get("mimeType"));
    RecycleEntry {
        id: vstr(item.get("id")),
        name: vstr(item.get("name")),
        path: String::new(),
        is_dir: mime == FOLDER_MIME,
        size: if mime == FOLDER_MIME {
            0
        } else {
            v_u64(item.get("size"))
        },
        deleted_at: parse_time(&vstr(item.get("modifiedTime"))),
        original_path: String::new(),
    }
}

/// 回收站列表（自动翻页，最多 2000 条）。
pub(crate) async fn recycle_list(drive: &GdriveDrive) -> Result<Vec<RecycleEntry>> {
    let fields = format!("nextPageToken,files({FILE_FIELDS})");
    let mut out: Vec<RecycleEntry> = Vec::new();
    let mut page_token: Option<String> = None;
    for page in 0..20 {
        let mut query: Vec<(&str, &str)> = vec![
            ("q", "trashed = true"),
            ("fields", &fields),
            ("pageSize", files::PAGE_SIZE),
            ("supportsAllDrives", "true"),
            ("includeItemsFromAllDrives", "true"),
        ];
        if let Some(t) = page_token.as_deref() {
            query.push(("pageToken", t));
        }
        let data = drive
            .api
            .get_json("/files", &query, "列出回收站")
            .await?;
        let items = data
            .get("files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let e = recycle_entry_from_item(it);
            if !e.name.is_empty() {
                out.push(e);
            }
        }
        let next = vstr(data.get("nextPageToken"));
        if next.is_empty() || empty || page == 19 {
            break;
        }
        page_token = Some(next);
    }
    Ok(out)
}

/// 从回收站恢复（`trashed:false`）；原父目录已删除时 Drive 会放回“我的云端硬盘”根。
pub(crate) async fn recycle_restore(drive: &GdriveDrive, ids: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    for raw in ids {
        let id = raw.trim();
        if id.is_empty() {
            report.fail("空的回收站条目 id");
            continue;
        }
        match drive
            .api
            .patch_json(
                &format!("/files/{}", id),
                &[("supportsAllDrives", "true"), ("fields", "id,name,trashed")],
                &serde_json::json!({ "trashed": false }),
                "恢复回收站条目",
            )
            .await
        {
            Ok(_) => report.success(),
            Err(e) => report.fail(format!("{id}：{e}")),
        }
    }
    drive.clear_cache();
    Ok(report)
}

/// 彻底删除回收站条目（不可恢复）。
pub(crate) async fn recycle_delete(drive: &GdriveDrive, ids: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    for raw in ids {
        let id = raw.trim();
        if id.is_empty() {
            report.fail("空的回收站条目 id");
            continue;
        }
        match drive
            .api
            .delete(
                &format!("/files/{}", id),
                &[("supportsAllDrives", "true")],
                "彻底删除回收站条目",
            )
            .await
        {
            Ok(_) => report.success(),
            Err(e) => report.fail(format!("{id}：{e}")),
        }
    }
    drive.clear_cache();
    Ok(report)
}

/// 清空回收站（**危险操作**：Drive 会清空当前账号整个回收站）。
pub(crate) async fn recycle_clear(drive: &GdriveDrive) -> Result<OpReport> {
    drive
        .api
        .delete("/files/trash", &[("supportsAllDrives", "true")], "清空回收站")
        .await?;
    drive.clear_cache();
    let mut report = OpReport::default();
    report.success();
    Ok(report)
}

/// 校验回收站条目 id 非空（供上层/测试用）。
#[allow(dead_code)]
pub(crate) fn check_id(id: &str) -> Result<String> {
    let t = id.trim();
    if t.is_empty() {
        Err(Error::other("回收站条目 id 不能为空"))
    } else {
        Ok(t.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recycle_entry_parses_file() {
        let item = json!({
            "id": "trash1",
            "name": "旧文件.txt",
            "mimeType": "text/plain",
            "size": "99",
            "modifiedTime": "2025-01-18T18:27:48.937Z"
        });
        let e = recycle_entry_from_item(&item);
        assert_eq!(e.id, "trash1");
        assert_eq!(e.name, "旧文件.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 99);
        assert_eq!(e.deleted_at, Some(1737224868));
        assert!(e.path.is_empty());
        assert!(e.original_path.is_empty());
    }

    #[test]
    fn recycle_entry_parses_folder() {
        let item = json!({
            "id": "trash2",
            "name": "旧目录",
            "mimeType": FOLDER_MIME,
            "size": "12345"
        });
        let e = recycle_entry_from_item(&item);
        assert!(e.is_dir);
        assert_eq!(e.size, 0, "目录大小按 0 处理");
        assert_eq!(e.deleted_at, None);
    }

    #[test]
    fn check_id_trims_and_rejects_empty() {
        assert_eq!(check_id("  abc  ").unwrap(), "abc");
        assert!(check_id("").is_err());
        assert!(check_id("   ").is_err());
    }
}
