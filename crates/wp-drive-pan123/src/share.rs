//! 123云盘分享（创建 / 列表 / 取消）。
//!
//! 逆向自网页端 `ShareCreateModalAdapter` / `ShareList` chunk 并真机验证：
//!
//! * 创建：`POST share/create`
//!   `{driveId:0, expiration:"YYYY-MM-DDTHH:mm:ss+08:00", fileIdList:"id1,id2",
//!     shareName, sharePwd, event:"shareCreate", fileNum, renameVisible:false,
//!     shareModality, operatePlace:1, trafficSwitch:1}`；
//!   * `expiration`：1 天 = 当前+24h；7 天 = +168h；30 天 = +720h；永久 = `2099-12-12T08:00:00+08:00`；
//!   * `shareModality`：1/2/3 对应 1/7/30 天，4 = 永久；
//!   * 响应 `data`：`ShareId`、`ShareKey`、`shareLinkList.list[]`（第一条即分享链接，
//!     形如 `https://<uid>.share.123pan.cn/123pan/<ShareKey>`）、`shareMessage` 等；
//! * 列表：`GET share/list?driveId=0&limit=500&next=0&orderBy=create_at&orderDirection=desc
//!   &SearchData=&event=shareListFile`，响应 `data.InfoList[]`（`ShareId/ShareName/SharePwd/
//!   ShareKey/Expiration/...`）；
//! * 取消：`POST share/delete {driveId:0, shareInfoList:[{shareId}], isPayShare:0,
//!   event:"shareCancel", operatePlace:2}`。
//!
//! 注：转存他人分享（`share_info` / `share_saved`）在分享页另一套前端里，未逆向，能力置 false。

use crate::api::vstr;
use crate::files;
use crate::Pan123Drive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, ShareInfo};
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

/// 永久分享的过期时间（网页端固定用 2099-12-12 08:00:00 +08:00）。
pub(crate) const FOREVER_EXPIRATION: &str = "2099-12-12T08:00:00+08:00";
/// 网页端自动生成提取码的字符表。
const PWD_CHARS: &[u8] = b"qwertyuiopasdfghjklzxcvbnmQWERTYUIOPASDFGHJKLZXCVBNM0123456789";

/// 按天数算过期时间（北京时间 `+08:00`）与 `shareModality`。
pub(crate) fn expiration_for_days(days: u32, now_ts: i64) -> (String, i64) {
    match days {
        0 => (FOREVER_EXPIRATION.to_string(), 4),
        1 => (fmt_bj(now_ts + 24 * 3600), 1),
        7 => (fmt_bj(now_ts + 168 * 3600), 2),
        30 => (fmt_bj(now_ts + 720 * 3600), 3),
        d => (fmt_bj(now_ts + d as i64 * 24 * 3600), 1),
    }
}

/// 把 Unix 秒格式化为北京时间 `YYYY-MM-DDTHH:mm:ss+08:00`。
pub(crate) fn fmt_bj(ts: i64) -> String {
    let dt = chrono::DateTime::from_timestamp(ts, 0).unwrap_or_else(|| chrono::DateTime::from_timestamp(0, 0).expect("epoch"));
    let bj = dt + chrono::Duration::hours(8);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+08:00",
        chrono::Datelike::year(&bj),
        chrono::Datelike::month(&bj),
        chrono::Datelike::day(&bj),
        chrono::Timelike::hour(&bj),
        chrono::Timelike::minute(&bj),
        chrono::Timelike::second(&bj),
    )
}

/// 生成 4 位提取码（与网页端一致：62 字符表随机 4 位）。
pub(crate) fn random_pwd() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..4)
        .map(|_| PWD_CHARS[rng.gen_range(0..PWD_CHARS.len())] as char)
        .collect()
}

/// 创建分享请求体。
pub(crate) fn build_create_share_body(
    ids: &[String],
    title: &str,
    password: &str,
    expire_days: u32,
    now_ts: i64,
) -> Value {
    let (expiration, modality) = expiration_for_days(expire_days, now_ts);
    let file_ids: Vec<String> = ids.to_vec();
    json!({
        "driveId": 0,
        "expiration": expiration,
        "fileIdList": file_ids.join(","),
        "shareName": title,
        "sharePwd": password,
        "event": "shareCreate",
        "fileNum": ids.len(),
        "renameVisible": false,
        "shareModality": modality,
        "operatePlace": 1,
        "trafficSwitch": 1,
    })
}

