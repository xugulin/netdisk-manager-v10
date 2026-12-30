//! 分享：创建 / 列表 / 取消（含回查）、链接解析、校验与转存。
//!
//! UC 网盘与UC同属阿里 clouddrive 体系，分享协议基本一致，但有几个 UC 特有的点
//! （均已从 UC 网页主 bundle `index.js` 与 share-modal 确认）：
//!
//! * 所有接口都在 `https://pc-api.uc.cn/1/clouddrive`（没有独立的分享域名）；
//! * 分享 URL：`https://drive.uc.cn/s/<pwd_id>`，转存/取详情用 `pwd_id`；
//! * 获取分享令牌：`POST share/sharepage/token`，body `{pwd_id, passcode}`；
//! * 分享详情（**POST**）：`share/sharepage/v2/detail`，body 见 [`share_detail_body`]，
//!   响应 `data.share` + `data.list`，列表项带 `share_fid_token`；
//! * 转存：`POST share/sharepage/save`，body 见 [`save_shared_body`]，
//!   `fid_list` 与 `fid_token_list` 必须配套来自详情列表；
//! * 我的分享：`GET share/mypage/detail`；取消：`POST share/delete {share_ids}`；
//! * 创建分享：`POST share`，body `{fid_list,title,url_type,passcode,expired_type,public_search}`；
//!   `url_type`: 1=公开(无提取码)，2=私密(需提取码)；`expired_type`:
//!   1=永久，2=1天，3=7天，4=30天，5=60天，7=180天；
//!   创建通常是异步任务（`data.task_id`），完成后用 `share/batch {share_ids}` 取详情。
//!
//! 转存自己的分享会被服务端以 41017 拒绝，这里统一映射成可读中文错误。

