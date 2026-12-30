//! 城通网盘文件浏览 / 路径解析 / 文件管理。
//!
//! 逻辑路径 ↔ 内部 id：根目录 id 为 `"0"`，目录 fid 以 `d` 开头，文件 fid 以 `f` 开头
//! （网页端列表返回的 `fid` 即此形态）。路径解析优先走
//! `/home/file/browse/find-by-path`（仅目录），文件走「父目录列表 + 名字匹配」。
//!
//! 写操作（删除/移动/复制/回收站恢复/彻底删除）会进入后台队列，返回 `job_id`，
//! 需要轮询 `/home/file/bulk/status`；`copy` 对免费账号返回 `upgrade_required:true`。

use crate::api::{vint, vstr, vuint};
use crate::CtfileDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::{Error, Result};

/// 路径解析缓存项。
#[derive(Debug, Clone)]
pub(crate) struct CacheItem {
    pub id: String,
    pub is_dir: bool,
    /// 文件大小（缓存命中时 `resolve_entry` 直接返回，避免 `direct_link` 等拿到 0）。
    pub size: u64,
    pub modified: Option<i64>,
    pub thumbnail: Option<String>,
    pub expires_at: Instant,
}

/// 逻辑路径 → 内部 id 的短期缓存（写操作后清空）。
pub(crate) struct PathCache {
    map: HashMap<String, CacheItem>,
    ttl: Duration,
}

impl PathCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            map: HashMap::new(),
            ttl,
        }
    }
    pub(crate) fn clear(&mut self) {
        self.map.clear();
    }
    pub(crate) fn get(&self, path: &str) -> Option<CacheItem> {
        self.map
            .get(path)
            .filter(|c| c.expires_at > Instant::now())
            .cloned()
    }
    pub(crate) fn put(&mut self, path: &str, id: &str, is_dir: bool) {
        if id.is_empty() || path.is_empty() {
            return;
        }
        let expires_at = Instant::now() + self.ttl;
        self.map.insert(
            path.to_string(),
            CacheItem {
                id: id.to_string(),
                is_dir,
                size: 0,
                modified: None,
                thumbnail: None,
                expires_at,
            },
        );
    }
    /// 缓存完整条目（保留 size / modified / thumbnail，供 `resolve_entry` 缓存命中）。
    pub(crate) fn put_entry(&mut self, e: &RemoteEntry) {
        if e.id.is_empty() || e.path.is_empty() {
            return;
        }
        let expires_at = Instant::now() + self.ttl;
        self.map.insert(
            e.path.clone(),
            CacheItem {
                id: e.id.clone(),
                is_dir: e.is_dir,
                size: e.size,
                modified: e.modified,
                thumbnail: e.thumbnail.clone(),
                expires_at,
            },
        );
    }
}

/// 归一化逻辑路径（根 `/`；折叠空段与 `.`/`..`）。
pub(crate) fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        let s = seg.trim();
        if s.is_empty() || s == "." {
            continue;
        }
        if s == ".." {
            parts.pop();
            continue;
        }
        parts.push(s);
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// 拼接逻辑路径。
pub(crate) fn join_path(dir: &str, name: &str) -> String {
    let d = normalize_path(dir);
    if d == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", d.trim_end_matches('/'), name)
    }
}

/// 拆分父目录与末级名字（根返回 `("/", "")`）。
pub(crate) fn split_parent(path: &str) -> (String, String) {
    let p = normalize_path(path);
    if p == "/" {
        return ("/".to_string(), String::new());
    }
    match p.rfind('/') {
        Some(0) => ("/".to_string(), p[1..].to_string()),
        Some(i) => (p[..i].to_string(), p[i + 1..].to_string()),
        None => ("/".to_string(), p),
    }
}

/// fid 是否为目录（`d` 前缀）。
pub(crate) fn fid_is_dir(fid: &str) -> bool {
    fid.trim().starts_with('d')
}

/// 根目录条目。
pub(crate) fn root_entry() -> RemoteEntry {
    RemoteEntry {
        id: "0".to_string(),
        name: String::new(),
        path: "/".to_string(),
        is_dir: true,
        ..Default::default()
    }
}

