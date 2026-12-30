//! 腾讯微云 Web 协议层（逆向自 www.weiyun.com/disk 网页 bundle 与真机抓包）。
//!
//! 业务接口统一为：
//!
//! ```text
//! POST https://www.weiyun.com/webapp/json/{protocol}/{name}?refer=chrome_linux&g_tk={wyctoken}&r={随机数}
//! Content-Type: application/json
//! Cookie: <登录 Cookie>
//!
//! {"req_header":"<header 的 JSON 字符串>",
//!  "req_body":"<body 的 JSON 字符串>"}
//! ```
//!
//! * `header`：`{seq(秒), type:1, cmd, appid:30013, version:3, major_version:3, minor_version:3,
//!   fix_version:3, wx_openid, user_flag, env_id}`；
//! * `body`：`{ReqMsg_body:{ext_req_head:{token_info, language_info:{language_type:2052}},
//!   ".weiyun.<Name>MsgReq_body":{...}}}`；
//! * 响应：`{data:{rsp_header:{retcode,retmsg}, rsp_body:{RspMsg_body:{...}}}}`，`retcode==0` 成功，
//!   业务字段直接位于 `RspMsg_body` 下。
//!
//! 上传走 FTN 两阶段协议（预上传 + 分片），详见 [`Api::pre_upload`] / [`Api::upload_piece`]。

use crate::session::Session;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use wp_core::{Error, Result};

pub(crate) const WEB_BASE: &str = "https://www.weiyun.com";
pub(crate) const UPLOAD_BASE: &str = "https://upload.weiyun.com";
pub(crate) const WEB_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
pub(crate) const APPID: i64 = 30013;
pub(crate) const REFER: &str = "chrome_linux";
pub(crate) const UPLOAD_BLOCK_SIZE: u64 = 1024 * 1024;

