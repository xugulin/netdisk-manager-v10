//! 天翼云盘分享。
//!
//! * 创建（单文件/目录）：`GET /api/open/share/createShareLink.action?fileId=&expireTime=&shareType=3`
//!   → `shareLinkList:[{shareId, url, accessUrl, accessCode}]`；`expireTime` 仅接受 `1` / `7` / `2099`（永久）；
//!   `shareType=3`（访问码分享；`2` 实测 404，`1` 也可创建）；访问码由服务端生成，不支持自定义；
//! * 创建（多文件）：`POST /api/open/share/createBatchShare.action`，**JSON body**
//!   `{fileIdList:[...], expireTime, shareType:3}` → `{code:"success", data:{url, accessCode}}`
//!   （该 URL 在拦截器里跳过表单序列化；响应不带 shareId，这里创建后反查分享列表补 shareId）；
//! * 列表：`GET /api/portal/listShares.action?pageNum=&pageSize=50` → `{data:[{shareId,
//!   fileName, accessURL, shortShareUrl, accessCode, shareDate, shareMode, shareType, isFolder}], recordCount}`；
//! * 取消/拒绝：`GET /api/portal/cancelShare.action?shareIdList=<id1,id2>&cancelType=1`（1=取消自己的分享，
//!   2=拒绝接收）；响应 `{res_code:0, success:true}`；部分 id 不属于自己时返回 `ShareNotOwner`；
//! * 解析：`GET /api/open/share/getShareInfoByCodeV2.action?shareCode=` → 分享详情；
//!   需要访问码时 `GET /api/open/share/checkAccessCode.action?shareCode=&accessCode=`；
//!   目录用 `GET /api/open/share/listShareDir.action`（`fileId, shareDirFileId, isFolder=true,
//!   shareId, shareMode, pageNum, pageSize, iconOption=5, accessCode`）；
//! * 转存：`POST /api/portal/createBatchTask.action` `{type:"SHARE_SAVE", taskInfos,
//!   targetFolderId, shareId}`（网页 `SharePage` 的批量任务类型）。
//!
//! **真机验证边界**：创建/列表/取消已真机通过；**解析与转存**在本测试账号上被服务端分享审核
//! 拦截（`ShareAuditNotPass`，分享创建后 `reviewStatus=2`，等待 20s 仍不通过），协议按
//! 网页 bundle 还原但**未真机验证**；错误会原样抛出，不会伪造成功。

use crate::api::vstr;
use crate::files::{self, entry_from_item};
use crate::session;
use crate::TianyiDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

/// `expire_days` → 天翼 `expireTime`（仅 1 / 7 / 2099 有效）。
pub(crate) fn expire_time_days(expire_days: u32) -> i64 {
    match expire_days {
        0 => 7,
        1 => 1,
        2..=7 => 7,
        _ => 2099,
    }
}

/// 分享过期时间：永久（2099）→ None；否则 `now + days*86400`。
pub(crate) fn expire_at_from_days(expire_days: u32, now: i64) -> Option<i64> {
    let d = expire_time_days(expire_days);
    if d >= 2099 {
        None
    } else {
        Some(now + d * 86400)
    }
}

/// 补全协议相对 URL（列表接口返回 `//cloud.189.cn/t/...`）。
pub(crate) fn normalize_share_url(url: &str) -> String {
    let u = url.trim();
    if u.is_empty() {
        return String::new();
    }
    if u.starts_with("//") {
        format!("https:{u}")
    } else if u.starts_with("http://") || u.starts_with("https://") {
        u.to_string()
    } else {
        format!("https://{u}")
    }
}

/// 补全分享访问码（`accessCode` 可能为空；为空时保留空串）。
pub(crate) fn share_info_from_list_item(item: &Value) -> ShareInfo {
    let url = {
        let a = normalize_share_url(&vstr(item.get("accessURL")));
        if a.is_empty() {
            normalize_share_url(&vstr(item.get("shortShareUrl")))
        } else {
            a
        }
    };
    ShareInfo {
        share_id: vstr(item.get("shareId")),
        url,
        password: vstr(item.get("accessCode")),
        // 列表接口不返回过期时间；shareDate 是创建时间不是过期时间，这里保持 None（不编造）
        expire_at: None,
        title: {
            let n = vstr(item.get("fileName"));
            if n.is_empty() {
                "天翼云盘分享".to_string()
            } else {
                n
            }
        },
    }
}