/// 从创建响应里解析分享信息。
pub(crate) fn parse_create_response(data: &Value, fallback_title: &str, password: &str, expire_days: u32, now_ts: i64) -> Result<ShareInfo> {
    let share_id = vstr(data.get("ShareId").or_else(|| data.get("shareId")));
    let share_key = vstr(data.get("ShareKey").or_else(|| data.get("shareKey")));
    let mut url = vstr(data.get("ShareUrl").or_else(|| data.get("shareUrl")));
    if url.is_empty() {
        if let Some(list) = data.pointer("/shareLinkList/list").and_then(Value::as_array) {
            if let Some(first) = list.first().and_then(Value::as_str) {
                url = first.trim().to_string();
            }
        }
    }
    if url.is_empty() && !share_key.is_empty() {
        url = format!("https://www.123pan.com/s/{share_key}");
    }
    if share_id.is_empty() && url.is_empty() {
        return Err(Error::other(format!(
            "123云盘创建分享未返回 ShareId/链接：{}",
            crate::api::snippet(&data.to_string())
        )));
    }
    let (expiration, _) = expiration_for_days(expire_days, now_ts);
    let expire_at = if expire_days == 0 {
        None
    } else {
        files::parse_time(&expiration)
    };
    let title = {
        let n = vstr(data.get("ShareName").or_else(|| data.get("shareName")));
        if n.is_empty() {
            fallback_title.to_string()
        } else {
            n
        }
    };
    Ok(ShareInfo {
        share_id,
        url,
        password: password.to_string(),
        expire_at,
        title,
    })
}

/// 列表项 → ShareInfo。
pub(crate) fn share_from_item(item: &Value) -> ShareInfo {
    let share_id = vstr(item.get("ShareId").or_else(|| item.get("shareId")));
    let share_key = vstr(item.get("ShareKey").or_else(|| item.get("shareKey")));
    let mut url = vstr(item.get("ShareUrl").or_else(|| item.get("shareUrl")));
    if url.is_empty() {
        if let Some(list) = item.pointer("/shareLinkList/list").and_then(Value::as_array) {
            if let Some(first) = list.first().and_then(Value::as_str) {
                url = first.trim().to_string();
            }
        }
    }
    if url.is_empty() && !share_key.is_empty() {
        url = format!("https://www.123pan.com/s/{share_key}");
    }
    let expiration = vstr(item.get("Expiration").or_else(|| item.get("expiration")));
    let expire_at = files::parse_time(&expiration).filter(|t| *t > 0);
    ShareInfo {
        share_id,
        url,
        password: vstr(item.get("SharePwd").or_else(|| item.get("sharePwd"))),
        expire_at,
        title: vstr(item.get("ShareName").or_else(|| item.get("shareName"))),
    }
}

/// 取消分享请求体。
pub(crate) fn build_cancel_body(ids: &[String]) -> Value {
    let list: Vec<Value> = ids
        .iter()
        .map(|id| json!({"shareId": files::parse_id(id)}))
        .collect();
    json!({
        "driveId": 0,
        "shareInfoList": list,
        "isPayShare": 0,
        "event": "shareCancel",
        "operatePlace": 2,
    })
}

/// 列表查询串。
pub(crate) fn build_list_query(next: &str) -> String {
    format!(
        "share/list?driveId=0&limit=500&next={}&orderBy=create_at&orderDirection=desc&SearchData=&event=shareListFile",
        files::encode_query(next)
    )
}

pub(crate) async fn create_share(
    drive: &Pan123Drive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    if paths.is_empty() {
        return Err(Error::other("123云盘：请先选择要分享的文件"));
    }
    let mut ids: Vec<String> = Vec::new();
    let mut first_name = String::new();
    for p in paths {
        let e = files::resolve(drive, p).await?;
        if first_name.is_empty() {
            first_name = e.name.clone();
        }
        ids.push(e.id);
    }
    let password = match &opts.password {
        Some(p) if !p.trim().is_empty() => p.trim().to_string(),
        _ => random_pwd(),
    };
    let title = if opts.title.trim().is_empty() {
        first_name.clone()
    } else {
        opts.title.trim().to_string()
    };
    let now = crate::api::now_unix();
    let body = build_create_share_body(&ids, &title, &password, opts.expire_days, now);
    let data = drive.api.post("share/create", &body).await?;
    parse_create_response(&data, &title, &password, opts.expire_days, now)
}

pub(crate) async fn list_shares(drive: &Pan123Drive) -> Result<Vec<ShareInfo>> {
    let mut out = Vec::new();
    let mut next = "0".to_string();
    for _ in 0..40 {
        let q = build_list_query(&next);
        let data = drive.api.get(&q).await?;
        let items = data
            .get("InfoList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let s = share_from_item(it);
            if !s.share_id.is_empty() || !s.url.is_empty() {
                out.push(s);
            }
        }
        let nxt = vstr(data.get("Next"));
        if empty || nxt.is_empty() || nxt == "-1" || nxt == next {
            break;
        }
        next = nxt;
    }
    Ok(out)
}

