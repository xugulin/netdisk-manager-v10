//! OneDrive 回收站（个人版「最近删除」）。
//!
//! Graph API **不提供**个人版回收站接口（`/me/drive/special/recycleBin` 会 400）。
//! 网页版实际走 SharePoint 风格的 `_api/v2.1`，且必须使用 **OneDrive 隐式令牌**
//! （`onedrive_implicit.access`，`EwAo…`；Graph access_token 会 401）：
//!
//! 1. `GET https://my.microsoftpersonalcontent.com/_api/v2.1/drives/{driveId}/root?select=sharepointIds`
//!    → `siteId` / `webId`；
//! 2. `GET …/sites/my.microsoftpersonalcontent.com,{siteId},{webId}/recyclebin/items?$orderby=deletedDateTime desc&$top=200`
//!    → `value[]`（`id` 为 GUID、`name`、`size`、`deletedDateTime`、`itemType`、`deletedFromLocation`）；
//! 3. 恢复：`POST …/recyclebin/items/restore` body `{"ids":["<guid>",…]}` → `207`；
//! 4. 彻底删除：`POST …/recyclebin/items/delete` body `{"ids":[…]}` → `204`；
//! 5. 清空：先列全部，再 `delete` 全部 id。
//!
//! ⚠ 恢复/彻底删除的请求体参数名是 **`ids`**（不是 `itemId`/`itemIds`，实测会报
//! `[actionParameters] The parameter '…' is not a valid parameter`）。

use crate::api::{self, Api};
use crate::files;
use crate::session::TokenKind;
use crate::OnedriveDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::{Error, Result};

/// `ids` 请求体（恢复 / 彻底删除共用；纯函数，可单测）。
pub fn ids_body(ids: &[String]) -> Value {
    json!({ "ids": ids })
}

/// 解析回收站条目（纯函数，可单测）。
pub fn parse_recycle_item(v: &Value) -> Option<RecycleEntry> {
    if v.is_null() || !v.is_object() {
        return None;
    }
    let id = v.get("id").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let mut name = v
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        name = v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
    }
    if id.is_empty() && name.is_empty() {
        return None;
    }
    let item_type = v.get("itemType").and_then(Value::as_str).unwrap_or("");
    let is_dir = item_type.eq_ignore_ascii_case("folder");
    let size = v.get("size").and_then(Value::as_u64).unwrap_or(0);
    let deleted_at = files::parse_time(
        v.get("deletedDateTime").and_then(Value::as_str).unwrap_or(""),
    );
    // `deletedFromLocation` 形如 `personal/f0a1b2c3d4e5f607/Documents`（即原“我的文件”根）
    let original = v
        .get("deletedFromLocation")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let path = if original.is_empty() {
        String::new()
    } else {
        format!("/{name}")
    };
    Some(RecycleEntry {
        id,
        name,
        path,
        is_dir,
        size,
        deleted_at,
        original_path: original,
    })
}

/// 从 `sharepointIds` 响应里取 `(siteId, webId)`（纯函数，可单测）。
pub fn parse_site_ids(v: &Value) -> Option<(String, String)> {
    let ids = v.get("sharepointIds")?;
    let site = ids.get("siteId").and_then(Value::as_str).unwrap_or("").trim();
    let web = ids.get("webId").and_then(Value::as_str).unwrap_or("").trim();
    if site.is_empty() || web.is_empty() {
        return None;
    }
    Some((site.to_string(), web.to_string()))
}

/// 取并缓存 `(siteId, webId)`（优先用会话里的）。
async fn site_ids(api: &Api) -> Result<(String, String)> {
    let s = api.snapshot();
    if !s.site_id.trim().is_empty() && !s.web_id.trim().is_empty() {
        return Ok((s.site_id.clone(), s.web_id.clone()));
    }
    let drive_id = if s.drive_id.trim().is_empty() {
        api::ensure_drive_id(api).await?
    } else {
        s.drive_id.clone()
    };
    let url = api::site_ids_url(&drive_id);
    let v = api
        .onedrive("GET", &url, None)
        .await
        .map_err(|e| {
            if e.is_auth() {
                Error::auth(
                    "OneDrive 回收站需要 OneDrive 隐式令牌（onedrive_implicit.access）；当前令牌不可用，请用内置浏览器重新登录",
                )
            } else {
                e
            }
        })?;
    let (site, web) = parse_site_ids(&v)
        .ok_or_else(|| Error::other("OneDrive：无法从 sharepointIds 取得 siteId/webId"))?;
    let (s2, w2) = (site.clone(), web.clone());
    api.update_meta(|s| {
        s.site_id = s2;
        s.web_id = w2;
    })?;
    Ok((site, web))
}

/// 回收站列表（自动翻页）。
pub(crate) async fn recycle_list(drive: &OnedriveDrive) -> Result<Vec<RecycleEntry>> {
    let (site, web) = site_ids(&drive.api).await?;
    let base = api::recycle_items_url(&site, &web);
    let mut url = format!("{base}?$orderby=deletedDateTime%20desc&$top=200");
    let mut out = Vec::new();
    for page in 0..100 {
        let data = drive.api.onedrive("GET", &url, None).await?;
        if let Some(arr) = data.get("value").and_then(Value::as_array) {
            for it in arr {
                if let Some(e) = parse_recycle_item(it) {
                    out.push(e);
                }
            }
        }
        match data
            .get("@odata.nextLink")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(n) => {
                url = n.to_string();
                if page == 99 {
                    break;
                }
            }
            None => break,
        }
    }
    Ok(out)
}

