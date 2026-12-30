//! 联通云盘分享：创建 / 列表 / 取消 / 解析 / 转存。
//!
//! 已验证的协议细节：
//! * 创建：`ShareFile {fileIds:"id1,id2", fileFolderIds:"dir1", days, autoFill:"2"}`
//!   → `DATA{shareUrl, shareCode, shareId, wechatMiniPath, shareLinkContent}`；
//!   `days` 网页可选 1 / 7 / 30 / 36500（永远有效）；
//! * 列表：`AllShareFileList {pageNum(0 起), pageSize}` → `DATA{total, list}`，
//!   条目 `shareId`（内部 UUID，取消分享用它）、`shareShortUrl`、`shareCode`、
//!   `fileName`、`status`（1 已分享 / 2 已取消 / 3 已过期 …）、`invalidTime`；
//! * 取消/删除：`CancelOrDelShareFile {shareId:"id1,id2", operType:1|2}`
//!   （1 取消 / 2 删除）；本适配器的「取消分享」用 operType=2，使记录从列表消失；
//! * 短链：`GET https://pan.wo.cn/s/<code>` → 302 到
//!   `https://pan.wo.cn/share_code?clientId=1001000021&shareId=<内部UUID>`；
//! * 公开分享查询（**clientSecret**，key 固定 `XFmi9GS2hzk98jGX`）：
//!   * `QueryShareInfo {shareId}` → 分享者信息 / 有效期 / status；
//!   * `ShareFileDetail {shareId, shareCode, whetherCount:"0"}` → 根文件数组；
//!   * `QueryShareFiles` 比较特殊：**用用户 token 加密**（不是 clientSecret，带 clientSecret
//!     会 `9002`），param `{clientId:"1001000001", directoryId, id:shareId}` →
//!     `DATA.files`（按需浏览用）；根条目 `id` 即 `directoryId`；
//! * 转存（token key）：`ReceiveShare {secret:true, param:{clientId, shareId,
//!   spaceType:"0", targetDirId, dirList, fileList}}`；转存自己的分享返回
//!   `8008`，网页端把 `9999` 当成功处理（接口已知怪癖）。

use crate::api::{field_str, value_i64, CLIENT_ID};
use crate::files::{self, parse_time};
use crate::UnicomDrive;
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

/// 分享「永远有效」的天数（网页端 radio 值）。
const FOREVER_DAYS: u32 = 36500;
/// 列表页每页条数。
const SHARE_PAGE_SIZE: u64 = 20;

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn looks_like_uuid(s: &str) -> bool {
    let t = s.trim();
    // 内部分享 id 是 32 位十六进制（如 a1b2c3d4e5f60718293a4b5c6d7e8f90），
    // 也兼容 36 位带连字符的 UUID。
    if t.len() == 32 {
        return t.chars().all(|c| c.is_ascii_hexdigit());
    }
    t.len() == 36
        && t.chars().filter(|c| *c == '-').count() == 4
        && t.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn query_param(url: &url::Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.to_string())
        .filter(|v| !v.trim().is_empty())
}

