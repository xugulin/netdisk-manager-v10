//! 分享：创建 / 列表 / 取消 / 解析预览 / 转存。
//!
//! 关键差异（协议 §4.7）：
//! * 取消分享必须用响应里的纯数字 `id`（不是带 `_userId` 后缀的 `shareId`）；
//! * 分享 URL 优先用服务端 `shareUrl`，不要在客户端重复拼 `_userId`；
//! * `shareType`：0 无密码 / 2 自定义密码（1 随机密码没有 UI 入口）。
//! * `trafficLimit` 是字符串字节数（默认 "0"）。

use serde_json::{json, Value};
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::util::{base_name, now_ts};
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

use crate::files::{self, first_str};
use crate::{as_i64, data_or_self, GuangyaDrive};

/// 创建分享。
pub(crate) async fn create_share(
    drive: &GuangyaDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    if paths.is_empty() {
        return Err(Error::other("分享文件列表不能为空"));
    }
    let mut ids = Vec::new();
    for path in paths {
        let entry = files::resolve_entry(drive, path).await?;
        if entry.id.is_empty() {
            return Err(Error::other("不能分享根目录"));
        }
        ids.push(entry.id);
    }
    let title = if opts.title.trim().is_empty() {
        base_name(&paths[0])
    } else {
        opts.title.trim().to_string()
    };
    let body = build_share_body(&ids, &title, opts.expire_days, opts.password.as_deref());
    let value = drive.api_post("/userres/v1/share_file", body, &[]).await?;
    let data = data_or_self(&value);
    if data.get("shareUrl").and_then(Value::as_str).is_none() {
        return Err(Error::server(
            0,
            format!("创建分享失败：{}", crate::snippet(&value.to_string(), 300)),
        ));
    }
    Ok(parse_share(data, &title, opts.password.as_deref()))
}

/// 列出全部分享（分页 50）。
pub(crate) async fn list_shares(drive: &GuangyaDrive) -> Result<Vec<ShareInfo>> {
    let mut out = Vec::new();
    let mut page = 0u32;
    loop {
        let body = json!({ "page": page, "pageSize": 50 });
        let value = drive
            .api_post("/userres/v1/get_share_list", body, &[])
            .await?;
        let data = data_or_self(&value);
        let parsed = parse_share_list(data);
        let count = parsed.len();
        out.extend(parsed);
        let total = data.get("total").and_then(as_i64).unwrap_or(-1);
        if count < 50 || (total >= 0 && out.len() as i64 >= total) {
            break;
        }
        page += 1;
        if page > 100 {
            break;
        }
    }
    Ok(out)
}

/// 取消分享（`id` 允许带后缀，会自动取纯数字前缀）。
pub(crate) async fn cancel_shares(drive: &GuangyaDrive, ids: &[String]) -> Result<OpReport> {
    let clean: Vec<String> = ids
        .iter()
        .map(|s| share_numeric_id(s))
        .filter(|s| !s.is_empty())
        .collect();
    if clean.is_empty() {
        return Err(Error::other("没有要取消的分享 ID"));
    }
    let body = json!({ "ids": clean });
    drive
        .api_post("/userres/v1/delete_share", body, &[])
        .await?;
    let mut report = OpReport::default();
    for _ in 0..clean.len() {
        report.success();
    }
    Ok(report)
}

/// 从分享链接提取 shareId / 提取码。链接形如 `https://www.guangyapan.com/s/<id>`。
pub(crate) fn parse_share_link(url: &str, password: &str) -> (String, String) {
    let raw = url.trim();
    let mut id = raw.to_string();
    if let Some(pos) = raw.find("/s/") {
        id = raw[pos + 3..]
            .split(['?', '#', '/'])
            .next()
            .unwrap_or("")
            .to_string();
    } else if raw.starts_with("http://") || raw.starts_with("https://") {
        id = raw
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("")
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .to_string();
    }
    let mut pwd = password.trim().to_string();
    if pwd.is_empty() {
        for key in ["pwd=", "code=", "password="] {
            if let Some(pos) = raw.find(key) {
                pwd = raw[pos + key.len()..]
                    .split(['&', '#'])
                    .next()
                    .unwrap_or("")
                    .to_string();
                break;
            }
        }
    }
    (id, pwd)
}