async fn post_ids(api: &Api, base: &str, action: &str, ids: &[String]) -> Result<u16> {
    let url = format!("{base}/{action}");
    let body = ids_body(ids);
    // 用 raw 取状态码：restore 成功是 207（多状态），delete 成功是 204。
    let (status, _loc, text) = api.raw(TokenKind::OneDrive, "POST", &url, Some(&body)).await?;
    if status >= 400 {
        return Err(api::map_error(status, &text));
    }
    Ok(status)
}

/// 从回收站恢复（`POST …/items/restore {"ids":[…]} → 207`）。
pub(crate) async fn recycle_restore(drive: &OnedriveDrive, ids: &[String]) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let clean: Vec<String> = ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if clean.is_empty() {
        rep.fail("没有提供回收站条目 id");
        return Ok(rep);
    }
    let (site, web) = site_ids(&drive.api).await?;
    let base = api::recycle_items_url(&site, &web);
    match post_ids(&drive.api, &base, "restore", &clean).await {
        Ok(_) => {
            for _ in &clean {
                rep.success();
            }
        }
        Err(e) => {
            for id in &clean {
                rep.fail(format!("{id}：{e}"));
            }
        }
    }
    Ok(rep)
}

/// 从回收站彻底删除（`POST …/items/delete {"ids":[…]} → 204`）。
pub(crate) async fn recycle_delete(drive: &OnedriveDrive, ids: &[String]) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let clean: Vec<String> = ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if clean.is_empty() {
        rep.fail("没有提供回收站条目 id");
        return Ok(rep);
    }
    let (site, web) = site_ids(&drive.api).await?;
    let base = api::recycle_items_url(&site, &web);
    // 分批（≤100/批）
    for chunk in clean.chunks(100) {
        match post_ids(&drive.api, &base, "delete", chunk).await {
            Ok(_) => {
                for _ in chunk {
                    rep.success();
                }
            }
            Err(e) => {
                for id in chunk {
                    rep.fail(format!("{id}：{e}"));
                }
            }
        }
    }
    Ok(rep)
}

/// 清空回收站：先列全部条目，再全部彻底删除（**只应由用户显式触发**）。
pub(crate) async fn recycle_clear(drive: &OnedriveDrive) -> Result<OpReport> {
    let items = recycle_list(drive).await?;
    let ids: Vec<String> = items
        .iter()
        .map(|r| r.id.clone())
        .filter(|s| !s.is_empty())
        .collect();
    if ids.is_empty() {
        return Ok(OpReport::default());
    }
    recycle_delete(drive, &ids).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_recycle() -> Value {
        json!({
            "id": "12345678-1234-4123-8123-123456789abc",
            "name": "onedrive_e2e_probe_fake",
            "size": 1274,
            "deletedDateTime": "2026-12-30T17:03:19Z",
            "deletedFromLocation": "personal/f0a1b2c3d4e5f607/Documents",
            "title": "onedrive_e2e_probe_fake",
            "itemType": "Folder",
            "deletedBy": {"user": {"displayName": "fake", "email": "user@example.com"}}
        })
    }

    #[test]
    fn parse_recycle_folder() {
        let e = parse_recycle_item(&sample_recycle()).unwrap();
        assert_eq!(e.id, "12345678-1234-4123-8123-123456789abc");
        assert_eq!(e.name, "onedrive_e2e_probe_fake");
        assert!(e.is_dir);
        assert_eq!(e.size, 1274);
        assert!(e.deleted_at.is_some());
        assert_eq!(e.path, "/onedrive_e2e_probe_fake");
        assert_eq!(e.original_path, "personal/f0a1b2c3d4e5f607/Documents");
    }

    #[test]
    fn parse_recycle_file_uses_title_fallback() {
        let mut v = sample_recycle();
        v["itemType"] = json!("File");
        v["name"] = json!("");
        let e = parse_recycle_item(&v).unwrap();
        assert!(!e.is_dir);
        assert_eq!(e.name, "onedrive_e2e_probe_fake");
    }

    #[test]
    fn parse_recycle_bad_shapes() {
        assert!(parse_recycle_item(&Value::Null).is_none());
        assert!(parse_recycle_item(&json!({})).is_none());
        assert!(parse_recycle_item(&json!({"id": ""})).is_none());
    }

    #[test]
    fn ids_body_uses_ids_param() {
        let b = ids_body(&["a".into(), "b".into()]);
        assert_eq!(b, json!({"ids": ["a", "b"]}));
        assert!(b.get("itemIds").is_none(), "实测 itemIds/itemId 均非法");
    }

    #[test]
    fn parse_site_ids_ok() {
        let v = json!({"sharepointIds": {"siteId": "11111111-2222-4333-8444-555555555555", "webId": "66666666-7777-4888-9999-aaaaaaaaaaaa", "siteUrl": "x"}});
        let (s, w) = parse_site_ids(&v).unwrap();
        assert_eq!(s, "11111111-2222-4333-8444-555555555555");
        assert_eq!(w, "66666666-7777-4888-9999-aaaaaaaaaaaa");
    }

    #[test]
    fn parse_site_ids_missing() {
        assert!(parse_site_ids(&json!({})).is_none());
        assert!(parse_site_ids(&json!({"sharepointIds": {"siteId": "s"}})).is_none());
        assert!(parse_site_ids(&json!({"sharepointIds": {"siteId": "", "webId": "w"}})).is_none());
    }
}
