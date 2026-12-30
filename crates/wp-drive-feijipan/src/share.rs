//! 小飞机网盘分享：创建 / 列表 / 取消。
//!
//! 网页端（`chunk.Files` + `chunk.ShareDialog` + `chunk.FilesShare`）：
//!
//! * 创建：`POST /app/share/url`，body
//!   `{shareId:"", fileIds:"a,b", folderIds:"c,d", code:"", amt:"", term, showRecommend:0,
//!     showUpTime:1, showDownloads:1, showComments:1, showStars:1, showLikes:1}`；
//!   响应 `data.shareUrl`（有提取码时网页端再拼 `?code=`）；单次最多选 5 项；
//!   `term`：`-1` 一次性、`0` 永久、`N` 保留 N 天（网页端默认 7 天）；
//! * 列表：`GET /app/record/share/list`（`offset` 页码 / `limit`），条目字段
//!   `{shareId, shareUrl, code, term, updTime, status, fileList:[{fileType, fileId, folderId,
//!   fileName, folderName, fileIcon, folderIcon, status}]}`；
//! * 取消：`POST /app/share/cancel {shareIds:"id1,id2"}`。
//!
//! **未逆向的部分**：分享查看页（`share.feijipan.com`，独立站点/接口）未抓包，
//! 因此「解析分享 / 转存」不实现（`caps.share_info=false`、`caps.share_save=false`），
//! 调用会返回明确的 `Unsupported`，不伪造结果。

use crate::api::{vstr, snippet};
use crate::files;
use crate::FeijipanDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::util::{join_path, norm_path};
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

const SHARE_PAGE: usize = 110;
/// 网页端限制：单次分享最多 5 项。
pub(crate) const MAX_SHARE_ITEMS: usize = 5;

/// 小飞机分享有效期天数（网页端 `term`）：`0` 永久、`N` 天；创建时默认 7 天。
pub(crate) fn term_from_days(days: u32) -> i64 {
    if days == 0 {
        0
    } else {
        (days as i64).clamp(1, 3650)
    }
}

/// 分享链接（带提取码时拼 `?code=`，与网页端一致）。
pub(crate) fn share_url_with_code(base: &str, code: &str) -> String {
    let b = base.trim();
    if b.is_empty() || code.trim().is_empty() {
        return b.to_string();
    }
    if b.contains("code=") {
        return b.to_string();
    }
    let sep = if b.contains('?') { '&' } else { '?' };
    format!("{b}{sep}code={}", code.trim())
}

/// 解析分享列表项为 [`ShareInfo`]。
pub(crate) fn share_info_from_item(item: &Value) -> ShareInfo {
    let share_id = vstr(item.get("shareId"));
    let code = vstr(item.get("code"));
    let base = vstr(item.get("shareUrl"));
    let term = item.get("term").and_then(Value::as_i64).unwrap_or(0);
    let upd = files::parse_time(&vstr(item.get("updTime")));
    let expire_at = if term > 0 {
        upd.map(|t| t + term * 86400)
    } else {
        None
    };
    let title = share_title(item);
    ShareInfo {
        share_id,
        url: share_url_with_code(&base, &code),
        password: code,
        expire_at,
        title,
    }
}

/// 分享标题：首个文件名 + 「等 N 项」。
pub(crate) fn share_title(item: &Value) -> String {
    let files = item
        .get("fileList")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let name = |f: &Value| -> String {
        let n = vstr(f.get("fileName"));
        if n.is_empty() {
            vstr(f.get("folderName"))
        } else {
            n
        }
    };
    match files.len() {
        0 => String::new(),
        1 => name(&files[0]),
        n => format!("{} 等{}项", name(&files[0]), n),
    }
}

