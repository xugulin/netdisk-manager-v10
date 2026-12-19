//! 迅雷云盘分享、分享管理与转存。
//!
//! * 创建：`POST /drive/v1/share`
//! * 列表：`GET /drive/v1/share/list`
//! * 取消：`POST /drive/v1/share/delete`（网页版逐条按 share_id 删除）
//! * 解析：`GET /drive/v1/share`（`share_id` + `pass_code`，分页）
//! * 转存：`POST /drive/v1/share/restore`（同步返回 trace_file_ids）
//!
//! 分享解析在提取码不匹配时 HTTP 200 且 `share_status` 为
//! `PASS_CODE_EMPTY` / `PASS_CODE_NEED` / `PASS_CODE_ERROR`，必须显式识别，
//! 否则会误报为空目录。

use crate::api::{
    advance_page_token, data_of, error_fields, failure_items, field_str, map_error_body, snippet,
    value_i64, ApiErrorBody,
};
use crate::files;
use crate::XunleiDrive;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::util::{join_path, now_ts};
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

const SHARE_PAGE: usize = 100;
const SHARE_MAX_PAGES: usize = 20;

fn parse_time(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => {
            let raw = n.as_i64()?;
            Some(if raw > 10_000_000_000 { raw / 1000 } else { raw })
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() || t == "-1" {
                return None;
            }
            if let Ok(n) = t.parse::<i64>() {
                return Some(if n > 10_000_000_000 { n / 1000 } else { n });
            }
            chrono::DateTime::parse_from_rfc3339(t)
                .ok()
                .map(|d| d.timestamp())
        }
        _ => None,
    }
}

