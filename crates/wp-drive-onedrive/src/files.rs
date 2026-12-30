//! OneDrive 文件浏览与管理（Microsoft Graph）。
//!
//! 全部走 Graph `https://graph.microsoft.com/v1.0`：
//!
//! * 列目录：`GET /me/drive/root/children` 或 `/me/drive/root:/{path}:/children`，`@odata.nextLink` 翻页；
//! * 元数据：`GET /me/drive/root:/{path}`（`$expand=thumbnails` 顺带拿缩略图 URL）；
//! * 建目录：`POST …/children` `{"name","folder":{}}`；
//! * 改名 / 移动：`PATCH /me/drive/items/{id}` `{"name"}` / `{"parentReference":{"id":dest}}`；
//! * 删除：`DELETE /me/drive/items/{id}`（个人版进「回收站」，见 [`crate::recycle`]）；
//! * 复制：`POST /me/drive/items/{id}/copy` → `202` + `Location` 异步任务地址，
//!   轮询该地址（**不带 Authorization**，地址自带 tempauth）直到 `status=completed`；
//! * 搜索：`/me/drive/root/search(q='…')`，限定目录用 `/me/drive/items/{id}/search(q='…')`。
//!
//! 路径统一为逻辑路径（`/` 开头）；Graph 路径寻址按段 percent-encode（见 [`crate::api::encode_path`]），
//! 特殊字符（空格、`#`、`%`、中文）都能正确访问。

use crate::api::{self, Api};
use crate::session::TokenKind;
use crate::OnedriveDrive;
use serde_json::{json, Value};
use std::time::Duration;
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::util::{join_path, norm_path, parent_path};
use wp_core::{Error, Result};

/// 列目录 / stat 的 Graph `$select`（含缩略图字段）。
pub(crate) const ITEM_SELECT: &str =
    "id,name,size,folder,file,createdDateTime,lastModifiedDateTime,parentReference,thumbnails";
/// 搜索结果的 `$select`（不含缩略图）。
pub(crate) const SEARCH_SELECT: &str =
    "id,name,size,folder,file,createdDateTime,lastModifiedDateTime,parentReference";

/// 根目录条目（约定：`id="/"`、`path="/"`、`name=""`）。
pub(crate) fn root_entry() -> RemoteEntry {
    RemoteEntry {
        id: "/".to_string(),
        name: String::new(),
        path: "/".to_string(),
        is_dir: true,
        ..Default::default()
    }
}

fn vstr(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").trim().to_string()
}

/// 解析 Graph 时间（RFC3339，如 `2024-06-03T17:28:00Z`）→ Unix 秒。
pub fn parse_time(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.timestamp());
    }
    // 兜底：无时区（按 UTC）
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(t, fmt) {
            return Some(dt.and_utc().timestamp());
        }
    }
    None
}

/// 从 `thumbnails` 数组挑一个 URL（优先 large → medium → small）。
pub fn pick_thumbnail(v: Option<&Value>) -> Option<String> {
    let arr = v?.as_array()?;
    for set in arr {
        for key in ["large", "medium", "small"] {
            if let Some(u) = set
                .get(key)
                .and_then(|x| x.get("url"))
                .and_then(Value::as_str)
            {
                let u = u.trim();
                if !u.is_empty() {
                    return Some(u.to_string());
                }
            }
        }
    }
    None
}

/// Graph item 对象 → `RemoteEntry`（`parent_path` 是所在目录的逻辑路径）。
pub fn parse_item(v: &Value, parent_path: &str) -> Option<RemoteEntry> {
    if v.is_null() || !v.is_object() {
        return None;
    }
    let id = vstr(v.get("id"));
    let name = vstr(v.get("name"));
    let is_root = v.get("root").map(|x| !x.is_null()).unwrap_or(false);
    if id.is_empty() && name.is_empty() {
        return None;
    }
    let is_dir = is_root || v.get("folder").map(|x| !x.is_null()).unwrap_or(false);
    let size = if is_dir {
        0
    } else {
        v.get("size").and_then(Value::as_u64).unwrap_or(0)
    };
    let modified = parse_time(&vstr(v.get("lastModifiedDateTime")));
    let created = parse_time(&vstr(v.get("createdDateTime")));
    let thumbnail = pick_thumbnail(v.get("thumbnails"));
    let path = if is_root {
        "/".to_string()
    } else if name.is_empty() {
        norm_path(parent_path)
    } else {
        join_path(parent_path, &name)
    };
    Some(RemoteEntry {
        id,
        name,
        path,
        is_dir,
        size,
        modified,
        created,
        thumbnail,
        raw: Some(v.clone()),
    })
}

