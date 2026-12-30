//! 123云盘回收站。
//!
//! 逆向自网页端 `Recycle` chunk 并真机抓包（回收站页实际请求）：
//!
//! * 列表：`GET file/list/new?...&parentFileId=0&trashed=true&orderBy=trashed_at&
//!   orderDirection=desc&event=recycleListFile&operateType=1&fileTypes[]=0`，
//!   响应 `data.InfoList[]`（条目字段与普通列表相同，额外有 `TrashedAt`）；
//! * 恢复：`POST file/trash {RequestSource:null, driveId:0, event:"recycleRestore",
//!   fileTrashInfoList:[{FileId}], operatePlace:1, operation:false}`；
//! * 彻底删除：`POST file/delete {fileIdList:[{fileId}], event:"recycleDelete",
//!   operatePlace:1, RequestSource:null}`（注意这里 `fileIdList` 的键是小写 `fileId`）；
//! * 清空：`POST file/trash_delete_all {event:"recycleClear", RequestSource:null}`。
//!
//! **真机注意**：本次测试账号无「回收站权益」（回收站页面提示「您当前暂无回收站权益，新删除
//! 文件将永久清理」），删除后 `trashed=true` 列表返回空。协议与参数已按网页端真实请求
//! 对齐；有权益账号的行为未在本次真机上验证。

use crate::api::vstr;
use crate::files;
use crate::Pan123Drive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::Result;

/// 回收站列表查询串（与网页端回收站页真实请求一致；`next` 为分页游标）。
pub(crate) fn build_recycle_query(next: &str, page: u32) -> String {
    format!(
        "file/list/new?driveId=0&limit=100&next={next}&orderBy=trashed_at&orderDirection=desc&parentFileId=0&trashed=true&Page={page}&event=recycleListFile&operateType=1&fileTypes%5B%5D=0"
    )
}

/// 回收站条目解析。
pub(crate) fn recycle_entry_from_item(item: &Value) -> RecycleEntry {
    let name = vstr(item.get("FileName").or_else(|| item.get("fileName")));
    let type_v = item.get("Type").or_else(|| item.get("type"));
    let is_dir = match type_v {
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        Some(Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("folder"),
        _ => false,
    };
    let size = match item.get("Size").or_else(|| item.get("size")) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    };
    let deleted_at = files::parse_time(&vstr(item.get("TrashedAt").or_else(|| item.get("trashedAt"))));
    let parent_name = vstr(item.get("ParentName").or_else(|| item.get("parentName")));
    RecycleEntry {
        id: vstr(item.get("FileId").or_else(|| item.get("fileId"))),
        name,
        path: String::new(),
        is_dir,
        size,
        deleted_at,
        original_path: parent_name,
    }
}

/// 彻底删除请求体（`file/delete`）。
pub(crate) fn build_permanent_delete_body(ids: &[String]) -> Value {
    let list: Vec<Value> = ids
        .iter()
        .map(|id| json!({"fileId": files::parse_id(id)}))
        .collect();
    json!({
        "fileIdList": list,
        "event": "recycleDelete",
        "operatePlace": 1,
        "RequestSource": null,
    })
}

/// 清空回收站请求体（`file/trash_delete_all`）。
pub(crate) fn build_clear_body() -> Value {
    json!({
        "event": "recycleClear",
        "RequestSource": null,
    })
}

/// 回收站列表（自动翻页）。
pub(crate) async fn recycle_list(drive: &Pan123Drive) -> Result<Vec<RecycleEntry>> {
    let mut out = Vec::new();
    let mut next = "0".to_string();
    for page in 1..=200u32 {
        let q = build_recycle_query(&next, page);
        let data = drive.api.get(&q).await?;
        let items = data
            .get("InfoList")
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
        let nxt = vstr(data.get("Next"));
        if empty || nxt.is_empty() || nxt == "-1" || nxt == next {
            break;
        }
        next = nxt;
    }
    Ok(out)
}

