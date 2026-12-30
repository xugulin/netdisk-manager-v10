//! Mega 登录态（会话）模型与导入解析。
//!
//! Mega 网页端没有传统鉴权 Cookie：登录成功后把 **会话 id `sid`** 与 **主密钥 `k`**
//! （4 个 u32 大端 word，即账户主密钥）存在 `localStorage`：`sid`、`k`、`handle`、`privk`。
//! 业务请求用 `?sid=<sid>`，文件树解密用主密钥；因此适配器的登录凭证就是
//! `{sid, k}`（`handle` 可选）。内置浏览器登录成功后由 GUI 从 `localStorage` 采集并导入。
//!
//! 支持三种导入文本（`login_cookie` / `login_token` 共用）：
//! 1. JSON：`{"sid":"...","k":[622716376,...],"handle":"..."}`（浏览器回传/手工粘贴）；
//! 2. `key=value` 行：`sid=...; k=[...]; handle=...`（Cookie 页粘贴）；
//! 3. 本地会话文件（`@路径` 由 CLI 展开）。
//!
//! 真实 `sid`/主密钥只在运行期与账号数据目录出现，**不写入文档/仓库/报告**。

use crate::crypto::{a32_to_bytes, b64u_decode};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 运行期登录态。
#[derive(Debug, Clone, Default)]
pub struct MegaSession {
    /// 会话 id（base64url，约 58 字符）；业务请求 `?sid=` 参数。
    pub sid: String,
    /// 账户主密钥（16 或 32 字节）。
    pub master_key: Vec<u8>,
    /// 用户 handle（11 字符，如 `FakeHandle1`）——从会话明文/`ug` 获得。
    pub user_handle: String,
    /// 登录邮箱（`ug` 返回；仅展示）。
    pub email: String,
    /// 昵称 / 姓名（`ug` 返回；仅展示）。
    pub name: String,
    /// 最近保存时间（本地时间字符串）。
    pub saved_at: String,
}

impl MegaSession {
    pub fn is_valid(&self) -> bool {
        !self.sid.trim().is_empty()
            && (self.master_key.len() == 16 || self.master_key.len() == 32)
    }

    pub fn key_words(&self) -> Vec<u32> {
        crate::crypto::a32_from_bytes(&self.master_key)
    }
}

/// 落盘格式（`k` 用 u32 数组，便于与浏览器 localStorage 对照与脱敏）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SessionFile {
    #[serde(default)]
    v: u32,
    #[serde(default)]
    sid: String,
    #[serde(default)]
    k: Vec<u32>,
    #[serde(default)]
    handle: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    saved_at: String,
}

pub fn session_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mega_session.json")
}

