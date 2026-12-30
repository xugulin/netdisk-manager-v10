//! 路径解析、列目录、建目录、改名、移动/删除。
//!
//! 统一逻辑路径（根 `/`）↔ 微云目录 key（`dir_key`）：
//!
//! * `/` = `DiskUserInfoGet.main_dir_key`（「微云」个人网盘根）；
//! * 根目录的父 key（`ppdir_key`）是 `root_dir_key`（外层「微云」目录，真机抓包与
//!   `LibDirPathGet` 均确认：`/` 的 `pdir_key == root_dir_key`）；
//! * 文件/目录操作需要 `(ppdir_key, pdir_key, dir_key/file_id)`，解析路径时逐级列出目录取得；
//! * 删除（`DiskDirFileBatchDeleteEx`）默认进回收站；彻底删除走回收站清空/清理接口。

use crate::api::{ms_to_secs, vint, vstr};
use crate::WeiyunDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::{Error, Result};

/// 路径缓存：`path → RemoteEntry`（TTL）与 `id → path`（搜索/分类结果反查路径）。
pub(crate) struct PathCache {
    ttl: Duration,
    by_path: HashMap<String, (RemoteEntry, Instant)>,
    path_of_id: HashMap<String, String>,
}

impl PathCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            by_path: HashMap::new(),
            path_of_id: HashMap::new(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.by_path.clear();
        self.path_of_id.clear();
    }

    pub(crate) fn get(&self, path: &str) -> Option<RemoteEntry> {
        let (entry, at) = self.by_path.get(path)?;
        if at.elapsed() <= self.ttl {
            Some(entry.clone())
        } else {
            None
        }
    }

    pub(crate) fn put(&mut self, entry: RemoteEntry) {
        if !entry.path.is_empty() {
            self.by_path
                .insert(entry.path.clone(), (entry.clone(), Instant::now()));
            if !entry.id.is_empty() {
                self.path_of_id.insert(entry.id.clone(), entry.path.clone());
            }
        }
    }

    pub(crate) fn put_id_path(&mut self, id: &str, path: &str) {
        if !id.is_empty() && !path.is_empty() {
            self.path_of_id.insert(id.to_string(), path.to_string());
        }
    }

    pub(crate) fn path_of_id(&self, id: &str) -> Option<String> {
        self.path_of_id.get(id).cloned()
    }
}

/// 规范化逻辑路径：以 `/` 开头，去掉重复斜杠与末尾斜杠；拒绝 `.` / `..`。
pub(crate) fn normalize_path(path: &str) -> Result<String> {
    let raw = path.trim();
    if raw.contains('\0') || raw.contains('\n') {
        return Err(Error::other("路径包含非法字符"));
    }
    let mut segs: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Err(Error::other(format!("路径不支持相对段：{path}")));
        }
        segs.push(seg);
    }
    if segs.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", segs.join("/")))
    }
}

/// 校验单个名称（新建/重命名用）。
pub(crate) fn validate_name(name: &str) -> Result<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(Error::other("名称不能为空"));
    }
    if n == "." || n == ".." {
        return Err(Error::other("名称不能是 . 或 .."));
    }
    if n.contains('/') || n.contains('\\') || n.contains('\0') || n.contains('\n') {
        return Err(Error::other("名称不能包含 / \\ 或控制字符"));
    }
    if n.chars().count() > 200 {
        return Err(Error::other("名称过长（微云上限约 128 字符）"));
    }
    Ok(n.to_string())
}

/// 拼父子路径（父为 `/` 时不产生双斜杠）。
pub(crate) fn join_path(parent: &str, name: &str) -> String {
    let p = parent.trim_end_matches('/');
    if p.is_empty() {
        format!("/{name}")
    } else {
        format!("{p}/{name}")
    }
}

/// 取父路径（`/a/b` → `/a`；`/a` → `/`；`/` → `/`）。
pub(crate) fn parent_path(path: &str) -> String {
    let norm = normalize_path(path).unwrap_or_else(|_| "/".to_string());
    let trimmed = norm.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => trimmed[..i].to_string(),
    }
}