/// 创建分享（单个路径走 `createShareLink`；多个路径走 `createBatchShare`）。
pub(crate) async fn create_share(
    drive: &TianyiDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    if paths.is_empty() {
        return Err(Error::other("请选择要分享的文件或目录"));
    }
    let days = expire_time_days(opts.expire_days);
    let title_default = wp_core::util::base_name(&paths[0]);
    let mut entries: Vec<RemoteEntry> = Vec::new();
    for p in paths {
        let e = files::resolve(drive, p).await?;
        entries.push(e);
    }

    if entries.len() == 1 {
        let e = &entries[0];
        let v = drive
            .api
            .get(
                "/open/share/createShareLink.action",
                &[
                    ("fileId", e.id.clone()),
                    ("expireTime", days.to_string()),
                    ("shareType", "3".to_string()),
                ],
            )
            .await?;
        let link = v
            .get("shareLinkList")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .cloned()
            .ok_or_else(|| {
                Error::other(format!(
                    "天翼云盘创建分享未返回链接：{}",
                    crate::api::snippet(&v.to_string())
                ))
            })?;
        let url = {
            let a = normalize_share_url(&vstr(link.get("url")));
            if a.is_empty() {
                normalize_share_url(&vstr(link.get("accessUrl")))
            } else {
                a
            }
        };
        if url.is_empty() {
            return Err(Error::other("天翼云盘创建分享未返回分享 URL"));
        }
        return Ok(ShareInfo {
            share_id: vstr(link.get("shareId")),
            url,
            password: vstr(link.get("accessCode")),
            expire_at: expire_at_from_days(opts.expire_days, wp_core::util::now_ts()),
            title: title_default,
        });
    }

    // 多文件：JSON POST createBatchShare
    let file_ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
    let body = json!({
        "fileIdList": file_ids,
        "expireTime": days,
        "shareType": 3,
    });
    let v = drive
        .api
        .post_json("/open/share/createBatchShare.action", &body)
        .await?;
    let data = v.get("data").cloned().unwrap_or(Value::Null);
    let url = normalize_share_url(&vstr(data.get("url")));
    if url.is_empty() {
        return Err(Error::other(format!(
            "天翼云盘批量分享未返回链接：{}",
            crate::api::snippet(&v.to_string())
        )));
    }
    let password = vstr(data.get("accessCode"));
    // 批量创建响应不带 shareId：反查分享列表按 URL 匹配补上（失败则留空，取消时用 URL 反查）
    let mut share_id = String::new();
    if let Ok(shares) = list_shares(drive).await {
        if let Some(s) = shares.iter().find(|s| s.url == url || (!s.url.is_empty() && url.ends_with(&s.url))) {
            share_id = s.share_id.clone();
        }
    }
    Ok(ShareInfo {
        share_id,
        url,
        password,
        expire_at: expire_at_from_days(opts.expire_days, wp_core::util::now_ts()),
        title: format!("{title_default} 等 {} 项", entries.len()),
    })
}

/// 列出自己创建的分享（分页，最多 20 页）。
pub(crate) async fn list_shares(drive: &TianyiDrive) -> Result<Vec<ShareInfo>> {
    let page_size: u32 = 50;
    let mut out: Vec<ShareInfo> = Vec::new();
    for page in 1..=20u32 {
        let v = drive
            .api
            .get(
                "/portal/listShares.action",
                &[
                    ("pageNum", page.to_string()),
                    ("pageSize", page_size.to_string()),
                ],
            )
            .await?;
        let data = v
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let got = data.len();
        for it in &data {
            out.push(share_info_from_list_item(it));
        }
        let total = v.get("recordCount").and_then(Value::as_u64).unwrap_or(0);
        if got == 0 || got < page_size as usize || (total > 0 && out.len() as u64 >= total) {
            break;
        }
    }
    Ok(out)
}

