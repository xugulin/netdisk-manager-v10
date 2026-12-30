//! 谷歌云盘直链与下载（按真机探针结论，2026-12-31 实测）。
//!
//! **Cookie 模式**（内置浏览器登录态；实测通过）：
//! * 普通二进制文件：`GET https://drive.usercontent.google.com/download?id=<id>&export=download&confirm=t&authuser=<n>`
//!   仅需 `Cookie`（`drive.usercontent.google.com` 域匹配 `.google.com`）；支持 `Range`/206，
//!   可走 `wp-net` 分段/断点。私有文件、公开文件均可；`confirm=t` 用于跳过“无法扫描病毒/确认下载”
//!   中间页（大文件）。
//!   **为什么不用 `https://drive.google.com/uc?export=download&id=...`**：它 303 跳到
//!   `drive.usercontent.google.com`，而 reqwest 默认在跨域重定向时**丢弃 Cookie 头**
//!   （curl 也会），到 usercontent 时已变成未登录 → 被 302 到 accounts.google.com 登录页
//!   （真机实测：下载到 1.25 MB 登录 HTML）。直接把 usercontent 作为直链 + 目标域 Cookie 即可。
//!   （`clients6.google.com/...?alt=media` 会被拒：`Request unsafe for trusted domain`。）
//! * Google 原生文档（导出为 Office/PNG，实测 200）：
//!   - Docs：`https://docs.google.com/document/d/<id>/export?format=docx`
//!   - Sheets：`https://docs.google.com/spreadsheets/d/<id>/export?format=xlsx`
//!   - Slides：`https://docs.google.com/presentation/d/<id>/export?format=pptx`
//!   - Drawing：`https://docs.google.com/drawings/d/<id>/export?format=png`
//!   仅需 `Cookie`（`docs.google.com` 域）。导出会 307 跳到 `doc-*.googleusercontent.com`
//!   的**签名 URL**（跨域后不需要 Cookie），真机实测 `curl -L`（Cookie 在跨域被丢）仍 200 拿到
//!   6516B docx / 8972B pdf。导出大小未知（按单连接下载）。
//!
//! **Bearer 模式**（OAuth access token，标准 Drive API；本环境无真机令牌，未真机验证）：
//! * 二进制：`GET https://www.googleapis.com/drive/v3/files/<id>?alt=media&supportsAllDrives=true`
//!   + `Authorization: Bearer <token>`；支持 Range。
//! * Google 原生文档：`GET .../files/<id>/export?mimeType=<导出 MIME>` + Bearer。
//!
//! `direct_link` 返回的直链带好所需请求头；Cookie 模式链接随登录态有效（`expire_at=None`），
//! Bearer 模式保守标 1 小时。

use crate::api::{self, build_url, enc};
use crate::files;
use crate::session::Session;
use crate::GdriveDrive;
use std::path::Path;
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn, RemoteEntry};
use wp_core::{Error, Result};

/// Cookie 模式下 Google 原生文档的导出规格：`(docs 路径段, format, 扩展名)`。
pub(crate) fn docs_export(mime: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match mime.trim() {
        "application/vnd.google-apps.document" => Some(("document", "docx", "docx")),
        "application/vnd.google-apps.spreadsheet" => Some(("spreadsheets", "xlsx", "xlsx")),
        "application/vnd.google-apps.presentation" => Some(("presentation", "pptx", "pptx")),
        "application/vnd.google-apps.drawing" => Some(("drawings", "png", "png")),
        _ => None,
    }
}

/// Bearer 模式下 Google 原生文档的导出 MIME。
pub(crate) fn export_mime(mime: &str) -> Option<(&'static str, &'static str)> {
    match mime.trim() {
        "application/vnd.google-apps.document" => Some((
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "docx",
        )),
        "application/vnd.google-apps.spreadsheet" => Some((
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "xlsx",
        )),
        "application/vnd.google-apps.presentation" => Some((
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "pptx",
        )),
        "application/vnd.google-apps.drawing" => Some(("image/png", "png")),
        _ => None,
    }
}