/// 一页子项响应 → `(条目, 下一页 nextLink)`。
pub fn items_from_page(v: &Value, parent_path: &str) -> (Vec<RemoteEntry>, Option<String>) {
    let mut out = Vec::new();
    if let Some(arr) = v.get("value").and_then(Value::as_array) {
        for it in arr {
            if let Some(e) = parse_item(it, parent_path) {
                if !e.name.is_empty() || e.is_dir {
                    out.push(e);
                }
            }
        }
    }
    let next = v
        .get("@odata.nextLink")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    (out, next)
}

/// 把 `parentReference.path`（形如 `/drive/root:/教程`）还原成逻辑路径，再拼上文件名。
///
/// 搜索结果里的 `parentReference.path` 可能带 percent-encoding；这里统一解码。
pub fn path_from_parent_ref(parent_reference: Option<&Value>, name: &str) -> String {
    let Some(pr) = parent_reference else {
        return join_path("/", name);
    };
    let raw = pr.get("path").and_then(Value::as_str).unwrap_or("");
    let rel = raw
        .strip_prefix("/drive/root:")
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty() && *s != ":")
        .map(|s| {
            percent_encoding::percent_decode_str(s)
                .decode_utf8_lossy()
                .trim_matches('/')
                .to_string()
        });
    let parent = match rel {
        Some(r) if !r.is_empty() => format!("/{r}"),
        _ => "/".to_string(),
    };
    join_path(&parent, name)
}

/// 解析路径 → 条目（`/` 直接返回根条目；其余用 Graph 路径寻址一次请求）。
pub(crate) async fn resolve(drive: &OnedriveDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    let url = format!(
        "{}?$select={}&$expand=thumbnails",
        api::graph_item_url(&p),
        ITEM_SELECT
    );
    let data = match drive.api.graph("GET", &url, None).await {
        Ok(v) => v,
        Err(e) if api::is_not_found(&e) => {
            return Err(Error::not_found(format!("OneDrive 不存在：{p}")));
        }
        Err(e) => return Err(e),
    };
    let mut e = parse_item(&data, &parent_path(&p))
        .ok_or_else(|| Error::other(format!("OneDrive：{p} 的元数据解析失败")))?;
    e.path = p;
    Ok(e)
}

/// 解析目录并返回 item id（根目录返回真实 root id，供 move/copy 的 parentReference 用）。
pub(crate) async fn resolve_dir_id(drive: &OnedriveDrive, path: &str) -> Result<String> {
    let p = norm_path(path);
    if p == "/" {
        let url = format!("{}?$select=id", api::graph_root_url());
        let v = drive.api.graph("GET", &url, None).await?;
        let id = vstr(v.get("id"));
        if id.is_empty() {
            return Err(Error::other("OneDrive：无法取得根目录 id"));
        }
        return Ok(id);
    }
    let e = resolve(drive, &p).await?;
    if !e.is_dir {
        return Err(Error::other(format!("OneDrive：{p} 不是目录")));
    }
    Ok(e.id)
}

/// 列目录（自动翻页；单目录最多 500 页 × 200 条）。
pub(crate) async fn list(drive: &OnedriveDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let p = norm_path(path);
    let dir = resolve(drive, &p).await?;
    if !dir.is_dir {
        return Err(Error::other(format!("OneDrive：{p} 不是目录")));
    }
    let mut url = format!(
        "{}?$select={}&$expand=thumbnails&$top=200",
        api::graph_children_url(&p),
        ITEM_SELECT
    );
    let mut out = Vec::new();
    for page in 0..500 {
        let data = drive.api.graph("GET", &url, None).await?;
        let (items, next) = items_from_page(&data, &p);
        out.extend(items);
        match next {
            Some(n) => {
                url = n;
                if page == 499 {
                    wp_core::log_warn!("OneDrive", "目录 {p} 超过 500 页，已截断");
                }
            }
            None => break,
        }
    }
    Ok(out)
}

