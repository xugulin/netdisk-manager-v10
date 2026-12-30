//! 移动云盘分享：创建 / 列表 / 取消 / 详情 / 转存。
//!
//! * 创建 `POST {SHARE}/richlifeApp/devapp/IOutLink/getOutLink`（share-kd 域，需
//!   `mcloud-skey` + `x-yun-userDomainId: enabled`）；有效期 `period`: 长期不传、7 天 `7`、1 天 `1`
//!   （`periodUnit:1`）；提取码由服务端生成（`passwd`）。分享链接形如
//!   `https://yun.139.com/shareweb/#/w/i/<linkID>`；
//! * 列表 `POST {OLD}/getOutLinkList`、取消 `POST {OLD}/delOutLink`（旧网关，`linkIDs` 数组 +
//!   `commonAccountInfo`，需 `mcloud-userid-flag:1` + `mcloud-skey`）；
//! * 详情/文件列表 `POST {SHARE}/richlifeApp/devapp/IOutLink/getOutLinkInfoV6`
//!   （`pCaID:"root"`，明文 body 可通；`resultCode` 非 `"0"` 要报错，如 `200000727 外链不存在`）；
//! * 转存 `POST {SHARE}/richlifeApp/devapp/IBatchOprTask/createOuterLinkBatchOprTask`
//!   （shareweb 端通道 channel 10213406）。**注意**：单账号无法正向验证——转存自己的分享会被
//!   拒绝 `200000401`；适配器按 shareweb 逆向参数实现，真实转存请用其他账号的分享链接复测。

use crate::api::{
    map_biz_error, vstr, ReqOpts, OLD_BASE, SHARE_BASE,
};
use crate::files::{self, parse_time};
use crate::session::Session;
use crate::YidongDrive;
use serde_json::{json, Map, Value};
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::util::{base_name, join_path, norm_path, now_ts};
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

fn common_account(s: &Session) -> Value {
    json!({"account": s.account, "accountType": 1})
}