/// 把列表接口返回的一项映射为 [`RemoteEntry`]。
pub(crate) fn map_item(item: &Value, parent_path: &str) -> RemoteEntry {
    let fid = vstr(item.get("fid"));
    let name = vstr(item.get("name"));
    let ext = vstr(item.get("ext"));
    let is_dir = ext.eq_ignore_ascii_case("folder") || fid_is_dir(&fid);
    let size = if is_dir { 0 } else { vuint(item.get("size")) };
    let date = vint(item.get("date"));
    let modified = if date > 0 { Some(date) } else { None };
    let thumb = vstr(item.get("imgsrc"));
    RemoteEntry {
        id: fid,
        name: name.clone(),
        path: join_path(parent_path, &name),
        is_dir,
        size,
        modified,
        created: None,
        thumbnail: if thumb.is_empty() { None } else { Some(thumb) },
        raw: Some(item.clone()),
    }
}

/// 取默认工作空间 id（优先会话缓存；为 0 时调 `/home/workspace/manage/list`）。
pub(crate) async fn workspace_id(drive: &CtfileDrive) -> Result<u64> {
    let s = drive.api.snapshot();
    if s.workspace_id > 0 {
        return Ok(s.workspace_id);
    }
    let (id, name, used, total) = refresh_workspace(drive).await?;
    drive.api.update_usage(used, total, id, &name);
    Ok(id)
}

/// 查询工作空间列表，返回默认空间 `(id, name, used, total)`。
pub(crate) async fn refresh_workspace(drive: &CtfileDrive) -> Result<(u64, String, u64, u64)> {
    let root = drive
        .api
        .post("/home/workspace/manage/list", &json!({"start": 0, "pagesize": 100}))
        .await?;
    let arr = root
        .pointer("/data/workspaces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if arr.is_empty() {
        return Err(Error::not_found("城通账号没有可用工作空间"));
    }
    // 默认空间：is_default=true 且非私密；否则取共享空间；再否则第一个。
    let pick = arr
        .iter()
        .find(|w| {
            w.get("is_default").and_then(Value::as_bool) == Some(true)
                && w.get("is_private").and_then(Value::as_bool) != Some(true)
        })
        .or_else(|| {
            arr.iter().find(|w| {
                let t = vstr(w.get("type"));
                w.get("is_private").and_then(Value::as_bool) != Some(true)
                    && (t == "shared" || t == "public" || t.is_empty())
            })
        })
        .or_else(|| arr.first())
        .unwrap();
    let id = vuint(pick.get("id"));
    if id == 0 {
        return Err(Error::server(502, "城通工作空间列表缺少有效 id"));
    }
    let name = vstr(pick.get("name"));
    let used = vuint(pick.get("space_used"));
    let total = vuint(pick.get("space_quota"));
    Ok((id, name, used, total))
}

/// 列出一个目录的全部条目（自动翻页）。
async fn browse_all(
    drive: &CtfileDrive,
    ws: u64,
    folder_id: &str,
    keyword: &str,
) -> Result<Vec<Value>> {
    let mut out: Vec<Value> = Vec::new();
    let mut start = 0u64;
    let mut guard = 0u32;
    loop {
        let body = json!({
            "workspace_id": ws,
            "folder_id": folder_id,
            "orderby": "new",
            "filter": "all",
            "keyword": keyword,
            "start": start,
            "pagesize": 100,
        });
        let root = drive.api.post("/home/file/browse/list", &body).await?;
        let results = root
            .pointer("/data/results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if results.is_empty() {
            break;
        }
        let n = results.len() as u64;
        out.extend(results);
        start += n;
        let total = vuint(root.pointer("/data/totalNum"));
        guard += 1;
        if start >= total || n < 100 || guard >= 200 {
            break;
        }
    }
    Ok(out)
}

