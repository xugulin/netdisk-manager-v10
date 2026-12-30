//! 谷歌云盘分享（Drive 没有“分享链接记录”服务端接口，统一用「知道链接的任何人」权限实现）。
//!
//! * 创建：`POST /files/{id}/permissions {role:reader, type:anyone, allowFileDiscovery:false}`
//!   → 链接 `https://drive.google.com/file/d/{id}/view`（目录用 `/drive/folders/{id}`）。
//! * 取消：`DELETE /files/{id}/permissions/{permissionId}`（撤销 type=anyone 的授权）。
//! * 列表：Drive 无“我的全部分享链接”接口；本适配器把**通过本程序创建**的分享记录在
//!   `data_dir/shares.json`（本地台账），列出时逐条用 permissions 接口校验是否仍然公开，
//!   已撤销/文件已删除的自动剔除——不是服务端全量清单（网页端同样没有这个清单）。
//! * 解析：从链接提取 fileId → `GET /files/{id}`（公开链接或当前账号有权限均可）。
//! * 转存：`POST /files/{id}/copy`（目录递归复制；同账号也允许复制，生成新文件）。
//!
//! 限制：Google Drive 的「知道链接的任何人」权限**不支持提取码/密码**，也不能设置
//! 过期时间（`ShareOptions.password` 非空会明确报错；`expire_days` 被忽略，可随时取消分享）。

use crate::api::{vstr, Api};
use crate::files::{self, entry_from_item};
use crate::GdriveDrive;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::util::norm_path;
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

/// 本地分享台账（仅记录通过本程序创建的公开链接）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ShareLedger {
    #[serde(default)]
    pub items: Vec<ShareInfo>,
}

/// 台账文件路径。
pub(crate) fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir.join("shares.json")
}

/// 读取台账；不存在/损坏 → 空台账。
pub(crate) fn load_ledger(data_dir: &Path) -> ShareLedger {
    std::fs::read_to_string(ledger_path(data_dir))
        .ok()
        .and_then(|t| serde_json::from_str::<ShareLedger>(&t).ok())
        .unwrap_or_default()
}

/// 保存台账（原子写）。
pub(crate) fn save_ledger(data_dir: &Path, ledger: &ShareLedger) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let path = ledger_path(data_dir);
    let text = serde_json::to_string_pretty(ledger)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text.as_bytes())?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// 记一条分享（同 share_id + url 去重）。
pub(crate) fn ledger_upsert(ledger: &mut ShareLedger, info: &ShareInfo) {
    if let Some(old) = ledger
        .items
        .iter_mut()
        .find(|x| x.share_id == info.share_id && x.url == info.url)
    {
        *old = info.clone();
    } else {
        ledger.items.push(info.clone());
    }
}

fn is_id(s: &str) -> bool {
    let t = s.trim();
    t.len() >= 5
        && t.len() <= 200
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 取 marker 之后、下一个 `/ ? # & 引号 空格` 之前的 id。
fn id_after_marker(url: &str, markers: &[&str]) -> Option<String> {
    for m in markers {
        if let Some(pos) = url.find(m) {
            let rest = &url[pos + m.len()..];
            let end = rest
                .find(|c: char| {
                    c == '/' || c == '?' || c == '#' || c == '&' || c == '"' || c == '\'' || c == ' '
                })
                .unwrap_or(rest.len());
            let id = &rest[..end];
            if is_id(id) {
                return Some(id.to_string());
            }
        }
    }
    None
}

/// 从分享链接解析 `(fileId, 是否目录提示)`。
///
/// 支持：`/file/d/{id}`、`/drive/folders/{id}`、`/drive/u/0/folders/{id}`、
/// `docs.google.com/document|spreadsheets|presentation|drawings/d/{id}`、
/// `open?id=`、`uc?id=`、`?id=`，以及裸 fileId。
pub(crate) fn parse_share_id(url: &str) -> Option<(String, bool)> {
    let u = url.trim();
    if u.is_empty() {
        return None;
    }
    if is_id(u) && !u.contains('/') && !u.contains('.') && !u.contains('?') {
        return Some((u.to_string(), false));
    }
    if let Some(id) = id_after_marker(
        u,
        &[
            "/file/d/",
            "/document/d/",
            "/spreadsheets/d/",
            "/presentation/d/",
            "/drawings/d/",
            "/forms/d/",
        ],
    ) {
        return Some((id, false));
    }
    if let Some(id) = id_after_marker(u, &["/folders/"]) {
        return Some((id, true));
    }
    for pat in ["?id=", "&id=", "id="] {
        if let Some(pos) = u.find(pat) {
            let rest = &u[pos + pat.len()..];
            let end = rest
                .find(|c: char| c == '&' || c == '#' || c == '?' || c == ' ' || c == '"' || c == '\'')
                .unwrap_or(rest.len());
            let id = &rest[..end];
            if is_id(id) {
                return Some((id.to_string(), u.contains("folders")));
            }
        }
    }
    None
}

/// 拼公开分享链接。
pub(crate) fn share_url(file_id: &str, is_dir: bool) -> String {
    let id = file_id.trim();
    if is_dir {
        format!("https://drive.google.com/drive/folders/{id}")
    } else {
        format!("https://drive.google.com/file/d/{id}/view")
    }
}

/// permissions 响应里是否存在 `type=anyone` 的授权。
pub(crate) fn has_anyone_permission(perms: &Value) -> bool {
    perms
        .get("permissions")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().any(|p| vstr(p.get("type")) == "anyone"))
        .unwrap_or(false)
}