/// 从分享链接中提取 `share_id`，兼容裸 share_id、`/s/<id>` 和 `?pwd=`。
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
        for key in ["pwd=", "pass_code=", "password="] {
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

fn share_file_entry(raw: &Value) -> Option<RemoteEntry> {
    let name = field_str(raw, &["name"])?;
    if name.trim().is_empty() {
        return None;
    }
    let is_dir = field_str(raw, &["kind"]).as_deref() == Some(crate::FILE_KIND_FOLDER);
    let size = if is_dir {
        0
    } else {
        value_i64(raw.get("size").unwrap_or(&Value::Null))
            .unwrap_or(0)
            .max(0) as u64
    };
    let thumbnail = field_str(raw, &["thumbnail_link", "thumbnailLink"]).filter(|s| !s.is_empty());
    let mut e = RemoteEntry {
        id: field_str(raw, &["id"]).unwrap_or_default(),
        name: name.clone(),
        path: join_path("/", &name),
        is_dir,
        size,
        modified: parse_time(raw.get("modified_time")),
        created: parse_time(raw.get("created_time")),
        thumbnail,
        raw: Some(raw.clone()),
    };
    // 部分分享条目会带 fid_token，保留在 raw 里即可；转存只使用 id。
    if e.id.is_empty() {
        e.id = field_str(raw, &["file_id", "fid"]).unwrap_or_default();
    }
    Some(e)
}

fn share_info_from(raw: &Value) -> Option<ShareInfo> {
    let share_id = field_str(raw, &["share_id", "shareId", "id"])?;
    let title = field_str(raw, &["title", "name"]).unwrap_or_default();
    let url = field_str(raw, &["share_url", "shareUrl"]).unwrap_or_else(|| {
        format!("https://pan.xunlei.com/s/{share_id}")
    });
    let password = field_str(raw, &["pass_code", "passCode", "password"]).unwrap_or_default();
    let expire_at = parse_time(
        raw.get("expiration_at")
            .or_else(|| raw.get("expirationAt"))
            .or_else(|| raw.get("expire_at")),
    )
    .filter(|v| *v > 0);
    Some(ShareInfo {
        share_id,
        url,
        password,
        expire_at,
        title,
    })
}

/// 分享列表（自动翻页）。
pub async fn list_shares(drive: &XunleiDrive) -> Result<Vec<ShareInfo>> {
    let mut out = Vec::new();
    let mut page_token = String::new();
    let mut seen_tokens = HashSet::new();
    for _ in 0..SHARE_MAX_PAGES {
        let query = vec![
            ("space".to_string(), String::new()),
            ("limit".to_string(), "100".to_string()),
            ("page_token".to_string(), page_token.clone()),
        ];
        let v = drive
            .api
            .get("/drive/v1/share/list", &query, "GET:/drive/v1/share/list")
            .await?;
        let root = data_of(&v);
        let items = root
            .get("data")
            .or_else(|| root.get("shares"))
            .or_else(|| root.get("list"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in items {
            if let Some(s) = share_info_from(&item) {
                out.push(s);
            }
        }
        let next = field_str(&v, &["next_page_token", "nextPageToken"])
            .or_else(|| field_str(root, &["next_page_token", "nextPageToken"]))
            .unwrap_or_default();
        match advance_page_token(&page_token, next, &mut seen_tokens) {
            Some(t) => page_token = t,
            None => break,
        }
    }
    Ok(out)
}

/// 创建分享。迅雷有效期是 `"-1"`（永久）或 `"1"/"7"/"30"` 等天数。
pub async fn create_share(
    drive: &XunleiDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    if paths.is_empty() {
        return Err(Error::other("请选择要分享的文件"));
    }
    let mut file_ids = Vec::new();
    for p in paths {
        let e = files::resolve(drive, p).await?;
        if e.id.is_empty() || e.path == "/" {
            return Err(Error::other(format!("{p}: 根目录或缺少 id 的条目不能分享")));
        }
        file_ids.push(e.id);
    }
    let days = if opts.expire_days == 0 {
        "-1".to_string()
    } else {
        opts.expire_days.to_string()
    };
    let mut params = json!({
        "subscribe_push": "false",
        "WithPassCodeInLink": "true",
        "with_pass_code_in_link": "true",
    });
    if let Some(pwd) = opts.password.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        params["pass_code"] = json!(pwd);
    }
    let title = if opts.title.trim().is_empty() {
        "分享文件".to_string()
    } else {
        opts.title.trim().to_string()
    };
    let body = json!({
        "file_ids": file_ids,
        "share_to": "copy",
        "params": params,
        "title": title,
        "restore_limit": "-1",
        "expiration_days": days,
    });
    let v = drive
        .api
        .post("/drive/v1/share", body, "POST:/drive/v1/share")
        .await?;
    let root = data_of(&v);
    let share_id = field_str(root, &["share_id", "shareId", "id"])
        .ok_or_else(|| Error::other("迅雷创建分享响应缺少 share_id"))?;
    let share_url = field_str(root, &["share_url", "shareUrl"])
        .unwrap_or_else(|| format!("https://pan.xunlei.com/s/{share_id}"));
    let password = field_str(root, &["pass_code", "passCode", "password"])
        .or_else(|| opts.password.clone())
        .unwrap_or_default();
    Ok(ShareInfo {
        share_id,
        url: share_url,
        password,
        expire_at: parse_time(
            root.get("expiration_at")
                .or_else(|| root.get("expirationAt"))
                .or_else(|| root.get("expire_at"))
                .or_else(|| root.get("expireAt")),
        )
        .filter(|v| *v > 0)
        .or_else(|| expire_at_from_days(opts.expire_days)),
        title,
    })
}

/// 创建分享时服务端不一定回有效期；按请求的 `expire_days` 回填（0=永久 → None）。
fn expire_at_from_days(days: u32) -> Option<i64> {
    if days > 0 {
        Some(now_ts() + i64::from(days) * 86_400)
    } else {
        None
    }
}

/// 取消分享：网页版是按单个 `share_id` 调用 `share/delete`。
pub async fn cancel_shares(drive: &XunleiDrive, ids: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    for id in ids {
        let id = id.trim();
        if id.is_empty() {
            report.fail("空的分享 id");
            continue;
        }
        let body = json!({"space": "", "share_id": id});
        match drive
            .api
            .post("/drive/v1/share/delete", body, "POST:/drive/v1/share/delete")
            .await
        {
            Ok(_) => report.success(),
            Err(e) => report.fail(format!("{id}: {e}")),
        }
    }
    Ok(report)
}

/// 分享状态非 OK 时的显式错误：提取码 / 失效 / 未知状态都不静默当空目录。
fn share_status_error(status: &str, text: &str) -> Error {
    let s = status.trim();
    let upper = s.to_ascii_uppercase();
    let lower = s.to_ascii_lowercase();
    let detail = if text.trim().is_empty() {
        String::new()
    } else {
        format!("（{}）", snippet(text, 120))
    };
    match upper.as_str() {
        "PASS_CODE_EMPTY" | "PASS_CODE_NEED" => Error::auth("迅雷分享需要提取码，请填写提取码"),
        "PASS_CODE_ERROR" => Error::auth("迅雷分享提取码错误"),
        "SHARE_NOT_FOUND" | "NOT_FOUND" | "SHARE_EXPIRED" | "EXPIRED" | "SHARE_DELETED"
        | "DELETED" | "SHARE_CANCELLED" | "CANCELLED" | "SHARE_BANNED" | "BANNED"
        | "SHARE_BLOCKED" | "BLOCKED" | "SENSITIVE_RESOURCE" | "SHARE_SENSITIVE_RESOURCE" => {
            Error::not_found(format!("迅雷分享不存在或已失效{detail}"))
        }
        "MAX_RESTORE_COUNT" => Error::not_found(format!("迅雷分享已失效（转存次数已达上限）{detail}")),
        "AUDITING" | "SHARE_AUDITING" => {
            Error::server(0, format!("迅雷分享审核中，暂时无法访问{detail}"))
        }
        _ => {
            if lower.contains("pass_code") || lower.contains("passcode") {
                Error::auth(format!("迅雷分享提取码校验未通过：{s}{detail}"))
            } else if lower.contains("not_found")
                || lower.contains("not found")
                || lower.contains("not_exist")
                || lower.contains("expire")
                || lower.contains("deleted")
                || lower.contains("cancel")
                || lower.contains("banned")
                || lower.contains("blocked")
                || lower.contains("invalid")
            {
                Error::not_found(format!("迅雷分享不可用：{s}{detail}"))
            } else {
                Error::server(0, format!("迅雷分享状态异常：{s}{detail}"))
            }
        }
    }
}

fn is_share_ok_status(status: &str) -> bool {
    let s = status.trim();
    let upper = s.to_ascii_uppercase();
    matches!(upper.as_str(), "" | "OK" | "SUCCESS" | "PASS_CODE_OK" | "SHARE_OK")
        || upper.ends_with("_NORMAL")
        || upper == "NORMAL"
}

/// 把分享接口错误体映射为可读错误（提取码类走 auth，失效类走 not_found）。
fn share_error_from_body(body: ApiErrorBody) -> Error {
    let name = body.error.to_ascii_lowercase();
    let detail = body.detail();
    let auth = name.contains("pass")
        || name.contains("auth")
        || name.contains("token")
        || matches!(body.code, Some(4121 | 4122 | 10 | 16));
    if auth {
        return Error::auth(format!("迅雷分享鉴权失败：{detail}"));
    }
    let unavailable = name.contains("not_found")
        || name.contains("not found")
        || name.contains("not_exist")
        || name.contains("expire")
        || name.contains("deleted")
        || name.contains("cancel")
        || name.contains("banned")
        || name.contains("blocked")
        || name.contains("invalid_share")
        || name.contains("share_not");
    if unavailable {
        return Error::not_found(format!("迅雷分享不可用：{detail}"));
    }
    map_error_body(body, "迅雷分享", 0)
}

/// 从响应体（顶层与 `data` 两层）识别任意非 success 的 error。
fn share_response_error(v: &Value) -> Option<Error> {
    error_fields(v).map(share_error_from_body)
}

/// 读取分享原始响应；提取码状态错误、未知非 OK share_status、任意非 success error
/// 都显式报错，避免被调用方误判为空目录。
pub(crate) async fn get_share_raw(
    drive: &XunleiDrive,
    share_id: &str,
    password: &str,
    page_token: &str,
) -> Result<Value> {
    let query = vec![
        ("share_id".to_string(), share_id.to_string()),
        ("pass_code".to_string(), password.to_string()),
        ("limit".to_string(), SHARE_PAGE.to_string()),
        ("page_token".to_string(), page_token.to_string()),
        ("thumbnail_size".to_string(), "SIZE_SMALL".to_string()),
    ];
    let v = drive
        .api
        .get("/drive/v1/share", &query, "GET:/drive/v1/share")
        .await?;
    let root = data_of(&v);
    let status = field_str(root, &["share_status", "shareStatus"])
        .or_else(|| field_str(&v, &["share_status", "shareStatus"]));
    if let Some(status) = status.as_deref() {
        if !is_share_ok_status(status) {
            let text = field_str(root, &["share_status_text", "shareStatusText"])
                .or_else(|| field_str(&v, &["share_status_text", "shareStatusText"]))
                .unwrap_or_default();
            return Err(share_status_error(status, &text));
        }
    }
    if let Some(err) = share_response_error(&v) {
        return Err(err);
    }
    Ok(v)
}

fn collect_share_files(root: &Value) -> Vec<Value> {
    root.get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// 分享链接解析（用于转存前预览）。
pub async fn share_info(drive: &XunleiDrive, url: &str, password: &str) -> Result<ShareDetail> {
    let (share_id, pwd) = parse_share_link(url, password);
    if share_id.is_empty() {
        return Err(Error::other("无法识别迅雷分享链接/分享 id"));
    }
    let mut all_files = Vec::new();
    let mut title = String::new();
    let mut page_token = String::new();
    let mut pass_code_token = String::new();
    let mut seen_tokens = HashSet::new();
    for _ in 0..SHARE_MAX_PAGES {
        let v = get_share_raw(drive, &share_id, &pwd, &page_token).await?;
        let root = data_of(&v);
        if title.is_empty() {
            title = field_str(root, &["title", "name"]).unwrap_or_default();
        }
        if pass_code_token.is_empty() {
            pass_code_token = field_str(root, &["pass_code_token", "passCodeToken"]).unwrap_or_default();
        }
        all_files.extend(collect_share_files(root));
        let next = field_str(root, &["next_page_token", "nextPageToken"]).unwrap_or_default();
        match advance_page_token(&page_token, next, &mut seen_tokens) {
            Some(t) => page_token = t,
            None => break,
        }
    }
    let files = all_files.iter().filter_map(share_file_entry).collect();
    let note = if pass_code_token.is_empty() {
        format!("迅雷分享 {share_id}")
    } else {
        format!("迅雷分享 {share_id}（提取码已验证）")
    };
    Ok(ShareDetail {
        title,
        url: if url.contains("pan.xunlei.com") {
            url.to_string()
        } else {
            format!("https://pan.xunlei.com/s/{share_id}")
        },
        password: pwd,
        files,
        expire_at: None,
        note,
    })
}

/// 解析 `params` 字段（对象或 JSON 字符串）。
fn restore_params(scope: &Value) -> Option<Value> {
    match scope.get("params") {
        Some(Value::Object(_)) => scope.get("params").cloned(),
        Some(Value::String(s)) => serde_json::from_str::<Value>(s.trim())
            .ok()
            .filter(|p| p.is_object()),
        _ => None,
    }
}

/// 收集可能承载转存结果/错误的层级：`data`、`data.params`、顶层、顶层 `params`。
fn restore_scopes(v: &Value) -> Vec<Value> {
    let root = data_of(v);
    let mut scopes = vec![root.clone()];
    if let Some(p) = restore_params(root) {
        scopes.push(p);
    }
    if !std::ptr::eq(root, v) {
        scopes.push(v.clone());
        if let Some(p) = restore_params(v) {
            scopes.push(p);
        }
    }
    scopes
}

fn merge_trace_value(val: &Value, out: &mut HashMap<String, String>) {
    match val {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return;
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(t) {
                merge_trace_value(&parsed, out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                let mapped = match v {
                    Value::String(s) => s.trim().to_string(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                };
                let src = k.trim();
                if !src.is_empty() && !mapped.is_empty() {
                    out.insert(src.to_string(), mapped);
                }
            }
        }
        _ => {}
    }
}

fn restore_trace_map(scopes: &[Value]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for scope in scopes {
        for key in ["trace_file_ids", "traceFileIds"] {
            if let Some(val) = scope.get(key) {
                merge_trace_value(val, &mut out);
            }
        }
    }
    out
}

fn restore_single_file_id(scopes: &[Value]) -> String {
    scopes
        .iter()
        .find_map(|s| field_str(s, &["file_id", "fileId"]))
        .unwrap_or_default()
}

fn restore_task_id(scopes: &[Value]) -> String {
    scopes
        .iter()
        .find_map(|s| {
            field_str(
                s,
                &["restore_task_id", "restoreTaskId", "task_id", "taskId"],
            )
        })
        .unwrap_or_default()
}

/// 整体失败原因：`data` 层的非 success error，或转存状态非完成。
fn restore_global_failure(v: &Value, scopes: &[Value]) -> Option<String> {
    if let Some(err) = share_response_error(v) {
        return Some(err.to_string());
    }
    for scope in scopes {
        if let Some(st) = field_str(scope, &["restore_status", "restoreStatus"]) {
            let l = st.to_ascii_lowercase();
            if !(l.contains("complete") || l == "ok" || l == "success") {
                return Some(format!("转存状态：{st}"));
            }
        }
    }
    None
}

/// 按 `trace_file_ids` / `file_id` / 失败项逐项生成转存报告。
///
/// * 失败项（`failed_file_ids` / `failed_files` / 带失败标记的条目）→ fail；
/// * `params.trace_file_ids` 里有 source id 的非空映射 → success；
/// * 单文件且响应只有 `file_id` 兜底 → success；
/// * 其余（含只返回 `restore_task_id` 的异步响应）→ fail，绝不用请求数冒充成功。
fn restore_report(v: &Value, requested: &[String]) -> OpReport {
    let scopes = restore_scopes(v);
    let trace = restore_trace_map(&scopes);
    let single = restore_single_file_id(&scopes);
    let task_id = restore_task_id(&scopes);
    let failed_map: HashMap<String, String> = failure_items(v).into_iter().collect();
    let global = restore_global_failure(v, &scopes);
    let mut ids: Vec<String> = Vec::new();
    for id in requested {
        let id = id.trim();
        if !id.is_empty() && !ids.iter().any(|x| x == id) {
            ids.push(id.to_string());
        }
    }
    let mut report = OpReport::default();
    for id in &ids {
        if let Some(why) = failed_map.get(id) {
            let why = why.trim();
            report.fail(format!(
                "{id}: {}",
                if why.is_empty() {
                    "服务端标记转存失败"
                } else {
                    why
                }
            ));
        } else if trace.contains_key(id) {
            report.success();
        } else if ids.len() == 1 && !single.is_empty() {
            report.success();
        } else {
            let mut why = global.clone().unwrap_or_else(|| {
                "转存响应未返回该文件的 trace_file_ids / file_id 映射".to_string()
            });
            if !task_id.is_empty() {
                why = format!("已提交异步转存任务 {task_id}，但响应未返回逐项结果（{why}）");
            }
            report.fail(format!("{id}: {why}"));
        }
    }
    report
}

/// 转存分享到指定目录。
pub async fn save_shared(
    drive: &XunleiDrive,
    url: &str,
    password: &str,
    dest_dir: &str,
) -> Result<OpReport> {
    let (share_id, pwd) = parse_share_link(url, password);
    if share_id.is_empty() {
        return Err(Error::other("无法识别迅雷分享链接/分享 id"));
    }
    // 先校验分享并收集文件：分享无效/提取码错误时不能先创建目标目录，
    // 否则会在网盘里留下一个空的“目标目录”。
    let mut file_ids: Vec<String> = Vec::new();
    let mut file_seen = HashSet::new();
    let mut pass_code_token = String::new();
    let mut page_token = String::new();
    let mut seen_tokens = HashSet::new();
    for _ in 0..SHARE_MAX_PAGES {
        let v = get_share_raw(drive, &share_id, &pwd, &page_token).await?;
        let root = data_of(&v);
        if pass_code_token.is_empty() {
            pass_code_token =
                field_str(root, &["pass_code_token", "passCodeToken"]).unwrap_or_default();
        }
        for f in collect_share_files(root) {
            if let Some(id) = field_str(&f, &["id", "file_id"]) {
                if file_seen.insert(id.clone()) {
                    file_ids.push(id);
                }
            }
        }
        let next = field_str(root, &["next_page_token", "nextPageToken"]).unwrap_or_default();
        match advance_page_token(&page_token, next, &mut seen_tokens) {
            Some(t) => page_token = t,
            None => break,
        }
    }
    if file_ids.is_empty() {
        return Err(Error::other("迅雷分享中没有可转存的文件"));
    }
    // 校验通过后才落目标目录。
    let dest = files::ensure_dir(drive, dest_dir).await?;
    let body = json!({
        "share_id": share_id,
        "pass_code_token": pass_code_token,
        "parent_id": dest.id,
        "ancestor_ids": [],
        "file_ids": file_ids,
        "specify_parent_id": true,
    });
    let v = drive
        .api
        .post("/drive/v1/share/restore", body, "POST:/drive/v1/share/restore")
        .await?;
    let report = restore_report(&v, &file_ids);
    drive.clear_cache();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_share_link_and_pwd() {
        assert_eq!(
            parse_share_link("https://pan.xunlei.com/s/abc123?pwd=x9y8", ""),
            ("abc123".to_string(), "x9y8".to_string())
        );
        assert_eq!(
            parse_share_link("abc123", "abcd"),
            ("abc123".to_string(), "abcd".to_string())
        );
    }

    #[test]
    fn maps_share_file() {
        let raw = json!({
            "id":"f1", "name":"a.txt", "kind":"drive#file", "size":"12",
            "modified_time":"2026-12-20T04:00:00.000+08:00", "thumbnail_link":""
        });
        let e = share_file_entry(&raw).unwrap();
        assert_eq!(e.id, "f1");
        assert_eq!(e.name, "a.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 12);
    }

    #[test]
    fn expires_from_days() {
        assert_eq!(expire_at_from_days(0), None);
        let before = now_ts();
        let at = expire_at_from_days(7).unwrap();
        let after = now_ts();
        assert!(at >= before + 7 * 86_400 && at <= after + 7 * 86_400, "{at}");
    }

    #[test]
    fn share_status_errors_are_explicit() {
        assert_eq!(
            share_status_error("PASS_CODE_EMPTY", "").kind(),
            wp_core::ErrorKind::Auth
        );
        assert_eq!(
            share_status_error("PASS_CODE_ERROR", "").kind(),
            wp_core::ErrorKind::Auth
        );
        assert_eq!(
            share_status_error("SHARE_EXPIRED", "已过期").kind(),
            wp_core::ErrorKind::NotFound
        );
        // 未知的非 OK 状态也不能静默当空目录。
        let err = share_status_error("SHARE_MYSTERY_STATE", "未知状态");
        assert_eq!(err.kind(), wp_core::ErrorKind::Server, "{err}");
        assert!(err.to_string().contains("SHARE_MYSTERY_STATE"), "{err}");
        assert_eq!(
            share_status_error("MAX_RESTORE_COUNT", "").kind(),
            wp_core::ErrorKind::NotFound
        );
        assert_eq!(
            share_status_error("AUDITING", "").kind(),
            wp_core::ErrorKind::Server
        );
        assert!(share_status_error("PASS_CODE_NEW_VARIANT", "").kind() == wp_core::ErrorKind::Auth);
        assert!(is_share_ok_status("OK"));
        assert!(is_share_ok_status("ok"));
        assert!(is_share_ok_status("PASS_CODE_OK"));
        assert!(!is_share_ok_status("SHARE_EXPIRED"));
    }

    #[test]
    fn share_error_fields_check_both_levels() {
        // data 层的 error 也要识别。
        let v = json!({"data": {"error": "share_expired"}});
        let err = share_response_error(&v).unwrap();
        assert_eq!(err.kind(), wp_core::ErrorKind::NotFound, "{err}");

        let v = json!({"error": "pass_code_error", "error_description": "提取码错误"});
        assert_eq!(
            share_response_error(&v).unwrap().kind(),
            wp_core::ErrorKind::Auth
        );

        // 任意非 success error 都要报错，即使不是已知的 pass/share/expire。
        let v = json!({"data": {"error": "brand_new_failure"}});
        let err = share_response_error(&v).unwrap();
        assert_eq!(err.kind(), wp_core::ErrorKind::Server, "{err}");
        assert!(err.to_string().contains("brand_new_failure"), "{err}");

        let ok = json!({"data": {"error": "success", "error_code": 0, "files": []}});
        assert!(share_response_error(&ok).is_none());
        let ok = json!({"data": {"file_id": "x"}});
        assert!(share_response_error(&ok).is_none());
    }

    #[test]
    fn restore_report_uses_trace_mapping() {
        let v = json!({
            "data": {
                "params": {
                    "trace_file_ids": "{\"f1\":\"n1\",\"f2\":\"n2\"}"
                }
            }
        });
        let report = restore_report(&v, &["f1".into(), "f2".into()]);
        assert_eq!((report.ok, report.failed), (2, 0));
    }

    #[test]
    fn restore_report_marks_failed_and_unresolved_items() {
        let v = json!({
            "data": {
                "params": {
                    "trace_file_ids": "{\"f1\":\"n1\"}",
                    "failed_file_ids": ["f2"]
                }
            }
        });
        let report = restore_report(&v, &["f1".into(), "f2".into(), "f3".into()]);
        assert_eq!((report.ok, report.failed), (1, 2), "{report:?}");
        assert!(report.errors.iter().any(|e| e.contains("f2")), "{report:?}");
        // f3 没有映射也不能算成功。
        assert!(report.errors.iter().any(|e| e.contains("f3")), "{report:?}");
    }

    #[test]
    fn restore_report_trace_object_and_failed_entries() {
        let v = json!({
            "data": {
                "params": {"trace_file_ids": {"f1": "n1", "f2": "n2"}},
                "failed_files": [{"file_id": "f3", "error": "空间不足"}]
            }
        });
        let report = restore_report(&v, &["f1".into(), "f2".into(), "f3".into()]);
        assert_eq!((report.ok, report.failed), (2, 1), "{report:?}");
        assert!(
            report.errors.iter().any(|e| e.contains("f3") && e.contains("空间不足")),
            "{report:?}"
        );
    }

    #[test]
    fn restore_report_single_file_id_fallback() {
        let v = json!({"data": {"file_id": "new-1"}});
        let report = restore_report(&v, &["f1".into()]);
        assert_eq!((report.ok, report.failed), (1, 0));
        // 多文件时 file_id 不能冒充整个批次成功。
        let report = restore_report(&v, &["f1".into(), "f2".into()]);
        assert_eq!((report.ok, report.failed), (0, 2), "{report:?}");
    }

    #[test]
    fn restore_report_never_fakes_success_from_request_count() {
        let empty = json!({"data": {}});
        let report = restore_report(&empty, &["f1".into(), "f2".into()]);
        assert_eq!((report.ok, report.failed), (0, 2), "{report:?}");

        let async_task = json!({"data": {"restore_task_id": "task-9"}});
        let report = restore_report(&async_task, &["f1".into()]);
        assert_eq!((report.ok, report.failed), (0, 1), "{report:?}");
        assert!(report.errors[0].contains("task-9"), "{report:?}");

        // data 层业务错误且没有逐项结果 → 失败并带上原因。
        let err = json!({"data": {"error": "space_full"}});
        let report = restore_report(&err, &["f1".into()]);
        assert_eq!((report.ok, report.failed), (0, 1), "{report:?}");
        assert!(report.errors[0].contains("space_full"), "{report:?}");
    }
}