/// 解析目录路径 → `(folder_id, 规范化路径)`。
pub(crate) async fn resolve_dir_id(drive: &CtfileDrive, path: &str) -> Result<(String, String)> {
    let p = normalize_path(path);
    if p == "/" {
        return Ok(("0".to_string(), p));
    }
    if let Some(c) = drive.cache_get(&p) {
        if c.is_dir {
            return Ok((c.id, p));
        }
    }
    let ws = workspace_id(drive).await?;
    let root = drive
        .api
        .post(
            "/home/file/browse/find-by-path",
            &json!({"workspace_id": ws, "path": p}),
        )
        .await
        .map_err(|e| match e {
            Error::NotFound(_) => Error::not_found(format!("城通目录不存在：{p}")),
            other => other,
        })?;
    let fid = vstr(root.pointer("/data/folder/fid"));
    if fid.is_empty() {
        return Err(Error::not_found(format!("城通目录不存在：{p}")));
    }
    drive.cache_put(&p, &fid, true);
    Ok((fid, p))
}

/// 解析任意路径 → 条目（目录走 find-by-path；文件走父目录列表）。
pub(crate) async fn resolve_entry(drive: &CtfileDrive, path: &str) -> Result<RemoteEntry> {
    let p = normalize_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Some(c) = drive.cache_get(&p) {
        let name = p.rsplit('/').next().unwrap_or("").to_string();
        return Ok(RemoteEntry {
            id: c.id,
            name,
            path: p.clone(),
            is_dir: c.is_dir,
            size: if c.is_dir { 0 } else { c.size },
            modified: c.modified,
            created: None,
            thumbnail: c.thumbnail,
            raw: None,
        });
    }
    // 目录：find-by-path 单次调用即可；文件路径会返回 404，继续走父目录列表。
    let ws = workspace_id(drive).await?;
    if let Ok(root) = drive
        .api
        .post(
            "/home/file/browse/find-by-path",
            &json!({"workspace_id": ws, "path": p}),
        )
        .await
    {
        let fid = vstr(root.pointer("/data/folder/fid"));
        if !fid.is_empty() {
            drive.cache_put(&p, &fid, true);
            let name = p.rsplit('/').next().unwrap_or("").to_string();
            return Ok(RemoteEntry {
                id: fid,
                name,
                path: p,
                is_dir: true,
                raw: Some(root),
                ..Default::default()
            });
        }
    }
    let (parent, name) = split_parent(&p);
    let (pid, _) = resolve_dir_id(drive, &parent).await?;
    let items = browse_all(drive, ws, &pid, "").await?;
    for it in &items {
        if vstr(it.get("name")) == name {
            let entry = map_item(it, &parent);
            drive.cache_put_entry(&entry);
            return Ok(entry);
        }
    }
    Err(Error::not_found(format!("城通条目不存在：{p}")))
}

/// 列目录。
pub(crate) async fn list(drive: &CtfileDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let (folder_id, p) = resolve_dir_id(drive, path).await?;
    let ws = workspace_id(drive).await?;
    let items = browse_all(drive, ws, &folder_id, "").await?;
    let mut out = Vec::with_capacity(items.len());
    for it in &items {
        let e = map_item(it, &p);
        drive.cache_put_entry(&e);
        out.push(e);
    }
    Ok(out)
}

/// stat。
pub(crate) async fn stat(drive: &CtfileDrive, path: &str) -> Result<RemoteEntry> {
    resolve_entry(drive, path).await
}