// ───────────── 命令号（与网页 bundle 中的 webapp 调用一一对应） ─────────────
pub(crate) const CMD_USER_INFO: i64 = 2201;
pub(crate) const CMD_DIR_LIST: i64 = 2208;
pub(crate) const CMD_DIR_CREATE: i64 = 2614;
pub(crate) const CMD_DIR_ATTR_MODIFY: i64 = 2615;
pub(crate) const CMD_FILE_RENAME: i64 = 2605;
pub(crate) const CMD_BATCH_MOVE: i64 = 2618;
pub(crate) const CMD_BATCH_DELETE: i64 = 2509;
pub(crate) const CMD_BATCH_DOWNLOAD: i64 = 2402;
pub(crate) const CMD_RECYCLE_LIST: i64 = 2702;
pub(crate) const CMD_RECYCLE_RESTORE: i64 = 2708;
pub(crate) const CMD_RECYCLE_CLEAR: i64 = 2710;
pub(crate) const CMD_SHARE_ADD: i64 = 12100;
pub(crate) const CMD_SHARE_LIST: i64 = 12008;
pub(crate) const CMD_SHARE_DELETE: i64 = 12007;
pub(crate) const CMD_SEARCH: i64 = 247251;
pub(crate) const CMD_LIB_PAGE_LIST: i64 = 26116;
pub(crate) const CMD_LIB_DIR_PATH: i64 = 26150;
pub(crate) const CMD_COPY_FROM_WEIYUN: i64 = 255000;
pub(crate) const CMD_PRE_UPLOAD: i64 = 247120;
pub(crate) const CMD_UPLOAD_PIECE: i64 = 247121;

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 取字符串字段（数字自动转字符串）。
pub(crate) fn vstr(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// 取整数字段（容忍字符串数字）。
pub(crate) fn vint(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// 微云时间字段是**毫秒**时间戳（如 `1798650185070`）；统一转成 Unix 秒。
pub(crate) fn ms_to_secs(v: Option<&Value>) -> Option<i64> {
    let raw = match v {
        Some(Value::Number(n)) => n.as_i64()?,
        Some(Value::String(s)) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    if raw <= 0 {
        None
    } else if raw > 100_000_000_000 {
        Some(raw / 1000)
    } else {
        Some(raw)
    }
}

/// 常见 HTTP/业务码是否表示「登录态失效」（网页端 `isLoginInvalid` 的集合 + SDK 集合）。
pub(crate) fn is_auth_code(code: i64) -> bool {
    matches!(
        code,
        -3000 | 1024
            | 4000
            | 10000
            | 1137
            | 190011
            | 190050
            | 190051
            | 190061
            | 190062
            | 190063
            | 190065
            | 20410
            | 20418
    )
}

/// 业务错误 → 统一 `Error`。
pub(crate) fn map_biz_error(code: i64, msg: &str) -> Error {
    let text = if msg.trim().is_empty() {
        format!("微云接口返回错误（{code}）")
    } else {
        format!("微云接口返回错误（{code}）：{msg}")
    };
    if is_auth_code(code) {
        Error::auth(format!(
            "{text}；登录态可能已失效，请重新用内置浏览器登录或导入最新 Cookie"
        ))
    } else if code == 50000 || code == 10603 {
        Error::server(code, format!("{text}（服务端繁忙，可稍后重试）"))
    } else {
        Error::server(code, text)
    }
}

/// 截断文本用于错误提示。
pub(crate) fn snippet(text: &str) -> String {
    let t = text.trim().replace('\n', " ");
    let mut out: String = t.chars().take(200).collect();
    if t.chars().count() > 200 {
        out.push('…');
    }
    out
}

/// 从响应里取 `(retcode, retmsg)`。兼容 webapp / preUpload / upload 三种包壳。
pub(crate) fn envelope_code(root: &Value) -> (i64, String) {
    let msg = |ptrs: &[&str]| -> String {
        for p in ptrs {
            let s = vstr(root.pointer(p));
            if !s.is_empty() {
                return s;
            }
        }
        String::new()
    };
    // 1) data / result 包装
    for (cp, mp) in [
        ("/data/rsp_header/retcode", "/data/rsp_header/retmsg"),
        ("/result/rsp_header/retcode", "/result/rsp_header/retmsg"),
        ("/rsp_header/retcode", "/rsp_header/retmsg"),
    ] {
        if let Some(c) = root.pointer(cp).and_then(Value::as_i64) {
            let m = msg(&[mp, "/msg", "/data/msg", "/retmsg"]);
            return (c, m);
        }
    }
    // 2) 顶层 retcode / ret
    for cp in ["/retcode", "/ret"] {
        if let Some(c) = root.pointer(cp).and_then(Value::as_i64) {
            let m = msg(&["/msg", "/data/msg", "/retmsg"]);
            return (c, m);
        }
    }
    (0, String::new())
}

/// 从响应里取 `RspMsg_body`。
pub(crate) fn envelope_body(root: &Value) -> Value {
    for p in [
        "/data/rsp_body/RspMsg_body",
        "/result/rsp_body/RspMsg_body",
        "/rsp_body/RspMsg_body",
    ] {
        if let Some(v) = root.pointer(p) {
            if !v.is_null() {
                return v.clone();
            }
        }
    }
    json!({})
}

/// 构建 `req_header`（真实抓包：`seq` 为 Unix 秒、`user_flag` 微信系为 1、`wx_openid` 填 openid）。
pub(crate) fn build_header(session: &Session, cmd: i64) -> Value {
    json!({
        "seq": now_secs(),
        "type": 1,
        "cmd": cmd,
        "appid": APPID,
        "version": 3,
        "major_version": 3,
        "minor_version": 3,
        "fix_version": 3,
        "wx_openid": session.header_wx_openid(),
        "user_flag": session.user_flag(),
        "env_id": session.cookie("env_id"),
    })
}

/// 构建 webapp 的 `req_body`（双层 JSON 字符串里的字符串层）。
pub(crate) fn build_body(session: &Session, name: &str, data: &Value) -> Value {
    json!({
        "ReqMsg_body": {
            "ext_req_head": {
                "token_info": session.token_info(),
                "language_info": {"language_type": 2052}
            },
            format!(".weiyun.{name}MsgReq_body"): data
        }
    })
}

/// 构建 webapp 请求负载：`{req_header: "<json str>", req_body: "<json str>"}`。
pub(crate) fn build_payload(session: &Session, cmd: i64, name: &str, data: &Value) -> Value {
    json!({
        "req_header": build_header(session, cmd).to_string(),
        "req_body": build_body(session, name, data).to_string(),
    })
}

/// 构建上传协议（FTN preUpload / upload）负载：`req_header` 是**对象**而非字符串。
pub(crate) fn build_upload_payload(name: &str, cmd: i64, data: &Value) -> Value {
    json!({
        "req_header": {
            "cmd": cmd,
            "appid": APPID,
            "major_version": 3,
            "minor_version": 0,
            "fix_version": 0,
            "version": 3,
            "user_flag": 0,
        },
        "req_body": {"ReqMsg_body": {format!("weiyun.{name}MsgReq_body"): data}},
    })
}

/// 从 `RspMsg_body` 中取出命名子对象（如 `weiyunPreUploadMsgRsp_body`）。
pub(crate) fn pick_named(body: &Value, keys: &[&str]) -> Value {
    if let Some(obj) = body.as_object() {
        for k in keys {
            if let Some(v) = obj.get(*k) {
                if !v.is_null() {
                    return v.clone();
                }
            }
        }
    }
    body.clone()
}

/// 协议客户端：持有 HTTP 客户端与会话。
pub(crate) struct Api {
    pub(crate) data_dir: PathBuf,
    pub(crate) http: reqwest::Client,
    pub(crate) session: Mutex<Session>,
}

impl Api {
    pub(crate) fn new(data_dir: PathBuf, http: reqwest::Client) -> Self {
        let session = crate::session::load(&data_dir);
        Self {
            data_dir,
            http,
            session: Mutex::new(session),
        }
    }

    pub(crate) fn snapshot(&self) -> Session {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn replace_session(&self, s: Session) -> Result<()> {
        crate::session::save(&self.data_dir, &s)?;
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = s;
        Ok(())
    }

    pub(crate) fn clear(&self) -> Result<()> {
        crate::session::remove(&self.data_dir);
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Session::default();
        Ok(())
    }

    /// 组装通用请求头。
    fn request_builder(&self, session: &Session, url: &str) -> reqwest::RequestBuilder {
        let mut rb = self
            .http
            .post(url)
            .header("User-Agent", WEB_UA)
            .header("Referer", "https://www.weiyun.com/disk")
            .header("Origin", "https://www.weiyun.com")
            .header("Accept", "application/json, text/plain, */*");
        let ck = session.cookie_header();
        if !ck.is_empty() {
            rb = rb.header("Cookie", ck);
        }
        rb
    }

    /// `GET /disk`：登录态探活（跟随重定向关闭；被 302 到登录页说明 Cookie 失效）。
    pub(crate) async fn refresh_ctoken(&self) -> Result<()> {
        let s = self.snapshot();
        let url = format!("{WEB_BASE}/disk");
        let resp = self
            .http
            .get(&url)
            .header("User-Agent", WEB_UA)
            .header("Cookie", s.cookie_header())
            .send()
            .await
            .map_err(|e| Error::network(format!("微云登录态刷新请求失败：{e}")))?;
        let status = resp.status();
        let final_url = resp.url().to_string();
        if status.is_redirection()
            || final_url.contains("/login")
            || final_url.contains("user.weiyun.com")
        {
            return Err(Error::auth(
                "腾讯微云登录态已失效（访问 /disk 被重定向到登录页）：请重新用内置浏览器扫码登录，或导入最新 Cookie",
            ));
        }
        if !status.is_success() {
            return Err(Error::network(format!(
                "微云登录态刷新失败：HTTP {}",
                status.as_u16()
            )));
        }
        Ok(())
    }

    /// 调用 webapp 业务接口，成功返回 `RspMsg_body`。
    pub(crate) async fn post_cmd(
        &self,
        protocol: &str,
        name: &str,
        cmd: i64,
        data: Value,
    ) -> Result<Value> {
        let session = self.snapshot();
        if !session.valid() {
            return Err(Error::auth(
                "腾讯微云未登录：请使用内置浏览器扫码登录，或导入 Cookie（需含 wyctoken）",
            ));
        }
        let url = format!(
            "{WEB_BASE}/webapp/json/{protocol}/{name}?refer={REFER}&g_tk={}&r=0.{}",
            session.gtk(),
            wp_core::util::random_hex(8)
        );
        let payload = build_payload(&session, cmd, name, &data);
        let mut retried_auth = false;
        let mut retried_busy = 0u32;
        loop {
            let resp = self
                .request_builder(&session, &url)
                .header("Content-Type", "application/json")
                .body(payload.to_string())
                .send()
                .await
                .map_err(|e| Error::network(format!("微云接口 {name} 请求失败：{e}")))?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .map_err(|e| Error::network(format!("微云接口 {name} 读取响应失败：{e}")))?;
            if status.as_u16() == 403 || status.as_u16() == 401 {
                if !retried_auth {
                    retried_auth = true;
                    self.refresh_ctoken().await?;
                    continue;
                }
                return Err(Error::auth(format!(
                    "腾讯微云拒绝访问（HTTP {}）：登录态已失效或请求被风控，请重新登录",
                    status.as_u16()
                )));
            }
            if !status.is_success() {
                return Err(Error::network(format!(
                    "微云接口 {name} 返回 HTTP {}：{}",
                    status.as_u16(),
                    snippet(&text)
                )));
            }
            let root: Value = serde_json::from_str(&text).map_err(|e| {
                Error::server(
                    status.as_u16() as i64,
                    format!(
                        "微云接口 {name} 返回非 JSON：{e}；{}",
                        snippet(&text)
                    ),
                )
            })?;
            let (code, msg) = envelope_code(&root);
            if code == 0 {
                return Ok(envelope_body(&root));
            }
            // 服务繁忙/搜索上下文失效：短重试
            if (code == 50000 || code == 10603) && retried_busy < 2 {
                retried_busy += 1;
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            return Err(map_biz_error(code, &msg));
        }
    }

    /// FTN 预上传：`POST /api/v3/ftn_pre_upload?g_tk=..&cmd=247120`。
    ///
    /// 成功返回 `weiyunPreUploadMsgRsp_body`（含 `file_exist`、`common_upload_rsp`、
    /// `upload_key`、`ex`、`channel_list`、`upload_state` 等）。
    pub(crate) async fn pre_upload(&self, data: Value) -> Result<Value> {
        let session = self.snapshot();
        let url = format!(
            "{WEB_BASE}/api/v3/ftn_pre_upload?g_tk={}&cmd={CMD_PRE_UPLOAD}",
            session.gtk()
        );
        let payload = build_upload_payload("PreUpload", CMD_PRE_UPLOAD, &data);
        let resp = self
            .request_builder(&session, &url)
            .header("Content-Type", "application/json")
            .body(payload.to_string())
            .send()
            .await
            .map_err(|e| Error::network(format!("微云预上传请求失败：{e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| Error::network(format!("微云预上传读取响应失败：{e}")))?;
        if !status.is_success() {
            return Err(Error::network(format!(
                "微云预上传返回 HTTP {}：{}",
                status.as_u16(),
                snippet(&text)
            )));
        }
        let root: Value = serde_json::from_str(&text).map_err(|e| {
            Error::server(
                status.as_u16() as i64,
                format!("微云预上传返回非 JSON：{e}；{}", snippet(&text)),
            )
        })?;
        let (code, msg) = envelope_code(&root);
        if code != 0 {
            return Err(map_biz_error(code, &msg));
        }
        let body = envelope_body(&root);
        Ok(pick_named(&body, &["weiyunPreUploadMsgRsp_body"]))
    }

    /// 上传分片：`POST https://upload.weiyun.com/ftnup_v2/weiyun?g_tk=..&cmd=247121`。
    ///
    /// multipart：`json` 字段是上传协议的 JSON，`upload` 字段是分片字节（filename="blob"）。
    /// 成功返回 `weiyun.UploadPieceMsgRsp_body`
    /// （`upload_state`: 1=继续 2=全部完成 3=本通道无剩余分片；`channel`: 下一分片）。
    pub(crate) async fn upload_piece(
        &self,
        upload_key: &str,
        ex: &str,
        channel: &Value,
        bytes: Vec<u8>,
    ) -> Result<Value> {
        let session = self.snapshot();
        let data = json!({
            "upload_key": upload_key,
            "ex": ex,
            "channel": channel,
        });
        let payload = build_upload_payload("UploadPiece", CMD_UPLOAD_PIECE, &data);
        let form = reqwest::multipart::Form::new()
            .text("json", payload.to_string())
            .part(
                "upload",
                reqwest::multipart::Part::bytes(bytes)
                    .file_name("blob")
                    .mime_str("application/octet-stream")
                    .map_err(|e| Error::other(format!("构造上传分片失败：{e}")))?,
            );
        let url = format!(
            "{UPLOAD_BASE}/ftnup_v2/weiyun?g_tk={}&cmd={CMD_UPLOAD_PIECE}",
            session.gtk()
        );
        let resp = self
            .request_builder(&session, &url)
            .header("Referer", "https://www.weiyun.com/disk")
            .multipart(form)
            .send()
            .await
            .map_err(|e| Error::network(format!("微云上传分片请求失败：{e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| Error::network(format!("微云上传分片读取响应失败：{e}")))?;
        if !status.is_success() {
            return Err(Error::network(format!(
                "微云上传分片返回 HTTP {}：{}",
                status.as_u16(),
                snippet(&text)
            )));
        }
        let root: Value = serde_json::from_str(&text).map_err(|e| {
            Error::server(
                status.as_u16() as i64,
                format!("微云上传分片返回非 JSON：{e}；{}", snippet(&text)),
            )
        })?;
        let (code, msg) = envelope_code(&root);
        if code != 0 {
            return Err(map_biz_error(code, &msg));
        }
        let body = envelope_body(&root);
        Ok(pick_named(
            &body,
            &["weiyun.UploadPieceMsgRsp_body", "weiyunUploadPieceMsgRsp_body"],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::parse_login_input;

    fn wx_session() -> Session {
        parse_login_input("uin=10001; wy_uf=2; weiyun_wx_openid=o_fake; weiyun_wx_access_token=1_fake; wyctoken=1234567890").unwrap()
    }

    #[test]
    fn envelope_code_webapp_success() {
        let v = json!({"data": {"rsp_header": {"retcode": 0, "retmsg": "(0)成功"}, "rsp_body": {"RspMsg_body": {"x": 1}}}});
        assert_eq!(envelope_code(&v), (0, "(0)成功".to_string()));
        assert_eq!(envelope_body(&v), json!({"x": 1}));
    }

    #[test]
    fn envelope_code_webapp_error() {
        let v = json!({"data": {"rsp_header": {"retcode": 190045, "retmsg": "(190045)网络失败"}}});
        let (c, m) = envelope_code(&v);
        assert_eq!(c, 190045);
        assert!(m.contains("网络失败"));
        assert!(envelope_body(&v).as_object().unwrap().is_empty());
    }

    #[test]
    fn envelope_code_preupload_wrapper() {
        let v = json!({"retcode": 0, "msg": "成功", "result": {"rsp_header": {"retcode": 0}, "rsp_body": {"RspMsg_body": {"weiyunPreUploadMsgRsp_body": {"file_exist": true}}}}});
        assert_eq!(envelope_code(&v).0, 0);
        assert_eq!(
            envelope_body(&v)["weiyunPreUploadMsgRsp_body"]["file_exist"],
            true
        );
    }

    #[test]
    fn envelope_code_upload_top_level() {
        let v = json!({"rsp_header": {"retcode": 0}, "rsp_body": {"RspMsg_body": {"weiyun.UploadPieceMsgRsp_body": {"upload_state": 2}}}});
        assert_eq!(envelope_code(&v).0, 0);
        assert_eq!(
            envelope_body(&v)["weiyun.UploadPieceMsgRsp_body"]["upload_state"],
            2
        );
    }

    #[test]
    fn envelope_code_top_ret_error() {
        let v = json!({"ret": -20503, "msg": "服务器失败"});
        let (c, m) = envelope_code(&v);
        assert_eq!(c, -20503);
        assert_eq!(m, "服务器失败");
    }

    #[test]
    fn auth_codes_are_auth_errors() {
        for code in [-3000, 1024, 10000, 190050, 20410, 1137] {
            assert!(is_auth_code(code), "{code} 应视为登录失效");
            assert!(map_biz_error(code, "x").is_auth());
            assert!(!map_biz_error(code, "x").retryable());
        }
        assert!(!map_biz_error(190045, "网络失败").is_auth());
        assert!(!is_auth_code(190045));
    }

    #[test]
    fn busy_code_is_server_error() {
        let e = map_biz_error(50000, "服务繁忙");
        assert!(!e.is_auth());
        assert!(matches!(e, Error::Server { code: 50000, .. }));
        assert!(format!("{e}").contains("服务繁忙"));
        assert!(format!("{e}").contains("稍后重试"));
    }

    #[test]
    fn ms_to_secs_handles_millis_and_seconds() {
        assert_eq!(ms_to_secs(Some(&json!(1798650185070i64))), Some(1798650185));
        assert_eq!(ms_to_secs(Some(&json!(1798650185i64))), Some(1798650185));
        assert_eq!(ms_to_secs(Some(&json!(0))), None);
        assert_eq!(ms_to_secs(Some(&json!("1798650185070"))), Some(1798650185));
        assert_eq!(ms_to_secs(None), None);
        assert_eq!(ms_to_secs(Some(&json!("bad"))), None);
    }

    #[test]
    fn build_header_matches_capture_shape() {
        let s = wx_session();
        let h = build_header(&s, CMD_USER_INFO);
        assert_eq!(h["cmd"], 2201);
        assert_eq!(h["type"], 1);
        assert_eq!(h["appid"], 30013);
        assert_eq!(h["version"], 3);
        assert_eq!(h["major_version"], 3);
        assert_eq!(h["minor_version"], 3);
        assert_eq!(h["fix_version"], 3);
        assert_eq!(h["wx_openid"], "o_fake");
        assert_eq!(h["user_flag"], 1);
        assert_eq!(h["env_id"], "");
        // seq 是 Unix 秒级时间戳（10 位）
        let seq = h["seq"].as_i64().unwrap();
        assert!(seq > 1_600_000_000 && seq < 4_000_000_000, "seq={seq}");
    }

    #[test]
    fn build_body_has_dotted_command_key() {
        let s = wx_session();
        let b = build_body(&s, "DiskDirList", &json!({"dir_key": "D"}));
        let req = &b["ReqMsg_body"];
        assert_eq!(req["ext_req_head"]["token_info"]["token_type"], 3);
        assert_eq!(req["ext_req_head"]["token_info"]["login_key_type"], 1540);
        assert_eq!(req["ext_req_head"]["language_info"]["language_type"], 2052);
        assert_eq!(req[".weiyun.DiskDirListMsgReq_body"]["dir_key"], "D");
    }

    #[test]
    fn build_payload_double_encodes_strings() {
        let s = wx_session();
        let p = build_payload(&s, CMD_USER_INFO, "DiskUserInfoGet", &json!({"a": 1}));
        // req_header / req_body 是字符串，字符串内部才是 JSON 对象
        assert!(p["req_header"].is_string());
        assert!(p["req_body"].is_string());
        let hdr: Value = serde_json::from_str(p["req_header"].as_str().unwrap()).unwrap();
        let body: Value = serde_json::from_str(p["req_body"].as_str().unwrap()).unwrap();
        assert_eq!(hdr["cmd"], 2201);
        assert_eq!(
            body["ReqMsg_body"][".weiyun.DiskUserInfoGetMsgReq_body"]["a"],
            1
        );
    }

    #[test]
    fn build_upload_payload_matches_sdk() {
        let p = build_upload_payload("PreUpload", CMD_PRE_UPLOAD, &json!({"x": 1}));
        assert_eq!(p["req_header"]["cmd"], 247120);
        assert_eq!(p["req_header"]["appid"], 30013);
        assert_eq!(p["req_header"]["major_version"], 3);
        assert_eq!(p["req_header"]["minor_version"], 0);
        assert_eq!(p["req_header"]["user_flag"], 0);
        assert_eq!(
            p["req_body"]["ReqMsg_body"]["weiyun.PreUploadMsgReq_body"]["x"],
            1
        );
        let piece = build_upload_payload("UploadPiece", CMD_UPLOAD_PIECE, &json!({}));
        assert!(piece["req_body"]["ReqMsg_body"]
            .get("weiyun.UploadPieceMsgReq_body")
            .is_some());
    }

    #[test]
    fn pick_named_falls_back_to_body() {
        let b = json!({"weiyunPreUploadMsgRsp_body": {"a": 1}, "other": 2});
        assert_eq!(pick_named(&b, &["weiyunPreUploadMsgRsp_body"]), json!({"a": 1}));
        assert_eq!(pick_named(&b, &["missing"]), b);
        let bare = json!({"upload_state": 2});
        assert_eq!(pick_named(&bare, &["weiyun.X"]), bare);
    }

    #[test]
    fn snippet_truncates() {
        let long = "x".repeat(300);
        let s = snippet(&long);
        assert_eq!(s.chars().count(), 201);
        assert!(s.ends_with('…'));
        assert_eq!(snippet("a\nb"), "a b");
    }

    #[test]
    fn vstr_vint_tolerate_shapes() {
        assert_eq!(vstr(Some(&json!("a"))), "a");
        assert_eq!(vstr(Some(&json!(12))), "12");
        assert_eq!(vstr(None), "");
        assert_eq!(vint(Some(&json!(12))), 12);
        assert_eq!(vint(Some(&json!("12"))), 12);
        assert_eq!(vint(Some(&json!("x"))), 0);
    }
}