/// 递归创建目录（并发/已存在时重新解析；已存在同名文件时报错）。
pub(crate) async fn ensure_dir(drive: &OnedriveDrive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    let mut cur = String::from("/");
    for comp in p.split('/').filter(|s| !s.is_empty()) {
        let next = join_path(&cur, comp);
        match resolve(drive, &next).await {
            Ok(e) => {
                if !e.is_dir {
                    return Err(Error::other(format!(
                        "OneDrive：{next} 已存在且不是目录"
                    )));
                }
                cur = next;
                continue;
            }
            Err(e) if api::is_not_found(&e) => {}
            Err(e) => return Err(e),
        }
        let url = api::graph_children_url(&cur);
        let body = json!({"name": comp, "folder": {}});
        match drive.api.graph("POST", &url, Some(&body)).await {
            Ok(_) => {
                cur = next;
            }
            Err(e) if api::is_conflict(&e) => {
                // 并发创建：重新解析确认是目录
                let got = resolve(drive, &next).await?;
                if !got.is_dir {
                    return Err(Error::other(format!(
                        "OneDrive：{next} 已存在且不是目录"
                    )));
                }
                cur = next;
            }
            Err(e) => return Err(e),
        }
    }
    resolve(drive, &p).await
}

/// 批量删除（进回收站；不删根目录）。
pub(crate) async fn delete(drive: &OnedriveDrive, paths: &[String]) -> Result<OpReport> {
    let mut rep = OpReport::default();
    for path in paths {
        let p = norm_path(path);
        if p == "/" {
            rep.fail("不能删除根目录");
            continue;
        }
        let entry = match resolve(drive, &p).await {
            Ok(e) => e,
            Err(e) => {
                rep.fail(format!("{p}：{e}"));
                continue;
            }
        };
        if entry.id.is_empty() {
            rep.fail(format!("{p}：缺少 item id"));
            continue;
        }
        match drive
            .api
            .graph("DELETE", &api::graph_item_id_url(&entry.id), None)
            .await
        {
            Ok(_) => rep.success(),
            Err(e) => rep.fail(format!("{p}：{e}")),
        }
    }
    Ok(rep)
}

/// 同目录重命名。
pub(crate) async fn rename(
    drive: &OnedriveDrive,
    path: &str,
    new_name: &str,
) -> Result<RemoteEntry> {
    let p = norm_path(path);
    let nn = new_name.trim();
    if nn.is_empty() {
        return Err(Error::other("OneDrive：新名称不能为空"));
    }
    if nn.contains('/') || nn.contains('\\') {
        return Err(Error::other("OneDrive：新名称不能包含路径分隔符"));
    }
    if p == "/" {
        return Err(Error::other("OneDrive：不能重命名根目录"));
    }
    let entry = resolve(drive, &p).await?;
    if entry.name == nn {
        return Ok(entry);
    }
    let body = json!({"name": nn});
    let data = drive
        .api
        .graph("PATCH", &api::graph_item_id_url(&entry.id), Some(&body))
        .await?;
    let parent = parent_path(&p);
    let mut e = parse_item(&data, &parent)
        .ok_or_else(|| Error::other("OneDrive：重命名响应解析失败"))?;
    e.path = join_path(&parent, &e.name);
    Ok(e)
}

/// 批量移动到目标目录（目标目录需存在）。
pub(crate) async fn move_entries(
    drive: &OnedriveDrive,
    paths: &[String],
    dest_dir: &str,
) -> Result<OpReport> {
    let dest = norm_path(dest_dir);
    let dest_id = resolve_dir_id(drive, &dest).await?;
    let mut rep = OpReport::default();
    for path in paths {
        let p = norm_path(path);
        if p == "/" {
            rep.fail("不能移动根目录");
            continue;
        }
        let entry = match resolve(drive, &p).await {
            Ok(e) => e,
            Err(e) => {
                rep.fail(format!("{p}：{e}"));
                continue;
            }
        };
        let body = json!({"parentReference": {"id": dest_id}});
        match drive
            .api
            .graph("PATCH", &api::graph_item_id_url(&entry.id), Some(&body))
            .await
        {
            Ok(_) => rep.success(),
            Err(e) => rep.fail(format!("{p}：{e}")),
        }
    }
    Ok(rep)
}