/// 拉取全部分享列表（自动翻页）。
pub(crate) async fn fetch_all_shares(drive: &FeijipanDrive) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut page = 1usize;
    loop {
        let root = drive
            .api
            .get(
                "/app/record/share/list",
                &[
                    ("offset", page.to_string()),
                    ("limit", SHARE_PAGE.to_string()),
                ],
            )
            .await?;
        // `list` / `totalPage` 在响应根（实测）
        let list = root
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        out.extend(list.iter().cloned());
        let total_page = root
            .get("totalPage")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if list.is_empty() || page >= total_page {
            break;
        }
        page += 1;
        if page > 100 {
            break;
        }
    }
    Ok(out)
}

/// 创建分享。
pub(crate) async fn create_share(
    drive: &FeijipanDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    if paths.is_empty() {
        return Err(Error::other("分享至少需要选择一个文件或目录"));
    }
    if paths.len() > MAX_SHARE_ITEMS {
        return Err(Error::other(format!(
            "小飞机网盘单次最多分享 {MAX_SHARE_ITEMS} 项（网页端限制）"
        )));
    }
    let password = opts.password.as_deref().unwrap_or("").trim().to_string();
    if !password.is_empty() && (password.chars().count() != 4 || password.chars().any(|c| c.is_whitespace())) {
        return Err(Error::other("小飞机网盘提取码为 4 位数字/字母组合"));
    }
    let mut file_ids: Vec<String> = Vec::new();
    let mut folder_ids: Vec<String> = Vec::new();
    let mut entries: Vec<RemoteEntry> = Vec::new();
    for p in paths {
        let e = files::resolve(drive, p).await?;
        if e.is_dir {
            folder_ids.push(e.id.clone());
        } else {
            file_ids.push(e.id.clone());
        }
        entries.push(e);
    }
    let term = term_from_days(opts.expire_days);
    let body = json!({
        "shareId": "",
        "fileIds": file_ids.join(","),
        "folderIds": folder_ids.join(","),
        "code": password,
        "amt": "",
        "term": term,
        "showRecommend": 0,
        "showUpTime": 1,
        "showDownloads": 1,
        "showComments": 1,
        "showStars": 1,
        "showLikes": 1,
    });
    let root = drive.api.post("/app/share/url", &body).await?;
    // 实测：`shareUrl` 在响应根（`{msg, code, shareSize, shareUrl, shareNum}`）
    let mut base = vstr(root.get("shareUrl"));
    if base.is_empty() {
        base = vstr(root.pointer("/data/shareUrl"));
    }
    if base.is_empty() {
        return Err(Error::other(format!(
            "小飞机网盘创建分享未返回 shareUrl：{}",
            snippet(&root.to_string())
        )));
    }
    let url = share_url_with_code(&base, &password);
    let title = if opts.title.trim().is_empty() {
        match entries.len() {
            0 => String::new(),
            1 => entries[0].name.clone(),
            n => format!("{} 等{}项", entries[0].name, n),
        }
    } else {
        opts.title.trim().to_string()
    };
    // 创建接口只回 shareUrl；再查列表补 shareId（取消分享要用）。
    let share_id = match fetch_all_shares(drive).await {
        Ok(list) => list
            .iter()
            .find(|it| {
                let u = vstr(it.get("shareUrl"));
                !u.is_empty() && (u == base || url.starts_with(&u))
            })
            .map(|it| vstr(it.get("shareId")))
            .unwrap_or_default(),
        Err(_) => String::new(),
    };
    Ok(ShareInfo {
        share_id,
        url,
        password,
        expire_at: if term > 0 {
            Some(wp_core::util::now_ts() + term * 86400)
        } else {
            None
        },
        title,
    })
}

/// 分享列表。
pub(crate) async fn list_shares(drive: &FeijipanDrive) -> Result<Vec<ShareInfo>> {
    let items = fetch_all_shares(drive).await?;
    Ok(items.iter().map(share_info_from_item).collect())
}

/// 取消分享（按 shareId）。
pub(crate) async fn cancel_shares(drive: &FeijipanDrive, ids: &[String]) -> Result<OpReport> {
    let ids: Vec<&str> = ids.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if ids.is_empty() {
        return Err(Error::other("取消分享需要提供 shareId 列表"));
    }
    drive
        .api
        .post("/app/share/cancel", &json!({"shareIds": ids.join(",")}))
        .await?;
    Ok(OpReport {
        ok: ids.len(),
        failed: 0,
        errors: Vec::new(),
    })
}