/// 保存会话到 `data_dir/mega_session.json`（权限 600，失败则退回普通写）。
pub fn save(data_dir: &Path, s: &MegaSession) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let f = SessionFile {
        v: 1,
        sid: s.sid.clone(),
        k: crate::crypto::a32_from_bytes(&s.master_key),
        handle: s.user_handle.clone(),
        email: s.email.clone(),
        name: s.name.clone(),
        saved_at: s.saved_at.clone(),
    };
    let text = serde_json::to_string_pretty(&f).unwrap_or_default();
    let path = session_path(data_dir);
    std::fs::write(&path, text.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 从 `data_dir` 读取会话；不存在/损坏返回 `None`。
pub fn load(data_dir: &Path) -> Option<MegaSession> {
    let text = std::fs::read_to_string(session_path(data_dir)).ok()?;
    let f: SessionFile = serde_json::from_str(&text).ok()?;
    let master = a32_to_bytes(&f.k);
    let s = MegaSession {
        sid: f.sid,
        master_key: master,
        user_handle: f.handle,
        email: f.email,
        name: f.name,
        saved_at: f.saved_at,
    };
    if s.is_valid() {
        Some(s)
    } else {
        None
    }
}

/// 删除本地会话文件（`logout` 只清本地，不吊销服务端 sid，与网页端「退出」不同）。
pub fn remove(data_dir: &Path) {
    let _ = std::fs::remove_file(session_path(data_dir));
}

/// 解析主密钥字段：接受 u32 数组、JSON 数组字符串、base64url（22/43 字符）、hex（32/64 字符）。
pub fn parse_master_key(v: &serde_json::Value) -> Result<Vec<u8>, String> {
    match v {
        serde_json::Value::Array(arr) => {
            let mut words = Vec::with_capacity(arr.len());
            for x in arr {
                let n = x
                    .as_u64()
                    .or_else(|| x.as_i64().map(|i| i as u64))
                    .ok_or_else(|| "k 数组元素必须是整数".to_string())?;
                words.push(n as u32);
            }
            if words.len() != 4 && words.len() != 8 {
                return Err(format!("k 数组长度应为 4 或 8，实际 {}", words.len()));
            }
            Ok(a32_to_bytes(&words))
        }
        serde_json::Value::String(s) => parse_master_key_str(s),
        _ => Err("缺少主密钥 k".into()),
    }
}

fn parse_master_key_str(s: &str) -> Result<Vec<u8>, String> {
    let t = s.trim().trim_matches('"');
    if t.is_empty() {
        return Err("主密钥 k 为空".into());
    }
    if t.starts_with('[') {
        let arr: Vec<u32> = serde_json::from_str(t).map_err(|e| format!("k 解析失败：{e}"))?;
        return parse_master_key(&serde_json::Value::Array(
            arr.into_iter().map(|x| serde_json::Value::from(x as u64)).collect(),
        ));
    }
    // hex：32 或 64 个 hex 字符
    if (t.len() == 32 || t.len() == 64) && t.chars().all(|c| c.is_ascii_hexdigit()) {
        let mut out = Vec::with_capacity(t.len() / 2);
        for i in (0..t.len()).step_by(2) {
            out.push(
                u8::from_str_radix(&t[i..i + 2], 16).map_err(|_| "k hex 解析失败".to_string())?,
            );
        }
        return Ok(out);
    }
    // base64url：16/32 字节
    let raw = b64u_decode(t).map_err(|e| format!("k 既不是 hex 也不是 base64url：{e}"))?;
    if raw.len() != 16 && raw.len() != 32 {
        return Err(format!("主密钥长度应为 16/32 字节，实际 {}", raw.len()));
    }
    Ok(raw)
}

/// 解析 `sid`、`handle`、`email`、`name` 等字符串字段（容忍不同命名）。
fn pick_str(v: &serde_json::Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    String::new()
}

fn session_from_value(v: &serde_json::Value) -> Result<MegaSession, String> {
    if !v.is_object() {
        return Err("登录回传不是 JSON 对象".into());
    }
    let sid = pick_str(v, &["sid", "session_id", "sessionId"]);
    if sid.len() < 20 {
        return Err("缺少有效 sid（登录态未就绪或文本不完整）".into());
    }
    let k_val = v
        .get("k")
        .or_else(|| v.get("master_key"))
        .or_else(|| v.get("masterKey"))
        .or_else(|| v.get("key"))
        .ok_or_else(|| "缺少主密钥 k：仅 sid 无法解密 Mega 文件树".to_string())?;
    let master_key = parse_master_key(k_val)?;
    let user_handle = pick_str(v, &["handle", "user_handle", "u", "userHandle"]);
    let email = pick_str(v, &["email", "user", "account"]);
    let name = pick_str(v, &["name", "display_name", "displayName"]);
    Ok(MegaSession {
        sid,
        master_key,
        user_handle,
        email,
        name,
        saved_at: String::new(),
    })
}

/// 解析登录文本（JSON / key=value / 裸 `localStorage` JSON）。返回未填充 `saved_at` 的会话。
pub fn parse_login_input(text: &str) -> Result<MegaSession, String> {
    let t = text.trim().trim_start_matches('\u{feff}');
    if t.is_empty() {
        return Err("登录文本为空：请使用内置浏览器登录，或粘贴包含 sid 与 k 的会话 JSON".into());
    }
    // 1) JSON
    if t.starts_with('{') {
        let v: serde_json::Value =
            serde_json::from_str(t).map_err(|e| format!("登录 JSON 解析失败：{e}"))?;
        return session_from_value(&v);
    }
    // 2) key=value（分号/换行/& 分隔）
    let mut obj = serde_json::Map::new();
    let normalized = t.replace('\n', ";").replace('&', ";");
    for part in normalized.split(';') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let Some((k, v)) = p.split_once('=') else {
            continue;
        };
        let k = k.trim().trim_start_matches("Cookie:").trim().to_ascii_lowercase();
        let v = v.trim().trim_matches('"');
        if k.is_empty() || v.is_empty() {
            continue;
        }
        match k.as_str() {
            "k" => {
                let mk = parse_master_key_str(v)?;
                obj.insert(
                    "k".into(),
                    serde_json::json!(crate::crypto::a32_from_bytes(&mk)),
                );
            }
            "sid" | "handle" | "email" | "name" | "u" => {
                obj.insert(k, serde_json::Value::String(v.to_string()));
            }
            _ => {}
        }
    }
    if obj.is_empty() {
        return Err(
            "无法识别的登录文本：需要包含 sid 与 k（可粘贴内置浏览器回传 JSON，或 `sid=...; k=[...]`）"
                .into(),
        );
    }
    session_from_value(&serde_json::Value::Object(obj))
}