/// 列出 `type=anyone` 的 permissionId。
pub(crate) fn anyone_permission_ids(perms: &Value) -> Vec<String> {
    perms
        .get("permissions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|p| vstr(p.get("type")) == "anyone")
                .map(|p| vstr(p.get("id")))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// 列某文件的全部权限（`fields=permissions(id,type,role)`）。
async fn list_permissions(api: &Api, file_id: &str) -> Result<Value> {
    api.get_json(
        &format!("/files/{}/permissions", file_id),
        &[
            ("supportsAllDrives", "true"),
            ("fields", "permissions(id,type,role)"),
        ],
        "查询分享权限",
    )
    .await
}

/// 创建分享（对每个路径授予「知道链接的任何人」可读；返回第一个链接，全部记录进台账）。
pub(crate) async fn create_share(
    drive: &GdriveDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    drive.api.require_session()?;
    if paths.is_empty() {
        return Err(Error::other("分享至少需要一个文件或目录"));
    }
    if opts
        .password
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return Err(Error::unsupported(
            "谷歌云盘「知道链接的任何人」分享不支持提取码/密码；请清空提取码后重试",
        ));
    }
    let mut entries: Vec<RemoteEntry> = Vec::with_capacity(paths.len());
    for p in paths {
        let e = files::resolve(drive, p).await?;
        if e.id.trim().is_empty() || e.path == "/" {
            return Err(Error::other(format!("{} 不能创建分享", e.path)));
        }
        entries.push(e);
    }
    let mut ledger = load_ledger(&drive.api.data_dir);
    let mut infos: Vec<ShareInfo> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for e in &entries {
        let body = json!({
            "role": "reader",
            "type": "anyone",
            "allowFileDiscovery": false,
        });
        let res = drive
            .api
            .post_json(
                &format!("/files/{}/permissions", e.id),
                &[("supportsAllDrives", "true"), ("fields", "id")],
                &body,
                "创建分享权限",
            )
            .await;
        match res {
            Ok(_) => {
                let info = ShareInfo {
                    share_id: e.id.clone(),
                    url: share_url(&e.id, e.is_dir),
                    password: String::new(),
                    expire_at: None,
                    title: if opts.title.trim().is_empty() {
                        e.name.clone()
                    } else {
                        opts.title.trim().to_string()
                    },
                };
                ledger_upsert(&mut ledger, &info);
                infos.push(info);
            }
            Err(err) => errors.push(format!("{}：{err}", e.path)),
        }
    }
    save_ledger(&drive.api.data_dir, &ledger)?;
    if infos.is_empty() {
        return Err(Error::other(format!(
            "谷歌云盘创建分享失败：{}",
            errors.join("；")
        )));
    }
    if !errors.is_empty() {
        return Err(Error::other(format!(
            "部分分享创建失败（已成功的链接已记录）：{}",
            errors.join("；")
        )));
    }
    Ok(infos.remove(0))
}

/// 列出通过本程序创建、且当前仍然公开的分享（逐条校验 permissions）。
pub(crate) async fn list_shares(drive: &GdriveDrive) -> Result<Vec<ShareInfo>> {
    drive.api.require_session()?;
    let mut ledger = load_ledger(&drive.api.data_dir);
    if ledger.items.is_empty() {
        return Ok(Vec::new());
    }
    let mut kept: Vec<ShareInfo> = Vec::new();
    for info in ledger.items.drain(..) {
        match list_permissions(&drive.api, &info.share_id).await {
            Ok(perms) => {
                if has_anyone_permission(&perms) {
                    kept.push(info);
                }
                // 已无公开权限 → 剔除
            }
            Err(e) if e.is_auth() || matches!(e, Error::NotFound(_)) => {
                // 登录态失效或文件已删除 → 剔除（登录失效时调用方会先报 account 错误）
            }
            Err(_) => kept.push(info),
        }
    }
    ledger.items = kept.clone();
    let _ = save_ledger(&drive.api.data_dir, &ledger);
    Ok(kept)
}

/// 取消分享（撤销 type=anyone 的 permission；`ids` 可传 fileId 或分享链接）。
pub(crate) async fn cancel_shares(drive: &GdriveDrive, ids: &[String]) -> Result<OpReport> {
    drive.api.require_session()?;
    let mut report = OpReport::default();
    let mut ledger = load_ledger(&drive.api.data_dir);
    for raw in ids {
        let target = raw.trim();
        if target.is_empty() {
            report.fail("空的分享 id");
            continue;
        }
        let file_id = if target.contains("://") {
            match parse_share_id(target) {
                Some((id, _)) => id,
                None => {
                    report.fail(format!("无法从分享链接解析文件 id：{target}"));
                    continue;
                }
            }
        } else {
            target.to_string()
        };
        let perms = match list_permissions(&drive.api, &file_id).await {
            Ok(p) => p,
            Err(e) => {
                report.fail(format!("{file_id}：{e}"));
                continue;
            }
        };
        let perm_ids = anyone_permission_ids(&perms);
        if perm_ids.is_empty() {
            report.success();
            ledger.items.retain(|x| x.share_id != file_id);
            continue;
        }
        let mut all_ok = true;
        for pid in &perm_ids {
            match drive
                .api
                .delete(
                    &format!("/files/{}/permissions/{}", file_id, pid),
                    &[("supportsAllDrives", "true")],
                    "取消分享",
                )
                .await
            {
                Ok(_) => {}
                Err(e) => {
                    all_ok = false;
                    report.fail(format!("{file_id} 的权限 {pid}：{e}"));
                }
            }
        }
        if all_ok {
            report.success();
            ledger.items.retain(|x| x.share_id != file_id);
        }
    }
    let _ = save_ledger(&drive.api.data_dir, &ledger);
    Ok(report)
}

/// 解析分享链接（转存前预览）。
pub(crate) async fn share_info(
    drive: &GdriveDrive,
    url: &str,
    password: &str,
) -> Result<ShareDetail> {
    drive.api.require_session()?;
    let Some((id, _)) = parse_share_id(url) else {
        return Err(Error::other(format!(
            "无法从链接解析谷歌云盘文件 id：{url}（支持 /file/d/ID、/drive/folders/ID、open?id=ID 等）"
        )));
    };
    let data = fetch_shared_meta(drive, &id, url).await?;
    let entry = entry_from_item(&data, "/");
    let title = if entry.name.is_empty() {
        id.clone()
    } else {
        entry.name.clone()
    };
    let mut files: Vec<RemoteEntry> = Vec::new();
    if entry.is_dir {
        let prefix = format!("/{title}");
        match files::list_children(drive, &id, &prefix).await {
            Ok(children) => files = children,
            Err(e) => {
                return Err(Error::other(format!(
                    "无法列出该谷歌云盘分享目录的内容：{e}"
                )));
            }
        }
    } else {
        files.push(entry);
    }
    let mut note = String::from(
        "谷歌云盘公开链接无需提取码；可随时在「分享」中取消公开权限（撤销后链接失效）",
    );
    if !password.trim().is_empty() {
        note.push_str("；谷歌云盘分享不使用提取码，已忽略所填提取码");
    }
    Ok(ShareDetail {
        title,
        url: url.to_string(),
        password: String::new(),
        files,
        expire_at: None,
        note,
    })
}

/// 拉取分享文件元数据；把常见错误翻译成更明确的提示。
async fn fetch_shared_meta(drive: &GdriveDrive, id: &str, url: &str) -> Result<Value> {
    match drive
        .api
        .get_json(
            &format!("/files/{}", id),
            &[("supportsAllDrives", "true"), ("fields", files::FILE_FIELDS)],
            "读取分享信息",
        )
        .await
    {
        Ok(v) => Ok(v),
        Err(e) if e.is_auth() => Err(e),
        Err(e) if matches!(e, Error::NotFound(_)) => Err(Error::not_found(format!(
            "谷歌云盘分享链接无效 / 文件已删除 / 当前账号无权访问：{url}（{e}）"
        ))),
        Err(e) => Err(Error::other(format!(
            "无法访问该谷歌云盘分享链接：{url}（{e}）。若链接未公开，请先用有权限的账号登录后再试"
        ))),
    }
}

/// 转存分享到自己的网盘目录（复制到目标目录；目录递归复制）。
pub(crate) async fn save_shared(
    drive: &GdriveDrive,
    url: &str,
    password: &str,
    dest_dir: &str,
) -> Result<OpReport> {
    drive.api.require_session()?;
    let _ = password;
    let Some((id, _)) = parse_share_id(url) else {
        return Err(Error::other(format!(
            "无法从链接解析谷歌云盘文件 id：{url}（支持 /file/d/ID、/drive/folders/ID、open?id=ID 等）"
        )));
    };
    let dest_path = norm_path(dest_dir);
    let dest_id = files::resolve_dir_id(drive, &dest_path).await?;
    let data = fetch_shared_meta(drive, &id, url).await?;
    let mut src = entry_from_item(&data, "/");
    if src.name.is_empty() {
        src.name = id.clone();
        src.path = format!("/{id}");
    }
    // 快捷方式：复制其目标文件（保留快捷方式名称）
    if files::mime_of(&src) == "application/vnd.google-apps.shortcut" {
        let target_id = src
            .raw
            .as_ref()
            .and_then(|r| r.get("shortcutDetails"))
            .and_then(|s| s.get("targetId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !target_id.is_empty() {
            match drive
                .api
                .get_json(
                    &format!("/files/{}", target_id),
                    &[("supportsAllDrives", "true"), ("fields", files::FILE_FIELDS)],
                    "读取快捷方式目标",
                )
                .await
            {
                Ok(tdata) => {
                    let mut t = entry_from_item(&tdata, "/");
                    t.name = src.name.clone();
                    t.path = src.path.clone();
                    src = t;
                }
                Err(e) if e.is_auth() => return Err(e),
                Err(_) => { /* 目标不可见时退回复制快捷方式本身 */ }
            }
        }
    }
    let mut report = OpReport::default();
    match files::copy_one(drive, &src, &dest_id, &dest_path).await {
        Ok(_) => report.success(),
        Err(e) => report.fail(format!("{url}：{e}")),
    }
    drive.clear_cache();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_file_share_urls() {
        let cases = [
            "https://drive.google.com/file/d/1AbC_dEf-12345/view?usp=sharing",
            "https://drive.google.com/file/d/1AbC_dEf-12345/view",
            "https://drive.google.com/file/d/1AbC_dEf-12345",
        ];
        for u in cases {
            let (id, is_dir) = parse_share_id(u).unwrap();
            assert_eq!(id, "1AbC_dEf-12345", "{u}");
            assert!(!is_dir, "{u}");
        }
    }

    #[test]
    fn parse_folder_share_urls() {
        for u in [
            "https://drive.google.com/drive/folders/1FolderXyz_123?usp=drive_link",
            "https://drive.google.com/drive/u/0/folders/1FolderXyz_123",
            "https://drive.google.com/drive/folders/1FolderXyz_123?usp=sharing&resourcekey=0-abc",
        ] {
            let (id, is_dir) = parse_share_id(u).unwrap();
            assert_eq!(id, "1FolderXyz_123", "{u}");
            assert!(is_dir, "{u}");
        }
    }

    #[test]
    fn parse_docs_and_open_links() {
        assert_eq!(
            parse_share_id("https://docs.google.com/document/d/1DocIdAbc_99/edit?usp=sharing"),
            Some(("1DocIdAbc_99".into(), false))
        );
        assert_eq!(
            parse_share_id("https://docs.google.com/spreadsheets/d/1SheetIdAbc_99/edit"),
            Some(("1SheetIdAbc_99".into(), false))
        );
        assert_eq!(
            parse_share_id("https://docs.google.com/presentation/d/1SlideIdAbc_99/edit"),
            Some(("1SlideIdAbc_99".into(), false))
        );
        assert_eq!(
            parse_share_id("https://drive.google.com/open?id=1OpenIdAbc_99"),
            Some(("1OpenIdAbc_99".into(), false))
        );
        assert_eq!(
            parse_share_id("https://drive.google.com/uc?id=1UcIdAbc_999&export=download"),
            Some(("1UcIdAbc_999".into(), false))
        );
        assert_eq!(
            parse_share_id("1BareIdAbc_999"),
            Some(("1BareIdAbc_999".into(), false))
        );
    }

    #[test]
    fn parse_share_id_rejects_garbage() {
        assert_eq!(parse_share_id(""), None);
        assert_eq!(parse_share_id("   "), None);
        assert_eq!(parse_share_id("https://example.com/hello/world"), None);
        assert_eq!(parse_share_id("https://drive.google.com/"), None);
        assert_eq!(parse_share_id("not an id"), None);
    }

    #[test]
    fn share_url_builders() {
        assert_eq!(
            share_url("abc123", false),
            "https://drive.google.com/file/d/abc123/view"
        );
        assert_eq!(
            share_url("dir123", true),
            "https://drive.google.com/drive/folders/dir123"
        );
    }

    #[test]
    fn permission_helpers() {
        let perms = json!({
            "permissions": [
                {"id": "p1", "type": "user", "role": "owner"},
                {"id": "p2", "type": "anyone", "role": "reader"},
                {"id": "p3", "type": "anyone", "role": "writer"}
            ]
        });
        assert!(has_anyone_permission(&perms));
        assert_eq!(anyone_permission_ids(&perms), vec!["p2".to_string(), "p3".to_string()]);
        let private = json!({"permissions": [{"id": "p1", "type": "user", "role": "owner"}]});
        assert!(!has_anyone_permission(&private));
        assert!(anyone_permission_ids(&private).is_empty());
        assert!(!has_anyone_permission(&json!({})));
        assert!(anyone_permission_ids(&json!({})).is_empty());
    }

    #[test]
    fn ledger_upsert_dedupes_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!(
            "gdrive_share_ledger_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ledger = ShareLedger::default();
        let a = ShareInfo {
            share_id: "f1".into(),
            url: "https://drive.google.com/file/d/f1/view".into(),
            password: String::new(),
            expire_at: None,
            title: "a.txt".into(),
        };
        ledger_upsert(&mut ledger, &a);
        ledger_upsert(&mut ledger, &a);
        assert_eq!(ledger.items.len(), 1, "同 id+url 去重");
        let b = ShareInfo {
            share_id: "f2".into(),
            url: "https://drive.google.com/file/d/f2/view".into(),
            password: String::new(),
            expire_at: None,
            title: "b.txt".into(),
        };
        ledger_upsert(&mut ledger, &b);
        assert_eq!(ledger.items.len(), 2);
        save_ledger(&dir, &ledger).unwrap();
        let got = load_ledger(&dir);
        assert_eq!(got.items.len(), 2);
        assert_eq!(got.items[0].share_id, "f1");
        assert_eq!(got.items[1].title, "b.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ledger_load_missing_dir_is_empty() {
        let dir = std::env::temp_dir().join("gdrive_share_ledger_missing_xyz");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load_ledger(&dir).items.is_empty());
    }
}