/// 递归创建目录。
pub(crate) async fn ensure_dir(drive: &CtfileDrive, path: &str) -> Result<RemoteEntry> {
    let p = normalize_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    let ws = workspace_id(drive).await?;
    let mut cur = "/".to_string();
    let mut cur_id = "0".to_string();
    for seg in p.trim_start_matches('/').split('/') {
        let next = join_path(&cur, seg);
        let found = drive
            .api
            .post(
                "/home/file/browse/find-by-path",
                &json!({"workspace_id": ws, "path": next}),
            )
            .await;
        match found {
            Ok(root) => {
                let fid = vstr(root.pointer("/data/folder/fid"));
                if fid.is_empty() {
                    return Err(Error::other(format!("城通路径解析异常：{next}")));
                }
                drive.cache_put(&next, &fid, true);
                cur = next;
                cur_id = fid;
            }
            Err(Error::NotFound(_)) => {
                let created = drive
                    .api
                    .post(
                        "/home/file/manage/create-folder",
                        &json!({"workspace_id": ws, "folder_id": cur_id, "name": seg}),
                    )
                    .await;
                match created {
                    Ok(root) => {
                        let fid = vstr(root.pointer("/data/folder_id"));
                        let fid = fid.trim().to_string();
                        if fid.is_empty() || fid == "0" || !fid_is_dir(&fid) {
                            return Err(Error::server(
                                502,
                                format!("城通创建目录未返回有效 id（{next}）"),
                            ));
                        }
                        drive.cache_put(&next, &fid, true);
                        cur = next;
                        cur_id = fid;
                    }
                    Err(e) => {
                        // 并发/残留：同名目录可能刚被创建，再查一次。
                        if let Ok(root) = drive
                            .api
                            .post(
                                "/home/file/browse/find-by-path",
                                &json!({"workspace_id": ws, "path": next}),
                            )
                            .await
                        {
                            let fid = vstr(root.pointer("/data/folder/fid"));
                            if !fid.is_empty() {
                                drive.cache_put(&next, &fid, true);
                                cur = next;
                                cur_id = fid;
                                continue;
                            }
                        }
                        return Err(e);
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
    let name = p.rsplit('/').next().unwrap_or("").to_string();
    Ok(RemoteEntry {
        id: cur_id,
        name,
        path: p,
        is_dir: true,
        ..Default::default()
    })
}

/// 重命名（同目录改名）。
pub(crate) async fn rename_entry(
    drive: &CtfileDrive,
    path: &str,
    new_name: &str,
) -> Result<RemoteEntry> {
    let p = normalize_path(path);
    if p == "/" {
        return Err(Error::other("不能重命名根目录"));
    }
    let new_name = new_name.trim();
    if new_name.is_empty()
        || new_name.contains('/')
        || new_name.contains('\\')
        || new_name == "."
        || new_name == ".."
    {
        return Err(Error::other("城通重命名失败：名称不合法"));
    }
    let entry = resolve_entry(drive, &p).await?;
    if entry.id.is_empty() || entry.id == "0" {
        return Err(Error::other("城通重命名失败：缺少条目 id"));
    }
    let ws = workspace_id(drive).await?;
    drive
        .api
        .post(
            "/home/file/manage/rename",
            &json!({"workspace_id": ws, "id": entry.id, "name": new_name}),
        )
        .await?;
    drive.clear_cache();
    let (parent, _) = split_parent(&p);
    Ok(RemoteEntry {
        id: entry.id,
        name: new_name.to_string(),
        path: join_path(&parent, new_name),
        is_dir: entry.is_dir,
        size: entry.size,
        modified: entry.modified,
        created: entry.created,
        thumbnail: entry.thumbnail,
        raw: entry.raw,
    })
}

/// 后台任务结果。
struct BulkOutcome {
    completed: bool,
    ok: u64,
    skipped: u64,
    errors: Vec<String>,
    estimated: u64,
}

fn collect_errors(d: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = d.get("errors").and_then(Value::as_array) {
        for e in arr {
            let m = {
                let a = vstr(e.get("message"));
                if a.is_empty() {
                    vstr(e.get("msg"))
                } else {
                    a
                }
            };
            if !m.is_empty() {
                out.push(m);
            } else if let Some(s) = e.as_str() {
                out.push(s.to_string());
            }
        }
    }
    out
}

/// 轮询后台任务到结束（最多约 15 秒）。
async fn wait_bulk(drive: &CtfileDrive, job_id: &str) -> Result<BulkOutcome> {
    let mut last = String::new();
    for _ in 0..60 {
        let root = drive
            .api
            .post("/home/file/bulk/status", &json!({"job_id": job_id}))
            .await?;
        let d = root.get("data").cloned().unwrap_or(Value::Null);
        let st = {
            let a = vstr(d.get("operation_status"));
            if a.is_empty() {
                vstr(d.get("status"))
            } else {
                a
            }
        }
        .to_ascii_lowercase();
        last = st.clone();
        let estimated = vuint(d.get("estimated_items"));
        match st.as_str() {
            "completed" => {
                let processed = vuint(d.get("processed"));
                let ok = if processed > 0 { processed } else { estimated };
                return Ok(BulkOutcome {
                    completed: true,
                    ok,
                    skipped: vuint(d.get("skipped")) + vuint(d.get("skipped_locked")),
                    errors: collect_errors(&d),
                    estimated,
                });
            }
            "failed" | "cancelled" | "canceled" | "needs_review" => {
                let errors = collect_errors(&d);
                return Ok(BulkOutcome {
                    completed: false,
                    ok: vuint(d.get("processed")),
                    skipped: vuint(d.get("skipped")) + vuint(d.get("skipped_locked")),
                    errors: if errors.is_empty() {
                        vec![format!("城通后台任务失败（状态：{st}）")]
                    } else {
                        errors
                    },
                    estimated,
                });
            }
            _ => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
    Err(Error::network(format!(
        "城通后台任务等待超时（job_id={job_id}，最后状态：{last}）"
    )))
}

/// 把一个写操作的响应合并进 [`OpReport`]（同步完成 or 后台 job）。
async fn merge_write_report(
    drive: &CtfileDrive,
    rep: &mut OpReport,
    root: &Value,
    total: usize,
) -> Result<()> {
    let data = root.get("data").cloned().unwrap_or(Value::Null);
    let job_id = vstr(data.get("job_id"));
    if job_id.is_empty() {
        // 同步成功
        rep.ok += total;
        return Ok(());
    }
    let outcome = wait_bulk(drive, &job_id).await?;
    let ok = outcome.ok.min(total as u64) as usize;
    rep.ok += ok;
    let mut failed = total.saturating_sub(ok);
    if !outcome.completed {
        failed = total.max(outcome.estimated as usize).saturating_sub(ok);
        rep.failed += failed.max(1);
        if outcome.errors.is_empty() {
            rep.errors.push("城通后台任务失败".to_string());
        } else {
            rep.errors.extend(outcome.errors);
        }
        return Ok(());
    }
    let skipped = outcome.skipped.max(outcome.errors.len() as u64);
    if failed == 0 && skipped > 0 {
        failed = skipped.min(total as u64) as usize;
    }
    rep.failed += failed;
    if !outcome.errors.is_empty() {
        rep.errors.extend(outcome.errors);
    } else if failed > 0 {
        rep.errors.push(format!("城通提示：{} 项被跳过/失败", failed));
    }
    Ok(())
}

/// 批量删除（进入回收站）。
pub(crate) async fn delete_entries(drive: &CtfileDrive, paths: &[String]) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let mut ids: Vec<String> = Vec::new();
    for p in paths {
        let n = normalize_path(p);
        if n == "/" {
            rep.fail("不能删除根目录 /");
            continue;
        }
        match resolve_entry(drive, &n).await {
            Ok(e) if !e.id.is_empty() && e.id != "0" => ids.push(e.id),
            Ok(_) => rep.fail(format!("{n}：缺少条目 id")),
            Err(e) => rep.fail(format!("{n}：{e}")),
        }
    }
    if ids.is_empty() {
        return Ok(rep);
    }
    let ws = workspace_id(drive).await?;
    for chunk in ids.chunks(100) {
        let root = drive
            .api
            .post(
                "/home/file/manage/delete",
                &json!({"workspace_id": ws, "ids": chunk.join(",")}),
            )
            .await?;
        merge_write_report(drive, &mut rep, &root, chunk.len()).await?;
    }
    drive.clear_cache();
    Ok(rep)
}

/// 执行一次写操作（同步或后台 job）并转换成 [`OpReport`]。
pub(crate) async fn run_write_op(
    drive: &CtfileDrive,
    ep: &str,
    body: Value,
    total: usize,
) -> Result<OpReport> {
    let root = drive.api.post(ep, &body).await?;
    let mut rep = OpReport::default();
    merge_write_report(drive, &mut rep, &root, total).await?;
    Ok(rep)
}

/// 批量移动 / 复制到目标目录。
async fn transfer_entries(
    drive: &CtfileDrive,
    paths: &[String],
    dest_dir: &str,
    copy: bool,
) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let dest = normalize_path(dest_dir);
    let (dest_id, _) = resolve_dir_id(drive, &dest).await?;
    let ws = workspace_id(drive).await?;
    let mut ids: Vec<String> = Vec::new();
    for p in paths {
        let n = normalize_path(p);
        if n == "/" {
            rep.fail("不能移动/复制根目录 /");
            continue;
        }
        match resolve_entry(drive, &n).await {
            Ok(e) if !e.id.is_empty() && e.id != "0" => ids.push(e.id),
            Ok(_) => rep.fail(format!("{n}：缺少条目 id")),
            Err(e) => rep.fail(format!("{n}：{e}")),
        }
    }
    if ids.is_empty() {
        return Ok(rep);
    }
    let ep = if copy {
        "/home/file/manage/copy"
    } else {
        "/home/file/manage/move"
    };
    for chunk in ids.chunks(100) {
        let root = drive
            .api
            .post(
                ep,
                &json!({
                    "workspace_id": ws,
                    "ids": chunk.join(","),
                    "target_folder_id": dest_id,
                }),
            )
            .await?;
        merge_write_report(drive, &mut rep, &root, chunk.len()).await?;
    }
    drive.clear_cache();
    Ok(rep)
}

/// 批量移动。
pub(crate) async fn move_entries(
    drive: &CtfileDrive,
    paths: &[String],
    dest_dir: &str,
) -> Result<OpReport> {
    transfer_entries(drive, paths, dest_dir, false).await
}

/// 批量复制（免费账号会被服务端拒绝：`upgrade_required`）。
pub(crate) async fn copy_entries(
    drive: &CtfileDrive,
    paths: &[String],
    dest_dir: &str,
) -> Result<OpReport> {
    transfer_entries(drive, paths, dest_dir, true).await
}

/// 递归构建「文件夹 id → 逻辑路径」映射（用于全盘搜索结果的路径还原）。
async fn folder_path_map(drive: &CtfileDrive, ws: u64) -> Result<HashMap<String, String>> {
    let root = drive
        .api
        .post(
            "/home/file/browse/folder-tree",
            &json!({"workspace_id": ws, "parent_id": "d0", "max_depth": 10}),
        )
        .await?;
    let mut map = HashMap::new();
    let folders = root
        .pointer("/data/folders")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    fn walk(arr: &[Value], parent: &str, map: &mut HashMap<String, String>) {
        for f in arr {
            let fid = vstr(f.get("fid"));
            let name = vstr(f.get("name"));
            if fid.is_empty() || name.is_empty() {
                continue;
            }
            let path = join_path(parent, &name);
            map.insert(fid.clone(), path.clone());
            if let Some(children) = f.get("children").and_then(Value::as_array) {
                walk(children, &path, map);
            }
        }
    }
    walk(&folders, "/", &mut map);
    Ok(map)
}

/// 搜索：根目录 `/` → 工作空间全盘（`location=workspace`）；指定目录 → 该目录直接子项
/// （网页端接口行为：不带 `location` 时 `folder_id` 限定范围、不递归）。
pub(crate) async fn search_entries(
    drive: &CtfileDrive,
    keyword: &str,
    dir: &str,
) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    let dir_path = normalize_path(dir);
    let ws = workspace_id(drive).await?;
    let workspace_wide = dir_path == "/";
    let folder_id = if workspace_wide {
        "0".to_string()
    } else {
        resolve_dir_id(drive, &dir_path).await?.0
    };
    let folder_paths = if workspace_wide {
        folder_path_map(drive, ws).await.unwrap_or_default()
    } else {
        HashMap::new()
    };
    let mut out: Vec<RemoteEntry> = Vec::new();
    let mut start = 0u64;
    let mut guard = 0u32;
    loop {
        let mut body = json!({
            "workspace_id": ws,
            "folder_id": folder_id,
            "orderby": "new",
            "filter": "all",
            "keyword": kw,
            "start": start,
            "pagesize": 100,
        });
        if workspace_wide {
            body["location"] = json!("workspace");
        }
        let root = drive.api.post("/home/file/browse/list", &body).await?;
        let results = root
            .pointer("/data/results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if results.is_empty() {
            break;
        }
        let n = results.len() as u64;
        for it in &results {
            let parent_id = vstr(it.get("folder_id"));
            let parent_path = if workspace_wide {
                folder_paths
                    .get(&parent_id)
                    .cloned()
                    .unwrap_or_else(|| "/".to_string())
            } else {
                dir_path.clone()
            };
            out.push(map_item(it, &parent_path));
        }
        start += n;
        let total = vuint(root.pointer("/data/totalNum"));
        guard += 1;
        if start >= total || n < 100 || guard >= 50 || start > 10_000 {
            break;
        }
    }
    Ok(out)
}

/// 写权限探测：在根目录临时建目录 → 删除 → 彻底清理（只动自己创建的目录）。
pub(crate) async fn write_probe(drive: &CtfileDrive) -> Result<String> {
    use rand::Rng;
    let hex: String = {
        let mut rng = rand::thread_rng();
        (0..6).map(|_| format!("{:x}", rng.gen_range(0..16))).collect()
    };
    let probe_dir = format!("/ctfile_write_probe_{hex}");
    let created = ensure_dir(drive, &probe_dir).await?;
    let ws = workspace_id(drive).await?;
    // 删除（进回收站）
    let del = drive
        .api
        .post(
            "/home/file/manage/delete",
            &json!({"workspace_id": ws, "ids": created.id}),
        )
        .await;
    // 无论删除是否成功，都尝试彻底清理自己创建的目录；绝不触碰其它条目。
    let mut cleaned = false;
    if let Ok(ref del_root) = del {
        // 先等「进回收站」后台任务完成，再彻底删除，避免回收站里还没有该条目。
        let del_job = vstr(del_root.pointer("/data/job_id"));
        let del_ok = if del_job.is_empty() {
            true
        } else {
            wait_bulk(drive, &del_job)
                .await
                .map(|o| o.completed)
                .unwrap_or(false)
        };
        if del_ok {
            if let Ok(root) = drive
                .api
                .post(
                    "/home/file/trash/delete",
                    &json!({"workspace_id": ws, "ids": created.id, "confirm": 1}),
                )
                .await
            {
                let job = vstr(root.pointer("/data/job_id"));
                if job.is_empty() {
                    cleaned = true;
                } else if let Ok(o) = wait_bulk(drive, &job).await {
                    cleaned = o.completed;
                }
            }
        }
    }
    drive.clear_cache();
    if del.is_err() {
        return Err(Error::other(format!(
            "城通写权限探测：目录 {} 已创建但删除失败，请手动清理",
            probe_dir
        )));
    }
    Ok(format!(
        "城通写权限正常：已在根目录创建并删除临时目录 {probe_dir}（彻底清理：{}）",
        if cleaned { "是" } else { "否（请检查回收站）" }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_and_join() {
        assert_eq!(normalize_path(""), "/");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path("a/b/"), "/a/b");
        assert_eq!(normalize_path("//a//b//"), "/a/b");
        assert_eq!(normalize_path("/a/./b"), "/a/b");
        assert_eq!(normalize_path("/a/b/../c"), "/a/c");
        assert_eq!(normalize_path("/../.."), "/");
        assert_eq!(join_path("/", "x"), "/x");
        assert_eq!(join_path("/a", "x"), "/a/x");
        assert_eq!(join_path("/a/", "x"), "/a/x");
        assert_eq!(join_path("/", "a b"), "/a b");
    }

    #[test]
    fn split_parent_cases() {
        assert_eq!(split_parent("/"), ("/".into(), "".into()));
        assert_eq!(split_parent("/a"), ("/".into(), "a".into()));
        assert_eq!(split_parent("/a/b"), ("/a".into(), "b".into()));
        assert_eq!(split_parent("/a/b/"), ("/a".into(), "b".into()));
        assert_eq!(split_parent("a"), ("/".into(), "a".into()));
    }

    #[test]
    fn map_item_folder_and_file() {
        let folder = json!({"fid":"d170380272","name":"probe","ext":"folder","size":0,"date":1798649620,"folder_id":"d0"});
        let e = map_item(&folder, "/");
        assert!(e.is_dir);
        assert_eq!(e.id, "d170380272");
        assert_eq!(e.path, "/probe");
        assert_eq!(e.size, 0);
        assert_eq!(e.modified, Some(1798649620));

        let file = json!({"fid":"f17569924632005","name":"a.txt","ext":"txt","size":1150,"date":1798649637,"imgsrc":"","file_real_name":"x-1150"});
        let e = map_item(&file, "/probe");
        assert!(!e.is_dir);
        assert_eq!(e.id, "f17569924632005");
        assert_eq!(e.path, "/probe/a.txt");
        assert_eq!(e.size, 1150);
        assert!(e.thumbnail.is_none());

        let img = json!({"fid":"f2","name":"p.png","ext":"png","size":97,"date":1,"imgsrc":"https://thumbnails.ctfile.com/pic/x-97"});
        let e = map_item(&img, "/");
        assert!(!e.is_dir);
        assert_eq!(e.thumbnail.as_deref(), Some("https://thumbnails.ctfile.com/pic/x-97"));
    }

    #[test]
    fn map_item_dir_detection_by_ext_or_fid() {
        assert!(map_item(&json!({"fid":"d9","name":"x"}), "/").is_dir);
        assert!(map_item(&json!({"fid":"weird","name":"x","ext":"folder"}), "/").is_dir);
        assert!(!map_item(&json!({"fid":"f9","name":"x","ext":"txt"}), "/").is_dir);
    }

    #[test]
    fn path_cache_ttl_and_clear() {
        let mut c = PathCache::new(Duration::from_secs(60));
        c.put("/a", "d1", true);
        c.put("/a/b.txt", "f2", false);
        assert_eq!(c.get("/a").unwrap().id, "d1");
        assert!(c.get("/a").unwrap().is_dir);
        assert!(!c.get("/a/b.txt").unwrap().is_dir);
        assert!(c.get("/missing").is_none());
        c.clear();
        assert!(c.get("/a").is_none());
    }

    #[test]
    fn path_cache_expires() {
        let mut c = PathCache::new(Duration::from_millis(1));
        c.put("/a", "d1", true);
        std::thread::sleep(Duration::from_millis(10));
        assert!(c.get("/a").is_none());
    }

    #[test]
    fn cache_put_entry_preserves_file_fields() {
        let mut c = PathCache::new(Duration::from_secs(60));
        let e = RemoteEntry {
            id: "f1".into(),
            name: "a.txt".into(),
            path: "/a.txt".into(),
            is_dir: false,
            size: 290,
            modified: Some(1798650000),
            thumbnail: Some("https://thumbnails.ctfile.com/pic/x-1".into()),
            ..Default::default()
        };
        c.put_entry(&e);
        let g = c.get("/a.txt").unwrap();
        assert_eq!(g.id, "f1");
        assert!(!g.is_dir);
        assert_eq!(g.size, 290);
        assert_eq!(g.modified, Some(1798650000));
        assert_eq!(g.thumbnail.as_deref(), Some("https://thumbnails.ctfile.com/pic/x-1"));
        // 目录缓存（put）不携带文件大小
        c.put("/d", "d1", true);
        let d = c.get("/d").unwrap();
        assert!(d.is_dir);
        assert_eq!(d.size, 0);
        assert!(d.modified.is_none());
    }

    #[test]
    fn root_entry_is_root() {
        let r = root_entry();
        assert_eq!(r.id, "0");
        assert_eq!(r.path, "/");
        assert!(r.is_dir);
    }

    #[test]
    fn fid_dir_prefix() {
        assert!(fid_is_dir("d123"));
        assert!(fid_is_dir(" d1 "));
        assert!(!fid_is_dir("f123"));
        assert!(!fid_is_dir("0"));
    }

    #[test]
    fn collect_errors_handles_shapes() {
        let d = json!({"errors": [{"message":"boom"}, {"msg":"bang"}, "plain"]});
        let e = collect_errors(&d);
        assert_eq!(e, vec!["boom".to_string(), "bang".to_string(), "plain".to_string()]);
        assert!(collect_errors(&json!({"errors": []})).is_empty());
        assert!(collect_errors(&json!({})).is_empty());
    }
}