use crate::files::map_entry;
use crate::{
    as_i64, as_str, as_u64, compact_json, data_of, pair, parse_timestamp_secs, UcDrive, API_BASE,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;
use wp_core::error::ErrorKind;
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

const SHARE_PAGE_SIZE: usize = 100;
const SHARE_PAGES: usize = 5;
/// 转存预览只取第一页；完整转存会再拉全部分页收集 `share_fid_token`。
const SHARE_DETAIL_PAGE_SIZE: usize = 50;
/// 转存是异步任务，给 120 秒。
const SHARE_SAVE_TIMEOUT_SECS: u64 = 120;
/// UC/UC同系「禁止转存自己的分享」业务码。
const CODE_OWN_SHARE: i64 = 41017;
/// UC 网页端分享 URL 主机。
pub(crate) const SHARE_HOST: &str = "https://drive.uc.cn";

// ───────────────────────── 链接解析 ─────────────────────────

fn take_passcode(rest: &str) -> Option<String> {
    let rest = rest.trim_start_matches(|c: char| {
        c == '：' || c == ':' || c == '=' || c == '\'' || c == '"' || c.is_whitespace()
    });
    let mut chars = rest.chars();
    let candidate: String = chars.by_ref().take(4).collect();
    if candidate.chars().count() == 4
        && candidate.chars().all(|c| c.is_ascii_alphanumeric())
        && !chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
    {
        Some(candidate)
    } else {
        None
    }
}

fn extract_share_slug(t: &str) -> Option<String> {
    let lower = t.to_ascii_lowercase();
    for prefix in [
        "https://drive.uc.cn/s/",
        "http://drive.uc.cn/s/",
        "drive.uc.cn/s/",
        "https://drive.uc.cn/share/",
        "http://drive.uc.cn/share/",
        "drive.uc.cn/share/",
        "uc://share/",
    ] {
        if let Some(pos) = lower.find(prefix) {
            let rest = &t[pos + prefix.len()..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    // 兜底：用户直接贴了 slug（8 位以上纯字母数字）。
    if t.len() >= 8 && t.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Some(t.to_string());
    }
    None
}

/// 在 ASCII 文本里找「独立标记」：前面必须是分隔符或行首。
fn find_marker(lower: &str, kw: &str) -> Option<usize> {
    let mut from = 0usize;
    while from < lower.len() {
        let rel = lower[from..].find(kw)?;
        let pos = from + rel;
        let boundary = lower[..pos].chars().next_back().is_none_or(|c| {
            matches!(
                c,
                '?' | '&'
                    | '#'
                    | ':'
                    | '：'
                    | '='
                    | '\''
                    | '"'
                    | ' '
                    | '\t'
                    | '\r'
                    | '\n'
                    | ','
                    | '，'
                    | '('
                    | '（'
            )
        });
        if boundary {
            return Some(pos);
        }
        from = pos + kw.len();
    }
    None
}

fn extract_passcode(t: &str) -> Option<String> {
    // 中文标记优先，避免链接里的 `pwd` 覆盖用户手写的「提取码：xxxx」。
    for kw in ["密码", "提取码", "访问码"] {
        if let Some(pos) = t.find(kw) {
            if let Some(code) = take_passcode(&t[pos + kw.len()..]) {
                return Some(code);
            }
        }
    }
    let lower = t.to_ascii_lowercase();
    for kw in ["pwd=", "passcode=", "password=", "code="] {
        if let Some(pos) = find_marker(&lower, kw) {
            if let Some(code) = take_passcode(&t[pos + kw.len()..]) {
                return Some(code);
            }
        }
    }
    None
}

/// 解析分享链接 → `(pwd_id, 提取码)`。
///
/// 支持：
/// * `https://drive.uc.cn/s/<pwd_id>`（可带 `?pwd=1234`、`密码：1234`）；
/// * `drive.uc.cn/s/<pwd_id>`（省略协议）；
/// * `https://drive.uc.cn/share/<pwd_id>`；
/// * `uc://share/<pwd_id>`；
/// * 直接贴 pwd_id（8 位以上字母数字）。
pub(crate) fn parse_share_link(text: &str) -> Result<(String, Option<String>)> {
    let t = text.trim();
    if t.is_empty() {
        return Err(Error::other("分享链接为空"));
    }
    let slug = extract_share_slug(t).ok_or_else(|| {
        Error::other(format!(
            "无法识别的分享链接：{}",
            t.chars().take(120).collect::<String>()
        ))
    })?;
    Ok((slug, extract_passcode(t)))
}

/// 显式传入的提取码优先于链接里带的；都为空时返回空串（公开分享）。
pub(crate) fn effective_passcode(explicit: &str, link_code: Option<&str>) -> String {
    let explicit = explicit.trim();
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    link_code.unwrap_or("").trim().to_string()
}

pub(crate) fn format_share_url(id: &str) -> String {
    format!("{SHARE_HOST}/s/{}", id.trim())
}

pub(crate) fn delete_share_body(ids: &[String]) -> Value {
    json!({ "share_ids": ids })
}

/// `expire_days` → UC `expired_type`（1=永久,2=1天,3=7天,4=30天,5=60天,7=180天）。
///
/// 非标准天数按不超过请求值的最大档位取整，0 表示永久。
pub(crate) fn expired_type_for_days(expire_days: u32) -> i64 {
    match expire_days {
        0 => 1,
        1..=1 => 2,
        2..=7 => 3,
        8..=30 => 4,
        31..=60 => 5,
        61..=180 => 7,
        _ => 7,
    }
}

/// `expired_type` 对应天数（用于没有 `expired_at` 时估算过期时间）。
pub(crate) fn days_for_expired_type(expired_type: i64) -> Option<i64> {
    match expired_type {
        1 => None,
        2 => Some(1),
        3 => Some(7),
        4 => Some(30),
        5 => Some(60),
        6 => Some(100),
        7 => Some(180),
        _ => None,
    }
}

fn map_share_info(raw: &Value) -> Option<ShareInfo> {
    let share_id = as_str(raw.get("share_id"))
        .filter(|s| !s.is_empty())
        .or_else(|| as_str(raw.get("pwd_id")).filter(|s| !s.is_empty()))?;
    let pwd_id = as_str(raw.get("pwd_id")).unwrap_or_default();
    let url = as_str(raw.get("share_url"))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if pwd_id.is_empty() {
                None
            } else {
                Some(format_share_url(&pwd_id))
            }
        })
        .unwrap_or_default();
    Some(ShareInfo {
        share_id,
        url,
        password: as_str(raw.get("passcode")).unwrap_or_default(),
        expire_at: parse_timestamp_secs(raw.get("expired_at")),
        title: as_str(raw.get("title")).unwrap_or_default(),
    })
}

fn text_of(raw: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = as_str(raw.get(*key)) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

// ───────────────────────── 请求体（纯函数，便于单测） ─────────────────────────

/// `share/sharepage/token` 请求体。
pub(crate) fn share_token_body(slug: &str, passcode: &str) -> Value {
    json!({
        "pwd_id": slug,
        "passcode": passcode,
    })
}

/// `share/sharepage/v2/detail` 的 **POST** 请求体（UC 用 v2/detail）。
pub(crate) fn share_detail_body(
    slug: &str,
    passcode: &str,
    stoken: &str,
    page: usize,
    size: usize,
) -> Value {
    // stoken 在 v2/detail 里通过 query 也可以带上；body 里保留 pwd_id/passcode 与分页参数。
    let _ = stoken;
    json!({
        "pwd_id": slug,
        "passcode": passcode,
        "force": 0,
        "page": page,
        "size": size,
        "fetch_banner": 1,
        "fetch_share": 1,
        "fetch_total": 1,
        "sort": "",
        "banner_platform": "other",
        "pdir_fid": "0",
        "web_platform": "pc",
        "fetch_error_background": 1,
    })
}

/// `share/sharepage/save` 请求体：`fid_list` 与 `fid_token_list` 必须一一对应。
pub(crate) fn save_shared_body(
    slug: &str,
    stoken: &str,
    passcode: &str,
    dest_fid: &str,
    fids: &[String],
    fid_tokens: &[String],
) -> Value {
    let dest_fid = if dest_fid.trim().is_empty() {
        "0"
    } else {
        dest_fid.trim()
    };
    let _ = passcode;
    json!({
        "to_pdir_fid": dest_fid,
        "fid_list": fids,
        "fid_token_list": fid_tokens,
        "pwd_id": slug,
        "stoken": stoken,
        "pdir_fid": "0",
    })
}

/// 创建分享请求体（`url_type`: 1=公开，2=私密；`expired_type` 见 [`expired_type_for_days`]）。
pub(crate) fn create_share_body(
    fids: &[String],
    title: &str,
    passcode: Option<&str>,
    expire_days: u32,
) -> Value {
    let private = passcode.is_some();
    let mut body = json!({
        "fid_list": fids,
        "title": title,
        "url_type": if private { 2 } else { 1 },
        "expired_type": expired_type_for_days(expire_days),
        "public_search": 0,
    });
    if let Some(code) = passcode {
        body["passcode"] = json!(code);
    }
    body
}

/// 我的分享列表查询参数。
pub(crate) fn my_share_params(page: usize, size: usize) -> Vec<(String, String)> {
    vec![
        pair("_page", page.to_string()),
        pair("_size", size.to_string()),
        pair("_order_field", "created_at"),
        pair("_order_type", "desc"),
        pair("_fetch_total", "1"),
        pair("_fetch_notify_follow", "1"),
    ]
}

/// 把 `share/sharepage/v2/detail` 的响应映射成统一模型。
///
/// 真机响应结构（2026-12）：`data.detail_info.share` + `data.detail_info.list`，
/// 总数在 `metadata.detail_meta._total`；同时兼容旧式 `data.share` / `data.list`。
pub(crate) fn map_share_detail(resp: &Value, slug: &str, password: &str) -> ShareDetail {
    let data = data_of(resp);
    let detail_info = data.get("detail_info");
    let share = detail_info
        .and_then(|d| d.get("share"))
        .or_else(|| data.get("share"))
        .unwrap_or(&Value::Null);
    let list = detail_info
        .and_then(|d| d.get("list"))
        .or_else(|| data.get("list"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let files: Vec<RemoteEntry> = list
        .iter()
        .filter_map(|raw| map_entry(raw, "/"))
        .collect();
    let title = text_of(share, &["title", "share_name", "shareName", "name"])
        .or_else(|| text_of(&data, &["title", "share_name", "shareName"]))
        .or_else(|| files.first().map(|f| f.name.clone()))
        .unwrap_or_else(|| slug.to_string());
    let total = as_u64(
        resp.get("metadata")
            .and_then(|m| m.get("detail_meta"))
            .and_then(|m| m.get("_total"))
            .or_else(|| resp.get("metadata").and_then(|m| m.get("_total")))
            .or_else(|| data.get("total")),
    )
    .unwrap_or(files.len() as u64);
    let expire_at = parse_timestamp_secs(
        share
            .get("expired_at")
            .or_else(|| share.get("expire_at"))
            .or_else(|| data.get("expired_at")),
    );
    let note = if files.is_empty() {
        "服务端未返回文件明细（仍可尝试转存）".to_string()
    } else if total > files.len() as u64 {
        format!(
            "共 {total} 项，仅预览前 {} 项；转存会保存分享内全部内容",
            files.len()
        )
    } else {
        String::new()
    };
    ShareDetail {
        title,
        url: format_share_url(slug),
        password: password.to_string(),
        files,
        expire_at,
        note,
    }
}

/// 从分享详情响应的 `list` 中收集 `(fid, share_fid_token)`（转存必需）。
pub(crate) fn collect_share_tokens(resp: &Value) -> (Vec<String>, Vec<String>) {
    let mut fids = Vec::new();
    let mut tokens = Vec::new();
    let data = data_of(resp);
    let list = data
        .get("detail_info")
        .and_then(|d| d.get("list"))
        .or_else(|| data.get("list"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for raw in &list {
        let fid = as_str(raw.get("fid")).or_else(|| as_str(raw.get("file_id")));
        let token = as_str(raw.get("share_fid_token"))
            .or_else(|| as_str(raw.get("fid_token")))
            .or_else(|| as_str(raw.get("share_fid_token")));
        if let (Some(fid), Some(token)) = (fid, token) {
            if !fid.is_empty() && !token.is_empty() {
                fids.push(fid);
                tokens.push(token);
            }
        }
    }
    (fids, tokens)
}

fn is_own_share_error(code: Option<i64>, lower: &str) -> bool {
    code == Some(CODE_OWN_SHARE)
        || lower.contains("自己的分享")
        || lower.contains("转存自己")
        || lower.contains("own share")
}

fn is_passcode_error(lower: &str) -> bool {
    [
        "提取码",
        "访问码",
        "密码",
        "passcode",
        "invalid password",
        "wrong password",
        "incorrect password",
        "password error",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

fn is_share_gone(lower: &str) -> bool {
    [
        "分享不存在",
        "分享已失效",
        "分享已过期",
        "分享被取消",
        "分享已取消",
        "分享文件已删除",
        "分享已被删除",
        "share not found",
        "share not exist",
        "share expired",
        "share has expired",
        "41006",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

/// 把 UC 分享相关业务错误翻译成可读错误。
pub(crate) fn share_error_from_parts(code: Option<i64>, msg: &str, had_passcode: bool) -> Error {
    let msg = msg.trim();
    let lower = msg.to_lowercase();
    if is_own_share_error(code, &lower) {
        return Error::other(
            "不能转存自己的分享：UC 服务端禁止转存自己创建的分享（错误码 41017）。\
             请换用其他账号转存，或直接下载后再上传。",
        );
    }
    if is_passcode_error(&lower) {
        let detail = if msg.is_empty() {
            "服务端拒绝访问该分享".to_string()
        } else {
            format!("{msg}（错误码 {}）", code.unwrap_or(0))
        };
        return Error::other(if had_passcode {
            format!("提取码校验失败：{detail}。请检查提取码是否正确，或分享是否已失效。")
        } else {
            format!("该分享需要提取码或提取码不正确：{detail}。请填写提取码后重试。")
        });
    }
    if is_share_gone(&lower) || code == Some(41006) {
        return Error::not_found(if msg.is_empty() {
            "分享不存在、已过期或被取消".to_string()
        } else {
            format!("分享不存在、已过期或被取消：{msg}")
        });
    }

    let code_suffix = code
        .filter(|c| *c != 0)
        .map(|c| format!("（错误码 {c}）"))
        .unwrap_or_default();
    if msg.is_empty() {
        return if had_passcode {
            Error::other(format!(
                "提取码校验失败：服务端未返回分享访问令牌（stoken）{code_suffix}。\
                 请检查提取码，或确认分享未失效。"
            ))
        } else {
            Error::other(format!(
                "未获取到分享访问令牌（stoken）{code_suffix}：\
                 分享可能需要提取码，或链接已失效/被取消。"
            ))
        };
    }
    if let Some(code) = code.filter(|c| *c != 0) {
        Error::server(code, msg.to_string())
    } else {
        Error::other(msg.to_string())
    }
}

/// 对已有错误做分享语义增强；认证/网络等错误原样保留。
pub(crate) fn map_share_api_error(err: Error, had_passcode: bool) -> Error {
    match err {
        Error::Server { code, msg } => share_error_from_parts(Some(code), &msg, had_passcode),
        Error::NotFound(msg) => {
            if is_share_gone(&msg.to_lowercase()) {
                share_error_from_parts(None, &msg, had_passcode)
            } else {
                Error::NotFound(msg)
            }
        }
        other => other,
    }
}

impl UcDrive {
    pub(crate) async fn create_share_impl(
        &self,
        paths: &[String],
        opts: &ShareOptions,
    ) -> Result<ShareInfo> {
        self.api.ensure_valid()?;
        if paths.is_empty() {
            return Err(Error::other("创建分享失败：文件列表为空"));
        }
        let mut fids = Vec::new();
        for path in paths {
            let entry = self.resolve_retry(path, 2, 400).await?;
            if entry.id.is_empty() || entry.id == "0" {
                return Err(Error::other(format!("不能分享根目录：{path}")));
            }
            fids.push(entry.id);
        }

        let passcode = opts
            .password
            .as_ref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let title = if opts.title.trim().is_empty() {
            "UC网盘分享".to_string()
        } else {
            opts.title.trim().to_string()
        };
        let body = create_share_body(&fids, &title, passcode.as_deref(), opts.expire_days);
        let resp = self.api.post("share", body).await?;
        let data = data_of(&resp);
        let mut share_id = as_str(data.get("share_id"))
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
        let mut done = data.clone();

        // 异步任务：创建成功先返回 task_id，轮询 task 到 finish 后拿 share_id。
        if let Some(task_id) = as_str(data.get("task_id")).filter(|s| !s.is_empty()) {
            let task = self
                .api
                .wait_task_timeout(&task_id, "创建分享", Duration::from_secs(60))
                .await?;
            done = task;
            if share_id.is_empty() {
                share_id = as_str(done.get("share_id"))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default();
            }
        }
        if share_id.is_empty() {
            return Err(Error::other(format!(
                "创建分享未返回 share_id：{}",
                compact_json(&resp)
            )));
        }

        // 回查分享详情：`POST share/password {share_id}` 返回 share_url / pwd_id /
        // passcode / expired_at（`share/batch` 在单条查询时会 500，不用它）。
        let detail = self
            .api
            .post("share/password", json!({"share_id": share_id}))
            .await;
        let mut info = match detail.as_ref().ok().map(data_of) {
            Some(d) => map_share_info(&d).unwrap_or_default(),
            None => ShareInfo::default(),
        };
        // 兜底：`share/password` 失败时回查「我的分享」。
        if info.url.is_empty() {
            if let Ok(list) = self.list_shares_impl().await {
                if let Some(found) = list.into_iter().find(|s| s.share_id == share_id) {
                    info = found;
                }
            }
        }
        if info.share_id.is_empty() {
            info.share_id = share_id.clone();
        } else if info.share_id != share_id {
            // `share/password` 响应没有 share_id，map_share_info 会退回 pwd_id；
            // 这里强制使用真实的 share_id（取消/列表管理都用它）。
            info.share_id = share_id.clone();
        }
        if info.url.is_empty() {
            if let Some(pwd_id) = as_str(done.get("pwd_id")).filter(|s| !s.is_empty()) {
                info.url = format_share_url(&pwd_id);
            }
        }
        if info.password.is_empty() {
            info.password = passcode.clone().unwrap_or_default();
        }
        if info.title.is_empty() {
            info.title = title;
        }
        if info.expire_at.is_none() {
            if let Some(days) = days_for_expired_type(expired_type_for_days(opts.expire_days)) {
                info.expire_at = Some(crate::now_ts() + days * 86_400);
            }
        }
        Ok(info)
    }

    pub(crate) async fn list_shares_impl(&self) -> Result<Vec<ShareInfo>> {
        self.api.ensure_valid()?;
        let mut out = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for page in 1..=SHARE_PAGES {
            let params = my_share_params(page, SHARE_PAGE_SIZE);
            let resp = self.api.get("share/mypage/detail", params).await?;
            let data = data_of(&resp);
            let list = data
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let n = list.len();
            for raw in &list {
                if let Some(info) = map_share_info(raw) {
                    if seen.insert(info.share_id.clone()) {
                        out.push(info);
                    }
                }
            }
            if n < SHARE_PAGE_SIZE {
                break;
            }
        }
        Ok(out)
    }

    /// 回查「我的分享」中仍然存在的 share_id（最多 `pages` 页 × 100）。
    async fn live_share_ids(&self, pages: usize) -> Result<HashSet<String>> {
        let mut live = HashSet::new();
        for page in 1..=pages.max(1) {
            let params = my_share_params(page, 100);
            let resp = self.api.get("share/mypage/detail", params).await?;
            let data = data_of(&resp);
            let list = data
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let n = list.len();
            for raw in &list {
                if let Some(id) = as_str(raw.get("share_id")) {
                    if !id.is_empty() {
                        live.insert(id);
                    }
                }
            }
            if n < 100 {
                break;
            }
        }
        Ok(live)
    }

    pub(crate) async fn cancel_shares_impl(&self, ids: &[String]) -> Result<OpReport> {
        self.api.ensure_valid()?;
        let ids: Vec<String> = ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let mut report = OpReport::default();
        if ids.is_empty() {
            return Ok(report);
        }

        self.api
            .post("share/delete", delete_share_body(&ids))
            .await?;

        // 列表有滞后：最多回查 4 次（每次 1.5 秒）。
        let mut remaining: HashSet<String> = ids.iter().cloned().collect();
        for attempt in 0..4 {
            if remaining.is_empty() {
                break;
            }
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
            if let Ok(live) = self.live_share_ids(3).await {
                remaining.retain(|id| live.contains(id));
            }
        }
        for id in &ids {
            if remaining.contains(id) {
                report.fail(format!("share_id={id}：取消后仍在「我的分享」中"));
            } else {
                report.success();
            }
        }
        Ok(report)
    }

    // ───────────────────────── 分享页（外部分享） ─────────────────────────

    /// `POST share/sharepage/token {pwd_id, passcode}` → `data.token_info.stoken`
    /// （兼容 `data.stoken`）。
    async fn fetch_share_token(&self, slug: &str, passcode: &str) -> Result<String> {
        let had_passcode = !passcode.trim().is_empty();
        let body = share_token_body(slug, passcode);
        let resp = self
            .api
            .post_at(API_BASE, "share/sharepage/token", body)
            .await
            .map_err(|e| map_share_api_error(e, had_passcode))?;
        let data = data_of(&resp);
        let token_info = data.get("token_info");
        if let Some(stoken) = token_info
            .and_then(|t| as_str(t.get("stoken")))
            .or_else(|| as_str(data.get("stoken")))
            .or_else(|| as_str(resp.get("stoken")))
            .filter(|s| !s.trim().is_empty())
        {
            return Ok(stoken);
        }
        let code = as_i64(data.get("code"))
            .or_else(|| as_i64(resp.get("code")))
            .filter(|c| *c != 0);
        let msg = as_str(data.get("message"))
            .or_else(|| as_str(data.get("msg")))
            .or_else(|| as_str(resp.get("message")))
            .or_else(|| as_str(resp.get("msg")))
            .unwrap_or_default();
        Err(share_error_from_parts(code, &msg, had_passcode))
    }

    /// `POST share/sharepage/v2/detail`（UC 用 POST + JSON body）。
    async fn fetch_share_detail_raw(
        &self,
        slug: &str,
        stoken: &str,
        passcode: &str,
        page: usize,
        size: usize,
        had_passcode: bool,
    ) -> Result<Value> {
        let mut body = share_detail_body(slug, passcode, stoken, page, size);
        // stoken 通过 query 也带上（官方 web 的 v2/detail body 不带 stoken，
        // 但服务端两种都接受；带上更稳妥）。
        body["stoken"] = json!(stoken);
        self.api
            .post_at(API_BASE, "share/sharepage/v2/detail", body)
            .await
            .map_err(|e| map_share_api_error(e, had_passcode))
    }

    /// 校验分享链接并预览内容（token → v2/detail）。
    pub(crate) async fn share_info_impl(&self, url: &str, password: &str) -> Result<ShareDetail> {
        self.api.ensure_valid()?;
        let (slug, link_code) = parse_share_link(url)?;
        let passcode = effective_passcode(password, link_code.as_deref());
        let stoken = self.fetch_share_token(&slug, &passcode).await?;
        let resp = self
            .fetch_share_detail_raw(
                &slug,
                &stoken,
                &passcode,
                1,
                SHARE_DETAIL_PAGE_SIZE,
                !passcode.is_empty(),
            )
            .await?;
        Ok(map_share_detail(&resp, &slug, &passcode))
    }

    /// 转存分享内容到 `dest_dir`（不存在则逐级创建）。
    ///
    /// UC 转存需要 `fid_list` 与 `fid_token_list` 成对来自详情列表（`share_fid_token`），
    /// 因此这里先分页拉全部分享文件，再提交 `share/sharepage/save`。
    pub(crate) async fn save_shared_impl(
        &self,
        url: &str,
        password: &str,
        dest_dir: &str,
    ) -> Result<OpReport> {
        self.api.ensure_valid()?;
        let (slug, link_code) = parse_share_link(url)?;
        let passcode = effective_passcode(password, link_code.as_deref());
        let had_passcode = !passcode.is_empty();

        // 目标目录必须先解析/创建成 fid；根目录 fid=0。
        let dest = self.ensure_dir_entry(dest_dir).await?;
        let dest_fid = if dest.id.trim().is_empty() {
            "0".to_string()
        } else {
            dest.id
        };

        let stoken = self.fetch_share_token(&slug, &passcode).await?;
        // 分页收集全部 fid + share_fid_token。
        let mut all_fids: Vec<String> = Vec::new();
        let mut all_tokens: Vec<String> = Vec::new();
        for page in 1..=SHARE_PAGES {
            let resp = self
                .fetch_share_detail_raw(
                    &slug,
                    &stoken,
                    &passcode,
                    page,
                    SHARE_DETAIL_PAGE_SIZE,
                    had_passcode,
                )
                .await?;
            let (fids, tokens) = collect_share_tokens(&resp);
            let data = data_of(&resp);
            let n = data
                .get("detail_info")
                .and_then(|d| d.get("list"))
                .or_else(|| data.get("list"))
                .and_then(Value::as_array)
                .map(|l| l.len())
                .unwrap_or(0);
            all_fids.extend(fids);
            all_tokens.extend(tokens);
            if n < SHARE_DETAIL_PAGE_SIZE {
                break;
            }
        }
        if all_fids.is_empty() || all_fids.len() != all_tokens.len() {
            return Err(Error::other(
                "未从分享详情取到可转存的文件/令牌（fid_list 与 fid_token_list 为空或不匹配）；\
                 分享可能已失效，或该分享受保护",
            ));
        }
        let body = save_shared_body(
            &slug,
            &stoken,
            &passcode,
            &dest_fid,
            &all_fids,
            &all_tokens,
        );
        let resp = self
            .api
            .post_at(API_BASE, "share/sharepage/save", body)
            .await
            .map_err(|e| map_share_api_error(e, had_passcode))?;
        let data = data_of(&resp);
        let task_id = as_str(data.get("task_id"))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_default();
        if task_id.is_empty() {
            // 没有 task_id：服务端按同步处理，视为成功。
            self.invalidate_cache();
            return Ok(OpReport {
                ok: 1,
                ..Default::default()
            });
        }

        match self
            .api
            .wait_task_timeout(
                &task_id,
                "转存",
                Duration::from_secs(SHARE_SAVE_TIMEOUT_SECS),
            )
            .await
        {
            Ok(_) => {
                self.invalidate_cache();
                Ok(OpReport {
                    ok: 1,
                    ..Default::default()
                })
            }
            Err(e) => {
                let mapped = map_share_api_error(e, had_passcode);
                if mapped.is_auth() || matches!(mapped.kind(), ErrorKind::Network | ErrorKind::Io) {
                    return Err(mapped);
                }
                let mut report = OpReport::default();
                report.fail(format!("转存失败：{mapped}"));
                Ok(report)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_share_links() {
        let (id, code) = parse_share_link("https://drive.uc.cn/s/292d917b145c 密码：1234").unwrap();
        assert_eq!(id, "292d917b145c");
        assert_eq!(code.as_deref(), Some("1234"));

        let (id, code) = parse_share_link("uc://share/abc123def456").unwrap();
        assert_eq!(id, "abc123def456");
        assert!(code.is_none());

        let (id, code) =
            parse_share_link("https://drive.uc.cn/s/abcdef123456?pwd=9999 提取码: abcd").unwrap();
        assert_eq!(id, "abcdef123456");
        assert_eq!(code.as_deref(), Some("abcd"));

        let (id, code) = parse_share_link("https://drive.uc.cn/s/abc123def456?pwd=9876").unwrap();
        assert_eq!(id, "abc123def456");
        assert_eq!(code.as_deref(), Some("9876"));

        let (id, code) = parse_share_link("drive.uc.cn/s/abc123def456 提取码：4321").unwrap();
        assert_eq!(id, "abc123def456");
        assert_eq!(code.as_deref(), Some("4321"));

        // 3 位提取码不合法 → 不当作提取码。
        let (_, code) = parse_share_link("https://drive.uc.cn/s/abc123def456?pwd=123").unwrap();
        assert!(code.is_none());

        // slug 内含 code 不应被当作提取码。
        let (id, code) = parse_share_link("https://drive.uc.cn/s/code1234").unwrap();
        assert_eq!(id, "code1234");
        assert!(code.is_none());

        // 非 UC 域名的链接不应被识别为 UC 分享。
        assert!(parse_share_link("https://example.com/s/abcdef123456").is_err());
    }

    #[test]
    fn effective_passcode_prefers_explicit_argument() {
        assert_eq!(effective_passcode("abcd", Some("9999")), "abcd");
        assert_eq!(effective_passcode("  ", Some("9999")), "9999");
        assert_eq!(effective_passcode("", None), "");
        assert_eq!(effective_passcode("  abcd  ", None), "abcd");
    }

    #[test]
    fn expired_type_mapping() {
        assert_eq!(expired_type_for_days(0), 1);
        assert_eq!(expired_type_for_days(1), 2);
        assert_eq!(expired_type_for_days(7), 3);
        assert_eq!(expired_type_for_days(8), 4);
        assert_eq!(expired_type_for_days(30), 4);
        assert_eq!(expired_type_for_days(31), 5);
        assert_eq!(expired_type_for_days(60), 5);
        assert_eq!(expired_type_for_days(61), 7);
        assert_eq!(expired_type_for_days(180), 7);
        assert_eq!(expired_type_for_days(365), 7);
        assert_eq!(days_for_expired_type(1), None);
        assert_eq!(days_for_expired_type(3), Some(7));
        assert_eq!(days_for_expired_type(7), Some(180));
    }

    #[test]
    fn create_share_body_contract() {
        let fids = vec!["f1".to_string(), "f2".to_string()];
        let public = create_share_body(&fids, "标题", None, 7);
        assert_eq!(public["fid_list"], json!(["f1", "f2"]));
        assert_eq!(public["title"], "标题");
        assert_eq!(public["url_type"], 1);
        assert_eq!(public["expired_type"], 3);
        assert_eq!(public["public_search"], 0);
        assert!(public.get("passcode").is_none());

        let private = create_share_body(&fids, "t", Some("abcd"), 0);
        assert_eq!(private["url_type"], 2);
        assert_eq!(private["passcode"], "abcd");
        assert_eq!(private["expired_type"], 1);
    }

    #[test]
    fn share_detail_and_save_body_contract() {
        let body = share_detail_body("slug1", "abcd", "st-1", 2, 50);
        assert_eq!(body["pwd_id"], "slug1");
        assert_eq!(body["passcode"], "abcd");
        assert_eq!(body["page"], 2);
        assert_eq!(body["size"], 50);
        assert_eq!(body["pdir_fid"], "0");
        assert_eq!(body["fetch_banner"], 1);
        assert_eq!(body["fetch_share"], 1);
        assert_eq!(body["fetch_total"], 1);
        assert_eq!(body["web_platform"], "pc");
        assert_eq!(body["banner_platform"], "other");
        assert_eq!(body["fetch_error_background"], 1);

        let save = save_shared_body(
            "slug1",
            "st-1",
            "abcd",
            "dest-fid",
            &["f1".into(), "f2".into()],
            &["tok1".into(), "tok2".into()],
        );
        assert_eq!(save["to_pdir_fid"], "dest-fid");
        assert_eq!(save["fid_list"], json!(["f1", "f2"]));
        assert_eq!(save["fid_token_list"], json!(["tok1", "tok2"]));
        assert_eq!(save["pwd_id"], "slug1");
        assert_eq!(save["stoken"], "st-1");
        assert_eq!(save["pdir_fid"], "0");

        // 空目标目录默认根目录。
        let save_root = save_shared_body("s", "t", "", "", &["f".into()], &["tk".into()]);
        assert_eq!(save_root["to_pdir_fid"], "0");

        let token = share_token_body("slug1", "abcd");
        assert_eq!(token, json!({"pwd_id": "slug1", "passcode": "abcd"}));
    }

    #[test]
    fn my_share_params_contract() {
        let p = my_share_params(2, 100);
        let get = |k: &str| p.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
        assert_eq!(get("_page"), Some("2"));
        assert_eq!(get("_size"), Some("100"));
        assert_eq!(get("_order_field"), Some("created_at"));
        assert_eq!(get("_order_type"), Some("desc"));
        assert_eq!(get("_fetch_total"), Some("1"));
    }

    #[test]
    fn map_share_detail_fields_and_note() {
        // 真机结构：data.detail_info.share + data.detail_info.list。
        let resp = json!({
            "status": 200, "code": 0,
            "data": {
                "detail_info": {
                    "share": {"title": "资料", "pwd_id": "slug1", "expired_at": 1798761600i64},
                    "list": [
                        {"fid": "f1", "file_name": "a.txt", "size": 12, "dir": false, "file_type": 1, "share_fid_token": "t1"},
                        {"fid": "f2", "file_name": "目录", "dir": true, "file_type": 0, "share_fid_token": "t2"}
                    ]
                }
            },
            "metadata": {"detail_meta": {"_total": 2, "_page": 1, "_size": 50}}
        });
        let d = map_share_detail(&resp, "slug1", "1234");
        assert_eq!(d.title, "资料");
        assert_eq!(d.url, "https://drive.uc.cn/s/slug1");
        assert_eq!(d.password, "1234");
        assert_eq!(d.files.len(), 2);
        assert!(d.files[1].is_dir);
        assert_eq!(d.expire_at, Some(1798761600));
        assert!(d.note.is_empty());

        let (fids, tokens) = collect_share_tokens(&resp);
        assert_eq!(fids, vec!["f1", "f2"]);
        assert_eq!(tokens, vec!["t1", "t2"]);

        // 兼容旧式 data.share/data.list 结构。
        let legacy = json!({
            "data": {
                "share": {"title": "旧式"},
                "list": [{"fid": "f1", "file_name": "a.txt", "dir": false, "share_fid_token": "t1"}]
            }
        });
        let dl = map_share_detail(&legacy, "s", "");
        assert_eq!(dl.title, "旧式");
        assert_eq!(dl.files.len(), 1);
        assert_eq!(collect_share_tokens(&legacy).0, vec!["f1"]);

        // 无 list：给出提示，不 panic。
        let empty = map_share_detail(&json!({"data": {"share": {}}}), "slug2", "");
        assert!(empty.note.contains("未返回文件明细"));
        assert!(collect_share_tokens(&json!({"data": {}})).0.is_empty());
    }

    #[test]
    fn map_share_collect_tokens_falls_back_to_fid_token() {
        let resp = json!({
            "data": {
                "list": [
                    {"fid": "f1", "file_name": "a", "fid_token": "legacy"},
                    {"fid": "f2", "file_name": "b", "share_fid_token": "modern"},
                    {"fid": "f3", "file_name": "c"}
                ]
            }
        });
        let (fids, tokens) = collect_share_tokens(&resp);
        assert_eq!(fids, vec!["f1", "f2"]);
        assert_eq!(tokens, vec!["legacy", "modern"]);
    }

    #[test]
    fn share_error_mapping_is_readable() {
        let own = share_error_from_parts(Some(41017), "用户禁止转存自己的分享", false);
        assert!(own.to_string().contains("不能转存自己的分享"), "{own}");

        let code = share_error_from_parts(None, "提取码错误", true);
        assert!(code.to_string().contains("提取码校验失败"), "{code}");

        let need = share_error_from_parts(None, "需要提取码", false);
        assert!(need.to_string().contains("需要提取码"), "{need}");

        let gone = share_error_from_parts(Some(41006), "分享不存在", true);
        assert_eq!(gone.kind(), ErrorKind::NotFound);
        assert!(gone.to_string().contains("分享不存在"), "{gone}");

        let other = share_error_from_parts(Some(500), "系统繁忙", false);
        assert!(matches!(other, Error::Server { code: 500, .. }));
    }

    #[test]
    fn missing_stoken_errors_are_actionable() {
        let e = share_error_from_parts(None, "", false);
        assert!(e.to_string().contains("stoken"), "{e}");
        assert!(e.to_string().contains("提取码"), "{e}");
        let e = share_error_from_parts(None, "", true);
        assert!(e.to_string().contains("提取码校验失败"), "{e}");
    }

    #[test]
    fn share_url_and_delete_body() {
        assert_eq!(format_share_url("slug-x"), "https://drive.uc.cn/s/slug-x");
        let ids = vec!["a".to_string(), "b".to_string()];
        let body = delete_share_body(&ids);
        assert_eq!(body, json!({"share_ids": ["a", "b"]}));
        let _ = as_u64(None);
        let _ = as_str(None);
        let _ = compact_json(&json!({}));
    }

    #[test]
    fn map_share_list_item() {
        let raw = json!({
            "share_id": "sid1",
            "pwd_id": "slug1",
            "share_url": "https://drive.uc.cn/s/slug1",
            "passcode": "1234",
            "title": "分享标题",
            "expired_at": 1798761600i64
        });
        let info = map_share_info(&raw).unwrap();
        assert_eq!(info.share_id, "sid1");
        assert_eq!(info.url, "https://drive.uc.cn/s/slug1");
        assert_eq!(info.password, "1234");
        assert_eq!(info.title, "分享标题");
        assert_eq!(info.expire_at, Some(1798761600));

        // 没有 share_url 时按 pwd_id 拼。
        let raw2 = json!({"share_id": "sid2", "pwd_id": "slug2"});
        let info2 = map_share_info(&raw2).unwrap();
        assert_eq!(info2.url, "https://drive.uc.cn/s/slug2");
    }
}