/// 从用户粘贴的整段分享文案里抽链接与提取码。
///
/// 支持：
/// * 纯链接 `https://pan.wo.cn/s/1AbCdEfGhIj` / 带 shareId 的页面链接 / 内部 UUID；
/// * 分享文案「我用【联通云盘】给你分享了 xx\nhttps://pan.wo.cn/s/xxx\n 提取码：AbCd」。
fn split_share_text(input: &str, password: &str) -> (String, String) {
    let raw = input.trim();
    let mut url = raw.to_string();
    // 文案里的链接：优先找 http 开头的片段
    if let Some(pos) = raw.find("http") {
        let rest = &raw[pos..];
        let end = rest
            .char_indices()
            .find(|(_, c)| c.is_whitespace() || matches!(c, '，' | '。' | '；' | '、' | '（' | '）' | ')' | '】' | '」'))
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        url = rest[..end].trim().to_string();
    }
    let mut pwd = password.trim().to_string();
    if pwd.is_empty() {
        for marker in ["提取码", "密码", "访问码"] {
            if let Some(pos) = raw.find(marker) {
                let rest = &raw[pos + marker.len()..];
                let rest = rest.trim_start_matches(|c: char| {
                    c.is_whitespace() || c == ':' || c == '：' || c == '='
                });
                let code: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .take(8)
                    .collect();
                if !code.is_empty() {
                    pwd = code;
                }
                break;
            }
        }
    }
    // 链接被空格截断时，从文本里再捞一次 pan.wo.cn/s/...
    if url.is_empty() || (!url.contains("pan.wo.cn") && !url.contains("/s/") && !looks_like_uuid(&url))
    {
        if let Some(pos) = raw.find("pan.wo.cn") {
            let rest = &raw[pos..];
            let end = rest
                .char_indices()
                .find(|(_, c)| c.is_whitespace() || matches!(c, '，' | '。' | '；' | '、'))
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            url = format!("https://{}", rest[..end].trim());
        }
    }
    (url, pwd)
}

/// 解析出内部分享 id（UUID）。短链会跟随 302 到 `share_code?shareId=<UUID>`。
pub(crate) async fn resolve_share_id(drive: &UnicomDrive, input: &str) -> Result<String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(Error::other("分享链接为空"));
    }
    if looks_like_uuid(raw) {
        return Ok(raw.to_string());
    }
    // 链接自身带 shareId（share_code?shareId=...）
    if let Ok(u) = url::Url::parse(raw) {
        if let Some(id) = query_param(&u, "shareId") {
            if looks_like_uuid(&id) {
                return Ok(id);
            }
        }
    }
    let target = if raw.starts_with("http") {
        raw.to_string()
    } else if raw.starts_with("pan.wo.cn") {
        format!("https://{raw}")
    } else if raw.contains("/s/") {
        format!("https://pan.wo.cn{}", raw)
    } else {
        // 纯短码
        format!("https://pan.wo.cn/s/{}", raw.trim_start_matches('/'))
    };
    let resp = drive
        .http
        .get(&target)
        .header("Accept", "text/html,application/xhtml+xml")
        .send()
        .await
        .map_err(wp_net::net_err)?;
    let status = resp.status().as_u16();
    let final_url = resp.url().clone();
    if let Some(id) = query_param(&final_url, "shareId") {
        if looks_like_uuid(&id) {
            return Ok(id);
        }
    }
    let text = resp.text().await.unwrap_or_default();
    // 兜底：页面/脚本里可能直接带 shareId
    if let Some(pos) = text.find("shareId") {
        let rest = &text[pos..];
        if let Some(eq) = rest.find(|c| c == '=' || c == ':') {
            let rest2 = rest[eq + 1..].trim_start_matches(|c: char| c == ' ' || c == '"' || c == '\'');
            let cand: String = rest2.chars().take(36).collect();
            if looks_like_uuid(&cand) {
                return Ok(cand);
            }
        }
    }
    Err(Error::not_found(format!(
        "无法解析联通云盘分享链接（HTTP {status}）：{raw}"
    )))
}

/// 读取分享者信息（公开接口，clientSecret）。
async fn query_share_owner(drive: &UnicomDrive, share_id: &str) -> Result<Value> {
    drive
        .api
        .call_secret("QueryShareInfo", json!({ "shareId": share_id }))
        .await
}

/// 读取分享根目录文件（公开接口，clientSecret）。
async fn query_share_root(drive: &UnicomDrive, share_id: &str, code: &str) -> Result<Vec<Value>> {
    let data = drive
        .api
        .call_secret(
            "ShareFileDetail",
            json!({
                "shareId": share_id,
                "shareCode": code,
                "whetherCount": "0",
            }),
        )
        .await?;
    Ok(data.as_array().cloned().unwrap_or_default())
}