/// 根目录条目（`/` → 个人网盘根 key）。
pub(crate) fn root_entry(root_key: &str) -> RemoteEntry {
    RemoteEntry::dir("微云", "/").with_id(root_key)
}

/// 从文件条目的 `ext_info` 里挑缩略图地址（图片给 `https_url`，视频等给 `thumb_url`）。
pub(crate) fn pick_thumb(item: &Value) -> Option<String> {
    let ext = item.get("ext_info");
    let candidates = [
        ext.and_then(|e| e.get("https_url")),
        ext.and_then(|e| e.get("thumb_url")),
        item.get("https_url"),
        item.get("thumb_url"),
        item.get("abstract_url"),
        ext.and_then(|e| e.get("abstract_url")),
    ];
    for c in candidates.into_iter().flatten() {
        let s = vstr(Some(c));
        if s.starts_with("http://") || s.starts_with("https://") {
            return Some(s);
        }
    }
    None
}

/// 目录条目 → `RemoteEntry`。
pub(crate) fn dir_entry(item: &Value, parent_path: &str) -> RemoteEntry {
    let name = vstr(item.get("dir_name"));
    RemoteEntry {
        id: vstr(item.get("dir_key")),
        path: join_path(parent_path, &name),
        name,
        is_dir: true,
        size: 0,
        modified: ms_to_secs(item.get("dir_mtime")),
        created: ms_to_secs(item.get("dir_ctime")),
        thumbnail: None,
        raw: None,
    }
}

/// 文件条目 → `RemoteEntry`。
pub(crate) fn file_entry(item: &Value, parent_path: &str) -> RemoteEntry {
    let name = vstr(item.get("filename"));
    let size = vint(item.get("file_size")).max(0) as u64;
    RemoteEntry {
        id: vstr(item.get("file_id")),
        path: join_path(parent_path, &name),
        name,
        is_dir: false,
        size,
        modified: ms_to_secs(item.get("file_mtime")),
        created: ms_to_secs(item.get("file_ctime")),
        thumbnail: pick_thumb(item),
        raw: None,
    }
}

/// 目录删除/移动等批量操作里的 `batch_id`（随机会话内唯一即可，服务端仅用于配对回执）。
pub(crate) fn batch_id() -> String {
    format!(
        "{}{}",
        chrono::Utc::now().timestamp_millis(),
        wp_core::util::random_hex(4)
    )
}

/// 确保会话里已有根目录 key（首次使用时调用 `DiskUserInfoGet` 填充）。
pub(crate) async fn ensure_root(drive: &WeiyunDrive) -> Result<(String, String)> {
    let s = drive.api.snapshot();
    if !s.root_key.is_empty() {
        return Ok((s.root_key, s.top_key));
    }
    drive.user_info().await?;
    let s = drive.api.snapshot();
    if s.root_key.is_empty() {
        return Err(Error::other(
            "微云账号信息缺少 main_dir_key，无法定位个人网盘根目录",
        ));
    }
    Ok((s.root_key, s.top_key))
}

