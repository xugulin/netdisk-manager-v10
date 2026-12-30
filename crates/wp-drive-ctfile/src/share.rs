//! 城通网盘分享（创建）。
//!
//! 网页端「文件 → 分享」调用 `POST /home/file/share/create-individual-links
//! {workspace_id, ids:"f1,f2,d3"}`，返回 `data.{passcode, share_links[]}`：
//!
//! ```json
//! {"passcode":"xxxx","share_links":[{"id":"f17569924632005","name":"a.txt",
//!   "passcode":"xxxx","size":1150,"type":"file",
//!   "url":"https://url22.ctfile.com/f/<uid>-<id>-<hash>?p=xxxx",
//!   "xtlink":"ctfile://xtc<uid>-f<id>-<hash>-<passcode>"}]}
//! ```
//!
//! 每个条目一条独立链接、共用同一提取码；`url` 的域名由账号的分享域名设置决定
//! （默认 `urlNN.ctfile.com`）。
//!
//! 网页端另有独立的「推送分享」按钮（`/home/file/share/push-individual-links`，
//! `shares.push` 权益），属于把链接推送到分享动态/记录的动作；适配器创建分享按网页端
//! 「分享 → 复制链接」语义**只创建链接、不自动推送**，避免给用户产生额外动态。
//!
//! 限制（真机确认）：`drive.ctfile.com` 网页端**没有**「我的分享」列表/取消入口
//! （`/home/file/share/*` 只有 create/push 两个接口；`shares.view_own` 权益并无对应
//! 页面），故 `list_shares` / `cancel_shares` 返回 Unsupported；分享页解析/转存
//! （`/url/*`、`/file-actions`）属于独立分享页应用，未接入。

use crate::files;
use crate::CtfileDrive;
use serde_json::{json, Value};
use wp_core::model::ShareInfo;
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

/// 校验分享条目的 id 列表。
pub(crate) fn check_share_ids(ids: &[String]) -> Result<Vec<String>> {
    let out: Vec<String> = ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if out.is_empty() {
        return Err(Error::other("城通分享：未指定要分享的条目"));
    }
    Ok(out)
}

/// 从 `create-individual-links` 响应构造 [`ShareInfo`]。
///
/// 多个条目 → 多条独立链接（共用提取码），`url` 用换行拼接，`share_id` 用逗号拼接。
pub(crate) fn build_share_info(root: &Value, paths: &[String], req_title: &str) -> Result<ShareInfo> {
    let data = root.get("data").cloned().unwrap_or(Value::Null);
    let passcode = crate::api::vstr(data.get("passcode"));
    let links = data
        .get("share_links")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut urls: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut password = passcode.clone();
    for l in &links {
        let u = crate::api::vstr(l.get("url"));
        if !(u.starts_with("http://") || u.starts_with("https://")) {
            continue;
        }
        urls.push(u);
        let id = crate::api::vstr(l.get("id"));
        if !id.is_empty() {
            ids.push(id);
        }
        let n = crate::api::vstr(l.get("name"));
        if !n.is_empty() {
            names.push(n);
        }
        if password.is_empty() {
            password = crate::api::vstr(l.get("passcode"));
        }
    }
    if urls.is_empty() {
        return Err(Error::other(format!(
            "城通分享未返回可用链接：{}",
            crate::api::snippet(&root.to_string())
        )));
    }
    let title = if !req_title.trim().is_empty() {
        req_title.trim().to_string()
    } else if names.len() == 1 {
        names[0].clone()
    } else if names.is_empty() {
        paths
            .first()
            .map(|p| p.rsplit('/').next().unwrap_or("").to_string())
            .unwrap_or_default()
    } else {
        names.join("、")
    };
    Ok(ShareInfo {
        share_id: ids.join(","),
        url: urls.join("\n"),
        password,
        expire_at: None,
        title,
    })
}