/// 读取分享子目录（**用户 token**，不是 clientSecret）。`directory_id` 是分享根下列目的 `id`。
#[allow(dead_code)]
pub(crate) async fn query_share_sub(
    drive: &UnicomDrive,
    share_id: &str,
    directory_id: &str,
) -> Result<Vec<Value>> {
    let data = drive
        .api
        .call_token(
            "QueryShareFiles",
            json!({
                "clientId": "1001000001",
                "directoryId": directory_id,
                "id": share_id,
            }),
        )
        .await?;
    Ok(data
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// 创建分享。
pub(crate) async fn create_share(
    drive: &UnicomDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    if paths.is_empty() {
        return Err(Error::other("请选择要分享的文件或目录"));
    }
    let mut file_ids: Vec<String> = Vec::new();
    let mut dir_ids: Vec<String> = Vec::new();
    for p in paths {
        let e = files::resolve(drive, p).await?;
        if e.id.trim().is_empty() {
            return Err(Error::other(format!("{p} 缺少条目 id，无法分享")));
        }
        if e.is_dir {
            dir_ids.push(e.id);
        } else {
            file_ids.push(e.id);
        }
    }
    let days = if opts.expire_days == 0 {
        FOREVER_DAYS
    } else {
        opts.expire_days.min(FOREVER_DAYS)
    };
    let data = drive
        .api
        .call_token(
            "ShareFile",
            json!({
                "fileIds": file_ids.join(","),
                "fileFolderIds": dir_ids.join(","),
                "days": days,
                "autoFill": "2",
                "clientId": CLIENT_ID,
            }),
        )
        .await?;
    let share_url = field_str(&data, &["shareUrl"]).ok_or_else(|| {
        Error::other(format!(
            "联通云盘分享响应缺少 shareUrl：{}",
            crate::api::snippet(&data.to_string())
        ))
    })?;
    let share_code = field_str(&data, &["shareCode"]).unwrap_or_default();
    let share_id = field_str(&data, &["shareId"]).unwrap_or_default();
    let title = if paths.len() == 1 {
        wp_core::util::base_name(&paths[0])
    } else {
        format!(
            "{} 等 {} 个文件",
            wp_core::util::base_name(&paths[0]),
            paths.len()
        )
    };
    Ok(ShareInfo {
        share_id,
        url: share_url,
        password: share_code,
        expire_at: if days >= FOREVER_DAYS {
            None
        } else {
            Some(now_secs() + (days as i64) * 86400)
        },
        title,
    })
}

fn share_info_from_item(v: &Value) -> Option<ShareInfo> {
    let status = field_str(v, &["status"]).unwrap_or_default();
    // 只展示有效分享（1=已分享）；已取消/已过期/已删除不占列表。
    if !status.is_empty() && status != "1" {
        return None;
    }
    let share_id = field_str(v, &["shareId"]).unwrap_or_default();
    if share_id.is_empty() {
        return None;
    }
    let url = field_str(v, &["shareShortUrl", "shareUrl"]).unwrap_or_default();
    let password = field_str(v, &["shareCode"]).unwrap_or_default();
    let title = field_str(v, &["fileName", "name"]).unwrap_or_default();
    let expire_at = parse_time(&field_str(v, &["invalidTime"]).unwrap_or_default());
    Some(ShareInfo {
        share_id,
        url,
        password,
        expire_at,
        title,
    })
}

/// 我分享的列表（仅有效分享）。
pub(crate) async fn list_shares(drive: &UnicomDrive) -> Result<Vec<ShareInfo>> {
    let mut out = Vec::new();
    let mut page = 0u64;
    loop {
        let data = drive
            .api
            .call_token(
                "AllShareFileList",
                json!({
                    "pageNum": page,
                    "pageSize": SHARE_PAGE_SIZE,
                    "clientId": CLIENT_ID,
                }),
            )
            .await?;
        let list = data
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let n = list.len();
        let total = value_i64(&data, &["total"]).unwrap_or(-1);
        for it in &list {
            if let Some(si) = share_info_from_item(it) {
                out.push(si);
            }
        }
        let fetched = (page as i64 + 1) * SHARE_PAGE_SIZE as i64;
        if n < SHARE_PAGE_SIZE as usize || (total >= 0 && fetched >= total) {
            break;
        }
        page += 1;
        if page > 500 {
            break;
        }
    }
    Ok(out)
}

/// 取消分享（内部用 operType=2「删除」，让记录从列表消失并让链接失效）。
pub(crate) async fn cancel_shares(drive: &UnicomDrive, ids: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    let ids: Vec<&str> = ids.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if ids.is_empty() {
        return Ok(report);
    }
    let joined = ids.join(",");
    // 注意：clientId 必须放进加密 param 里（网页通用 wrapper 会自动加）。
    let params = json!({ "shareId": joined, "operType": 2, "clientId": CLIENT_ID });
    match drive.api.call_token("CancelOrDelShareFile", params).await {
        Ok(_) => {
            report.ok = ids.len();
            return Ok(report);
        }
        Err(batch_err) => {
            for id in &ids {
                let one = json!({ "shareId": *id, "operType": 2, "clientId": CLIENT_ID });
                match drive.api.call_token("CancelOrDelShareFile", one).await {
                    Ok(_) => report.success(),
                    Err(e) => report.fail(format!("取消分享 {id} 失败：{e}")),
                }
            }
            if report.ok == 0 && report.errors.is_empty() {
                report.fail(format!("取消分享失败：{batch_err}"));
            }
        }
    }
    Ok(report)
}

/// 解析/校验分享链接（转存前预览）。
pub(crate) async fn share_info(
    drive: &UnicomDrive,
    url: &str,
    password: &str,
) -> Result<ShareDetail> {
    let (link, pwd) = split_share_text(url, password);
    let share_id = resolve_share_id(drive, &link).await?;
    let owner = query_share_owner(drive, &share_id).await?;
    let status = field_str(&owner, &["status"]).unwrap_or_default();
    if !status.is_empty() && status != "1" {
        return Err(Error::other(format!(
            "分享已失效或已取消（status={status}）"
        )));
    }
    if pwd.trim().is_empty() {
        return Err(Error::other("请输入提取码（4 位）"));
    }
    let raw_files = query_share_root(drive, &share_id, pwd.trim()).await?;
    let files: Vec<RemoteEntry> = raw_files
        .iter()
        .map(|v| files::entry_from_value(v, "/"))
        .collect();
    let nick = field_str(&owner, &["nickName", "nickname"]).unwrap_or_default();
    let expire_at = parse_time(&field_str(&owner, &["invalidTime"]).unwrap_or_default());
    let title = match files.first() {
        Some(first) if files.len() == 1 => first.name.clone(),
        Some(first) => format!("{} 等 {} 个文件", first.name, files.len()),
        None => "联通云盘分享".to_string(),
    };
    let mut note = String::new();
    if !nick.is_empty() {
        note.push_str(&format!("分享者：{nick}"));
    }
    if let Some(ts) = expire_at {
        if ts > 0 {
            if !note.is_empty() {
                note.push_str("；");
            }
            note.push_str(&format!("有效期至 {}", wp_core::util::format_time(ts)));
        }
    }
    if !status.is_empty() {
        if !note.is_empty() {
            note.push_str("；");
        }
        note.push_str(&format!("status={status}"));
    }
    Ok(ShareDetail {
        title,
        url: link,
        password: pwd,
        files,
        expire_at,
        note,
    })
}

/// 转存分享到自己的网盘目录。
pub(crate) async fn save_shared(
    drive: &UnicomDrive,
    url: &str,
    password: &str,
    dest_dir: &str,
) -> Result<OpReport> {
    let (link, pwd) = split_share_text(url, password);
    let share_id = resolve_share_id(drive, &link).await?;
    let owner = query_share_owner(drive, &share_id).await?;
    let status = field_str(&owner, &["status"]).unwrap_or_default();
    if !status.is_empty() && status != "1" {
        return Err(Error::other(format!(
            "分享已失效或已取消（status={status}）"
        )));
    }
    if pwd.trim().is_empty() {
        return Err(Error::other("请输入提取码（4 位）"));
    }
    let raw_files = query_share_root(drive, &share_id, pwd.trim()).await?;
    if raw_files.is_empty() {
        return Err(Error::other("分享内没有可转存的文件"));
    }
    let target_id = files::resolve_dir_id(drive, dest_dir).await?;
    let mut file_list: Vec<String> = Vec::new();
    let mut dir_list: Vec<String> = Vec::new();
    for v in &raw_files {
        let id = field_str(v, &["id"]).unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let typ = value_i64(v, &["type"]).unwrap_or(1);
        if typ == 0 {
            dir_list.push(id);
        } else {
            file_list.push(id);
        }
    }
    if file_list.is_empty() && dir_list.is_empty() {
        return Err(Error::other("分享内没有可转存的条目（缺少 id）"));
    }
    let total = file_list.len() + dir_list.len();
    let params = json!({
        "clientId": CLIENT_ID,
        "shareId": share_id,
        "spaceType": "0",
        "targetDirId": target_id,
        "dirList": dir_list,
        "fileList": file_list,
    });
    let mut report = OpReport::default();
    match drive.api.call_token("ReceiveShare", params).await {
        Ok(_) => {
            report.ok = total;
            drive.clear_cache();
        }
        Err(Error::Server { code: 9999, .. }) => {
            // 网页端对 9999 也提示「文件保存成功」：接口在转存成功后可能抛系统异常。
            report.ok = total;
            drive.clear_cache();
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("自己的分享") || msg.contains("8008") {
                return Err(Error::other(
                    "不可转存自己的分享内容（联通云盘限制 8008），请换一个账号或分享链接",
                ));
            }
            return Err(e);
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn split_share_copywriting() {
        let text = "我用【联通云盘】给你分享了 wo_cap2.txt 等 1 个文件\nhttps://pan.wo.cn/s/1AbCdEfGhIj\n 提取码：AbCd";
        let (url, pwd) = split_share_text(text, "");
        assert_eq!(url, "https://pan.wo.cn/s/1AbCdEfGhIj");
        assert_eq!(pwd, "AbCd");
    }

    #[test]
    fn split_plain_link_and_password() {
        let (url, pwd) = split_share_text("https://pan.wo.cn/s/1AbCdEfGhIj", "AbCd");
        assert_eq!(url, "https://pan.wo.cn/s/1AbCdEfGhIj");
        assert_eq!(pwd, "AbCd");
    }

    #[test]
    fn uuid_detection() {
        assert!(looks_like_uuid("a1b2c3d4e5f60718293a4b5c6d7e8f90"));
        assert!(!looks_like_uuid("https://pan.wo.cn/s/1AbCdEfGhIj"));
    }

    #[test]
    fn share_info_filter() {
        let v = json!({"shareId":"sid","fileName":"a.txt","shareCode":"AbCd","shareShortUrl":"https://pan.wo.cn/s/x","status":"1","invalidTime":"20261231235959"});
        let si = share_info_from_item(&v).unwrap();
        assert_eq!(si.share_id, "sid");
        assert_eq!(si.url, "https://pan.wo.cn/s/x");
        assert_eq!(si.password, "AbCd");
        assert_eq!(si.title, "a.txt");
        assert_eq!(si.expire_at, Some(1798732799));
        // 已取消/已删除的分享不展示
        for st in ["0", "2", "3"] {
            let mut v2 = v.clone();
            v2["status"] = json!(st);
            assert!(share_info_from_item(&v2).is_none(), "{st}");
        }
    }
}
