//! 123云盘目录/路径/文件管理。
//!
//! * 根目录 `/` 的 `parentFileId` 是 `0`；其余目录用 `FileId`（数字，转字符串保存）；
//! * 列目录：`GET file/list/new?...`，`Next == "-1"` 表示没有下一页；
//! * 路径统一为逻辑路径（`/` 开头），内部逐级列目录按文件名匹配解析（不把 id 当路径）；
//! * 建目录：`POST file/upload_request`（`type: 1, size: 0, etag: "", duplicate: 1`）→
//!   响应 `data.Info.FileId`；
//! * 改名：`POST file/rename {driveId, fileId, fileName, duplicate:1}`；
//! * 移动：`POST file/mod_pid {RequestSource:null, event:"fileMove", fileIdList:[{FileId}],
//!   operatePlace:1, parentFileId}`；
//! * 复制：`POST restful/goapi/v1/file/copy/async {fileList:[...], targetFileId}` →
//!   轮询 `GET restful/goapi/v1/file/copy/task?taskId=...`（`data.status`：0/1 进行中、2 完成）；
//! * 删除：`POST file/trash {driveId:0, event:"intoRecycle", fileTrashInfoList:[{FileId}],
//!   operatePlace:1, operation:true}`（无回收站权益的账号会直接永久删除，这是平台行为）。

use crate::api::{vstr, LOG_TAG};
use crate::Pan123Drive;
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::{Error, Result};

/// 根目录 id。
pub(crate) const ROOT_ID: &str = "0";

/// 查询串编码（保留 `-_.~` 与字母数字，其余按 UTF-8 百分号编码）。
const QS: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'+')
    .add(b'=')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b']')
    .add(b'{')
    .add(b'}')
    .add(b'|')
    .add(b'\\')
    .add(b'^')
    .add(b'`')
    .add(b';')
    .add(b',')
    .add(b'$')
    .add(b':')
    .add(b'/');

pub(crate) fn encode_query(s: &str) -> String {
    utf8_percent_encode(s, QS).to_string()
}

// ───────────────────────── 路径缓存 ─────────────────────────

/// 逻辑路径 ↔ 条目 / id 的小缓存（TTL）。
pub(crate) struct PathCache {
    ttl: Duration,
    entries: HashMap<String, (RemoteEntry, Instant)>,
    id_path: HashMap<String, String>,
}

impl PathCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: HashMap::new(),
            id_path: HashMap::new(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.id_path.clear();
    }

    pub(crate) fn get(&self, path: &str) -> Option<RemoteEntry> {
        let (e, at) = self.entries.get(path)?;
        if at.elapsed() > self.ttl {
            return None;
        }
        Some(e.clone())
    }

    pub(crate) fn put(&mut self, path: &str, entry: RemoteEntry) {
        if !entry.id.is_empty() {
            self.id_path.insert(entry.id.clone(), path.to_string());
        }
        self.entries.insert(path.to_string(), (entry, Instant::now()));
    }

    pub(crate) fn put_id_path(&mut self, id: &str, path: &str) {
        if !id.is_empty() {
            self.id_path.insert(id.to_string(), path.to_string());
        }
    }

    pub(crate) fn path_of_id(&self, id: &str) -> Option<String> {
        self.id_path.get(id).cloned()
    }
}

// ───────────────────────── 路径工具 ─────────────────────────

/// 规范化逻辑路径：`/` 开头、无重复斜杠、除根外无尾斜杠。
pub(crate) fn norm_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for p in path.split('/') {
        let p = p.trim();
        if p.is_empty() || p == "." {
            continue;
        }
        parts.push(p);
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// 拼接父路径与名字。
pub(crate) fn join_path(parent: &str, name: &str) -> String {
    let p = norm_path(parent);
    let n = name.trim_matches('/');
    if n.is_empty() {
        return p;
    }
    if p == "/" {
        format!("/{n}")
    } else {
        format!("{p}/{n}")
    }
}

/// 根目录条目。
pub(crate) fn root_entry() -> RemoteEntry {
    RemoteEntry {
        id: ROOT_ID.to_string(),
        name: "/".to_string(),
        path: "/".to_string(),
        is_dir: true,
        ..Default::default()
    }
}

/// 从响应字段里按多个候选键取原值。
fn pick<'a>(item: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for k in keys {
        if let Some(v) = item.get(*k) {
            if !v.is_null() {
                return Some(v);
            }
        }
    }
    None
}