/// 从分享链接里解析 `linkID`。
pub(crate) fn parse_link_id(url: &str) -> Option<String> {
    let t = url.trim();
    if t.is_empty() {
        return None;
    }
    for marker in ["/w/i/", "/m/i/"] {
        if let Some(pos) = t.find(marker) {
            let rest = &t[pos + marker.len()..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    for key in ["linkID=", "linkId=", "linkid="] {
        if let Some(pos) = t.find(key) {
            let rest = &t[pos + key.len()..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    if t.len() >= 8
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Some(t.to_string());
    }
    None
}

/// 从分享链接 query 里取提取码（`pwd=` / `code=` / `passwd=`）。
pub(crate) fn extract_password_from_url(url: &str) -> Option<String> {
    for key in ["pwd=", "code=", "passwd=", "password="] {
        if let Some(pos) = url.find(key) {
            let rest = &url[pos + key.len()..];
            let v: String = rest
                .chars()
                .take_while(|c| *c != '&' && *c != '#' && *c != '/')
                .collect();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn parse_expire(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => {
            let x = n.as_i64()?;
            Some(if x > 100_000_000_000 { x / 1000 } else { x })
        }
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(x) = t.parse::<i64>() {
                return Some(if x > 100_000_000_000 { x / 1000 } else { x });
            }
            parse_time(t)
        }
        _ => None,
    }
}

/// 分享标题截断（对齐网页端：>60 字符保留前 15 + 后 15）。
fn truncate_title(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    let head: String = chars[..15].iter().collect();
    let tail: String = chars[chars.len() - 15..].iter().collect();
    format!("{head}...{tail}")
}

fn pick<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str) {
            if !s.is_empty() {
                return s;
            }
        }
    }
    ""
}

/// 创建分享。
pub(crate) async fn create_share(
    drive: &YidongDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    let s = drive.api.snapshot();
    if s.authorization.trim().is_empty() {
        return Err(Error::auth("移动云盘未登录：请先登录后再创建分享"));
    }
    if s.ud_id.trim().is_empty() {
        return Err(Error::other(
            "缺少 userDomainId（ud_id）：无法创建分享，请重新登录并导入完整 Cookie",
        ));
    }
    if paths.is_empty() {
        return Err(Error::other("分享至少需要一个文件或目录"));
    }
    let mut co: Vec<String> = Vec::new();
    let mut ca: Vec<String> = Vec::new();
    let mut first_name = String::new();
    for p in paths {
        let e = files::resolve(drive, p).await?;
        if e.id.trim().is_empty() {
            return Err(Error::other(format!("{} 缺少 fileId，无法分享", e.path)));
        }
        if first_name.is_empty() {
            first_name = e.name.clone();
        }
        if e.is_dir {
            ca.push(e.id);
        } else {
            co.push(e.id);
        }
    }
    let raw_title = if opts.title.trim().is_empty() {
        if paths.len() == 1 && !first_name.is_empty() {
            first_name.clone()
        } else {
            format!("{}个文件", paths.len())
        }
    } else {
        opts.title.trim().to_string()
    };
    let title = truncate_title(&raw_title, 60);

    // 键顺序对齐抓包（签名按我们实际序列化的文本计算，顺序仅影响可读性）。
    let mut req = Map::new();
    req.insert("linkType".into(), json!(0));
    req.insert("subLinkType".into(), json!(0));
    req.insert("encrypt".into(), json!(1));
    req.insert("coIDLst".into(), json!({"item": co}));
    req.insert("caIDLst".into(), json!({"item": ca}));
    req.insert("pubType".into(), json!(1));
    req.insert("dedicatedName".into(), json!(title));
    if opts.expire_days > 0 {
        req.insert("period".into(), json!(opts.expire_days));
    }
    req.insert("periodUnit".into(), json!(1));
    req.insert("viewerLst".into(), json!({}));
    req.insert("userDomainId".into(), json!(s.ud_id));
    req.insert(
        "extInfo".into(),
        json!({"isWatermark": 0, "shareChannel": "3001"}),
    );
    req.insert("passwdAutoFill".into(), json!(0));
    req.insert("commonAccountInfo".into(), common_account(&s));
    let body = json!({ "getOutLinkReq": Value::Object(req) });
    let data = drive
        .api
        .post(
            &format!("{SHARE_BASE}/richlifeApp/devapp/IOutLink/getOutLink"),
            &body,
            ReqOpts::share(),
        )
        .await?;
    let set = data
        .get("getOutLinkResSet")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .ok_or_else(|| {
            Error::other(format!(
                "移动云盘分享创建失败：未返回分享信息（{}）",
                crate::api::snippet(&data.to_string())
            ))
        })?;
    let link_id = vstr(set.get("linkID"));
    let link_url = vstr(set.get("linkUrl"));
    if link_id.is_empty() || link_url.is_empty() {
        return Err(Error::other(format!(
            "移动云盘分享创建失败：缺少 linkID/linkUrl（{}）",
            crate::api::snippet(&set.to_string())
        )));
    }
    let first = {
        let n = vstr(set.get("firstFileName"));
        if n.is_empty() {
            title
        } else {
            n
        }
    };
    Ok(ShareInfo {
        share_id: link_id,
        url: link_url,
        password: vstr(set.get("passwd")),
        expire_at: if opts.expire_days > 0 {
            Some(now_ts() + (opts.expire_days as i64) * 86400)
        } else {
            None
        },
        title: first,
    })
}

/// 我发出的分享列表（旧网关）。
pub(crate) async fn list_shares(drive: &YidongDrive) -> Result<Vec<ShareInfo>> {
    let s = drive.api.snapshot();
    if s.authorization.trim().is_empty() {
        return Err(Error::auth("移动云盘未登录"));
    }
    let url = format!("{OLD_BASE}/getOutLinkList");
    let mut out = Vec::new();
    let mut b = 1u64;
    for _page in 0..50 {
        let body = json!({
            "getOutLinkLstReq": {
                "needSetAccount": true,
                "srt": 1,
                "srtDr": 0,
                "bNum": b,
                "eNum": b + 99,
                "qryType": 1,
                "commonAccountInfo": common_account(&s),
            },
        });
        let data = drive.api.post(&url, &body, ReqOpts::old()).await?;
        let res = data.get("getOutLinkLstRes").cloned().unwrap_or(Value::Null);
        let arr = res
            .get("outLinks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let n = arr.len();
        for o in &arr {
            let link_id = vstr(o.get("linkID"));
            let link_url = vstr(o.get("url"));
            if link_id.is_empty() && link_url.is_empty() {
                continue;
            }
            out.push(ShareInfo {
                share_id: link_id,
                url: link_url,
                password: vstr(o.get("passwd")),
                expire_at: parse_expire(o.get("expireTime").or_else(|| o.get("expireAt"))),
                title: vstr(o.get("lkName")),
            });
        }
        let count = vstr(res.get("count")).parse::<u64>().unwrap_or(0);
        if n < 100 || (count > 0 && out.len() as u64 >= count) {
            break;
        }
        b += 100;
    }
    Ok(out)
}

/// 取消分享。
pub(crate) async fn cancel_shares(drive: &YidongDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Ok(OpReport::default());
    }
    let s = drive.api.snapshot();
    if s.authorization.trim().is_empty() {
        return Err(Error::auth("移动云盘未登录"));
    }
    let mut req = Map::new();
    req.insert("linkIDs".into(), json!(ids));
    req.insert("commonAccountInfo".into(), common_account(&s));
    let body = json!({ "delOutLinkReq": Value::Object(req) });
    drive
        .api
        .post(&format!("{OLD_BASE}/delOutLink"), &body, ReqOpts::old())
        .await?;
    let mut rep = OpReport::default();
    rep.ok = ids.len();
    Ok(rep)
}

/// 拉取分享详情原始 `data`。
async fn fetch_share_data(drive: &YidongDrive, link_id: &str, pwd: &str) -> Result<Value> {
    let s = drive.api.snapshot();
    let body = json!({
        "getOutLinkInfoReq": {
            "account": s.account,
            "linkID": link_id,
            "passwd": pwd,
            "caSrt": "",
            "coSrt": "",
            "srtDr": 0,
            "bNum": 1,
            "pCaID": "root",
            "eNum": 100,
        }
    });
    drive
        .api
        .post(
            &format!("{SHARE_BASE}/richlifeApp/devapp/IOutLink/getOutLinkInfoV6"),
            &body,
            ReqOpts::share(),
        )
        .await
}

/// 解析分享链接（转存前预览）。
pub(crate) async fn share_info(
    drive: &YidongDrive,
    url: &str,
    password: &str,
) -> Result<ShareDetail> {
    let link_id = parse_link_id(url).ok_or_else(|| {
        Error::other(
            "无法从链接中解析移动云盘分享 ID：应形如 https://yun.139.com/shareweb/#/w/i/<linkID>",
        )
    })?;
    let pwd = if password.trim().is_empty() {
        extract_password_from_url(url).unwrap_or_default()
    } else {
        password.trim().to_string()
    };
    let data = fetch_share_data(drive, &link_id, &pwd).await?;
    let title = vstr(data.get("lkName"));
    let owner = vstr(data.get("owner"));
    let brw = data.get("brwTimes").and_then(Value::as_u64).unwrap_or(0);
    let dl = data.get("dlTimes").and_then(Value::as_u64).unwrap_or(0);
    let sv = data.get("svTimes").and_then(Value::as_u64).unwrap_or(0);
    let actual_pwd = {
        let p = vstr(data.get("password"));
        if p.is_empty() {
            pwd.clone()
        } else {
            p
        }
    };
    let mut files: Vec<RemoteEntry> = Vec::new();
    if let Some(arr) = data.get("coLst").and_then(Value::as_array) {
        for it in arr {
            let id = pick(it, &["coID", "fileId", "contentID"]).to_string();
            let name = pick(it, &["coName", "name", "fileName"]).to_string();
            if id.is_empty() && name.is_empty() {
                continue;
            }
            let size = it
                .get("coSize")
                .and_then(Value::as_u64)
                .or_else(|| it.get("size").and_then(Value::as_u64))
                .unwrap_or(0);
            let mut e = RemoteEntry::file(name.clone(), join_path("/", &name), size);
            e.id = id;
            e.modified = parse_time(pick(it, &["udTime", "updatedAt"]));
            e.thumbnail = {
                let t = pick(it, &["thumbnailURL", "bthumbnailURL"]);
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            };
            e.raw = Some(it.clone());
            files.push(e);
        }
    }
    if let Some(arr) = data.get("caLst").and_then(Value::as_array) {
        for it in arr {
            let id = pick(it, &["caID", "coID", "fileId"]).to_string();
            let name = pick(it, &["caName", "coName", "name"]).to_string();
            if id.is_empty() && name.is_empty() {
                continue;
            }
            let mut e = RemoteEntry::dir(name.clone(), join_path("/", &name));
            e.id = id;
            e.modified = parse_time(pick(it, &["udTime", "updatedAt"]));
            e.raw = Some(it.clone());
            files.push(e);
        }
    }
    let expire_at = parse_expire(data.get("expireTime").or_else(|| data.get("expireAt")));
    let note = format!(
        "分享者 {} · 浏览 {} 次 · 下载 {} 次 · 转存 {} 次",
        if owner.is_empty() { "未知" } else { &owner },
        brw,
        dl,
        sv
    );
    Ok(ShareDetail {
        title,
        url: url.trim().to_string(),
        password: actual_pwd,
        files,
        expire_at,
        note,
    })
}

/// 转存分享到自己的网盘目录。
pub(crate) async fn save_shared(
    drive: &YidongDrive,
    url: &str,
    password: &str,
    dest_dir: &str,
) -> Result<OpReport> {
    let s = drive.api.snapshot();
    if s.authorization.trim().is_empty() {
        return Err(Error::auth("移动云盘未登录：请先登录后再转存分享"));
    }
    let link_id = parse_link_id(url).ok_or_else(|| {
        Error::other(
            "无法从链接中解析移动云盘分享 ID：应形如 https://yun.139.com/shareweb/#/w/i/<linkID>",
        )
    })?;
    let pwd = if password.trim().is_empty() {
        extract_password_from_url(url).unwrap_or_default()
    } else {
        password.trim().to_string()
    };
    let data = fetch_share_data(drive, &link_id, &pwd).await?;
    let owner = vstr(data.get("owner"));
    let mut co_ids: Vec<String> = Vec::new();
    let mut ca_ids: Vec<String> = Vec::new();
    if let Some(arr) = data.get("coLst").and_then(Value::as_array) {
        for it in arr {
            let id = pick(it, &["coID", "fileId", "contentID"]).to_string();
            if !id.is_empty() {
                co_ids.push(id);
            }
        }
    }
    if let Some(arr) = data.get("caLst").and_then(Value::as_array) {
        for it in arr {
            let id = pick(it, &["caID", "coID", "fileId"]).to_string();
            if !id.is_empty() {
                ca_ids.push(id);
            }
        }
    }
    let count = co_ids.len() + ca_ids.len();
    if count == 0 {
        return Err(Error::other("该分享里没有可转存的文件/目录"));
    }
    let dest = norm_path(dest_dir);
    let (target_id, target_name) = if dest == "/" {
        // 网页端根目录在转存任务里用 "root" 表示。
        ("root".to_string(), "全部".to_string())
    } else {
        let e = files::resolve(drive, &dest).await?;
        if !e.is_dir {
            return Err(Error::other(format!(
                "转存目标 {} 不是目录",
                dest
            )));
        }
        (e.id, base_name(&dest))
    };
    let need_pwd = !pwd.trim().is_empty();
    let body = json!({
        "createOuterLinkBatchOprTaskReq": {
            "msisdn": s.account,
            "ownerAccount": owner,
            "taskType": 1,
            "taskInfo": {
                "linkID": link_id,
                "contentInfoList": co_ids,
                "catalogInfoList": ca_ids,
                "newCatalogID": target_id,
                "newCatalogName": target_name,
                "needPassword": need_pwd,
            },
            "linkID": link_id,
            "needPassword": need_pwd,
        },
        "commonAccountInfo": common_account(&s),
    });
    let root = drive
        .api
        .post_raw(
            &format!("{SHARE_BASE}/richlifeApp/devapp/IBatchOprTask/createOuterLinkBatchOprTask"),
            &body,
            ReqOpts::share_transfer(),
        )
        .await?;
    let rc = vstr(root.get("resultCode"));
    let code = vstr(root.get("code"));
    let desc = {
        let d = vstr(root.get("desc"));
        if d.is_empty() {
            vstr(root.get("message"))
        } else {
            d
        }
    };
    let ok = if !rc.is_empty() {
        rc == "0" || rc == "0000"
    } else {
        root.get("success").and_then(Value::as_bool).unwrap_or(false)
            && (code == "0" || code == "0000")
    };
    if !ok {
        let c = if !rc.is_empty() && rc != "0" {
            rc
        } else {
            code
        };
        if c == "200000401" {
            return Err(Error::other(
                "移动云盘拒绝转存（200000401）：同账号不能转存自己创建的分享，或登录已过期；请用其他账号的分享链接验证",
            ));
        }
        return Err(map_biz_error(&c, &desc));
    }
    drive.clear_cache();
    // 响应通常带任务信息；能解析 batchFileResults 就按结果统计，否则按提交条目数计成功。
    let mut rep = OpReport::default();
    let results = root
        .pointer("/data/batchFileResults")
        .and_then(Value::as_array)
        .or_else(|| root.get("batchFileResults").and_then(Value::as_array));
    if let Some(arr) = results {
        for r in arr {
            let ec = vstr(r.get("errCode"));
            if ec.is_empty() || ec == "0" || ec == "0000" {
                rep.success();
            } else {
                rep.fail(format!("转存失败：{ec}"));
            }
        }
        if rep.ok + rep.failed == 0 {
            rep.ok = count;
        }
    } else {
        rep.ok = count;
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_link_ids() {
        assert_eq!(
            parse_link_id("https://yun.139.com/shareweb/#/w/i/FakeShareLink001").as_deref(),
            Some("FakeShareLink001")
        );
        assert_eq!(
            parse_link_id("https://yun.139.com/shareweb/#/w/i/FakeShareLink001?pwd=ab12").as_deref(),
            Some("FakeShareLink001")
        );
        assert_eq!(
            parse_link_id("https://yun.139.com/m/i?linkID=abc123XYZ").as_deref(),
            Some("abc123XYZ")
        );
        assert_eq!(parse_link_id("FakeShareLink001").as_deref(), Some("FakeShareLink001"));
        assert_eq!(parse_link_id("https://example.com/foo"), None);
        assert_eq!(parse_link_id(""), None);
    }

    #[test]
    fn extract_passwords() {
        assert_eq!(
            extract_password_from_url("https://yun.139.com/shareweb/#/w/i/abc?pwd=ab12").as_deref(),
            Some("ab12")
        );
        assert_eq!(
            extract_password_from_url("https://x/y?code=1ucq&x=2").as_deref(),
            Some("1ucq")
        );
        assert_eq!(extract_password_from_url("https://x/y"), None);
    }

    #[test]
    fn title_truncation_matches_web() {
        let short = "cmcc_probe_share";
        assert_eq!(truncate_title(short, 60), short);
        let long = "a".repeat(80);
        let t = truncate_title(&long, 60);
        assert!(t.contains("..."));
        assert_eq!(t.chars().count(), 33);
    }

    #[test]
    fn expire_parsing() {
        assert_eq!(parse_expire(Some(&json!(""))), None);
        assert_eq!(parse_expire(Some(&json!(1737196068))), Some(1737196068));
        assert_eq!(parse_expire(Some(&json!(1737196068000i64))), Some(1737196068));
        assert_eq!(
            parse_expire(Some(&json!("2025-01-18T18:27:48.937+08:00"))),
            Some(1737196068)
        );
    }
}
