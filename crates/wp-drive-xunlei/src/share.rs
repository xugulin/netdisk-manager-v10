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

use crate::api::{data_of, field_str, value_i64};
use crate::files;
use crate::XunleiDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::util::join_path;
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
        page_token = field_str(&v, &["next_page_token", "nextPageToken"])
            .or_else(|| field_str(&root.to_owned(), &["next_page_token", "nextPageToken"]))
            .unwrap_or_default();
        if page_token.is_empty() {
            break;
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
        expire_at: None,
        title,
    })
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

/// 读取分享原始响应；提取码状态错误映射为可读鉴权错误。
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
    match field_str(root, &["share_status", "shareStatus"]).as_deref() {
        Some("PASS_CODE_EMPTY") => {
            return Err(Error::auth("迅雷分享需要提取码，请填写提取码"));
        }
        Some("PASS_CODE_NEED") => {
            return Err(Error::auth("迅雷分享需要提取码，请填写提取码"));
        }
        Some("PASS_CODE_ERROR") => return Err(Error::auth("迅雷分享提取码错误")),
        Some("SHARE_NOT_FOUND") | Some("NOT_FOUND") => {
            return Err(Error::not_found("迅雷分享不存在或已失效"));
        }
        _ => {}
    }
    // 有些错误走 error / error_description 字段，而不是 share_status。
    if let Some(err) = field_str(root, &["error"]).filter(|s| !s.is_empty()) {
        if err.contains("pass") || err.contains("share") || err.contains("expire") {
            let desc = field_str(root, &["error_description", "errorDescription"])
                .unwrap_or_else(|| err.clone());
            return Err(Error::auth(format!("迅雷分享不可用：{desc}")));
        }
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
        page_token = field_str(root, &["next_page_token", "nextPageToken"]).unwrap_or_default();
        if page_token.is_empty() {
            break;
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
    let dest = files::ensure_dir(drive, dest_dir).await?;
    let mut file_ids = Vec::new();
    let mut pass_code_token = String::new();
    let mut page_token = String::new();
    for _ in 0..SHARE_MAX_PAGES {
        let v = get_share_raw(drive, &share_id, &pwd, &page_token).await?;
        let root = data_of(&v);
        if pass_code_token.is_empty() {
            pass_code_token = field_str(root, &["pass_code_token", "passCodeToken"]).unwrap_or_default();
        }
        for f in collect_share_files(root) {
            if let Some(id) = field_str(&f, &["id", "file_id"]) {
                file_ids.push(id);
            }
        }
        page_token = field_str(root, &["next_page_token", "nextPageToken"]).unwrap_or_default();
        if page_token.is_empty() {
            break;
        }
    }
    if file_ids.is_empty() {
        return Err(Error::other("迅雷分享中没有可转存的文件"));
    }
    let body = json!({
        "share_id": share_id,
        "pass_code_token": pass_code_token,
        "parent_id": dest.id,
        "ancestor_ids": [],
        "file_ids": file_ids,
        "specify_parent_id": true,
    });
    drive
        .api
        .post("/drive/v1/share/restore", body, "POST:/drive/v1/share/restore")
        .await?;
    let mut report = OpReport::default();
    for _ in 0..file_ids.len() {
        report.success();
    }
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
}