/// 分享相关业务错误的结构化映射（纯逻辑，便于单测）。
///
/// * `Error::Server { code: 204, .. }`：同账号转存自己的分享被服务端拒绝
///   （HTTP 204 空响应也会落成 code=204）→ 可读且不可重试的 `Other`；
/// * `Error::Server { code: 209, .. }`：提取码错误 → `Auth`。
///
/// 只认结构化的 `code`，不按消息文本里的数字做 `contains` 匹配，避免
/// request-id 中恰好出现 `209`/`204` 时误判。
pub(crate) fn map_share_error(e: Error) -> Error {
    match e {
        Error::Server { code: 204, .. } => {
            Error::other("不能转存自己的分享（请用其他账号分享后转存）")
        }
        Error::Server { code: 209, .. } => Error::auth("光鸭分享提取码错误"),
        other => other,
    }
}

/// 获取分享访问令牌的错误映射（纯逻辑）。
///
/// 先按结构化业务码映射（209 → Auth）；另外兼容服务端只回文本提示
/// （“提取码”/“passcode”）而未带 209 业务码的响应。
pub(crate) fn map_share_access_error(e: Error) -> Error {
    let mapped = map_share_error(e);
    if mapped.is_auth() {
        return mapped;
    }
    let text = mapped.to_string();
    if text.contains("提取码") || text.contains("passcode") {
        Error::auth("光鸭分享提取码错误")
    } else {
        mapped
    }
}

async fn share_access_token(
    drive: &GuangyaDrive,
    share_id: &str,
    password: &str,
) -> Result<String> {
    let value = drive
        .api_post(
            "/userres/v1/get_share_access_token",
            json!({"shareId": share_id, "code": password}),
            &[],
        )
        .await
        .map_err(map_share_access_error)?;
    let data = data_or_self(&value);
    first_str(data, &["accessToken", "access_token"])
        .or_else(|| first_str(&value, &["accessToken", "access_token"]))
        .ok_or_else(|| Error::other("光鸭分享访问令牌缺失"))
}

/// 解析分享摘要响应中的标题与过期时间（纯逻辑）。
///
/// `get_share_summary` 有时把字段放在 `data` 里、有时直接放顶层，统一走
/// `data_or_self`。过期时间规则与 `parse_share` 一致：`validateDuration > 0`
/// 时为 `createTime + validateDuration`，否则视为永久（None）。
pub(crate) fn parse_share_summary(v: &Value) -> (String, Option<i64>) {
    let data = data_or_self(v);
    // 摘要接口有时把字段放在 data 里、有时直接放顶层（甚至 data 为空对象），
    // 因此 data 缺失的字段再回退到顶层取一次。
    let title = first_str(data, &["title", "shareName", "name"])
        .or_else(|| first_str(v, &["title", "shareName", "name"]))
        .unwrap_or_default();
    let create_time = data
        .get("createTime")
        .and_then(as_i64)
        .or_else(|| v.get("createTime").and_then(as_i64));
    let duration = data
        .get("validateDuration")
        .and_then(as_i64)
        .or_else(|| v.get("validateDuration").and_then(as_i64))
        .unwrap_or(0);
    let expire_at = if duration > 0 {
        Some(create_time.unwrap_or_else(now_ts) + duration)
    } else {
        None
    };
    (title, expire_at)
}

/// 取分享摘要（标题与过期时间，原 `share_title`）。
/// 失败时记录 debug 日志并回退为空，不阻断预览。
async fn share_summary(drive: &GuangyaDrive, share_id: &str) -> (String, Option<i64>) {
    match drive
        .api_post(
            "/userres/v1/get_share_summary",
            json!({"shareId": share_id}),
            &[],
        )
        .await
    {
        Ok(v) => parse_share_summary(&v),
        Err(e) => {
            wp_core::log_debug!("光鸭", "获取分享摘要失败（忽略，标题/过期时间回退）：{e}");
            (String::new(), None)
        }
    }
}