/// 取消分享（`cancelType=1` 取消自己创建的分享）。`ids` 可以是 shareId，也可以是分享 URL（按 URL 反查）。
pub(crate) async fn cancel_shares(drive: &TianyiDrive, ids: &[String]) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let mut raw_ids: Vec<String> = Vec::new();
    let mut need_lookup: Vec<String> = Vec::new();
    for id in ids {
        let t = id.trim();
        if t.is_empty() {
            continue;
        }
        if t.contains("/t/") || t.starts_with("http") {
            need_lookup.push(t.to_string());
        } else {
            raw_ids.push(t.to_string());
        }
    }
    if !need_lookup.is_empty() {
        let shares = list_shares(drive).await?;
        for u in &need_lookup {
            let target = normalize_share_url(u);
            if let Some(s) = shares.iter().find(|s| s.url == target || target.starts_with(&s.url) && !s.url.is_empty()) {
                if !s.share_id.is_empty() {
                    raw_ids.push(s.share_id.clone());
                    continue;
                }
            }
            rep.fail(format!("未在自己的分享列表中找到 {u}"));
        }
    }
    if raw_ids.is_empty() {
        return Ok(rep);
    }
    let submitted = raw_ids.len();
    let list = raw_ids.join(",");
    match drive
        .api
        .get(
            "/portal/cancelShare.action",
            &[
                ("shareIdList", list),
                ("cancelType", "1".to_string()),
            ],
        )
        .await
    {
        Ok(v) => {
            let success = v.get("success").and_then(Value::as_bool).unwrap_or(true);
            if success {
                rep.ok += submitted;
            } else {
                rep.fail(format!(
                    "天翼云盘取消分享失败：{}",
                    crate::api::snippet(&v.to_string())
                ));
            }
        }
        Err(e) => {
            // 部分 id 不属于自己时服务端返回 ShareNotOwner；逐条重试以尽量取消自己的那些。
            let msg = e.to_string();
            if msg.contains("ShareNotOwner") && submitted > 1 {
                for sid in &raw_ids {
                    match drive
                        .api
                        .get(
                            "/portal/cancelShare.action",
                            &[("shareIdList", sid.clone()), ("cancelType", "1".to_string())],
                        )
                        .await
                    {
                        Ok(_) => rep.ok += 1,
                        Err(e2) => rep.fail(format!("取消分享 {sid} 失败：{e2}")),
                    }
                }
            } else {
                rep.fail(format!("取消分享失败：{msg}"));
            }
        }
    }
    Ok(rep)
}

/// 解析分享 URL/分享码：返回 `(share_code, share_id, share_mode, is_folder, file_id, file_name, access_code)`。
struct ParsedShare {
    share_id: String,
    share_mode: String,
    is_folder: bool,
    file_id: String,
    file_name: String,
    access_code: String,
    raw: Value,
}

fn parse_share_info_payload(v: &Value, _share_code: &str) -> ParsedShare {
    let is_folder = v
        .get("isFolder")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| vstr(v.get("isFolder")) == "1" || vstr(v.get("fileType")) == "folder");
    ParsedShare {
        share_id: vstr(v.get("shareId")),
        share_mode: vstr(v.get("shareMode")),
        is_folder,
        file_id: {
            let a = vstr(v.get("fileId"));
            if a.is_empty() {
                vstr(v.get("id"))
            } else {
                a
            }
        },
        file_name: {
            let a = vstr(v.get("fileName"));
            if a.is_empty() {
                vstr(v.get("name"))
            } else {
                a
            }
        },
        access_code: vstr(v.get("accessCode")),
        raw: v.clone(),
    }
}

/// 把分享审核类错误翻译成明确提示（服务端异步审核：`ShareAuditWaiting` / `ShareAuditNotPass`）。
fn map_share_err(e: Error) -> Error {
    let msg = e.to_string();
    if msg.contains("ShareAuditWaiting") || msg.contains("share audit waiting") {
        Error::other(
            "天翼云盘该分享正在审核中（ShareAuditWaiting），请稍后重试解析/转存；审核期间无法访问分享内容",
        )
    } else if msg.contains("ShareAuditNotPass") || msg.contains("share audit not pass") {
        Error::other(
            "天翼云盘该分享未通过审核或被限制访问（ShareAuditNotPass），暂时无法解析/转存；请稍后重试或让分享者重新创建分享",
        )
    } else if msg.contains("ShareNotFound") || msg.contains("not found") {
        Error::not_found("天翼云盘分享不存在或已失效")
    } else {
        e
    }
}

async fn fetch_share_info(
    drive: &TianyiDrive,
    url: &str,
    password: &str,
) -> Result<ParsedShare> {
    let code = session::share_code_from_url(url);
    if code.is_empty() {
        return Err(Error::other("无法从分享链接里解析分享码（应形如 https://cloud.189.cn/t/xxxx）"));
    }
    let v = drive
        .api
        .get(
            "/open/share/getShareInfoByCodeV2.action",
            &[("shareCode", code.clone())],
        )
        .await
        .map_err(map_share_err)?;
    let mut p = parse_share_info_payload(&v, &code);
    // 访问码：优先用户输入；其次服务端在详情里给出的 accessCode
    let code_in = password.trim();
    if !code_in.is_empty() {
        p.access_code = code_in.to_string();
    }
    // 需要访问码时（shareId 为空）先校验
    if p.share_id.is_empty() {
        let ac = p.access_code.clone();
        if ac.is_empty() {
            return Err(Error::other(
                "该天翼云盘分享需要访问码：请填写提取码后重试",
            ));
        }
        let cv = drive
            .api
            .get(
                "/open/share/checkAccessCode.action",
                &[
                    ("shareCode", code.clone()),
                    ("accessCode", ac.clone()),
                ],
            )
            .await
            .map_err(map_share_err)?;
        let sid = vstr(cv.get("shareId"));
        if sid.is_empty() {
            return Err(Error::other("天翼云盘访问码校验失败：未返回 shareId（提取码可能不正确）"));
        }
        p.share_id = sid;
        if p.access_code.is_empty() {
            p.access_code = ac;
        }
    }
    Ok(p)
}

