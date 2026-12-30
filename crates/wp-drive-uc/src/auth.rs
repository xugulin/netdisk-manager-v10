//! 认证：Cookie 手动/浏览器登录、`member` 账号信息、退出（只清本地）。
//!
//! UC 网盘网页端（drive.uc.cn）没有公开的扫码/短信登录 API：网页登录由
//! CAS（`api.open.uc.cn`：UC 账号密码 / 手机号 / 微信扫码）完成，成功后由
//! 浏览器写入 `__puus` 等 Cookie。因此本项目采用「内置浏览器登录采集
//! Cookie + 手工粘贴 Cookie」两种方式；`begin_qr` / `poll_qr` 明确返回
//! `Unsupported`。
//!
//! 登录态判断以服务端为准（`member` 接口）：UC 在登录态失效时会返回 HTML
//! 登录页或 `{"status":401,"code":31001,"message":"require login [guest]"}`，
//! 这两种情况都在 [`crate::session`] 里映射成 `Error::Auth`，提示重新登录。

use crate::session::{Session, DEFAULT_TTL_SECS};
use crate::{
    as_i64, as_str, now_ts, ACCOUNT_INFO_URL, UcDrive,
};
use serde_json::Value;
use std::collections::BTreeMap;
use wp_core::model::{AccountInfo, Quota};
use wp_core::{Error, Result};
use wp_net::CookieJar;

/// 解析手动粘贴的 Cookie 文本（换行/分号分隔，去掉两端引号）。
pub(crate) fn parse_cookie_text(text: &str) -> CookieJar {
    let mut jar = CookieJar::new();
    for part in text.replace('\n', ";").split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() {
            continue;
        }
        let v = v.trim().trim_matches('"').trim_matches('\'');
        jar.set(k.to_string(), v.to_string());
    }
    jar
}

fn first_non_empty(candidates: &[Option<&Value>]) -> Option<String> {
    candidates
        .iter()
        .flatten()
        .filter_map(|v| as_str(Some(v)))
        .find(|s| !s.trim().is_empty())
}

/// 把 `GET member`（或 `account/info`）的响应解析成统一账号模型。
///
/// 字段候选按 UC 实际返回优先，并兼容UC同系字段：
/// `total_capacity / use_capacity / member_type / exp_at / nickname / user_id`。
pub(crate) fn parse_account_info(v: &Value) -> AccountInfo {
    let data = v
        .get("data")
        .filter(|d| d.is_object())
        .or_else(|| v.get("data").and_then(|d| d.get("data")).filter(|d| d.is_object()))
        .unwrap_or(v);
    let member_info = data.get("member_info");
    let user_info = data.get("user_info");

    let total = crate::as_u64(
        data.get("total_capacity")
            .or_else(|| data.get("capacity"))
            .or_else(|| data.get("total_capacity_byte")),
    )
    .unwrap_or(0);
    let used = crate::as_u64(
        data.get("use_capacity")
            .or_else(|| data.get("used_capacity"))
            .or_else(|| data.get("used_size")),
    )
    .unwrap_or(0);
    let quota = if total > 0 || used > 0 {
        Some(Quota {
            total,
            used,
            free: total.saturating_sub(used),
        })
    } else {
        None
    };

    let member_type = as_str(data.get("member_type")).unwrap_or_default();
    let mut vip = match member_type.as_str() {
        "SUPER_VIP" | "SVIP" | "super_vip" => "超级会员".to_string(),
        "VIP" | "vip" => "会员".to_string(),
        // UC 普通用户：member_type=NORMAL；不显示会员字样
        "NORMAL" | "normal" | "NONE" => String::new(),
        "" => String::new(),
        other => other.to_string(),
    };
    if let Some(exp) = as_i64(data.get("exp_at").or_else(|| data.get("vip_exp_at"))) {
        if exp > 0 {
            let exp = if exp > 100_000_000_000 {
                exp / 1000
            } else {
                exp
            };
            if let Some(dt) = chrono::DateTime::from_timestamp(exp, 0) {
                let date = dt.with_timezone(&chrono::Local).format("%Y-%m-%d");
                if vip.is_empty() {
                    vip = format!("到期 {date}");
                } else {
                    vip = format!("{vip}（到期 {date}）");
                }
            }
        }
    }

    let display_name = first_non_empty(&[
        data.get("nickname"),
        data.get("nick_name"),
        data.get("user_name"),
        data.get("name"),
        data.get("display_name"),
        member_info.and_then(|m| m.get("nickname")),
        member_info.and_then(|m| m.get("name")),
    ])
    .unwrap_or_else(|| "UC网盘用户".to_string());

    let user_id = first_non_empty(&[
        data.get("user_id"),
        data.get("uid"),
        data.get("member_id"),
        data.get("user_open_id"),
        user_info.and_then(|u| u.get("user_id")),
    ])
    .unwrap_or_default();

    // 登录账号（手机号/邮箱）：member 未必返回，account/info 里补。
    let user_name = first_non_empty(&[
        data.get("mobile"),
        data.get("phone"),
        data.get("phone_number"),
        data.get("email"),
        data.get("account"),
        data.get("user_name"),
    ])
    .unwrap_or_default();

    let mut extra = serde_json::Map::new();
    for key in [
        "member_type",
        "exp_at",
        "subscribe_status",
        "total_capacity",
        "use_capacity",
        "secret_total_capacity",
        "deep_recycle_stat",
        "extend_capacity_composition",
    ] {
        if let Some(value) = data.get(key) {
            if !value.is_null() {
                extra.insert(key.to_string(), value.clone());
            }
        }
    }

    AccountInfo {
        display_name,
        user_name,
        user_id,
        vip,
        quota,
        extra,
    }
}