fn pick_str(item: &Value, keys: &[&str]) -> String {
    vstr(pick(item, keys))
}

fn pick_u64(item: &Value, keys: &[&str]) -> u64 {
    match pick(item, keys) {
        Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

/// 解析时间：`2026-05-04T13:15:55+08:00` / `2026-12-31 00:56:44`（按北京时间）/
/// `2026-12-31T00:56:44.000000000+08:00` / 纯 Unix 秒。
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() || t.starts_with("0001-01-01") || t.starts_with("1970-01-01") {
        return None;
    }
    if let Ok(n) = t.parse::<i64>() {
        if n > 1_000_000_000 {
            return Some(if n > 10_000_000_000 { n / 1000 } else { n });
        }
        return None;
    }
    // 统一去掉小数秒（nanos）再解析
    let mut norm = t.to_string();
    if let Some(dot) = norm.find('.') {
        // 只处理日期里的秒小数：形如 ...:SS.fffffffff[+08:00|Z]
        let rest = &norm[dot + 1..];
        let tz_pos = rest.find(['+', '-', 'Z', 'z']).unwrap_or(rest.len());
        let tail = &rest[tz_pos..];
        let head = &norm[..dot];
        norm = format!("{head}{tail}");
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&norm) {
        return Some(dt.timestamp());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&norm, "%Y-%m-%d %H:%M:%S") {
        // 无时区按北京时间（UTC+8）
        return Some(dt.and_utc().timestamp() - 8 * 3600);
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&norm, "%Y-%m-%dT%H:%M:%S") {
        return Some(dt.and_utc().timestamp() - 8 * 3600);
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(&norm, "%Y-%m-%d") {
        return Some(d.and_hms_opt(0, 0, 0).map(|x| x.and_utc().timestamp() - 8 * 3600).unwrap_or(0));
    }
    None
}

/// 列表/搜索/回收站条目 → 统一条目。
pub(crate) fn entry_from_item(item: &Value, parent: &str) -> RemoteEntry {
    let name = pick_str(item, &["FileName", "fileName", "name", "Name"]);
    let type_v = pick(item, &["Type", "type", "FileType", "fileType"]);
    let is_dir = match type_v {
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        Some(Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("folder") || s.eq_ignore_ascii_case("dir"),
        _ => false,
    };
    let size = pick_u64(item, &["Size", "size", "FileSize", "fileSize"]);
    let modified = parse_time(&pick_str(item, &["UpdateAt", "updateAt", "updateTime", "UpdateTime"]));
    let created = parse_time(&pick_str(item, &["CreateAt", "createAt", "createTime", "CreateTime"]));
    let thumb = pick_str(item, &["Thumbnail", "thumbnail", "ThumbUrl", "thumbUrl"]);
    RemoteEntry {
        id: pick_str(item, &["FileId", "fileId", "id", "ID"]),
        name: name.clone(),
        path: if name.is_empty() {
            String::new()
        } else {
            join_path(parent, &name)
        },
        is_dir,
        size,
        modified,
        created,
        thumbnail: if thumb.trim().is_empty() { None } else { Some(thumb) },
        raw: Some(item.clone()),
    }
}

// ───────────────────────── 请求体构造（可单测） ─────────────────────────

/// 列目录/搜索/回收站共用的 `file/list/new` 查询串。
///
/// 参数顺序与真机抓包一致（`dykey` 签名覆盖「路径+查询串」，顺序需稳定）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_list_query(
    parent_id: &str,
    next: &str,
    page: u32,
    keyword: &str,
    trashed: bool,
    event: &str,
    is_search: bool,
) -> String {
    format!(
        "file/list/new?driveId=0&limit=100&next={next}&orderBy=update_time&orderDirection=desc&parentFileId={parent_id}&trashed={trashed}&SearchData={kw}&Page={page}&OnlyLookAbnormalFile=0&event={event}&operateType=1&inDirectSpace=false&fileCategory=0&isSearchOrder={is_search}&fileTypes%5B%5D=0",
        kw = encode_query(keyword),
    )
}

/// 建目录请求体。
pub(crate) fn build_create_dir_body(parent_id: &str, name: &str) -> Value {
    json!({
        "driveId": 0,
        "etag": "",
        "size": 0,
        "type": 1,
        "duplicate": 1,
        "RequestSource": null,
        "fileName": name,
        "parentFileId": parse_id(parent_id),
    })
}

/// 把字符串 id 还原成数字（非数字回退 0）。
pub(crate) fn parse_id(id: &str) -> Value {
    match id.trim().parse::<i64>() {
        Ok(n) => json!(n),
        Err(_) => json!(0),
    }
}

/// 删除进回收站（`operation: true`）/ 从回收站恢复（`operation: false`）请求体。
pub(crate) fn build_trash_body(ids: &[String], operation: bool, event: &str) -> Value {
    let list: Vec<Value> = ids
        .iter()
        .map(|id| json!({"FileId": parse_id(id)}))
        .collect();
    json!({
        "RequestSource": null,
        "driveId": 0,
        "event": event,
        "fileTrashInfoList": list,
        "operatePlace": 1,
        "operation": operation,
    })
}

/// 移动请求体（`file/mod_pid`）。
pub(crate) fn build_move_body(ids: &[String], dest_id: &str, event: &str) -> Value {
    let list: Vec<Value> = ids.iter().map(|id| json!({"FileId": parse_id(id)})).collect();
    json!({
        "RequestSource": null,
        "event": event,
        "fileIdList": list,
        "operatePlace": 1,
        "parentFileId": parse_id(dest_id),
    })
}

/// 复制请求体（`restful/goapi/v1/file/copy/async`）。
pub(crate) fn build_copy_body(entries: &[RemoteEntry], dest_id: &str) -> Value {
    let file_list: Vec<Value> = entries
        .iter()
        .map(|e| {
            let raw = e.raw.as_ref();
            let etag = raw
                .map(|r| pick_str(r, &["Etag", "etag"]))
                .unwrap_or_default();
            let parent_id = raw
                .map(|r| pick_str(r, &["ParentFileId", "parentFileId"]))
                .unwrap_or_default();
            let type_num = if e.is_dir { 1 } else { 0 };
            json!({
                "fileId": parse_id(&e.id),
                "type": type_num,
                "size": e.size,
                "etag": etag,
                "fileName": e.name,
                "parentFileId": parse_id(&parent_id),
                "driveId": 0,
            })
        })
        .collect();
    json!({
        "fileList": file_list,
        "targetFileId": parse_id(dest_id),
    })
}

/// 复制任务是否完成：`status == 2` 完成；0/1 进行中；其它失败。
pub(crate) fn copy_status_of(data: &Value) -> (i64, String) {
    let st = data.get("status").and_then(Value::as_i64).unwrap_or(2);
    let reason = vstr(data.get("reason"));
    (st, reason)
}

// ───────────────────────── 列目录 / 解析 ─────────────────────────

/// 拉取某目录的全部子项（自动翻页）。
pub(crate) async fn list_children(
    drive: &Pan123Drive,
    dir_id: &str,
    dir_path: &str,
) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    let mut next = "0".to_string();
    let mut page = 1u32;
    for _ in 0..200 {
        let q = build_list_query(dir_id, &next, page, "", false, "homeListFile", false);
        let data = drive.api.get(&q).await?;
        let items = data
            .get("InfoList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let e = entry_from_item(it, dir_path);
            if !e.name.is_empty() {
                out.push(e);
            }
        }
        let nxt = vstr(data.get("Next"));
        if empty || nxt.is_empty() || nxt == "-1" || nxt == next {
            break;
        }
        next = nxt;
        page += 1;
    }
    Ok(out)
}

/// 列目录。
pub(crate) async fn list(drive: &Pan123Drive, path: &str) -> Result<Vec<RemoteEntry>> {
    let p = norm_path(path);
    let dir = resolve(drive, &p).await?;
    if !dir.is_dir {
        return Err(Error::other(format!("123云盘：{p} 不是目录")));
    }
    let children = list_children(drive, &dir.id, &dir.path).await?;
    for e in &children {
        drive.cache_put(&e.path, e.clone());
        drive.cache_put_id_path(&e.id, &e.path);
    }
    Ok(children)
}

/// 解析路径 → 条目（逐级列目录按名称匹配）。
pub(crate) async fn resolve(drive: &Pan123Drive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Some(e) = drive.cache_get(&p) {
        return Ok(e);
    }
    let comps: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    let mut parent_id = ROOT_ID.to_string();
    let mut parent_path = "/".to_string();
    let mut cur = root_entry();
    for comp in comps {
        let path_here = join_path(&parent_path, comp);
        if let Some(e) = drive.cache_get(&path_here) {
            parent_id = e.id.clone();
            parent_path = e.path.clone();
            cur = e;
            continue;
        }
        let children = list_children(drive, &parent_id, &parent_path).await?;
        let Some(e) = children.into_iter().find(|e| e.name == comp) else {
            return Err(Error::not_found(format!(
                "123云盘不存在：{p}（缺少 {comp}）"
            )));
        };
        drive.cache_put(&e.path, e.clone());
        drive.cache_put_id_path(&e.id, &e.path);
        parent_id = e.id.clone();
        parent_path = e.path.clone();
        cur = e;
    }
    Ok(cur)
}

/// 解析目录 id。
pub(crate) async fn resolve_dir_id(drive: &Pan123Drive, path: &str) -> Result<String> {
    let e = resolve(drive, path).await?;
    if !e.is_dir {
        return Err(Error::other(format!(
            "123云盘：{} 不是目录",
            norm_path(path)
        )));
    }
    Ok(e.id)
}

/// 用 `file/info` 逐级回溯目录 id → 逻辑路径（搜索结果的父目录可能是未列举过的目录）。
pub(crate) async fn dir_path_of_id(drive: &Pan123Drive, id: &str) -> Option<String> {
    if id.trim().is_empty() || id == ROOT_ID {
        return Some("/".to_string());
    }
    if let Some(p) = drive.cache_path_of_id(id) {
        return Some(p);
    }
    let mut chain: Vec<(String, String)> = Vec::new(); // (id, name)
    let mut cur = id.to_string();
    let mut guard = 0;
    while cur != ROOT_ID && guard < 32 {
        guard += 1;
        if let Some(p) = drive.cache_path_of_id(&cur) {
            let mut path = p;
            for (_, name) in chain.iter().rev() {
                path = join_path(&path, name);
            }
            return Some(path);
        }
        let data = drive
            .api
            .post("file/info", &json!({"fileIdList": [{"fileId": parse_id(&cur)}]}))
            .await
            .ok()?;
        let info = data
            .get("infoList")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .cloned()?;
        let name = pick_str(&info, &["FileName", "fileName"]);
        let parent = pick_str(&info, &["ParentFileId", "parentFileId"]);
        let parent = if parent.is_empty() { ROOT_ID.to_string() } else { parent };
        if parent == cur {
            break;
        }
        // 目录自身缓存 id→路径（祖先路径在循环里拼出后回填）
        chain.push((cur.clone(), name));
        cur = parent;
    }
    if cur != ROOT_ID {
        return None;
    }
    let mut path = "/".to_string();
    for (cid, name) in chain.iter().rev() {
        path = join_path(&path, name);
        drive.cache_put_id_path(cid, &path);
    }
    Some(path)
}

// ───────────────────────── 写操作 ─────────────────────────

/// 在指定父目录下新建目录（不检查重名；`ensure_dir` 会先列目录）。
pub(crate) async fn create_dir(
    drive: &Pan123Drive,
    parent_id: &str,
    parent_path: &str,
    name: &str,
) -> Result<RemoteEntry> {
    let body = build_create_dir_body(parent_id, name);
    let data = drive.api.post("file/upload_request", &body).await?;
    let info = data.get("Info").cloned().unwrap_or(Value::Null);
    let fid = pick_str(&info, &["FileId", "fileId"]);
    if fid.is_empty() {
        return Err(Error::other(format!(
            "123云盘创建目录未返回 FileId：{}",
            crate::api::snippet(&data.to_string())
        )));
    }
    let mut e = entry_from_item(&info, parent_path);
    if e.name.is_empty() {
        e.name = name.to_string();
        e.path = join_path(parent_path, name);
    }
    e.id = fid;
    e.is_dir = true;
    e.size = 0;
    drive.cache_put(&e.path, e.clone());
    drive.cache_put_id_path(&e.id, &e.path);
    Ok(e)
}

/// 递归创建目录（逐级；已存在则复用）。
pub(crate) async fn ensure_dir(drive: &Pan123Drive, path: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    if p == "/" {
        return Ok(root_entry());
    }
    if let Some(e) = drive.cache_get(&p) {
        if e.is_dir {
            return Ok(e);
        }
        return Err(Error::other(format!("123云盘：{p} 已存在且不是目录")));
    }
    let comps: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    let mut parent_id = ROOT_ID.to_string();
    let mut parent_path = "/".to_string();
    let mut cur = root_entry();
    for comp in comps {
        let path_here = join_path(&parent_path, comp);
        if let Some(e) = drive.cache_get(&path_here) {
            if !e.is_dir {
                return Err(Error::other(format!("123云盘：{path_here} 已存在且不是目录")));
            }
            parent_id = e.id.clone();
            parent_path = e.path.clone();
            cur = e;
            continue;
        }
        let children = list_children(drive, &parent_id, &parent_path).await?;
        if let Some(e) = children.into_iter().find(|e| e.name == comp) {
            if !e.is_dir {
                return Err(Error::other(format!("123云盘：{path_here} 已存在且不是目录")));
            }
            drive.cache_put(&e.path, e.clone());
            drive.cache_put_id_path(&e.id, &e.path);
            parent_id = e.id.clone();
            parent_path = e.path.clone();
            cur = e;
            continue;
        }
        let e = create_dir(drive, &parent_id, &parent_path, comp).await?;
        parent_id = e.id.clone();
        parent_path = e.path.clone();
        cur = e;
    }
    Ok(cur)
}

/// 重命名（同目录改名）。
pub(crate) async fn rename(drive: &Pan123Drive, path: &str, new_name: &str) -> Result<RemoteEntry> {
    let p = norm_path(path);
    let new_name = new_name.trim();
    if new_name.is_empty() || new_name.contains('/') || new_name == "." || new_name == ".." {
        return Err(Error::other("123云盘：新名称不能为空且不能包含 /"));
    }
    let e = resolve(drive, &p).await?;
    if e.path == "/" {
        return Err(Error::other("123云盘：不能重命名根目录"));
    }
    let body = json!({
        "driveId": 0,
        "fileId": parse_id(&e.id),
        "fileName": new_name,
        "duplicate": 1,
    });
    drive.api.post("file/rename", &body).await?;
    let parent = {
        let pp = norm_path(&e.path);
        match pp.rfind('/') {
            Some(0) | None => "/".to_string(),
            Some(i) => pp[..i].to_string(),
        }
    };
    let new_path = join_path(&parent, new_name);
    drive.clear_cache();
    let mut ne = e.clone();
    ne.name = new_name.to_string();
    ne.path = new_path.clone();
    ne.raw = None;
    drive.cache_put(&new_path, ne.clone());
    drive.cache_put_id_path(&ne.id, &new_path);
    Ok(ne)
}

/// 批量删除（进回收站；无回收站权益的账号由平台直接永久删除）。
pub(crate) async fn delete(drive: &Pan123Drive, paths: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    let mut ids: Vec<String> = Vec::new();
    let mut ok_paths: Vec<String> = Vec::new();
    for p in paths {
        let np = norm_path(p);
        if np == "/" {
            report.fail("123云盘：不能删除根目录");
            continue;
        }
        match resolve(drive, &np).await {
            Ok(e) => {
                ids.push(e.id);
                ok_paths.push(e.path);
            }
            Err(err) => report.fail(err.to_string()),
        }
    }
    if ids.is_empty() {
        return Ok(report);
    }
    let body = build_trash_body(&ids, true, "intoRecycle");
    match drive.api.post("file/trash", &body).await {
        Ok(_) => {
            for _ in &ok_paths {
                report.success();
            }
            drive.clear_cache();
            wp_core::log_debug!(LOG_TAG, "已删除 {} 项（进回收站/按平台策略清理）", ok_paths.len());
        }
        Err(e) => {
            for p in &ok_paths {
                report.fail(format!("{p}: {e}"));
            }
        }
    }
    Ok(report)
}

/// 批量移动到目标目录。
pub(crate) async fn move_entries(
    drive: &Pan123Drive,
    paths: &[String],
    dest_dir: &str,
) -> Result<OpReport> {
    let mut report = OpReport::default();
    let dest_path = norm_path(dest_dir);
    let dest = resolve(drive, &dest_path).await?;
    if !dest.is_dir {
        return Err(Error::other(format!("123云盘：{dest_path} 不是目录")));
    }
    let mut ids: Vec<String> = Vec::new();
    let mut ok_paths: Vec<String> = Vec::new();
    for p in paths {
        let np = norm_path(p);
        if np == "/" {
            report.fail("123云盘：不能移动根目录");
            continue;
        }
        match resolve(drive, &np).await {
            Ok(e) => {
                if e.id == dest.id {
                    report.fail(format!("123云盘：{np} 已位于目标目录"));
                    continue;
                }
                ids.push(e.id);
                ok_paths.push(e.path);
            }
            Err(err) => report.fail(err.to_string()),
        }
    }
    if ids.is_empty() {
        return Ok(report);
    }
    let body = build_move_body(&ids, &dest.id, "fileMove");
    match drive.api.post("file/mod_pid", &body).await {
        Ok(_) => {
            for _ in &ok_paths {
                report.success();
            }
            drive.clear_cache();
        }
        Err(e) => {
            for p in &ok_paths {
                report.fail(format!("{p}: {e}"));
            }
        }
    }
    Ok(report)
}

/// 批量复制到目标目录（异步任务；轮询直至完成）。
pub(crate) async fn copy_entries(
    drive: &Pan123Drive,
    paths: &[String],
    dest_dir: &str,
) -> Result<OpReport> {
    let mut report = OpReport::default();
    let dest_path = norm_path(dest_dir);
    let dest = resolve(drive, &dest_path).await?;
    if !dest.is_dir {
        return Err(Error::other(format!("123云盘：{dest_path} 不是目录")));
    }
    let mut entries: Vec<RemoteEntry> = Vec::new();
    for p in paths {
        let np = norm_path(p);
        if np == "/" {
            report.fail("123云盘：不能复制根目录");
            continue;
        }
        match resolve(drive, &np).await {
            Ok(e) => {
                if e.id == dest.id {
                    report.fail(format!("123云盘：{np} 已位于目标目录"));
                    continue;
                }
                entries.push(e);
            }
            Err(err) => report.fail(err.to_string()),
        }
    }
    if entries.is_empty() {
        return Ok(report);
    }
    let n = entries.len();
    let body = build_copy_body(&entries, &dest.id);
    let data = match drive
        .api
        .post("restful/goapi/v1/file/copy/async", &body)
        .await
    {
        Ok(d) => d,
        Err(e) => {
            for p in paths {
                report.fail(format!("{p}: {e}"));
            }
            return Ok(report);
        }
    };
    let task_id = pick_str(&data, &["taskId", "task_id"]);
    let mode = data.get("mode").and_then(Value::as_i64).unwrap_or(0);
    let mut done = mode == 2;
    let mut last_err = String::new();
    if !done && !task_id.is_empty() {
        for _ in 0..60 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let q = format!("restful/goapi/v1/file/copy/task?taskId={}", encode_query(&task_id));
            match drive.api.get(&q).await {
                Ok(d) => {
                    let (st, reason) = copy_status_of(&d);
                    if st == 2 {
                        done = true;
                        break;
                    }
                    if st != 0 && st != 1 {
                        last_err = if reason.is_empty() {
                            format!("复制失败（status {st}）")
                        } else {
                            reason
                        };
                        break;
                    }
                }
                Err(e) => {
                    last_err = e.to_string();
                    break;
                }
            }
        }
    }
    if done {
        for _ in 0..n {
            report.success();
        }
        drive.clear_cache();
    } else {
        let why = if last_err.is_empty() {
            "复制任务未在预期时间内完成".to_string()
        } else {
            last_err
        };
        for p in paths {
            report.fail(format!("{p}: {why}"));
        }
    }
    Ok(report)
}