pub(crate) async fn cancel_shares(drive: &Pan123Drive, ids: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    let ids: Vec<String> = ids.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if ids.is_empty() {
        report.fail("123云盘：缺少要取消的分享 id");
        return Ok(report);
    }
    let body = build_cancel_body(&ids);
    match drive.api.post("share/delete", &body).await {
        Ok(_) => {
            for _ in &ids {
                report.success();
            }
        }
        Err(e) => {
            for id in &ids {
                report.fail(format!("share {id}: {e}"));
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiration_rules() {
        let now = 1798649804; // 2026-12-31 00:56:44 +08:00
        let (e, m) = expiration_for_days(0, now);
        assert_eq!(e, "2099-12-12T08:00:00+08:00");
        assert_eq!(m, 4);
        let (e, m) = expiration_for_days(1, now);
        assert_eq!(e, "2027-01-01T00:56:44+08:00");
        assert_eq!(m, 1);
        let (e, m) = expiration_for_days(7, now);
        assert_eq!(e, "2027-01-07T00:56:44+08:00");
        assert_eq!(m, 2);
        let (e, m) = expiration_for_days(30, now);
        assert_eq!(e, "2027-01-30T00:56:44+08:00");
        assert_eq!(m, 3);
        let (e, m) = expiration_for_days(3, now);
        assert_eq!(e, "2027-01-03T00:56:44+08:00");
        assert_eq!(m, 1);
    }

    #[test]
    fn fmt_bj_cross_day() {
        assert_eq!(fmt_bj(1798649736), "2026-12-31T00:55:36+08:00");
        // 2026-12-30 16:00:00 UTC = 2026-12-31 00:00:00 北京
        assert_eq!(fmt_bj(1798646400), "2026-12-31T00:00:00+08:00");
    }

    #[test]
    fn random_pwd_is_4_chars_from_alphabet() {
        let p = random_pwd();
        assert_eq!(p.chars().count(), 4);
        assert!(p.bytes().all(|b| PWD_CHARS.contains(&b)));
        // 两次基本不同（4 位 62 字符表，碰撞概率 ~1/14M）
        assert_ne!(random_pwd(), random_pwd());
    }

    #[test]
    fn create_body_shape() {
        let b = build_create_share_body(&["70903618".into(), "42".into()], "标题", "abcd", 1, 1798649804);
        assert_eq!(b["driveId"], 0);
        assert_eq!(b["expiration"], "2027-01-01T00:56:44+08:00");
        assert_eq!(b["fileIdList"], "70903618,42");
        assert_eq!(b["shareName"], "标题");
        assert_eq!(b["sharePwd"], "abcd");
        assert_eq!(b["event"], "shareCreate");
        assert_eq!(b["fileNum"], 2);
        assert_eq!(b["renameVisible"], false);
        assert_eq!(b["shareModality"], 1);
        assert_eq!(b["operatePlace"], 1);
        assert_eq!(b["trafficSwitch"], 1);
    }

    #[test]
    fn parse_create_response_links() {
        let d = json!({
            "ShareId": 5354198,
            "ShareKey": "Es0zVv-dzPM",
            "shareLinkList": {"list": ["https://1815742301.share.123pan.cn/123pan/Es0zVv-dzPM"], "standBy": "x"},
            "shareMessage": "来自123云盘的分享"
        });
        let s = parse_create_response(&d, "t", "abcd", 0, 1798649804).unwrap();
        assert_eq!(s.share_id, "5354198");
        assert_eq!(s.url, "https://1815742301.share.123pan.cn/123pan/Es0zVv-dzPM");
        assert_eq!(s.password, "abcd");
        assert_eq!(s.title, "t");
        assert!(s.expire_at.is_none());
        // 无 shareLinkList 时按 ShareKey 兜底
        let s2 = parse_create_response(&json!({"ShareId": 1, "ShareKey": "K"}), "t", "p", 1, 1798649804).unwrap();
        assert_eq!(s2.url, "https://www.123pan.com/s/K");
        assert!(s2.expire_at.is_some());
        assert!(parse_create_response(&json!({}), "t", "p", 1, 0).is_err());
    }

    #[test]
    fn share_item_parse() {
        let item = json!({"ShareId": 5354198, "ShareName": "my share", "SharePwd": "abcd",
            "ShareKey": "Es0zVv-dzPM", "Expiration": "2099-12-12T08:00:00+08:00"});
        let s = share_from_item(&item);
        assert_eq!(s.share_id, "5354198");
        assert_eq!(s.title, "my share");
        assert_eq!(s.password, "abcd");
        assert_eq!(s.url, "https://www.123pan.com/s/Es0zVv-dzPM");
        assert!(s.expire_at.is_some());
        let s2 = share_from_item(&json!({"ShareId": "9", "ShareUrl": "https://u.share/1"}));
        assert_eq!(s2.url, "https://u.share/1");
    }

    #[test]
    fn cancel_body_shape() {
        let b = build_cancel_body(&["5354198".into()]);
        assert_eq!(b["driveId"], 0);
        assert_eq!(b["shareInfoList"][0]["shareId"], 5354198);
        assert_eq!(b["isPayShare"], 0);
        assert_eq!(b["event"], "shareCancel");
        assert_eq!(b["operatePlace"], 2);
    }

    #[test]
    fn list_query_shape() {
        let q = build_list_query("0");
        assert!(q.starts_with("share/list?"));
        assert!(q.contains("driveId=0"));
        assert!(q.contains("limit=500"));
        assert!(q.contains("orderBy=create_at"));
        assert!(q.contains("event=shareListFile"));
        assert!(q.contains("SearchData="));
    }
}