async fn share_files(
    drive: &GuangyaDrive,
    share_id: &str,
    password: &str,
) -> Result<(String, Vec<RemoteEntry>)> {
    let token = share_access_token(drive, share_id, password).await?;
    let mut out = Vec::new();
    let mut page = 0u32;
    let mut seen_keys = std::collections::HashSet::new();
    let mut last_cursor: Option<String> = None;
    for _ in 0..100 {
        let value = drive
            .api_post(
                "/userres/v1/get_share_page_files_list",
                json!({
                    "parentId": "",
                    "page": page,
                    "pageSize": 100,
                    "orderBy": 0,
                    "sortType": 0,
                    "accessToken": token,
                }),
                &[],
            )
            .await?;
        let data = data_or_self(&value);
        let entries = files::entries_from_data(data, "/");
        let count = entries.len();
        // 翻页保护：服务端若返回重复 cursor，或整页条目都已出现过，立即停止，
        // 避免异常响应导致重复追加同一页/空转 100 次。
        let cursor = first_str(data, &["nextCursor", "next_cursor", "cursor"]).unwrap_or_default();
        let repeated_cursor = !cursor.is_empty() && last_cursor.as_deref() == Some(cursor.as_str());
        let mut fresh = Vec::new();
        for e in entries {
            let key = if e.id.is_empty() {
                format!("name:{}", e.name)
            } else {
                format!("id:{}", e.id)
            };
            if seen_keys.insert(key) {
                fresh.push(e);
            }
        }
        let new_count = fresh.len();
        out.extend(fresh);
        if repeated_cursor || (count > 0 && new_count == 0) {
            wp_core::log_debug!(
                "光鸭",
                "分享 {share_id} 分页未前进（重复 cursor 或整页条目重复），停止翻页"
            );
            break;
        }
        if !cursor.is_empty() {
            last_cursor = Some(cursor);
        }
        let has_more = data.get("hasMore").and_then(Value::as_bool);
        if count == 0 || has_more == Some(false) || (has_more.is_none() && count < 100) {
            break;
        }
        page += 1;
    }
    Ok((token, out))
}

/// 解析分享链接（转存前预览）。
pub(crate) async fn share_info(
    drive: &GuangyaDrive,
    url: &str,
    password: &str,
) -> Result<ShareDetail> {
    let (share_id, pwd) = parse_share_link(url, password);
    if share_id.is_empty() {
        return Err(Error::other("无法识别光鸭分享链接/分享 id"));
    }
    let (title, expire_at) = share_summary(drive, &share_id).await;
    let (_, files) = share_files(drive, &share_id, &pwd).await?;
    Ok(ShareDetail {
        title,
        url: if url.contains("guangyapan.com") {
            url.to_string()
        } else {
            format!("https://www.guangyapan.com/s/{share_id}")
        },
        password: pwd,
        files,
        expire_at,
        note: format!("光鸭分享 {share_id}"),
    })
}

/// 转存分享：`restore_share`，body 用分享访问令牌，Authorization 用账号令牌。
pub(crate) async fn save_shared(
    drive: &GuangyaDrive,
    url: &str,
    password: &str,
    dest_dir: &str,
) -> Result<OpReport> {
    let (share_id, pwd) = parse_share_link(url, password);
    if share_id.is_empty() {
        return Err(Error::other("无法识别光鸭分享链接/分享 id"));
    }
    // 先解析/获取分享文件（校验链接、提取码与可转存内容），再建目标目录：
    // 坏链接、错误提取码或空分享不会在网盘里留下空目录。
    let (token, entries) = share_files(drive, &share_id, &pwd).await?;
    let ids: Vec<String> = entries
        .iter()
        .map(|e| e.id.clone())
        .filter(|id| !id.trim().is_empty())
        .collect();
    if ids.is_empty() {
        return Err(Error::other("光鸭分享中没有可转存的文件"));
    }
    let dest = files::ensure_dir(drive, dest_dir).await?;
    let value = drive
        .api_post(
            "/userres/v1/restore_share",
            json!({
                "accessToken": token,
                "fileIds": ids,
                "parentId": dest.id,
            }),
            &[],
        )
        .await
        .map_err(map_share_error)?;
    files::wait_task_if_any(drive, &value, files::TASK_WAIT_TIMEOUT_LONG).await?;
    let mut report = OpReport::default();
    for _ in 0..ids.len() {
        report.success();
    }
    Ok(report)
}

