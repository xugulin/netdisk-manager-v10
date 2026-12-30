//! OneDrive 分享链接（Graph `createLink`）。
//!
//! 实测：
//!
//! * 创建：`POST /me/drive/items/{id}/createLink` `{"type":"view","scope":"anonymous"}` →
//!   `201`，响应 `{"id":"<permission-guid>","roles":["read"],"shareId":"u!…","link":{"webUrl":"https://1drv.ms/…","scope":"anonymous","type":"view"}}`；
//! * 取消：`DELETE /me/drive/items/{item_id}/permissions/{permission_id}` → `204`；
//! * 列出某条目的权限：`GET /me/drive/items/{item_id}/permissions`（含 owner 条目，不能删）。
//!
//! Graph 个人版**没有**「列出全盘所有分享链接」的接口（网页「已共享」页走内部 GraphQL），
//! 因此这里在 `data_dir/shares.json` 里记录本程序创建的分享（`share_id` → `item_id` +
//! `permission_id`），`list_shares` 返回这些记录、`cancel_shares` 按记录调用删除权限。
//! 这不是伪造：创建/取消都是真实 API 调用，只是「列表」只覆盖本程序创建过的链接
//! （文档里如实说明）。`share_info` / `save_shared`（转存）不支持，`caps` 置 `false`。

use crate::api::{self, GRAPH_BASE};
use crate::files;
use crate::{OnedriveDrive, ShareOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use wp_core::model::{OpReport, ShareInfo};
use wp_core::util::norm_path;
use wp_core::{Error, Result};

/// 本地记录的分享（只覆盖本程序创建过的链接）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShareRecord {
    /// `ShareInfo.share_id`（Graph `shareId`，形如 `u!…`）。
    pub share_id: String,
    /// 链接（`link.webUrl`，形如 `https://1drv.ms/…`）。
    pub url: String,
    /// 权限 id（`permission.id`，GUID；取消分享时 DELETE 用）。
    pub permission_id: String,
    /// 被分享条目 id。
    pub item_id: String,
    /// 条目名（标题）。
    pub title: String,
    /// 创建时间（Unix 秒）。
    #[serde(default)]
    pub created_at: i64,
    /// 过期时间（未知）。
    #[serde(default)]
    pub expire_at: Option<i64>,
}

pub fn shares_path(data_dir: &Path) -> PathBuf {
    data_dir.join("onedrive_shares.json")
}

pub fn load_records(data_dir: &Path) -> Vec<ShareRecord> {
    let Ok(text) = std::fs::read_to_string(shares_path(data_dir)) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<ShareRecord>>(&text).unwrap_or_default()
}

pub fn save_records(data_dir: &Path, recs: &[ShareRecord]) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let text = serde_json::to_string_pretty(recs)
        .map_err(|e| Error::other(format!("序列化 OneDrive 分享记录失败：{e}")))?;
    let path = shares_path(data_dir);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// 解析 `createLink` 响应（纯函数，可单测）。
///
/// 返回 `(ShareInfo, permission_id)`；`share_id` 优先取 `shareId`，没有则退回 `id`。
pub fn parse_create_link(v: &Value, title: &str) -> Result<(ShareInfo, String)> {
    let perm_id = v
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let share_id = v
        .get("shareId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if share_id.is_empty() && perm_id.is_empty() {
        return Err(Error::other(
            "OneDrive：createLink 响应缺少 shareId / id（可能账号策略禁用了匿名链接）",
        ));
    }
    let link = v.get("link").cloned().unwrap_or(Value::Null);
    let web_url = link
        .get("webUrl")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if web_url.is_empty() {
        return Err(Error::other("OneDrive：createLink 响应缺少 link.webUrl"));
    }
    let sid = if share_id.is_empty() {
        perm_id.clone()
    } else {
        share_id.clone()
    };
    Ok((
        ShareInfo {
            share_id: sid,
            url: web_url,
            password: String::new(),
            expire_at: None,
            title: title.to_string(),
        },
        perm_id,
    ))
}

/// 创建匿名只读分享链接（`type=view, scope=anonymous`）。
///
/// 说明：OneDrive 个人版匿名链接由账号/租户策略决定有效期与是否带密码（Graph `createLink`
/// 不接受自定义密码/过期天数），`ShareOptions.expire_days/password` 目前忽略并在文档说明。
pub(crate) async fn create_share(
    drive: &OnedriveDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    let _ = opts;
    let first = paths
        .first()
        .map(|s| norm_path(s))
        .ok_or_else(|| Error::other("OneDrive：至少需要一个分享路径"))?;
    let entry = files::resolve(drive, &first).await?;
    if entry.id.is_empty() || entry.id == "/" {
        return Err(Error::other("OneDrive：不能分享根目录"));
    }
    let url = api::graph_item_action_url(&entry.id, "createLink");
    let body = json!({"type": "view", "scope": "anonymous"});
    let v = drive.api.graph("POST", &url, Some(&body)).await?;
    let (info, perm_id) = parse_create_link(&v, &entry.name)?;
    // 记录到本地（供 list_shares / cancel_shares）
    let mut recs = load_records(&drive.api.data_dir);
    recs.retain(|r| r.share_id != info.share_id);
    recs.push(ShareRecord {
        share_id: info.share_id.clone(),
        url: info.url.clone(),
        permission_id: perm_id,
        item_id: entry.id.clone(),
        title: info.title.clone(),
        created_at: crate::session::current_ts(),
        expire_at: None,
    });
    save_records(&drive.api.data_dir, &recs)?;
    Ok(info)
}