/// 计算直链 URL / 下载文件名 / 预期大小（纯逻辑，便于单测）。
///
/// `mode`：`"bearer"` 或其它（Cookie 模式）；`drive_base` 仅 Bearer 模式使用；
/// `authuser` 为多账号序号（Cookie 模式拼到 `uc` 链接）。
pub(crate) fn direct_url_parts(
    mode: &str,
    authuser: u32,
    drive_base: &str,
    entry: &RemoteEntry,
) -> Result<(String, String, u64)> {
    if entry.is_dir {
        return Err(Error::other(format!(
            "{} 是目录，不能取下载直链（目录由传输引擎展开为逐文件任务）",
            entry.path
        )));
    }
    let id = entry.id.trim();
    if id.is_empty() {
        return Err(Error::other(format!(
            "{} 缺少 fileId，请刷新目录后重试",
            entry.name
        )));
    }
    let mime = files::mime_of(entry);
    let bearer = mode == "bearer";
    if files::is_google_native(entry) {
        if bearer {
            let Some((em, ext)) = export_mime(&mime) else {
                return Err(Error::unsupported(format!(
                    "谷歌云盘：暂不支持导出（下载）{} 类型的「{}」",
                    mime, entry.name
                )));
            };
            let url = build_url(
                drive_base,
                &format!("/files/{}/export", enc(id)),
                &[("mimeType", em), ("supportsAllDrives", "true")],
            );
            return Ok((url, format!("{}.{}", entry.name, ext), 0));
        }
        let Some((kind, fmt, ext)) = docs_export(&mime) else {
            return Err(Error::unsupported(format!(
                "谷歌云盘：暂不支持导出（下载）{} 类型的「{}」",
                mime, entry.name
            )));
        };
        let url = format!(
            "https://docs.google.com/{kind}/d/{}/export?format={fmt}",
            enc(id)
        );
        return Ok((url, format!("{}.{}", entry.name, ext), 0));
    }
    let size = if entry.size > 0 {
        entry.size
    } else {
        api::v_u64(entry.raw.as_ref().and_then(|r| r.get("size")))
    };
    let url = if bearer {
        build_url(
            drive_base,
            &format!("/files/{}", enc(id)),
            &[("alt", "media"), ("supportsAllDrives", "true")],
        )
    } else {
        format!(
            "https://drive.usercontent.google.com/download?id={}&export=download&confirm=t&authuser={authuser}",
            enc(id)
        )
    };
    Ok((url, entry.name.clone(), size))
}

/// 构造带所需请求头的 [`DirectLink`]。
///
/// * Cookie 模式：只带目标主机对应的 `Cookie`（真机验证 `uc`/`export` 只认 Cookie）；
/// * Bearer 模式：带 `Authorization: Bearer <token>`。
pub(crate) fn build_direct_link(
    entry: &RemoteEntry,
    s: &Session,
    drive_base: &str,
) -> Result<DirectLink> {
    let (url, file_name, size) = direct_url_parts(s.mode(), s.authuser, drive_base, entry)?;
    let mut headers: Vec<(String, String)> = Vec::new();
    let expire_at = if s.has_bearer() {
        headers.push((
            "Authorization".to_string(),
            format!("Bearer {}", s.access_token.trim()),
        ));
        Some(wp_core::util::now_ts() + 3600)
    } else {
        let cookie = s.cookie_header_for(&api::host_of(&url));
        if !cookie.is_empty() {
            headers.push(("Cookie".to_string(), cookie));
        }
        None
    };
    Ok(DirectLink {
        url,
        headers,
        expire_at,
        size,
        file_name,
        is_hls: false,
    })
}

/// 取单文件下载直链。
pub(crate) async fn direct_link_entry(drive: &GdriveDrive, entry: &RemoteEntry) -> Result<DirectLink> {
    let s = drive.api.require_session()?;
    build_direct_link(entry, &s, drive.api.drive_base(&s))
}

/// 按逻辑路径取直链。
pub(crate) async fn direct_link(drive: &GdriveDrive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve(drive, path).await?;
    direct_link_entry(drive, &entry).await
}