/// 列出某目录 key 下的全部原始条目（自动翻页）。
///
/// 返回 `(dir_list, file_list)`，均为服务端原始 JSON 对象。
pub(crate) async fn list_children(
    drive: &WeiyunDrive,
    dir_key: &str,
) -> Result<(Vec<Value>, Vec<Value>)> {
    const PAGE: i64 = 500;
    let mut dirs: Vec<Value> = Vec::new();
    let mut files: Vec<Value> = Vec::new();
    let mut start: i64 = 0;
    for _ in 0..40 {
        let data = drive
            .api
            .post_cmd(
                "weiyunQdisk",
                "DiskDirList",
                crate::api::CMD_DIR_LIST,
                json!({
                    "pdir_key": "",
                    "dir_key": dir_key,
                    "get_type": 0,
                    "start": start,
                    "count": PAGE,
                    "sort_field": 2,
                    "reverse_order": false,
                    "get_abstract_url": true,
                    "get_dir_detail_info": true,
                }),
            )
            .await?;
        let d = data
            .get("dir_list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let f = data
            .get("file_list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let got = d.len() + f.len();
        let finish = data
            .get("finish_flag")
            .and_then(Value::as_bool)
            .unwrap_or(got < PAGE as usize);
        dirs.extend(d);
        files.extend(f);
        if finish || got == 0 || got < PAGE as usize {
            break;
        }
        start += got as i64;
    }
    Ok((dirs, files))
}

/// 解析路径并同时返回操作所需的父级 key：`(entry, pdir_key, ppdir_key)`。
///
/// * 对 `/`：`pdir_key = root_dir_key`（外层「微云」），`ppdir_key = ""`；
/// * 对 `/a/b`：`pdir_key` = `b` 所在目录 `a` 的 key，`ppdir_key` = `a` 的父目录 key；
/// * 对根下条目 `/a`：`pdir_key = main_dir_key`，`ppdir_key = root_dir_key`。
pub(crate) async fn resolve_ctx(
    drive: &WeiyunDrive,
    path: &str,
) -> Result<(RemoteEntry, String, String)> {
    let norm = normalize_path(path)?;
    let (root_key, top_key) = ensure_root(drive).await?;
    if norm == "/" {
        return Ok((root_entry(&root_key), top_key, String::new()));
    }
    let segs: Vec<&str> = norm[1..].split('/').collect();
    let last = segs.len() - 1;
    let mut cur_key = root_key.clone();
    let mut cur_parent = top_key.clone();
    let mut cur_path = String::new();
    for (i, seg) in segs.iter().enumerate() {
        let (dirs, files) = list_children(drive, &cur_key).await?;
        if let Some(d) = dirs.iter().find(|d| vstr(d.get("dir_name")) == *seg) {
            let id = vstr(d.get("dir_key"));
            if id.is_empty() {
                return Err(Error::server(
                    0,
                    format!("微云目录条目缺少 dir_key：{norm}"),
                ));
            }
            if i == last {
                return Ok((dir_entry(d, &cur_path), cur_key, cur_parent));
            }
            cur_parent = cur_key;
            cur_key = id;
            cur_path = join_path(&cur_path, seg);
            continue;
        }
        if let Some(f) = files.iter().find(|f| vstr(f.get("filename")) == *seg) {
            if i == last {
                return Ok((file_entry(f, &cur_path), cur_key, cur_parent));
            }
            return Err(Error::other(format!(
                "路径 {norm} 中的「{seg}」是文件，不能继续作为目录解析"
            )));
        }
        return Err(Error::not_found(format!(
            "腾讯微云不存在：{norm}（缺少「{seg}」）"
        )));
    }
    Err(Error::not_found(format!("腾讯微云不存在：{norm}")))
}

/// 解析路径（带缓存，用于 stat / 读取类操作）。
pub(crate) async fn resolve(drive: &WeiyunDrive, path: &str) -> Result<RemoteEntry> {
    let norm = normalize_path(path)?;
    if let Some(e) = drive.cache.lock().unwrap_or_else(|e| e.into_inner()).get(&norm) {
        return Ok(e);
    }
    let (entry, _, _) = resolve_ctx(drive, &norm).await?;
    drive
        .cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(entry.clone());
    Ok(entry)
}

/// 列目录。
pub(crate) async fn list(drive: &WeiyunDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let norm = normalize_path(path)?;
    let entry = resolve(drive, &norm).await?;
    if !entry.is_dir {
        return Err(Error::other(format!(
            "腾讯微云：{} 是文件，不是目录",
            entry.path
        )));
    }
    let (dirs, files) = list_children(drive, &entry.id).await?;
    let mut out: Vec<RemoteEntry> = Vec::with_capacity(dirs.len() + files.len());
    for d in &dirs {
        let e = dir_entry(d, &norm);
        if !e.name.is_empty() {
            drive
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(e.clone());
            out.push(e);
        }
    }
    for f in &files {
        let e = file_entry(f, &norm);
        if !e.name.is_empty() {
            drive
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(e.clone());
            out.push(e);
        }
    }
    Ok(out)
}

/// 递归创建目录（逐级解析/创建），返回最终目录条目。
pub(crate) async fn ensure_dir(drive: &WeiyunDrive, path: &str) -> Result<RemoteEntry> {
    let norm = normalize_path(path)?;
    let (root_key, top_key) = ensure_root(drive).await?;
    if norm == "/" {
        return Ok(root_entry(&root_key));
    }
    let segs: Vec<&str> = norm[1..].split('/').collect();
    let mut cur_key = root_key.clone();
    let mut cur_parent = top_key.clone();
    let mut cur_path = String::new();
    for seg in &segs {
        validate_name(seg)?;
        let (dirs, files) = list_children(drive, &cur_key).await?;
        if let Some(d) = dirs.iter().find(|d| vstr(d.get("dir_name")) == *seg) {
            let id = vstr(d.get("dir_key"));
            if id.is_empty() {
                return Err(Error::server(0, "微云目录条目缺少 dir_key"));
            }
            cur_parent = cur_key;
            cur_key = id;
            cur_path = join_path(&cur_path, seg);
            continue;
        }
        if files.iter().any(|f| vstr(f.get("filename")) == *seg) {
            return Err(Error::other(format!(
                "腾讯微云：{} 已是文件，无法创建同名目录",
                join_path(&cur_path, seg)
            )));
        }
        let resp = drive
            .api
            .post_cmd(
                "weiyunQdiskClient",
                "DiskDirCreate",
                crate::api::CMD_DIR_CREATE,
                json!({
                    "pdir_key": cur_key,
                    "ppdir_key": cur_parent,
                    "dir_name": seg,
                    "file_exist_option": 2,
                    "create_type": 1,
                }),
            )
            .await?;
        let mut id = vstr(resp.get("dir_key"));
        if id.is_empty() {
            // 兜底：服务端偶尔不回 dir_key，重新列一次目录按名字找。
            let (dirs2, _) = list_children(drive, &cur_key).await?;
            if let Some(d) = dirs2.iter().find(|d| vstr(d.get("dir_name")) == *seg) {
                id = vstr(d.get("dir_key"));
            }
        }
        if id.is_empty() {
            return Err(Error::other(format!(
                "微云创建目录失败：{}（未返回 dir_key）",
                join_path(&cur_path, seg)
            )));
        }
        cur_parent = cur_key;
        cur_key = id;
        cur_path = join_path(&cur_path, seg);
    }
    drive.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let (entry, _, _) = resolve_ctx(drive, &norm).await?;
    Ok(entry)
}

/// 批量删除（进回收站）。逐项解析路径，解析失败的条目计入失败，不阻塞其它条目。
pub(crate) async fn delete(drive: &WeiyunDrive, paths: &[String]) -> Result<OpReport> {
    if paths.is_empty() {
        return Err(Error::other("没有要删除的条目"));
    }
    let mut report = OpReport::default();
    let mut groups: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
    let mut pending_dirs: Vec<Value> = Vec::new();
    let mut pending_files: Vec<Value> = Vec::new();
    for p in paths {
        match resolve_ctx(drive, p).await {
            Ok((entry, pdir, ppdir)) => {
                if entry.path == "/" {
                    report.fail("不能删除根目录 /");
                    continue;
                }
                let bid = batch_id();
                if entry.is_dir {
                    pending_dirs.push(json!({
                        "ppdir_key": ppdir,
                        "pdir_key": pdir,
                        "dir_key": entry.id,
                        "dir_name": entry.name,
                        "batch_id": bid,
                    }));
                } else {
                    pending_files.push(json!({
                        "ppdir_key": ppdir,
                        "pdir_key": pdir,
                        "file_id": entry.id,
                        "filename": entry.name,
                        "batch_id": bid,
                    }));
                }
            }
            Err(e) => report.fail(format!("{p}：{e}")),
        }
    }
    // 按批（40 项）提交，避免单次请求过大
    const CHUNK: usize = 40;
    let mut idx = 0;
    loop {
        let dirs: Vec<Value> = pending_dirs.iter().skip(idx).take(CHUNK).cloned().collect();
        let files: Vec<Value> = pending_files.iter().skip(idx).take(CHUNK).cloned().collect();
        if dirs.is_empty() && files.is_empty() {
            break;
        }
        groups.push((dirs, files));
        idx += CHUNK;
    }
    for (dirs, files) in groups {
        let dir_names: Vec<(String, String)> = dirs
            .iter()
            .map(|d| (vstr(d.get("dir_name")), vstr(d.get("dir_key"))))
            .collect();
        let file_names: Vec<(String, String)> = files
            .iter()
            .map(|f| (vstr(f.get("filename")), vstr(f.get("file_id"))))
            .collect();
        let resp = drive
            .api
            .post_cmd(
                "weiyunQdiskClient",
                "DiskDirFileBatchDeleteEx",
                crate::api::CMD_BATCH_DELETE,
                json!({"dir_list": dirs, "file_list": files}),
            )
            .await;
        match resp {
            Ok(data) => {
                let mut count = 0usize;
                for arr_key in ["dir_list", "file_list"] {
                    if let Some(arr) = data.get(arr_key).and_then(Value::as_array) {
                        for it in arr {
                            count += 1;
                            let name = if arr_key == "dir_list" {
                                vstr(it.get("dir_name"))
                            } else {
                                vstr(it.get("filename"))
                            };
                            let code = vint(it.get("retcode"));
                            let label = if name.is_empty() {
                                vstr(it.get("dir_key"))
                                    + &vstr(it.get("file_id"))
                            } else {
                                name
                            };
                            if code == 0 {
                                report.success();
                            } else {
                                report.fail(format!(
                                    "{label}：{}",
                                    vstr(it.get("retmsg")).if_empty(code.to_string())
                                ));
                            }
                        }
                    }
                }
                let expected = dir_names.len() + file_names.len();
                if count < expected {
                    // 回执不全时，按服务端未报错的项补齐（保守：不重复计 failed）
                    for _ in count..expected {
                        report.success();
                    }
                }
            }
            Err(e) => {
                for (n, _) in dir_names.iter().chain(file_names.iter()) {
                    report.fail(format!("{n}：{e}"));
                }
            }
        }
    }
    drive.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    Ok(report)
}

/// 重命名（文件/目录同入口，仅同目录内改名）。
pub(crate) async fn rename(drive: &WeiyunDrive, path: &str, new_name: &str) -> Result<RemoteEntry> {
    let norm = normalize_path(path)?;
    if norm == "/" {
        return Err(Error::other("不能重命名根目录 /"));
    }
    let new_name = validate_name(new_name)?;
    let (entry, pdir, ppdir) = resolve_ctx(drive, &norm).await?;
    if entry.name == new_name {
        return Ok(entry);
    }
    if entry.is_dir {
        drive
            .api
            .post_cmd(
                "weiyunQdiskClient",
                "DiskDirAttrModify",
                crate::api::CMD_DIR_ATTR_MODIFY,
                json!({
                    "pdir_key": pdir,
                    "ppdir_key": ppdir,
                    "dir_key": entry.id,
                    "src_dir_name": entry.name,
                    "dst_dir_name": new_name,
                }),
            )
            .await?;
    } else {
        drive
            .api
            .post_cmd(
                "weiyunQdiskClient",
                "DiskFileRename",
                crate::api::CMD_FILE_RENAME,
                json!({
                    "pdir_key": pdir,
                    "ppdir_key": ppdir,
                    "file_id": entry.id,
                    "src_filename": entry.name,
                    "filename": new_name,
                }),
            )
            .await?;
    }
    drive.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let new_path = join_path(&parent_path(&norm), &new_name);
    match resolve(drive, &new_path).await {
        Ok(mut e) => {
            // 保留旧元数据兜底（服务端索引偶有延迟）
            if e.id.is_empty() {
                e.id = entry.id.clone();
            }
            Ok(e)
        }
        Err(_) => {
            let mut e = entry;
            e.name = new_name.clone();
            e.path = new_path;
            Ok(e)
        }
    }
}

/// 批量移动（同盘内移动；复制不支持 —— 见 `copy_entries`）。
pub(crate) async fn move_entries(
    drive: &WeiyunDrive,
    paths: &[String],
    dest_dir: &str,
) -> Result<OpReport> {
    if paths.is_empty() {
        return Err(Error::other("没有要移动的条目"));
    }
    let dest_norm = normalize_path(dest_dir)?;
    let (dest_entry, dst_parent, _) = resolve_ctx(drive, &dest_norm).await?;
    if !dest_entry.is_dir {
        return Err(Error::other(format!(
            "移动目标不是目录：{dest_norm}"
        )));
    }
    let dst_dir_key = dest_entry.id.clone();
    let mut report = OpReport::default();
    // 按源父目录分组（同一请求要求 src_pdir_key/src_ppdir_key 一致）
    let mut groups: Vec<(String, String, Vec<Value>, Vec<Value>)> = Vec::new();
    for p in paths {
        match resolve_ctx(drive, p).await {
            Ok((entry, src_pdir, src_ppdir)) => {
                if entry.path == "/" {
                    report.fail("不能移动根目录 /");
                    continue;
                }
                if entry.path == dest_norm {
                    report.fail(format!("{}：目标目录与源相同", entry.path));
                    continue;
                }
                let bid = batch_id();
                let idx = groups
                    .iter()
                    .position(|(pd, ppd, _, _)| *pd == src_pdir && *ppd == src_ppdir);
                let g = if let Some(i) = idx {
                    &mut groups[i]
                } else {
                    groups.push((src_pdir.clone(), src_ppdir.clone(), Vec::new(), Vec::new()));
                    groups.last_mut().unwrap()
                };
                if entry.is_dir {
                    g.3.push(json!({
                        "ppdir_key": src_ppdir,
                        "pdir_key": src_pdir,
                        "dir_key": entry.id,
                        "dir_name": entry.name,
                        "batch_id": bid,
                    }));
                } else {
                    g.2.push(json!({
                        "ppdir_key": src_ppdir,
                        "pdir_key": src_pdir,
                        "file_id": entry.id,
                        "filename": entry.name,
                        "batch_id": bid,
                    }));
                }
            }
            Err(e) => report.fail(format!("{p}：{e}")),
        }
    }
    for (src_pdir, src_ppdir, files, dirs) in groups {
        let names: Vec<String> = dirs
            .iter()
            .map(|d| vstr(d.get("dir_name")))
            .chain(files.iter().map(|f| vstr(f.get("filename"))))
            .collect();
        let resp = drive
            .api
            .post_cmd(
                "weiyunQdiskClient",
                "DiskDirFileBatchMove",
                crate::api::CMD_BATCH_MOVE,
                json!({
                    "src_pdir_key": src_pdir,
                    "src_ppdir_key": src_ppdir,
                    "dst_pdir_key": dst_dir_key,
                    "dst_ppdir_key": dst_parent,
                    "dir_list": dirs,
                    "file_list": files,
                }),
            )
            .await;
        match resp {
            Ok(data) => {
                let mut count = 0usize;
                let mut seen_names: Vec<String> = Vec::new();
                for arr_key in ["dir_list", "file_list"] {
                    if let Some(arr) = data.get(arr_key).and_then(Value::as_array) {
                        for it in arr {
                            count += 1;
                            let name = if arr_key == "dir_list" {
                                vstr(it.get("dir_name"))
                            } else {
                                vstr(it.get("filename"))
                            };
                            let code = vint(it.get("retcode"));
                            if !name.is_empty() {
                                seen_names.push(name.clone());
                            }
                            if code == 0 {
                                report.success();
                            } else {
                                report.fail(format!(
                                    "{name}：{}",
                                    vstr(it.get("retmsg")).if_empty(code.to_string())
                                ));
                            }
                        }
                    }
                }
                if count < names.len() {
                    // 回执缺项：按剩余未出现名字补记成功（服务端成功时不回全量）
                    for n in names.iter().filter(|n| !seen_names.contains(n)) {
                        let _ = n;
                        report.success();
                    }
                }
            }
            Err(e) => {
                for n in &names {
                    report.fail(format!("{n}：{e}"));
                }
            }
        }
    }
    drive.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    Ok(report)
}

/// 微云网页端对**本人网盘文件**没有可用的复制接口。
///
/// 网页 bundle 里唯一的 copy 调用是
/// `weiyunTeamDirFileCopy/WeiyunTeamDirFileCopyFromWeiyun`（cmd 255000，用于团队/
/// 跨账号转存）；真机对自有文件调用返回 `190045 网络失败，请稍后尝试`，因此这里如实返回
/// `Unsupported`，不伪造能力。
pub(crate) fn copy_unsupported() -> Error {
    Error::unsupported(
        "腾讯微云网页端不支持把本人网盘文件复制到其它目录（唯一 copy 接口 WeiyunTeamDirFileCopyFromWeiyun 实测对自有文件返回 190045）；请改用「移动」，或下载后重新上传",
    )
}

/// 小工具：`Option<String>` 为空时的兜底（避免额外依赖）。
trait IfEmpty {
    fn if_empty(self, fallback: impl Into<String>) -> String;
}

impl IfEmpty for String {
    fn if_empty(self, fallback: impl Into<String>) -> String {
        if self.trim().is_empty() {
            fallback.into()
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_path_cases() {
        assert_eq!(normalize_path("").unwrap(), "/");
        assert_eq!(normalize_path("/").unwrap(), "/");
        assert_eq!(normalize_path("///").unwrap(), "/");
        assert_eq!(normalize_path("/a/b").unwrap(), "/a/b");
        assert_eq!(normalize_path("a/b/").unwrap(), "/a/b");
        assert_eq!(normalize_path("/a//b/").unwrap(), "/a/b");
        assert_eq!(normalize_path(" /a/b ").unwrap(), "/a/b");
    }

    #[test]
    fn normalize_path_rejects_relative_segments() {
        assert!(normalize_path("/a/../b").is_err());
        assert!(normalize_path("..").is_err());
        assert!(normalize_path(".").is_err());
        assert!(normalize_path("/a/\0/b").is_err());
    }

    #[test]
    fn join_and_parent_paths() {
        assert_eq!(join_path("/", "a"), "/a");
        assert_eq!(join_path("/a", "b"), "/a/b");
        assert_eq!(join_path("/a/", "b"), "/a/b");
        assert_eq!(parent_path("/a/b"), "/a");
        assert_eq!(parent_path("/a"), "/");
        assert_eq!(parent_path("/"), "/");
        assert_eq!(parent_path("/a/b/c"), "/a/b");
    }

    #[test]
    fn validate_name_rules() {
        assert_eq!(validate_name(" 正常名.txt ").unwrap(), "正常名.txt");
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name("a/b").is_err());
        assert!(validate_name("a\\b").is_err());
        assert!(validate_name(".").is_err());
        assert!(validate_name("..").is_err());
        assert!(validate_name("a\nb").is_err());
        assert!(validate_name(&"x".repeat(201)).is_err());
        assert!(validate_name(&"x".repeat(128)).is_ok());
    }

    #[test]
    fn root_entry_uses_root_key() {
        let e = root_entry("RKEY");
        assert_eq!(e.name, "微云");
        assert_eq!(e.path, "/");
        assert_eq!(e.id, "RKEY");
        assert!(e.is_dir);
        assert_eq!(e.size, 0);
    }

    #[test]
    fn dir_entry_mapping() {
        let item = json!({
            "dir_key": "DK1", "dir_name": "照片",
            "dir_ctime": 1449328459313i64, "dir_mtime": 1759252169478i64
        });
        let e = dir_entry(&item, "/");
        assert_eq!(e.id, "DK1");
        assert_eq!(e.name, "照片");
        assert_eq!(e.path, "/照片");
        assert!(e.is_dir);
        assert_eq!(e.created, Some(1449328459));
        assert_eq!(e.modified, Some(1759252169));
        assert!(e.thumbnail.is_none());
    }

    #[test]
    fn file_entry_mapping() {
        let item = json!({
            "file_id": "F1", "filename": "a.bin", "file_size": 12345,
            "file_ctime": 1724875528049i64, "file_mtime": 1724875528049i64,
            "ext_info": {"thumb_url": "http://pic.example/x.jpg"}
        });
        let e = file_entry(&item, "/dir");
        assert_eq!(e.id, "F1");
        assert_eq!(e.name, "a.bin");
        assert_eq!(e.path, "/dir/a.bin");
        assert!(!e.is_dir);
        assert_eq!(e.size, 12345);
        assert_eq!(e.created, Some(1724875528));
        assert_eq!(e.thumbnail.as_deref(), Some("http://pic.example/x.jpg"));
    }

    #[test]
    fn file_entry_handles_missing_fields() {
        let e = file_entry(&json!({}), "/");
        assert_eq!(e.id, "");
        assert_eq!(e.name, "");
        assert_eq!(e.size, 0);
        assert_eq!(e.modified, None);
        assert!(e.thumbnail.is_none());
    }

    #[test]
    fn pick_thumb_prefers_https_url() {
        let item = json!({"ext_info": {
            "https_url": "https://cdn/x.jpg",
            "thumb_url": "http://cdn/x.jpg"
        }});
        assert_eq!(pick_thumb(&item).as_deref(), Some("https://cdn/x.jpg"));
        let item = json!({"ext_info": {"thumb_url": "http://cdn/y.mp4.jpg"}});
        assert_eq!(pick_thumb(&item).as_deref(), Some("http://cdn/y.mp4.jpg"));
        assert_eq!(pick_thumb(&json!({"ext_info": {"thumb_url": ""}})), None);
        assert_eq!(pick_thumb(&json!({"ext_info": {"thumb_url": "not-a-url"}})), None);
        assert_eq!(pick_thumb(&json!({})), None);
    }

    #[test]
    fn path_cache_ttl_and_id_map() {
        let mut c = PathCache::new(Duration::from_secs(60));
        let e = RemoteEntry::file("a.bin", "/a.bin", 10).with_id("F1");
        c.put(e.clone());
        assert_eq!(c.get("/a.bin").unwrap().name, "a.bin");
        assert_eq!(c.path_of_id("F1").as_deref(), Some("/a.bin"));
        c.put_id_path("D9", "/d9");
        assert_eq!(c.path_of_id("D9").as_deref(), Some("/d9"));
        // 空 id / 空 path 不写映射
        c.put(RemoteEntry::default());
        c.put_id_path("", "/x");
        assert_eq!(c.path_of_id(""), None);
        c.clear();
        assert!(c.get("/a.bin").is_none());
        assert!(c.path_of_id("F1").is_none());
    }

    #[test]
    fn path_cache_expires() {
        let mut c = PathCache::new(Duration::from_millis(1));
        c.put(RemoteEntry::dir("d", "/d").with_id("D"));
        std::thread::sleep(Duration::from_millis(5));
        assert!(c.get("/d").is_none());
        // id → path 不过期（搜索结果反查路径仍可用）
        assert_eq!(c.path_of_id("D").as_deref(), Some("/d"));
    }

    #[test]
    fn batch_id_is_unique_ish() {
        let a = batch_id();
        let b = batch_id();
        assert!(a.len() >= 15, "batch_id={a}");
        assert_ne!(a, b);
    }

    #[test]
    fn copy_is_unsupported_honest() {
        let e = copy_unsupported();
        assert!(!e.is_auth());
        let s = format!("{e}");
        assert!(s.contains("不支持") || s.contains("复制"));
    }

    #[test]
    fn if_empty_helper() {
        assert_eq!("".to_string().if_empty("x"), "x");
        assert_eq!("  ".to_string().if_empty("x"), "x");
        assert_eq!("a".to_string().if_empty("x"), "a");
    }
}