/// 从回收站恢复。
pub(crate) async fn recycle_restore(drive: &Pan123Drive, ids: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    let ids: Vec<String> = ids.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if ids.is_empty() {
        report.fail("123云盘：缺少要恢复的回收站条目 id");
        return Ok(report);
    }
    let body = files::build_trash_body(&ids, false, "recycleRestore");
    match drive.api.post("file/trash", &body).await {
        Ok(_) => {
            for _ in &ids {
                report.success();
            }
            drive.clear_cache();
        }
        Err(e) => {
            for id in &ids {
                report.fail(format!("{id}: {e}"));
            }
        }
    }
    Ok(report)
}

/// 彻底删除（不可恢复）。
pub(crate) async fn recycle_delete(drive: &Pan123Drive, ids: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    let ids: Vec<String> = ids.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if ids.is_empty() {
        report.fail("123云盘：缺少要彻底删除的回收站条目 id");
        return Ok(report);
    }
    let body = build_permanent_delete_body(&ids);
    match drive.api.post("file/delete", &body).await {
        Ok(_) => {
            for _ in &ids {
                report.success();
            }
            drive.clear_cache();
        }
        Err(e) => {
            for id in &ids {
                report.fail(format!("{id}: {e}"));
            }
        }
    }
    Ok(report)
}

/// 清空回收站。
pub(crate) async fn recycle_clear(drive: &Pan123Drive) -> Result<OpReport> {
    let mut report = OpReport::default();
    let body = build_clear_body();
    match drive.api.post("file/trash_delete_all", &body).await {
        Ok(_) => report.success(),
        Err(e) => report.fail(e.to_string()),
    }
    Ok(report)
}

/// 写权限探测辅助：把错误转成字符串（本模块暂未使用）。
#[allow(dead_code)]
pub(crate) fn err_text(r: Result<()>) -> String {
    r.err().map(|e| e.to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycle_query_matches_capture() {
        let q = build_recycle_query("0", 1);
        let expect = "file/list/new?driveId=0&limit=100&next=0&orderBy=trashed_at&orderDirection=desc&parentFileId=0&trashed=true&Page=1&event=recycleListFile&operateType=1&fileTypes%5B%5D=0";
        assert_eq!(q, expect);
        assert!(build_recycle_query("abc", 2).contains("next=abc"));
        assert!(build_recycle_query("abc", 2).contains("Page=2"));
    }

    #[test]
    fn recycle_entry_parse() {
        let it = json!({"FileId": 70903618, "FileName": "a.txt", "Type": 0, "Size": 29,
            "TrashedAt": "2026-12-31 01:00:12", "ParentName": "我的文件", "Trashed": true});
        let e = recycle_entry_from_item(&it);
        assert_eq!(e.id, "70903618");
        assert_eq!(e.name, "a.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 29);
        assert_eq!(e.original_path, "我的文件");
        assert!(e.deleted_at.is_some());
        let d = recycle_entry_from_item(&json!({"FileId": "1", "FileName": "dir", "Type": 1}));
        assert!(d.is_dir);
        assert!(d.deleted_at.is_none());
        assert!(recycle_entry_from_item(&json!({})).name.is_empty());
    }

    #[test]
    fn permanent_delete_body_uses_lowercase_fileid() {
        let b = build_permanent_delete_body(&["70903618".into()]);
        assert_eq!(b["event"], "recycleDelete");
        assert_eq!(b["operatePlace"], 1);
        assert!(b["RequestSource"].is_null());
        assert_eq!(b["fileIdList"][0]["fileId"], 70903618i64);
        assert!(b["fileIdList"][0].get("FileId").is_none());
    }

    #[test]
    fn clear_body_shape() {
        let b = build_clear_body();
        assert_eq!(b["event"], "recycleClear");
        assert!(b["RequestSource"].is_null());
    }

    #[test]
    fn restore_uses_file_trash_operation_false() {
        // 与 files::build_trash_body 共用构造；此处校验事件与方向
        let b = files::build_trash_body(&["5".into()], false, "recycleRestore");
        assert_eq!(b["operation"], false);
        assert_eq!(b["event"], "recycleRestore");
        assert_eq!(b["fileTrashInfoList"][0]["FileId"], 5);
    }
}