/// 轮询异步复制任务（monitor URL 自带 tempauth，**不要带 Authorization**）。
///
/// 返回 `Ok(Some(resource_id))` 表示完成；`Ok(None)` 表示超时仍在进行。
async fn poll_copy(api: &Api, monitor: &str) -> Result<Option<String>> {
    for _ in 0..60 {
        let resp = api
            .http
            .get(monitor)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(wp_net::client::net_err)?;
        let status = resp.status().as_u16();
        if status == 303 || status == 302 {
            return Ok(Some(String::new()));
        }
        let text = resp.text().await.unwrap_or_default();
        if status >= 400 {
            return Err(api::map_error(status, &text));
        }
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            let st = v.get("status").and_then(Value::as_str).unwrap_or("");
            let pct = v
                .get("percentageComplete")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if st.eq_ignore_ascii_case("failed") {
                return Err(Error::other(format!(
                    "OneDrive 复制失败：{}",
                    api::error_detail(&text).1
                )));
            }
            if st.eq_ignore_ascii_case("completed") || pct >= 100.0 {
                let rid = v
                    .get("resourceId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                return Ok(Some(rid));
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(None)
}

/// 批量复制到目标目录（Graph 异步 copy）。
pub(crate) async fn copy_entries(
    drive: &OnedriveDrive,
    paths: &[String],
    dest_dir: &str,
) -> Result<OpReport> {
    let dest = norm_path(dest_dir);
    let dest_id = resolve_dir_id(drive, &dest).await?;
    let drive_id = api::ensure_drive_id(&drive.api).await?;
    let mut rep = OpReport::default();
    for path in paths {
        let p = norm_path(path);
        if p == "/" {
            rep.fail("不能复制根目录");
            continue;
        }
        let entry = match resolve(drive, &p).await {
            Ok(e) => e,
            Err(e) => {
                rep.fail(format!("{p}：{e}"));
                continue;
            }
        };
        let body = json!({
            "parentReference": {"driveId": drive_id, "id": dest_id},
            "name": entry.name,
        });
        let url = api::graph_item_action_url(&entry.id, "copy");
        let (status, loc, text) = match drive
            .api
            .raw(TokenKind::Graph, "POST", &url, Some(&body))
            .await
        {
            Ok(x) => x,
            Err(e) => {
                rep.fail(format!("{p}：{e}"));
                continue;
            }
        };
        if status >= 400 {
            rep.fail(format!("{p}：{}", api::map_error(status, &text)));
            continue;
        }
        let Some(monitor) = loc else {
            rep.fail(format!("{p}：复制接口未返回任务地址"));
            continue;
        };
        match poll_copy(&drive.api, &monitor).await {
            Ok(Some(_)) => rep.success(),
            Ok(None) => rep.fail(format!("{p}：复制任务仍在进行（稍后可在目标目录查看）")),
            Err(e) => rep.fail(format!("{p}：{e}")),
        }
    }
    Ok(rep)
}

/// 搜索：`dir` 为 `/` 时全盘搜索；否则限定在该目录（Graph 目录搜索接口）。
pub(crate) async fn search(
    drive: &OnedriveDrive,
    keyword: &str,
    dir: &str,
) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Err(Error::other("OneDrive：搜索关键字不能为空"));
    }
    let p = norm_path(dir);
    let dir_id = if p == "/" {
        None
    } else {
        Some(resolve_dir_id(drive, &p).await?)
    };
    let mut url = format!(
        "{}?$select={}&$top=200",
        api::search_url(dir_id.as_deref(), kw),
        SEARCH_SELECT
    );
    let mut out = Vec::new();
    for page in 0..100 {
        let data = drive.api.graph("GET", &url, None).await?;
        if let Some(arr) = data.get("value").and_then(Value::as_array) {
            for it in arr {
                if let Some(mut e) = parse_item(it, "/") {
                    if !e.name.is_empty() {
                        e.path = path_from_parent_ref(it.get("parentReference"), &e.name);
                        out.push(e);
                    }
                }
            }
        }
        match data
            .get("@odata.nextLink")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(n) => {
                url = n.to_string();
                if page == 99 {
                    break;
                }
            }
            None => break,
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_file() -> Value {
        json!({
            "id": "F0A1B2C3D4E5F607!s00000001",
            "name": "hello.txt",
            "size": 25,
            "file": {"mimeType": "text/plain"},
            "createdDateTime": "2026-12-30T17:02:42Z",
            "lastModifiedDateTime": "2026-12-30T17:02:42Z",
            "parentReference": {"path": "/drive/root:/onedrive_e2e_probe"},
            "thumbnails": [{"large": {"url": "https://eastus1-mediap.svc.ms/large"}, "medium": {"url": "https://eastus1-mediap.svc.ms/medium"}}]
        })
    }

    #[test]
    fn root_entry_is_root() {
        let r = root_entry();
        assert_eq!(r.id, "/");
        assert_eq!(r.path, "/");
        assert!(r.is_dir);
        assert!(r.name.is_empty());
    }

    #[test]
    fn parse_file_item() {
        let e = parse_item(&sample_file(), "/onedrive_e2e_probe").unwrap();
        assert_eq!(e.id, "F0A1B2C3D4E5F607!s00000001");
        assert_eq!(e.name, "hello.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 25);
        assert_eq!(e.path, "/onedrive_e2e_probe/hello.txt");
        assert_eq!(e.thumbnail.as_deref(), Some("https://eastus1-mediap.svc.ms/large"));
        assert!(e.modified.is_some() && e.created.is_some());
        assert_eq!(e.modified, e.created);
    }

    #[test]
    fn parse_folder_item() {
        let v = json!({
            "id": "ID!1", "name": "教程", "size": 0,
            "folder": {"childCount": 1},
            "lastModifiedDateTime": "2024-06-03T17:28:00Z"
        });
        let e = parse_item(&v, "/").unwrap();
        assert!(e.is_dir);
        assert_eq!(e.path, "/教程");
        assert_eq!(e.size, 0);
        assert!(e.modified.is_some());
        assert!(e.thumbnail.is_none());
    }

    #[test]
    fn parse_root_item() {
        let v = json!({"id": "ROOTID!root", "name": "root", "root": {}, "size": 123});
        let e = parse_item(&v, "/").unwrap();
        assert!(e.is_dir);
        assert_eq!(e.path, "/");
        assert_eq!(e.size, 0, "目录 size 归零");
    }

    #[test]
    fn parse_item_rejects_bad_shapes() {
        assert!(parse_item(&Value::Null, "/").is_none());
        assert!(parse_item(&json!("str"), "/").is_none());
        assert!(parse_item(&json!({"id": "", "name": ""}), "/").is_none());
        assert!(parse_item(&json!({"id": "x"}), "/").is_some(), "只有 id 也接受（名称空）");
    }

    #[test]
    fn parse_time_shapes() {
        assert_eq!(parse_time("2024-06-03T17:28:00Z"), Some(1717435680));
        assert_eq!(parse_time("2024-06-03T17:28:00.000Z"), Some(1717435680));
        assert_eq!(parse_time("2024-06-03T17:28:00+00:00"), Some(1717435680));
        assert_eq!(parse_time("2024-06-03T17:28:00"), Some(1717435680));
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("not-a-date"), None);
    }

    #[test]
    fn pick_thumbnail_priority() {
        let v = json!([{"small": {"url": "s"}, "medium": {"url": "m"}, "large": {"url": "l"}}]);
        assert_eq!(pick_thumbnail(Some(&v)).as_deref(), Some("l"));
        let v = json!([{"small": {"url": "s"}}]);
        assert_eq!(pick_thumbnail(Some(&v)).as_deref(), Some("s"));
        let v = json!([{"large": {"url": ""}}, {"medium": {"url": "m2"}}]);
        assert_eq!(pick_thumbnail(Some(&v)).as_deref(), Some("m2"));
        assert_eq!(pick_thumbnail(Some(&json!([]))), None);
        assert_eq!(pick_thumbnail(None), None);
    }

    #[test]
    fn items_from_page_with_next_link() {
        let v = json!({
            "value": [sample_file(), {"id": "F!2", "name": "dir", "folder": {}}],
            "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/drive/root/children?$skiptoken=abc"
        });
        let (items, next) = items_from_page(&v, "/p");
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].path, "/p/dir");
        assert!(items[1].is_dir);
        assert!(next.unwrap().contains("skiptoken=abc"));
    }

    #[test]
    fn items_from_page_without_value() {
        let (items, next) = items_from_page(&json!({}), "/");
        assert!(items.is_empty());
        assert!(next.is_none());
        let (items, _) = items_from_page(&json!({"value": "bad"}), "/");
        assert!(items.is_empty());
    }

    #[test]
    fn path_from_parent_ref_decodes() {
        let pr = json!({"path": "/drive/root:/教程"});
        assert_eq!(path_from_parent_ref(Some(&pr), "淘宝.txt"), "/教程/淘宝.txt");
        let pr = json!({"path": "/drive/root:/a%20b"});
        assert_eq!(path_from_parent_ref(Some(&pr), "c.txt"), "/a b/c.txt");
        let pr = json!({"path": "/drive/root:"});
        assert_eq!(path_from_parent_ref(Some(&pr), "c.txt"), "/c.txt");
        assert_eq!(path_from_parent_ref(None, "c.txt"), "/c.txt");
    }

    #[test]
    fn graph_select_contains_thumbnail_and_parent() {
        assert!(ITEM_SELECT.contains("thumbnails"));
        assert!(ITEM_SELECT.contains("parentReference"));
        assert!(SEARCH_SELECT.contains("parentReference"));
        assert!(!SEARCH_SELECT.contains("thumbnails"), "搜索不做 expand 缩略图");
    }
}