/// 解析分享：分享查看页（独立站点/接口）未逆向，明确不支持。
pub(crate) async fn share_info(
    _drive: &FeijipanDrive,
    _url: &str,
    _password: &str,
) -> Result<ShareDetail> {
    Err(Error::unsupported(
        "小飞机网盘分享查看页（share.feijipan.com）的解析/转存接口未逆向，当前仅支持分享创建/列表/取消",
    ))
}

/// 转存分享：同上，明确不支持。
pub(crate) async fn save_shared(
    _drive: &FeijipanDrive,
    _url: &str,
    _password: &str,
    _dest_dir: &str,
) -> Result<OpReport> {
    Err(Error::unsupported(
        "小飞机网盘分享转存接口未逆向，当前仅支持分享创建/列表/取消",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn term_mapping() {
        assert_eq!(term_from_days(0), 0);
        assert_eq!(term_from_days(1), 1);
        assert_eq!(term_from_days(7), 7);
        assert_eq!(term_from_days(100000), 3650);
    }

    #[test]
    fn url_with_code() {
        assert_eq!(
            share_url_with_code("https://share.feijipan.com/s/abc", ""),
            "https://share.feijipan.com/s/abc"
        );
        assert_eq!(
            share_url_with_code("https://share.feijipan.com/s/abc", "ab12"),
            "https://share.feijipan.com/s/abc?code=ab12"
        );
        assert_eq!(
            share_url_with_code("https://share.feijipan.com/s/abc?x=1", "ab12"),
            "https://share.feijipan.com/s/abc?x=1&code=ab12"
        );
        // 已有 code 不重复拼
        assert_eq!(
            share_url_with_code("https://share.feijipan.com/s/abc?code=zzzz", "ab12"),
            "https://share.feijipan.com/s/abc?code=zzzz"
        );
        assert_eq!(share_url_with_code("", "ab12"), "");
    }

    #[test]
    fn share_item_to_info() {
        let item = json!({
            "shareId": "S1",
            "shareUrl": "https://share.feijipan.com/s/abc",
            "code": "ab12",
            "term": 7,
            "updTime": "2026-12-30 12:00:00",
            "status": 0,
            "fileList": [
                {"fileType": 1, "fileId": "F1", "fileName": "a.txt"},
                {"fileType": 2, "folderId": "D1", "folderName": "目录"}
            ]
        });
        let info = share_info_from_item(&item);
        assert_eq!(info.share_id, "S1");
        assert_eq!(info.url, "https://share.feijipan.com/s/abc?code=ab12");
        assert_eq!(info.password, "ab12");
        assert_eq!(info.title, "a.txt 等2项");
        let upd = files::parse_time("2026-12-30 12:00:00").unwrap();
        assert_eq!(info.expire_at, Some(upd + 7 * 86400));
    }

    #[test]
    fn share_title_shapes() {
        assert_eq!(share_title(&json!({"fileList": []})), "");
        assert_eq!(
            share_title(&json!({"fileList": [{"folderName": "目录A"}]})),
            "目录A"
        );
        assert_eq!(
            share_title(&json!({"fileList": [
                {"fileName": "a.txt"}, {"fileName": "b.txt"}, {"fileName": "c.txt"}
            ]})),
            "a.txt 等3项"
        );
    }

    #[test]
    fn permanent_and_once_share_have_no_expiry() {
        let p = share_info_from_item(&json!({"shareId": "S", "shareUrl": "u", "term": 0}));
        assert!(p.expire_at.is_none());
        let o = share_info_from_item(&json!({"shareId": "S", "shareUrl": "u", "term": -1}));
        assert!(o.expire_at.is_none());
        let _ = join_path;
        let _ = norm_path;
    }
}