/// 合并两个账号信息（`member` 为主，`account/info` 补昵称/手机号/UID）。
pub(crate) fn merge_account_info(base: &mut AccountInfo, extra: &AccountInfo) {
    if base.display_name.is_empty() || base.display_name == "UC网盘用户" {
        if !extra.display_name.is_empty() && extra.display_name != "UC网盘用户" {
            base.display_name = extra.display_name.clone();
        }
    }
    if base.user_name.is_empty() && !extra.user_name.is_empty() {
        base.user_name = extra.user_name.clone();
    }
    if base.user_id.is_empty() && !extra.user_id.is_empty() {
        base.user_id = extra.user_id.clone();
    }
    if base.vip.is_empty() && !extra.vip.is_empty() {
        base.vip = extra.vip.clone();
    }
    if base.quota.is_none() && extra.quota.is_some() {
        base.quota = extra.quota;
    }
    for (k, v) in &extra.extra {
        base.extra.entry(k.clone()).or_insert_with(|| v.clone());
    }
}

impl UcDrive {
    // ───────────────────── 手动 Cookie ─────────────────────

    pub(crate) async fn login_with_cookie(&self, text: &str) -> Result<AccountInfo> {
        let input = parse_cookie_text(text);
        let now = now_ts();
        let mut probe = Session {
            jar: input.clone(),
            source: "manual".into(),
            saved_at: now,
            expires_at: now + DEFAULT_TTL_SECS,
            file_mtime: None,
        };
        if let Err(reason) = probe.validate() {
            return Err(Error::auth(format!("Cookie 校验失败：{reason}")));
        }

        // 与旧 Cookie 合并，允许用户只粘贴变化的部分（如只补 __puus）。
        let old = self.api.snapshot();
        let mut merged = old.jar;
        merged.merge(&input);
        probe.jar = merged;
        if let Err(reason) = probe.validate() {
            return Err(Error::auth(format!("Cookie 校验失败：{reason}")));
        }

        let temp_api = self.api.clone_with_session(probe.clone());
        let member = match temp_api.member(false).await {
            Ok(v) => v,
            Err(e) if e.is_auth() => {
                return Err(Error::auth(format!(
                    "Cookie 字段齐全，但服务端校验未通过：{}",
                    wp_core::error::err_line(&e)
                )));
            }
            Err(e) => return Err(e),
        };
        // 验证请求本身可能触发 Set-Cookie（__puus 滚动）；若仍缺失再补一次 member。
        if !temp_api.has_puus() {
            let _ = temp_api.refresh_puus(false).await;
        }
        let final_jar = temp_api.snapshot().jar;
        self.api
            .replace_credentials(final_jar, "manual", now + DEFAULT_TTL_SECS)?;
        self.invalidate_cache();
        wp_core::log_info!(
            "UC",
            "手动 Cookie 登录成功（{} 个字段，__puus={}）",
            self.api.snapshot().cookie_count(),
            if self.api.has_puus() { "有" } else { "无" }
        );
        let mut info = parse_account_info(&member);
        if let Some(extra) = self.fetch_account_info_optional().await {
            merge_account_info(&mut info, &extra);
        }
        Ok(info)
    }

    // ───────────────────── 账号 / 退出 ─────────────────────

    /// 尽力读取 `drive.uc.cn/account/info` 补充昵称 / 手机号 / UID。
    async fn fetch_account_info_optional(&self) -> Option<AccountInfo> {
        let resp = self.api.account_info().await.ok()?;
        let data = resp.get("data")?.as_object()?;
        if data.is_empty() {
            return None;
        }
        Some(parse_account_info(&resp))
    }

    pub(crate) async fn fetch_account(&self) -> Result<AccountInfo> {
        self.api.ensure_valid()?;
        let value = self.api.member(false).await?;
        let mut info = parse_account_info(&value);
        if let Some(extra) = self.fetch_account_info_optional().await {
            merge_account_info(&mut info, &extra);
        }
        // 仅用于避免 `ACCOUNT_INFO_URL` 未使用告警；文档里也保留该端点说明。
        let _ = ACCOUNT_INFO_URL;
        Ok(info)
    }