/// 下载远端文件到本地（走 `wp-net` 的分段/断点/限速能力）。
pub(crate) async fn download(
    drive: &GdriveDrive,
    remote: &str,
    local: &Path,
    opts: &DownloadOptions,
    progress: ProgressFn,
) -> Result<u64> {
    let entry = files::resolve(drive, remote).await?;
    if entry.is_dir {
        return Err(Error::other("目录下载由传输引擎展开为逐文件任务"));
    }
    let link = direct_link_entry(drive, &entry).await?;
    let dest = match &opts.save_as {
        Some(p) if p.is_dir() => p.join(&link.file_name),
        Some(p) => p.clone(),
        None => local.to_path_buf(),
    };
    let req = wp_net::download::DownloadRequest {
        url: link.url,
        headers: link.headers,
        dest,
        expected_size: link.size,
        segments: opts.segments.max(1),
        segment_threshold: opts.segment_threshold,
        resume: opts.resume,
        limit_bps: opts.limit_bps,
        max_range_span: 0,
    };
    wp_net::download::download(&drive.http, req, progress).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{CookieItem, Session};
    use serde_json::json;

    fn entry_with_mime(id: &str, name: &str, mime: &str, size: u64) -> RemoteEntry {
        let mut e = RemoteEntry::file(name, &format!("/{name}"), size).with_id(id);
        e.raw = Some(json!({"id": id, "name": name, "mimeType": mime}));
        e
    }

    fn cookie_session(extra: Vec<CookieItem>) -> Session {
        let mut cookies = vec![
            CookieItem {
                name: "SID".into(),
                value: "fake-sid".into(),
                domain: ".google.com".into(),
                path: "/".into(),
            },
            CookieItem {
                name: "SAPISID".into(),
                value: "fake-sapisid".into(),
                domain: ".google.com".into(),
                path: "/".into(),
            },
        ];
        cookies.extend(extra);
        Session {
            cookies,
            ..Default::default()
        }
    }

    #[test]
    fn cookie_binary_url_uses_uc_confirm() {
        let e = entry_with_mime("f1", "a b.txt", "text/plain", 123);
        let (url, name, size) = direct_url_parts("cookie", 0, "unused", &e).unwrap();
        assert_eq!(
            url,
            "https://drive.usercontent.google.com/download?id=f1&export=download&confirm=t&authuser=0"
        );
        assert_eq!(name, "a b.txt");
        assert_eq!(size, 123);
    }

    #[test]
    fn cookie_binary_url_includes_authuser() {
        let e = entry_with_mime("f1", "a.txt", "text/plain", 1);
        let (url, _, _) = direct_url_parts("cookie", 2, "unused", &e).unwrap();
        assert!(url.contains("authuser=2"), "{url}");
    }

    #[test]
    fn bearer_binary_url_uses_alt_media() {
        let e = entry_with_mime("f1", "a.txt", "text/plain", 123);
        let (url, name, size) = direct_url_parts(
            "bearer",
            0,
            "https://www.googleapis.com/drive/v3",
            &e,
        )
        .unwrap();
        assert_eq!(
            url,
            "https://www.googleapis.com/drive/v3/files/f1?alt=media&supportsAllDrives=true"
        );
        assert_eq!(name, "a.txt");
        assert_eq!(size, 123);
    }

    #[test]
    fn binary_file_size_falls_back_to_raw() {
        let mut e = RemoteEntry::file("x.bin", "/x.bin", 0).with_id("f2");
        e.raw = Some(json!({"id": "f2", "name": "x.bin", "mimeType": "application/octet-stream", "size": "4096"}));
        let (_, _, size) = direct_url_parts("cookie", 0, "unused", &e).unwrap();
        assert_eq!(size, 4096);
    }

    #[test]
    fn cookie_doc_exports_to_docx_via_docs_domain() {
        let e = entry_with_mime("g1", "报告", "application/vnd.google-apps.document", 0);
        let (url, name, size) = direct_url_parts("cookie", 0, "unused", &e).unwrap();
        assert_eq!(url, "https://docs.google.com/document/d/g1/export?format=docx");
        assert_eq!(name, "报告.docx");
        assert_eq!(size, 0, "导出大小未知");
    }

    #[test]
    fn cookie_sheet_slides_drawing_export() {
        let cases = [
            ("g2", "表", "application/vnd.google-apps.spreadsheet", "spreadsheets", "xlsx"),
            ("g3", "幻灯片", "application/vnd.google-apps.presentation", "presentation", "pptx"),
            ("g4", "图", "application/vnd.google-apps.drawing", "drawings", "png"),
        ];
        for (id, name, mime, kind, ext) in cases {
            let e = entry_with_mime(id, name, mime, 0);
            let (url, fname, _) = direct_url_parts("cookie", 0, "unused", &e).unwrap();
            assert_eq!(
                url,
                format!("https://docs.google.com/{kind}/d/{id}/export?format={ext}")
            );
            assert_eq!(fname, format!("{name}.{ext}"));
        }
    }

    #[test]
    fn bearer_doc_export_uses_drive_export_endpoint() {
        let e = entry_with_mime("g1", "报告", "application/vnd.google-apps.document", 0);
        let (url, name, size) = direct_url_parts(
            "bearer",
            0,
            "https://www.googleapis.com/drive/v3",
            &e,
        )
        .unwrap();
        assert!(url.starts_with("https://www.googleapis.com/drive/v3/files/g1/export?"), "{url}");
        assert!(
            url.contains("mimeType=application%2Fvnd.openxmlformats-officedocument.wordprocessingml.document"),
            "{url}"
        );
        assert_eq!(name, "报告.docx");
        assert_eq!(size, 0);
    }

    #[test]
    fn unsupported_google_native_type_is_unsupported() {
        for mime in ["application/vnd.google-apps.form", "application/vnd.google-apps.script", "application/vnd.google-apps.map"] {
            let e = entry_with_mime("g9", "表单", mime, 0);
            let err = direct_url_parts("cookie", 0, "unused", &e).unwrap_err();
            assert!(err.to_string().contains("不支持"), "cookie {mime}: {err}");
            let err = direct_url_parts("bearer", 0, "https://www.googleapis.com/drive/v3", &e).unwrap_err();
            assert!(err.to_string().contains("不支持"), "bearer {mime}: {err}");
        }
    }

    #[test]
    fn folder_direct_link_is_rejected() {
        let mut d = RemoteEntry::dir("目录", "/目录").with_id("d1");
        d.raw = Some(json!({"id": "d1", "name": "目录", "mimeType": files::FOLDER_MIME}));
        let err = direct_url_parts("cookie", 0, "unused", &d).unwrap_err();
        assert!(err.to_string().contains("目录"), "{err}");
    }

    #[test]
    fn missing_file_id_is_rejected() {
        let e = RemoteEntry::file("a.txt", "/a.txt", 1);
        let err = direct_url_parts("cookie", 0, "unused", &e).unwrap_err();
        assert!(err.to_string().contains("fileId"), "{err}");
    }

    #[test]
    fn export_tables() {
        assert_eq!(docs_export("application/vnd.google-apps.document").unwrap().2, "docx");
        assert_eq!(docs_export("application/vnd.google-apps.spreadsheet").unwrap().2, "xlsx");
        assert_eq!(docs_export("application/vnd.google-apps.presentation").unwrap().2, "pptx");
        assert_eq!(docs_export("application/vnd.google-apps.drawing").unwrap().2, "png");
        assert_eq!(docs_export("application/vnd.google-apps.form"), None);
        assert_eq!(docs_export("text/plain"), None);
        assert_eq!(export_mime("application/vnd.google-apps.document").unwrap().1, "docx");
        assert_eq!(export_mime("application/vnd.google-apps.form"), None);
    }

    #[test]
    fn cookie_direct_link_has_cookie_only_and_no_expiry() {
        let e = entry_with_mime("f1", "a.txt", "text/plain", 5);
        let s = cookie_session(vec![]);
        let link = build_direct_link(&e, &s, "unused").unwrap();
        assert!(
            link.url.starts_with("https://drive.usercontent.google.com/download?"),
            "{}",
            link.url
        );
        assert!(link.headers.iter().any(|(k, v)| k == "Cookie" && v.contains("SID=fake-sid")));
        assert!(
            !link.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
            "uc 下载只需要 Cookie，不应带 SAPISIDHASH"
        );
        assert!(link.expire_at.is_none(), "Cookie 直链随登录态有效");
        assert_eq!(link.file_name, "a.txt");
        assert_eq!(link.size, 5);
    }

    #[test]
    fn cookie_doc_direct_link_uses_docs_cookie() {
        let e = entry_with_mime("g1", "报告", "application/vnd.google-apps.document", 0);
        let s = cookie_session(vec![CookieItem {
            name: "OSID".into(),
            value: "fake-osid".into(),
            domain: "docs.google.com".into(),
            path: "/".into(),
        }]);
        let link = build_direct_link(&e, &s, "unused").unwrap();
        assert!(link.url.starts_with("https://docs.google.com/document/d/g1/export"), "{}", link.url);
        let cookie = link
            .headers
            .iter()
            .find(|(k, _)| k == "Cookie")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert!(cookie.contains("SID=fake-sid"), "{cookie}");
        assert!(cookie.contains("OSID=fake-osid"), "docs.google.com 专属 Cookie 应带上：{cookie}");
    }

    #[test]
    fn bearer_direct_link_has_bearer_header_and_expiry() {
        let e = entry_with_mime("f1", "a.txt", "text/plain", 5);
        let s = Session {
            access_token: "ya29.fake-token".into(),
            ..Default::default()
        };
        let link = build_direct_link(&e, &s, "https://www.googleapis.com/drive/v3").unwrap();
        assert!(link.url.contains("alt=media"), "{}", link.url);
        assert!(link
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer ya29.fake-token"));
        assert!(link.expire_at.is_some());
        assert_eq!(link.file_name, "a.txt");
        assert_eq!(link.size, 5);
        assert!(!link.is_hls);
    }
}