/// 创建分享请求体（纯逻辑，便于单测）。
pub(crate) fn build_share_body(
    ids: &[String],
    title: &str,
    expire_days: u32,
    password: Option<&str>,
) -> Value {
    let mut body = json!({
        "fileIds": ids,
        "title": title,
        "validateDuration": expire_days_to_secs(expire_days),
        "shareType": 0,
        "trafficLimit": "0",
        "maxRestoreCount": 0,
        "downloadType": 1,
        "enableShareCode": false,
        "shareCode": "",
    });
    let pwd = password.unwrap_or("").trim();
    if !pwd.is_empty() {
        body["shareType"] = json!(2);
        body["code"] = json!(pwd);
        body["autoFillCode"] = json!(false);
    }
    body
}

/// 有效期天数 → 秒；0 = 永久。
pub(crate) fn expire_days_to_secs(days: u32) -> i64 {
    if days == 0 {
        0
    } else {
        (days as i64).saturating_mul(86_400)
    }
}

/// 分享条目映射。
pub(crate) fn parse_share(v: &Value, fallback_title: &str, password: Option<&str>) -> ShareInfo {
    let raw_id = str_field(v, &["id"]);
    let share_id = if raw_id.is_empty() {
        str_field(v, &["shareId"])
    } else {
        raw_id
    };
    let share_url = str_field(v, &["shareUrl"]);
    let url = if !share_url.is_empty() {
        share_url
    } else {
        let sid = {
            let s = str_field(v, &["shareId"]);
            if s.is_empty() {
                share_id.clone()
            } else {
                s
            }
        };
        if sid.is_empty() {
            String::new()
        } else {
            format!("https://www.guangyapan.com/s/{sid}")
        }
    };
    let code = {
        let c = str_field(v, &["code"]);
        if !c.is_empty() {
            c
        } else {
            password.unwrap_or("").trim().to_string()
        }
    };
    let create_time = v.get("createTime").and_then(as_i64);
    let duration = v.get("validateDuration").and_then(as_i64).unwrap_or(0);
    let expire_at = if duration > 0 {
        Some(create_time.unwrap_or_else(now_ts) + duration)
    } else {
        None
    };
    let title = {
        let t = str_field(v, &["title"]);
        if t.is_empty() {
            fallback_title.to_string()
        } else {
            t
        }
    };
    ShareInfo {
        share_id,
        url,
        password: code,
        expire_at,
        title,
    }
}

/// 分享列表解析。
pub(crate) fn parse_share_list(data: &Value) -> Vec<ShareInfo> {
    data.get("list")
        .and_then(Value::as_array)
        .map(|list| list.iter().map(|v| parse_share(v, "", None)).collect())
        .unwrap_or_default()
}

/// 取消分享用的纯数字 ID：`123_u456` → `123`。
pub(crate) fn share_numeric_id(raw: &str) -> String {
    let s = raw.trim();
    let prefix = s.split('_').next().unwrap_or(s).trim();
    if !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()) {
        prefix.to_string()
    } else {
        s.to_string()
    }
}