/// 列出本程序创建过的分享（本地记录；Graph 个人版无全盘分享列表接口）。
pub(crate) async fn list_shares(drive: &OnedriveDrive) -> Result<Vec<ShareInfo>> {
    let recs = load_records(&drive.api.data_dir);
    Ok(recs
        .into_iter()
        .map(|r| ShareInfo {
            share_id: r.share_id,
            url: r.url,
            password: String::new(),
            expire_at: r.expire_at,
            title: r.title,
        })
        .collect())
}

/// 取消分享（删除匿名链接对应的权限）。
pub(crate) async fn cancel_shares(drive: &OnedriveDrive, ids: &[String]) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let mut recs = load_records(&drive.api.data_dir);
    for id in ids {
        let Some(pos) = recs
            .iter()
            .position(|r| r.share_id == *id || r.permission_id == *id)
        else {
            rep.fail(format!(
                "OneDrive：未找到分享 {id} 的本地记录（仅能取消本程序创建过的链接）"
            ));
            continue;
        };
        let rec = recs[pos].clone();
        let url = format!(
            "{GRAPH_BASE}/me/drive/items/{}/permissions/{}",
            api::encode_path(&rec.item_id),
            api::encode_path(&rec.permission_id)
        );
        match drive.api.graph("DELETE", &url, None).await {
            Ok(_) => {
                recs.remove(pos);
                rep.success();
            }
            Err(e) => rep.fail(format!("{id}：{e}")),
        }
    }
    save_records(&drive.api.data_dir, &recs)?;
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn link_resp() -> Value {
        json!({
            "id": "bbbbbbbb-cccc-4ddd-eeee-ffffffffffff",
            "roles": ["read"],
            "shareId": "u!aHR0cHM6Ly8xZHJ2Lm1zL2YvYy8wZDg4YTMwMz",
            "hasPassword": false,
            "link": {
                "scope": "anonymous",
                "type": "view",
                "webUrl": "https://1drv.ms/f/c/f0a1b2c3d4e5f607/fakeshareid",
                "preventsDownload": false
            }
        })
    }

    #[test]
    fn parse_create_link_ok() {
        let (info, perm) = parse_create_link(&link_resp(), "onedrive_e2e_probe").unwrap();
        assert_eq!(info.share_id, "u!aHR0cHM6Ly8xZHJ2Lm1zL2YvYy8wZDg4YTMwMz");
        assert_eq!(info.url, "https://1drv.ms/f/c/f0a1b2c3d4e5f607/fakeshareid");
        assert_eq!(info.title, "onedrive_e2e_probe");
        assert!(info.password.is_empty());
        assert!(info.expire_at.is_none());
        assert_eq!(perm, "bbbbbbbb-cccc-4ddd-eeee-ffffffffffff");
    }

    #[test]
    fn parse_create_link_falls_back_to_id() {
        let mut v = link_resp();
        v.as_object_mut().unwrap().remove("shareId");
        let (info, perm) = parse_create_link(&v, "t").unwrap();
        assert_eq!(info.share_id, "bbbbbbbb-cccc-4ddd-eeee-ffffffffffff");
        assert_eq!(perm, "bbbbbbbb-cccc-4ddd-eeee-ffffffffffff");
    }

    #[test]
    fn parse_create_link_rejects_missing_ids_or_url() {
        assert!(parse_create_link(&json!({}), "t").is_err());
        let mut v = link_resp();
        v["link"]["webUrl"] = json!("");
        assert!(parse_create_link(&v, "t").is_err());
        let mut v2 = link_resp();
        v2.as_object_mut().unwrap().remove("link");
        assert!(parse_create_link(&v2, "t").is_err());
    }

    #[test]
    fn record_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "wp-onedrive-share-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let recs = vec![ShareRecord {
            share_id: "u!abc".into(),
            url: "https://1drv.ms/x".into(),
            permission_id: "perm-1".into(),
            item_id: "ID!1".into(),
            title: "t".into(),
            created_at: 100,
            expire_at: None,
        }];
        save_records(&dir, &recs).unwrap();
        let got = load_records(&dir);
        assert_eq!(got, recs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_records_missing_or_corrupt_is_empty() {
        let dir = std::env::temp_dir().join(format!(
            "wp-onedrive-share-bad-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load_records(&dir).is_empty());
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(shares_path(&dir), "{bad").unwrap();
        assert!(load_records(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