/// 创建分享：逐条目独立链接（共用提取码）。
pub(crate) async fn create_share(
    drive: &CtfileDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    if paths.is_empty() {
        return Err(Error::other("城通分享：未选择任何文件/文件夹"));
    }
    let mut ids: Vec<String> = Vec::new();
    for p in paths {
        let entry = files::resolve_entry(drive, p).await?;
        if entry.id.is_empty() || entry.id == "0" {
            return Err(Error::other(format!("城通分享：{} 缺少条目 id", p)));
        }
        ids.push(entry.id);
    }
    let ids = check_share_ids(&ids)?;
    let ws = files::workspace_id(drive).await?;
    let root = drive
        .api
        .post(
            "/home/file/share/create-individual-links",
            &json!({"workspace_id": ws, "ids": ids.join(",")}),
        )
        .await?;
    build_share_info(&root, paths, &opts.title)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_root() -> Value {
        json!({
            "code": 200,
            "data": {
                "passcode": "fake1234",
                "share_links": [
                    {"id":"f1","name":"a.txt","passcode":"fake1234","size":10,"type":"file",
                     "url":"https://url22.ctfile.com/f/1-2-abc?p=fake1234","xtlink":"ctfile://xtc1-f2-abc-fake1234"},
                    {"id":"d2","name":"dir","passcode":"fake1234","size":0,"type":"folder",
                     "url":"https://url22.ctfile.com/d/1-3-def?p=fake1234","xtlink":"ctfile://xtc1-d3-def-fake1234"}
                ]
            }
        })
    }

    #[test]
    fn build_single_link() {
        let root = json!({"code":200,"data":{"passcode":"p1","share_links":[
            {"id":"f9","name":"one.txt","url":"https://url22.ctfile.com/f/1-9-x?p=p1","passcode":"p1"}
        ]}});
        let info = build_share_info(&root, &["/one.txt".into()], "").unwrap();
        assert_eq!(info.url, "https://url22.ctfile.com/f/1-9-x?p=p1");
        assert_eq!(info.password, "p1");
        assert_eq!(info.share_id, "f9");
        assert_eq!(info.title, "one.txt");
        assert!(info.expire_at.is_none());
    }

    #[test]
    fn build_multi_links_joins_urls_and_ids() {
        let info = build_share_info(&sample_root(), &["/a.txt".into(), "/dir".into()], "").unwrap();
        assert_eq!(info.url.lines().count(), 2);
        assert_eq!(info.share_id, "f1,d2");
        assert_eq!(info.password, "fake1234");
        assert!(info.title.contains("a.txt") && info.title.contains("dir"));
    }

    #[test]
    fn build_respects_requested_title() {
        let info = build_share_info(&sample_root(), &[], "我的合集").unwrap();
        assert_eq!(info.title, "我的合集");
    }

    #[test]
    fn build_skips_non_http_links_and_errors_when_none() {
        let root = json!({"data":{"passcode":"p","share_links":[
            {"id":"f1","url":"ctfile://x"},{"id":"f2","url":"/relative"}
        ]}});
        assert!(build_share_info(&root, &[], "").is_err());
        let root = json!({"data":{"share_links":[{"id":"f1","url":"https://x/f"}]}});
        let info = build_share_info(&root, &["/n".into()], "").unwrap();
        assert_eq!(info.url, "https://x/f");
        assert!(info.password.is_empty());
    }

    #[test]
    fn build_uses_path_name_when_links_have_no_name() {
        let root = json!({"data":{"share_links":[{"id":"f1","url":"https://x/f"}]}});
        let info = build_share_info(&root, &["/dir/file.txt".into()], "").unwrap();
        assert_eq!(info.title, "file.txt");
    }

    #[test]
    fn check_share_ids_filters_empty() {
        assert!(check_share_ids(&[]).is_err());
        assert!(check_share_ids(&["".into(), " ".into()]).is_err());
        assert_eq!(
            check_share_ids(&[" f1 ".into(), "d2".into()]).unwrap(),
            vec!["f1".to_string(), "d2".to_string()]
        );
    }
}