    pub(crate) async fn logout_account(&self) -> Result<()> {
        self.api.logout()?;
        self.invalidate_cache();
        wp_core::log_info!("UC", "已退出登录并删除本地凭证");
        Ok(())
    }
}

/// 便于测试/文档：浏览器登录后应采集的关键 Cookie（非必需项）。
pub(crate) fn important_cookie_keys() -> BTreeMap<&'static str, &'static str> {
    let mut m = BTreeMap::new();
    m.insert("__puus", "登录会话（必需，下载/直链也要）");
    m.insert("__pus", "旧版会话（辅助）");
    m.insert("__kps", "设备/用户标识（建议带上）");
    m.insert("__kp", "设备标识（建议带上）");
    m.insert("__uid", "用户 ID（建议带上）");
    m.insert("ctoken", "网页 CSRF token（pc-api 非必需，可选）");
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_cookie_text_handles_newlines_and_quotes() {
        let jar = parse_cookie_text("__puus=abc; __uid=\"u1\"\n__kps=kps; foo=bar");
        assert_eq!(jar.get("__puus").as_deref(), Some("abc"));
        assert_eq!(jar.get("__uid").as_deref(), Some("u1"));
        assert_eq!(jar.get("__kps").as_deref(), Some("kps"));
        assert_eq!(jar.get("foo").as_deref(), Some("bar"));
    }

    #[test]
    fn parse_cookie_text_ignores_garbage() {
        let jar = parse_cookie_text("hello world; ; =novalue; __puus=x");
        assert_eq!(jar.get("__puus").as_deref(), Some("x"));
        assert_eq!(jar.len(), 1);
    }

    #[test]
    fn parse_member_quark_family_fields() {
        let v = json!({
            "status": 200, "code": 0,
            "data": {
                "nickname": "测试用户",
                "user_id": "10001",
                "member_type": "SUPER_VIP",
                "exp_at": 1798761600000i64,
                "total_capacity": 6_000_000_000_000u64,
                "use_capacity": 1_500_000_000_000u64
            }
        });
        let info = parse_account_info(&v);
        assert_eq!(info.display_name, "测试用户");
        assert_eq!(info.user_id, "10001");
        assert!(info.vip.starts_with("超级会员"));
        let q = info.quota.unwrap();
        assert_eq!(q.total, 6_000_000_000_000);
        assert_eq!(q.used, 1_500_000_000_000);
        assert_eq!(q.free, 4_500_000_000_000);
    }

    #[test]
    fn parse_account_info_handles_empty_account_info() {
        let info = parse_account_info(&json!({"success": true, "data": {}}));
        assert_eq!(info.display_name, "UC网盘用户");
        assert!(info.quota.is_none());
        assert!(info.user_id.is_empty());
    }

    #[test]
    fn parse_account_info_account_info_shape() {
        let info = parse_account_info(&json!({
            "success": true,
            "data": {
                "nickname": "u",
                "mobile": "13800001234",
                "uid": "42",
                "capacity": 1000,
                "used_size": 400
            }
        }));
        assert_eq!(info.display_name, "u");
        assert_eq!(info.user_name, "13800001234");
        assert_eq!(info.user_id, "42");
        assert_eq!(info.quota.unwrap().total, 1000);
    }

    #[test]
    fn parse_member_normal_user_has_no_vip_text() {
        // 真机 member 实测：member_type=NORMAL，total_capacity=10GiB，use_capacity=...
        let info = parse_account_info(&json!({
            "status": 200, "code": 0,
            "data": {
                "member_type": "NORMAL",
                "total_capacity": 10737418240u64,
                "use_capacity": 3852901u64,
                "member_info": {"video_save_to_remains": 2}
            }
        }));
        assert!(info.vip.is_empty(), "普通用户不应显示会员字样：{:?}", info.vip);
        let q = info.quota.unwrap();
        assert_eq!(q.total, 10737418240);
        assert_eq!(q.used, 3852901);
        assert_eq!(q.free, 10737418240 - 3852901);
    }

    #[test]
    fn merge_account_info_fills_missing_only() {
        let mut base = AccountInfo {
            display_name: "UC网盘用户".into(),
            ..Default::default()
        };
        let extra = AccountInfo {
            display_name: "昵称".into(),
            user_name: "13800001234".into(),
            user_id: "9".into(),
            quota: Some(Quota {
                total: 10,
                used: 2,
                free: 8,
            }),
            ..Default::default()
        };
        merge_account_info(&mut base, &extra);
        assert_eq!(base.display_name, "昵称");
        assert_eq!(base.user_name, "13800001234");
        assert_eq!(base.user_id, "9");
        assert_eq!(base.quota.unwrap().total, 10);
    }

    #[test]
    fn important_cookie_keys_lists_puus() {
        let m = important_cookie_keys();
        assert!(m.contains_key("__puus"));
        assert!(m.contains_key("__kps"));
        assert!(m.contains_key("__uid"));
    }
}