/// 账号展示用脱敏：邮箱/手机号只留首尾。
pub fn mask_account(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return String::new();
    }
    if let Some((user, host)) = t.split_once('@') {
        let keep = user.chars().count().min(2);
        let prefix: String = user.chars().take(keep).collect();
        return format!("{prefix}***@{host}");
    }
    let chars: Vec<char> = t.chars().collect();
    if chars.len() <= 4 {
        return "*".repeat(chars.len());
    }
    format!(
        "{}***{}",
        chars[..2].iter().collect::<String>(),
        chars[chars.len() - 2..].iter().collect::<String>()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_json() -> String {
        json!({
            "sid": "fake-sid-0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJ",
            "k": [622716376u32, 130820692, 508101949, 2023121732],
            "handle": "FakeHandle1",
            "email": "demo@example.com",
            "name": "演示用户"
        })
        .to_string()
    }

    #[test]
    fn parse_json_session() {
        let s = parse_login_input(&sample_json()).unwrap();
        assert_eq!(s.master_key.len(), 16);
        assert_eq!(s.user_handle, "FakeHandle1");
        assert_eq!(s.email, "demo@example.com");
        assert_eq!(s.name, "演示用户");
        assert!(s.is_valid());
        // master key 的字节序：大端 word
        assert_eq!(&s.master_key[..4], &622716376u32.to_be_bytes());
    }

    #[test]
    fn parse_kv_session_variants() {
        let s = parse_login_input(
            "sid=fake-sid-0123456789abcdefghijklmnop; k=[1, 2, 3, 4]; handle=FakeHandle1",
        )
        .unwrap();
        assert_eq!(s.master_key, vec![0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4]);
        assert_eq!(s.user_handle, "FakeHandle1");
        // 多行 / Cookie: 前缀 / 带引号
        let s2 = parse_login_input(
            "Cookie: sid=\"fake-sid-0123456789abcdefghijklmnop\";\nk=AQIDBAUGBwgJCgsMDQ4PEA",
        )
        .unwrap();
        assert_eq!(s2.master_key.len(), 16);
        assert_eq!(s2.master_key, (1..=16).collect::<Vec<u8>>());
    }

    #[test]
    fn parse_hex_and_array_string_master_key() {
        let s = parse_login_input(
            "sid=fake-sid-0123456789abcdefghijklmnop; k=00112233445566778899aabbccddeeff",
        )
        .unwrap();
        assert_eq!(s.master_key, (0..16u8).map(|i| i * 17).collect::<Vec<u8>>());
        let s = parse_login_input(
            "sid=fake-sid-0123456789abcdefghijklmnop; k=\"[1,2,3,4]\"",
        )
        .unwrap();
        assert_eq!(s.master_key.len(), 16);
    }

    #[test]
    fn parse_rejects_incomplete_inputs() {
        assert!(parse_login_input("").is_err());
        assert!(parse_login_input("hello world").is_err());
        assert!(parse_login_input("sid=only-session-but-no-key-0123456789").is_err());
        assert!(parse_login_input(r#"{"sid":"short","k":[1,2,3,4]}"#).is_err());
        assert!(parse_login_input(
            r#"{"sid":"fake-sid-0123456789abcdefghijklmnop","k":[1,2,3]}"#
        )
        .is_err());
        assert!(parse_login_input(
            r#"{"sid":"fake-sid-0123456789abcdefghijklmnop","k":"zzzz"}"#
        )
        .is_err());
    }

    #[test]
    fn save_load_remove_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "mega_session_test_{}",
            wp_core::util::random_hex(6)
        ));
        let mut s = parse_login_input(&sample_json()).unwrap();
        s.saved_at = "2026-01-01 00:00:00".into();
        save(&dir, &s).unwrap();
        let loaded = load(&dir).unwrap();
        assert_eq!(loaded.sid, s.sid);
        assert_eq!(loaded.master_key, s.master_key);
        assert_eq!(loaded.user_handle, s.user_handle);
        assert_eq!(loaded.email, s.email);
        remove(&dir);
        assert!(load(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_ignores_corrupt_file() {
        let dir = std::env::temp_dir().join(format!(
            "mega_session_corrupt_{}",
            wp_core::util::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(session_path(&dir), b"{not json").unwrap();
        assert!(load(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mask_account_helpers() {
        assert_eq!(mask_account("demo@example.com"), "de***@example.com");
        assert_eq!(mask_account("13800001234"), "13***34");
        assert_eq!(mask_account(""), "");
        assert_eq!(mask_account("ab"), "**");
    }
}