/// 解析分享链接（转存前预览）。
pub(crate) async fn share_info(drive: &TianyiDrive, url: &str, password: &str) -> Result<ShareDetail> {
    let p = fetch_share_info(drive, url, password).await?;
    let mut files: Vec<RemoteEntry> = Vec::new();
    let mut note = String::new();
    if p.is_folder {
        let v = drive
            .api
            .get(
                "/open/share/listShareDir.action",
                &[
                    ("pageNum", "1".to_string()),
                    ("pageSize", "60".to_string()),
                    ("fileId", p.file_id.clone()),
                    ("shareDirFileId", p.file_id.clone()),
                    ("isFolder", "true".to_string()),
                    ("shareId", p.share_id.clone()),
                    ("shareMode", p.share_mode.clone()),
                    ("iconOption", "5".to_string()),
                    ("accessCode", p.access_code.clone()),
                ],
            )
            .await
            .map_err(map_share_err)?;
        if let Some(arr) = v.get("data").and_then(Value::as_array) {
            for it in arr {
                let is_dir = it
                    .get("isFolder")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| vstr(it.get("fileType")) == "folder");
                files.push(entry_from_item(it, is_dir, "/"));
            }
        }
        let total = v.get("recordCount").and_then(Value::as_u64).unwrap_or(0);
        if total > files.len() as u64 {
            note = format!("分享目录共 {total} 项，这里只列出前 {} 项", files.len());
        }
    } else {
        let size = p
            .raw
            .get("fileSize")
            .and_then(Value::as_u64)
            .or_else(|| p.raw.get("size").and_then(Value::as_u64))
            .unwrap_or(0);
        let mut e = RemoteEntry::file(&p.file_name, join_path("/", &p.file_name), size);
        e.id = p.file_id.clone();
        e.raw = Some(p.raw.clone());
        files.push(e);
    }
    let title = if p.file_name.is_empty() {
        "天翼云盘分享".to_string()
    } else if p.is_folder {
        format!("{}（文件夹）", p.file_name)
    } else {
        p.file_name.clone()
    };
    Ok(ShareDetail {
        title,
        url: url.trim().to_string(),
        password: p.access_code.clone(),
        files,
        expire_at: None,
        note,
    })
}