// ───────────────────────── 单测 ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_and_join() {
        assert_eq!(norm_path("/"), "/");
        assert_eq!(norm_path(""), "/");
        assert_eq!(norm_path("//a//b/"), "/a/b");
        assert_eq!(norm_path("a/b"), "/a/b");
        assert_eq!(join_path("/", "x"), "/x");
        assert_eq!(join_path("/a", "b"), "/a/b");
        assert_eq!(join_path("/a/", "/b/"), "/a/b");
        assert_eq!(join_path("/", ""), "/");
    }

    #[test]
    fn root_entry_is_root() {
        let r = root_entry();
        assert_eq!(r.id, "0");
        assert_eq!(r.path, "/");
        assert!(r.is_dir);
    }

    #[test]
    fn parse_time_variants() {
        // 2026-05-04T13:15:55+08:00 = 2026-05-04 05:15:55 UTC
        assert_eq!(parse_time("2026-05-04T13:15:55+08:00"), Some(1777871755));
        // 带纳秒
        assert_eq!(parse_time("2026-12-31T00:56:44.000000000+08:00"), Some(1798649804));
        // 无时区按北京时间
        assert_eq!(parse_time("2026-12-31 00:56:44"), Some(1798649804));
        assert_eq!(parse_time("2026-12-31T00:56:44"), Some(1798649804));
        // 无效 / 占位值
        assert_eq!(parse_time("0001-01-01T00:00:00+00:00"), None);
        assert_eq!(parse_time("1970-01-01"), None);
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("not a time"), None);
        // 纯 Unix 秒
        assert_eq!(parse_time("1798649804"), Some(1798649804));
    }

    #[test]
    fn entry_parse_file_and_folder() {
        let folder = json!({"FileId": 46617229, "FileName": "SAN OS正式版", "Type": 1, "Size": 2613989901u64,
            "CreateAt": "2026-05-04T13:15:55+08:00", "UpdateAt": "2026-05-04T13:16:15+08:00",
            "Thumbnail": "", "Etag": ""});
        let e = entry_from_item(&folder, "/");
        assert_eq!(e.id, "46617229");
        assert_eq!(e.name, "SAN OS正式版");
        assert!(e.is_dir);
        assert_eq!(e.size, 2613989901);
        assert!(e.modified.is_some());
        assert!(e.thumbnail.is_none());
        assert_eq!(e.path, "/SAN OS正式版");

        let file = json!({"FileId": "70903618", "FileName": "a.txt", "Type": 0, "Size": 29,
            "Thumbnail": "https://cdn/thumb.jpg", "UpdateAt": "2026-12-31 00:56:44"});
        let e = entry_from_item(&file, "/dir");
        assert!(!e.is_dir);
        assert_eq!(e.id, "70903618");
        assert_eq!(e.path, "/dir/a.txt");
        assert_eq!(e.thumbnail.as_deref(), Some("https://cdn/thumb.jpg"));
        assert_eq!(e.modified, Some(1798649804));
        assert_eq!(e.size, 29);
    }

    #[test]
    fn entry_parse_camel_case_and_string_types() {
        let it = json!({"fileId": 123, "fileName": "b.bin", "type": "folder", "size": "512",
            "etag": "E", "parentFileId": "0", "updateAt": "2026-01-01T00:00:00+08:00"});
        let e = entry_from_item(&it, "/x");
        assert_eq!(e.id, "123");
        assert!(e.is_dir);
        assert_eq!(e.size, 512);
        assert_eq!(e.path, "/x/b.bin");
        assert_eq!(e.raw.as_ref().unwrap()["etag"], "E");
    }

    #[test]
    fn path_cache_ttl_and_id_map() {
        let mut c = PathCache::new(Duration::from_secs(60));
        let e = RemoteEntry::file("f", "/f", 1).with_id("42");
        c.put("/f", e.clone());
        c.put_id_path("42", "/f");
        assert_eq!(c.get("/f").unwrap().id, "42");
        assert_eq!(c.path_of_id("42").as_deref(), Some("/f"));
        assert!(c.get("/missing").is_none());
        c.clear();
        assert!(c.get("/f").is_none());
        assert!(c.path_of_id("42").is_none());

        // 过期
        let mut c2 = PathCache::new(Duration::from_millis(1));
        c2.put("/t", RemoteEntry::file("t", "/t", 1));
        std::thread::sleep(Duration::from_millis(5));
        assert!(c2.get("/t").is_none());
    }

    #[test]
    fn list_query_matches_capture_order() {
        let q = build_list_query("0", "0", 1, "", false, "homeListFile", false);
        let expect = "file/list/new?driveId=0&limit=100&next=0&orderBy=update_time&orderDirection=desc&parentFileId=0&trashed=false&SearchData=&Page=1&OnlyLookAbnormalFile=0&event=homeListFile&operateType=1&inDirectSpace=false&fileCategory=0&isSearchOrder=false&fileTypes%5B%5D=0";
        assert_eq!(q, expect);
        let q2 = build_list_query("42", "abc", 2, "测试 文件", true, "recycleListFile", true);
        assert!(q2.contains("next=abc"));
        assert!(q2.contains("trashed=true"));
        assert!(q2.contains("event=recycleListFile"));
        assert!(q2.contains("isSearchOrder=true"));
        assert!(q2.contains("SearchData=%E6%B5%8B%E8%AF%95%20%E6%96%87%E4%BB%B6"));
        assert!(q2.contains("fileCategory=0"));
    }

    #[test]
    fn create_dir_body_shape() {
        let b = build_create_dir_body("0", "pan123_e2e_x");
        assert_eq!(b["driveId"], 0);
        assert_eq!(b["etag"], "");
        assert_eq!(b["size"], 0);
        assert_eq!(b["type"], 1);
        assert_eq!(b["duplicate"], 1);
        assert_eq!(b["fileName"], "pan123_e2e_x");
        assert_eq!(b["parentFileId"], 0);
        assert!(b["RequestSource"].is_null());
    }

    #[test]
    fn trash_body_shape() {
        let b = build_trash_body(&["1".into(), "2".into()], true, "intoRecycle");
        assert_eq!(b["operation"], true);
        assert_eq!(b["event"], "intoRecycle");
        assert_eq!(b["driveId"], 0);
        assert_eq!(b["operatePlace"], 1);
        assert_eq!(b["fileTrashInfoList"][0]["FileId"], 1);
        assert_eq!(b["fileTrashInfoList"][1]["FileId"], 2);
        let r = build_trash_body(&["9".into()], false, "recycleRestore");
        assert_eq!(r["operation"], false);
        assert_eq!(r["event"], "recycleRestore");
    }

    #[test]
    fn move_body_shape() {
        let b = build_move_body(&["7".into()], "8", "fileMove");
        assert_eq!(b["event"], "fileMove");
        assert_eq!(b["operatePlace"], 1);
        assert_eq!(b["parentFileId"], 8);
        assert_eq!(b["fileIdList"][0]["FileId"], 7);
        assert!(b["RequestSource"].is_null());
    }

    #[test]
    fn copy_body_shape() {
        let mut e = RemoteEntry::file("f.txt", "/f.txt", 29).with_id("5");
        e.raw = Some(json!({"Etag": "abc", "ParentFileId": 3}));
        let d = RemoteEntry::dir("d", "/d").with_id("9");
        let b = build_copy_body(&[e, d], "100");
        assert_eq!(b["targetFileId"], 100);
        assert_eq!(b["fileList"][0]["fileId"], 5);
        assert_eq!(b["fileList"][0]["type"], 0);
        assert_eq!(b["fileList"][0]["size"], 29);
        assert_eq!(b["fileList"][0]["etag"], "abc");
        assert_eq!(b["fileList"][0]["fileName"], "f.txt");
        assert_eq!(b["fileList"][0]["parentFileId"], 3);
        assert_eq!(b["fileList"][0]["driveId"], 0);
        assert_eq!(b["fileList"][1]["type"], 1);
    }

    #[test]
    fn copy_status_mapping() {
        assert_eq!(copy_status_of(&json!({"status": 2})), (2, String::new()));
        assert_eq!(copy_status_of(&json!({"status": 1})), (1, String::new()));
        assert_eq!(copy_status_of(&json!({"status": 3, "reason": "失败"})), (3, "失败".into()));
        // 缺 status 视为完成（async 直接同步返回的情形）
        assert_eq!(copy_status_of(&json!({})).0, 2);
    }

    #[test]
    fn parse_id_handles_numeric_and_bad() {
        assert_eq!(parse_id("123"), json!(123));
        assert_eq!(parse_id(" 42 "), json!(42));
        assert_eq!(parse_id("abc"), json!(0));
        assert_eq!(parse_id(""), json!(0));
    }

    #[test]
    fn encode_query_encodes_reserved() {
        assert_eq!(encode_query("a b"), "a%20b");
        assert_eq!(encode_query("a&b=c"), "a%26b%3Dc");
        assert_eq!(encode_query("中文"), "%E4%B8%AD%E6%96%87");
        assert_eq!(encode_query("abc-_.~"), "abc-_.~");
    }
}