fn str_field(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        let Some(val) = v.get(*k) else { continue };
        let s = match val {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_body_password_and_expiry() {
        let ids = vec!["f1".to_string(), "f2".to_string()];
        let no_pwd = build_share_body(&ids, "标题", 0, None);
        assert_eq!(no_pwd["shareType"], 0);
        assert_eq!(no_pwd["validateDuration"], 0);
        assert_eq!(no_pwd["trafficLimit"], "0");
        assert!(no_pwd.get("code").is_none());
        assert!(no_pwd.get("autoFillCode").is_none());

        let pwd = build_share_body(&ids, "标题", 7, Some(" 8888 "));
        assert_eq!(pwd["shareType"], 2);
        assert_eq!(pwd["code"], "8888");
        assert_eq!(pwd["autoFillCode"], false);
        assert_eq!(pwd["validateDuration"], 7 * 86_400);
        assert_eq!(pwd["fileIds"].as_array().unwrap().len(), 2);

        // 空白密码按无密码处理
        assert_eq!(build_share_body(&ids, "", 1, Some("   "))["shareType"], 0);
        assert_eq!(expire_days_to_secs(30), 2_592_000);
    }

    #[test]
    fn share_parsing() {
        let data = json!({
            "id":"123456789",
            "shareId":"123456789_u777",
            "shareUrl":"https://www.guangyapan.com/s/123456789_u777",
            "title":"电影",
            "code":"8888",
            "createTime":1700000000,
            "validateDuration":86400,
            "shareStatus":1
        });
        let s = parse_share(&data, "fallback", Some("ignored"));
        assert_eq!(s.share_id, "123456789");
        assert_eq!(s.url, "https://www.guangyapan.com/s/123456789_u777");
        assert_eq!(s.password, "8888");
        assert_eq!(s.expire_at, Some(1_700_086_400));
        assert_eq!(s.title, "电影");

        let data = json!({"shareId":"abc","validateDuration":0});
        let s = parse_share(&data, "回退标题", None);
        assert_eq!(s.share_id, "abc");
        assert_eq!(s.url, "https://www.guangyapan.com/s/abc");
        assert_eq!(s.title, "回退标题");
        assert_eq!(s.expire_at, None);
        assert!(s.password.is_empty());
    }

    #[test]
    fn share_list_parsing() {
        let data =
            json!({"list":[{"id":"1","shareUrl":"u1"},{"id":"2","shareUrl":"u2"}],"total":2});
        let list = parse_share_list(&data);
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].url, "u2");
        assert!(parse_share_list(&json!({"list":null})).is_empty());
    }

    #[test]
    fn numeric_id_cleaning() {
        assert_eq!(share_numeric_id("123_u456"), "123");
        assert_eq!(share_numeric_id(" 123 "), "123");
        assert_eq!(share_numeric_id("abc"), "abc");
        assert_eq!(share_numeric_id(""), "");
    }

    // ---- 新增：分享链接解析纯逻辑 / 离线校验 ----

    #[test]
    fn parse_share_link_s_url_variants() {
        // 标准 /s/ 短链
        assert_eq!(
            parse_share_link("https://www.guangyapan.com/s/abc123_u999", ""),
            ("abc123_u999".to_string(), String::new())
        );
        // 无 scheme 的 /s/ 链接
        assert_eq!(
            parse_share_link("www.guangyapan.com/s/abc123", ""),
            ("abc123".to_string(), String::new())
        );
        // 尾部斜杠、查询串、片段都不进入 id
        assert_eq!(
            parse_share_link("https://www.guangyapan.com/s/abc123/?from=app", ""),
            ("abc123".to_string(), String::new())
        );
        assert_eq!(
            parse_share_link("https://www.guangyapan.com/s/abc123#frag", ""),
            ("abc123".to_string(), String::new())
        );
        // 首尾空白先 trim
        assert_eq!(
            parse_share_link("  https://www.guangyapan.com/s/trimmed  ", ""),
            ("trimmed".to_string(), String::new())
        );
        // 非 /s/ 的 http 链接退回取最后一段
        assert_eq!(
            parse_share_link("https://www.guangyapan.com/share/xyz789/", ""),
            ("xyz789".to_string(), String::new())
        );
    }

    #[test]
    fn parse_share_link_bare_id_and_blank() {
        // 裸分享 id 原样返回
        assert_eq!(
            parse_share_link("123456789_u777", ""),
            ("123456789_u777".to_string(), String::new())
        );
        assert_eq!(
            parse_share_link("  abc123  ", ""),
            ("abc123".to_string(), String::new())
        );
        // 裸 id + 显式提取码
        assert_eq!(
            parse_share_link("abc123", "8888"),
            ("abc123".to_string(), "8888".to_string())
        );
        // 空串 / 纯空白
        assert_eq!(parse_share_link("", ""), (String::new(), String::new()));
        assert_eq!(
            parse_share_link("   ", "  "),
            (String::new(), String::new())
        );
    }

    #[test]
    fn parse_share_link_extracts_password_from_query() {
        // ?pwd= 直接跟值
        assert_eq!(
            parse_share_link("https://www.guangyapan.com/s/abc?pwd=8888", ""),
            ("abc".to_string(), "8888".to_string())
        );
        // pwd 参数在中间，后面还有其它参数
        assert_eq!(
            parse_share_link("https://www.guangyapan.com/s/abc?from=app&pwd=4321&x=1", ""),
            ("abc".to_string(), "4321".to_string())
        );
        // 片段前结束
        assert_eq!(
            parse_share_link("https://www.guangyapan.com/s/abc?pwd=7777#top", ""),
            ("abc".to_string(), "7777".to_string())
        );
        // code= / password= 也兼容
        assert_eq!(
            parse_share_link("https://www.guangyapan.com/s/abc?code=1234", ""),
            ("abc".to_string(), "1234".to_string())
        );
        assert_eq!(
            parse_share_link("https://www.guangyapan.com/s/abc?password=abcd", ""),
            ("abc".to_string(), "abcd".to_string())
        );
        // 没有提取码参数时为空
        assert_eq!(
            parse_share_link("https://www.guangyapan.com/s/abc?foo=bar", ""),
            ("abc".to_string(), String::new())
        );
    }

    #[test]
    fn parse_share_link_explicit_password_wins() {
        let url = "https://www.guangyapan.com/s/abc?pwd=1111";
        // 显式密码优先于链接里的 pwd
        assert_eq!(
            parse_share_link(url, "2222"),
            ("abc".to_string(), "2222".to_string())
        );
        // 显式密码两边空白会 trim
        assert_eq!(
            parse_share_link(url, "  2222  "),
            ("abc".to_string(), "2222".to_string())
        );
        // 显式密码为纯空白时回退到链接里的 pwd
        assert_eq!(
            parse_share_link(url, "   "),
            ("abc".to_string(), "1111".to_string())
        );
        // 裸 id 与显式密码组合
        assert_eq!(
            parse_share_link("abc123", " 8888 "),
            ("abc123".to_string(), "8888".to_string())
        );
    }

    #[test]
    fn share_parsing_numeric_id_and_fallbacks() {
        // id 为数字：转字符串；缺 shareId/shareUrl 时用 id 拼分享链接；
        // 密码回退调用方传入值；标题回退 fallback。
        let s = parse_share(&json!({"id": 123456}), "默认标题", Some(" 8888 "));
        assert_eq!(s.share_id, "123456");
        assert_eq!(s.url, "https://www.guangyapan.com/s/123456");
        assert_eq!(s.password, "8888");
        assert_eq!(s.title, "默认标题");
        assert_eq!(s.expire_at, None);

        // 有 shareId 但无 shareUrl：链接用 shareId（保留后缀）。
        let s = parse_share(&json!({"shareId": "9_u2"}), "", None);
        assert_eq!(s.share_id, "9_u2");
        assert_eq!(s.url, "https://www.guangyapan.com/s/9_u2");

        // 持续时间为负/0 都不产生过期时间。
        let s = parse_share(&json!({"id": "1", "validateDuration": -10}), "", None);
        assert_eq!(s.expire_at, None);
    }

    #[test]
    fn share_numeric_id_edge_cases() {
        assert_eq!(share_numeric_id(" 456_u789 "), "456");
        assert_eq!(share_numeric_id("123_"), "123");
        assert_eq!(share_numeric_id("_123"), "_123");
        assert_eq!(share_numeric_id("12a_u456"), "12a_u456");
        assert_eq!(share_numeric_id("   "), "");
    }

    #[test]
    fn share_error_mapping_is_structured() {
        use wp_core::error::ErrorKind;

        // 204：同账号自转被拒，映射为可读且不可重试的错误。
        let e = map_share_error(Error::server(
            204,
            "不能转存自己的分享（request-id: 00-abc）",
        ));
        assert_eq!(e.kind(), ErrorKind::Other);
        assert!(!e.retryable(), "自转失败不应自动重试");
        assert!(
            e.to_string()
                .contains("不能转存自己的分享（请用其他账号分享后转存）"),
            "{e}"
        );
        // HTTP 204 空响应也会落成 Server{code:204}，同样映射。
        let e = map_share_error(Error::server(204, "响应不是合法 JSON：EOF"));
        assert!(e.to_string().contains("请用其他账号分享后转存"), "{e}");
        assert!(!e.retryable());

        // 209：结构化提取码错误 → Auth。
        let e = map_share_error(Error::server(209, "提取码错误"));
        assert!(e.is_auth());
        assert!(e.to_string().contains("光鸭分享提取码错误"), "{e}");

        // request-id 里恰好含 209 的服务端错误不能被误判成 Auth。
        let e = map_share_error(Error::server(500, "服务异常（request-id: 209-deadbeef）"));
        assert!(matches!(e, Error::Server { code: 500, .. }));
        assert!(!e.is_auth());

        // 非分享错误原样保留。
        let e = map_share_error(Error::network("timeout"));
        assert!(matches!(e, Error::Network(_)));
        let e = map_share_error(Error::not_found("分享不存在"));
        assert!(matches!(e, Error::NotFound(_)));
    }

    #[test]
    fn share_access_error_falls_back_to_text_only_for_passcode_hints() {
        // 旧响应/非 209 业务码但明确提示提取码错误 → Auth。
        assert!(map_share_access_error(Error::server(400, "提取码不正确")).is_auth());
        assert!(map_share_access_error(Error::server(400, "passcode invalid")).is_auth());
        // 结构化的 209 仍走 Auth；其余服务端错误不被文本里的数字误伤。
        assert!(map_share_access_error(Error::server(209, "错误")).is_auth());
        let e = map_share_access_error(Error::server(500, "服务异常（request-id: 209-abcd）"));
        assert!(matches!(e, Error::Server { code: 500, .. }));
        assert!(!e.is_auth());
    }

    #[test]
    fn share_summary_title_and_expiry() {
        // 包裹在 data 里的摘要：标题 + createTime/validateDuration → expire_at。
        assert_eq!(
            parse_share_summary(&json!({
                "code": 0,
                "data": {
                    "title": "电影合集",
                    "createTime": 1700000000,
                    "validateDuration": 86400
                }
            })),
            ("电影合集".to_string(), Some(1_700_086_400))
        );
        // 字段直接放顶层也能解析；validateDuration=0 视为永久。
        assert_eq!(
            parse_share_summary(&json!({
                "shareName": "顶层标题",
                "createTime": 1700000000,
                "validateDuration": 0
            })),
            ("顶层标题".to_string(), None)
        );
        // 负有效期同样视为永久；缺标题回退空串。
        assert_eq!(
            parse_share_summary(&json!({
                "data": {"createTime": 1700000000, "validateDuration": -1}
            })),
            (String::new(), None)
        );
        assert_eq!(
            parse_share_summary(&json!({"data": {}})),
            (String::new(), None)
        );
        // data 为空对象但字段在顶层时也能取到。
        assert_eq!(
            parse_share_summary(&json!({
                "data": {},
                "title": "顶层兜底",
                "createTime": 1700000000,
                "validateDuration": 3600
            })),
            ("顶层兜底".to_string(), Some(1_700_003_600))
        );
    }

    /// 离线测试驱动：仅用于不发起网络请求的提前返回/参数校验分支。
    fn offline_drive() -> GuangyaDrive {
        let client = wp_net::client::build_client_default();
        GuangyaDrive {
            id: "guangya-test".into(),
            name: "光鸭测试".into(),
            device: crate::device::DeviceIdentity::default(),
            session: crate::session::SessionStore::load(std::env::temp_dir().join(format!(
                "wp-gy-test-no-session-{}-{}.json",
                std::process::id(),
                wp_core::util::random_hex(4)
            ))),
            api: client.clone(),
            xfer: client,
            qr: std::sync::Mutex::new(None),
            sms: std::sync::Mutex::new(None),
            verbose: false,
        }
    }

    /// 分享链接无法识别时，转存前预览与转存在发起请求前就报错。
    #[tokio::test]
    async fn share_info_and_save_reject_empty_link_before_network() {
        let drive = offline_drive();
        for link in ["", "   "] {
            let err = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                share_info(&drive, link, ""),
            )
            .await
            .expect("空分享链接不应发起网络请求")
            .unwrap_err();
            assert!(
                err.to_string().contains("无法识别光鸭分享链接/分享 id"),
                "link={link:?}, err={err}"
            );

            let err = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                save_shared(&drive, link, "", "/目标目录"),
            )
            .await
            .expect("空分享链接不应发起网络请求")
            .unwrap_err();
            assert!(
                err.to_string().contains("无法识别光鸭分享链接/分享 id"),
                "link={link:?}, err={err}"
            );
        }
    }

    /// 全是空白的分享 ID 在请求前被拒绝。
    #[tokio::test]
    async fn cancel_shares_rejects_blank_ids_before_network() {
        let drive = offline_drive();
        let ids = vec!["".to_string(), "   ".to_string()];
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            cancel_shares(&drive, &ids),
        )
        .await
        .expect("空分享 ID 不应发起网络请求")
        .unwrap_err();
        assert!(err.to_string().contains("没有要取消的分享 ID"), "err={err}");
    }
}