/// 转存分享到自己的网盘目录：`createBatchTask` `type:"SHARE_SAVE"` +
/// `taskInfos` + `targetFolderId` + `shareId`。
pub(crate) async fn save_shared(
    drive: &TianyiDrive,
    url: &str,
    password: &str,
    dest_dir: &str,
) -> Result<OpReport> {
    let dest_path = norm_path(dest_dir);
    let dest_id = files::resolve_dir_id(drive, &dest_path).await?;
    let detail = share_info(drive, url, password).await?;
    let p = fetch_share_info(drive, url, password).await?;
    if detail.files.is_empty() {
        return Err(Error::other("分享内容为空或未解析到文件，无法转存"));
    }
    let infos: Vec<Value> = detail
        .files
        .iter()
        .map(|e| {
            json!({
                "fileId": e.id,
                "fileName": e.name,
                // 分享目录里的条目统一按文件提交；目录条目（isFolder=1）由服务端按 fileId 识别
                "isFolder": if e.is_dir { 1 } else { 0 }
            })
        })
        .collect();
    let ti = serde_json::to_string(&infos)?;
    let submitted = infos.len();
    let v = drive
        .api
        .batch_run("SHARE_SAVE", Some(&ti), Some(&dest_id), Some(&p.share_id))
        .await?;
    let mut rep = OpReport::default();
    let ok = v.get("successedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    let failed = v.get("failedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    rep.ok += ok.min(submitted);
    rep.failed += failed;
    if failed > 0 {
        rep.errors.push(format!("天翼云盘转存有 {failed} 项失败"));
    }
    drive.clear_cache();
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expire_days_mapping() {
        assert_eq!(expire_time_days(0), 7);
        assert_eq!(expire_time_days(1), 1);
        assert_eq!(expire_time_days(7), 7);
        assert_eq!(expire_time_days(30), 2099);
        assert_eq!(expire_time_days(2099), 2099);
        assert_eq!(expire_at_from_days(1, 1000), Some(1000 + 86400));
        assert_eq!(expire_at_from_days(7, 1000), Some(1000 + 7 * 86400));
        assert_eq!(expire_at_from_days(0, 1000), Some(1000 + 7 * 86400));
        assert_eq!(expire_at_from_days(30, 1000), None);
    }

    #[test]
    fn normalize_url_variants() {
        assert_eq!(normalize_share_url("//cloud.189.cn/t/abc"), "https://cloud.189.cn/t/abc");
        assert_eq!(normalize_share_url("https://cloud.189.cn/t/abc"), "https://cloud.189.cn/t/abc");
        assert_eq!(normalize_share_url("cloud.189.cn/t/abc"), "https://cloud.189.cn/t/abc");
        assert_eq!(normalize_share_url(""), "");
    }

    #[test]
    fn share_info_from_list_item_maps_fields() {
        let item = json!({
            "shareId": 12367123285055i64,
            "accessCode": "nh1r",
            "accessURL": "//cloud.189.cn/t/FakeShareUrl22",
            "shortShareUrl": "//cloud.189.cn/t/FakeShareUrl22",
            "fileName": "tianyi_e2e_x",
            "isFolder": true,
            "shareDate": 1798650056000i64,
            "shareMode": 1,
            "shareType": 1
        });
        let s = share_info_from_list_item(&item);
        assert_eq!(s.share_id, "12367123285055");
        assert_eq!(s.url, "https://cloud.189.cn/t/FakeShareUrl22");
        assert_eq!(s.password, "nh1r");
        assert_eq!(s.title, "tianyi_e2e_x");
        assert_eq!(s.expire_at, None);
    }

    #[test]
    fn share_info_from_list_item_fallback_title_and_short_url() {
        let item = json!({"shareId": 1, "shortShareUrl": "//cloud.189.cn/t/x", "fileName": ""});
        let s = share_info_from_list_item(&item);
        assert_eq!(s.url, "https://cloud.189.cn/t/x");
        assert_eq!(s.title, "天翼云盘分享");
        assert_eq!(s.password, "");
    }

    #[test]
    fn parse_share_payload_single_file() {
        let v = json!({
            "res_code": 0,
            "shareId": 999,
            "shareCode": "abc",
            "fileName": "a.pdf",
            "fileId": "777",
            "isFolder": false,
            "shareMode": 1,
            "mediaType": 4
        });
        let p = parse_share_info_payload(&v, "abc");
        assert_eq!(p.share_id, "999");
        assert_eq!(p.file_id, "777");
        assert_eq!(p.file_name, "a.pdf");
        assert!(!p.is_folder);
        assert_eq!(p.share_mode, "1");
    }

    #[test]
    fn parse_share_payload_folder_variants() {
        let v = json!({"shareId": 1, "fileName": "dir", "fileId": 5, "isFolder": true});
        assert!(parse_share_info_payload(&v, "x").is_folder);
        let v = json!({"shareId": 1, "fileName": "dir", "fileId": 5, "isFolder": "1"});
        assert!(parse_share_info_payload(&v, "x").is_folder);
        let v = json!({"shareId": 1, "fileName": "dir", "fileId": 5, "fileType": "folder"});
        assert!(parse_share_info_payload(&v, "x").is_folder);
        let v = json!({"shareId": 1, "fileName": "f", "fileId": 5});
        assert!(!parse_share_info_payload(&v, "x").is_folder);
    }

    #[test]
    fn share_code_parsing_from_various_urls() {
        assert_eq!(session::share_code_from_url("https://cloud.189.cn/t/FakeShareCode1"), "FakeShareCode1");
        assert_eq!(session::share_code_from_url("https://cloud.189.cn/t/FakeShareCode1?x=1"), "FakeShareCode1");
        assert_eq!(session::share_code_from_url("https://cloud.189.cn/web/share?code=abc123"), "abc123");
        assert_eq!(session::share_code_from_url("abc123"), "abc123");
    }

    #[test]
    fn share_info_normalizes_relative_url() {
        let item = json!({"shareId": 7, "accessURL": "//cloud.189.cn/t/z9", "fileName": "n", "accessCode": "c"});
        let s = share_info_from_list_item(&item);
        assert_eq!(s.url, "https://cloud.189.cn/t/z9");
    }
}
